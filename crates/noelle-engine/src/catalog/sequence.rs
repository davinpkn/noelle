//! Sequence objects (`CREATE SEQUENCE`, `ALTER SEQUENCE`, `NEXT VALUE FOR`).
//!
//! Sequence value generation is non-transactional in SQL Server: rolling back a
//! transaction does not rewind values already handed out by `NEXT VALUE FOR`.
//! Keeping the runtime counter behind `Arc<Mutex<_>>` mirrors that rule while
//! still letting `CREATE`/`ALTER`/`DROP SEQUENCE` participate in transaction
//! snapshots.

use std::sync::{Arc, Mutex, PoisonError};

use noelle_types::{SqlType, SqlValue};

use crate::error::EngineError;

#[derive(Debug, Clone)]
struct SequenceRuntime {
    current_value: i128,
    has_started: bool,
    is_exhausted: bool,
}

/// One sequence object in a database.
#[derive(Debug, Clone)]
pub struct Sequence {
    pub schema: String,
    pub name: String,
    pub data_type: SqlType,
    pub start_value: i128,
    pub increment: i128,
    pub min_value: i128,
    pub max_value: i128,
    pub is_cycling: bool,
    pub is_cached: bool,
    runtime: Arc<Mutex<SequenceRuntime>>,
}

impl Sequence {
    /// Creates a new sequence positioned at `start_value` (not yet started).
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        schema: String,
        name: String,
        data_type: SqlType,
        start_value: i128,
        increment: i128,
        min_value: i128,
        max_value: i128,
        is_cycling: bool,
        is_cached: bool,
    ) -> Self {
        Self::with_runtime(
            schema,
            name,
            data_type,
            start_value,
            increment,
            min_value,
            max_value,
            is_cycling,
            is_cached,
            start_value,
            false,
            false,
        )
    }

    /// Creates a sequence with explicit runtime state (used by `ALTER SEQUENCE`
    /// so rolling back the DDL restores the previous sequence object).
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn with_runtime(
        schema: String,
        name: String,
        data_type: SqlType,
        start_value: i128,
        increment: i128,
        min_value: i128,
        max_value: i128,
        is_cycling: bool,
        is_cached: bool,
        current_value: i128,
        has_started: bool,
        is_exhausted: bool,
    ) -> Self {
        Self {
            schema,
            name,
            data_type,
            start_value,
            increment,
            min_value,
            max_value,
            is_cycling,
            is_cached,
            runtime: Arc::new(Mutex::new(SequenceRuntime {
                current_value,
                has_started,
                is_exhausted,
            })),
        }
    }

    /// Returns a copy with new ALTER SEQUENCE metadata that still shares the
    /// runtime counter. Sequence values are non-transactional, so rolling the
    /// ALTER back must restore the old definition without re-issuing values.
    #[must_use]
    pub(crate) fn with_metadata(
        &self,
        start_value: i128,
        increment: i128,
        min_value: i128,
        max_value: i128,
        is_cycling: bool,
        is_cached: bool,
    ) -> Self {
        Self {
            schema: self.schema.clone(),
            name: self.name.clone(),
            data_type: self.data_type,
            start_value,
            increment,
            min_value,
            max_value,
            is_cycling,
            is_cached,
            runtime: Arc::clone(&self.runtime),
        }
    }

    /// Moves the shared counter to `value` for `ALTER SEQUENCE … RESTART`.
    pub(crate) fn restart_runtime(&self, value: i128) {
        let mut runtime = self.runtime.lock().unwrap_or_else(PoisonError::into_inner);
        runtime.current_value = value;
        runtime.has_started = false;
        runtime.is_exhausted = false;
    }

    #[must_use]
    pub fn qualified_name(&self) -> String {
        format!("{}.{}", self.schema, self.name)
    }

    /// The `(min, max)` inclusive bounds of an integer sequence data type.
    #[must_use]
    pub fn type_bounds(data_type: SqlType) -> Option<(i128, i128)> {
        match data_type {
            SqlType::TinyInt => Some((0, i128::from(u8::MAX))),
            SqlType::SmallInt => Some((i128::from(i16::MIN), i128::from(i16::MAX))),
            SqlType::Int => Some((i128::from(i32::MIN), i128::from(i32::MAX))),
            SqlType::BigInt => Some((i128::from(i64::MIN), i128::from(i64::MAX))),
            _ => None,
        }
    }

    /// Generates and returns the next value of this sequence, or raises SQL
    /// Server Msg 11728 when a non-cycling sequence overflows its bounds.
    pub fn next_value(&self, line: u32) -> Result<SqlValue, EngineError> {
        let mut runtime = self.runtime.lock().unwrap_or_else(PoisonError::into_inner);
        if !runtime.has_started {
            runtime.has_started = true;
            runtime.is_exhausted = false;
            return Ok(self.to_sql_value(runtime.current_value));
        }
        let candidate = runtime.current_value + self.increment;
        if self.increment > 0 && candidate > self.max_value {
            if self.is_cycling {
                runtime.current_value = self.min_value;
            } else {
                runtime.is_exhausted = true;
                return Err(EngineError::sequence_overflow(&self.qualified_name(), line));
            }
        } else if self.increment < 0 && candidate < self.min_value {
            if self.is_cycling {
                runtime.current_value = self.max_value;
            } else {
                runtime.is_exhausted = true;
                return Err(EngineError::sequence_overflow(&self.qualified_name(), line));
            }
        } else {
            runtime.current_value = candidate;
        }
        runtime.is_exhausted = false;
        Ok(self.to_sql_value(runtime.current_value))
    }

    /// The current value reported by `sys.sequences.current_value`.
    #[must_use]
    pub fn current_value(&self) -> i128 {
        self.runtime
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .current_value
    }

    /// Whether the sequence has exhausted its range (`sys.sequences.is_exhausted`).
    #[must_use]
    pub fn is_exhausted(&self) -> bool {
        self.runtime
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_exhausted
    }

    fn to_sql_value(&self, value: i128) -> SqlValue {
        match self.data_type {
            SqlType::TinyInt => SqlValue::TinyInt(u8::try_from(value).unwrap_or(0)),
            SqlType::SmallInt => SqlValue::SmallInt(i16::try_from(value).unwrap_or(0)),
            SqlType::Int => SqlValue::Int(i32::try_from(value).unwrap_or(0)),
            SqlType::BigInt => SqlValue::BigInt(i64::try_from(value).unwrap_or(0)),
            _ => SqlValue::BigInt(i64::try_from(value).unwrap_or(0)),
        }
    }
}
