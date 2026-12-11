//! Stored procedures and scalar functions.
//!
//! Bodies are stored as IR; the procedure interpreter (a later slice) walks
//! them per call. Nothing here executes a routine.

use noelle_types::SqlType;

use crate::ir::{self, Expr};

/// A stored procedure or scalar function.
#[derive(Debug, Clone, PartialEq)]
pub struct Routine {
    pub schema: String,
    pub name: String,
    pub parameters: Vec<RoutineParameter>,
    /// `Some` for a scalar function, `None` for a procedure.
    pub returns: Option<SqlType>,
    pub body: Vec<ir::Statement>,
    pub kind: RoutineKind,
}

impl Routine {
    #[must_use]
    pub fn qualified_name(&self) -> String {
        format!("{}.{}", self.schema, self.name)
    }

    /// The expression of a body that is exactly `RETURN <expr>`, optionally
    /// wrapped in `BEGIN … END`. That is the whole scalar-function surface the
    /// expression evaluators can reach without the procedural interpreter.
    #[must_use]
    pub fn returned_expression(&self) -> Option<&Expr> {
        match self.body.as_slice() {
            [ir::Statement::Return(Some(expr))] => Some(expr),
            [ir::Statement::Block(block)] => match block.as_slice() {
                [ir::Statement::Return(Some(expr))] => Some(expr),
                _ => None,
            },
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoutineKind {
    Procedure,
    ScalarFunction,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RoutineParameter {
    /// Parameter name without the leading `@`.
    pub name: String,
    pub data_type: SqlType,
    pub output: bool,
    pub default: Option<Expr>,
    /// `@p <table type> READONLY`.
    pub table: bool,
}
