//! `PRELOGIN` negotiation (MS-TDS 2.2.6.4).
//!
//! The client sends an option table; the server answers with its own. Only the
//! options noelle acts on are modelled, but unknown options are preserved
//! during parsing so a newer client cannot make the handshake fail.

use crate::error::{Result, TdsError};

pub const TDS_VERSION_7_4: u32 = 0x7400_0004;

/// SQL Server 2022 RTM build number as it appears in `PRELOGIN`/`LOGINACK`.
pub const SERVER_VERSION: ServerVersion = ServerVersion {
    major: 16,
    minor: 0,
    build: 1000,
    subbuild: 6,
};

const TOKEN_VERSION: u8 = 0x00;
const TOKEN_ENCRYPTION: u8 = 0x01;
const TOKEN_INSTOPT: u8 = 0x02;
const TOKEN_THREADID: u8 = 0x03;
const TOKEN_MARS: u8 = 0x04;
const TOKEN_TRACEID: u8 = 0x05;
const TOKEN_FEDAUTHREQUIRED: u8 = 0x06;
const TOKEN_TERMINATOR: u8 = 0xFF;

/// `ENCRYPTION` option values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Encryption {
    /// Encrypt login only (TDS 7.x still negotiates TLS for the login packet).
    Off = 0x00,
    /// Encrypt the whole session.
    On = 0x01,
    /// Client cannot do TLS.
    NotSupported = 0x02,
    /// Client requires TLS.
    Required = 0x03,
}

impl Encryption {
    fn parse(value: u8) -> Result<Self> {
        Ok(match value {
            0x00 => Self::Off,
            0x01 => Self::On,
            0x02 => Self::NotSupported,
            0x03 => Self::Required,
            other => {
                return Err(TdsError::malformed(
                    "prelogin",
                    format!("unknown encryption level 0x{other:02X}"),
                ));
            }
        })
    }

    /// Whether the rest of the session runs inside TLS.
    #[must_use]
    pub const fn encrypts_session(self) -> bool {
        matches!(self, Self::On | Self::Required)
    }

    /// The value the server echoes back for a client request.
    #[must_use]
    pub const fn server_response(self) -> Self {
        match self {
            Self::Required => Self::Required,
            Self::On => Self::On,
            Self::Off => Self::Off,
            Self::NotSupported => Self::NotSupported,
        }
    }
}

/// The product version block (`VERSION` option).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServerVersion {
    pub major: u8,
    pub minor: u8,
    pub build: u16,
    pub subbuild: u16,
}

impl ServerVersion {
    #[must_use]
    pub fn encode(self) -> [u8; 6] {
        let build = self.build.to_be_bytes();
        let subbuild = self.subbuild.to_be_bytes();
        [
            self.major,
            self.minor,
            build[0],
            build[1],
            subbuild[0],
            subbuild[1],
        ]
    }

    fn parse(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != 6 {
            return None;
        }
        Some(Self {
            major: bytes[0],
            minor: bytes[1],
            build: u16::from_be_bytes([bytes[2], bytes[3]]),
            subbuild: u16::from_be_bytes([bytes[4], bytes[5]]),
        })
    }
}

/// Decoded `PRELOGIN` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreloginRequest {
    pub version: Option<ServerVersion>,
    pub encryption: Encryption,
    pub instance: Option<String>,
    pub thread_id: Option<u32>,
    pub mars: bool,
    pub trace_id: Option<[u8; 36]>,
    /// Options this crate does not model, kept so diagnostics can show them.
    pub unknown_options: Vec<(u8, Vec<u8>)>,
}

impl PreloginRequest {
    pub fn parse(payload: &[u8]) -> Result<Self> {
        let mut offset = 0_usize;
        let mut version = None;
        let mut encryption = Encryption::Off;
        let mut instance = None;
        let mut thread_id = None;
        let mut mars = false;
        let mut trace_id = None;
        let mut unknown_options = Vec::new();

        loop {
            let token = *payload.get(offset).ok_or_else(|| {
                TdsError::malformed("prelogin", "option table is missing its terminator")
            })?;
            offset += 1;
            if token == TOKEN_TERMINATOR {
                break;
            }

            let header = payload
                .get(offset..offset + 4)
                .ok_or_else(|| TdsError::malformed("prelogin", "truncated option header"))?;
            let data_offset = usize::from(u16::from_be_bytes([header[0], header[1]]));
            let data_len = usize::from(u16::from_be_bytes([header[2], header[3]]));
            offset += 4;

            let data = payload
                .get(data_offset..data_offset + data_len)
                .ok_or_else(|| {
                    TdsError::malformed(
                        "prelogin",
                        format!(
                            "option 0x{token:02X} points outside the payload \
                             (offset {data_offset}, length {data_len})"
                        ),
                    )
                })?;

            match token {
                TOKEN_VERSION => version = ServerVersion::parse(data),
                TOKEN_ENCRYPTION => {
                    let value = *data.first().ok_or_else(|| {
                        TdsError::malformed("prelogin", "empty encryption option")
                    })?;
                    encryption = Encryption::parse(value)?;
                }
                TOKEN_INSTOPT => {
                    if let Some(0) = data.first() {
                        // Default instance.
                    } else {
                        instance = Some(decode_ascii(data));
                    }
                }
                TOKEN_THREADID => {
                    if data.len() == 4 {
                        thread_id = Some(u32::from_be_bytes([data[0], data[1], data[2], data[3]]));
                    }
                }
                TOKEN_MARS => mars = data.first().is_some_and(|value| *value != 0),
                TOKEN_TRACEID => {
                    if let Ok(array) = <[u8; 36]>::try_from(data) {
                        trace_id = Some(array);
                    }
                }
                TOKEN_FEDAUTHREQUIRED => {
                    // The server decides this; remembering it keeps the
                    // parser total without acting on it.
                    unknown_options.push((token, data.to_vec()));
                }
                other => unknown_options.push((other, data.to_vec())),
            }
        }

        Ok(Self {
            version,
            encryption,
            instance,
            thread_id,
            mars,
            trace_id,
            unknown_options,
        })
    }
}

/// Builds the `PRELOGIN` response. `mars` is echoed only when the server
/// actually supports multiplexing, which it does not yet.
#[must_use]
pub fn encode_response(encryption: Encryption) -> Vec<u8> {
    let mut options: Vec<(u8, Vec<u8>)> = vec![
        (TOKEN_VERSION, SERVER_VERSION.encode().to_vec()),
        (TOKEN_ENCRYPTION, vec![encryption.server_response() as u8]),
        (TOKEN_INSTOPT, vec![0]),
        (TOKEN_THREADID, vec![0, 0, 0, 0]),
        (TOKEN_MARS, vec![0]),
    ];

    let header_len = options.len() * 5 + 1;
    let mut out =
        Vec::with_capacity(header_len + options.iter().map(|(_, d)| d.len()).sum::<usize>());
    let mut data_offset = header_len;
    for (token, data) in &options {
        out.push(*token);
        out.extend_from_slice(&u16::try_from(data_offset).unwrap_or(u16::MAX).to_be_bytes());
        out.extend_from_slice(&u16::try_from(data.len()).unwrap_or(u16::MAX).to_be_bytes());
        data_offset += data.len();
    }
    out.push(TOKEN_TERMINATOR);
    for (_, data) in options.drain(..) {
        out.extend_from_slice(&data);
    }
    out
}

fn decode_ascii(data: &[u8]) -> String {
    data.iter()
        .map(|byte| char::from(*byte))
        .collect::<String>()
        .trim_end_matches('\0')
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_tedious_style_prelogin() {
        // VERSION(16.0.1000.6), ENCRYPTION=ON, INSTOPT=0, THREADID=0, MARS=0.
        let mut payload = Vec::new();
        let options: [(u8, Vec<u8>); 5] = [
            (TOKEN_VERSION, vec![16, 0, 0x03, 0xE8, 0, 6]),
            (TOKEN_ENCRYPTION, vec![1]),
            (TOKEN_INSTOPT, vec![0]),
            (TOKEN_THREADID, vec![0, 0, 0, 0]),
            (TOKEN_MARS, vec![0]),
        ];
        let header_len = options.len() * 5 + 1;
        let mut data_offset = header_len;
        for (token, data) in &options {
            payload.push(*token);
            payload.extend_from_slice(&u16::try_from(data_offset).unwrap().to_be_bytes());
            payload.extend_from_slice(&u16::try_from(data.len()).unwrap().to_be_bytes());
            data_offset += data.len();
        }
        payload.push(TOKEN_TERMINATOR);
        for (_, data) in &options {
            payload.extend_from_slice(data);
        }

        let request = PreloginRequest::parse(&payload).unwrap();
        assert_eq!(request.encryption, Encryption::On);
        assert_eq!(request.version.unwrap().major, 16);
        assert!(!request.mars);
    }

    #[test]
    fn response_is_self_consistent() {
        let encoded = encode_response(Encryption::On);
        // Every option must point inside the buffer.
        let mut offset = 0;
        loop {
            let token = encoded[offset];
            offset += 1;
            if token == TOKEN_TERMINATOR {
                break;
            }
            let start = usize::from(u16::from_be_bytes([encoded[offset], encoded[offset + 1]]));
            let len = usize::from(u16::from_be_bytes([
                encoded[offset + 2],
                encoded[offset + 3],
            ]));
            assert!(start + len <= encoded.len());
            offset += 4;
        }
    }
}
