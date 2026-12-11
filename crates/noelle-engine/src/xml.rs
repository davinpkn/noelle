//! The XML subset the corpus needs.
//!
//! SQL Server's `xml` type is a document stored as text; `.nodes('/path')`
//! turns element selections into rows and `.value('.', type)` reads a node's
//! text as a scalar. noelle keeps [`SqlValue::Xml`] as the raw text (the plan's
//! one-way door) and implements exactly that much navigation here.
//!
//! The scanner is deliberately tolerant about multiple root elements:
//! `CAST('<M>1</M><M>2</M>' AS XML)` is the corpus's way of turning a list into
//! rows, so a fragment is a valid value even though a strict XML document has
//! one root.

use noelle_types::{SqlType, SqlValue};

use crate::error::EngineError;
use crate::relational::coerce;

/// One element of a parsed fragment.
#[derive(Debug, Default)]
struct Element {
    name: String,
    /// The raw text between the tags, which is what `.query('.')` would return.
    inner: String,
    /// The decoded text of this element and its descendants, in document order.
    text: String,
    children: Vec<Element>,
}

/// The result of scanning a fragment: its top-level elements and the whole
/// fragment's text content.
#[derive(Debug, Default)]
struct Fragment {
    roots: Vec<Element>,
    text: String,
}

impl Fragment {
    fn parse(source: &str) -> Result<Self, EngineError> {
        let mut fragment = Self::default();
        let mut stack: Vec<Element> = Vec::new();
        // For each open element, the byte offset just after its opening tag.
        let mut starts: Vec<usize> = Vec::new();
        let mut position = 0;
        while let Some(relative) = source[position..].find('<') {
            let open = position + relative;
            if open > position {
                let text = decode_text(&source[position..open]);
                fragment.text.push_str(&text);
                for element in &mut stack {
                    element.text.push_str(&text);
                }
            }
            if source[open..].starts_with("<!--") {
                position = skip_until(source, open + 4, "-->", "comment")?;
                continue;
            }
            if source[open..].starts_with("<![CDATA[") {
                let end = skip_until(source, open + 9, "]]>", "CDATA section")?;
                let text = &source[open + 9..end - 3];
                fragment.text.push_str(text);
                for element in &mut stack {
                    element.text.push_str(text);
                }
                position = end;
                continue;
            }
            if source[open..].starts_with("<?") {
                position = skip_until(source, open + 2, "?>", "processing instruction")?;
                continue;
            }
            let Some(close) = source[open..].find('>').map(|offset| open + offset) else {
                return Err(malformed("unterminated tag"));
            };
            let body = &source[open + 1..close];
            if let Some(name) = body.strip_prefix('/') {
                let name = name.trim();
                let Some(mut element) = stack.pop() else {
                    return Err(malformed(&format!("unexpected closing tag </{name}>")));
                };
                if !element.name.eq_ignore_ascii_case(name) {
                    return Err(malformed(&format!(
                        "</{name}> does not close <{}>",
                        element.name
                    )));
                }
                let start = starts.pop().unwrap_or(close);
                element.inner = source[start..open].to_owned();
                push(&mut stack, &mut fragment, element);
            } else if body.ends_with('/') {
                let element = Element {
                    name: element_name(body),
                    ..Element::default()
                };
                push(&mut stack, &mut fragment, element);
            } else {
                stack.push(Element {
                    name: element_name(body),
                    ..Element::default()
                });
                starts.push(close + 1);
            }
            position = close + 1;
        }
        if !stack.is_empty() {
            return Err(malformed("unclosed element"));
        }
        let trailing = &source[position..];
        if !trailing.is_empty() {
            let text = decode_text(trailing);
            fragment.text.push_str(&text);
        }
        Ok(fragment)
    }
}

fn element_name(body: &str) -> String {
    body.split(|character: char| character.is_whitespace() || character == '/')
        .next()
        .unwrap_or("")
        .to_owned()
}

fn push(stack: &mut [Element], fragment: &mut Fragment, element: Element) {
    match stack.last_mut() {
        Some(parent) => parent.children.push(element),
        None => fragment.roots.push(element),
    }
}

fn skip_until(
    source: &str,
    from: usize,
    terminator: &str,
    construct: &str,
) -> Result<usize, EngineError> {
    source[from..]
        .find(terminator)
        .map(|offset| from + offset + terminator.len())
        .ok_or_else(|| malformed(&format!("unterminated {construct}")))
}

fn malformed(message: &str) -> EngineError {
    EngineError::new(9420, 16, 1, format!("XML parsing: {message}"), 1)
}

/// Decodes the predefined entities and numeric character references, so the
/// text of `<M>&lt;x&gt;</M>` is `<x>`.
fn decode_text(text: &str) -> String {
    let mut decoded = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(ampersand) = rest.find('&') {
        decoded.push_str(&rest[..ampersand]);
        let tail = &rest[ampersand..];
        let Some(semicolon) = tail.find(';') else {
            decoded.push_str(tail);
            return decoded;
        };
        let entity = &tail[1..semicolon];
        match entity {
            "lt" => decoded.push('<'),
            "gt" => decoded.push('>'),
            "amp" => decoded.push('&'),
            "quot" => decoded.push('"'),
            "apos" => decoded.push('\''),
            _ => {
                if let Some(number) = entity
                    .strip_prefix("#x")
                    .or_else(|| entity.strip_prefix("#X"))
                    .and_then(|digits| u32::from_str_radix(digits, 16).ok())
                    .and_then(char::from_u32)
                {
                    decoded.push(number);
                } else if let Some(character) = entity
                    .strip_prefix('#')
                    .and_then(|digits| digits.parse::<u32>().ok())
                    .and_then(char::from_u32)
                {
                    decoded.push(character);
                } else {
                    decoded.push_str(&tail[..=semicolon]);
                }
            }
        }
        rest = &tail[semicolon + 1..];
    }
    decoded.push_str(rest);
    decoded
}

/// Splits a `/`-separated element path. Predicates, attributes, `text()`,
/// `*` and the descendant axis are rejected by the caller, which reports them
/// as unsupported constructs.
fn path_segments(path: &str) -> Option<Vec<&str>> {
    let path = path.trim();
    if path.is_empty() {
        return None;
    }
    let mut segments = Vec::new();
    for segment in path.split('/') {
        if segment.is_empty() {
            continue;
        }
        if !segment
            .chars()
            .all(|character| character.is_alphanumeric() || matches!(character, '_' | '-' | '.'))
        {
            return None;
        }
        segments.push(segment);
    }
    if segments.is_empty() {
        return None;
    }
    Some(segments)
}

/// The inner XML of every element matched by `path`.
///
/// `path` must be absolute (`/M`, `/DocumentElement/dados`) or a bare element
/// name; the corpus uses no predicates or attributes.
pub(crate) fn nodes(document: &str, path: &str) -> Result<Vec<String>, EngineError> {
    let Some(segments) = path_segments(path) else {
        return Err(EngineError::unsupported(format!("XML path '{path}'"), 1));
    };
    let fragment = Fragment::parse(document)?;
    let mut matched: Vec<&Element> = fragment.roots.iter().collect();
    for (index, segment) in segments.iter().enumerate() {
        matched.retain(|element| element.name.eq_ignore_ascii_case(segment));
        if index + 1 < segments.len() {
            matched = matched
                .into_iter()
                .flat_map(|element| element.children.iter())
                .collect();
        }
    }
    Ok(matched
        .into_iter()
        .map(|element| element.inner.clone())
        .collect())
}

/// One step of a `value()` path: an element name (with an optional 1-based
/// position) or `text()`.
struct ValueStep<'a> {
    name: &'a str,
    index: Option<usize>,
    text: bool,
}

fn value_step(segment: &str) -> Option<ValueStep<'_>> {
    let segment = segment.trim();
    if segment == "text()" {
        return Some(ValueStep {
            name: "",
            index: None,
            text: true,
        });
    }
    let (name, index) = match segment.strip_suffix(']') {
        Some(rest) => {
            let (name, digits) = rest.rsplit_once('[')?;
            (name.trim(), Some(digits.trim().parse::<usize>().ok()?))
        }
        None => (segment, None),
    };
    let valid = !name.is_empty()
        && name
            .chars()
            .all(|character| character.is_alphanumeric() || matches!(character, '_' | '-' | '.'));
    valid.then_some(ValueStep {
        name,
        index,
        text: false,
    })
}

/// The text selected by a relative `value()` path.
///
/// The first step matches the fragment's top-level elements, which is the
/// context a `nodes()` row loses when it is stored as text; later steps match
/// children. A step may carry `[n]`; without one the first match's string value
/// is used, as SQL Server's `value()` requires a singleton.
fn select_text(fragment: &Fragment, path: &str) -> Result<Option<String>, EngineError> {
    let mut path = path.trim();
    // `(a/text())[1]`: the parenthesised path is evaluated, then indexed.
    if path.starts_with('(') {
        let mut depth = 0_usize;
        for (index, character) in path.char_indices() {
            match character {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        path = &path[1..index];
                        break;
                    }
                }
                _ => {}
            }
        }
    }
    let mut segments = path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .peekable();
    let Some(first) = segments.next() else {
        return Err(EngineError::unsupported(
            format!("XML value path '{path}'"),
            1,
        ));
    };
    let Some(first) = value_step(first) else {
        return Err(EngineError::unsupported(
            format!("XML value path '{path}'"),
            1,
        ));
    };
    if first.text {
        return Ok(Some(fragment.text.clone()));
    }
    let mut matched: Vec<&Element> = fragment
        .roots
        .iter()
        .filter(|element| element.name.eq_ignore_ascii_case(first.name))
        .collect();
    if let Some(index) = first.index {
        matched = matched
            .get(index.saturating_sub(1))
            .copied()
            .into_iter()
            .collect();
    }
    for segment in segments {
        let Some(step) = value_step(segment) else {
            return Err(EngineError::unsupported(
                format!("XML value path '{path}'"),
                1,
            ));
        };
        if step.text {
            return Ok(matched.first().map(|element| element.text.clone()));
        }
        let mut next: Vec<&Element> = matched
            .into_iter()
            .flat_map(|element| element.children.iter())
            .filter(|element| element.name.eq_ignore_ascii_case(step.name))
            .collect();
        if let Some(index) = step.index {
            next = next
                .get(index.saturating_sub(1))
                .copied()
                .into_iter()
                .collect();
        }
        matched = next;
    }
    Ok(matched.first().map(|element| element.text.clone()))
}

/// `value(path, type)` on an XML value: the selected text coerced to
/// `data_type`. `.` reads the whole fragment's text.
pub(crate) fn value(
    value: &SqlValue,
    path: &str,
    data_type: SqlType,
) -> Result<SqlValue, EngineError> {
    let text = match value {
        SqlValue::Null => return Ok(SqlValue::Null),
        SqlValue::Xml(text) | SqlValue::String(text) => text,
        other => {
            return Err(EngineError::unsupported(
                format!(
                    "XML value() on {}",
                    other
                        .data_type()
                        .map_or("NULL".to_owned(), |t| t.display_name())
                ),
                1,
            ));
        }
    };
    let fragment = Fragment::parse(text)?;
    let text = if path.trim() == "." {
        Some(fragment.text.clone())
    } else {
        select_text(&fragment, path)?
    };
    match text {
        Some(text) => coerce(SqlValue::String(text), data_type),
        None => Ok(SqlValue::Null),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nodes_selects_absolute_paths() {
        assert_eq!(
            nodes("<M>1</M><M>2</M>", "/M").expect("valid fragment"),
            vec!["1".to_owned(), "2".to_owned()]
        );
        assert_eq!(
            nodes(
                "<DocumentElement><dados>a</dados><dados>b</dados></DocumentElement>",
                "/DocumentElement/dados"
            )
            .expect("valid fragment"),
            vec!["a".to_owned(), "b".to_owned()]
        );
        assert!(
            nodes("<M>1</M>", "/Other")
                .expect("valid fragment")
                .is_empty()
        );
    }

    #[test]
    fn value_reads_descendant_text() {
        assert_eq!(
            value(&SqlValue::Xml("<M>1</M>".to_owned()), ".", SqlType::Int)
                .expect("valid fragment"),
            SqlValue::Int(1)
        );
        assert_eq!(
            value(
                &SqlValue::Xml("<a>1<b>2</b>3</a>".to_owned()),
                ".",
                SqlType::VarChar { length: 10 }
            )
            .expect("valid fragment"),
            SqlValue::String("123".to_owned())
        );
    }

    #[test]
    fn value_selects_children_and_positions() {
        // The shape `nodes('//row')` produces: the row's children are the
        // fragment, so a relative step names one of them.
        let row = SqlValue::Xml("<c>7</c><c>Carreira</c>".to_owned());
        assert_eq!(
            value(&row, "c[1]", SqlType::Int).expect("valid fragment"),
            SqlValue::Int(7)
        );
        assert_eq!(
            value(&row, "c[2]", SqlType::VarChar { length: 20 }).expect("valid fragment"),
            SqlValue::String("Carreira".to_owned())
        );
        // Without an index the first match wins, like a singleton value().
        assert_eq!(
            value(&row, "c", SqlType::Int).expect("valid fragment"),
            SqlValue::Int(7)
        );
        // An absolute-looking path still works on a nodes() row.
        let row = SqlValue::Xml("<name>Ana</name><badge>9</badge>".to_owned());
        assert_eq!(
            value(&row, "badge[1]", SqlType::Int).expect("valid fragment"),
            SqlValue::Int(9)
        );
        assert_eq!(
            value(
                &SqlValue::Xml("<a><b>4</b></a>".to_owned()),
                "a/b[1]",
                SqlType::Int
            )
            .expect("valid fragment"),
            SqlValue::Int(4)
        );
        // A `nodes()` row stores the element's content, so `(child/text())[1]`
        // starts from those top-level children.
        assert_eq!(
            value(
                &SqlValue::Xml("<text>5</text>".to_owned()),
                "(text/text())[1]",
                SqlType::Int
            )
            .expect("valid fragment"),
            SqlValue::Int(5)
        );
        // No match is an empty sequence, which value() returns as NULL.
        assert_eq!(
            value(&row, "Missing[1]", SqlType::Int).expect("valid fragment"),
            SqlValue::Null
        );
    }

    #[test]
    fn entities_are_decoded() {
        assert_eq!(
            value(
                &SqlValue::Xml("<a>x &lt; y &amp; z</a>".to_owned()),
                ".",
                SqlType::VarChar { length: 20 }
            )
            .expect("valid fragment"),
            SqlValue::String("x < y & z".to_owned())
        );
    }

    #[test]
    fn malformed_fragments_are_9420() {
        assert_eq!(
            value(&SqlValue::Xml("<a>1</b>".to_owned()), ".", SqlType::Int)
                .expect_err("mismatched tags")
                .number,
            9420
        );
    }
}
