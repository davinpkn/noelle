//! TDS packet framing.
//!
//! Every message is one or more *packets*. A packet is an 8-byte header plus
//! at most `packet_size - 8` bytes of payload; the last packet of a message
//! carries [`Status::EOM`]. `packet_size` is negotiated in `LOGIN7` and may be
//! anything from 512 to 32767, so both reader and writer keep it dynamic.

use bitflags::bitflags;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::error::{Result, TdsError};

pub const HEADER_LEN: usize = 8;
/// SQL Server's default and the value noelle negotiates.
pub const DEFAULT_PACKET_SIZE: u16 = 4096;
pub const MIN_PACKET_SIZE: u16 = 512;
pub const MAX_PACKET_SIZE: u16 = 32_767;

/// `TYPE` field of the packet header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PacketType {
    SqlBatch = 1,
    Rpc = 3,
    Reply = 4,
    Attention = 6,
    BulkLoad = 7,
    TransactionManager = 14,
    Login7 = 16,
    Prelogin = 18,
}

impl TryFrom<u8> for PacketType {
    type Error = TdsError;

    fn try_from(value: u8) -> Result<Self> {
        Ok(match value {
            1 => Self::SqlBatch,
            3 => Self::Rpc,
            4 => Self::Reply,
            6 => Self::Attention,
            7 => Self::BulkLoad,
            14 => Self::TransactionManager,
            16 => Self::Login7,
            18 => Self::Prelogin,
            other => {
                return Err(TdsError::malformed(
                    "packet header",
                    format!("unknown packet type 0x{other:02X}"),
                ));
            }
        })
    }
}

bitflags! {
    /// `STATUS` field of the packet header.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Status: u8 {
        /// Last packet of a message.
        const EOM = 0x01;
        const IGNORE = 0x02;
        const RESET_CONNECTION = 0x08;
        const RESET_CONNECTION_SKIP_TRAN = 0x10;
    }
}

/// A decoded packet header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PacketHeader {
    pub packet_type: PacketType,
    pub status: Status,
    /// Total length in bytes, *including* this header.
    pub length: u16,
    pub spid: u16,
    pub packet_id: u8,
    pub window: u8,
}

impl PacketHeader {
    pub fn parse(raw: [u8; HEADER_LEN]) -> Result<Self> {
        let length = u16::from_be_bytes([raw[2], raw[3]]);
        if length < HEADER_LEN as u16 {
            return Err(TdsError::malformed(
                "packet header",
                format!("length {length} is shorter than the header"),
            ));
        }
        Ok(Self {
            packet_type: PacketType::try_from(raw[0])?,
            status: Status::from_bits_truncate(raw[1]),
            length,
            spid: u16::from_be_bytes([raw[4], raw[5]]),
            packet_id: raw[6],
            window: raw[7],
        })
    }

    #[must_use]
    pub fn encode(&self) -> [u8; HEADER_LEN] {
        let mut raw = [0_u8; HEADER_LEN];
        raw[0] = self.packet_type as u8;
        raw[1] = self.status.bits();
        raw[2..4].copy_from_slice(&self.length.to_be_bytes());
        raw[4..6].copy_from_slice(&self.spid.to_be_bytes());
        raw[6] = self.packet_id;
        raw[7] = self.window;
        raw
    }
}

/// One complete message (all packets reassembled).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub packet_type: PacketType,
    pub status: Status,
    pub payload: Vec<u8>,
}

/// Reads messages off a stream and writes them back with correct framing.
#[derive(Debug)]
pub struct MessageStream<S> {
    inner: S,
    packet_size: u16,
    spid: u16,
    next_packet_id: u8,
}

impl<S> MessageStream<S> {
    #[must_use]
    pub fn new(inner: S) -> Self {
        Self {
            inner,
            packet_size: DEFAULT_PACKET_SIZE,
            spid: 0,
            next_packet_id: 1,
        }
    }

    #[must_use]
    pub fn packet_size(&self) -> u16 {
        self.packet_size
    }

    /// Applies the size the client asked for in `LOGIN7`. Out-of-range values
    /// are clamped rather than rejected, matching SQL Server's tolerance.
    pub fn set_packet_size(&mut self, requested: u32) {
        let clamped = requested.clamp(u32::from(MIN_PACKET_SIZE), u32::from(MAX_PACKET_SIZE));
        self.packet_size = u16::try_from(clamped).unwrap_or(DEFAULT_PACKET_SIZE);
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

    /// Reads one whole message. `Ok(None)` means the peer closed the stream
    /// cleanly between messages.
    pub async fn read_typed_message(&mut self) -> Result<Option<Message>>
    where
        S: AsyncRead + Unpin,
    {
        let mut payload = Vec::new();
        let mut first: Option<PacketHeader> = None;
        let mut combined_status = Status::empty();

        loop {
            let mut raw = [0_u8; HEADER_LEN];
            let read = read_exact_or_eof(&mut self.inner, &mut raw).await?;
            if !read {
                if payload.is_empty() && first.is_none() {
                    return Ok(None);
                }
                return Err(TdsError::Closed);
            }

            let header = PacketHeader::parse(raw)?;
            let body_len = usize::from(header.length) - HEADER_LEN;
            let start = payload.len();
            payload.resize(start + body_len, 0);
            self.inner.read_exact(&mut payload[start..]).await?;

            if let Some(first) = first {
                if first.packet_type != header.packet_type {
                    return Err(TdsError::malformed(
                        "message",
                        "packet type changed mid-message",
                    ));
                }
            } else {
                first = Some(header);
            }
            combined_status |= header.status;

            if header.status.contains(Status::EOM) {
                break;
            }
        }

        let first = first.expect("loop only breaks after at least one packet");
        Ok(Some(Message {
            packet_type: first.packet_type,
            status: combined_status,
            payload,
        }))
    }

    /// Writes one message, splitting it across packets of the negotiated size.
    pub async fn write_typed_message(
        &mut self,
        packet_type: PacketType,
        payload: &[u8],
    ) -> Result<()>
    where
        S: AsyncWrite + Unpin,
    {
        let framed = frame_message(
            packet_type,
            payload,
            self.packet_size,
            self.spid,
            self.next_packet_id,
        );
        self.inner.write_all(&framed).await?;
        self.inner.flush().await?;
        tracing::trace!(
            packet_type = ?packet_type,
            bytes = %framed.iter().map(|byte| format!("{byte:02x}")).collect::<String>(),
            "wrote TDS message"
        );
        self.next_packet_id = self.next_packet_id.wrapping_add(1).max(1);
        Ok(())
    }
}

/// Reads exactly `buf.len()` bytes, reporting whether the stream ended before
/// the first byte. A partial read is an error, never silently accepted.
async fn read_exact_or_eof<S>(stream: &mut S, buf: &mut [u8]) -> Result<bool>
where
    S: AsyncRead + Unpin,
{
    let mut filled = 0;
    while filled < buf.len() {
        let read = stream.read(&mut buf[filled..]).await?;
        if read == 0 {
            if filled == 0 {
                return Ok(false);
            }
            return Err(TdsError::malformed(
                "packet header",
                "stream ended inside the header",
            ));
        }
        filled += read;
    }
    Ok(true)
}

/// Frames a payload into packets. `first_packet_id` is used for the first
/// packet and incremented for each continuation.
#[must_use]
pub fn frame_message(
    packet_type: PacketType,
    payload: &[u8],
    packet_size: u16,
    spid: u16,
    first_packet_id: u8,
) -> Vec<u8> {
    let chunk_size = usize::from(packet_size).saturating_sub(HEADER_LEN).max(1);
    let count = payload.len().div_ceil(chunk_size).max(1);
    let mut out = Vec::with_capacity(payload.len() + HEADER_LEN * count);
    for index in 0..count {
        let start = index * chunk_size;
        let chunk = &payload[start..(start + chunk_size).min(payload.len())];
        let is_last = index + 1 == count;
        let header = PacketHeader {
            packet_type,
            status: if is_last {
                Status::EOM
            } else {
                Status::empty()
            },
            length: u16::try_from(HEADER_LEN + chunk.len()).unwrap_or(u16::MAX),
            spid,
            packet_id: first_packet_id.wrapping_add(u8::try_from(index).unwrap_or(0)),
            window: 0,
        };
        out.extend_from_slice(&header.encode());
        out.extend_from_slice(chunk);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn header_round_trips() {
        let header = PacketHeader {
            packet_type: PacketType::SqlBatch,
            status: Status::EOM,
            length: 4096,
            spid: 7,
            packet_id: 3,
            window: 0,
        };
        assert_eq!(PacketHeader::parse(header.encode()).unwrap(), header);
    }

    #[test]
    fn empty_payload_sends_one_eom_packet() {
        let framed = frame_message(PacketType::Reply, &[], 4096, 0, 1);
        assert_eq!(framed.len(), HEADER_LEN);
        assert_eq!(framed[1] & Status::EOM.bits(), Status::EOM.bits());
    }

    #[tokio::test]
    async fn fragmented_message_stops_at_eom_and_leaves_next_header() {
        let data = vec![42; 1500];
        let mut wire = frame_message(PacketType::Rpc, &data, 512, 0, 1);
        wire.extend(frame_message(PacketType::SqlBatch, &[], 512, 0, 1));
        let mut stream = MessageStream::new(wire.as_slice());
        assert_eq!(
            stream.read_typed_message().await.unwrap().unwrap().payload,
            data
        );
        let next = stream.read_typed_message().await.unwrap().unwrap();
        assert_eq!(next.packet_type, PacketType::SqlBatch);
        assert!(next.payload.is_empty());
        assert!(stream.read_typed_message().await.unwrap().is_none());
    }

    #[test]
    fn payload_larger_than_a_packet_is_split() {
        let payload = vec![0xAB; 9000];
        let framed = frame_message(PacketType::Rpc, &payload, 4096, 0, 1);
        // 4096 and 4096-bytes bodies, then the remainder.
        assert_eq!(framed.len(), payload.len() + 3 * HEADER_LEN);
    }

    proptest! {
        /// Framing must never lose or reorder bytes, for any payload and any
        /// legal packet size.
        #[test]
        fn framing_preserves_payload(
            payload in proptest::collection::vec(any::<u8>(), 0..20_000),
            packet_size in 512_u16..=4096,
        ) {
            let framed = frame_message(PacketType::Reply, &payload, packet_size, 0, 1);
            let mut cursor = 0;
            let mut decoded = Vec::new();
            while cursor < framed.len() {
                let header = PacketHeader::parse(
                    framed[cursor..cursor + HEADER_LEN].try_into().unwrap()
                ).unwrap();
                let body = usize::from(header.length) - HEADER_LEN;
                decoded.extend_from_slice(&framed[cursor + HEADER_LEN..cursor + HEADER_LEN + body]);
                cursor += usize::from(header.length);
            }
            prop_assert_eq!(decoded, payload);
        }
    }
}
