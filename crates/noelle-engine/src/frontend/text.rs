//! Byte-preserving scanners shared by the pre-parse rewrites in [`super`].
//!
//! Both [`super::hints`] and [`super::spatial`] rewrite SQL text before
//! `sqlparser` sees it. They must copy string literals, comments and bracketed
//! identifiers verbatim, or they would rewrite the inside of a literal, and
//! they must preserve newlines so parser error lines stay true.

/// Copies a `'…'` literal (including the doubled-quote escape) and returns the
/// index just past it.
pub(crate) fn copy_string(chars: &[char], start: usize, out: &mut String) -> usize {
    let mut i = start;
    out.push(chars[i]);
    i += 1;
    while i < chars.len() {
        out.push(chars[i]);
        if chars[i] == '\'' {
            if chars.get(i + 1) == Some(&'\'') {
                out.push('\'');
                i += 2;
                continue;
            }
            return i + 1;
        }
        i += 1;
    }
    i
}

/// Copies a `-- …` comment through its newline.
pub(crate) fn copy_line_comment(chars: &[char], start: usize, out: &mut String) -> usize {
    let mut i = start;
    while i < chars.len() {
        out.push(chars[i]);
        i += 1;
        if chars[i - 1] == '\n' {
            break;
        }
    }
    i
}

/// Copies a `/* … */` comment.
pub(crate) fn copy_block_comment(chars: &[char], start: usize, out: &mut String) -> usize {
    let mut i = start;
    while i < chars.len() {
        out.push(chars[i]);
        if chars[i] == '*' && chars.get(i + 1) == Some(&'/') {
            out.push('/');
            return i + 2;
        }
        i += 1;
    }
    i
}

/// Copies a `[…]` identifier (including the `]]` escape).
pub(crate) fn copy_bracket(chars: &[char], start: usize, out: &mut String) -> usize {
    let mut i = start;
    out.push(chars[i]);
    i += 1;
    while i < chars.len() {
        out.push(chars[i]);
        if chars[i] == ']' {
            if chars.get(i + 1) == Some(&']') {
                out.push(']');
                i += 2;
                continue;
            }
            return i + 1;
        }
        i += 1;
    }
    i
}

/// True when `word` appears at `start` with identifier boundaries on both
/// sides, ignoring ASCII case.
pub(crate) fn word_at(chars: &[char], start: usize, word: &str) -> bool {
    let word: Vec<char> = word.chars().collect();
    if start + word.len() > chars.len() {
        return false;
    }
    for (offset, expected) in word.iter().enumerate() {
        if !chars[start + offset].eq_ignore_ascii_case(expected) {
            return false;
        }
    }
    let before_ok =
        start == 0 || !chars[start - 1].is_ascii_alphanumeric() && chars[start - 1] != '_';
    let after = start + word.len();
    let after_ok =
        after == chars.len() || !chars[after].is_ascii_alphanumeric() && chars[after] != '_';
    before_ok && after_ok
}
