//! RPC requests, chiefly `sp_executesql`.
//!
//! tedioous (and therefore the Kysely and TypeORM adapters built on it) sends
//! every parameterised statement as an RPC to `sp_executesql`, ProcID 10:
//! `@statement`, an optional `@params` declaration string, then the bound
//! parameters. Statements without parameters travel as `SQLBatch` packets
//! instead.

use noelle_types::SqlType;

use crate::error::{Result, TdsError};
use crate::types::{Reader, read_typed_value};

/// Well-known server procedure ids (`MS-TDS 2.2.6.6`).
pub mod proc_id {
    pub const SP_CURSOR: u16 = 1;
    pub const SP_CURSOR_OPEN: u16 = 2;
    pub const SP_CURSOR_PREPARE: u16 = 3;
    pub const SP_CURSOR_EXECUTE: u16 = 4;
    pub const SP_CURSOR_PREPEXEC: u16 = 5;
    pub const SP_CURSOR_UNPREPARE: u16 = 6;
    pub const SP_CURSOR_FETCH: u16 = 7;
    pub const SP_CURSOR_OPTION: u16 = 8;
    pub const SP_CURSOR_CLOSE: u16 = 9;
    pub const SP_EXECUTESQL: u16 = 10;
    pub const SP_PREPARE: u16 = 11;
    pub const SP_EXECUTE: u16 = 12;
    pub const SP_PREPEXEC: u16 = 13;
    pub const SP_PREPEXEC_RPC: u16 = 14;
    pub const SP_UNPREPARE: u16 = 15;
}

/// The procedure an RPC targets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RpcTarget {
    /// A well-known procedure addressed by its numeric id.
    System(u16),
    /// A procedure addressed by name, e.g. `dbo.p_consulta_planejvoo`.
    Named(String),
}

/// One RPC parameter, with the type the client declared for it.
#[derive(Debug, Clone, PartialEq)]
pub struct RpcParameter {
    pub name: String,
    pub status: u8,
    pub declared: SqlType,
    pub value: noelle_types::SqlValue,
}

impl RpcParameter {
    /// `BY_REF_VALUE`: the parameter is `OUTPUT`.
    #[must_use]
    pub const fn is_output(&self) -> bool {
        self.status & 0x01 != 0
    }

    /// `DEFAULT_VALUE`: the client omitted the value.
    #[must_use]
    pub const fn is_default(&self) -> bool {
        self.status & 0x02 != 0
    }
}

/// A decoded RPC request.
#[derive(Debug, Clone, PartialEq)]
pub struct RpcRequest {
    pub target: RpcTarget,
    pub option_flags: u16,
    pub parameters: Vec<RpcParameter>,
}

impl RpcRequest {
    /// Case-insensitive lookup that ignores the leading `@` the wire carries.
    #[must_use]
    pub fn parameter(&self, name: &str) -> Option<&RpcParameter> {
        let wanted = name.trim_start_matches('@');
        self.parameters.iter().find(|parameter| {
            parameter
                .name
                .trim_start_matches('@')
                .eq_ignore_ascii_case(wanted)
        })
    }
}

/// Parses an RPC payload.
pub fn parse(payload: &[u8]) -> Result<RpcRequest> {
    let mut reader = Reader::new(payload);

    // TDS 7.2+ prefixes the request with an AllHeaders block whose first
    // `u32` is the block's total length and whose second is the transaction
    // descriptor header length (always total - 8).
    if reader.remaining() >= 8 {
        let first = u32::from_le_bytes(reader.array("all headers length")?);
        let second = u32::from_le_bytes(
            payload
                .get(4..8)
                .and_then(|slice| <[u8; 4]>::try_from(slice).ok())
                .ok_or_else(|| TdsError::malformed("rpc", "truncated header block"))?,
        );
        let looks_like_headers = first >= 8
            && usize::try_from(first).is_ok_and(|len| len <= payload.len())
            && second.checked_add(4) == Some(first);
        if looks_like_headers {
            // `first` counts from the start of the payload; four of those
            // bytes were the length itself.
            let skip = usize::try_from(first).unwrap_or(0).saturating_sub(4);
            let _ = reader.bytes(skip, "rpc headers")?;
        } else {
            // Rewind: it was actually the procedure id/name.
            reader = Reader::new(payload);
        }
    }

    // Two encodings appear on the wire. `tedious` (and SQL Server's own
    // numeric form) writes `0xFFFF` followed by a procedure id; for a named
    // procedure it writes the `US_VARCHAR` name directly. A bare id such as
    // `10` (`sp_executesql`) is distinguished from a name length by the option
    // flags that must follow it.
    let procedure = reader.u16_le("rpc procedure")?;
    let target = if procedure == 0xFFFF {
        RpcTarget::System(reader.u16_le("rpc procedure id")?)
    } else if procedure <= 16 && reader.peek_u16_le() == Some(0) {
        RpcTarget::System(procedure)
    } else {
        RpcTarget::Named(reader.us_varchar_chars(usize::from(procedure), "rpc procedure name")?)
    };
    let option_flags = reader.u16_le("rpc option flags")?;

    let mut parameters = Vec::new();
    while reader.remaining() > 0 {
        let name = reader.b_varchar("rpc parameter name")?;
        let status = reader.u8("rpc parameter status")?;

        if status & 0x02 != 0 {
            // DEFAULT_VALUE: no value bytes follow.
            parameters.push(RpcParameter {
                name,
                status,
                declared: SqlType::NVarChar { length: 0 },
                value: noelle_types::SqlValue::Null,
            });
            continue;
        }

        // An OUTPUT-only parameter at the very end of the list carries no
        // input value.
        if reader.remaining() == 0 && status & 0x01 != 0 {
            parameters.push(RpcParameter {
                name,
                status,
                declared: SqlType::NVarChar { length: 0 },
                value: noelle_types::SqlValue::Null,
            });
            continue;
        }

        let (declared, value) = read_typed_value(&mut reader)?;
        parameters.push(RpcParameter {
            name,
            status,
            declared,
            value,
        });
    }

    Ok(RpcRequest {
        target,
        option_flags,
        parameters,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{write_type_info, write_value};
    use noelle_types::SqlValue;

    #[test]
    fn parses_sp_executesql_with_one_parameter() {
        let mut payload = Vec::new();
        // AllHeaders: total 22, txn header 18, type 2, descriptor, outstanding.
        payload.extend_from_slice(&22_u32.to_le_bytes());
        payload.extend_from_slice(&18_u32.to_le_bytes());
        payload.extend_from_slice(&2_u16.to_le_bytes());
        payload.extend_from_slice(&[0_u8; 8]);
        payload.extend_from_slice(&1_u32.to_le_bytes());
        // ProcID 10.
        payload.extend_from_slice(&10_u16.to_le_bytes());
        payload.extend_from_slice(&0_u16.to_le_bytes());

        // @statement nvarchar(max)
        payload.push(9);
        for unit in "statement".encode_utf16() {
            payload.extend_from_slice(&unit.to_le_bytes());
        }
        payload.push(0);
        write_type_info(
            &mut payload,
            SqlType::NVarChar {
                length: noelle_types::MAX_LENGTH,
            },
            true,
        );
        write_value(
            &mut payload,
            SqlType::NVarChar {
                length: noelle_types::MAX_LENGTH,
            },
            true,
            &SqlValue::String("SELECT @p1".to_owned()),
        );

        // @p1 int
        payload.push(2);
        for unit in "p1".encode_utf16() {
            payload.extend_from_slice(&unit.to_le_bytes());
        }
        payload.push(0);
        write_type_info(&mut payload, SqlType::Int, true);
        write_value(&mut payload, SqlType::Int, true, &SqlValue::Int(5));

        let request = parse(&payload).unwrap();
        assert_eq!(request.target, RpcTarget::System(proc_id::SP_EXECUTESQL));
        assert_eq!(
            request.parameter("statement").unwrap().value,
            SqlValue::String("SELECT @p1".to_owned())
        );
        assert_eq!(request.parameter("@p1").unwrap().value, SqlValue::Int(5));
    }
}
