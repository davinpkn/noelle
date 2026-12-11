//! Transaction manager requests (`MS-TDS 2.2.6.8`).
//!
//! When the negotiated version is 7.2 or later, `tedious` sends
//! `BEGIN`/`COMMIT`/`ROLLBACK`/`SAVE TRANSACTION` as a `TransactionManager`
//! packet instead of SQL text. The payload is an `AllHeaders` block followed
//! by the request code and its arguments.

use crate::error::Result;
use crate::types::Reader;

/// The operation a transaction manager request asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Operation {
    Begin {
        /// The requested isolation level; the simulator runs every
        /// transaction at its single snapshot level.
        isolation: u8,
        name: String,
    },
    Commit {
        name: String,
    },
    Rollback {
        name: String,
    },
    Save {
        name: String,
    },
    /// A code this simulator does not model, kept so the caller can name it.
    Other(u16),
}

/// Request codes (`MS-TDS 2.2.6.8`).
pub mod code {
    pub const TM_GET_DTC_ADDRESS: u16 = 0x00;
    pub const TM_PROPAGATE_XACT: u16 = 0x01;
    pub const TM_BEGIN_XACT: u16 = 0x05;
    pub const TM_PROMOTE_XACT: u16 = 0x06;
    pub const TM_COMMIT_XACT: u16 = 0x07;
    pub const TM_ROLLBACK_XACT: u16 = 0x08;
    pub const TM_SAVE_XACT: u16 = 0x09;
}

/// Parses an `AllHeaders`-prefixed transaction manager request.
pub fn parse(payload: &[u8]) -> Result<Operation> {
    let mut reader = Reader::new(payload);
    skip_all_headers(&mut reader, payload)?;
    let code = reader.u16_le("transaction manager request")?;
    let operation = match code {
        code::TM_BEGIN_XACT => {
            let isolation = reader.u8("begin isolation level")?;
            Operation::Begin {
                isolation,
                name: read_name(&mut reader)?,
            }
        }
        code::TM_COMMIT_XACT => Operation::Commit {
            name: read_name(&mut reader)?,
        },
        code::TM_ROLLBACK_XACT => Operation::Rollback {
            name: read_name(&mut reader)?,
        },
        code::TM_SAVE_XACT => Operation::Save {
            name: read_name(&mut reader)?,
        },
        other => Operation::Other(other),
    };
    Ok(operation)
}

/// The `AllHeaders` block starts with its total length and the transaction
/// descriptor header length; `total - 4` bytes remain after the first field.
fn skip_all_headers(reader: &mut Reader<'_>, payload: &[u8]) -> Result<()> {
    if payload.len() < 8 {
        return Ok(());
    }
    let total = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
    let descriptor = u32::from_le_bytes([payload[4], payload[5], payload[6], payload[7]]);
    let looks_like_headers = total >= 8
        && usize::try_from(total).is_ok_and(|len| len <= payload.len())
        && descriptor.checked_add(4) == Some(total);
    if looks_like_headers {
        let skip = usize::try_from(total).unwrap_or(0);
        let _ = reader.bytes(skip, "transaction manager headers")?;
    }
    Ok(())
}

/// `NameLength` counts bytes, then the name follows in UCS-2.
fn read_name(reader: &mut Reader<'_>) -> Result<String> {
    let length = usize::from(reader.u8("transaction name length")?);
    let bytes = reader.bytes(length, "transaction name")?;
    let (pairs, _) = bytes.as_chunks::<2>();
    let units: Vec<u16> = pairs.iter().map(|pair| u16::from_le_bytes(*pair)).collect();
    Ok(String::from_utf16_lossy(&units))
}

#[cfg(test)]
mod tests {
    use super::{Operation, code, parse};

    /// Builds the payload `tedious` writes: `AllHeaders` (total, descriptor,
    /// outstanding request count), the code, then the operation's arguments.
    fn payload(name: &str, request: u16) -> Vec<u8> {
        let mut payload = Vec::new();
        let header_length = 18_u32;
        let total = header_length + 4;
        payload.extend_from_slice(&total.to_le_bytes());
        payload.extend_from_slice(&header_length.to_le_bytes());
        payload.extend_from_slice(&2_u16.to_le_bytes());
        payload.extend_from_slice(&[0; 8]);
        payload.extend_from_slice(&1_u32.to_le_bytes());
        payload.extend_from_slice(&request.to_le_bytes());
        if request == code::TM_BEGIN_XACT {
            payload.push(2);
        }
        payload.push(u8::try_from(name.len() * 2).expect("name length"));
        for unit in name.encode_utf16() {
            payload.extend_from_slice(&unit.to_le_bytes());
        }
        if request != code::TM_BEGIN_XACT && request != code::TM_SAVE_XACT {
            payload.push(0);
        }
        payload
    }

    #[test]
    fn begin_commit_rollback_and_save_parse() {
        assert_eq!(
            parse(&payload("", code::TM_BEGIN_XACT)).expect("begin"),
            Operation::Begin {
                isolation: 2,
                name: String::new(),
            }
        );
        assert_eq!(
            parse(&payload("txn", code::TM_COMMIT_XACT)).expect("commit"),
            Operation::Commit {
                name: "txn".to_owned()
            }
        );
        assert_eq!(
            parse(&payload("txn", code::TM_ROLLBACK_XACT)).expect("rollback"),
            Operation::Rollback {
                name: "txn".to_owned()
            }
        );
        assert_eq!(
            parse(&payload("point", code::TM_SAVE_XACT)).expect("save"),
            Operation::Save {
                name: "point".to_owned()
            }
        );
    }

    #[test]
    fn unknown_code_is_kept() {
        assert_eq!(
            parse(&payload("", code::TM_PROMOTE_XACT)).expect("promote"),
            Operation::Other(code::TM_PROMOTE_XACT)
        );
    }

    #[test]
    fn payload_without_headers_still_parses() {
        let mut payload = code::TM_COMMIT_XACT.to_le_bytes().to_vec();
        payload.push(0);
        assert_eq!(
            parse(&payload).expect("bare commit"),
            Operation::Commit {
                name: String::new()
            }
        );
    }
}
