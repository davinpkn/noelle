//! Rewrites `GEOGRAPHY::Point(lat, lon, srid)` before `sqlparser` sees it.
//!
//! `sqlparser` reads the T-SQL constructor as a `::` cast to a custom type and
//! only accepts bare words or numbers as type modifiers. The corpus passes
//! qualified columns (`t.lat`), session variables (`@lat`) and negative
//! literals, all of which are a parse error there. The rewrite turns the
//! constructor into the plain call `NOELLE_GEOGRAPHY_POINT(…)`, which the
//! adapter lowers to [`crate::ir::Expr::GeographyPoint`].
//!
//! Strings, comments and bracketed identifiers are copied verbatim, and
//! newlines inside a rewritten span are preserved so parser error line numbers
//! stay true. `GEOMETRY::Point` is deliberately not rewritten: `geometry` is
//! planar and out of the modelled surface.

use super::text;

/// The function name the constructor is rewritten to. It is internal to the
/// front end; user SQL never needs to spell it.
pub(crate) const POINT_FUNCTION: &str = "NOELLE_GEOGRAPHY_POINT";

/// Rewrites every `GEOGRAPHY::Point` occurrence outside literals and comments.
#[must_use]
pub(crate) fn rewrite_geography_points(source: &str) -> String {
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
        } else if text::word_at(&chars, i, "GEOGRAPHY")
            && let Some(end) = constructor_end(&chars, i)
        {
            // Preserve the span's newlines: a rewrite must not move an error
            // line.
            for character in &chars[i..end] {
                if *character == '\n' {
                    out.push('\n');
                }
            }
            out.push_str(POINT_FUNCTION);
            i = end;
        } else {
            out.push(c);
            i += 1;
        }
    }
    out
}

/// Matches `GEOGRAPHY [ws] :: [ws] Point [ws] (` and returns the index just
/// past `Point` (before the parenthesis).
fn constructor_end(chars: &[char], start: usize) -> Option<usize> {
    let mut i = start + "GEOGRAPHY".len();
    i = skip_whitespace(chars, i);
    if chars.get(i) != Some(&':') || chars.get(i + 1) != Some(&':') {
        return None;
    }
    i = skip_whitespace(chars, i + 2);
    if !text::word_at(chars, i, "POINT") {
        return None;
    }
    let end = i + "POINT".len();
    // Require the call parenthesis; a bare `GEOGRAPHY::Point` is not a value.
    if chars.get(skip_whitespace(chars, end)) != Some(&'(') {
        return None;
    }
    Some(end)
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
    fn rewrites_qualified_columns_and_variables() {
        let sql = "SELECT GEOGRAPHY::Point(t.lat, t.lon, 4326).STDistance(\
                   GEOGRAPHY::Point(@lat, -23.5, 4326)) FROM t";
        let rewritten = rewrite_geography_points(sql);
        assert_eq!(rewritten.matches(POINT_FUNCTION).count(), 2);
        assert!(!rewritten.to_uppercase().contains("::POINT"));
        assert!(rewritten.contains("NOELLE_GEOGRAPHY_POINT(t.lat, t.lon, 4326)"));
        assert!(rewritten.contains("NOELLE_GEOGRAPHY_POINT(@lat, -23.5, 4326)"));
    }

    #[test]
    fn accepts_space_around_the_colons() {
        let rewritten = rewrite_geography_points("SELECT geography :: point (1, 2, 4326)");
        assert!(rewritten.contains("NOELLE_GEOGRAPHY_POINT (1, 2, 4326)"));
    }

    #[test]
    fn leaves_strings_comments_and_identifiers_alone() {
        let sql = "SELECT 'GEOGRAPHY::Point(0,0,4326)', [GEOGRAPHY::Point] \
                   -- GEOGRAPHY::Point(0,0,4326)\n/* GEOGRAPHY::Point */ FROM t";
        let rewritten = rewrite_geography_points(sql);
        assert_eq!(rewritten, sql);
    }

    #[test]
    fn preserves_line_numbers() {
        let sql = "SELECT GEOGRAPHY::Point(1,\n2,\n4326)";
        let rewritten = rewrite_geography_points(sql);
        assert_eq!(sql.lines().count(), rewritten.lines().count());
    }

    #[test]
    fn leaves_geometry_alone() {
        let sql = "SELECT GEOMETRY::Point(0, 0, 4326)";
        assert_eq!(rewrite_geography_points(sql), sql);
    }
}
