//! TDS 7.x TLS handshake framing.
//!
//! When `ENCRYPT_ON` is negotiated, SQL Server does **not** start TLS with a
//! bare `ClientHello`. The handshake records are wrapped in `PRELOGIN`
//! packets; once the handshake finishes, the session switches to plain TLS
//! records carrying TDS packets. See MS-TDS 2.2.6.4.1.
//!
//! The handshake is lock-step in `tedious`: it sends one `PRELOGIN` message,
//! reads exactly one response message, feeds those bytes to its TLS stack, and
//! waits. A whole server flight (ServerHello, Certificate, ServerKeyExchange,
//! ServerHelloDone) must therefore travel as **one** TDS message. Writes are
//! buffered and framed on flush, never per `poll_write`.
//!
//! [`PreloginFramed::set_passthrough`] flips the adapter after
//! `TlsAcceptor::accept` returns. The server pins TLS 1.2 because TLS 1.3's
//! post-handshake `NewSessionTicket` would arrive outside the framing window.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use crate::packet::{HEADER_LEN, PacketType, Status};

const FRAME_PAYLOAD: usize = 4096 - HEADER_LEN;

/// Wraps a stream so TLS handshake bytes travel inside `PRELOGIN` packets.
#[derive(Debug)]
pub struct PreloginFramed<S> {
    inner: S,
    passthrough: bool,

    // Inbound frame state.
    header: [u8; HEADER_LEN],
    header_filled: usize,
    payload_remaining: usize,
    in_payload: Vec<u8>,
    in_pos: usize,

    // Outbound frame state. `pending_plain` holds handshake bytes until a
    // flush, at which point they become one framed message in `out_framed`.
    pending_plain: Vec<u8>,
    out_framed: Vec<u8>,
    out_pos: usize,
    packet_id: u8,

    scratch: [u8; FRAME_PAYLOAD],
}

impl<S> PreloginFramed<S> {
    #[must_use]
    pub fn new(inner: S) -> Self {
        Self {
            inner,
            passthrough: false,
            header: [0; HEADER_LEN],
            header_filled: 0,
            payload_remaining: 0,
            in_payload: Vec::new(),
            in_pos: 0,
            pending_plain: Vec::new(),
            out_framed: Vec::new(),
            out_pos: 0,
            packet_id: 1,
            scratch: [0; FRAME_PAYLOAD],
        }
    }

    /// Switches to raw pass-through. Call this exactly once, after the TLS
    /// handshake has completed.
    pub fn set_passthrough(&mut self) {
        self.passthrough = true;
        self.in_payload.clear();
        self.in_pos = 0;
        self.pending_plain.clear();
        self.out_framed.clear();
        self.out_pos = 0;
    }

    #[must_use]
    pub fn is_passthrough(&self) -> bool {
        self.passthrough
    }

    #[must_use]
    pub fn inner(&self) -> &S {
        &self.inner
    }

    #[must_use]
    pub fn inner_mut(&mut self) -> &mut S {
        &mut self.inner
    }

    pub fn into_inner(self) -> S {
        self.inner
    }
}

impl<S: AsyncRead + Unpin> PreloginFramed<S> {
    fn poll_read_frame(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        loop {
            if self.header_filled < HEADER_LEN {
                let mut read_buf = ReadBuf::new(&mut self.header[self.header_filled..]);
                match Pin::new(&mut self.inner).poll_read(cx, &mut read_buf) {
                    Poll::Ready(Ok(())) => {
                        let read = read_buf.filled().len();
                        if read == 0 {
                            return Poll::Ready(Err(io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "client closed during the TLS handshake",
                            )));
                        }
                        self.header_filled += read;
                        if self.header_filled < HEADER_LEN {
                            continue;
                        }

                        let packet_type = self.header[0];
                        if packet_type != PacketType::Prelogin as u8 {
                            return Poll::Ready(Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                format!(
                                    "expected a PRELOGIN packet during the TLS handshake, got 0x{packet_type:02X}"
                                ),
                            )));
                        }
                        let length = u16::from_be_bytes([self.header[2], self.header[3]]) as usize;
                        if length < HEADER_LEN {
                            return Poll::Ready(Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "TLS handshake packet declares a length shorter than its header",
                            )));
                        }
                        self.payload_remaining = length - HEADER_LEN;
                        self.in_payload.clear();
                        self.in_payload.reserve(self.payload_remaining);
                        self.in_pos = 0;
                    }
                    Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                    Poll::Pending => return Poll::Pending,
                }
            }

            if self.payload_remaining == 0 {
                self.header_filled = 0;
                return Poll::Ready(Ok(()));
            }

            let want = self.payload_remaining.min(FRAME_PAYLOAD);
            let mut read_buf = ReadBuf::new(&mut self.scratch[..want]);
            match Pin::new(&mut self.inner).poll_read(cx, &mut read_buf) {
                Poll::Ready(Ok(())) => {
                    let read = read_buf.filled().len();
                    if read == 0 {
                        return Poll::Ready(Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "client closed inside a TLS handshake packet",
                        )));
                    }
                    self.in_payload.extend_from_slice(&self.scratch[..read]);
                    self.payload_remaining -= read;
                }
                Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

impl<S: AsyncWrite + Unpin> PreloginFramed<S> {
    /// Frames every buffered handshake byte as one TDS message: as many
    /// packets as needed, with `EOM` only on the last one.
    fn frame_pending(&mut self) {
        if self.pending_plain.is_empty() || !self.out_framed.is_empty() {
            return;
        }
        let payload = std::mem::take(&mut self.pending_plain);
        let chunks: Vec<&[u8]> = payload.chunks(FRAME_PAYLOAD).collect();
        for (index, chunk) in chunks.iter().enumerate() {
            let is_last = index + 1 == chunks.len();
            self.out_framed.push(PacketType::Prelogin as u8);
            self.out_framed
                .push(if is_last { Status::EOM.bits() } else { 0 });
            self.out_framed.extend_from_slice(
                &u16::try_from(HEADER_LEN + chunk.len())
                    .unwrap_or(u16::MAX)
                    .to_be_bytes(),
            );
            self.out_framed.extend_from_slice(&0_u16.to_be_bytes());
            self.out_framed.push(self.packet_id);
            self.out_framed.push(0);
            self.out_framed.extend_from_slice(chunk);
            self.packet_id = self.packet_id.wrapping_add(1).max(1);
        }
    }

    fn poll_drain(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while self.out_pos < self.out_framed.len() {
            match Pin::new(&mut self.inner).poll_write(cx, &self.out_framed[self.out_pos..]) {
                Poll::Ready(Ok(0)) => {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "stream accepted no bytes",
                    )));
                }
                Poll::Ready(Ok(written)) => self.out_pos += written,
                Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                Poll::Pending => return Poll::Pending,
            }
        }
        self.out_framed.clear();
        self.out_pos = 0;
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for PreloginFramed<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.passthrough {
            return Pin::new(&mut this.inner).poll_read(cx, buf);
        }

        if this.in_pos >= this.in_payload.len() {
            match this.poll_read_frame(cx) {
                Poll::Ready(Ok(())) => {}
                Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                Poll::Pending => return Poll::Pending,
            }
        }

        let available = &this.in_payload[this.in_pos..];
        let take = available.len().min(buf.remaining());
        buf.put_slice(&available[..take]);
        this.in_pos += take;
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for PreloginFramed<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if this.passthrough {
            return Pin::new(&mut this.inner).poll_write(cx, buf);
        }
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }

        // Hold the bytes until flush so one server flight is one message.
        this.pending_plain.extend_from_slice(buf);
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.passthrough {
            return Pin::new(&mut this.inner).poll_flush(cx);
        }
        this.frame_pending();
        match this.poll_drain(cx) {
            Poll::Ready(Ok(())) => Pin::new(&mut this.inner).poll_flush(cx),
            other => other,
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        match AsyncWrite::poll_flush(Pin::new(this), cx) {
            Poll::Ready(Ok(())) => Pin::new(&mut this.inner).poll_shutdown(cx),
            other => other,
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    #[tokio::test]
    async fn handshake_bytes_are_wrapped_and_unwrapped() {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let mut framed = PreloginFramed::new(server);
        let mut client = client;

        // A flight written in several calls must become a single message.
        framed.write_all(b"hello ").await.unwrap();
        framed.write_all(b"tls").await.unwrap();
        framed.flush().await.unwrap();

        let mut raw = [0_u8; 128];
        let read = client.read(&mut raw).await.unwrap();
        assert_eq!(raw[0], PacketType::Prelogin as u8);
        assert_eq!(raw[1], Status::EOM.bits());
        assert_eq!(&raw[8..read], b"hello tls");

        // The peer answers with a PRELOGIN-framed record.
        let mut response = Vec::new();
        response.push(PacketType::Prelogin as u8);
        response.push(Status::EOM.bits());
        response.extend_from_slice(&(HEADER_LEN as u16 + 3).to_be_bytes());
        response.extend_from_slice(&[0, 0, 1, 0]);
        response.extend_from_slice(b"abc");
        client.write_all(&response).await.unwrap();

        let mut decoded = [0_u8; 3];
        framed.read_exact(&mut decoded).await.unwrap();
        assert_eq!(&decoded, b"abc");

        framed.set_passthrough();
        framed.write_all(b"plain").await.unwrap();
        framed.flush().await.unwrap();
        let mut plain = [0_u8; 5];
        client.read_exact(&mut plain).await.unwrap();
        assert_eq!(&plain, b"plain");
    }
}
