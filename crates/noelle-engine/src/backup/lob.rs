//! SQL Server LOB (`TEXT_MIX_PAGE` / `TEXT_TREE_PAGE`) reader.
//!
//! Variable-length columns whose offset-array entry has bit 15 (`0x8000`) set
//! store a complex LOB pointer instead of inline bytes. This module follows
//! inline roots (`BLOB_INLINE_ROOT`, type 4), small roots (`BLOB_SMALL_ROOT`,
//! type 5), and tree nodes (`INTERNAL`, type 2; `LARGE_ROOT`, type 5; `DATA`,
//! type 3; `SMALL_ROOT`, type 0) across file 1's LOB pages.

use super::{number, word};
use std::collections::BTreeMap;

const MAX_LOB_BYTES: usize = 16 * 1024 * 1024;
const MAX_LOB_DEPTH: usize = 8;

fn int(b: &[u8], at: usize) -> Option<i32> {
    Some(i32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

/// Reads a single slot from a LOB page (page type 3 or 4).
fn lob_slot(page: &[u8], slot_id: usize) -> Option<&[u8]> {
    let count = word(page, 22)?;
    if slot_id >= count {
        return None;
    }
    let off = word(page, 8190_usize.checked_sub(slot_id.checked_mul(2)?)?)?;
    if off < 96 || off + 14 > 8192 {
        return None;
    }
    let rec_len = word(page, off + 2)?;
    if rec_len < 14 {
        return None;
    }
    page.get(off..off.checked_add(rec_len)?)
}

/// Appends the payload of a LOB node at `(page_id, slot_id)` into `out`.
fn read_node(
    lob_pages: &BTreeMap<i32, Vec<u8>>,
    page_id: i32,
    file_id: usize,
    slot_id: usize,
    depth: usize,
    out: &mut Vec<u8>,
) -> Option<()> {
    if file_id != 1 || depth > MAX_LOB_DEPTH {
        return None;
    }
    let page = lob_pages.get(&page_id)?;
    let rec = lob_slot(page, slot_id)?;
    let node_type = word(rec, 12)?;
    match node_type {
        // 0 = SMALL_ROOT (inline data on TEXT_MIX_PAGE), 3 = DATA
        0 | 3 => {
            let payload = rec.get(14..)?;
            if out.len().checked_add(payload.len())? > MAX_LOB_BYTES {
                return None;
            }
            out.extend_from_slice(payload);
            Some(())
        }
        // 2 = INTERNAL, 5 = LARGE_ROOT
        2 | 5 => {
            let cur_links = word(rec, 16)?;
            for i in 0..cur_links {
                let base = 20_usize.checked_add(i.checked_mul(16)?)?;
                let _cum_size = number(rec, base)?;
                let child_page = int(rec, base + 8)?;
                let child_file = word(rec, base + 12)?;
                let child_slot = word(rec, base + 14)?;
                read_node(
                    lob_pages,
                    child_page,
                    child_file,
                    child_slot,
                    depth + 1,
                    out,
                )?;
            }
            Some(())
        }
        _ => None,
    }
}

/// Resolves a complex variable-column payload (high bit `0x8000` set on the
/// variable offset entry) into its assembled byte sequence.
pub(crate) fn read_lob(lob_pages: &BTreeMap<i32, Vec<u8>>, ptr: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    match *ptr.first()? {
        // BLOB_INLINE_ROOT: 12-byte header + N * 12-byte child links
        4 => {
            if ptr.len() < 24 || !(ptr.len() - 12).is_multiple_of(12) {
                return None;
            }
            let count = (ptr.len() - 12) / 12;
            for i in 0..count {
                let base = 12 + i * 12;
                let _cum_size = int(ptr, base)?;
                let page_id = int(ptr, base + 4)?;
                let file_id = word(ptr, base + 8)?;
                let slot_id = word(ptr, base + 10)?;
                read_node(lob_pages, page_id, file_id, slot_id, 0, &mut out)?;
            }
            Some(out)
        }
        // BLOB_SMALL_ROOT / row-overflow or 24-byte root pointer
        5 => {
            if ptr.len() < 24 {
                return None;
            }
            let page_id = int(ptr, 16)?;
            let file_id = word(ptr, 20)?;
            let slot_id = word(ptr, 22)?;
            read_node(lob_pages, page_id, file_id, slot_id, 0, &mut out)?;
            Some(out)
        }
        // Legacy 16-byte TEXT_POINTER (e.g. text/ntext/image)
        0 => {
            if ptr.len() < 16 {
                return None;
            }
            let page_id = int(ptr, 8)?;
            let file_id = word(ptr, 12)?;
            let slot_id = word(ptr, 14)?;
            read_node(lob_pages, page_id, file_id, slot_id, 0, &mut out)?;
            Some(out)
        }
        // Row-overflow data pointer (type 2): 24 bytes, page_id at 16, file at 20, slot at 22
        2 => {
            if ptr.len() < 24 {
                return None;
            }
            let page_id = int(ptr, 16)?;
            let file_id = word(ptr, 20)?;
            let slot_id = word(ptr, 22)?;
            read_node(lob_pages, page_id, file_id, slot_id, 0, &mut out)?;
            Some(out)
        }
        _ => None,
    }
}
