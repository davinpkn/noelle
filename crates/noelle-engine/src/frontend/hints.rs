//! Normalises T-SQL table and query hints before `sqlparser` sees them.
//!
//! Locking hints change what a statement waits for, so a table reference
//! keeps them as `WITH (NOLOCK, …)`, which `sqlparser` reads into the table
//! factor. Everything else is removed: query hints (`OPTION (…)`), access-path
//! hints (`INDEX(…)`, `FORCESEEK`) and hints on an `INSERT`/`MERGE` target,
//! which `sqlparser` rejects. The legacy `t (NOLOCK)` form becomes
//! `t WITH (NOLOCK)`. Line numbers are preserved. Strings, comments and
//! bracketed identifiers are copied verbatim by the scanners in
//! [`super::text`].

use super::text::{copy_block_comment, copy_bracket, copy_line_comment, copy_string, word_at};

/// Keeps locking table hints in `WITH (…)` form and removes the rest.
#[must_use]
pub(crate) fn strip_hints(source: &str) -> String {
    let chars: Vec<char> = source.chars().collect();
    let mut out = String::with_capacity(source.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\'' {
            i = copy_string(&chars, i, &mut out);
        } else if c == '-' && chars.get(i + 1) == Some(&'-') {
            i = copy_line_comment(&chars, i, &mut out);
        } else if c == '/' && chars.get(i + 1) == Some(&'*') {
            i = copy_block_comment(&chars, i, &mut out);
        } else if c == '[' {
            i = copy_bracket(&chars, i, &mut out);
        } else if c == '('
            && let Some(close) = legacy_table_hint(&chars, i)
        {
            let inner: String = chars[i + 1..close].iter().collect();
            replace_hint(&mut out, &inner, &chars[i..=close]);
            i = close + 1;
        } else if word_at(&chars, i, "WITH") || word_at(&chars, i, "OPTION") {
            let word_len = if word_at(&chars, i, "WITH") { 4 } else { 6 };
            let mut open = i + word_len;
            while matches!(chars.get(open), Some(c) if c.is_whitespace()) {
                open += 1;
            }
            if chars.get(open) == Some(&'(')
                && let Some(close) = matching_paren(&chars, open)
            {
                let inner: String = chars[open + 1..close].iter().collect();
                if is_hint_list(&inner) {
                    if word_len == 4 {
                        replace_hint(&mut out, &inner, &chars[i..=close]);
                    } else {
                        push_newlines(&mut out, &chars[i..=close]);
                    }
                    i = close + 1;
                    continue;
                }
            }
            out.push(c);
            i += 1;
        } else if let Some(hint_len) = join_hint_at(&chars, i) {
            push_newlines(&mut out, &chars[i..i + hint_len]);
            i += hint_len;
        } else {
            out.push(c);
            i += 1;
        }
    }
    out
}

/// Returns the length of a SQL Server join hint (`LOOP`, `HASH`, `MERGE`,
/// `REMOTE`) at `i` when immediately followed by whitespace and `JOIN`.
fn join_hint_at(chars: &[char], i: usize) -> Option<usize> {
    let hint_len = if word_at(chars, i, "LOOP") || word_at(chars, i, "HASH") {
        4
    } else if word_at(chars, i, "MERGE") {
        5
    } else if word_at(chars, i, "REMOTE") {
        6
    } else {
        return None;
    };
    let mut next = i + hint_len;
    if !matches!(chars.get(next), Some(c) if c.is_whitespace()) {
        return None;
    }
    while matches!(chars.get(next), Some(c) if c.is_whitespace()) {
        next += 1;
    }
    word_at(chars, next, "JOIN").then_some(hint_len)
}

/// Replaces a hint list with ` ` plus its newlines, so line numbers hold.
fn push_newlines(out: &mut String, replaced: &[char]) {
    for ch in replaced {
        if *ch == '\n' {
            out.push('\n');
        }
    }
    out.push(' ');
}

/// The locking hints that change what a statement waits for.
const LOCK_HINTS: &[&str] = &[
    "NOLOCK",
    "READUNCOMMITTED",
    "UPDLOCK",
    "HOLDLOCK",
    "SERIALIZABLE",
    "REPEATABLEREAD",
    "TABLOCK",
    "TABLOCKX",
    "XLOCK",
    "READPAST",
];

/// Writes the locking hints of `inner` as `WITH (…)` when the table they
/// follow is one `sqlparser` accepts hints on; otherwise drops them.
fn replace_hint(out: &mut String, inner: &str, replaced: &[char]) {
    let kept: Vec<String> = inner
        .split(',')
        .map(|part| part.trim().to_uppercase())
        .filter(|part| LOCK_HINTS.contains(&part.as_str()))
        .collect();
    if kept.is_empty() || !accepts_table_hints(out) {
        push_newlines(out, replaced);
        return;
    }
    if !out.ends_with(char::is_whitespace) {
        out.push(' ');
    }
    out.push_str("WITH (");
    out.push_str(&kept.join(", "));
    out.push(')');
    push_newlines(out, replaced);
}

/// Whether the table reference just written follows a keyword whose table
/// `sqlparser` reads hints for. `INSERT INTO t WITH (…)` and `MERGE` targets
/// fail to parse with them.
fn accepts_table_hints(out: &str) -> bool {
    let mut words = 0;
    for word in out
        .rsplit(|ch: char| ch.is_whitespace() || matches!(ch, '.' | '[' | ']'))
        .filter(|word| !word.is_empty())
    {
        if word.contains([',', '(', ')', ';', '=']) {
            return true;
        }
        let word = word.to_ascii_uppercase();
        match word.as_str() {
            "INTO" | "INSERT" | "MERGE" | "USING" => return false,
            "FROM" | "JOIN" | "UPDATE" | "DELETE" | "APPLY" => return true,
            _ => {}
        }
        words += 1;
        if words > 4 {
            return true;
        }
    }
    true
}

fn matching_paren(chars: &[char], open: usize) -> Option<usize> {
    let mut depth = 0_usize;
    let mut i = open;
    while i < chars.len() {
        match chars[i] {
            '(' => depth += 1,
            ')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Returns the closing paren of a legacy table hint written without `WITH`,
/// such as `FROM t (NOLOCK)`.
///
/// Only locking hints are accepted, and only where a table name or alias
/// precedes the parenthesis, so a function call is never mistaken for one.
fn legacy_table_hint(chars: &[char], open: usize) -> Option<usize> {
    let before = chars[..open]
        .iter()
        .rposition(|ch| !ch.is_whitespace())
        .map(|index| chars[index])?;
    if !(before.is_alphanumeric() || before == '_' || before == ']' || before == ')') {
        return None;
    }
    let close = matching_paren(chars, open)?;
    let inner: String = chars[open + 1..close].iter().collect();
    if inner.trim().is_empty() {
        return None;
    }
    let all_locking = inner.split(',').all(|part| {
        let token = part.trim();
        let token = token
            .split(|ch: char| ch.is_whitespace() || ch == '(')
            .next()
            .unwrap_or("");
        const LOCKING: &[&str] = &[
            "NOLOCK",
            "READPAST",
            "ROWLOCK",
            "UPDLOCK",
            "HOLDLOCK",
            "TABLOCK",
            "TABLOCKX",
            "XLOCK",
            "PAGLOCK",
            "NOWAIT",
            "READUNCOMMITTED",
            "READCOMMITTED",
            "REPEATABLEREAD",
            "SERIALIZABLE",
            "SNAPSHOT",
            "NOEXPAND",
        ];
        LOCKING.iter().any(|hint| token.eq_ignore_ascii_case(hint))
    });
    all_locking.then_some(close)
}

fn is_hint_list(inner: &str) -> bool {
    if inner.trim().is_empty() {
        return false;
    }
    inner.split(',').all(|part| {
        let token = part.trim().trim_start_matches('(').to_uppercase();
        const HINTS: &[&str] = &[
            "NOLOCK",
            "READPAST",
            "ROWLOCK",
            "UPDLOCK",
            "HOLDLOCK",
            "TABLOCK",
            "TABLOCKX",
            "XLOCK",
            "PAGLOCK",
            "NOWAIT",
            "READUNCOMMITTED",
            "READCOMMITTED",
            "REPEATABLEREAD",
            "SERIALIZABLE",
            "SNAPSHOT",
            "INDEX",
            "FORCESEEK",
            "FORCESCAN",
            "MAXDOP",
            "RECOMPILE",
            "FAST",
            "FORCE",
            "HASH",
            "LOOP",
            "MERGE",
            "OPTIMIZE",
            "USE",
            "IGNORE",
            "KEEP",
            "NOEXPAND",
            "NO_PERFORMANCE_SPOOL",
            "QUERYTRACEON",
            "PARAMETERIZATION",
            "CONCAT",
            "DISABLE_OPTIMIZED_NESTED_LOOP",
        ];
        HINTS.iter().any(|hint| token.starts_with(hint))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_locking_hints_and_strips_the_rest() {
        let sql = "SELECT * FROM a WITH (NOLOCK) JOIN b WITH (NOLOCK, ROWLOCK, INDEX(ix)) ON a.id = b.id OPTION (RECOMPILE)";
        let stripped = strip_hints(sql);
        assert!(stripped.contains("FROM a WITH (NOLOCK)"), "{stripped}");
        assert!(stripped.contains("JOIN b WITH (NOLOCK)"), "{stripped}");
        assert!(!stripped.contains("ROWLOCK"));
        assert!(!stripped.contains("INDEX"));
        assert!(!stripped.contains("RECOMPILE"));
    }

    #[test]
    fn strips_hints_on_insert_and_merge_targets() {
        let stripped = strip_hints("INSERT INTO dbo.t WITH (TABLOCK) (a) VALUES (1)");
        assert!(!stripped.contains("TABLOCK"), "{stripped}");
        let stripped = strip_hints("MERGE dbo.t WITH (HOLDLOCK) AS target USING s ON 1 = 1");
        assert!(!stripped.contains("HOLDLOCK"), "{stripped}");
    }

    #[test]
    fn keeps_ctes_and_strings() {
        let sql = "WITH cte AS (SELECT 'WITH (NOLOCK)' AS x FROM t) SELECT * FROM cte";
        let stripped = strip_hints(sql);
        assert!(stripped.contains("WITH cte AS"));
        assert!(stripped.contains("'WITH (NOLOCK)'"));
    }

    #[test]
    fn rewrites_legacy_hints_written_without_with() {
        let sql = "SELECT * FROM a (NOLOCK) JOIN b x (NOLOCK, ROWLOCK) ON a.id = b.id";
        let stripped = strip_hints(sql);
        assert!(stripped.contains("FROM a WITH (NOLOCK)"), "{stripped}");
        assert!(stripped.contains("JOIN b x WITH (NOLOCK)"), "{stripped}");
    }

    #[test]
    fn keeps_function_calls_that_look_like_hints() {
        let sql = "SELECT LEFT(name, 2) FROM a (NOLOCK)";
        let stripped = strip_hints(sql);
        assert!(stripped.contains("LEFT(name, 2)"), "{stripped}");
    }

    #[test]
    fn preserves_line_numbers() {
        let sql = "SELECT 1\nFROM a WITH (\nNOLOCK\n)\nWHERE a.id = 1";
        let stripped = strip_hints(sql);
        assert_eq!(sql.lines().count(), stripped.lines().count());
    }
}
