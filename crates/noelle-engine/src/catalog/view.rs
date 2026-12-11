//! Stored views.
//!
//! A view keeps the parsed query so the executor can evaluate it later without
//! re-parsing the schema script. `columns` is the optional declared column
//! list from `CREATE VIEW name (a, b) AS …`.

use crate::ir;

/// One view definition.
#[derive(Debug, Clone, PartialEq)]
pub struct View {
    pub schema: String,
    pub name: String,
    pub columns: Vec<String>,
    pub query: ir::Query,
}

impl View {
    #[must_use]
    pub fn qualified_name(&self) -> String {
        format!("{}.{}", self.schema, self.name)
    }
}
