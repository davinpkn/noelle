//! Schema-script loading.
//!
//! `--schema` is the only way tables and routines enter the catalog. The loader
//! executes the file batch by batch exactly as the server would receive it, so
//! a `GO` closes a procedure (or function) definition. The first error stops
//! the load and is annotated with the object declaration it belongs to.

use crate::error::EngineError;
use crate::executor::{Engine, Session};

/// A schema object that failed to load in lenient mode.
#[derive(Debug, Clone)]
pub struct SchemaFailure {
    pub object: Option<String>,
    pub line: usize,
    pub number: u32,
    pub message: String,
}

/// Result of a lenient load.
#[derive(Debug, Clone, Default)]
pub struct SchemaReport {
    pub loaded: usize,
    pub failures: Vec<SchemaFailure>,
}

/// Loads `source` into `database`, creating the database if needed.
pub fn load(engine: &Engine, database: &str, source: &str) -> Result<(), EngineError> {
    engine.catalog_mut().ensure_database(database);
    let mut session = Session::new(database, "schema_loader");

    for batch in batches(source) {
        if batch.text.trim().is_empty() {
            continue;
        }
        execute_batch(engine, &mut session, &batch)?;
    }
    Ok(())
}

/// Loads every batch it can, collecting failures instead of stopping.
///
/// Used for an external reference schema: an unsupported view or procedure
/// should not prevent the tables and the rest of the catalog from loading.
pub fn load_lenient(engine: &Engine, database: &str, source: &str) -> SchemaReport {
    engine.catalog_mut().ensure_database(database);
    let mut session = Session::new(database, "schema_loader");
    let mut report = SchemaReport::default();

    for batch in batches(source) {
        if batch.text.trim().is_empty() {
            continue;
        }
        match execute_batch(engine, &mut session, &batch) {
            Ok(()) => report.loaded += 1,
            Err(error) => {
                let (object, line) = match object_at(
                    &batch.text,
                    usize::try_from(error.line).unwrap_or(1).max(1),
                    batch.start_line,
                ) {
                    Some((object, line)) => (Some(object), line),
                    None => (None, batch.start_line),
                };
                report.failures.push(SchemaFailure {
                    object,
                    line,
                    number: error.number,
                    message: error.message,
                });
            }
        }
    }
    report
}

fn execute_batch(engine: &Engine, session: &mut Session, batch: &Batch) -> Result<(), EngineError> {
    let outcome = engine.execute(session, &batch.text);
    if let Some(mut error) = outcome.error {
        let relative = usize::try_from(error.line).unwrap_or(1).max(1);
        let absolute = batch.start_line + relative - 1;
        if let Some((object, line)) = object_at(&batch.text, relative, batch.start_line) {
            error.line = u32::try_from(line).unwrap_or(error.line);
            error.message = format!("{} (object '{}', line {})", error.message, object, line);
        } else {
            error.line = u32::try_from(absolute).unwrap_or(error.line);
        }
        return Err(error);
    }
    Ok(())
}

struct Batch {
    text: String,
    /// 1-based line number of the batch's first line in the whole file.
    start_line: usize,
}

/// Splits on lines that are only `GO` (optionally `GO <count>`, whose repeat
/// count is irrelevant because a schema script has no side effects to repeat).
fn batches(source: &str) -> Vec<Batch> {
    let mut batches = Vec::new();
    let mut start_line = 1;
    let mut current: Vec<&str> = Vec::new();
    for (index, line) in source.lines().enumerate() {
        let number = index + 1;
        if is_batch_separator(line) {
            if !current.is_empty() {
                batches.push(Batch {
                    text: current.join("\n"),
                    start_line,
                });
                current = Vec::new();
            }
            start_line = number + 1;
        } else {
            current.push(line);
        }
    }
    if !current.is_empty() {
        batches.push(Batch {
            text: current.join("\n"),
            start_line,
        });
    }
    batches
}

fn is_batch_separator(line: &str) -> bool {
    let text = line.split("--").next().unwrap_or("").trim();
    let mut words = text.split_whitespace();
    let Some(first) = words.next() else {
        return false;
    };
    if !first.eq_ignore_ascii_case("GO") {
        return false;
    }
    match words.next() {
        None => true,
        Some(count) => count.parse::<u32>().is_ok() && words.next().is_none(),
    }
}

/// The most recent `CREATE`/`ALTER` object declaration at or before a line,
/// falling back to the batch's first declaration when the engine reported only
/// `Line 1`.
fn object_at(text: &str, relative_line: usize, start_line: usize) -> Option<(String, usize)> {
    let mut found = None;
    let mut first = None;
    for (index, line) in text.lines().enumerate() {
        let Some(name) = declaration_name(line) else {
            continue;
        };
        let line_number = start_line + index;
        if first.is_none() {
            first = Some((name.clone(), line_number));
        }
        if index < relative_line {
            found = Some((name, line_number));
        }
    }
    found.or(first)
}

fn declaration_name(line: &str) -> Option<String> {
    let text = line.split("--").next().unwrap_or("").trim();
    let mut words = text.split_whitespace();
    let keyword = words.next()?;
    if !keyword.eq_ignore_ascii_case("CREATE") && !keyword.eq_ignore_ascii_case("ALTER") {
        return None;
    }
    let mut kind = words.next()?.to_uppercase();
    if kind == "OR" {
        if !words.next()?.eq_ignore_ascii_case("ALTER") {
            return None;
        }
        kind = words.next()?.to_uppercase();
    }
    if kind == "UNIQUE" {
        if !words.next()?.eq_ignore_ascii_case("INDEX") {
            return None;
        }
        kind = "INDEX".to_owned();
    }
    if !matches!(
        kind.as_str(),
        "TABLE" | "VIEW" | "INDEX" | "PROC" | "PROCEDURE" | "FUNCTION" | "TRIGGER"
    ) {
        return None;
    }
    let name = words
        .next()?
        .trim_matches(|character: char| matches!(character, '(' | ')' | ';' | ','))
        .to_owned();
    if name.is_empty() { None } else { Some(name) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_on_go_and_keeps_line_numbers() {
        let batches = batches("SELECT 1\nGO\nSELECT 2\nGO 2\n");
        assert_eq!(batches.len(), 2);
        assert_eq!(batches[0].text, "SELECT 1");
        assert_eq!(batches[0].start_line, 1);
        assert_eq!(batches[1].text, "SELECT 2");
        assert_eq!(batches[1].start_line, 3);
    }

    #[test]
    fn finds_the_declaration_for_an_error_line() {
        let text =
            "CREATE TABLE dbo.a (\n id int\n);\nCREATE TABLE dbo.b (\n id int CHECK (id > 0)\n);";
        assert_eq!(object_at(text, 4, 1), Some(("dbo.b".to_owned(), 4)));
        assert_eq!(object_at(text, 1, 1), Some(("dbo.a".to_owned(), 1)));
    }
}
