//! Rewrites `NEXT VALUE FOR [schema.]name` before `sqlparser` sees it.
//!
//! `sqlparser`'s `MsSqlDialect` does not accept SQL Server's `NEXT VALUE FOR`
//! expression in all positions (such as `DEFAULT (NEXT VALUE FOR ...)` or
//! arithmetic expressions). Rewriting it to `NOELLE_NEXT_VALUE_FOR('name')`
//! lets `sqlparser` parse it everywhere an expression is allowed, while
//! preserving newlines so error line numbers remain exact.

use super::text;

/// The internal function name `NEXT VALUE FOR` is rewritten to before
/// `sqlparser` runs; the adapter lowers it to [`crate::ir::Expr::NextValueFor`].
pub(crate) const NEXT_VALUE_FUNCTION: &str = "NOELLE_NEXT_VALUE_FOR";

/// Rewrites every `NEXT VALUE FOR [schema.]name` outside literals and comments.
#[must_use]
pub(crate) fn rewrite_next_value_for(source: &str) -> String {
    let chars: Vec<char> = source.chars().collect();
    let mut out = String::with_capacity(source.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\'' {
            i = text::copy_string(&chars, i, &mut out);
        } else if c == '-' && chars.get(i + 1) == Some(&'-') {
            i = text::copy_line_comment(&chars, i, &mut out);
        } else if c == '/' && chars.get(i + 1) == Some(&'*') {
            i = text::copy_block_comment(&chars, i, &mut out);
        } else if c == '[' {
            i = text::copy_bracket(&chars, i, &mut out);
        } else if text::word_at(&chars, i, "NEXT")
            && let Some((name, end)) = match_next_value_for(&chars, i)
        {
            for character in &chars[i..end] {
                if *character == '\n' {
                    out.push('\n');
                }
            }
            out.push_str(NEXT_VALUE_FUNCTION);
            out.push_str("('");
            out.push_str(&name.replace('\'', "''"));
            out.push_str("')");
            i = end;
        } else {
            out.push(c);
            i += 1;
        }
    }
    out
}

/// Matches `NEXT <ws> VALUE <ws> FOR <ws> <qualified_name>` and returns
/// `(name, end_index)`.
fn match_next_value_for(chars: &[char], start: usize) -> Option<(String, usize)> {
    let mut i = start + "NEXT".len();
    let ws1 = skip_whitespace(chars, i);
    if ws1 == i || !text::word_at(chars, ws1, "VALUE") {
        return None;
    }
    i = ws1 + "VALUE".len();
    let ws2 = skip_whitespace(chars, i);
    if ws2 == i || !text::word_at(chars, ws2, "FOR") {
        return None;
    }
    i = ws2 + "FOR".len();
    let ws3 = skip_whitespace(chars, i);
    if ws3 == i {
        return None;
    }
    parse_qualified_name(chars, ws3)
}

fn parse_qualified_name(chars: &[char], start: usize) -> Option<(String, usize)> {
    let (first, mut i) = parse_identifier(chars, start)?;
    let mut name = first;
    let dot_pos = skip_whitespace(chars, i);
    if chars.get(dot_pos) == Some(&'.') {
        let after_dot = skip_whitespace(chars, dot_pos + 1);
        let (second, end) = parse_identifier(chars, after_dot)?;
        name.push('.');
        name.push_str(&second);
        i = end;
    }
    Some((name, i))
}

fn parse_identifier(chars: &[char], start: usize) -> Option<(String, usize)> {
    match chars.get(start)? {
        '[' => {
            let mut i = start + 1;
            let mut ident = String::new();
            while i < chars.len() {
                if chars[i] == ']' {
                    if chars.get(i + 1) == Some(&']') {
                        ident.push(']');
                        i += 2;
                    } else {
                        return if ident.is_empty() {
                            None
                        } else {
                            Some((ident, i + 1))
                        };
                    }
                } else {
                    ident.push(chars[i]);
                    i += 1;
                }
            }
            None
        }
        c if c.is_ascii_alphabetic() || *c == '_' => {
            let mut i = start;
            let mut ident = String::new();
            while let Some(&ch) = chars.get(i) {
                if ch.is_ascii_alphanumeric() || ch == '_' || ch == '$' || ch == '#' {
                    ident.push(ch);
                    i += 1;
                } else {
                    break;
                }
            }
            Some((ident, i))
        }
        _ => None,
    }
}

fn skip_whitespace(chars: &[char], start: usize) -> usize {
    let mut i = start;
    while matches!(chars.get(i), Some(character) if character.is_whitespace()) {
        i += 1;
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrites_qualified_and_bracketed_sequences() {
        let sql =
            "SELECT NEXT VALUE FOR dbo.seq1, NEXT VALUE FOR [dbo].[seq2], NEXT VALUE FOR seq3";
        let rewritten = rewrite_next_value_for(sql);
        assert_eq!(
            rewritten,
            "SELECT NOELLE_NEXT_VALUE_FOR('dbo.seq1'), NOELLE_NEXT_VALUE_FOR('dbo.seq2'), NOELLE_NEXT_VALUE_FOR('seq3')"
        );
    }

    #[test]
    fn rewrites_inside_default_clause() {
        let sql = "CREATE TABLE t (id INT DEFAULT (NEXT VALUE FOR dbo.s))";
        let rewritten = rewrite_next_value_for(sql);
        assert_eq!(
            rewritten,
            "CREATE TABLE t (id INT DEFAULT (NOELLE_NEXT_VALUE_FOR('dbo.s')))"
        );
    }

    #[test]
    fn leaves_strings_and_comments_alone() {
        let sql = "SELECT 'NEXT VALUE FOR dbo.s' -- NEXT VALUE FOR dbo.s\n";
        assert_eq!(rewrite_next_value_for(sql), sql);
    }
}
