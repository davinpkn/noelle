//! TDS type metadata and value encoding.
//!
//! SQL Server has two encodings for the same logical type: a *fixed* token
//! (`INT4`, `DATETIME`, …) used when a column is `NOT NULL`, and a *nullable*
//! token (`INTN`, `DATETIMN`, …) that prefixes the value with its byte length.
//! Tests in `noelle-types` cover the logical values; the round-trip tests
//! here cover the wire layout.

use chrono::{NaiveDate, NaiveDateTime, NaiveTime, Timelike};
use noelle_types::{Column, MAX_LENGTH, Money, SqlType, SqlValue};
use rust_decimal::Decimal;
use uuid::Uuid;

use crate::error::{Result, TdsError};

pub mod type_id {
    pub const GUIDN: u8 = 0x24;
    pub const INTN: u8 = 0x26;
    pub const DATEN: u8 = 0x28;
    pub const TIMEN: u8 = 0x29;
    pub const DATETIME2N: u8 = 0x2A;
    pub const DATETIMEOFFSETN: u8 = 0x2B;
    pub const INT1: u8 = 0x30;
    pub const BIT: u8 = 0x32;
    pub const INT2: u8 = 0x34;
    pub const INT4: u8 = 0x38;
    pub const DATETIM4: u8 = 0x3A;
    pub const FLT4: u8 = 0x3B;
    pub const MONEY: u8 = 0x3C;
    pub const DATETIME: u8 = 0x3D;
    pub const FLT8: u8 = 0x3E;
    pub const BITN: u8 = 0x68;
    pub const DECIMALN: u8 = 0x6A;
    pub const NUMERICN: u8 = 0x6C;
    pub const FLTN: u8 = 0x6D;
    pub const MONEYN: u8 = 0x6E;
    pub const DATETIMN: u8 = 0x6F;
    pub const MONEY4: u8 = 0x7A;
    pub const INT8: u8 = 0x7F;
    pub const BIGVARBIN: u8 = 0xA5;
    pub const BIGVARCHAR: u8 = 0xA7;
    pub const BIGBINARY: u8 = 0xAD;
    pub const BIGCHAR: u8 = 0xAF;
    pub const NVARCHAR: u8 = 0xE7;
    pub const NCHAR: u8 = 0xEF;
    pub const XML: u8 = 0xF1;
}

/// Collation `SQL_Latin1_General_CP1_CI_AS` (LCID 1033, sort id 52). The
/// parameter corpus relies on this exact collation for accent-insensitive
/// comparisons; the codec only needs to advertise it.
pub const COLLATION_LATIN1_CI_AS: [u8; 5] = [0x09, 0x04, 0xD0, 0x00, 0x34];

/// TDS `DATE` epoch is 0001-01-01; `DATETIME`/`SMALLDATETIME` use 1900-01-01.
fn date_epoch() -> NaiveDate {
    NaiveDate::from_ymd_opt(1, 1, 1).expect("0001-01-01 is valid")
}

fn datetime_epoch() -> NaiveDate {
    NaiveDate::from_ymd_opt(1900, 1, 1).expect("1900-01-01 is valid")
}

/// Writes a column's `TYPE_INFO` block.
pub fn write_type_info(buf: &mut Vec<u8>, data_type: SqlType, nullable: bool) {
    match data_type {
        SqlType::TinyInt => {
            if nullable {
                buf.push(type_id::INTN);
                buf.push(1);
            } else {
                buf.push(type_id::INT1);
            }
        }
        SqlType::SmallInt => {
            if nullable {
                buf.push(type_id::INTN);
                buf.push(2);
            } else {
                buf.push(type_id::INT2);
            }
        }
        SqlType::Int => {
            if nullable {
                buf.push(type_id::INTN);
                buf.push(4);
            } else {
                buf.push(type_id::INT4);
            }
        }
        SqlType::BigInt => {
            if nullable {
                buf.push(type_id::INTN);
                buf.push(8);
            } else {
                buf.push(type_id::INT8);
            }
        }
        SqlType::Bit => {
            if nullable {
                buf.push(type_id::BITN);
                buf.push(1);
            } else {
                buf.push(type_id::BIT);
            }
        }
        SqlType::Real => {
            if nullable {
                buf.push(type_id::FLTN);
                buf.push(4);
            } else {
                buf.push(type_id::FLT4);
            }
        }
        SqlType::Float => {
            if nullable {
                buf.push(type_id::FLTN);
                buf.push(8);
            } else {
                buf.push(type_id::FLT8);
            }
        }
        SqlType::Money => {
            if nullable {
                buf.push(type_id::MONEYN);
                buf.push(8);
            } else {
                buf.push(type_id::MONEY);
            }
        }
        SqlType::SmallMoney => {
            if nullable {
                buf.push(type_id::MONEYN);
                buf.push(4);
            } else {
                buf.push(type_id::MONEY4);
            }
        }
        SqlType::Decimal { precision, scale } => {
            buf.push(type_id::DECIMALN);
            buf.push(u8::try_from(noelle_types::value::decimal_wire_len(precision)).unwrap_or(17));
            buf.push(precision);
            buf.push(scale);
        }
        SqlType::Date => buf.push(type_id::DATEN),
        SqlType::Time { scale } => {
            buf.push(type_id::TIMEN);
            buf.push(scale);
        }
        SqlType::DateTime2 { scale } => {
            buf.push(type_id::DATETIME2N);
            buf.push(scale);
        }
        SqlType::DateTime => {
            if nullable {
                buf.push(type_id::DATETIMN);
                buf.push(8);
            } else {
                buf.push(type_id::DATETIME);
            }
        }
        SqlType::SmallDateTime => {
            if nullable {
                buf.push(type_id::DATETIMN);
                buf.push(4);
            } else {
                buf.push(type_id::DATETIM4);
            }
        }
        SqlType::UniqueIdentifier => {
            buf.push(type_id::GUIDN);
            buf.push(16);
        }
        SqlType::Char { length } => {
            buf.push(type_id::BIGCHAR);
            write_max_length(buf, length);
            buf.extend_from_slice(&COLLATION_LATIN1_CI_AS);
        }
        SqlType::VarChar { length } => {
            buf.push(type_id::BIGVARCHAR);
            write_max_length(buf, length);
            buf.extend_from_slice(&COLLATION_LATIN1_CI_AS);
        }
        SqlType::NChar { length } => {
            buf.push(type_id::NCHAR);
            write_unicode_max_length(buf, length);
            buf.extend_from_slice(&COLLATION_LATIN1_CI_AS);
        }
        SqlType::NVarChar { length } => {
            buf.push(type_id::NVARCHAR);
            write_unicode_max_length(buf, length);
            buf.extend_from_slice(&COLLATION_LATIN1_CI_AS);
        }
        SqlType::Binary { length } => {
            buf.push(type_id::BIGBINARY);
            write_max_length(buf, length);
        }
        SqlType::VarBinary { length } => {
            buf.push(type_id::BIGVARBIN);
            write_max_length(buf, length);
        }
        SqlType::Xml => {
            buf.push(type_id::XML);
            buf.push(0); // no schema
            buf.push(0); // empty schema name
        }
        // A `geography` value is a CLR UDT on SQL Server. noelle documents a
        // text fallback instead of the UDT encoding: the column is advertised
        // as `nvarchar(max)` and the value as `POINT(lon lat)`. See
        // `docs/COMPATIBILITY.md`.
        SqlType::Geography => {
            buf.push(type_id::NVARCHAR);
            write_unicode_max_length(buf, MAX_LENGTH);
            buf.extend_from_slice(&COLLATION_LATIN1_CI_AS);
        }
    }
}

fn write_max_length(buf: &mut Vec<u8>, length: u16) {
    buf.extend_from_slice(&length.to_le_bytes());
}

/// Unicode `MAXLEN` is in bytes, but `nvarchar(max)` keeps the `0xFFFF`
/// sentinel instead of doubling it.
fn write_unicode_max_length(buf: &mut Vec<u8>, length: u16) {
    let encoded = if length == MAX_LENGTH {
        MAX_LENGTH
    } else {
        length.saturating_mul(2).max(2)
    };
    buf.extend_from_slice(&encoded.to_le_bytes());
}

/// Writes one value using the encoding implied by its `TYPE_INFO`.
pub fn write_value(buf: &mut Vec<u8>, data_type: SqlType, nullable: bool, value: &SqlValue) {
    match data_type {
        SqlType::TinyInt
        | SqlType::SmallInt
        | SqlType::Int
        | SqlType::BigInt
        | SqlType::Bit
        | SqlType::Real
        | SqlType::Float
        | SqlType::Money
        | SqlType::SmallMoney
        | SqlType::DateTime
        | SqlType::SmallDateTime => {
            if nullable {
                if value.is_null() {
                    buf.push(0);
                    return;
                }
                buf.push(fixed_len(data_type));
            }
            write_fixed_value(buf, data_type, value);
        }
        SqlType::Decimal { precision, scale } => {
            let len = u8::try_from(noelle_types::value::decimal_wire_len(precision)).unwrap_or(17);
            match value {
                SqlValue::Null => buf.push(0),
                other => {
                    buf.push(len);
                    write_decimal(buf, other, scale, len);
                }
            }
        }
        SqlType::Date | SqlType::Time { .. } | SqlType::DateTime2 { .. } => {
            let len = temporal_len(data_type);
            match value {
                SqlValue::Null => buf.push(0),
                other => {
                    buf.push(len);
                    match data_type {
                        SqlType::Date => write_date(buf, other),
                        SqlType::Time { scale } => write_time(buf, other, scale),
                        SqlType::DateTime2 { scale } => write_datetime2(buf, other, scale),
                        _ => {}
                    }
                }
            }
        }
        SqlType::UniqueIdentifier => match value {
            SqlValue::Null => buf.push(0),
            other => {
                buf.push(16);
                buf.extend_from_slice(&guid_bytes(other));
            }
        },
        SqlType::Char { length }
        | SqlType::VarChar { length }
        | SqlType::NChar { length }
        | SqlType::NVarChar { length }
        | SqlType::Binary { length }
        | SqlType::VarBinary { length } => {
            write_byte_string(buf, data_type, length, value);
        }
        SqlType::Xml => match value {
            SqlValue::Null => write_plp_null(buf),
            other => write_plp(buf, xml_text(other).as_bytes()),
        },
        SqlType::Geography => match value {
            SqlValue::Null => write_plp_null(buf),
            other => write_byte_string(
                buf,
                SqlType::NVarChar { length: MAX_LENGTH },
                MAX_LENGTH,
                &SqlValue::String(geography_text(other)),
            ),
        },
    }
}

fn fixed_len(data_type: SqlType) -> u8 {
    match data_type {
        SqlType::TinyInt | SqlType::Bit => 1,
        SqlType::SmallInt => 2,
        SqlType::Int | SqlType::Real | SqlType::SmallMoney | SqlType::SmallDateTime => 4,
        SqlType::BigInt | SqlType::Float | SqlType::Money | SqlType::DateTime => 8,
        _ => 0,
    }
}

fn write_fixed_value(buf: &mut Vec<u8>, data_type: SqlType, value: &SqlValue) {
    match (data_type, value) {
        (_, SqlValue::Null) => {} // caller used the nullable form with length 0
        (SqlType::TinyInt, SqlValue::TinyInt(v)) => buf.push(*v),
        (SqlType::SmallInt, SqlValue::SmallInt(v)) => buf.extend_from_slice(&v.to_le_bytes()),
        (SqlType::Int, SqlValue::Int(v)) => buf.extend_from_slice(&v.to_le_bytes()),
        (SqlType::BigInt, SqlValue::BigInt(v)) => buf.extend_from_slice(&v.to_le_bytes()),
        (SqlType::Bit, SqlValue::Bit(v)) => buf.push(u8::from(*v)),
        (SqlType::Real, SqlValue::Real(v)) => buf.extend_from_slice(&v.to_le_bytes()),
        (SqlType::Float, SqlValue::Float(v)) => buf.extend_from_slice(&v.to_le_bytes()),
        (SqlType::Money, SqlValue::Money(v)) => write_money(buf, v.0),
        (SqlType::SmallMoney, SqlValue::Money(v)) => {
            let scaled = v.0 / 10_000;
            buf.extend_from_slice(&i32::try_from(scaled).unwrap_or(0).to_le_bytes());
        }
        (SqlType::DateTime, SqlValue::DateTime(v)) => write_datetime(buf, *v),
        (SqlType::SmallDateTime, SqlValue::DateTime(v)) => write_smalldatetime(buf, *v),
        (expected, other) => {
            // A binder bug rather than a wire-format question. Keep the frame
            // valid by writing the canonical zero; a panic here would drop the
            // connection of a client that only asked a question.
            let _ = (expected, other);
            let len = usize::from(fixed_len(data_type));
            buf.extend(std::iter::repeat_n(0_u8, len));
        }
    }
}

fn write_money(buf: &mut Vec<u8>, value: i64) {
    let high = u32::try_from(value >> 32).unwrap_or(0);
    let low = (value & 0xFFFF_FFFF) as u32;
    buf.extend_from_slice(&high.to_le_bytes());
    buf.extend_from_slice(&low.to_le_bytes());
}

fn write_datetime(buf: &mut Vec<u8>, value: NaiveDateTime) {
    let mut days = value
        .date()
        .signed_duration_since(datetime_epoch())
        .num_days();
    let seconds = i64::from(value.num_seconds_from_midnight());
    let mut ticks =
        (seconds * 300) + (i64::from(value.nanosecond()) * 300 + 500_000_000) / 1_000_000_000;
    if ticks >= 300 * 86_400 {
        days += 1;
        ticks -= 300 * 86_400;
    }
    buf.extend_from_slice(&i32::try_from(days).unwrap_or(0).to_le_bytes());
    buf.extend_from_slice(&u32::try_from(ticks).unwrap_or(0).to_le_bytes());
}

fn write_smalldatetime(buf: &mut Vec<u8>, value: NaiveDateTime) {
    let days = value
        .date()
        .signed_duration_since(datetime_epoch())
        .num_days();
    let minutes = value.hour() * 60 + value.minute();
    buf.extend_from_slice(&u16::try_from(days).unwrap_or(0).to_le_bytes());
    buf.extend_from_slice(&u16::try_from(minutes).unwrap_or(0).to_le_bytes());
}

fn make_naive_date(days: i64) -> Option<NaiveDate> {
    date_epoch().checked_add_signed(chrono::TimeDelta::days(days))
}

fn write_date(buf: &mut Vec<u8>, value: &SqlValue) {
    // The row already carries the declared length, so a value of the wrong
    // variant must still occupy its three bytes; returning early would
    // truncate the frame.
    let date = match value {
        SqlValue::Date(date) => *date,
        SqlValue::DateTime(datetime) => datetime.date(),
        _ => {
            buf.extend_from_slice(&[0, 0, 0]);
            return;
        }
    };
    let days = date.signed_duration_since(date_epoch()).num_days();
    let bytes = i32::try_from(days).unwrap_or(0).to_le_bytes();
    buf.extend_from_slice(&bytes[..3]);
}

fn write_time(buf: &mut Vec<u8>, value: &SqlValue, scale: u8) {
    let time = match value {
        SqlValue::Time(time) => *time,
        SqlValue::DateTime(datetime) => datetime.time(),
        _ => NaiveTime::MIN,
    };
    write_scaled_time(buf, time, scale);
}

fn write_datetime2(buf: &mut Vec<u8>, value: &SqlValue, scale: u8) {
    let datetime = match value {
        SqlValue::DateTime(datetime) => *datetime,
        SqlValue::Date(date) => date.and_hms_opt(0, 0, 0).unwrap_or_default(),
        _ => chrono::DateTime::UNIX_EPOCH.naive_utc(),
    };
    write_scaled_time(buf, datetime.time(), scale);
    let days = datetime
        .date()
        .signed_duration_since(date_epoch())
        .num_days();
    let bytes = i32::try_from(days).unwrap_or(0).to_le_bytes();
    buf.extend_from_slice(&bytes[..3]);
}

fn write_scaled_time(buf: &mut Vec<u8>, time: NaiveTime, scale: u8) {
    let len = usize::from(time_len(scale));
    let mut units = u64::from(time.num_seconds_from_midnight()) * 10_u64.pow(u32::from(scale))
        + u64::from(time.nanosecond()) / 10_u64.pow(9 - u32::from(scale));
    let truncated: Vec<u8> = (0..len)
        .map(|_| {
            let byte = (units & 0xFF) as u8;
            units >>= 8;
            byte
        })
        .collect();
    buf.extend_from_slice(&truncated);
}

fn time_len(scale: u8) -> u8 {
    match scale {
        0..=2 => 3,
        3..=4 => 4,
        _ => 5,
    }
}

fn temporal_len(data_type: SqlType) -> u8 {
    match data_type {
        SqlType::Date => 3,
        SqlType::Time { scale } => time_len(scale),
        SqlType::DateTime2 { scale } => time_len(scale) + 3,
        _ => 0,
    }
}

fn write_decimal(buf: &mut Vec<u8>, value: &SqlValue, scale: u8, len: u8) {
    let decimal = match value {
        SqlValue::Decimal(decimal) => *decimal,
        SqlValue::TinyInt(v) => Decimal::from(*v),
        SqlValue::SmallInt(v) => Decimal::from(*v),
        SqlValue::Int(v) => Decimal::from(*v),
        SqlValue::BigInt(v) => Decimal::from(*v),
        other => {
            let _ = other;
            Decimal::ZERO
        }
    };
    // The wire carries the integer `value × 10^scale`. A value with more
    // fractional digits than its column rounds to the column's scale, as
    // SQL Server's conversion does; one with fewer is padded with zeros.
    // `Decimal` stops at scale 28, so wider scales are padded on the integer.
    let target = u32::from(scale);
    let mut rescaled = decimal.round_dp_with_strategy(
        target.min(28),
        rust_decimal::RoundingStrategy::MidpointAwayFromZero,
    );
    rescaled.rescale(target.min(28));
    let mantissa = rescaled
        .mantissa()
        .unsigned_abs()
        .saturating_mul(10_u128.saturating_pow(target.saturating_sub(28)));
    // TDS DECIMALN sign byte: 1 = positive, 0 = negative.
    buf.push(if rescaled.is_sign_negative() { 0 } else { 1 });
    let magnitude_bytes = usize::from(len).saturating_sub(1);
    let mut remaining = mantissa;
    for _ in 0..magnitude_bytes {
        buf.push((remaining & 0xFF) as u8);
        remaining >>= 8;
    }
}

fn write_byte_string(buf: &mut Vec<u8>, data_type: SqlType, length: u16, value: &SqlValue) {
    let is_unicode = matches!(data_type, SqlType::NChar { .. } | SqlType::NVarChar { .. });
    let max_bytes = if is_unicode {
        u32::from(length) * 2
    } else {
        u32::from(length)
    };

    let payload = match value {
        SqlValue::Null => {
            write_variable_length_null(buf, length);
            return;
        }
        SqlValue::String(text) | SqlValue::Xml(text) => {
            if is_unicode {
                text.encode_utf16().flat_map(u16::to_le_bytes).collect()
            } else {
                let (encoded, _, _) = encoding_rs::WINDOWS_1252.encode(text);
                encoded.into_owned()
            }
        }
        SqlValue::Binary(bytes) => bytes.clone(),
        other => {
            let _ = other;
            Vec::new()
        }
    };

    if length == MAX_LENGTH {
        write_plp(buf, &payload);
    } else {
        // Every character and binary type this writer emits uses the TDS 7.2
        // "big" type ids (`BIGVARCHAR`, `BIGCHAR`, `BIGVARBINARY`, `NVARCHAR`,
        // `NCHAR`), whose length prefix is always two bytes. The one-byte form
        // belongs to the legacy `VARCHAR`/`CHAR` ids, which are never emitted.
        let _ = max_bytes;
        buf.extend_from_slice(
            &u16::try_from(payload.len().min(65_535))
                .unwrap_or(65_535)
                .to_le_bytes(),
        );
        buf.extend_from_slice(&payload);
    }
}

fn write_variable_length_null(buf: &mut Vec<u8>, length: u16) {
    if length == MAX_LENGTH {
        write_plp_null(buf);
        return;
    }
    // The "big" type ids always carry a two-byte length; `0xFFFF` is NULL.
    buf.extend_from_slice(&0xFFFF_u16.to_le_bytes());
}

fn write_plp_null(buf: &mut Vec<u8>) {
    buf.extend_from_slice(&u64::MAX.to_le_bytes());
}

fn write_plp(buf: &mut Vec<u8>, payload: &[u8]) {
    buf.extend_from_slice(
        &u64::try_from(payload.len())
            .unwrap_or(u64::MAX)
            .to_le_bytes(),
    );
    // The chunk list is always present, even for an empty value: drivers read
    // a 32-bit chunk length before they see the zero terminator.
    if !payload.is_empty() {
        buf.extend_from_slice(
            &u32::try_from(payload.len())
                .unwrap_or(u32::MAX)
                .to_le_bytes(),
        );
        buf.extend_from_slice(payload);
    }
    buf.extend_from_slice(&0_u32.to_le_bytes());
}

fn guid_bytes(value: &SqlValue) -> [u8; 16] {
    let uuid = match value {
        SqlValue::Guid(uuid) => *uuid,
        other => {
            let _ = other;
            Uuid::nil()
        }
    };
    let mut bytes = *uuid.as_bytes();
    bytes[0..4].reverse();
    bytes[4..6].reverse();
    bytes[6..8].reverse();
    bytes
}

fn xml_text(value: &SqlValue) -> String {
    match value {
        SqlValue::Xml(text) | SqlValue::String(text) => text.clone(),
        other => {
            let _ = other;
            String::new()
        }
    }
}

/// The documented text fallback for a `geography` column: `POINT(lon lat)`.
fn geography_text(value: &SqlValue) -> String {
    match value {
        SqlValue::Geography { .. } => value.to_display_string(),
        other => {
            let _ = other;
            String::new()
        }
    }
}

/// Writes a `COLMETADATA` entry.
pub fn write_column(buf: &mut Vec<u8>, column: &Column) {
    buf.extend_from_slice(&0_u32.to_le_bytes()); // user type
    let flags: u16 = if column.nullable { 0x0001 } else { 0x0000 };
    buf.extend_from_slice(&flags.to_le_bytes());
    write_type_info(buf, column.data_type, column.nullable);
    write_b_varchar(buf, &column.name);
}

/// `US_VARCHAR`: two-byte UTF-16 character count, then UTF-16LE.
pub fn write_us_varchar(buf: &mut Vec<u8>, text: &str) {
    let units: Vec<u16> = text.encode_utf16().collect();
    buf.extend_from_slice(&u16::try_from(units.len()).unwrap_or(u16::MAX).to_le_bytes());
    for unit in &units {
        buf.extend_from_slice(&unit.to_le_bytes());
    }
}

/// `B_VARCHAR`: one-byte UTF-16 character count, then UTF-16LE.
pub fn write_b_varchar(buf: &mut Vec<u8>, text: &str) {
    let units: Vec<u16> = text.encode_utf16().collect();
    buf.push(u8::try_from(units.len()).unwrap_or(u8::MAX));
    for unit in &units {
        buf.extend_from_slice(&unit.to_le_bytes());
    }
}

// ---------------------------------------------------------------------------
// Reading (RPC parameters)
// ---------------------------------------------------------------------------

/// Little-endian cursor over a byte slice.
#[derive(Debug)]
pub struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    #[must_use]
    pub const fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    #[must_use]
    pub const fn position(&self) -> usize {
        self.pos
    }

    #[must_use]
    pub fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    pub fn u8(&mut self, context: &'static str) -> Result<u8> {
        let byte = *self
            .buf
            .get(self.pos)
            .ok_or_else(|| TdsError::malformed(context, "unexpected end of payload"))?;
        self.pos += 1;
        Ok(byte)
    }

    pub fn u16_le(&mut self, context: &'static str) -> Result<u16> {
        Ok(u16::from_le_bytes(self.array(context)?))
    }

    /// The next little-endian `u16` without consuming it.
    #[must_use]
    pub fn peek_u16_le(&self) -> Option<u16> {
        self.buf
            .get(self.pos..self.pos + 2)
            .and_then(|slice| <[u8; 2]>::try_from(slice).ok())
            .map(u16::from_le_bytes)
    }

    pub fn u16_be(&mut self, context: &'static str) -> Result<u16> {
        Ok(u16::from_be_bytes(self.array(context)?))
    }

    pub fn u32_le(&mut self, context: &'static str) -> Result<u32> {
        Ok(u32::from_le_bytes(self.array(context)?))
    }

    pub fn u64_le(&mut self, context: &'static str) -> Result<u64> {
        Ok(u64::from_le_bytes(self.array(context)?))
    }

    pub fn array<const N: usize>(&mut self, context: &'static str) -> Result<[u8; N]> {
        let end = self.pos.saturating_add(N);
        self.buf
            .get(self.pos..end)
            .and_then(|slice| <[u8; N]>::try_from(slice).ok())
            .ok_or_else(|| {
                TdsError::malformed(
                    context,
                    format!(
                        "need {N} bytes at offset {}, have {}",
                        self.pos,
                        self.remaining()
                    ),
                )
            })
            .inspect(|_| self.pos = end)
    }

    pub fn bytes(&mut self, len: usize, context: &'static str) -> Result<&'a [u8]> {
        let end = self.pos.saturating_add(len);
        let slice = self.buf.get(self.pos..end).ok_or_else(|| {
            TdsError::malformed(
                context,
                format!(
                    "need {len} bytes at offset {}, have {}",
                    self.pos,
                    self.remaining()
                ),
            )
        })?;
        self.pos = end;
        Ok(slice)
    }

    /// `B_VARCHAR` (one-byte character count).
    pub fn b_varchar(&mut self, context: &'static str) -> Result<String> {
        let chars = usize::from(self.u8(context)?);
        let bytes = self.bytes(chars * 2, context)?;
        Ok(decode_utf16le(bytes))
    }

    /// `US_VARCHAR` (two-byte character count).
    pub fn us_varchar(&mut self, context: &'static str) -> Result<String> {
        let chars = usize::from(self.u16_le(context)?);
        self.us_varchar_chars(chars, context)
    }

    /// The UTF-16 body of a `US_VARCHAR` whose length was already read.
    pub fn us_varchar_chars(&mut self, chars: usize, context: &'static str) -> Result<String> {
        let bytes = self.bytes(chars * 2, context)?;
        Ok(decode_utf16le(bytes))
    }
}

fn decode_utf16le(bytes: &[u8]) -> String {
    let (pairs, _) = bytes.as_chunks::<2>();
    let units: Vec<u16> = pairs.iter().map(|pair| u16::from_le_bytes(*pair)).collect();
    String::from_utf16_lossy(&units)
}

/// Reads a `TYPE_INFO` + value pair, as it appears in an RPC parameter list.
pub fn read_typed_value(reader: &mut Reader<'_>) -> Result<(SqlType, SqlValue)> {
    let token = reader.u8("type info")?;
    match token {
        type_id::INT1 => Ok((SqlType::TinyInt, SqlValue::TinyInt(reader.u8("tinyint")?))),
        type_id::INT2 => Ok((
            SqlType::SmallInt,
            SqlValue::SmallInt(i16::from_le_bytes(reader.array("smallint")?)),
        )),
        type_id::INT4 => Ok((
            SqlType::Int,
            SqlValue::Int(i32::from_le_bytes(reader.array("int")?)),
        )),
        type_id::INT8 => Ok((
            SqlType::BigInt,
            SqlValue::BigInt(i64::from_le_bytes(reader.array("bigint")?)),
        )),
        type_id::INTN => read_intn(reader),
        type_id::BIT => Ok((SqlType::Bit, SqlValue::Bit(reader.u8("bit")? != 0))),
        type_id::BITN => read_bitn(reader),
        type_id::FLT4 => Ok((
            SqlType::Real,
            SqlValue::Real(f32::from_le_bytes(reader.array("real")?)),
        )),
        type_id::FLT8 => Ok((
            SqlType::Float,
            SqlValue::Float(f64::from_le_bytes(reader.array("float")?)),
        )),
        type_id::FLTN => read_fltn(reader),
        type_id::MONEY => read_money(reader, 8),
        type_id::MONEY4 => read_money(reader, 4),
        type_id::MONEYN => {
            let _max_len = reader.u8("money max length")?;
            let len = reader.u8("money length")?;
            if len == 0 {
                Ok((SqlType::Money, SqlValue::Null))
            } else {
                read_money(reader, len)
            }
        }
        type_id::DECIMALN | type_id::NUMERICN => read_decimal(reader),
        type_id::DATETIME => read_datetime(reader),
        type_id::DATETIM4 => read_smalldatetime(reader),
        type_id::DATETIMN => {
            let _max_len = reader.u8("datetime max length")?;
            let len = reader.u8("datetime length")?;
            match len {
                0 => Ok((SqlType::DateTime, SqlValue::Null)),
                4 => read_smalldatetime(reader),
                8 => read_datetime(reader),
                other => Err(TdsError::malformed(
                    "datetime",
                    format!("unexpected length {other}"),
                )),
            }
        }
        type_id::DATEN => read_date(reader),
        type_id::TIMEN => read_time(reader),
        type_id::DATETIME2N => read_datetime2(reader),
        type_id::DATETIMEOFFSETN => read_datetimeoffset(reader),
        type_id::GUIDN => read_guid(reader),
        type_id::BIGVARBIN => read_bigvarbin(reader),
        type_id::BIGVARCHAR => read_bigvarchar(reader, false),
        type_id::BIGCHAR => read_bigvarchar(reader, false),
        type_id::NVARCHAR => read_bigvarchar(reader, true),
        type_id::NCHAR => read_bigvarchar(reader, true),
        type_id::XML => {
            let has_schema = reader.u8("xml schema flag")?;
            if has_schema != 0 {
                let _db = reader.b_varchar("xml schema db")?;
                let _owner = reader.b_varchar("xml schema owner")?;
                let _collection = reader.b_varchar("xml schema collection")?;
            }
            Ok((
                SqlType::Xml,
                match read_plp_string(reader)? {
                    None => SqlValue::Null,
                    Some(text) => SqlValue::Xml(text),
                },
            ))
        }
        _other => Err(TdsError::malformed(
            "rpc parameter",
            format!(
                "unrecognised type token at offset {}",
                reader.position() - 1
            ),
        )),
    }
}

fn read_intn(reader: &mut Reader<'_>) -> Result<(SqlType, SqlValue)> {
    let _max_len = reader.u8("intn max length")?;
    let len = reader.u8("intn length")?;
    Ok(match len {
        0 => (SqlType::Int, SqlValue::Null),
        1 => (SqlType::TinyInt, SqlValue::TinyInt(reader.u8("tinyint")?)),
        2 => (
            SqlType::SmallInt,
            SqlValue::SmallInt(i16::from_le_bytes(reader.array("smallint")?)),
        ),
        4 => (
            SqlType::Int,
            SqlValue::Int(i32::from_le_bytes(reader.array("int")?)),
        ),
        8 => (
            SqlType::BigInt,
            SqlValue::BigInt(i64::from_le_bytes(reader.array("bigint")?)),
        ),
        other => {
            return Err(TdsError::malformed(
                "intn",
                format!("unexpected length {other}"),
            ));
        }
    })
}

fn read_bitn(reader: &mut Reader<'_>) -> Result<(SqlType, SqlValue)> {
    let _max_len = reader.u8("bitn max length")?;
    let len = reader.u8("bitn length")?;
    if len == 0 {
        return Ok((SqlType::Bit, SqlValue::Null));
    }
    Ok((SqlType::Bit, SqlValue::Bit(reader.u8("bit")? != 0)))
}

fn read_fltn(reader: &mut Reader<'_>) -> Result<(SqlType, SqlValue)> {
    let _max_len = reader.u8("fltn max length")?;
    let len = reader.u8("fltn length")?;
    Ok(match len {
        0 => (SqlType::Float, SqlValue::Null),
        4 => (
            SqlType::Real,
            SqlValue::Real(f32::from_le_bytes(reader.array("real")?)),
        ),
        8 => (
            SqlType::Float,
            SqlValue::Float(f64::from_le_bytes(reader.array("float")?)),
        ),
        other => {
            return Err(TdsError::malformed(
                "fltn",
                format!("unexpected length {other}"),
            ));
        }
    })
}

fn read_money(reader: &mut Reader<'_>, len: u8) -> Result<(SqlType, SqlValue)> {
    if len == 0 {
        return Ok((SqlType::Money, SqlValue::Null));
    }
    if len == 4 {
        let raw = i32::from_le_bytes(reader.array("smallmoney")?);
        return Ok((
            SqlType::SmallMoney,
            SqlValue::Money(Money(i64::from(raw) * 10_000)),
        ));
    }
    let high = i64::from(reader.u32_le("money high")?);
    let low = i64::from(reader.u32_le("money low")?);
    let value = (high << 32) | low;
    Ok((SqlType::Money, SqlValue::Money(Money(value))))
}

fn read_decimal(reader: &mut Reader<'_>) -> Result<(SqlType, SqlValue)> {
    let _max_len = reader.u8("decimal max length")?;
    let precision = reader.u8("decimal precision")?;
    let scale = reader.u8("decimal scale")?;
    let len = reader.u8("decimal length")?;
    if len == 0 {
        return Ok((SqlType::Decimal { precision, scale }, SqlValue::Null));
    }
    let sign = reader.u8("decimal sign")?;
    let magnitude = reader.bytes(usize::from(len.saturating_sub(1)), "decimal value")?;
    let mut value: i128 = 0;
    for (index, byte) in magnitude.iter().enumerate() {
        value |= i128::from(*byte) << (index * 8);
    }
    let decimal =
        Decimal::from_i128_with_scale(if sign == 0 { -value } else { value }, u32::from(scale));
    Ok((
        SqlType::Decimal { precision, scale },
        SqlValue::Decimal(decimal),
    ))
}

fn read_datetime(reader: &mut Reader<'_>) -> Result<(SqlType, SqlValue)> {
    let days = i32::from_le_bytes(reader.array("datetime days")?);
    let ticks = reader.u32_le("datetime time")?;
    let date = datetime_epoch() + chrono::TimeDelta::days(i64::from(days));
    let millis = (i64::from(ticks) * 1000 + 150) / 300;
    let time = NaiveTime::from_num_seconds_from_midnight_opt(
        u32::try_from(millis / 1000).unwrap_or(0),
        u32::try_from((millis % 1000) * 1_000_000).unwrap_or(0),
    )
    .unwrap_or_else(|| NaiveTime::from_hms_opt(0, 0, 0).expect("midnight is valid"));
    Ok((
        SqlType::DateTime,
        SqlValue::DateTime(NaiveDateTime::new(date, time)),
    ))
}

fn read_smalldatetime(reader: &mut Reader<'_>) -> Result<(SqlType, SqlValue)> {
    let days = reader.u16_le("smalldatetime days")?;
    let minutes = reader.u16_le("smalldatetime minutes")?;
    let date = datetime_epoch() + chrono::TimeDelta::days(i64::from(days));
    let time = NaiveTime::from_hms_opt(u32::from(minutes) / 60, u32::from(minutes) % 60, 0)
        .unwrap_or_else(|| NaiveTime::from_hms_opt(0, 0, 0).expect("midnight is valid"));
    Ok((
        SqlType::SmallDateTime,
        SqlValue::DateTime(NaiveDateTime::new(date, time)),
    ))
}

fn read_date(reader: &mut Reader<'_>) -> Result<(SqlType, SqlValue)> {
    let len = reader.u8("date length")?;
    if len == 0 {
        return Ok((SqlType::Date, SqlValue::Null));
    }
    let raw = reader.bytes(3, "date value")?;
    let days = i32::from_le_bytes([raw[0], raw[1], raw[2], 0]);
    let date = make_naive_date(i64::from(days))
        .ok_or_else(|| TdsError::malformed("date", format!("day offset {days} is out of range")))?;
    Ok((SqlType::Date, SqlValue::Date(date)))
}

fn read_time(reader: &mut Reader<'_>) -> Result<(SqlType, SqlValue)> {
    let scale = reader.u8("time scale")?;
    let len = reader.u8("time length")?;
    if len == 0 {
        return Ok((SqlType::Time { scale }, SqlValue::Null));
    }
    let units = read_le_units(reader, usize::from(len), "time value")?;
    Ok((
        SqlType::Time { scale },
        SqlValue::Time(scaled_units_to_time(units, scale)),
    ))
}

fn read_datetime2(reader: &mut Reader<'_>) -> Result<(SqlType, SqlValue)> {
    let scale = reader.u8("datetime2 scale")?;
    // The length counts the time bytes and the three date bytes.
    let len = reader.u8("datetime2 length")?;
    if len == 0 {
        return Ok((SqlType::DateTime2 { scale }, SqlValue::Null));
    }
    let time_len = len.checked_sub(3).ok_or_else(|| {
        TdsError::malformed("datetime2", format!("length {len} is shorter than a date"))
    })?;
    let time_units = read_le_units(reader, usize::from(time_len), "datetime2 time")?;
    let raw = reader.bytes(3, "datetime2 date")?;
    let days = i32::from_le_bytes([raw[0], raw[1], raw[2], 0]);
    let date = make_naive_date(i64::from(days)).ok_or_else(|| {
        TdsError::malformed("datetime2", format!("day offset {days} is out of range"))
    })?;
    Ok((
        SqlType::DateTime2 { scale },
        SqlValue::DateTime(NaiveDateTime::new(
            date,
            scaled_units_to_time(time_units, scale),
        )),
    ))
}

/// TDS encodes datetimeoffset as UTC date/time plus signed offset minutes.
/// Binding to a datetime2 target keeps the original wall clock.
fn read_datetimeoffset(reader: &mut Reader<'_>) -> Result<(SqlType, SqlValue)> {
    let scale = reader.u8("datetimeoffset scale")?;
    let len = reader.u8("datetimeoffset length")?;
    let invalid = || TdsError::malformed("datetimeoffset", "invalid scale, length or value");
    if scale > 7 || (len != 0 && len != time_len(scale) + 5) {
        return Err(invalid());
    }
    let target = SqlType::DateTime2 { scale };
    if len == 0 {
        return Ok((target, SqlValue::Null));
    }
    let ticks = read_le_units(reader, usize::from(time_len(scale)), "datetimeoffset time")?;
    let days = read_le_units(reader, 3, "datetimeoffset days")?;
    let offset = i16::from_le_bytes(reader.array("datetimeoffset minutes")?);
    if ticks >= 86_400 * 10_u64.pow(u32::from(scale))
        || days > 3_652_058
        || !(-840..=840).contains(&offset)
    {
        return Err(invalid());
    }
    let date = make_naive_date(i64::try_from(days).map_err(|_| invalid())?).ok_or_else(invalid)?;
    let local = date
        .and_time(scaled_units_to_time(ticks, scale))
        .checked_add_signed(chrono::TimeDelta::minutes(i64::from(offset)))
        .filter(|time| (1..=9999).contains(&chrono::Datelike::year(time)))
        .ok_or_else(invalid)?;
    Ok((target, SqlValue::DateTime(local)))
}

fn read_le_units(reader: &mut Reader<'_>, len: usize, context: &'static str) -> Result<u64> {
    if len > 8 {
        return Err(TdsError::malformed(
            context,
            "time length exceeds eight bytes",
        ));
    }
    let raw = reader.bytes(len, context)?;
    let mut value = 0_u64;
    for (index, byte) in raw.iter().enumerate() {
        value |= u64::from(*byte) << (index * 8);
    }
    Ok(value)
}

fn scaled_units_to_time(units: u64, scale: u8) -> NaiveTime {
    let per_second = 10_u64.pow(u32::from(scale.min(7)));
    let seconds = units / per_second;
    let fraction = units % per_second;
    let nanos = fraction * (1_000_000_000 / per_second);
    NaiveTime::from_num_seconds_from_midnight_opt(
        u32::try_from(seconds).unwrap_or(0),
        u32::try_from(nanos).unwrap_or(0),
    )
    .unwrap_or_else(|| NaiveTime::from_hms_opt(0, 0, 0).expect("midnight is valid"))
}

fn read_guid(reader: &mut Reader<'_>) -> Result<(SqlType, SqlValue)> {
    let _max_len = reader.u8("guid max length")?;
    let len = reader.u8("guid length")?;
    if len == 0 {
        return Ok((SqlType::UniqueIdentifier, SqlValue::Null));
    }
    let raw = reader.bytes(16, "guid value")?;
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(raw);
    bytes[0..4].reverse();
    bytes[4..6].reverse();
    bytes[6..8].reverse();
    Ok((
        SqlType::UniqueIdentifier,
        SqlValue::Guid(Uuid::from_bytes(bytes)),
    ))
}

fn read_bigvarbin(reader: &mut Reader<'_>) -> Result<(SqlType, SqlValue)> {
    let max_len = reader.u16_le("varbinary max length")?;
    if max_len == u16::MAX {
        return Ok((
            SqlType::VarBinary { length: MAX_LENGTH },
            match read_plp_bytes(reader)? {
                None => SqlValue::Null,
                Some(bytes) => SqlValue::Binary(bytes),
            },
        ));
    }
    let len = read_short_length(reader, max_len)?;
    Ok(match len {
        None => (SqlType::VarBinary { length: max_len }, SqlValue::Null),
        Some(len) => (
            SqlType::VarBinary { length: max_len },
            SqlValue::Binary(reader.bytes(usize::from(len), "varbinary value")?.to_vec()),
        ),
    })
}

fn read_bigvarchar(reader: &mut Reader<'_>, unicode: bool) -> Result<(SqlType, SqlValue)> {
    let max_len = reader.u16_le("varchar max length")?;
    let _collation = reader.array::<5>("collation")?;
    let declared = if unicode {
        SqlType::NVarChar {
            length: if max_len == u16::MAX {
                MAX_LENGTH
            } else {
                max_len / 2
            },
        }
    } else {
        SqlType::VarChar { length: max_len }
    };

    if max_len == u16::MAX {
        return Ok((
            declared,
            match read_plp_bytes(reader)? {
                None => SqlValue::Null,
                Some(bytes) => decode_text(&bytes, unicode),
            },
        ));
    }

    let len = read_short_length(reader, max_len)?;
    Ok(match len {
        None => (declared, SqlValue::Null),
        Some(len) => (
            declared,
            decode_text(reader.bytes(usize::from(len), "string value")?, unicode),
        ),
    })
}

fn decode_text(bytes: &[u8], unicode: bool) -> SqlValue {
    if unicode {
        SqlValue::String(decode_utf16le(bytes))
    } else {
        let (text, _, _) = encoding_rs::WINDOWS_1252.decode(bytes);
        SqlValue::String(text.into_owned())
    }
}

fn read_short_length(reader: &mut Reader<'_>, _max_len: u16) -> Result<Option<u16>> {
    // `BIGVARCHAR`, `BIGCHAR` and `BIGVARBINARY` always use a two-byte length
    // prefix; the one-byte form belongs to the legacy `VARCHAR`/`CHAR` ids.
    let len = reader.u16_le("value length")?;
    if len == 0xFFFF {
        return Ok(None);
    }
    Ok(Some(len))
}

fn read_plp_bytes(reader: &mut Reader<'_>) -> Result<Option<Vec<u8>>> {
    let total = reader.u64_le("plp length")?;
    if total == u64::MAX {
        return Ok(None);
    }
    let mut out = Vec::new();
    loop {
        let chunk_len = reader.u32_le("plp chunk length")?;
        if chunk_len == 0 {
            break;
        }
        out.extend_from_slice(reader.bytes(chunk_len as usize, "plp chunk")?);
    }
    Ok(Some(out))
}

fn read_plp_string(reader: &mut Reader<'_>) -> Result<Option<String>> {
    Ok(read_plp_bytes(reader)?.map(|bytes| decode_utf16le(&bytes)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn round_trip_int(value: i32) -> SqlValue {
        let mut buf = Vec::new();
        write_type_info(&mut buf, SqlType::Int, true);
        write_value(&mut buf, SqlType::Int, true, &SqlValue::Int(value));
        let mut reader = Reader::new(&buf);
        let (_, decoded) = read_typed_value(&mut reader).unwrap();
        decoded
    }

    #[test]
    fn int_round_trips() {
        assert_eq!(
            round_trip_int(-2_147_483_648),
            SqlValue::Int(-2_147_483_648)
        );
        assert_eq!(round_trip_int(42), SqlValue::Int(42));
    }

    #[test]
    fn nvarchar_round_trips() {
        let mut buf = Vec::new();
        write_type_info(&mut buf, SqlType::NVarChar { length: 100 }, true);
        write_value(
            &mut buf,
            SqlType::NVarChar { length: 100 },
            true,
            &SqlValue::String("Olá Σ".to_owned()),
        );
        let mut reader = Reader::new(&buf);
        let (_, decoded) = read_typed_value(&mut reader).unwrap();
        assert_eq!(decoded, SqlValue::String("Olá Σ".to_owned()));
    }

    #[test]
    fn geography_uses_the_documented_text_fallback() {
        let mut buf = Vec::new();
        write_type_info(&mut buf, SqlType::Geography, true);
        // `nvarchar(max)` metadata, not a UDT: the column is a string to the
        // client and the value is the documented `POINT(lon lat)` text.
        assert_eq!(buf[0], type_id::NVARCHAR);
        assert_eq!(&buf[1..3], &MAX_LENGTH.to_le_bytes());
        assert_eq!(&buf[3..8], &COLLATION_LATIN1_CI_AS);
        write_value(
            &mut buf,
            SqlType::Geography,
            true,
            &SqlValue::geography_point(0.0, 1.0, 4326),
        );
        let mut reader = Reader::new(&buf);
        let (_, decoded) = read_typed_value(&mut reader).unwrap();
        assert_eq!(decoded, SqlValue::String("POINT(1 0)".to_owned()));
    }

    #[test]
    fn geography_null_is_a_plp_null() {
        let mut buf = Vec::new();
        write_type_info(&mut buf, SqlType::Geography, true);
        write_value(&mut buf, SqlType::Geography, true, &SqlValue::Null);
        let mut reader = Reader::new(&buf);
        let (data_type, decoded) = read_typed_value(&mut reader).unwrap();
        assert_eq!(data_type, SqlType::NVarChar { length: MAX_LENGTH });
        assert_eq!(decoded, SqlValue::Null);
    }

    #[test]
    fn decimal_round_trips() {
        let value = Decimal::from_str_exact("-123456.789").unwrap();
        let mut buf = Vec::new();
        write_type_info(
            &mut buf,
            SqlType::Decimal {
                precision: 18,
                scale: 3,
            },
            true,
        );
        write_value(
            &mut buf,
            SqlType::Decimal {
                precision: 18,
                scale: 3,
            },
            true,
            &SqlValue::Decimal(value),
        );
        let mut reader = Reader::new(&buf);
        let (_, decoded) = read_typed_value(&mut reader).unwrap();
        assert_eq!(decoded, SqlValue::Decimal(value));
    }

    #[test]
    fn a_decimal_wider_than_its_column_rounds_to_the_column_scale() {
        let data_type = SqlType::Decimal {
            precision: 22,
            scale: 6,
        };
        for (value, expected) in [
            ("71.428571428571", "71.428571"),
            ("-0.0000005", "-0.000001"),
            ("2.5", "2.500000"),
        ] {
            let mut buf = Vec::new();
            write_type_info(&mut buf, data_type, true);
            write_value(
                &mut buf,
                data_type,
                true,
                &SqlValue::Decimal(Decimal::from_str_exact(value).unwrap()),
            );
            let mut reader = Reader::new(&buf);
            let (_, decoded) = read_typed_value(&mut reader).unwrap();
            assert_eq!(
                decoded,
                SqlValue::Decimal(Decimal::from_str_exact(expected).unwrap()),
                "{value}"
            );
        }
    }

    #[test]
    fn datetimeoffset_rpc_values_preserve_wall_time_across_midnight() {
        for (offset, expected) in [
            (-180_i16, "0001-01-01 21:00:00"),
            (330, "0001-01-02 05:30:00"),
        ] {
            let mut bytes = vec![0x2b, 7, 10, 0, 0, 0, 0, 0, 1, 0, 0];
            bytes.extend_from_slice(&offset.to_le_bytes());
            let (ty, value) = read_typed_value(&mut Reader::new(&bytes)).unwrap();
            assert_eq!(ty, SqlType::DateTime2 { scale: 7 });
            assert_eq!(
                value,
                SqlValue::DateTime(
                    NaiveDateTime::parse_from_str(expected, "%Y-%m-%d %H:%M:%S").unwrap()
                )
            );
        }
        for bytes in [
            &[0x2b, 8, 0][..],
            &[0x2b, 7, 9],
            &[0x2b, 0, 8, 0, 0, 0, 1, 0, 0, 73, 3],
            &[0x29, 7, 9, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        ] {
            assert!(read_typed_value(&mut Reader::new(bytes)).is_err());
        }
    }

    #[test]
    fn datetime2_round_trips() {
        let value = NaiveDate::from_ymd_opt(2026, 10, 29)
            .unwrap()
            .and_hms_milli_opt(0, 11, 11, 123)
            .unwrap();
        let data_type = SqlType::DateTime2 { scale: 7 };
        let mut buf = Vec::new();
        write_type_info(&mut buf, data_type, true);
        write_value(&mut buf, data_type, true, &SqlValue::DateTime(value));
        let mut reader = Reader::new(&buf);
        let (decoded_type, decoded) = read_typed_value(&mut reader).unwrap();
        assert_eq!(decoded_type, data_type);
        assert_eq!(decoded, SqlValue::DateTime(value));
    }

    #[test]
    fn datetime_round_trips() {
        let value = NaiveDate::from_ymd_opt(2024, 2, 29)
            .unwrap()
            .and_hms_milli_opt(23, 59, 59, 997)
            .unwrap();
        let mut buf = Vec::new();
        write_type_info(&mut buf, SqlType::DateTime, true);
        write_value(
            &mut buf,
            SqlType::DateTime,
            true,
            &SqlValue::DateTime(value),
        );
        let mut reader = Reader::new(&buf);
        let (_, decoded) = read_typed_value(&mut reader).unwrap();
        assert_eq!(decoded, SqlValue::DateTime(value));
    }

    #[test]
    fn empty_max_length_string_still_has_a_chunk_terminator() {
        let mut buf = Vec::new();
        write_type_info(&mut buf, SqlType::NVarChar { length: MAX_LENGTH }, true);
        write_value(
            &mut buf,
            SqlType::NVarChar { length: MAX_LENGTH },
            true,
            &SqlValue::String(String::new()),
        );
        // type info + 8-byte total length + 4-byte zero chunk length
        assert_eq!(buf.len(), 1 + 2 + 5 + 8 + 4);
        let mut reader = Reader::new(&buf);
        let (_, decoded) = read_typed_value(&mut reader).unwrap();
        assert_eq!(decoded, SqlValue::String(String::new()));
    }

    #[test]
    fn temporal_columns_keep_their_length_for_a_sibling_variant() {
        // A declared DATE fed a DATETIME still occupies one length byte and
        // three date bytes; returning early would truncate the row frame.
        let value = SqlValue::DateTime(
            NaiveDate::from_ymd_opt(2033, 5, 20)
                .unwrap()
                .and_hms_opt(13, 45, 0)
                .unwrap(),
        );
        let mut buf = Vec::new();
        write_type_info(&mut buf, SqlType::Date, true);
        write_value(&mut buf, SqlType::Date, true, &value);
        assert_eq!(buf.len(), 5); // type info + length byte + 3 date bytes
        let mut reader = Reader::new(&buf);
        let (_, decoded) = read_typed_value(&mut reader).unwrap();
        assert_eq!(
            decoded,
            SqlValue::Date(NaiveDate::from_ymd_opt(2033, 5, 20).unwrap())
        );

        // A TIME fed a DATETIME uses its time part.
        let mut buf = Vec::new();
        write_type_info(&mut buf, SqlType::Time { scale: 0 }, true);
        write_value(&mut buf, SqlType::Time { scale: 0 }, true, &value);
        let mut reader = Reader::new(&buf);
        let (_, decoded) = read_typed_value(&mut reader).unwrap();
        assert_eq!(
            decoded,
            SqlValue::Time(NaiveTime::from_hms_opt(13, 45, 0).unwrap())
        );
    }

    #[test]
    fn datetime_rounds_to_nearest_tick_and_rolls_over_midnight() {
        // 3 ms is 0.9 ticks -> rounds to 1 tick (3.333 ms -> 3 ms on decode).
        let dt = NaiveDate::from_ymd_opt(2026, 6, 15)
            .unwrap()
            .and_hms_milli_opt(12, 0, 0, 3)
            .unwrap();
        let mut buf = Vec::new();
        write_type_info(&mut buf, SqlType::DateTime, true);
        write_value(&mut buf, SqlType::DateTime, true, &SqlValue::DateTime(dt));
        let mut reader = Reader::new(&buf);
        let (_, decoded) = read_typed_value(&mut reader).unwrap();
        assert_eq!(decoded, SqlValue::DateTime(dt));

        // 23:59:59.999 rounds up to next day 00:00:00.000.
        let eod = NaiveDate::from_ymd_opt(2026, 6, 15)
            .unwrap()
            .and_hms_milli_opt(23, 59, 59, 999)
            .unwrap();
        let mut buf = Vec::new();
        write_type_info(&mut buf, SqlType::DateTime, true);
        write_value(&mut buf, SqlType::DateTime, true, &SqlValue::DateTime(eod));
        let mut reader = Reader::new(&buf);
        let (_, decoded) = read_typed_value(&mut reader).unwrap();
        assert_eq!(
            decoded,
            SqlValue::DateTime(
                NaiveDate::from_ymd_opt(2026, 6, 16)
                    .unwrap()
                    .and_hms_opt(0, 0, 0)
                    .unwrap()
            )
        );
    }

    proptest! {
        #[test]
        fn arbitrary_ints_round_trip(value in any::<i32>()) {
            prop_assert_eq!(round_trip_int(value), SqlValue::Int(value));
        }

        #[test]
        fn arbitrary_strings_round_trip(value in "\\PC{0,80}") {
            let mut buf = Vec::new();
            write_type_info(&mut buf, SqlType::NVarChar { length: 200 }, true);
            write_value(
                &mut buf,
                SqlType::NVarChar { length: 200 },
                true,
                &SqlValue::String(value.clone()),
            );
            let mut reader = Reader::new(&buf);
            let (_, decoded) = read_typed_value(&mut reader).unwrap();
            prop_assert_eq!(decoded, SqlValue::String(value));
        }
    }
}
