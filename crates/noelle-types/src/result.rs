//! Result-set shapes returned by the engine and consumed by the TDS encoder.

use crate::value::{SqlType, SqlValue};

/// One column of a result set, exactly as it will be advertised in
/// `COLMETADATA`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Column {
    pub name: String,
    pub data_type: SqlType,
    /// SQL Server only advertises nullability here; the value encoding itself
    /// uses the nullable (`*N`) type codes when this is true.
    pub nullable: bool,
}

impl Column {
    #[must_use]
    pub fn new(name: impl Into<String>, data_type: SqlType, nullable: bool) -> Self {
        Self {
            name: name.into(),
            data_type,
            nullable,
        }
    }

    #[must_use]
    pub fn not_null(name: impl Into<String>, data_type: SqlType) -> Self {
        Self::new(name, data_type, false)
    }

    #[must_use]
    pub fn nullable(name: impl Into<String>, data_type: SqlType) -> Self {
        Self::new(name, data_type, true)
    }
}

/// A materialised result set.
///
/// The engine materialises result sets rather than streaming rows: procedures
/// in the target corpus routinely `SELECT` into temp tables and only then
/// produce their final shape, so row-at-a-time streaming buys nothing yet.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ResultSet {
    pub columns: Vec<Column>,
    pub rows: Vec<Vec<SqlValue>>,
}

impl ResultSet {
    #[must_use]
    pub fn new(columns: Vec<Column>) -> Self {
        Self {
            columns,
            rows: Vec::new(),
        }
    }

    /// Appends a row. Panics in debug builds when the arity does not match,
    /// because that is always an engine bug, not user input.
    pub fn push_row(&mut self, row: Vec<SqlValue>) {
        debug_assert_eq!(
            row.len(),
            self.columns.len(),
            "row arity must match the result-set columns"
        );
        self.rows.push(row);
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }
}
