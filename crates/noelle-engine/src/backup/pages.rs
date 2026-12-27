//! Decode row-store pages, LOB chains, and catalog objects from a single-file
//! full backup into a detached [`Database`]. No SQL from the media is executed
//! during restore; module definitions (`CREATE VIEW`, `CREATE PROCEDURE`,
//! `CREATE FUNCTION`, `CREATE TRIGGER`) are parsed directly into catalog ASTs.

use super::crypto::decrypt_module;
use super::lob::read_lob;
use super::{SECTOR, decode, file_list, invalid, number, word};
use crate::catalog::{
    CheckConstraint, Database, ForeignKey, Index, KeyConstraint, Table, TableColumn, ddl, normalize,
};
use crate::error::EngineError;
use crate::ir::{Identity, Statement};
use chrono::{Duration, NaiveDate, NaiveDateTime, NaiveTime};
use noelle_types::{MAX_LENGTH, Money, SqlType, SqlValue};
use rust_decimal::Decimal;
use std::collections::{BTreeMap, HashMap, HashSet};
use uuid::Uuid;

fn int(b: &[u8], at: usize) -> Option<i32> {
    Some(i32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn short(b: &[u8], at: usize) -> Option<i16> {
    Some(i16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn unicode(b: &[u8]) -> Option<String> {
    let (pairs, rest) = b.as_chunks::<2>();
    if !rest.is_empty() {
        return None;
    }
    String::from_utf16(
        &pairs
            .iter()
            .copied()
            .map(u16::from_le_bytes)
            .collect::<Vec<_>>(),
    )
    .ok()
}

/// Decodes Windows-1252 (CP1252) bytes into a Rust `String`.
fn cp1252(b: &[u8]) -> String {
    const HIGH: [char; 32] = [
        '\u{20AC}', '\u{0081}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}',
        '\u{2021}', '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{008D}',
        '\u{017D}', '\u{008F}', '\u{0090}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}',
        '\u{2022}', '\u{2013}', '\u{2014}', '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}',
        '\u{0153}', '\u{009D}', '\u{017E}', '\u{0178}',
    ];
    let mut out = String::with_capacity(b.len());
    for &byte in b {
        let ch = if (0x80..=0x9F).contains(&byte) {
            HIGH[usize::from(byte - 0x80)]
        } else {
            char::from(byte)
        };
        out.push(ch);
    }
    out
}

/// Reads an inline variable-length column slice (errors if it is a complex LOB
/// pointer).
fn variable(r: &[u8], idx: usize) -> Option<&[u8]> {
    let fixed = word(r, 2)?;
    let at = fixed + 2 + word(r, fixed)?.div_ceil(8);
    if r.first()? & 32 == 0 {
        return Some(&[]);
    }
    let count = word(r, at)?;
    if idx >= count {
        return Some(&[]);
    }
    let start = if idx == 0 {
        at + 2 + 2 * count
    } else {
        word(r, at + 2 * idx)? & 0x7fff
    };
    let end_raw = word(r, at + 2 + 2 * idx)?;
    if end_raw & 0x8000 != 0 {
        return None;
    }
    r.get(start..end_raw)
}

/// Reads a variable-length column, following LOB pointers (`0x8000` flag) into
/// `lob_pages` when present.
fn variable_bytes(r: &[u8], idx: usize, lob_pages: &Pages) -> Option<Vec<u8>> {
    let fixed = word(r, 2)?;
    let at = fixed + 2 + word(r, fixed)?.div_ceil(8);
    if r.first()? & 32 == 0 {
        return Some(Vec::new());
    }
    let count = word(r, at)?;
    if idx >= count {
        return Some(Vec::new());
    }
    let start = if idx == 0 {
        at + 2 + 2 * count
    } else {
        word(r, at + 2 * idx)? & 0x7fff
    };
    let end_raw = word(r, at + 2 + 2 * idx)?;
    let is_complex = end_raw & 0x8000 != 0;
    let end = end_raw & 0x7fff;
    let slice = r.get(start..end)?;
    if is_complex {
        read_lob(lob_pages, slice)
    } else {
        Some(slice.to_vec())
    }
}

fn name(r: &[u8]) -> Option<String> {
    unicode(variable(r, 0)?).filter(|s| !s.is_empty() && !s.contains('\0'))
}

// Each 512-byte sector contributes an XOR, rotated once per following sector.
// The stored checksum at byte 60 must be treated as zero during verification.
fn valid_page(page: &[u8; 8192]) -> bool {
    let mut checksum = 0_u32;
    for (i, sector) in page.as_chunks::<512>().0.iter().enumerate() {
        checksum = checksum.rotate_left(1);
        for (j, word) in sector.as_chunks::<4>().0.iter().enumerate() {
            if i != 0 || j != 15 {
                checksum ^= u32::from_le_bytes(*word);
            }
        }
    }
    page[5] & 2 != 0 && checksum.to_le_bytes() == page[60..64]
}

type Pages = BTreeMap<i32, Vec<u8>>;

struct BackupPages {
    data: Pages,
    lob: Pages,
    family_guid: Option<[u8; 16]>,
}

fn collect_pages(bytes: &[u8]) -> Option<BackupPages> {
    let mut data_pages = Pages::new();
    let mut lob_pages = Pages::new();
    let mut family_guid = None;
    let mut rest = bytes.get(2 * SECTOR..)?;
    let mut total = 0_usize;
    while rest.first() == Some(&33) {
        let (frame, next) = rest.split_at_checked(28 + word(rest, 2)?)?;
        rest = next;
        let data = decode(frame)?;
        total += data.len();
        if total > 256 * 1024 * 1024 {
            return None;
        }
        if data.len() != 65536 && data.len() != 8192 {
            continue;
        }
        for p in data.as_chunks::<8192>().0 {
            if p[0] != 1 {
                continue;
            }
            let page_type = p[1];
            match page_type {
                // 1 = DATA_PAGE, 3 = TEXT_MIX_PAGE, 4 = TEXT_TREE_PAGE
                1 | 3 | 4 => {
                    if word(p, 36)? != 1 || !valid_page(p) {
                        return None;
                    }
                    let id = int(p, 32)?;
                    let target = if page_type == 1 {
                        &mut data_pages
                    } else {
                        &mut lob_pages
                    };
                    if let Some(prev) = target.insert(id, p.to_vec())
                        && prev != p[..]
                    {
                        return None;
                    }
                }
                // 13 = BOOT_PAGE (page 9, file 1): extract dbi_familyGUID at record offset 408
                13 if word(p, 36)? == 1 && int(p, 32)? == 9 && valid_page(p) => {
                    let off0 = word(p, 8190)?;
                    if let Some(guid) = p.get(off0 + 408..off0 + 424)
                        && let Ok(arr) = <[u8; 16]>::try_from(guid)
                    {
                        family_guid = Some(arr);
                    }
                }
                _ => {}
            }
        }
    }
    Some(BackupPages {
        data: data_pages,
        lob: lob_pages,
        family_guid,
    })
}

fn slots(p: &[u8]) -> Option<Vec<&[u8]>> {
    let count = word(p, 22)?;
    let end = word(p, 30)?;
    if end < 96 || end + 2 * count > 8192 {
        return None;
    }
    let mut offsets = Vec::with_capacity(count + 1);
    for i in 0..count {
        offsets.push(word(p, 8190 - i * 2)?);
    }
    offsets.sort_unstable();
    offsets.push(end);
    let mut rows = Vec::new();
    for pair in offsets.windows(2) {
        if pair[0] < 96 || pair[0] >= pair[1] {
            return None;
        }
        let row = p.get(pair[0]..pair[1])?;
        if row.first()? & 14 == 0 {
            rows.push(row);
        }
    }
    Some(rows)
}

fn records(pages: &Pages, object: i32, index: usize) -> Option<Vec<&[u8]>> {
    let mut rows = Vec::new();
    for p in pages.values() {
        if int(p, 24)? == object && word(p, 6)? == index {
            rows.extend(slots(p)?);
        }
    }
    Some(rows)
}

fn sql_type_from_col(c: &[u8]) -> Option<SqlType> {
    let xtype = *c.get(14)?;
    let maxlen = word(c, 19)?;
    let precision = *c.get(21)?;
    let scale = *c.get(22)?;
    match xtype {
        34 => Some(SqlType::VarBinary { length: MAX_LENGTH }), // image
        35 => Some(SqlType::VarChar { length: MAX_LENGTH }),   // text
        36 => Some(SqlType::UniqueIdentifier),
        40 => Some(SqlType::Date),
        41 => Some(SqlType::Time { scale }),
        42 => Some(SqlType::DateTime2 { scale }),
        48 => Some(SqlType::TinyInt),
        52 => Some(SqlType::SmallInt),
        56 => Some(SqlType::Int),
        58 => Some(SqlType::SmallDateTime),
        59 => Some(SqlType::Real),
        60 => Some(SqlType::Money),
        61 => Some(SqlType::DateTime),
        62 => Some(SqlType::Float),
        99 => Some(SqlType::NVarChar { length: MAX_LENGTH }), // ntext
        104 => Some(SqlType::Bit),
        106 | 108 => Some(SqlType::Decimal { precision, scale }),
        122 => Some(SqlType::SmallMoney),
        127 => Some(SqlType::BigInt),
        165 => Some(SqlType::VarBinary {
            length: if maxlen == 0xffff {
                MAX_LENGTH
            } else {
                u16::try_from(maxlen).ok()?
            },
        }),
        167 => Some(SqlType::VarChar {
            length: if maxlen == 0xffff {
                MAX_LENGTH
            } else {
                u16::try_from(maxlen).ok()?
            },
        }),
        173 => Some(SqlType::Binary {
            length: u16::try_from(maxlen).ok()?,
        }),
        175 => Some(SqlType::Char {
            length: u16::try_from(maxlen).ok()?,
        }),
        231 => Some(SqlType::NVarChar {
            length: if maxlen == 0xffff {
                MAX_LENGTH
            } else {
                u16::try_from(maxlen / 2).ok()?
            },
        }),
        239 => Some(SqlType::NChar {
            length: u16::try_from(maxlen / 2).ok()?,
        }),
        241 => Some(SqlType::Xml),
        _ => None,
    }
}

/// Decodes a 20-byte SQL Server `NUMERIC` identity field (`last`, `increment`,
/// or `seed`) into an `i64`.
fn decode_numeric_identity_part(b: &[u8]) -> Option<i64> {
    if b.len() != 20 {
        return None;
    }
    let sign = b[3];
    let mag = u128::from_le_bytes(b.get(4..20)?.try_into().ok()?);
    let val = i64::try_from(mag).ok()?;
    Some(if sign == 0 { -val } else { val })
}

/// Decodes `syscolpars` identity metadata (`variable(c, 1)`) into
/// `(Identity, last_value, unused_reseed)`.
///
/// In SQL Server's `syscolpars` identity blob, the trailing flag byte is `1`
/// when the identity is unused / reseeded (so `last_value` itself is the next
/// value returned, e.g. `0` after `DBCC CHECKIDENT(..., RESEED, 0)` on an
/// empty table) and `0` when `last_value` was already handed out (so the next
/// value is `last_value + increment`).
fn decode_identity(xtype: u8, info: &[u8]) -> Option<(Identity, i64, bool)> {
    let (last, increment, seed, unused_flag) = match (xtype, info.len()) {
        (48, 4) => (
            i64::from(info[0]),
            i64::from(info[1]),
            i64::from(info[2]),
            info[3],
        ),
        (52, 7) => (
            i64::from(short(info, 0)?),
            i64::from(short(info, 2)?),
            i64::from(short(info, 4)?),
            info[6],
        ),
        (56, 13) => (
            i64::from(int(info, 0)?),
            i64::from(int(info, 4)?),
            i64::from(int(info, 8)?),
            info[12],
        ),
        (127, 25) => (
            number(info, 0)?,
            number(info, 8)?,
            number(info, 16)?,
            info[24],
        ),
        (106 | 108, 61) => (
            decode_numeric_identity_part(info.get(0..20)?)?,
            decode_numeric_identity_part(info.get(20..40)?)?,
            decode_numeric_identity_part(info.get(40..60)?)?,
            info[60],
        ),
        _ => return None,
    };
    if increment == 0 {
        return None;
    }
    Some((Identity { seed, increment }, last, unused_flag != 0))
}

fn time_byte_len(scale: u8) -> usize {
    match scale {
        0..=2 => 3,
        3..=4 => 4,
        _ => 5,
    }
}

fn decode_date(b: &[u8]) -> Option<NaiveDate> {
    if b.len() != 3 {
        return None;
    }
    let days = i64::from(u32::from_le_bytes([b[0], b[1], b[2], 0]));
    NaiveDate::from_ymd_opt(1, 1, 1)?.checked_add_signed(Duration::days(days))
}

fn decode_time(b: &[u8], scale: u8) -> Option<NaiveTime> {
    let mut raw = 0_u64;
    for (i, &byte) in b.iter().enumerate() {
        raw |= u64::from(byte) << (i * 8);
    }
    let scale_pow = 10_u64.checked_pow(u32::from(scale.min(7)))?;
    let total_ns = raw.checked_mul(1_000_000_000 / scale_pow)?;
    let secs = u32::try_from(total_ns / 1_000_000_000).ok()?;
    let nanos = u32::try_from(total_ns % 1_000_000_000).ok()?;
    NaiveTime::from_num_seconds_from_midnight_opt(secs, nanos)
}

fn decode_datetime(b: &[u8]) -> Option<NaiveDateTime> {
    if b.len() != 8 {
        return None;
    }
    let ticks = u32::from_le_bytes(b.get(0..4)?.try_into().ok()?);
    let days = i32::from_le_bytes(b.get(4..8)?.try_into().ok()?);
    let base = NaiveDate::from_ymd_opt(1900, 1, 1)?;
    let date = base.checked_add_signed(Duration::days(i64::from(days)))?;
    // 1 tick = 1/300 s -> round to nearest nanosecond
    let total_ns = (u64::from(ticks) * 1_000_000_000 + 150) / 300;
    let secs = u32::try_from(total_ns / 1_000_000_000).ok()?;
    let nanos = u32::try_from(total_ns % 1_000_000_000).ok()?;
    let time = NaiveTime::from_num_seconds_from_midnight_opt(secs, nanos)?;
    Some(NaiveDateTime::new(date, time))
}

fn decode_smalldatetime(b: &[u8]) -> Option<NaiveDateTime> {
    if b.len() != 4 {
        return None;
    }
    let minutes = u16::from_le_bytes(b.get(0..2)?.try_into().ok()?);
    let days = u16::from_le_bytes(b.get(2..4)?.try_into().ok()?);
    let base = NaiveDate::from_ymd_opt(1900, 1, 1)?;
    let date = base.checked_add_signed(Duration::days(i64::from(days)))?;
    let time = NaiveTime::from_num_seconds_from_midnight_opt(u32::from(minutes) * 60, 0)?;
    Some(NaiveDateTime::new(date, time))
}

fn decode_decimal(b: &[u8], scale: u8) -> Option<Decimal> {
    let (&sign, rest) = b.split_first()?;
    let mut buf = [0_u8; 16];
    if rest.len() > 16 {
        return None;
    }
    buf[..rest.len()].copy_from_slice(rest);
    let mag = u128::from_le_bytes(buf);
    let signed = i128::try_from(mag).ok()?;
    let val = if sign == 0 { -signed } else { signed };
    Decimal::try_from_i128_with_scale(val, u32::from(scale)).ok()
}

fn values(row: &[u8], columns: &[TableColumn], lob_pages: &Pages) -> Option<Vec<SqlValue>> {
    let fixed = word(row, 2)?;
    let col_count = word(row, fixed)?;
    if col_count < columns.len() {
        return None;
    }
    let mut pos = 4_usize;
    let mut bit_byte = 0_u8;
    let mut bit_idx = 8_u8;
    let mut var = 0_usize;
    let mut result = Vec::with_capacity(columns.len());
    for (i, col) in columns.iter().enumerate() {
        let null = row.get(fixed + 2 + i / 8)? & (1 << (i % 8)) != 0;
        let value = match col.data_type {
            SqlType::TinyInt => {
                let v = *row.get(pos)?;
                pos += 1;
                SqlValue::TinyInt(v)
            }
            SqlType::SmallInt => {
                let v = short(row, pos)?;
                pos += 2;
                SqlValue::SmallInt(v)
            }
            SqlType::Int => {
                let v = int(row, pos)?;
                pos += 4;
                SqlValue::Int(v)
            }
            SqlType::BigInt => {
                let v = number(row, pos)?;
                pos += 8;
                SqlValue::BigInt(v)
            }
            SqlType::Bit => {
                if bit_idx >= 8 {
                    bit_byte = *row.get(pos)?;
                    pos += 1;
                    bit_idx = 0;
                }
                let v = (bit_byte >> bit_idx) & 1 != 0;
                bit_idx += 1;
                SqlValue::Bit(v)
            }
            SqlType::Real => {
                let v = f32::from_le_bytes(row.get(pos..pos + 4)?.try_into().ok()?);
                pos += 4;
                SqlValue::Real(v)
            }
            SqlType::Float => {
                let v = f64::from_le_bytes(row.get(pos..pos + 8)?.try_into().ok()?);
                pos += 8;
                SqlValue::Float(v)
            }
            SqlType::Money => {
                let v = number(row, pos)?;
                pos += 8;
                SqlValue::Money(Money(v))
            }
            SqlType::SmallMoney => {
                let v = int(row, pos)?;
                pos += 4;
                SqlValue::Money(Money(i64::from(v)))
            }
            SqlType::Decimal {
                precision: _,
                scale,
            } => {
                let len = col.data_type.max_byte_length() as usize;
                let slice = row.get(pos..pos + len)?;
                pos += len;
                if null {
                    SqlValue::Null
                } else {
                    SqlValue::Decimal(decode_decimal(slice, scale)?)
                }
            }
            SqlType::Date => {
                let slice = row.get(pos..pos + 3)?;
                pos += 3;
                if null {
                    SqlValue::Null
                } else {
                    SqlValue::Date(decode_date(slice)?)
                }
            }
            SqlType::Time { scale } => {
                let len = time_byte_len(scale);
                let slice = row.get(pos..pos + len)?;
                pos += len;
                if null {
                    SqlValue::Null
                } else {
                    SqlValue::Time(decode_time(slice, scale)?)
                }
            }
            SqlType::DateTime => {
                let slice = row.get(pos..pos + 8)?;
                pos += 8;
                if null {
                    SqlValue::Null
                } else {
                    SqlValue::DateTime(decode_datetime(slice)?)
                }
            }
            SqlType::SmallDateTime => {
                let slice = row.get(pos..pos + 4)?;
                pos += 4;
                if null {
                    SqlValue::Null
                } else {
                    SqlValue::DateTime(decode_smalldatetime(slice)?)
                }
            }
            SqlType::DateTime2 { scale } => {
                let tlen = time_byte_len(scale);
                let tslice = row.get(pos..pos + tlen)?;
                let dslice = row.get(pos + tlen..pos + tlen + 3)?;
                pos += tlen + 3;
                if null {
                    SqlValue::Null
                } else {
                    SqlValue::DateTime(NaiveDateTime::new(
                        decode_date(dslice)?,
                        decode_time(tslice, scale)?,
                    ))
                }
            }
            SqlType::UniqueIdentifier => {
                let arr: [u8; 16] = row.get(pos..pos + 16)?.try_into().ok()?;
                pos += 16;
                SqlValue::Guid(Uuid::from_bytes_le(arr))
            }
            SqlType::Char { length } => {
                let len = usize::from(length);
                let slice = row.get(pos..pos + len)?;
                pos += len;
                SqlValue::String(cp1252(slice))
            }
            SqlType::NChar { length } => {
                let len = usize::from(length) * 2;
                let slice = row.get(pos..pos + len)?;
                pos += len;
                if null {
                    SqlValue::Null
                } else {
                    SqlValue::String(unicode(slice)?)
                }
            }
            SqlType::Binary { length } => {
                let len = usize::from(length);
                let slice = row.get(pos..pos + len)?;
                pos += len;
                SqlValue::Binary(slice.to_vec())
            }
            SqlType::VarChar { length } => {
                let raw = variable_bytes(row, var, lob_pages)?;
                var += 1;
                if length != MAX_LENGTH && raw.len() > usize::from(length) {
                    return None;
                }
                SqlValue::String(cp1252(&raw))
            }
            SqlType::NVarChar { length } => {
                let raw = variable_bytes(row, var, lob_pages)?;
                var += 1;
                if length != MAX_LENGTH && raw.len() > usize::from(length) * 2 {
                    return None;
                }
                if null {
                    SqlValue::Null
                } else {
                    SqlValue::String(unicode(&raw)?)
                }
            }
            SqlType::VarBinary { length } => {
                let raw = variable_bytes(row, var, lob_pages)?;
                var += 1;
                if length != MAX_LENGTH && raw.len() > usize::from(length) {
                    return None;
                }
                SqlValue::Binary(raw)
            }
            SqlType::Xml => {
                let raw = variable_bytes(row, var, lob_pages)?;
                var += 1;
                if null {
                    SqlValue::Null
                } else {
                    SqlValue::Xml(unicode(&raw)?)
                }
            }
            SqlType::Geography => return None,
        };
        if null && !col.nullable {
            return None;
        }
        result.push(if null { SqlValue::Null } else { value });
    }
    (pos <= fixed).then_some(result)
}

/// Reads the SQL definition of a module (`P `, `FN`, `IF`, `TF`, `V `, `TR`)
/// from `sys.sysobjvalues`, handling LOB chains and `WITH ENCRYPTION` RC4
/// decryption.
///
/// SQL Server stores plaintext module definitions as UTF-8/CP1252 in
/// `sysobjvalues`, whereas `WITH ENCRYPTION` definitions decrypt to UTF-16LE.
fn read_module_sql(
    def_row: &[u8],
    oid: i32,
    subobjid: i32,
    is_encrypted: bool,
    family_guid: Option<[u8; 16]>,
    lob_pages: &Pages,
) -> Option<String> {
    let raw = variable_bytes(def_row, 1, lob_pages)?;
    if is_encrypted {
        let guid = family_guid?;
        let sub = u16::try_from(subobjid).ok()?;
        let decoded = decrypt_module(&guid, oid, sub, &raw);
        unicode(&decoded)
    } else {
        Some(match std::str::from_utf8(&raw) {
            Ok(s) => s.to_owned(),
            Err(_) => cp1252(&raw),
        })
    }
}

fn build(bytes: &[u8], target: &str) -> Option<Database> {
    let bp = collect_pages(bytes)?;
    let mut db = Database::new(normalize(target));
    let objects = records(&bp.data, 34, 1)?;
    let columns = records(&bp.data, 41, 1)?;
    let partitions = records(&bp.data, 5, 0)?;
    let allocations = records(&bp.data, 7, 0)?;
    let indexes = records(&bp.data, 54, 1)?;
    let keys = records(&bp.data, 55, 1)?;
    let definitions = records(&bp.data, 60, 1)?;
    let single_refs = records(&bp.data, 74, 1)?;

    // Index object names and table column names by object_id for FK resolution.
    let mut obj_names: HashMap<i32, String> = HashMap::new();
    for r in &objects {
        if let (Some(id), Some(n)) = (int(r, 4), name(r)) {
            obj_names.insert(id, n);
        }
    }

    // Index sysobjvalues (valclass=1) by (objid, subobjid) for O(1) lookup.
    let mut def_map: HashMap<(i32, i32), &[u8]> = HashMap::new();
    for d in &definitions {
        if d.get(4) == Some(&1)
            && let (Some(oid), Some(sub)) = (int(d, 5), int(d, 9))
        {
            def_map.insert((oid, sub), *d);
        }
    }

    // Group columns, indexes, keys, and child constraints by parent table id.
    let mut cols_by_table: HashMap<i32, Vec<&[u8]>> = HashMap::new();
    for &c in &columns {
        if let Some(tid) = int(c, 4) {
            cols_by_table.entry(tid).or_default().push(c);
        }
    }
    let mut idx_by_table: HashMap<i32, Vec<&[u8]>> = HashMap::new();
    for &ix in &indexes {
        if let Some(tid) = int(ix, 4) {
            idx_by_table.entry(tid).or_default().push(ix);
        }
    }
    let mut keys_by_idx: HashMap<(i32, i32), Vec<&[u8]>> = HashMap::new();
    for &k in &keys {
        if let (Some(tid), Some(iid)) = (int(k, 4), int(k, 8)) {
            keys_by_idx.entry((tid, iid)).or_default().push(k);
        }
    }
    let mut children_by_parent: HashMap<i32, Vec<&[u8]>> = HashMap::new();
    for &o in &objects {
        if let Some(pid) = int(o, 19)
            && pid != 0
        {
            children_by_parent.entry(pid).or_default().push(o);
        }
    }

    // Index FK references in syssingleobjrefs (class 27=ref table, 28=parent cols, 29=ref cols).
    let mut fk_ref_table: HashMap<i32, i32> = HashMap::new();
    let mut fk_parent_cols: HashMap<i32, Vec<(i32, i32)>> = HashMap::new();
    let mut fk_ref_cols: HashMap<i32, Vec<(i32, i32)>> = HashMap::new();
    for &r in &single_refs {
        let Some(&class) = r.get(4) else { continue };
        let (Some(depid), Some(depsubid), Some(indepid), Some(indepsubid)) =
            (int(r, 5), int(r, 9), int(r, 13), int(r, 17))
        else {
            continue;
        };
        match class {
            0x1b => {
                fk_ref_table.insert(depid, indepid);
            }
            0x1c => {
                fk_parent_cols
                    .entry(depid)
                    .or_default()
                    .push((depsubid, indepsubid));
            }
            0x1d => {
                fk_ref_cols
                    .entry(depid)
                    .or_default()
                    .push((depsubid, indepsubid));
            }
            _ => {}
        }
    }

    // Pre-index data pages by (object_id, index_id) for fast table row loading.
    let mut pages_by_au: HashMap<(i32, usize), Vec<&[u8]>> = HashMap::new();
    for p in bp.data.values() {
        if let (Some(o), Some(ix)) = (int(p, 24), word(p, 6)) {
            pages_by_au.entry((o, ix)).or_default().push(p.as_slice());
        }
    }

    // Map table_id -> (col_id -> column_name) for FK column resolution.
    let mut table_col_names: HashMap<i32, HashMap<i32, String>> = HashMap::new();
    let mut deferred_fks: Vec<(String, i32, i32, String)> = Vec::new();
    let mut views: Vec<(i32, i32)> = Vec::new();
    let mut routines: Vec<(i32, i32, [u8; 2])> = Vec::new();
    let mut triggers: Vec<(i32, i32)> = Vec::new();

    for r in &objects {
        let id = int(r, 4)?;
        let nsid = int(r, 8)?;
        if id <= 100 || nsid == 4 {
            continue;
        }
        if nsid != 1 {
            return None;
        }
        let ty = r.get(17..19)?;
        match ty {
            b"PK" | b"UQ" | b"C " | b"D " | b"F " => continue,
            b"SQ" if word(r, 13)? == 1537 => continue,
            b"V " => {
                views.push((id, int(r, 13)?));
                continue;
            }
            b"P " | b"FN" | b"IF" | b"TF" => {
                routines.push((id, int(r, 13)?, [ty[0], ty[1]]));
                continue;
            }
            b"TR" => {
                triggers.push((id, int(r, 13)?));
                continue;
            }
            b"U " => {}
            _ => return None,
        }

        let mut cols = Vec::new();
        let mut col_id_map: HashMap<i32, String> = HashMap::new();
        let mut current = None;
        let mut meta = cols_by_table.get(&id).cloned().unwrap_or_default();
        meta.sort_by_key(|c| int(c, 10));
        for c in meta {
            let col_id = int(c, 10)?;
            let ty = sql_type_from_col(c)?;
            let flags = int(c, 27)?;
            let col_name = name(c)?;
            let mut col = TableColumn::new(col_name.clone(), ty, flags & 1 == 0);
            col.is_numeric = *c.get(14)? == 108;
            if flags & 4 != 0 {
                let info = variable(c, 1)?;
                if current.is_some() {
                    return None;
                }
                let (ident, last, unused_reseed) = decode_identity(*c.get(14)?, info)?;
                col.identity = Some(ident);
                current = Some((cols.len(), last, unused_reseed));
            }
            col_id_map.insert(col_id, col_name);
            cols.push(col);
        }
        if cols.is_empty() {
            return None;
        }
        table_col_names.insert(id, col_id_map.clone());

        let table_name = name(r)?;
        let mut table = Table::new("dbo", table_name.clone(), cols);

        if let Some(table_indexes) = idx_by_table.get(&id) {
            for &ix in table_indexes {
                let iid = int(ix, 8)?;
                if iid == 0 {
                    continue;
                }
                let flags = int(ix, 12)?;
                // Bit 0x2000 marks auto/manual statistics, not indexes.
                if flags & 0x2000 != 0 {
                    continue;
                }
                let parts = keys_by_idx.get(&(id, iid)).cloned().unwrap_or_default();
                let mut key_parts: Vec<(i32, String)> = Vec::new();
                let mut inc_parts: Vec<(i32, String)> = Vec::new();
                for key in parts {
                    let status = int(key, 16)?;
                    let col_id = int(key, 20)?;
                    let col_name = col_id_map.get(&col_id)?.clone();
                    let icid = int(key, 12)?;
                    if status & 0x10 != 0 {
                        inc_parts.push((icid, col_name));
                    } else {
                        let keyno = int(key, 24).unwrap_or(icid);
                        key_parts.push((if keyno > 0 { keyno } else { icid }, col_name));
                    }
                }
                key_parts.sort_by_key(|(ord, _)| *ord);
                inc_parts.sort_by_key(|(ord, _)| *ord);
                let fields: Vec<String> = key_parts.into_iter().map(|(_, n)| n).collect();
                let include: Vec<String> = inc_parts.into_iter().map(|(_, n)| n).collect();
                if fields.is_empty() {
                    continue;
                }
                if flags & 0x20 != 0 {
                    table.primary_key =
                        Some(KeyConstraint::new(name(ix)?, fields).with_clustered(iid == 1));
                } else if flags & 0x40 != 0 {
                    table
                        .uniques
                        .push(KeyConstraint::new(name(ix)?, fields).with_clustered(iid == 1));
                } else {
                    table.indexes.push(Index {
                        name: name(ix)?,
                        columns: fields,
                        unique: flags & 0x08 != 0,
                        include,
                        filter: None,
                    });
                }
            }
        }

        if let Some(children) = children_by_parent.get(&id) {
            for &constraint in children {
                let cid = int(constraint, 4)?;
                match constraint.get(17..19)? {
                    b"PK" | b"UQ" | b"TR" => {}
                    b"C " => {
                        let def = *def_map.get(&(cid, 0))?;
                        let sql = std::str::from_utf8(variable(def, 1)?).ok()?;
                        let col_id = word(constraint, 24)? as i32;
                        let column = col_id_map.get(&col_id).cloned();
                        table.checks.push(CheckConstraint {
                            name: name(constraint)?,
                            column,
                            expr: crate::frontend::parse_expression_text(sql, 1).ok()?,
                        });
                    }
                    b"D " => {
                        let col_id = word(constraint, 24)? as i32;
                        if let Some(def) = def_map.get(&(cid, 0))
                            && let Ok(sql) = std::str::from_utf8(variable(def, 1)?)
                            && let Ok(expr) = crate::frontend::parse_expression_text(sql, 1)
                            && let Some(col_name) = col_id_map.get(&col_id)
                            && let Some(col) = table
                                .columns
                                .iter_mut()
                                .find(|c| c.name.eq_ignore_ascii_case(col_name))
                        {
                            col.default = Some(expr);
                            col.default_constraint = name(constraint);
                        }
                    }
                    b"F " => {
                        deferred_fks.push((table_name.clone(), id, cid, name(constraint)?));
                    }
                    _ => return None,
                }
            }
        }

        let mut parts = partitions
            .iter()
            .filter(|p| int(p, 13) == Some(id) && matches!(int(p, 17), Some(0 | 1)));
        let part = parts.next()?;
        if parts.next().is_some() {
            return None;
        }
        let unit = allocations
            .iter()
            .find(|a| a.get(12) == Some(&1) && number(a, 13) == number(part, 4))?;
        let unit_obj = int(unit, 6)?;
        let unit_idx = word(unit, 10)?;
        if let Some(au_pages) = pages_by_au.get(&(unit_obj, unit_idx)) {
            for p in au_pages {
                for row in slots(p)? {
                    table.push_row(values(row, &table.columns, &bp.lob)?);
                }
            }
        }
        if let Some((index, last, unused_reseed)) = current {
            if unused_reseed {
                table.reseed_identity(Some(last));
            } else {
                table.observe_identity(index, last);
            }
        }
        if db.table(&table.name).is_some() {
            return None;
        }
        db.insert_table(table);
    }

    // Attach foreign keys now that all tables and their column maps are loaded.
    for (table_name, _tid, fkid, fk_name) in deferred_fks {
        let Some(&ref_tid) = fk_ref_table.get(&fkid) else {
            continue;
        };
        let Some(ref_table_name) = obj_names.get(&ref_tid) else {
            continue;
        };
        let Some(parent_map) = table_col_names.get(&_tid) else {
            continue;
        };
        let Some(ref_map) = table_col_names.get(&ref_tid) else {
            continue;
        };
        let mut pcols = fk_parent_cols.get(&fkid).cloned().unwrap_or_default();
        let mut rcols = fk_ref_cols.get(&fkid).cloned().unwrap_or_default();
        pcols.sort_by_key(|(ord, _)| *ord);
        rcols.sort_by_key(|(ord, _)| *ord);
        let parent_names: Option<Vec<String>> = pcols
            .iter()
            .map(|(_, cid)| parent_map.get(cid).cloned())
            .collect();
        let ref_names: Option<Vec<String>> = rcols
            .iter()
            .map(|(_, cid)| ref_map.get(cid).cloned())
            .collect();
        if let (Some(columns), Some(referenced_columns)) = (parent_names, ref_names)
            && !columns.is_empty()
            && columns.len() == referenced_columns.len()
            && let Some(table) = db.table_mut(&table_name)
        {
            table.foreign_keys.push(ForeignKey::new(
                fk_name,
                columns,
                ref_table_name.clone(),
                referenced_columns,
            ));
        }
    }

    let find_def = |oid: i32| -> Option<(i32, &[u8])> {
        def_map
            .get(&(oid, 1))
            .map(|&d| (1, d))
            .or_else(|| def_map.get(&(oid, 0)).map(|&d| (0, d)))
    };

    // Load views, routines (including WITH ENCRYPTION), and triggers.
    for (oid, status) in views {
        let Some((sub, def)) = find_def(oid) else {
            continue;
        };
        let sql = read_module_sql(
            def,
            oid,
            sub,
            status & 0x10000 != 0,
            bp.family_guid,
            &bp.lob,
        )?;
        if let Ok(stmts) = crate::frontend::parse_batch(&sql) {
            for stmt in stmts {
                if let Statement::CreateView(v) = stmt {
                    let _ = ddl::create_view(&mut db, &v, 1);
                }
            }
        }
    }

    for (oid, status, _ty) in routines {
        let Some((sub, def)) = find_def(oid) else {
            continue;
        };
        let sql = read_module_sql(
            def,
            oid,
            sub,
            status & 0x10000 != 0,
            bp.family_guid,
            &bp.lob,
        )?;
        match crate::frontend::parse_batch(&sql) {
            Ok(stmts) => {
                for stmt in stmts {
                    match stmt {
                        Statement::CreateProcedure(p) | Statement::AlterProcedure(p) => {
                            let _ = ddl::create_procedure(&mut db, &p, 1);
                        }
                        Statement::CreateFunction(f) => {
                            let _ = ddl::create_function(&mut db, &f, 1);
                        }
                        _ => {}
                    }
                }
            }
            Err(err) => {
                tracing::warn!(
                    oid,
                    name = obj_names.get(&oid).map(String::as_str).unwrap_or("?"),
                    %err,
                    "backup restore skipped unparseable routine"
                );
            }
        }
    }

    for (oid, status) in triggers {
        let Some((sub, def)) = find_def(oid) else {
            continue;
        };
        let sql = read_module_sql(
            def,
            oid,
            sub,
            status & 0x10000 != 0,
            bp.family_guid,
            &bp.lob,
        )?;
        match crate::frontend::parse_batch(&sql) {
            Ok(stmts) => {
                for stmt in stmts {
                    if let Statement::CreateTrigger(t) | Statement::AlterTrigger(t) = stmt {
                        match ddl::create_trigger(&mut db, &t, 1) {
                            Ok(()) => {
                                // Bit 0x800 in sysschobjs.status is `is_disabled` (0x400 is `is_instead_of_trigger`).
                                if status & 0x800 != 0 {
                                    let _ = db.set_trigger_disabled(&t.table, Some(&t.name), true);
                                }
                            }
                            Err(err) => {
                                tracing::warn!(
                                    oid,
                                    name = obj_names.get(&oid).map(String::as_str).unwrap_or("?"),
                                    %err,
                                    "backup restore skipped trigger DDL"
                                );
                            }
                        }
                    }
                }
            }
            Err(err) => {
                tracing::warn!(
                    oid,
                    name = obj_names.get(&oid).map(String::as_str).unwrap_or("?"),
                    %err,
                    "backup restore skipped unparseable trigger"
                );
            }
        }
    }

    (!db.tables.is_empty()).then_some(db)
}

pub(crate) fn restore(
    bytes: &[u8],
    target: &str,
    moves: &[(String, String)],
) -> Result<Database, EngineError> {
    let files = file_list(bytes)?;
    let mut names = HashSet::new();
    let mut paths = HashSet::new();
    for (logical, path) in moves {
        if path.is_empty() || !names.insert(normalize(logical)) || !paths.insert(normalize(path)) ||
        !files.iter().any(|row|matches!(row.first(),Some(SqlValue::String(s)) if s.eq_ignore_ascii_case(logical))){
            return Err(invalid());
        }
    }
    // Parsing large stored procedures can exceed a 2 MiB worker stack in debug builds.
    let result = std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("noelle-restore".into())
            .stack_size(16 * 1024 * 1024)
            .spawn_scoped(scope, || build(bytes, target))
            .ok()
            .and_then(|handle| handle.join().ok())
            .flatten()
    });
    result.ok_or_else(invalid)
}
