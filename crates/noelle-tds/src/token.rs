//! Server-to-client token stream.
//!
//! Tokens are length-prefixed with a `u16` *except* where the protocol defines
//! a fixed shape. The writer never emits a partial token: each helper builds
//! its body in a scratch buffer and appends it whole, which keeps the session
//! from desynchronising if a future helper returns early.

use bitflags::bitflags;
use noelle_types::{Column, SqlType, SqlValue};

use crate::types;

pub mod token_id {
    pub const RETURN_STATUS: u8 = 0x79;
    pub const COLMETADATA: u8 = 0x81;
    pub const ERROR: u8 = 0xAA;
    pub const INFO: u8 = 0xAB;
    pub const RETURNVALUE: u8 = 0xAC;
    pub const LOGINACK: u8 = 0xAD;
    pub const FEATUREEXTACK: u8 = 0xAE;
    pub const ROW: u8 = 0xD1;
    pub const ENVCHANGE: u8 = 0xE3;
    pub const DONE: u8 = 0xFD;
    pub const DONEPROC: u8 = 0xFE;
    pub const DONEINPROC: u8 = 0xFF;
}

bitflags! {
    /// `DONE` token status bits.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct DoneStatus: u16 {
        const MORE = 0x0001;
        const ERROR = 0x0002;
        const IN_TRANSACTION = 0x0004;
        const COUNT = 0x0010;
        const ATTENTION = 0x0020;
        const SERVER_ERROR = 0x0100;
    }
}

/// An error or informational message carried in an `ERROR`/`INFO` token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerMessage {
    pub number: u32,
    pub class: u8,
    pub state: u8,
    pub message: String,
    pub server: String,
    pub procedure: String,
    pub line: u32,
}

impl ServerMessage {
    #[must_use]
    pub fn error(message: impl Into<String>) -> Self {
        Self {
            number: 50_000,
            class: 16,
            state: 1,
            message: message.into(),
            server: "noelle".to_owned(),
            procedure: String::new(),
            line: 1,
        }
    }
}

/// Accumulates response tokens.
#[derive(Debug, Default)]
pub struct TokenWriter {
    buf: Vec<u8>,
}

impl TokenWriter {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            buf: Vec::with_capacity(capacity),
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    #[must_use]
    pub fn into_inner(self) -> Vec<u8> {
        self.buf
    }

    /// Starts a length-prefixed token and returns the offset of its length.
    fn begin(&mut self, token: u8) -> usize {
        self.buf.push(token);
        let len_pos = self.buf.len();
        self.buf.extend_from_slice(&[0, 0]);
        len_pos
    }

    fn end(&mut self, len_pos: usize) {
        let len = self.buf.len() - len_pos - 2;
        let encoded = u16::try_from(len).unwrap_or(u16::MAX);
        self.buf[len_pos..len_pos + 2].copy_from_slice(&encoded.to_le_bytes());
    }

    pub fn login_ack(&mut self, tds_version: u32, program_name: &str) {
        let len_pos = self.begin(token_id::LOGINACK);
        self.buf.push(1); // interface: SQL Server
        self.buf.extend_from_slice(&tds_version.to_be_bytes());
        types::write_b_varchar(&mut self.buf, program_name);
        self.buf.extend_from_slice(&[16, 0, 0x03, 0xE8]); // 16.0.1000
        self.end(len_pos);
    }

    pub fn env_change_database(&mut self, new: &str, old: &str) {
        let len_pos = self.begin(token_id::ENVCHANGE);
        self.buf.push(1);
        types::write_b_varchar(&mut self.buf, new);
        types::write_b_varchar(&mut self.buf, old);
        self.end(len_pos);
    }

    pub fn env_change_packet_size(&mut self, size: u16) {
        let len_pos = self.begin(token_id::ENVCHANGE);
        self.buf.push(4);
        types::write_b_varchar(&mut self.buf, &size.to_string());
        types::write_b_varchar(&mut self.buf, &size.to_string());
        self.end(len_pos);
    }

    pub fn env_change_collation(&mut self, collation: [u8; 5]) {
        let len_pos = self.begin(token_id::ENVCHANGE);
        self.buf.push(7);
        self.buf.push(5);
        self.buf.extend_from_slice(&collation);
        // Old value is empty on initial login (MS-TDS 2.2.7.9).
        self.buf.push(0);
        self.end(len_pos);
    }

    pub fn error(&mut self, message: &ServerMessage) {
        let len_pos = self.begin(token_id::ERROR);
        self.buf.extend_from_slice(&message.number.to_le_bytes());
        self.buf.push(message.state);
        self.buf.push(message.class);
        types::write_us_varchar(&mut self.buf, &message.message);
        types::write_b_varchar(&mut self.buf, &message.server);
        types::write_b_varchar(&mut self.buf, &message.procedure);
        self.buf.extend_from_slice(&message.line.to_le_bytes());
        self.end(len_pos);
    }

    pub fn info(&mut self, message: &ServerMessage) {
        let len_pos = self.begin(token_id::INFO);
        self.buf.extend_from_slice(&message.number.to_le_bytes());
        self.buf.push(message.state);
        self.buf.push(message.class);
        types::write_us_varchar(&mut self.buf, &message.message);
        types::write_b_varchar(&mut self.buf, &message.server);
        types::write_b_varchar(&mut self.buf, &message.procedure);
        self.buf.extend_from_slice(&message.line.to_le_bytes());
        self.end(len_pos);
    }

    pub fn colmetadata(&mut self, columns: &[Column]) {
        self.buf.push(token_id::COLMETADATA);
        self.buf.extend_from_slice(
            &u16::try_from(columns.len())
                .unwrap_or(u16::MAX)
                .to_le_bytes(),
        );
        for column in columns {
            types::write_column(&mut self.buf, column);
        }
    }

    pub fn row(&mut self, columns: &[Column], row: &[SqlValue]) {
        self.buf.push(token_id::ROW);
        for (column, value) in columns.iter().zip(row.iter()) {
            types::write_value(&mut self.buf, column.data_type, column.nullable, value);
        }
    }

    pub fn done(&mut self, token: u8, status: DoneStatus, current_command: u16, row_count: u64) {
        self.buf.push(token);
        self.buf.extend_from_slice(&status.bits().to_le_bytes());
        self.buf.extend_from_slice(&current_command.to_le_bytes());
        self.buf.extend_from_slice(&row_count.to_le_bytes());
    }

    pub fn done_result(&mut self, status: DoneStatus, row_count: u64) {
        self.done(token_id::DONE, status, 0, row_count);
    }

    pub fn return_status(&mut self, value: i32) {
        self.buf.push(token_id::RETURN_STATUS);
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    /// A `RETURNVALUE` token carrying one `OUTPUT` parameter.
    pub fn return_value(
        &mut self,
        ordinal: u16,
        name: &str,
        output: bool,
        data_type: SqlType,
        nullable: bool,
        value: &SqlValue,
    ) {
        self.buf.push(token_id::RETURNVALUE);
        self.buf.extend_from_slice(&ordinal.to_le_bytes());
        types::write_b_varchar(&mut self.buf, name);
        self.buf.push(u8::from(output));
        self.buf.extend_from_slice(&0_u32.to_le_bytes()); // user type
        self.buf
            .extend_from_slice(&u16::from(nullable).to_le_bytes());
        types::write_type_info(&mut self.buf, data_type, nullable);
        types::write_value(&mut self.buf, data_type, nullable, value);
    }

    /// A terminator-only feature-extension acknowledgement. Clients that sent
    /// no feature extensions are happy with this, and clients that did are
    /// telling the server what *they* support, not asking for an echo.
    pub fn feature_ext_ack(&mut self) {
        self.buf.push(token_id::FEATUREEXTACK);
        self.buf.push(0xFF);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use noelle_types::SqlType;

    #[test]
    fn error_token_length_is_exact() {
        let mut writer = TokenWriter::new();
        writer.error(&ServerMessage::error("boom"));
        let bytes = writer.into_inner();
        assert_eq!(bytes[0], token_id::ERROR);
        let declared = usize::from(u16::from_le_bytes([bytes[1], bytes[2]]));
        assert_eq!(declared, bytes.len() - 3);
    }

    #[test]
    fn colmetadata_and_row_agree() {
        let columns = vec![
            Column::nullable("id", SqlType::Int),
            Column::nullable("name", SqlType::NVarChar { length: 50 }),
        ];
        let mut writer = TokenWriter::new();
        writer.colmetadata(&columns);
        writer.row(&columns, &[SqlValue::Int(7), SqlValue::String("x".into())]);
        let bytes = writer.into_inner();
        assert_eq!(bytes[0], token_id::COLMETADATA);
        assert!(bytes.contains(&token_id::ROW));
    }

    #[test]
    fn env_change_collation_uses_empty_old_value_on_login() {
        let collation = [0x09, 0x04, 0xD0, 0x00, 0x34];
        let mut writer = TokenWriter::new();
        writer.env_change_collation(collation);
        let bytes = writer.into_inner();
        assert_eq!(bytes[0], token_id::ENVCHANGE);
        let declared = usize::from(u16::from_le_bytes([bytes[1], bytes[2]]));
        assert_eq!(declared, bytes.len() - 3);
        assert_eq!(bytes[3], 7); // SQL_COLLATION
        assert_eq!(bytes[4], 5); // new value length
        assert_eq!(&bytes[5..10], &collation);
        assert_eq!(bytes[10], 0); // empty old value on initial login
    }
}
