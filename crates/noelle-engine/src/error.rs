//! SQL Server errors, carrying the numbers clients already special-case.

use std::fmt;

/// A SQL Server error (`ERROR` token). `class` is the severity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineError {
    pub number: u32,
    pub class: u8,
    pub state: u8,
    pub message: String,
    pub line: u32,
    pub procedure: String,
    /// Raised by `RAISERROR`. Inside a trigger it keeps the transaction that
    /// every other error rolls back.
    pub from_raiserror: bool,
}

impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Msg {}, Level {}, State {}, Line {}\n{}",
            self.number, self.class, self.state, self.line, self.message
        )
    }
}

impl std::error::Error for EngineError {}

impl EngineError {
    /// The number of the internal signal a statement returns when another
    /// session's lock blocks it. The executor waits and runs the statement
    /// again; it never reaches a client or a `CATCH` block.
    pub const LOCK_WAIT: u32 = u32::MAX;

    #[must_use]
    pub fn new(number: u32, class: u8, state: u8, message: impl Into<String>, line: u32) -> Self {
        Self {
            number,
            class,
            state,
            message: message.into(),
            line,
            procedure: String::new(),
            from_raiserror: false,
        }
    }

    /// Msg 102 — syntax error.
    #[must_use]
    pub fn syntax(message: impl Into<String>, line: u32) -> Self {
        Self::new(102, 15, 1, message, line)
    }

    /// Msg 156 — incorrect syntax near keyword.
    #[must_use]
    pub fn syntax_near(token: &str, line: u32) -> Self {
        Self::new(
            156,
            15,
            1,
            format!("Incorrect syntax near '{token}'."),
            line,
        )
    }

    /// Msg 208 — invalid object name.
    #[must_use]
    pub fn invalid_object(name: &str, line: u32) -> Self {
        Self::new(208, 16, 1, format!("Invalid object name '{name}'."), line)
    }

    /// Msg 2812 — stored procedure not found.
    #[must_use]
    pub fn unknown_procedure(name: &str, line: u32) -> Self {
        Self::new(
            2812,
            16,
            1,
            format!("Could not find stored procedure '{name}'."),
            line,
        )
    }

    /// Msg 911 — database does not exist.
    #[must_use]
    pub fn unknown_database(name: &str, line: u32) -> Self {
        Self::new(
            911,
            16,
            1,
            format!(
                "Database '{name}' does not exist. Make sure that the name is entered correctly."
            ),
            line,
        )
    }

    /// Msg 50000 — `RAISERROR` with a user message.
    #[must_use]
    pub fn raiserror(message: impl Into<String>, severity: u8, state: u8, line: u32) -> Self {
        Self {
            from_raiserror: true,
            ..Self::new(50_000, severity, state, message, line)
        }
    }

    /// Msg 2627 — `PRIMARY KEY` or `UNIQUE` constraint violation.
    #[must_use]
    pub fn duplicate_key(constraint: &str, kind: &str, object: &str, key: &str, line: u32) -> Self {
        Self::new(
            2627,
            14,
            1,
            format!(
                "Violation of {kind} constraint '{constraint}'. Cannot insert duplicate key in \
                 object '{object}'. The duplicate key value is ({key})."
            ),
            line,
        )
    }

    /// Msg 2601 — a row duplicates the key of a unique index.
    #[must_use]
    pub fn duplicate_index_key(index: &str, object: &str, key: &str, line: u32) -> Self {
        Self::new(
            2601,
            14,
            1,
            format!(
                "Cannot insert duplicate key row in object '{object}' with unique index \
                 '{index}'. The duplicate key value is ({key})."
            ),
            line,
        )
    }

    /// Msg 1087 — a statement named a table variable that is not in scope.
    #[must_use]
    pub fn undeclared_table_variable(name: &str, line: u32) -> Self {
        Self::new(
            1087,
            15,
            2,
            format!("Must declare the table variable \"{name}\"."),
            line,
        )
    }

    /// Msg 547 — a foreign key check failed.
    #[must_use]
    pub fn foreign_key(
        statement: &str,
        constraint: &str,
        database: &str,
        table: &str,
        column: &str,
        line: u32,
    ) -> Self {
        Self::new(
            547,
            16,
            0,
            format!(
                "The {statement} statement conflicted with the FOREIGN KEY constraint \
                 \"{constraint}\". The conflict occurred in database \"{database}\", table \
                 \"{table}\", column '{column}'."
            ),
            line,
        )
    }

    /// Msg 547 — a delete or key update was blocked by a referencing row.
    #[must_use]
    pub fn reference_constraint(
        statement: &str,
        constraint: &str,
        database: &str,
        table: &str,
        column: &str,
        line: u32,
    ) -> Self {
        Self::new(
            547,
            16,
            0,
            format!(
                "The {statement} statement conflicted with the REFERENCE constraint \
                 \"{constraint}\". The conflict occurred in database \"{database}\", table \
                 \"{table}\", column '{column}'."
            ),
            line,
        )
    }

    /// Msg 547 — a `CHECK` constraint failed.
    #[must_use]
    pub fn check_constraint(
        statement: &str,
        constraint: &str,
        database: &str,
        table: &str,
        column: Option<&str>,
        line: u32,
    ) -> Self {
        let column_part = match column {
            Some(col) => format!(", column '{col}'"),
            None => String::new(),
        };
        Self::new(
            547,
            16,
            0,
            format!(
                "The {statement} statement conflicted with the CHECK constraint \
                 \"{constraint}\". The conflict occurred in database \"{database}\", table \
                 \"{table}\"{column_part}."
            ),
            line,
        )
    }

    /// Msg 515 — a `NOT NULL` column received `NULL`.
    #[must_use]
    pub fn null_violation(column: &str, table: &str, statement: &str, line: u32) -> Self {
        Self::new(
            515,
            16,
            2,
            format!(
                "Cannot insert the value NULL into column '{column}', table '{table}'; column \
                 does not allow nulls. {statement} fails."
            ),
            line,
        )
    }

    /// Msg 2628 (detailed) or 8152 (legacy) — a value does not fit its column.
    /// `VERBOSE_TRUNCATION_WARNINGS = OFF` selects the legacy form, whose
    /// message carries no column name.
    #[must_use]
    pub fn truncation(column: &str, table: &str, value: &str, line: u32, verbose: bool) -> Self {
        if verbose {
            Self::new(
                2628,
                16,
                14,
                format!(
                    "String or binary data would be truncated in table '{table}', column \
                     '{column}'. Truncated value: '{value}'."
                ),
                line,
            )
        } else {
            Self::new(
                8152,
                16,
                14,
                "String or binary data would be truncated.".to_owned(),
                line,
            )
        }
    }

    /// Msg 2714 — `CREATE TABLE` or `SELECT INTO` found an existing object.
    #[must_use]
    pub fn object_already_exists(name: &str, line: u32) -> Self {
        Self::new(
            2714,
            16,
            6,
            format!("There is already an object named '{name}' in the database."),
            line,
        )
    }

    /// Msg 544 — an explicit value was supplied for an identity column.
    #[must_use]
    pub fn identity_insert(_column: &str, table: &str, line: u32) -> Self {
        Self::new(
            544,
            16,
            1,
            format!(
                "Cannot insert explicit value for identity column in table '{table}' when \
                 IDENTITY_INSERT is set to OFF."
            ),
            line,
        )
    }

    /// Msg 8102 — an identity column was the target of `UPDATE`.
    #[must_use]
    pub fn identity_update(column: &str, line: u32) -> Self {
        Self::new(
            8102,
            16,
            1,
            format!("Cannot update identity column '{column}'."),
            line,
        )
    }

    /// Msg 213 — the value list and the column list disagree.
    #[must_use]
    pub fn column_count(line: u32) -> Self {
        Self::new(
            213,
            16,
            1,
            "Column name or number of supplied values does not match table definition.",
            line,
        )
    }

    /// Msg 3903 — `ROLLBACK` without an open transaction.
    #[must_use]
    pub fn rollback_without_transaction(line: u32) -> Self {
        Self::new(
            39_03,
            16,
            1,
            "The ROLLBACK TRANSACTION request has no corresponding BEGIN TRANSACTION.",
            line,
        )
    }

    /// Msg 3930 — `COMMIT` or savepoint rollback on a doomed transaction.
    #[must_use]
    pub fn transaction_uncommittable(line: u32) -> Self {
        Self::new(
            39_30,
            16,
            1,
            "The current transaction cannot be committed and cannot support operations that write \
             to the log file. Roll back the transaction.",
            line,
        )
    }

    /// Msg 3931 — savepoint rollback on a doomed transaction.
    #[must_use]
    pub fn transaction_uncommittable_savepoint(line: u32) -> Self {
        Self::new(
            39_31,
            16,
            1,
            "The current transaction cannot be committed and cannot be rolled back to a \
             savepoint. Roll back the entire transaction.",
            line,
        )
    }

    /// Msg 3998 — a doomed transaction outlived its batch, so it was rolled
    /// back before the next request.
    #[must_use]
    pub fn transaction_rolled_back_at_batch_end(line: u32) -> Self {
        Self::new(
            39_98,
            16,
            1,
            "Uncommittable transaction is detected at the end of the batch. The \
             transaction is rolled back.",
            line,
        )
    }

    /// Msg 443 — a scalar function attempted a side-effecting statement.
    #[must_use]
    pub fn invalid_function_operator(operator: &str, line: u32) -> Self {
        Self::new(
            443,
            16,
            15,
            format!("Invalid use of a side-effecting operator '{operator}' within a function."),
            line,
        )
    }

    /// Msg 11728 — a non-cycling sequence reached its minimum or maximum value.
    #[must_use]
    pub fn sequence_overflow(name: &str, line: u32) -> Self {
        Self::new(
            11_728,
            16,
            1,
            format!(
                "The sequence object '{name}' has reached its minimum or maximum value. Restart \
                 the sequence object to allow new values to be generated."
            ),
            line,
        )
    }

    /// Msg 5074 — an object depends on the column being dropped.
    #[must_use]
    pub fn dependent_column(object: &str, column: &str, line: u32) -> Self {
        Self::new(
            50_74,
            16,
            1,
            format!("The object '{object}' is dependent on column '{column}'."),
            line,
        )
    }

    /// Msg 4712 — `TRUNCATE` on a table another table references.
    #[must_use]
    pub fn truncate_referenced(table: &str, line: u32) -> Self {
        Self::new(
            47_12,
            16,
            1,
            format!(
                "Cannot truncate table '{table}' because it is being referenced by a FOREIGN \
                 KEY constraint."
            ),
            line,
        )
    }

    /// Msg 8672 — `MERGE` matched the same target row more than once for
    /// update or delete.
    #[must_use]
    pub fn merge_duplicate_match(line: u32) -> Self {
        Self::new(
            86_72,
            16,
            1,
            "The MERGE statement attempted to UPDATE or DELETE the same row more than once. \
             This happens when a target row matches more than one source row. A MERGE statement \
             cannot UPDATE/DELETE the same row of the target table multiple times. Refine the ON \
             clause to ensure a target row matches at most one source row, or use the GROUP BY \
             clause to group the source rows.",
            line,
        )
    }

    /// Msg 3960 — `SNAPSHOT` isolation update conflict.
    #[must_use]
    pub fn snapshot_update_conflict(table: &str, database: &str, line: u32) -> Self {
        Self::new(
            39_60,
            16,
            2,
            format!(
                "Snapshot isolation transaction aborted due to update conflict. You cannot use \
                 snapshot isolation to access table '{table}' directly or indirectly in database \
                 '{database}' to update, delete, or modify the row that has been modified or \
                 deleted by another transaction. Retry the transaction."
            ),
            line,
        )
    }

    /// Msg 3952 — `SNAPSHOT` isolation is not enabled on the database.
    #[must_use]
    pub fn snapshot_not_allowed(database: &str, line: u32) -> Self {
        Self::new(
            39_52,
            16,
            1,
            format!(
                "Snapshot isolation transaction failed accessing database '{database}' because \
                 snapshot isolation is not allowed in this database. Use ALTER DATABASE to allow \
                 snapshot isolation."
            ),
            line,
        )
    }

    /// Another session's lock blocks the statement; see [`Self::LOCK_WAIT`].
    #[must_use]
    pub fn lock_wait() -> Self {
        Self::new(
            Self::LOCK_WAIT,
            0,
            0,
            "internal: the statement waits for a lock",
            1,
        )
    }

    /// Whether this is the internal [`EngineError::lock_wait`] signal.
    #[must_use]
    pub fn is_lock_wait(&self) -> bool {
        self.number == Self::LOCK_WAIT
    }

    /// A client cancelled the request; the session layer discards this.
    #[must_use]
    pub fn cancelled() -> Self {
        Self::new(0, 11, 0, "Operation cancelled by user.", 1)
    }

    /// A feature the simulator has not implemented yet. This is deliberately
    /// distinct from a syntax error so tests can tell "not yet" from "wrong".
    #[must_use]
    pub fn unsupported(feature: impl Into<String>, line: u32) -> Self {
        Self::new(
            51_000,
            16,
            1,
            format!(
                "noelle does not implement {} yet. See docs/COMPATIBILITY.md.",
                feature.into()
            ),
            line,
        )
    }
}

/// An informational message (`INFO` token), used by `PRINT` and low-severity
/// `RAISERROR`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InfoMessage {
    pub number: u32,
    pub class: u8,
    pub message: String,
}

impl InfoMessage {
    #[must_use]
    pub fn print(message: impl Into<String>) -> Self {
        Self {
            number: 0,
            class: 0,
            message: message.into(),
        }
    }
}
