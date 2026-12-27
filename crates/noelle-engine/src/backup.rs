//! Single-family, compressed full backups. Offsets below are relative to
//! their enclosing stream record, never to a particular database or name.
use crate::error::EngineError;
use noelle_types::SqlValue;

const SECTOR: usize = 4096;
const LIMIT: u64 = 256 * 1024 * 1024;

fn invalid() -> EngineError {
    EngineError::unsupported("invalid or unsupported native backup", 1)
}

pub(crate) fn read(path: &std::path::Path) -> Result<Vec<u8>, EngineError> {
    use std::io::Read;
    let file = std::fs::File::open(path).map_err(|_| invalid())?;
    let mut bytes = Vec::new();
    file.take(LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| invalid())?;
    if bytes.len() as u64 > LIMIT {
        return Err(invalid());
    }
    Ok(bytes)
}

fn word(b: &[u8], at: usize) -> Option<usize> {
    Some(usize::from(u16::from_le_bytes(
        b.get(at..at + 2)?.try_into().ok()?,
    )))
}

fn number(b: &[u8], at: usize) -> Option<i64> {
    Some(i64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

fn text(b: &[u8], field: usize) -> Option<String> {
    let n = word(b, field)?;
    let start = word(b, field + 2)?;
    if n == 0 || n % 2 != 0 || n > 520 {
        return None;
    }
    let units = b
        .get(start..start + n)?
        .as_chunks::<2>()
        .0
        .iter()
        .copied()
        .map(u16::from_le_bytes)
        .collect::<Vec<_>>();
    String::from_utf16(&units)
        .ok()
        .filter(|s| !s.contains('\0'))
}

fn record<'a>(data: &mut &'a [u8], tag: &[u8]) -> Option<&'a [u8]> {
    if !data.starts_with(tag) {
        return None;
    }
    let len = word(data, 4)?;
    if len < 8 || word(data, 6)? != 0 {
        return None;
    }
    let (head, tail) = data.split_at_checked(len)?;
    *data = tail;
    Some(head)
}

fn inventory(mut stream: &[u8]) -> Option<Vec<Vec<SqlValue>>> {
    let info = record(&mut stream, b"SCIN")?;
    // This layout has one filegroup and a data/log pair.
    if word(info, 380)? != 1 || word(info, 384)? != 2 {
        return None;
    }
    let group = record(&mut stream, b"SFGI")?;
    let group_name = text(group, 16)?;
    let mut rows = Vec::new();
    for kind in ["D", "L"] {
        let f = record(&mut stream, b"SFIN")?;
        let id = word(f, 20)?;
        let size = number(f, 40)?;
        let max = number(f, 86)?;
        let logical = text(f, 48)?;
        let physical = text(f, 52)?;
        if id == 0 || size <= 0 || size % 8192 != 0 || logical.encode_utf16().count() > 128 {
            return None;
        }
        let group_value = match (kind, word(f, 36)?) {
            ("D", n) if n != 0 && n == word(group, 12)? => SqlValue::String(group_name.clone()),
            ("L", 0) => SqlValue::Null,
            _ => return None,
        };
        rows.push(vec![
            SqlValue::String(logical),
            SqlValue::String(physical),
            SqlValue::String(kind.into()),
            group_value,
            SqlValue::BigInt(size),
            SqlValue::BigInt(max),
            SqlValue::BigInt(id as i64),
        ]);
    }
    if rows[0][0] == rows[1][0] || rows[0][6] == rows[1][6] || !stream.starts_with(b"\0\0SPAD") {
        return None;
    }
    Some(rows)
}

fn decode(frame: &[u8]) -> Option<Vec<u8>> {
    let size = word(frame, 2)?;
    let expected = usize::from(*frame.get(1)?) * 512;
    if frame.first() != Some(&0x21) || expected == 0 || expected > 65536 {
        return None;
    }
    // Keep the decoder's final lookahead word available.
    let mut input = frame.get(28..28 + size)?.to_vec();
    input.extend_from_slice(&[0; 2]);
    let data = xpress_huffman::decompress(&input, expected).ok()?;
    (data.len() == expected).then_some(data)
}

fn inspect(b: &[u8]) -> Option<Vec<Vec<SqlValue>>> {
    if !b.starts_with(b"MSSQLBAK\x02\0\0\0")
        || !b.len().is_multiple_of(SECTOR)
        || b.len() < 6 * SECTOR
    {
        return None;
    }
    let end = b.len() - 3 * SECTOR;
    for at in [SECTOR, end, end + 2 * SECTOR] {
        if !b[at..].starts_with(b"SFMB") {
            return None;
        }
    }
    let first = decode(&b[2 * SECTOR..end])?;
    if !first.starts_with(b"SSET") || !first.get(2048..)?.starts_with(b"MSCI") {
        return None;
    }
    let rows = inventory(first.get(2126..)?)?;
    let mut frames = &b[2 * SECTOR..end];
    let mut last = None;
    while frames.first() == Some(&0x21) {
        let len = 28 + word(frames, 2)?;
        if len == 28 {
            return None;
        }
        let (frame, rest) = frames.split_at_checked(len)?;
        last = Some(frame);
        frames = rest;
    }
    let trailer = decode(last?)?;
    (inventory(trailer.get(4174..)?)? == rows).then_some(rows)
}

pub(crate) fn file_list(bytes: &[u8]) -> Result<Vec<Vec<SqlValue>>, EngineError> {
    inspect(bytes).ok_or_else(invalid)
}

mod crypto;
mod lob;
mod pages;
pub(crate) use pages::restore;
