//! SQL Server's scalar type system.
//!
//! This crate is deliberately free of wire and engine concerns: the TDS codec
//! and the execution engine both speak [`SqlType`] and [`SqlValue`], so a value
//! produced by the engine can be encoded without a second conversion table.

#![forbid(unsafe_code)]

pub mod collation;
pub mod result;
pub mod value;

pub use collation::Collation;
pub use result::{Column, ResultSet};
pub use value::{MAX_LENGTH, Money, SqlType, SqlValue};
