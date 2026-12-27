//! T-SQL parsing and execution.
//!
//! The engine is intentionally layered so each stage is independently
//! testable and so the compatibility surface can grow without rewriting the
//! session loop:
//!
//! ```text
//! frontend (procedural + sqlparser adapter) -> IR -> executor -> ResultSet
//! ```
//!
//! The front end accepts the general SQL surface through a pinned `sqlparser`
//! adapter and the T-SQL procedural layer (`GO`, `IF`/`WHILE`, `TRY/CATCH`,
//! `EXEC`, procedures) in noelle's own code. The executor walks [`ir`] nodes;
//! no `sqlparser` type crosses the adapter boundary.

#![forbid(unsafe_code)]

pub mod activity;
mod backup;
pub mod catalog;
pub mod datetime;
pub mod error;
pub mod executor;
mod format;
pub mod frontend;
pub mod ir;
mod json;
mod locks;
mod relational;
pub mod schema;
mod xml;

pub use error::{EngineError, InfoMessage};
pub use executor::{
    BatchOutcome, CalledParameter, CalledProcedure, Engine, OutputParameter, ProcedureArgument,
    Session,
};
