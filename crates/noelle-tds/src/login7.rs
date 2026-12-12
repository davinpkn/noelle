//! `LOGIN7` payload (MS-TDS 2.2.6.4).
//!
//! All strings are UTF-16LE. Offsets are byte offsets from the start of the
//! packet, lengths are character counts, and the password arrives XOR 0xA5'd
//! with each nibble pair swapped.

use crate::error::{Result, TdsError};

/// TDS 7.2+ fixed portion length. The 7.4 `cbSSPILong` field lives inside it.
const FIXED_LEN: usize = 94;

/// Obfuscates the password bytes: swap each nibble pair, then XOR `0xA5`.
#[must_use]
pub fn obfuscate_password(raw: &[u8]) -> Vec<u8> {
    raw.iter()
        .map(|byte| {
            let swapped = byte.rotate_left(4);
            swapped ^ 0xA5
        })
        .collect()
}

/// De-obfuscates the password bytes. This is [`obfuscate_password`] with the
/// two operations applied in the opposite order; the pair round-trips.
#[must_use]
pub fn deobfuscate_password(raw: &[u8]) -> Vec<u8> {
    raw.iter()
        .map(|byte| {
            let unscrambled = byte ^ 0xA5;
            unscrambled.rotate_left(4)
        })
        .collect()
}

/// Option flags, grouped the same way the spec groups them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoginOptions {
    /// `fByteOrder` (0x01), `fChar` (0x02), `fFloat` (0x04) are wire format
    /// hints: little-endian, ASCII, IEEE 754.
    pub byte_order: u8,
    pub option_flags1: u8,
    pub option_flags2: u8,
    pub option_flags3: u8,
    pub type_flags: u8,
}

impl LoginOptions {
    /// `fIntSecurity` — integrated authentication was requested.
    #[must_use]
    pub const fn integrated_security(self) -> bool {
        self.option_flags2 & 0x80 != 0
    }

    /// `fUserInstance`.
    #[must_use]
    pub const fn user_instance(self) -> bool {
        self.option_flags1 & 0x10 != 0
    }

    /// `fExtension` (MS-TDS 2.2.6.4) — client included a `FeatureExt` block and
    /// expects a `FEATUREEXTACK` token in the login response.
    #[must_use]
    pub const fn feature_ext(self) -> bool {
        self.option_flags3 & 0x10 != 0
    }
}

/// A decoded `LOGIN7` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Login7 {
    pub tds_version: u32,
    /// Requested packet size; 0 means "server default".
    pub packet_size: u32,
    pub client_program_version: u32,
    pub client_pid: u32,
    pub connection_id: u32,
    pub options: LoginOptions,
    pub client_timezone: i32,
    pub client_lcid: u32,
    pub host_name: String,
    pub user_name: String,
    pub password: String,
    pub application_name: String,
    pub server_name: String,
    pub client_interface_name: String,
    pub language: String,
    pub database: String,
    pub client_id: [u8; 6],
    pub sspi: Vec<u8>,
    pub attach_database_file: String,
    pub change_password: Option<String>,
}

impl Login7 {
    pub fn parse(payload: &[u8]) -> Result<Self> {
        if payload.len() < FIXED_LEN {
            return Err(TdsError::malformed(
                "login7",
                format!(
                    "payload is {} bytes, need at least {FIXED_LEN}",
                    payload.len()
                ),
            ));
        }

        let declared_len = usize::try_from(u32::from_le_bytes(read4(payload, 0)?)).unwrap_or(0);
        let effective = declared_len.clamp(FIXED_LEN, payload.len());

        let tds_version = u32::from_le_bytes(read4(payload, 4)?);
        let packet_size = u32::from_le_bytes(read4(payload, 8)?);

        let (host_name, _) = read_utf16_field(payload, effective, 36, 38)?;
        let (user_name, _) = read_utf16_field(payload, effective, 40, 42)?;
        let (password_raw, _) = read_utf16_raw_field(payload, effective, 44, 46)?;
        let (application_name, _) = read_utf16_field(payload, effective, 48, 50)?;
        let (server_name, _) = read_utf16_field(payload, effective, 52, 54)?;
        let (client_interface_name, _) = read_utf16_field(payload, effective, 60, 62)?;
        let (language, _) = read_utf16_field(payload, effective, 64, 66)?;
        let (database, _) = read_utf16_field(payload, effective, 68, 70)?;
        let (sspi, _) = read_bytes_field(payload, effective, 78, 80)?;
        let (attach_database_file, _) = read_utf16_field(payload, effective, 82, 84)?;
        let (change_password, _) = read_utf16_field(payload, effective, 86, 88)?;

        let mut client_id = [0_u8; 6];
        client_id.copy_from_slice(
            payload
                .get(72..78)
                .ok_or_else(|| TdsError::malformed("login7", "missing client id"))?,
        );

        Ok(Self {
            tds_version,
            packet_size,
            client_program_version: u32::from_le_bytes(read4(payload, 12)?),
            client_pid: u32::from_le_bytes(read4(payload, 16)?),
            connection_id: u32::from_le_bytes(read4(payload, 20)?),
            options: LoginOptions {
                byte_order: payload[24],
                option_flags1: payload[24],
                option_flags2: payload[25],
                option_flags3: payload[27],
                type_flags: payload[26],
            },
            client_timezone: i32::from_le_bytes(read4(payload, 28)?),
            client_lcid: u32::from_le_bytes(read4(payload, 32)?),
            host_name,
            user_name,
            password: decode_password(&password_raw),
            application_name,
            server_name,
            client_interface_name,
            language,
            database,
            client_id,
            sspi,
            attach_database_file,
            change_password: if change_password.is_empty() {
                None
            } else {
                Some(change_password)
            },
        })
    }

    /// The database the session should start in: the requested one, or
    /// `master` when the client left it blank.
    #[must_use]
    pub fn requested_database(&self) -> &str {
        if self.database.trim().is_empty() {
            "master"
        } else {
            &self.database
        }
    }
}

fn read4(payload: &[u8], offset: usize) -> Result<[u8; 4]> {
    payload
        .get(offset..offset + 4)
        .and_then(|slice| <[u8; 4]>::try_from(slice).ok())
        .ok_or_else(|| TdsError::malformed("login7", format!("truncated field at {offset}")))
}

/// Reads a (byte offset, character count) pair and decodes UTF-16LE.
fn read_utf16_field(
    payload: &[u8],
    limit: usize,
    offset_field: usize,
    length_field: usize,
) -> Result<(String, usize)> {
    let (bytes, consumed) = read_utf16_raw_field(payload, limit, offset_field, length_field)?;
    Ok((decode_utf16le(&bytes), consumed))
}

/// Reads a (byte offset, character count) pair and returns the raw UTF-16LE
/// bytes. The password field needs the bytes because it is obfuscated.
fn read_utf16_raw_field(
    payload: &[u8],
    limit: usize,
    offset_field: usize,
    length_field: usize,
) -> Result<(Vec<u8>, usize)> {
    let offset = usize::from(
        payload
            .get(offset_field..offset_field + 2)
            .and_then(|slice| <[u8; 2]>::try_from(slice).ok())
            .map(u16::from_le_bytes)
            .ok_or_else(|| TdsError::malformed("login7", "truncated offset field"))?,
    );
    let chars = usize::from(
        payload
            .get(length_field..length_field + 2)
            .and_then(|slice| <[u8; 2]>::try_from(slice).ok())
            .map(u16::from_le_bytes)
            .ok_or_else(|| TdsError::malformed("login7", "truncated length field"))?,
    );

    if chars == 0 {
        return Ok((Vec::new(), 0));
    }

    let byte_len = chars * 2;
    let end = offset
        .checked_add(byte_len)
        .filter(|end| *end <= limit)
        .ok_or_else(|| {
            TdsError::malformed(
                "login7",
                format!("string at {offset} ({chars} chars) exceeds the payload"),
            )
        })?;

    Ok((payload[offset..end].to_vec(), byte_len))
}

fn read_bytes_field(
    payload: &[u8],
    limit: usize,
    offset_field: usize,
    length_field: usize,
) -> Result<(Vec<u8>, usize)> {
    let offset = usize::from(
        payload
            .get(offset_field..offset_field + 2)
            .and_then(|slice| <[u8; 2]>::try_from(slice).ok())
            .map(u16::from_le_bytes)
            .ok_or_else(|| TdsError::malformed("login7", "truncated byte offset field"))?,
    );
    let len = usize::from(
        payload
            .get(length_field..length_field + 2)
            .and_then(|slice| <[u8; 2]>::try_from(slice).ok())
            .map(u16::from_le_bytes)
            .ok_or_else(|| TdsError::malformed("login7", "truncated byte length field"))?,
    );

    if len == 0 {
        return Ok((Vec::new(), 0));
    }

    let end = offset
        .checked_add(len)
        .filter(|end| *end <= limit)
        .ok_or_else(|| TdsError::malformed("login7", "SSPI block exceeds the payload"))?;
    Ok((payload[offset..end].to_vec(), len))
}

fn decode_utf16le(bytes: &[u8]) -> String {
    let (pairs, _) = bytes.as_chunks::<2>();
    let units: Vec<u16> = pairs.iter().map(|pair| u16::from_le_bytes(*pair)).collect();
    String::from_utf16_lossy(&units)
}

fn decode_password(raw: &[u8]) -> String {
    let deobfuscated = deobfuscate_password(raw);
    decode_utf16le(&deobfuscated)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_transform_round_trips() {
        let plain = "s3cret"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>();
        let obfuscated = obfuscate_password(&plain);
        assert_ne!(obfuscated, plain);
        assert_eq!(deobfuscate_password(&obfuscated), plain);
    }

    #[test]
    fn parses_a_minimal_login() {
        let mut payload = vec![0_u8; FIXED_LEN];
        payload[4..8].copy_from_slice(&0x7400_0004_u32.to_le_bytes());
        payload[8..12].copy_from_slice(&4096_u32.to_le_bytes());
        payload[24] = 0xE0;
        payload[25] = 0x03;

        let append = |payload: &mut Vec<u8>, offset_field: usize, text: &str| {
            let offset = payload.len();
            let bytes: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
            payload.extend_from_slice(&bytes);
            let chars = u16::try_from(text.encode_utf16().count()).unwrap();
            payload[offset_field..offset_field + 2].copy_from_slice(&(offset as u16).to_le_bytes());
            payload[offset_field + 2..offset_field + 4].copy_from_slice(&chars.to_le_bytes());
        };

        append(&mut payload, 40, "sa");
        append(&mut payload, 44, "");
        append(&mut payload, 68, "demo");

        // The password is obfuscated on the wire; write it manually because
        // `append` only handles plain text.
        let password = obfuscate_password(
            &"pw"
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>(),
        );
        let password_offset = payload.len();
        payload.extend_from_slice(&password);
        payload[44..46].copy_from_slice(&(password_offset as u16).to_le_bytes());
        payload[46..48].copy_from_slice(&2_u16.to_le_bytes());

        let total = u32::try_from(payload.len()).unwrap();
        payload[0..4].copy_from_slice(&total.to_le_bytes());

        let login = Login7::parse(&payload).unwrap();
        assert_eq!(login.user_name, "sa");
        assert_eq!(login.password, "pw");
        assert_eq!(login.requested_database(), "demo");
        assert!(!login.options.feature_ext());
    }

    #[test]
    fn feature_ext_flag_reads_option_flags3_bit4() {
        let mut opts = LoginOptions {
            byte_order: 0,
            option_flags1: 0,
            option_flags2: 0,
            option_flags3: 0,
            type_flags: 0,
        };
        assert!(!opts.feature_ext());
        opts.option_flags3 = 0x10;
        assert!(opts.feature_ext());
    }
}
