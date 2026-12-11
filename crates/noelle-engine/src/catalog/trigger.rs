//! DML triggers.
//!
//! A trigger keeps its parsed body; the executor runs it after the statement
//! that fired it. `inserted`/`deleted` are built per firing from the statement's
//! affected rows, so nothing about them is stored here.

use crate::ir::{self, TriggerTiming};

/// One `CREATE TRIGGER` definition.
#[derive(Debug, Clone, PartialEq)]
pub struct Trigger {
    pub schema: String,
    pub name: String,
    /// Canonical `schema.table` the trigger is attached to.
    pub table: String,
    pub timing: TriggerTiming,
    pub events: TriggerEvents,
    pub body: Vec<ir::Statement>,
    /// `DISABLE TRIGGER … ON …`. A disabled trigger stays in the catalog.
    pub disabled: bool,
}

impl Trigger {
    #[must_use]
    pub fn qualified_name(&self) -> String {
        format!("{}.{}", self.schema, self.name)
    }

    /// Whether this trigger fires for `event`.
    #[must_use]
    pub fn listens_to(&self, event: TriggerEvent) -> bool {
        match event {
            TriggerEvent::Insert => self.events.insert,
            TriggerEvent::Update => self.events.update,
            TriggerEvent::Delete => self.events.delete,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TriggerEvents {
    pub insert: bool,
    pub update: bool,
    pub delete: bool,
}

/// The DML statement an `AFTER` trigger fires for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerEvent {
    Insert,
    Update,
    Delete,
}
