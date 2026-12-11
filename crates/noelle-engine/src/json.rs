//! The JSON subset `OPENJSON` needs.
//!
//! SQL Server's `OPENJSON` walks an array or object and yields one row per
//! element. The corpus passes arrays of numbers and arrays of flat objects, so
//! the path language here covers `$`, `.name` and `[index]`.

use noelle_types::SqlValue;
use serde_json::Value;

use crate::error::EngineError;

/// One row of an `OPENJSON` result without a `WITH` clause.
pub(crate) struct Row {
    pub key: String,
    pub value: Value,
}

/// Parses `document` and walks the optional `path`.
pub(crate) fn rows(document: &str, path: Option<&str>) -> Result<Vec<Row>, EngineError> {
    let root: Value = serde_json::from_str(document).map_err(|_| malformed())?;
    let selected = match path {
        None => &root,
        Some(path) => at(&root, path).ok_or_else(malformed)?,
    };
    let rows = match selected {
        Value::Array(items) => items
            .iter()
            .enumerate()
            .map(|(index, value)| Row {
                key: index.to_string(),
                value: value.clone(),
            })
            .collect(),
        Value::Object(members) => members
            .iter()
            .map(|(key, value)| Row {
                key: key.clone(),
                value: value.clone(),
            })
            .collect(),
        _ => Vec::new(),
    };
    Ok(rows)
}

/// Walks `$`, `$.name`, `$[n]` and combinations (`$.a[0].b`).
pub(crate) fn at<'a>(root: &'a Value, path: &str) -> Option<&'a Value> {
    let mut current = root;
    let mut rest = path.trim();
    rest = rest.strip_prefix('$').unwrap_or(rest);
    let mut chars = rest.char_indices().peekable();
    while let Some((index, character)) = chars.next() {
        match character {
            '.' => {}
            '[' => {
                let start = index + 1;
                let mut end = None;
                for (offset, next) in chars.by_ref() {
                    if next == ']' {
                        end = Some(offset);
                        break;
                    }
                }
                let end = end?;
                let position: usize = rest[start..end].trim().parse().ok()?;
                current = current.get(position)?;
            }
            _ => {
                let start = index;
                let mut end = rest.len();
                for (offset, next) in chars.by_ref() {
                    if next == '.' || next == '[' {
                        end = offset;
                        break;
                    }
                }
                let name = rest[start..end].trim().trim_matches('\'');
                if !name.is_empty() {
                    current = current.get(name)?;
                }
            }
        }
    }
    Some(current)
}

/// Converts one JSON value to the scalar SQL value `OPENJSON` yields.
pub(crate) fn to_value(value: &Value) -> SqlValue {
    match value {
        Value::Null => SqlValue::Null,
        Value::Bool(value) => SqlValue::Bit(*value),
        Value::Number(number) => {
            if let Some(value) = number.as_i64() {
                if let Ok(value) = i32::try_from(value) {
                    SqlValue::Int(value)
                } else {
                    SqlValue::BigInt(value)
                }
            } else if let Some(value) = number.as_f64() {
                SqlValue::Float(value)
            } else {
                SqlValue::Null
            }
        }
        Value::String(text) => SqlValue::String(text.clone()),
        other => SqlValue::String(other.to_string()),
    }
}

/// The `type` column `OPENJSON` reports: null 0, string 1, number 2, boolean
/// 3, array 4, object 5.
pub(crate) fn type_id(value: &Value) -> i32 {
    match value {
        Value::Null => 0,
        Value::String(_) => 1,
        Value::Number(_) => 2,
        Value::Bool(_) => 3,
        Value::Array(_) => 4,
        Value::Object(_) => 5,
    }
}

/// The text form of an element for the `value` column: strings are unquoted,
/// arrays and objects keep their JSON.
pub(crate) fn value_text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn malformed() -> EngineError {
    EngineError::new(13_609, 16, 1, "JSON text is not properly formatted.", 1)
}
