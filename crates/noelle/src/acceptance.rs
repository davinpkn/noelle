//! External acceptance profile runner.
//!
//! A profile is a directory with a `manifest.json` and the schema it names.
//! The runner loads the schema into a private engine, executes every documented
//! statement and compares its row count, column names and scalar values. It
//! exits `0` only when every check matches; a missing profile exits `64`.
//!
//! The committed profile under `tests/acceptance/profile` is synthetic so the
//! repository stays free of external schemas and object names.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use noelle_engine::{Engine, Session};
use noelle_types::SqlValue;
use serde::Deserialize;

/// Exit code for a profile directory that does not exist.
pub const EXIT_MISSING_PROFILE: i32 = 64;
/// Exit code for a mismatch or an unusable profile.
pub const EXIT_FAILURE: i32 = 1;

/// The manifest of one acceptance profile.
#[derive(Debug, Deserialize)]
pub struct Manifest {
    /// Schema script, relative to the profile directory.
    pub schema: String,
    /// Statements to execute and compare.
    #[serde(default)]
    pub checks: Vec<Check>,
    /// A write procedure to run twice, proving the sequence moves by `quantity`.
    #[serde(default)]
    pub sequence: Option<SequenceCheck>,
}

/// One documented statement.
#[derive(Debug, Deserialize)]
pub struct Check {
    pub name: String,
    pub sql: String,
    /// Documented number of rows.
    pub rows: usize,
    /// Documented column names, in order.
    pub columns: Vec<String>,
    /// Documented scalar values, row by row, as their displayed text.
    #[serde(default)]
    pub values: Vec<Vec<String>>,
}

/// A scalar write procedure used to verify sequence progression.
#[derive(Debug, Deserialize)]
pub struct SequenceCheck {
    /// Procedure name, `schema.name` or bare.
    pub procedure: String,
    /// Parameter name that receives the quantity.
    pub parameter: String,
    /// Quantity written on each call.
    pub quantity: i64,
    /// Sequence before the first call (normally `0`).
    #[serde(default)]
    pub start: i64,
    /// Result-set column that carries the sequence.
    #[serde(default = "default_column")]
    pub column: String,
}

fn default_column() -> String {
    "sequence".to_owned()
}

/// What a successful run did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub checks_run: usize,
    /// The sequence read after each of the two procedure calls.
    pub sequence_values: Vec<i64>,
}

/// Why a profile run failed.
#[derive(Debug)]
pub enum AcceptanceError {
    /// The profile directory is absent; the runner must not report success.
    MissingProfile(PathBuf),
    /// The profile exists but cannot be used.
    Invalid { path: PathBuf, detail: String },
    /// A documented statement did not match the manifest.
    Mismatch { name: String, detail: String },
    /// The engine rejected a statement or the schema.
    Engine(String),
}

impl AcceptanceError {
    /// The process exit code this failure requires.
    #[must_use]
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::MissingProfile(_) => EXIT_MISSING_PROFILE,
            _ => EXIT_FAILURE,
        }
    }
}

impl fmt::Display for AcceptanceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingProfile(path) => {
                write!(f, "acceptance profile not found: {}", path.display())
            }
            Self::Invalid { path, detail } => {
                write!(f, "invalid acceptance profile {}: {detail}", path.display())
            }
            Self::Mismatch { name, detail } => {
                write!(f, "acceptance check '{name}' failed: {detail}")
            }
            Self::Engine(detail) => write!(f, "acceptance statement failed: {detail}"),
        }
    }
}

impl std::error::Error for AcceptanceError {}

/// Runs the profile at `profile` and reports what matched.
pub fn run(profile: &Path) -> Result<Report, AcceptanceError> {
    if !profile.is_dir() {
        return Err(AcceptanceError::MissingProfile(profile.to_path_buf()));
    }
    let manifest_path = profile.join("manifest.json");
    let manifest_source =
        fs::read_to_string(&manifest_path).map_err(|error| AcceptanceError::Invalid {
            path: manifest_path.clone(),
            detail: error.to_string(),
        })?;
    let manifest: Manifest =
        serde_json::from_str(&manifest_source).map_err(|error| AcceptanceError::Invalid {
            path: manifest_path.clone(),
            detail: error.to_string(),
        })?;

    let schema_path = profile.join(&manifest.schema);
    let schema = fs::read_to_string(&schema_path).map_err(|error| AcceptanceError::Invalid {
        path: schema_path.clone(),
        detail: error.to_string(),
    })?;
    let engine = Engine::new();
    engine
        .load_schema("demo", &schema)
        .map_err(|error| AcceptanceError::Engine(format!("{}: {error}", schema_path.display())))?;

    let mut session = Session::new("demo", "sa");
    let mut checks_run = 0;
    for check in &manifest.checks {
        run_check(&engine, &mut session, check)?;
        checks_run += 1;
    }

    let mut sequence_values = Vec::new();
    if let Some(sequence) = &manifest.sequence {
        let quantity = SqlValue::BigInt(sequence.quantity);
        for _ in 0..2 {
            let arguments = [noelle_engine::ProcedureArgument {
                name: Some(sequence.parameter.clone()),
                value: Some(quantity.clone()),
                output: false,
                table: None,
            }];
            let called = engine.call_procedure(&mut session, &sequence.procedure, &arguments);
            if let Some(error) = called.outcome.error {
                return Err(AcceptanceError::Engine(format!(
                    "{}: {error}",
                    sequence.procedure
                )));
            }
            let value = called
                .outcome
                .result_sets
                .last()
                .and_then(|result| {
                    let index = result
                        .columns
                        .iter()
                        .position(|column| column.name.eq_ignore_ascii_case(&sequence.column))?;
                    result.rows.first().and_then(|row| row.get(index))
                })
                .ok_or_else(|| AcceptanceError::Mismatch {
                    name: sequence.procedure.clone(),
                    detail: format!("no '{}' column in the result", sequence.column),
                })?;
            let value = value
                .to_display_string()
                .trim()
                .parse::<i64>()
                .map_err(|_| AcceptanceError::Mismatch {
                    name: sequence.procedure.clone(),
                    detail: format!("'{}' is not an integer", value.to_display_string()),
                })?;
            sequence_values.push(value);
        }
        let expected = [
            sequence.start.saturating_add(sequence.quantity),
            sequence
                .start
                .saturating_add(sequence.quantity.saturating_mul(2)),
        ];
        if sequence_values.as_slice() != expected {
            return Err(AcceptanceError::Mismatch {
                name: sequence.procedure.clone(),
                detail: format!(
                    "sequence {:?} did not advance by {} from {}",
                    sequence_values, sequence.quantity, sequence.start
                ),
            });
        }
    }

    Ok(Report {
        checks_run,
        sequence_values,
    })
}

fn run_check(engine: &Engine, session: &mut Session, check: &Check) -> Result<(), AcceptanceError> {
    let outcome = engine.execute(session, &check.sql);
    if let Some(error) = outcome.error {
        return Err(AcceptanceError::Mismatch {
            name: check.name.clone(),
            detail: format!("SQL error: {error}"),
        });
    }
    let Some(result) = outcome.result_sets.first() else {
        return Err(AcceptanceError::Mismatch {
            name: check.name.clone(),
            detail: "the statement produced no result set".to_owned(),
        });
    };
    if result.rows.len() != check.rows {
        return Err(AcceptanceError::Mismatch {
            name: check.name.clone(),
            detail: format!("expected {} rows, got {}", check.rows, result.rows.len()),
        });
    }
    let columns: Vec<&str> = result
        .columns
        .iter()
        .map(|column| column.name.as_str())
        .collect();
    if columns != check.columns.iter().map(String::as_str).collect::<Vec<_>>() {
        return Err(AcceptanceError::Mismatch {
            name: check.name.clone(),
            detail: format!("expected columns {:?}, got {columns:?}", check.columns),
        });
    }
    for (row_index, expected) in check.values.iter().enumerate() {
        let Some(row) = result.rows.get(row_index) else {
            return Err(AcceptanceError::Mismatch {
                name: check.name.clone(),
                detail: format!("row {row_index} is missing"),
            });
        };
        let actual: Vec<String> = row.iter().map(SqlValue::to_display_string).collect();
        if &actual != expected {
            return Err(AcceptanceError::Mismatch {
                name: check.name.clone(),
                detail: format!("row {row_index}: expected {expected:?}, got {actual:?}"),
            });
        }
    }
    Ok(())
}
