//! Statement execution.
//!
//! One [`Engine`] is shared by every connection; each connection owns a
//! [`Session`] with its variables, temp tables and transaction state. Writes
//! take the global catalog write lock for the duration of a statement, and an
//! explicit transaction keeps the writer gate until it commits or rolls back,
//! so a second writer blocks instead of interleaving.

use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

use crate::locks::{LockDuration, LockManager, Mode, Request, Resource};

use chrono::{NaiveDate, NaiveDateTime, NaiveTime};
use noelle_types::{Column, ResultSet, SqlType, SqlValue};
use rust_decimal::Decimal;
use uuid::Uuid;

use crate::catalog::{
    Catalog, Database, ForeignKey, Index, KeyConstraint, Table, TableColumn, Trigger, TriggerEvent,
    ddl, normalize, resolve_name,
};
use crate::error::{EngineError, InfoMessage};
use crate::frontend;
use crate::ir;
use crate::relational;
use ir::{
    BinaryOp, Delete, Expr, Insert, InsertSource, Merge, MergeAction, MergeClauseKind, Query,
    SelectItem, Statement, TableFactor, Truncate, UnaryOp, Update,
};

static NEXT_SESSION_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// One `SAVE TRANSACTION` checkpoint.
#[derive(Debug, Clone)]
struct Savepoint {
    name: String,
    database: String,
    snapshot: Database,
    touched: crate::catalog::Touched,
}

/// The committed snapshot captured for a `SNAPSHOT` isolation transaction.
#[derive(Debug, Clone)]
struct TxSnapshot {
    seq: u64,
    database_name: String,
    database: Database,
}

/// Committed state shared across sessions for `SNAPSHOT` and
/// `READ_COMMITTED_SNAPSHOT` isolation.
#[derive(Debug)]
struct CommittedState {
    seq: u64,
    catalog: Catalog,
    /// `(normalized_db, table_key, row_key)` -> last `commit_seq` that modified
    /// or deleted the row. Unkeyed tables use `""` as `row_key`.
    row_versions: HashMap<(String, String, String), u64>,
}

/// Restores `session.reading_snapshot` when dropped.
struct ReadingSnapshotGuard<'a> {
    session: &'a Session,
    previous: bool,
}

impl<'a> ReadingSnapshotGuard<'a> {
    fn enter(session: &'a Session, active: bool) -> Self {
        let previous = session.reading_snapshot.replace(active);
        Self { session, previous }
    }
}

impl Drop for ReadingSnapshotGuard<'_> {
    fn drop(&mut self) {
        self.session.reading_snapshot.set(self.previous);
    }
}

/// Rows `ON DELETE CASCADE` removed, paired with the table they came from.
type CascadedRows = Vec<(String, Vec<Vec<SqlValue>>)>;
type RowDelta = (Vec<Vec<SqlValue>>, Vec<Vec<SqlValue>>);

/// Scalar parameters and table-valued parameters bound for one call.
type BoundArguments = (HashMap<String, SqlValue>, HashMap<String, Table>);

/// Per-connection state that SQL Server keeps outside a transaction.
#[derive(Debug, Clone)]
pub struct Session {
    /// A process-wide id, used by `sys.dm_exec_requests`.
    pub id: u64,
    pub database: String,
    pub login: String,
    pub variables: HashMap<String, SqlValue>,
    pub options: HashMap<String, SqlValue>,
    pub row_count: u64,
    pub no_count: bool,
    pub transaction_count: u32,
    /// True when the active explicit transaction is uncommittable (doomed),
    /// e.g. after a trigger error or `SET XACT_ABORT ON` error inside `TRY`.
    pub transaction_doomed: bool,
    /// `GETDATE()` is constant within a batch; the session clock models that.
    pub now: NaiveDateTime,
    /// `VERBOSE_TRUNCATION_WARNINGS` (default on): a truncated value names its
    /// column, as SQL Server 2022 does.
    pub verbose_truncation_warnings: bool,
    /// `@@FETCH_STATUS`, `-1` until a cursor is fetched.
    pub fetch_status: i32,
    /// The error visible to `ERROR_*()` while a `CATCH` block runs.
    pub error_info: Option<ErrorInfo>,
    /// The columns the statement firing an `AFTER UPDATE` trigger assigned,
    /// which `UPDATE(<column>)` reports inside it.
    pub trigger_updated_columns: std::collections::BTreeSet<String>,
    /// `SET CONTEXT_INFO`'s value, which `CONTEXT_INFO()` reports. It is
    /// stored exactly as written: the corpus compares it to
    /// `CAST(1 AS VARBINARY(128))`.
    pub context_info: Option<SqlValue>,
    /// The table whose identity column accepts explicit values, from
    /// `SET IDENTITY_INSERT <table> ON`.
    pub identity_insert: Option<String>,
    /// Declared cursors, opened on demand.
    pub cursors: HashMap<String, Cursor>,
    /// Procedure frames. The last entry is the procedure currently running;
    /// variables declared inside a procedure never escape it.
    procedure_scopes: Vec<HashMap<String, SqlValue>>,
    /// Variables declared at the current `GO` scope. They are dropped at the
    /// next batch boundary; variables bound by `sp_executesql` are not.
    declared_variables: HashSet<String>,
    /// Temp tables visible only to this session. Dropped by
    /// [`Engine::close_session`] when the connection ends.
    temp_tables: BTreeMap<String, Table>,
    /// Table variables declared in the current batch or procedure. Their
    /// names keep the leading `@`; the batch boundary drops them.
    table_variables: BTreeMap<String, Table>,
    /// The catalog as it was at the first write of the open transaction.
    snapshot: Option<Catalog>,
    /// The objects this transaction has written, which a rollback restores.
    touched: crate::catalog::Touched,
    /// `SAVE TRANSACTION` checkpoints, newest last. A named rollback returns
    /// to one and keeps the transaction open.
    savepoints: Vec<Savepoint>,
    /// How many triggers are currently running. Nested triggers are off by
    /// default, so a trigger's own DML does not fire another trigger.
    trigger_depth: usize,
    /// How many scalar user-defined functions are currently nested on the
    /// call stack, bounded by SQL Server's 32-level nesting limit.
    pub(crate) function_depth: usize,
    /// The `inserted`/`deleted` relations of the trigger currently running.
    trigger_tables: BTreeMap<String, Table>,
    /// Set when deadlock detection rolled this transaction back; the client's
    /// following `ROLLBACK` is then a no-op rather than 3903.
    deadlock_victim: bool,
    /// How many `TRY` blocks enclose the running statement.
    try_depth: usize,
    /// True while the batch contains `WAITFOR`; only the cancel-on-disconnect
    /// holder pattern needs an `ALTER TABLE` schema lock held across a wait.
    /// The last identity value this session generated, for `@@IDENTITY` and
    /// `SCOPE_IDENTITY()`.
    pub(crate) last_identity: i64,
    /// The batch text currently running, reported by `sys.dm_exec_sql_text`.
    current_sql: String,
    /// The engine's lock manager, attached when a request starts so query
    /// evaluation can check other sessions' locks.
    pub(crate) lock_manager: Option<Arc<LockManager>>,
    /// The locks the failed attempt of the current statement waits for.
    pub(crate) lock_requests: RefCell<Vec<Request>>,
    /// `sp_set_session_context` values, which `SESSION_CONTEXT()` reads.
    pub(crate) session_context: HashMap<String, SqlValue>,
    /// The triggers currently running, innermost last; one of them does not
    /// fire again while it runs.
    active_triggers: Vec<String>,
    /// Declared types of the variables in each scope: the batch first, then
    /// one map per procedure or trigger frame, parallel to `procedure_scopes`.
    variable_types: Vec<HashMap<String, SqlType>>,
    /// Transaction-start committed snapshot for `SNAPSHOT` isolation.
    tx_snapshot: Option<TxSnapshot>,
    /// True while evaluating a read under `SNAPSHOT` or `READ_COMMITTED_SNAPSHOT`.
    reading_snapshot: std::cell::Cell<bool>,
}

impl Session {
    #[must_use]
    pub fn new(database: impl Into<String>, login: impl Into<String>) -> Self {
        Self {
            id: NEXT_SESSION_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            database: database.into(),
            login: login.into(),
            variables: HashMap::new(),
            options: HashMap::new(),
            row_count: 0,
            no_count: false,
            transaction_count: 0,
            transaction_doomed: false,
            now: chrono::Utc::now().naive_utc(),
            verbose_truncation_warnings: true,
            fetch_status: -1,
            error_info: None,
            trigger_updated_columns: std::collections::BTreeSet::new(),
            context_info: None,
            identity_insert: None,
            cursors: HashMap::new(),
            procedure_scopes: Vec::new(),
            declared_variables: HashSet::new(),
            temp_tables: BTreeMap::new(),
            table_variables: BTreeMap::new(),
            snapshot: None,
            touched: crate::catalog::Touched::default(),
            savepoints: Vec::new(),
            trigger_depth: 0,
            function_depth: 0,
            trigger_tables: BTreeMap::new(),
            deadlock_victim: false,
            try_depth: 0,
            last_identity: 0,
            current_sql: String::new(),
            lock_manager: None,
            lock_requests: RefCell::new(Vec::new()),
            session_context: HashMap::new(),
            variable_types: vec![HashMap::new()],
            active_triggers: Vec::new(),
            tx_snapshot: None,
            reading_snapshot: std::cell::Cell::new(false),
        }
    }

    /// The session a scalar function body runs in: this connection's
    /// settings, transaction and locks, but none of the caller's variables,
    /// temp tables, table variables or cursors, which SQL Server does not let
    /// a function see. Copying those per call made a function in a loop cost
    /// as much as the caller's data.
    pub(crate) fn function_session(&self) -> Self {
        Self {
            id: self.id,
            database: self.database.clone(),
            login: self.login.clone(),
            variables: HashMap::new(),
            options: self.options.clone(),
            row_count: self.row_count,
            no_count: self.no_count,
            transaction_count: self.transaction_count,
            transaction_doomed: self.transaction_doomed,
            now: self.now,
            verbose_truncation_warnings: self.verbose_truncation_warnings,
            fetch_status: self.fetch_status,
            error_info: self.error_info.clone(),
            trigger_updated_columns: std::collections::BTreeSet::new(),
            context_info: self.context_info.clone(),
            identity_insert: None,
            cursors: HashMap::new(),
            procedure_scopes: Vec::new(),
            declared_variables: HashSet::new(),
            temp_tables: BTreeMap::new(),
            table_variables: BTreeMap::new(),
            snapshot: None,
            touched: crate::catalog::Touched::default(),
            savepoints: Vec::new(),
            trigger_depth: self.trigger_depth,
            function_depth: self.function_depth,
            trigger_tables: BTreeMap::new(),
            deadlock_victim: false,
            try_depth: self.try_depth,
            last_identity: self.last_identity,
            current_sql: String::new(),
            lock_manager: self.lock_manager.clone(),
            lock_requests: RefCell::new(Vec::new()),
            session_context: self.session_context.clone(),
            variable_types: vec![HashMap::new()],
            active_triggers: Vec::new(),
            tx_snapshot: self.tx_snapshot.clone(),
            reading_snapshot: std::cell::Cell::new(self.reading_snapshot.get()),
        }
    }

    /// `SET TRANSACTION ISOLATION LEVEL`, as `sys.dm_exec_sessions` numbers
    /// it: 1 read uncommitted, 2 read committed (the default), 3 repeatable
    /// read, 4 serializable, 5 snapshot.
    #[must_use]
    pub fn isolation_level(&self) -> i32 {
        self.options
            .get("transaction_isolation_level")
            .and_then(relational::int_of)
            .unwrap_or(2)
    }

    /// Whether reads skip other sessions' locks: `READ UNCOMMITTED`.
    #[must_use]
    pub(crate) fn reads_uncommitted(&self) -> bool {
        self.isolation_level() == 1
    }

    /// Whether the current read is evaluating against a versioned snapshot
    /// (`SNAPSHOT` or `READ_COMMITTED_SNAPSHOT`), so row locks are skipped.
    #[must_use]
    pub(crate) fn is_reading_snapshot(&self) -> bool {
        self.reading_snapshot.get()
    }

    /// `SET LOCK_TIMEOUT`, `None` for the default of waiting indefinitely.
    #[must_use]
    pub(crate) fn lock_timeout(&self) -> Option<std::time::Duration> {
        let milliseconds = self
            .options
            .get("lock_timeout")
            .and_then(relational::int_of)?;
        u64::try_from(milliseconds)
            .ok()
            .map(std::time::Duration::from_millis)
    }

    /// `@@LOCK_TIMEOUT`: `-1` when waiting indefinitely, else milliseconds.
    #[must_use]
    pub(crate) fn lock_timeout_ms(&self) -> i32 {
        self.options
            .get("lock_timeout")
            .and_then(relational::int_of)
            .unwrap_or(-1)
    }

    #[must_use]
    pub fn option_is_on(&self, name: &str) -> bool {
        self.options
            .get(&normalize(name))
            .and_then(SqlValue::as_sql_bool)
            .unwrap_or(false)
    }

    /// `XACT_STATE()`: `1` for an active committable transaction, `0` for no
    /// active transaction, and `-1` for an active uncommittable (doomed)
    /// transaction.
    #[must_use]
    pub fn xact_state(&self) -> i16 {
        if self.transaction_count == 0 {
            0
        } else if self.transaction_doomed {
            -1
        } else {
            1
        }
    }

    /// Enters a procedure frame whose variables are visible to the body.
    pub(crate) fn enter_scope(&mut self, variables: HashMap<String, SqlValue>) {
        self.procedure_scopes.push(variables);
        self.variable_types.push(HashMap::new());
    }

    /// Leaves the innermost procedure frame and returns it.
    pub(crate) fn leave_scope(&mut self) -> HashMap<String, SqlValue> {
        if self.variable_types.len() > 1 {
            self.variable_types.pop();
        }
        self.procedure_scopes.pop().unwrap_or_default()
    }

    /// Records a variable's declared type in the innermost scope; every later
    /// assignment converts to it.
    pub(crate) fn declare_variable_type(&mut self, name: &str, data_type: SqlType) {
        if let Some(types) = self.variable_types.last_mut() {
            types.insert(normalize(name), data_type);
        }
    }

    /// Converts a value assigned to a variable to the variable's declared
    /// type, as SQL Server does: a string longer than the type is cut, a
    /// `datetime` rounds. A value that does not convert is kept as it is.
    fn conform_to_declared_type(&self, name: &str, value: SqlValue) -> SqlValue {
        let Some(data_type) = self
            .variable_types
            .last()
            .and_then(|types| types.get(name))
            .copied()
        else {
            return value;
        };
        match relational::coerce(value.clone(), data_type) {
            Ok(converted) => relational::truncate_cast(converted, data_type),
            Err(_) => value,
        }
    }

    /// Assigns a variable in the innermost scope, creating it there when it
    /// does not exist yet.
    pub(crate) fn set_variable(&mut self, name: &str, value: SqlValue) {
        let name = normalize(name);
        let value = self.conform_to_declared_type(&name, value);
        match self.procedure_scopes.last_mut() {
            Some(frame) => {
                frame.insert(name, value);
            }
            None => {
                self.variables.insert(name, value);
            }
        }
    }

    pub(crate) fn variable_exists(&self, name: &str) -> bool {
        self.variable(name).is_some()
    }

    /// Looks a variable up in the innermost procedure frame, or in the batch
    /// scope when no procedure is running.
    pub(crate) fn variable(&self, name: &str) -> Option<&SqlValue> {
        let name = normalize(name);
        match self.procedure_scopes.last() {
            Some(frame) => frame.get(&name),
            None => self.variables.get(&name),
        }
    }

    /// A temp table this session owns, resolved case-insensitively.
    #[must_use]
    pub fn temp_table(&self, name: &str) -> Option<&Table> {
        self.temp_tables.get(&temp_key(name))
    }

    /// How many temp tables this session currently owns.
    #[must_use]
    pub fn temp_table_count(&self) -> usize {
        self.temp_tables.len()
    }

    /// The `inserted` or `deleted` relation while a trigger body runs.
    #[must_use]
    pub(crate) fn trigger_table(&self, name: &str) -> Option<&Table> {
        self.trigger_tables.get(&normalize(resolve_name(name)))
    }

    /// A table variable in the current batch scope, resolved case-insensitively.
    pub(crate) fn table_variable(&self, name: &str) -> Option<&Table> {
        self.table_variables.get(&table_variable_key(name))
    }

    /// Records that this transaction wrote `name` of each kind. A rollback
    /// restores exactly these objects.
    pub(crate) fn touch_table(&mut self, name: &str) {
        let database = self.database.clone();
        self.touched.table(&database, name);
    }

    pub(crate) fn touch_view(&mut self, name: &str) {
        let database = self.database.clone();
        self.touched.view(&database, name);
    }

    pub(crate) fn touch_routine(&mut self, name: &str) {
        let database = self.database.clone();
        self.touched.routine(&database, name);
    }

    fn capture_before_write(&mut self, catalog: &Catalog) {
        if self.transaction_count > 0 && self.snapshot.is_none() {
            let mut snapshot = catalog.clone();
            snapshot.undo_keyed_inserts(&self.touched);
            self.snapshot = Some(snapshot);
        }
    }

    pub(crate) fn touch_trigger(&mut self, name: &str) {
        let database = self.database.clone();
        self.touched.trigger(&database, name);
    }

    pub(crate) fn touch_sequence(&mut self, name: &str) {
        let database = self.database.clone();
        self.touched.sequence(&database, name);
    }

    /// The key of a `LOCAL` cursor named `name` in the current batch,
    /// procedure or trigger scope. Nested scopes may reuse a name.
    pub(crate) fn local_cursor_key(&self, name: &str) -> String {
        format!(
            "{}:{}",
            self.procedure_scopes.len() + self.trigger_depth,
            normalize(name)
        )
    }

    /// The cursor a statement names: the current scope's `LOCAL` cursor
    /// when there is one, else the `GLOBAL` cursor.
    pub(crate) fn cursor_key(&self, name: &str) -> String {
        let local = self.local_cursor_key(name);
        if self.cursors.contains_key(&local) {
            local
        } else {
            normalize(name)
        }
    }

    /// The keys of the temp tables this session currently owns.
    #[must_use]
    pub fn temp_table_names(&self) -> std::collections::BTreeSet<String> {
        self.temp_tables.keys().cloned().collect()
    }

    /// Drops every temp table whose key is not in `keep`.
    pub fn retain_temp_tables(&mut self, keep: &std::collections::BTreeSet<String>) {
        self.temp_tables.retain(|key, _| keep.contains(key));
    }

    /// A `#temp` table or a `@variable` table by name.
    fn scoped_table(&self, kind: ScopedTable, name: &str) -> Option<&Table> {
        match kind {
            ScopedTable::Temp => self.temp_tables.get(&kind.key(name)),
            ScopedTable::Variable => self.table_variables.get(&kind.key(name)),
        }
    }

    fn take_scoped_table(&mut self, kind: ScopedTable, name: &str) -> Option<Table> {
        match kind {
            ScopedTable::Temp => self.temp_tables.remove(&kind.key(name)),
            ScopedTable::Variable => self.table_variables.remove(&kind.key(name)),
        }
    }

    fn store_scoped_table(&mut self, kind: ScopedTable, name: &str, table: Table) {
        match kind {
            ScopedTable::Temp => self.temp_tables.insert(kind.key(name), table),
            ScopedTable::Variable => self.table_variables.insert(kind.key(name), table),
        };
    }
}

/// Which of a session's two table maps a statement target belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScopedTable {
    Temp,
    Variable,
}

impl ScopedTable {
    fn of(name: &str) -> Option<Self> {
        if is_temp_name(name) {
            Some(Self::Temp)
        } else if is_table_variable(name) {
            Some(Self::Variable)
        } else {
            None
        }
    }

    fn key(self, name: &str) -> String {
        match self {
            Self::Temp => temp_key(name),
            Self::Variable => table_variable_key(name),
        }
    }
}

/// Everything a batch produced, in wire order.
#[derive(Debug, Default, Clone)]
pub struct BatchOutcome {
    pub result_sets: Vec<ResultSet>,
    pub infos: Vec<InfoMessage>,
    pub rows_affected: u64,
    pub error: Option<EngineError>,
    /// Non-terminating errors preceding the final ERROR token.
    pub preceding_errors: Vec<EngineError>,
    /// Additional non-fatal errors raised in the same batch (e.g. multiple
    /// `RAISERROR` statements outside `TRY`).
    pub extra_errors: Vec<EngineError>,
    /// The last procedure's `RETURN` value, when one ran at the top level.
    pub return_status: Option<i32>,
    /// `OUTPUT` parameters written by the RPC's procedure.
    pub output_parameters: Vec<OutputParameter>,
}

impl BatchOutcome {
    #[must_use]
    pub fn has_error(&self) -> bool {
        self.error.is_some()
    }

    /// Appends another call's messages and result sets, keeping wire order.
    pub(crate) fn merge(&mut self, other: Self) {
        self.result_sets.extend(other.result_sets);
        self.infos.extend(other.infos);
        self.preceding_errors.extend(other.preceding_errors);
        self.rows_affected = self.rows_affected.saturating_add(other.rows_affected);
        if self.error.is_none() {
            self.error = other.error;
            self.extra_errors.extend(other.extra_errors);
        } else {
            if let Some(err) = other.error {
                self.extra_errors.push(err);
            }
            self.extra_errors.extend(other.extra_errors);
        }
        if other.return_status.is_some() {
            self.return_status = other.return_status;
        }
        if !other.output_parameters.is_empty() {
            self.output_parameters = other.output_parameters;
        }
    }
}

/// An `OUTPUT` parameter of a procedure call, ready to become a
/// `RETURNVALUE` token.
#[derive(Debug, Clone, PartialEq)]
pub struct OutputParameter {
    pub name: String,
    pub ordinal: u16,
    pub data_type: SqlType,
    pub value: SqlValue,
}

/// One argument of an [`Engine::call_procedure`] call.
#[derive(Debug, Clone)]
pub struct ProcedureArgument {
    /// Parameter name without the leading `@`, when the caller named it.
    pub name: Option<String>,
    /// `None` means `DEFAULT`: use the declared default.
    pub value: Option<SqlValue>,
    pub output: bool,
    /// A table-valued argument (`@t <table type>`), passed from a table
    /// variable instead of a scalar expression.
    pub table: Option<Table>,
}

/// A parameter as written by the procedure body when the call finished.
#[derive(Debug, Clone, PartialEq)]
pub struct CalledParameter {
    pub name: String,
    pub data_type: SqlType,
    pub output: bool,
    pub value: SqlValue,
}

/// The result of executing one procedure call.
#[derive(Debug, Clone)]
pub struct CalledProcedure {
    pub outcome: BatchOutcome,
    pub return_status: i32,
    pub parameters: Vec<CalledParameter>,
}

impl CalledProcedure {
    /// The output parameters, in declaration order.
    #[must_use]
    pub fn output_parameters(&self) -> Vec<OutputParameter> {
        self.parameters
            .iter()
            .filter(|parameter| parameter.output)
            .enumerate()
            .map(|(index, parameter)| OutputParameter {
                name: parameter.name.clone(),
                ordinal: u16::try_from(index + 1).unwrap_or(u16::MAX),
                data_type: parameter.data_type,
                value: parameter.value.clone(),
            })
            .collect()
    }
}

/// How a statement left its block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flow {
    Normal,
    Break,
    Continue,
    Return(i32),
}

/// The caught error exposed by `ERROR_*()`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorInfo {
    pub number: u32,
    pub severity: u8,
    pub state: u8,
    pub message: String,
    pub line: u32,
    pub procedure: String,
}

impl From<&EngineError> for ErrorInfo {
    fn from(error: &EngineError) -> Self {
        Self {
            number: error.number,
            severity: error.class,
            state: error.state,
            message: error.message.clone(),
            line: error.line,
            procedure: error.procedure.clone(),
        }
    }
}

/// A declared cursor. The result is materialised on `OPEN`, matching the
/// engine's "materialise, then walk" rule.
#[derive(Debug, Clone)]
pub struct Cursor {
    pub query: Query,
    pub result: Option<ResultSet>,
    pub position: usize,
    pub open: bool,
}

/// The engine: a catalog plus the statement executor.
///
/// The catalog lives behind an `RwLock`, which serialises individual
/// statements. Transactions do not take a cross-statement gate: a rollback
/// restores only the objects it wrote, so sessions run concurrently.
#[derive(Debug)]
pub struct Engine {
    catalog: RwLock<Catalog>,
    /// Committed catalog and row commit versions for `SNAPSHOT` and
    /// `READ_COMMITTED_SNAPSHOT`. Always acquired *after* `catalog` when both
    /// locks are held.
    committed: RwLock<CommittedState>,
    /// `BACKUP DATABASE` snapshots, keyed by the normalized DISK path.
    backups: RwLock<HashMap<String, Database>>,
    restoring: std::sync::Mutex<()>,
    /// Locks held by statements and open transactions.
    locks: Arc<LockManager>,
    /// Parsed batches by their text. A test suite sends the same statements
    /// over and over, and parsing is a pure function of the text.
    parsed: std::sync::Mutex<HashMap<String, Arc<Vec<Statement>>>>,
}

/// How many distinct batch texts [`Engine`] keeps parsed before starting over.
const PARSED_BATCHES: usize = 4096;

impl Default for Engine {
    fn default() -> Self {
        Self::new()
    }
}

impl Engine {
    #[must_use]
    pub fn new() -> Self {
        Self::with_catalog(Catalog::new())
    }

    #[must_use]
    pub fn with_catalog(catalog: Catalog) -> Self {
        let mut committed_catalog = Catalog::new();
        for db in catalog.databases() {
            if db.allow_snapshot_isolation || db.read_committed_snapshot {
                committed_catalog.insert_database(db.clone());
            }
        }
        let committed = CommittedState {
            seq: 1,
            catalog: committed_catalog,
            row_versions: HashMap::new(),
        };
        Self {
            catalog: RwLock::new(catalog),
            committed: RwLock::new(committed),
            backups: RwLock::new(HashMap::new()),
            restoring: std::sync::Mutex::new(()),
            locks: Arc::new(LockManager::new()),
            parsed: std::sync::Mutex::new(HashMap::new()),
        }
    }

    /// Ensures `name` exists in both the live and committed catalogs.
    pub fn ensure_database(&self, name: &str) {
        let mut catalog = self.catalog.write().unwrap_or_else(PoisonError::into_inner);
        catalog.ensure_database(name);
    }

    /// Executes a schema script inside one existing database.
    ///
    /// The file is executed batch by batch (split on `GO`), which is how SQL
    /// Server loads DDL: declarations end at a batch boundary and a procedure
    /// owns its whole batch. On the first error the script stops and the error
    /// names the object declaration it belongs to.
    pub fn load_schema(&self, database: &str, source: &str) -> Result<(), EngineError> {
        crate::schema::load(self, database, source)
    }

    /// Loads every schema batch it can and returns the failures.
    pub fn load_schema_lenient(&self, database: &str, source: &str) -> crate::schema::SchemaReport {
        crate::schema::load_lenient(self, database, source)
    }

    // -----------------------------------------------------------------------
    // Transactions
    //
    // Both the SQL statements and the TDS transaction manager requests land
    // here, so a client that switches between the two keeps one counter.
    // -----------------------------------------------------------------------

    /// `BEGIN TRANSACTION`: opens a nested transaction level.
    pub fn begin_transaction(&self, session: &mut Session) {
        if session.transaction_count == 0 {
            session.transaction_doomed = false;
        }
        session.transaction_count = session.transaction_count.saturating_add(1);
        session.deadlock_victim = false;
        if session.transaction_count == 1 && session.isolation_level() == 5 {
            self.capture_tx_snapshot(session);
        }
    }

    /// Captures the transaction-start committed snapshot for `SNAPSHOT`
    /// isolation when the current database allows it.
    fn capture_tx_snapshot(&self, session: &mut Session) {
        let committed = self
            .committed
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(database) = committed.catalog.database(&session.database)
            && database.allow_snapshot_isolation
        {
            session.tx_snapshot = Some(TxSnapshot {
                seq: committed.seq,
                database_name: normalize(&session.database),
                database: database.clone(),
            });
        }
    }

    /// Applies `session.touched` to the committed catalog, advancing the
    /// commit sequence and recording per-row commit versions.
    fn commit_touched(&self, session: &mut Session) {
        let touched = std::mem::take(&mut session.touched);
        if touched.is_empty() {
            return;
        }
        let live = self.catalog.read().unwrap_or_else(PoisonError::into_inner);
        let Some(live_db) = live.database(&touched.database) else {
            return;
        };
        if !live_db.allow_snapshot_isolation && !live_db.read_committed_snapshot {
            return;
        }
        let mut committed = self
            .committed
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        committed.seq = committed.seq.saturating_add(1);
        let seq = committed.seq;
        let CommittedState {
            catalog,
            row_versions,
            ..
        } = &mut *committed;
        catalog.apply_touched(&live, &touched, seq, row_versions);
    }

    /// Runs a read-only closure against either the versioned snapshot database
    /// (`SNAPSHOT` / `READ_COMMITTED_SNAPSHOT`) or the live catalog.
    fn with_read_database<T>(
        &self,
        session: &Session,
        f: impl FnOnce(&Session, &Database) -> Result<T, EngineError>,
    ) -> Result<T, EngineError> {
        let isolation = session.isolation_level();
        if isolation == 5 {
            let committed = self
                .committed
                .read()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(committed_db) = committed.catalog.database(&session.database)
                && committed_db.allow_snapshot_isolation
            {
                let mut db = if session.transaction_count > 0
                    && let Some(tx_snap) = &session.tx_snapshot
                    && tx_snap.database_name == normalize(&session.database)
                {
                    tx_snap.database.clone()
                } else {
                    committed_db.clone()
                };
                drop(committed);
                if !session.touched.is_empty()
                    && let Some(live_db) = self.catalog().database(&session.database)
                {
                    db.apply_touched_overlay(live_db, &session.touched);
                }
                let _guard = ReadingSnapshotGuard::enter(session, true);
                return f(session, &db);
            }
            drop(committed);
        } else if isolation == 2 {
            let committed = self
                .committed
                .read()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(committed_db) = committed.catalog.database(&session.database)
                && committed_db.read_committed_snapshot
            {
                let mut db = committed_db.clone();
                drop(committed);
                if !session.touched.is_empty()
                    && let Some(live_db) = self.catalog().database(&session.database)
                {
                    db.apply_touched_overlay(live_db, &session.touched);
                }
                let _guard = ReadingSnapshotGuard::enter(session, true);
                return f(session, &db);
            }
            drop(committed);
        }
        let catalog = self.catalog();
        let database = catalog
            .database(&session.database)
            .ok_or_else(|| EngineError::unknown_database(&session.database, 1))?;
        f(session, database)
    }

    /// Returns the snapshot database (with `session.touched` overlaid) and its
    /// sequence number when `session` is inside an active `SNAPSHOT`
    /// transaction on a database with `ALLOW_SNAPSHOT_ISOLATION ON`.
    fn snapshot_view_for_write(&self, session: &Session) -> Option<(u64, Database)> {
        if session.isolation_level() != 5 || session.transaction_count == 0 {
            return None;
        }
        let tx_snap = session.tx_snapshot.as_ref()?;
        if tx_snap.database_name != normalize(&session.database) {
            return None;
        }
        let mut db = tx_snap.database.clone();
        if !session.touched.is_empty()
            && let Some(live_db) = self.catalog().database(&session.database)
        {
            db.apply_touched_overlay(live_db, &session.touched);
        }
        Some((tx_snap.seq, db))
    }

    /// Checks whether any row in `rows` (to be updated or deleted under
    /// `SNAPSHOT` isolation) was committed by another transaction after this
    /// transaction's snapshot started. Raises Msg **3960** on conflict.
    fn check_snapshot_write_conflict(
        &self,
        session: &Session,
        table: &Table,
        rows: &[Vec<SqlValue>],
    ) -> Result<(), EngineError> {
        if session.isolation_level() != 5 || session.transaction_count == 0 || rows.is_empty() {
            return Ok(());
        }
        let Some(tx_snap) = &session.tx_snapshot else {
            return Ok(());
        };
        if tx_snap.database_name != normalize(&session.database) {
            return Ok(());
        }
        let db_norm = normalize(&session.database);
        let table_key = table.qualified_name().to_lowercase();
        let committed = self
            .committed
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        // A table-level commit (DDL or unkeyed write) conflicts with any row.
        if committed
            .row_versions
            .get(&(db_norm.clone(), table_key.clone(), String::new()))
            .is_some_and(|&ver| ver > tx_snap.seq)
        {
            return Err(EngineError::snapshot_update_conflict(
                &table.qualified_name(),
                &session.database,
                1,
            ));
        }
        if let Some(indices) = primary_key_positions(table) {
            for row in rows {
                let row_key = row_lock_key(row, &indices);
                if committed
                    .row_versions
                    .get(&(db_norm.clone(), table_key.clone(), row_key))
                    .is_some_and(|&ver| ver > tx_snap.seq)
                {
                    return Err(EngineError::snapshot_update_conflict(
                        &table.qualified_name(),
                        &session.database,
                        1,
                    ));
                }
            }
        }
        Ok(())
    }

    /// `COMMIT TRANSACTION`: closes one level; the snapshot is discarded when
    /// the outermost level commits.
    pub fn commit_transaction(&self, session: &mut Session) -> Result<(), EngineError> {
        if session.transaction_count == 0 {
            return Err(EngineError::new(
                39_00,
                16,
                1,
                "The COMMIT TRANSACTION request has no corresponding BEGIN TRANSACTION.",
                1,
            ));
        }
        if session.transaction_doomed {
            return Err(EngineError::transaction_uncommittable(1));
        }
        session.transaction_count -= 1;
        if session.transaction_count == 0 {
            self.commit_touched(session);
            self.locks.release_transaction(session.id);
            session.snapshot = None;
            session.tx_snapshot = None;
            session.savepoints.clear();
        }
        Ok(())
    }

    /// `ROLLBACK TRANSACTION`: restores every object the transaction wrote
    /// from its first-write snapshot. Objects it never touched keep whatever
    /// another session committed while it was open.
    pub fn rollback_transaction(&self, session: &mut Session) -> Result<(), EngineError> {
        if session.transaction_count == 0 {
            if session.deadlock_victim {
                session.deadlock_victim = false;
                return Ok(());
            }
            return Err(EngineError::rollback_without_transaction(1));
        }
        session.transaction_count = 0;
        session.transaction_doomed = false;
        session.savepoints.clear();
        session.tx_snapshot = None;
        self.restore_transaction(session);
        self.locks.release_transaction(session.id);
        Ok(())
    }

    /// `SAVE TRANSACTION <name>`: records a checkpoint the transaction can
    /// return to with a named rollback.
    pub fn save_transaction(&self, session: &mut Session, name: &str) {
        let Some(snapshot) = self.catalog().database(&session.database).cloned() else {
            return;
        };
        session.savepoints.push(Savepoint {
            name: normalize(name),
            database: session.database.clone(),
            snapshot,
            touched: session.touched.clone(),
        });
    }

    /// `ROLLBACK TRANSACTION <name>`: restores the savepoint and keeps the
    /// transaction open. An unknown name is SQL Server's 6401.
    pub fn rollback_to_savepoint(
        &self,
        session: &mut Session,
        name: &str,
    ) -> Result<(), EngineError> {
        if session.transaction_doomed {
            return Err(EngineError::transaction_uncommittable_savepoint(1));
        }
        let Some(index) = session
            .savepoints
            .iter()
            .rposition(|savepoint| savepoint.name == normalize(name))
        else {
            return Err(EngineError::new(
                6401,
                16,
                1,
                format!(
                    "Cannot roll back {name}. No transaction or savepoint of that name was found."
                ),
                1,
            ));
        };
        let savepoint = session.savepoints[index].clone();
        // Only what this transaction wrote after the savepoint goes back;
        // other sessions' committed rows in the same tables stay.
        let delta = session.touched.since(&savepoint.touched);
        let mut snapshot = Catalog::new();
        snapshot.insert_database(savepoint.snapshot);
        self.catalog
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .restore_touched(&snapshot, &delta);
        let _ = savepoint.database;
        session.touched = savepoint.touched;
        session.savepoints.truncate(index + 1);
        Ok(())
    }

    fn restore_transaction(&self, session: &mut Session) {
        let snapshot = session.snapshot.take();
        let touched = std::mem::take(&mut session.touched);
        if touched.is_empty() {
            return;
        }
        let mut catalog = self.catalog_mut();
        if let Some(snapshot) = snapshot {
            catalog.restore_touched(&snapshot, &touched);
        } else {
            catalog.undo_keyed_inserts(&touched);
        }
    }

    pub fn catalog(&self) -> RwLockReadGuard<'_, Catalog> {
        self.catalog.read().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn catalog_mut(&self) -> RwLockWriteGuard<'_, Catalog> {
        self.catalog.write().unwrap_or_else(PoisonError::into_inner)
    }

    /// Ends a connection: rolls back an open transaction and drops every temp
    /// table the session owned.
    pub fn close_session(&self, session: &mut Session) {
        self.locks.release(session.id);
        if session.transaction_count > 0 {
            session.transaction_count = 0;
            session.transaction_doomed = false;
            session.savepoints.clear();
            self.restore_transaction(session);
        } else {
            session.snapshot = None;
            session.touched = crate::catalog::Touched::default();
            session.savepoints.clear();
        }
        session.temp_tables.clear();
        session.table_variables.clear();
        session.cursors.clear();
    }

    /// Resets per-connection session state when a pooled client sends a TDS
    /// packet with `RESET_CONNECTION` (`0x08`).
    pub fn reset_session(&self, session: &mut Session, skip_tran: bool) {
        if !skip_tran {
            self.locks.release(session.id);
            if session.transaction_count > 0 {
                session.transaction_count = 0;
                session.transaction_doomed = false;
                session.savepoints.clear();
                self.restore_transaction(session);
            } else {
                session.snapshot = None;
                session.touched = crate::catalog::Touched::default();
                session.savepoints.clear();
            }
            session.tx_snapshot = None;
        }
        session.identity_insert = None;
        session.no_count = false;
        session.options.clear();
        session.context_info = None;
        session.session_context.clear();
        session.temp_tables.clear();
        session.table_variables.clear();
        session.cursors.clear();
        session.fetch_status = -1;
        session.error_info = None;
        session.deadlock_victim = false;
    }

    /// Executes a dynamic batch (`sp_executesql` or `EXEC (@sql)`).
    ///
    /// A local temp table created inside a dynamic batch is dropped when the
    /// batch returns; temp tables that existed before stay visible and remain
    /// afterwards. This is SQL Server's scope for `sp_executesql`.
    pub fn execute_dynamic_batch(&self, session: &mut Session, source: &str) -> BatchOutcome {
        let inherited = session.temp_table_names();
        let saved_options = session.options.clone();
        let saved_no_count = session.no_count;
        let outcome = self.execute(session, source);
        session.retain_temp_tables(&inherited);
        session.options = saved_options;
        session.no_count = saved_no_count;
        outcome
    }

    /// Parses and executes a batch, retaining nonfatal top-level raises.
    pub fn execute(&self, session: &mut Session, source: &str) -> BatchOutcome {
        let top_level = session.procedure_scopes.is_empty();
        let outcome = self.execute_batch(session, source);
        if top_level {
            profile::report();
        }
        outcome
    }

    fn execute_batch(&self, session: &mut Session, source: &str) -> BatchOutcome {
        session.lock_manager = Some(Arc::clone(&self.locks));
        // Each request is a new batch: declarations of an earlier one no
        // longer type its variables.
        if session.procedure_scopes.is_empty()
            && let Some(types) = session.variable_types.first_mut()
        {
            types.clear();
        }
        // `GETDATE()` is constant within a batch, and a new batch gets a new
        // clock reading.
        session.now = chrono::Utc::now().naive_utc();
        session.current_sql = source.to_owned();
        let mut outcome = BatchOutcome::default();
        if let Err(error) = self.execute_source(session, source, &mut outcome) {
            outcome.error = Some(error);
        }
        // An uncommittable transaction never survives the outermost batch:
        // SQL Server rolls it back when the batch finishes, so its locks and
        // its -1 state cannot leak into the next request.
        if session.procedure_scopes.is_empty() && session.transaction_doomed {
            let _ = self.rollback_transaction(session);
            if outcome.error.is_none() {
                outcome.error = Some(EngineError::transaction_rolled_back_at_batch_end(1));
            }
        }
        // A table variable never outlives the batch that declared it.
        session.table_variables.clear();
        outcome
    }

    fn execute_source(
        &self,
        session: &mut Session,
        source: &str,
        outcome: &mut BatchOutcome,
    ) -> Result<Flow, EngineError> {
        let statements = self.parse_cached(source)?;
        let mut flow = Flow::Normal;
        for statement in statements.iter() {
            match self.execute_statement(session, statement, outcome) {
                Ok(Flow::Normal) => {}
                Ok(other) => {
                    flow = other;
                    break;
                }
                Err(error)
                    if matches!(statement, Statement::Raiserror { .. })
                        && error.from_raiserror
                        && error.class < 20
                        && session.try_depth == 0
                        && session.trigger_depth == 0
                        && session.procedure_scopes.is_empty() =>
                {
                    outcome.preceding_errors.push(error);
                }
                Err(error) => return Err(error),
            }
        }
        if let Some(error) = outcome.preceding_errors.pop() {
            return Err(error);
        }
        Ok(flow)
    }

    fn parse_cached(&self, source: &str) -> Result<Arc<Vec<Statement>>, EngineError> {
        if let Some(statements) = self
            .parsed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(source)
        {
            return Ok(Arc::clone(statements));
        }
        let statements = Arc::new(frontend::parse_batch(source)?);
        let mut parsed = self.parsed.lock().unwrap_or_else(PoisonError::into_inner);
        if parsed.len() >= PARSED_BATCHES {
            parsed.clear();
        }
        parsed.insert(source.to_owned(), Arc::clone(&statements));
        Ok(statements)
    }

    /// Runs a nested batch in its own table-variable scope.
    ///
    /// Dynamic SQL cannot see the caller's table variables and owns the ones it
    /// declares, so the caller's map is set aside for the duration.
    fn execute_nested_batch(
        &self,
        session: &mut Session,
        source: &str,
        outcome: &mut BatchOutcome,
    ) -> Result<Flow, EngineError> {
        let outer = std::mem::take(&mut session.table_variables);
        let options = session.options.clone();
        let result = self.execute_source(session, source, outcome);
        session.options = options;
        session.table_variables = outer;
        result
    }

    fn execute_block(
        &self,
        session: &mut Session,
        statements: &[Statement],
        outcome: &mut BatchOutcome,
    ) -> Result<Flow, EngineError> {
        for statement in statements {
            let flow = self.execute_statement(session, statement, outcome)?;
            if flow != Flow::Normal {
                return Ok(flow);
            }
        }
        Ok(Flow::Normal)
    }

    /// Runs one statement. A statement another session's lock blocks has
    /// already undone itself; it waits for the lock with no latch held and
    /// runs again. Compound statements are not repeated: their own leaf
    /// statements and conditions wait instead.
    fn execute_statement(
        &self,
        session: &mut Session,
        statement: &Statement,
        outcome: &mut BatchOutcome,
    ) -> Result<Flow, EngineError> {
        if matches!(
            statement,
            Statement::Block(_)
                | Statement::If { .. }
                | Statement::While { .. }
                | Statement::TryCatch { .. }
        ) {
            let started = std::time::Instant::now();
            let result = self.execute_statement_once(session, statement, outcome);
            if started.elapsed() > std::time::Duration::from_secs(1) {
                tracing::debug!(
                    milliseconds = started.elapsed().as_millis(),
                    procedure_depth = session.procedure_scopes.len(),
                    statement = %statement_kind(statement),
                    "slow compound statement"
                );
            }
            return result;
        }
        loop {
            let started = std::time::Instant::now();
            let result = self.execute_statement_once(session, statement, outcome);
            let elapsed = started.elapsed();
            profile::record(statement, elapsed);
            if elapsed > std::time::Duration::from_millis(200) {
                tracing::debug!(
                    milliseconds = elapsed.as_millis(),
                    procedure_depth = session.procedure_scopes.len(),
                    statement = %statement_kind(statement),
                    "slow statement"
                );
            }
            self.locks.release_statement(session.id);
            match result {
                Err(error) if error.is_lock_wait() => {
                    if session.transaction_count == 0 {
                        session.touched = crate::catalog::Touched::default();
                    }
                    self.wait_for_locks(session)?;
                }
                Err(error) => {
                    if session.transaction_count == 0 {
                        session.touched = crate::catalog::Touched::default();
                    } else if error.number == 39_60 {
                        let _ = self.rollback_transaction(session);
                        session.deadlock_victim = true;
                    }
                    tracing::debug!(
                        number = error.number,
                        message = %error.message,
                        procedure_depth = session.procedure_scopes.len(),
                        trigger_depth = session.trigger_depth,
                        statement = %statement_kind(statement),
                        "statement failed"
                    );
                    if session.option_is_on("xact_abort")
                        && !error.from_raiserror
                        && !session.transaction_doomed
                        && session.transaction_count > 0
                    {
                        if session.try_depth > 0 {
                            session.transaction_doomed = true;
                        } else {
                            let _ = self.rollback_transaction(session);
                        }
                    }
                    return Err(error);
                }
                result => {
                    if session.transaction_count == 0 && !session.touched.is_empty() {
                        self.commit_touched(session);
                    }
                    return result;
                }
            }
        }
    }

    /// Evaluates an `IF`/`WHILE` condition, waiting for and retrying on a lock
    /// conflict like a statement does.
    fn eval_condition(&self, session: &mut Session, condition: &Expr) -> Result<bool, EngineError> {
        loop {
            let started = std::time::Instant::now();
            let result = self.eval(session, condition);
            profile::record_condition(condition, started.elapsed());
            self.locks.release_statement(session.id);
            match result {
                Err(error) if error.is_lock_wait() => self.wait_for_locks(session)?,
                result => return Ok(result?.as_sql_bool().unwrap_or(false)),
            }
        }
    }

    /// Blocks until the locks the failed attempt asked for are free.
    ///
    /// A deadlock victim's transaction is rolled back (Msg 1205); a wait
    /// longer than `SET LOCK_TIMEOUT` fails with Msg 1222 and keeps the
    /// transaction, as SQL Server does.
    fn wait_for_locks(&self, session: &mut Session) -> Result<(), EngineError> {
        let requests = std::mem::take(&mut *session.lock_requests.borrow_mut());
        let timeout = session.lock_timeout();
        let blocker = self.locks.first_blocker(session.id, &requests).unwrap_or(0);
        tracing::debug!(
            session = session.id,
            blocker,
            requests = ?requests.iter().take(3).collect::<Vec<_>>(),
            "lock wait"
        );
        let mode = requests
            .iter()
            .map(|request| request.mode)
            .max()
            .unwrap_or(Mode::Shared);
        let _activity = crate::activity::ActiveGuard::waiting(
            session.id,
            i32::try_from(session.id).unwrap_or(i32::MAX),
            crate::catalog::metadata::database_id(&session.database),
            i32::try_from(blocker).unwrap_or(i32::MAX),
            mode.wait_type(),
            &session.current_sql,
        );
        let id = session.id;
        match self.locks.wait(id, &requests, timeout, &|| {
            crate::activity::is_cancelled(id)
        }) {
            Ok(()) => Ok(()),
            Err(crate::locks::WaitError::Deadlock) => {
                if session.transaction_count > 0 {
                    let _ = self.rollback_transaction(session);
                    session.deadlock_victim = true;
                }
                Err(crate::locks::WaitError::Deadlock.into_engine_error(id))
            }
            Err(error) => Err(error.into_engine_error(id)),
        }
    }

    fn execute_statement_once(
        &self,
        session: &mut Session,
        statement: &Statement,
        outcome: &mut BatchOutcome,
    ) -> Result<Flow, EngineError> {
        crate::activity::count_statement(session.id);
        if crate::activity::is_cancelled(session.id) {
            return Err(EngineError::cancelled());
        }
        // A doomed transaction has already failed and may only be read until
        // the client rolls it back. Reject it before the statement runs so no
        // row is written that a later rollback would silently discard.
        if session.transaction_count > 0
            && session.transaction_doomed
            && statement_writes_log(statement)
        {
            return Err(EngineError::transaction_uncommittable(1));
        }
        match statement {
            Statement::Select(query) => {
                if query.select().is_some_and(|select| select.into.is_some()) {
                    self.execute_select_into(session, query)?;
                } else {
                    let result_set = self.execute_query(session, query)?;
                    session.row_count = u64::try_from(result_set.rows.len()).unwrap_or(0);
                    outcome.result_sets.push(result_set);
                }
            }
            Statement::SelectAssign(assign) => {
                let accumulated = {
                    let catalog = self.catalog();
                    if let Some(database) = catalog.database(&session.database) {
                        relational::execute_select_assign_accumulating(session, database, assign)?
                    } else {
                        None
                    }
                };
                if let Some(row_count) = accumulated {
                    session.row_count = u64::try_from(row_count).unwrap_or(0);
                } else {
                    let result_set = self.execute_query(session, &assign.query)?;
                    for row in &result_set.rows {
                        for (target, value) in assign.targets.iter().zip(row.iter()) {
                            session.set_variable(target, value.clone());
                        }
                    }
                    session.row_count = u64::try_from(result_set.rows.len()).unwrap_or(0);
                }
            }
            Statement::Insert(insert) => {
                self.with_trigger_transaction(session, &insert.table, |session| {
                    self.execute_insert(session, insert, outcome)
                })?
            }
            Statement::Update(update) => {
                self.with_trigger_transaction(session, &update_target(update), |session| {
                    self.execute_update(session, update, outcome)
                })?;
            }
            Statement::Delete(delete) => {
                self.with_trigger_transaction(session, &delete.table, |session| {
                    self.execute_delete(session, delete, outcome)
                })?
            }
            Statement::Merge(merge) => {
                self.with_trigger_transaction(session, &merge.target, |session| {
                    self.execute_merge(session, merge, outcome)
                })?
            }
            Statement::Truncate(truncate) => self.execute_truncate(session, truncate, outcome)?,
            Statement::DropTable { name, if_exists } => {
                self.execute_drop_table(session, name, *if_exists, outcome)?;
            }
            Statement::CreateTable(create) => {
                self.execute_create_table(session, create, outcome)?
            }
            Statement::CreateView(create) => {
                let database_name = Self::database_name(session);
                self.with_write(session, |catalog, _session| {
                    let database = catalog
                        .database_mut(&database_name)
                        .ok_or_else(|| EngineError::unknown_database(&database_name, 1))?;
                    ddl::create_view(database, create, 1)
                })?;
                session.touch_view(&create.name);
            }
            Statement::CreateIndex(create) => {
                if let Some(kind) = ScopedTable::of(&create.table) {
                    let mut table = session
                        .scoped_table(kind, &create.table)
                        .cloned()
                        .ok_or_else(|| missing_table(&create.table, 1))?;
                    ddl::add_index(&mut table, create, 1)?;
                    session.store_scoped_table(kind, &create.table, table);
                    session.row_count = 0;
                    return Ok(Flow::Normal);
                }
                let database_name = Self::database_name(session);
                self.with_write(session, |catalog, _session| {
                    let database = catalog
                        .database_mut(&database_name)
                        .ok_or_else(|| EngineError::unknown_database(&database_name, 1))?;
                    ddl::create_index(database, create, 1)
                })?;
                session.touch_table(&create.table);
            }
            Statement::CreateFunction(function) => {
                let database_name = Self::database_name(session);
                self.with_write(session, |catalog, _session| {
                    let database = catalog
                        .database_mut(&database_name)
                        .ok_or_else(|| EngineError::unknown_database(&database_name, 1))?;
                    ddl::create_function(database, function, 1)
                })?;
                session.touch_routine(&function.name);
            }
            Statement::CreateTrigger(trigger) | Statement::AlterTrigger(trigger) => {
                let database_name = Self::database_name(session);
                self.with_write(session, |catalog, _session| {
                    let database = catalog
                        .database_mut(&database_name)
                        .ok_or_else(|| EngineError::unknown_database(&database_name, 1))?;
                    ddl::create_trigger(database, trigger, 1)
                })?;
                session.touch_trigger(&trigger.name);
            }
            Statement::CreateSequence(sequence) => {
                let database_name = Self::database_name(session);
                self.with_write(session, |catalog, _session| {
                    let database = catalog
                        .database_mut(&database_name)
                        .ok_or_else(|| EngineError::unknown_database(&database_name, 1))?;
                    ddl::create_sequence(database, sequence, 1)
                })?;
                session.touch_sequence(&sequence.name);
            }
            Statement::AlterSequence(sequence) => {
                let database_name = Self::database_name(session);
                self.with_write(session, |catalog, _session| {
                    let database = catalog
                        .database_mut(&database_name)
                        .ok_or_else(|| EngineError::unknown_database(&database_name, 1))?;
                    ddl::alter_sequence(database, sequence, 1)
                })?;
                session.touch_sequence(&sequence.name);
            }
            Statement::DropIndex(drop) => {
                let database_name = Self::database_name(session);
                self.with_write(session, |catalog, _session| {
                    let database = catalog
                        .database_mut(&database_name)
                        .ok_or_else(|| EngineError::unknown_database(&database_name, 1))?;
                    ddl::drop_index(database, drop, 1)
                })?;
            }
            Statement::Drop(drop) => {
                let database_name = Self::database_name(session);
                self.with_write(session, |catalog, _session| {
                    let database = catalog
                        .database_mut(&database_name)
                        .ok_or_else(|| EngineError::unknown_database(&database_name, 1))?;
                    ddl::drop_object(database, drop, 1)
                })?;
                if drop.object == ir::DropObject::Sequence {
                    for name in &drop.names {
                        session.touch_sequence(name);
                    }
                }
            }
            Statement::SetOption { name, value } => {
                let value = self.eval(session, value)?;
                if normalize(name) == "nocount" {
                    session.no_count = value.as_sql_bool().unwrap_or(false);
                }
                if normalize(name) == "context_info" {
                    session.context_info = Some(value.clone());
                }
                // `SET LANGUAGE` resets DATEFORMAT to that language's default;
                // a client that set MDY at login must not keep overriding it.
                if normalize(name) == "language" {
                    session.options.remove("dateformat");
                }
                session.options.insert(normalize(name), value);
            }
            Statement::CheckIdent { table, reseed } => {
                let reseed = match reseed {
                    None => None,
                    Some(None) => Some(None),
                    Some(Some(expr)) => {
                        let value = self.eval(session, expr)?;
                        Some(Some(i64::from(int_of(&value).unwrap_or(0))))
                    }
                };
                let database_name = Self::database_name(session);
                let mut catalog = self.catalog_mut();
                let mut name = resolve_name(table).to_owned();
                if table.starts_with('@')
                    && let Some(kind) = ScopedTable::of(&name)
                    && session.scoped_table(kind, &name).is_none()
                    && let Some(SqlValue::String(value)) =
                        session.variable(table.trim_start_matches('@'))
                {
                    name = resolve_name(value).to_owned();
                }
                if let Some(kind) = ScopedTable::of(&name) {
                    let mut table = session
                        .scoped_table(kind, &name)
                        .cloned()
                        .ok_or_else(|| EngineError::invalid_object(&name, 1))?;
                    // Without a value (`CHECKIDENT(t)` or `RESEED` alone) the
                    // identity catches up with the column's highest value.
                    match reseed {
                        None | Some(None) => table.reseed_identity(None),
                        Some(Some(value)) => table.reseed_identity(Some(value)),
                    }
                    session.store_scoped_table(kind, &name, table);
                    session.touch_table(&name);
                    return Ok(Flow::Normal);
                }
                let Some(database) = catalog.database_mut(&database_name) else {
                    return Err(EngineError::unknown_database(&database_name, 1));
                };
                let Some(table) = database.table_mut(&name) else {
                    return Err(EngineError::invalid_object(&name, 1));
                };
                match reseed {
                    None | Some(None) => table.reseed_identity(None),
                    Some(Some(value)) => table.reseed_identity(Some(value)),
                }
                session.touch_table(&name);
            }
            Statement::SetConstraints {
                table,
                name,
                enabled,
                with_check,
            } => {
                let wanted = resolve_name(table).to_owned();
                if *enabled && *with_check {
                    let catalog = self.catalog();
                    let Some(database) = catalog.database(&session.database) else {
                        return Err(EngineError::unknown_database(&session.database, 1));
                    };
                    let Some(existing) = database.table(&wanted) else {
                        return Err(EngineError::invalid_object(&wanted, 1));
                    };
                    let mut preview = existing.clone();
                    preview.enable_constraints(name.as_deref());
                    for row in &preview.rows {
                        self.check_check_constraints(
                            session,
                            database,
                            &preview,
                            row,
                            "ALTER TABLE",
                        )?;
                    }
                }
                let mut catalog = self.catalog_mut();
                session.capture_before_write(&catalog);
                let Some(database) = catalog.database_mut(&session.database) else {
                    return Err(EngineError::unknown_database(&session.database, 1));
                };
                let Some(table) = database.table_mut(&wanted) else {
                    return Err(EngineError::invalid_object(&wanted, 1));
                };
                if *enabled {
                    table.enable_constraints(name.as_deref());
                } else {
                    table.disable_constraints(name.as_deref());
                }
                session.touch_table(&wanted);
            }
            Statement::SetTrigger {
                table,
                name,
                enable,
            } => {
                let mut catalog = self.catalog_mut();
                session.capture_before_write(&catalog);
                let Some(database) = catalog.database_mut(&session.database) else {
                    return Err(EngineError::unknown_database(&session.database, 1));
                };
                if !database.set_trigger_disabled(table, name.as_deref(), !*enable) {
                    return Err(EngineError::invalid_object(
                        name.as_deref().unwrap_or(table),
                        1,
                    ));
                }
                if let Some(name) = name {
                    session.touch_trigger(name);
                } else if let Some(key) = database.object_key(table) {
                    for trigger in database.triggers().filter(|trigger| trigger.table == key) {
                        session.touch_trigger(&trigger.name);
                    }
                }
            }
            Statement::SetIdentityInsert { table, on } => {
                let wanted = resolve_name(table).to_owned();
                let current = session.identity_insert.clone();
                if *on {
                    if let Some(current) = &current
                        && normalize(current) != normalize(&wanted)
                    {
                        return Err(EngineError::new(
                            81_07,
                            16,
                            1,
                            format!(
                                "IDENTITY_INSERT is already ON for table '{current}'. Cannot \
                                 perform SET operation for table '{wanted}'."
                            ),
                            1,
                        ));
                    }
                    let catalog = self.catalog();
                    let exists = catalog.database(&session.database).is_some_and(|database| {
                        database.table(&wanted).is_some() || session.temp_table(&wanted).is_some()
                    });
                    if !exists {
                        return Err(EngineError::invalid_object(&wanted, 1));
                    }
                    session.identity_insert = Some(wanted);
                } else if current
                    .as_deref()
                    .is_some_and(|current| normalize(current) == normalize(&wanted))
                {
                    session.identity_insert = None;
                }
            }
            Statement::SetVariable { name, value } => {
                let value = self.eval(session, value)?;
                session.set_variable(name, value);
            }
            Statement::Declare { declarations } => {
                for declaration in declarations {
                    let value = match &declaration.initial {
                        Some(expr) => {
                            self.coerce(self.eval(session, expr)?, declaration.data_type)?
                        }
                        None => SqlValue::Null,
                    };
                    let name = normalize(&declaration.name);
                    session.declare_variable_type(&name, declaration.data_type);
                    session.set_variable(&name, value);
                    if session.procedure_scopes.is_empty() {
                        session.declared_variables.insert(name);
                    }
                }
            }
            Statement::NoOp => {}
            Statement::Kill(spid) => {
                let session = u64::try_from(*spid).unwrap_or(0);
                crate::activity::kill_session(session);
                self.locks.release(session);
            }
            Statement::SetTruncationWarnings(enabled) => {
                session.verbose_truncation_warnings = *enabled;
            }
            Statement::WaitFor { delay } => {
                if let Some(delay) = delay {
                    let database_id = crate::catalog::metadata::database_id(&session.database);
                    let _activity = crate::activity::ActiveGuard::new(
                        session.id,
                        i32::try_from(session.id).unwrap_or(i32::MAX),
                        database_id,
                        "WAITFOR",
                        &session.current_sql,
                    );
                    // Poll the kill flag so `KILL <spid>` ends this delay the
                    // way SQL Server ends the killed session's wait.
                    let deadline = std::time::Instant::now() + *delay;
                    while std::time::Instant::now() < deadline {
                        if crate::activity::take_killed(session.id) {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                }
            }
            Statement::Print(expr) => {
                let value = self.eval(session, expr)?;
                outcome
                    .infos
                    .push(InfoMessage::print(value.to_display_string()));
            }
            Statement::Raiserror {
                message,
                severity,
                state,
            } => {
                let message = self.eval(session, message)?.to_display_string();
                let severity = int_of(&self.eval(session, severity)?)
                    .and_then(|value| u8::try_from(value).ok())
                    .unwrap_or(16);
                let state = int_of(&self.eval(session, state)?)
                    .and_then(|value| u8::try_from(value).ok())
                    .unwrap_or(1);
                let error = EngineError::raiserror(message, severity, state, 1);
                if severity <= 10 {
                    outcome.infos.push(InfoMessage {
                        number: error.number,
                        class: severity,
                        message: error.message,
                    });
                } else if session.try_depth == 0
                    && session.procedure_scopes.is_empty()
                    && session.trigger_depth == 0
                    && severity <= 18
                {
                    if outcome.error.is_none() {
                        outcome.error = Some(error);
                    } else {
                        outcome.extra_errors.push(error);
                    }
                } else {
                    return Err(error);
                }
            }
            Statement::Throw(arguments) => {
                let error = match arguments {
                    Some((number, message, state)) => {
                        let number = int_of(&self.eval(session, number)?)
                            .and_then(|value| u32::try_from(value).ok())
                            .unwrap_or(50_000);
                        let message = self.eval(session, message)?.to_display_string();
                        let state = int_of(&self.eval(session, state)?)
                            .and_then(|value| u8::try_from(value).ok())
                            .unwrap_or(1);
                        EngineError::new(number, 16, state, message, 1)
                    }
                    None => match &session.error_info {
                        Some(info) => EngineError::new(
                            info.number,
                            info.severity,
                            info.state,
                            info.message.clone(),
                            info.line,
                        ),
                        None => EngineError::new(
                            15_151,
                            16,
                            1,
                            "The THROW statement is not valid outside a CATCH block.",
                            1,
                        ),
                    },
                };
                return Err(error);
            }
            Statement::Exec(exec) => {
                return self.execute_exec(session, exec, outcome);
            }
            Statement::ExecDynamic { arguments } => {
                return self.execute_dynamic(session, arguments, outcome);
            }
            Statement::DeclareCursor { name, query, local } => {
                let key = if *local {
                    session.local_cursor_key(name)
                } else {
                    normalize(name)
                };
                if session.cursors.contains_key(&key) {
                    return Err(EngineError::new(
                        16_915,
                        16,
                        1,
                        format!("A cursor with the name '{name}' already exists."),
                        1,
                    ));
                }
                session.cursors.insert(
                    key,
                    Cursor {
                        query: (**query).clone(),
                        result: None,
                        position: 0,
                        open: false,
                    },
                );
            }
            Statement::OpenCursor { name } => {
                let key = session.cursor_key(name);
                let Some(cursor) = session.cursors.get(&key) else {
                    return Err(cursor_does_not_exist(name));
                };
                let query = cursor.query.clone();
                let result = self.execute_query(session, &query)?;
                if let Some(cursor) = session.cursors.get_mut(&key) {
                    cursor.result = Some(result);
                    cursor.position = 0;
                    cursor.open = true;
                }
            }
            Statement::CloseCursor { name } => {
                let key = session.cursor_key(name);
                let Some(cursor) = session.cursors.get_mut(&key) else {
                    return Err(cursor_does_not_exist(name));
                };
                cursor.open = false;
                cursor.position = 0;
            }
            Statement::DeallocateCursor { name } => {
                let key = session.cursor_key(name);
                if session.cursors.remove(&key).is_none() {
                    return Err(cursor_does_not_exist(name));
                }
            }
            Statement::Fetch { cursor, into } => {
                self.execute_fetch(session, cursor, into, outcome)?;
            }
            Statement::Use(database) => {
                if self.catalog().contains_database(database) {
                    session.database.clone_from(database);
                } else {
                    return Err(EngineError::unknown_database(database, 1));
                }
            }
            Statement::BackupDatabase { database, path } => {
                let catalog = self.catalog();
                let snapshot = catalog
                    .database(database)
                    .cloned()
                    .ok_or_else(|| EngineError::unknown_database(database, 1))?;
                self.backups
                    .write()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(normalize(path), snapshot);
            }
            Statement::RestoreFileListOnly { path } => {
                let source = self.resolve_backup_logical_name(path)?;
                let mut set = ResultSet::new(vec![
                    Column::new("LogicalName", SqlType::NVarChar { length: 128 }, false),
                    Column::new("PhysicalName", SqlType::NVarChar { length: 260 }, false),
                    Column::new("Type", SqlType::Char { length: 1 }, false),
                    Column::new("FileGroupName", SqlType::NVarChar { length: 128 }, true),
                    Column::new("Size", SqlType::BigInt, false),
                    Column::new("MaxSize", SqlType::BigInt, false),
                    Column::new("FileId", SqlType::BigInt, false),
                ]);
                match source {
                    BackupSource::Native(bytes) => set.rows = crate::backup::file_list(&bytes)?,
                    BackupSource::Legacy(logical_base) => {
                        set.rows.push(vec![
                            SqlValue::String(logical_base.clone()),
                            SqlValue::String(format!("/var/opt/mssql/data/{logical_base}.mdf")),
                            SqlValue::String("D".to_owned()),
                            SqlValue::String("PRIMARY".to_owned()),
                            SqlValue::BigInt(8 * 1024 * 1024),
                            SqlValue::BigInt(35_184_372_080_640),
                            SqlValue::BigInt(1),
                        ]);
                        set.rows.push(vec![
                            SqlValue::String(format!("{logical_base}_Log")),
                            SqlValue::String(format!("/var/opt/mssql/data/{logical_base}_Log.ldf")),
                            SqlValue::String("L".to_owned()),
                            SqlValue::Null,
                            SqlValue::BigInt(8 * 1024 * 1024),
                            SqlValue::BigInt(2_199_023_255_552),
                            SqlValue::BigInt(2),
                        ]);
                    }
                }
                outcome.result_sets.push(set);
            }
            Statement::RestoreDatabase {
                database,
                path,
                replace,
                moves,
            } => {
                let snapshot = self
                    .backups
                    .read()
                    .unwrap_or_else(PoisonError::into_inner)
                    .get(&normalize(path))
                    .cloned();
                if let Some(snapshot) = snapshot {
                    self.with_write(session, |catalog, _session| {
                        let mut restored = snapshot.clone();
                        restored.name = normalize(database);
                        catalog.insert_database(restored.clone());
                        let mut committed = self
                            .committed
                            .write()
                            .unwrap_or_else(PoisonError::into_inner);
                        committed.seq = committed.seq.saturating_add(1);
                        if restored.allow_snapshot_isolation || restored.read_committed_snapshot {
                            committed.catalog.insert_database(restored);
                        } else {
                            committed.catalog.remove_database(database);
                        }
                        Ok(())
                    })?;
                } else {
                    match read_disk_restore(path)? {
                        DiskRestore::Native(bytes) => {
                            if session.transaction_count != 0 {
                                return Err(EngineError::unsupported("restore in transaction", 1));
                            }
                            let _exclusive = self
                                .restoring
                                .try_lock()
                                .map_err(|_| EngineError::unsupported("concurrent restore", 1))?;
                            let staged = crate::backup::restore(&bytes, database, moves)?;
                            let key = normalize(database);
                            let mut catalog =
                                self.catalog.write().unwrap_or_else(PoisonError::into_inner);
                            if (!replace && catalog.contains_database(&key))
                                || self.locks.database_busy(&key)
                            {
                                return Err(EngineError::unsupported(
                                    "restore target exists or is busy",
                                    1,
                                ));
                            }
                            let mut committed = self
                                .committed
                                .write()
                                .unwrap_or_else(PoisonError::into_inner);
                            committed.seq = committed.seq.saturating_add(1);
                            committed.row_versions.retain(|(db, _, _), _| db != &key);
                            if staged.allow_snapshot_isolation || staged.read_committed_snapshot {
                                committed.catalog.insert_database(staged.clone());
                            } else {
                                committed.catalog.remove_database(&key);
                            }
                            catalog.insert_database(staged);
                        }
                        DiskRestore::Script(sql_source) => {
                            self.with_write(session, |catalog, _session| {
                                let fresh = Database::new(database);
                                catalog.insert_database(fresh.clone());
                                let mut committed = self
                                    .committed
                                    .write()
                                    .unwrap_or_else(PoisonError::into_inner);
                                committed.seq = committed.seq.saturating_add(1);
                                committed.catalog.remove_database(database);
                                Ok(())
                            })?;
                            let _ = crate::schema::load_lenient(self, database, &sql_source);
                        }
                    }
                }
            }
            Statement::DropDatabase(database) => {
                self.with_write(session, |catalog, _session| {
                    catalog.remove_database(database);
                    let mut committed = self
                        .committed
                        .write()
                        .unwrap_or_else(PoisonError::into_inner);
                    committed.seq = committed.seq.saturating_add(1);
                    committed.catalog.remove_database(database);
                    Ok(())
                })?;
            }
            Statement::AlterDatabase { database, option } => {
                let target_db = if database.eq_ignore_ascii_case("CURRENT") {
                    session.database.clone()
                } else {
                    database.clone()
                };
                match option {
                    ir::AlterDatabaseOption::AllowSnapshotIsolation(enabled) => {
                        let mut catalog = self.catalog_mut();
                        let live_db = catalog
                            .database_mut(&target_db)
                            .ok_or_else(|| EngineError::unknown_database(&target_db, 1))?;
                        let was_tracked =
                            live_db.allow_snapshot_isolation || live_db.read_committed_snapshot;
                        live_db.allow_snapshot_isolation = *enabled;
                        let keep =
                            live_db.allow_snapshot_isolation || live_db.read_committed_snapshot;
                        let mut committed = self
                            .committed
                            .write()
                            .unwrap_or_else(PoisonError::into_inner);
                        if keep {
                            if !was_tracked {
                                committed.catalog.insert_database(live_db.clone());
                            } else if let Some(committed_db) =
                                committed.catalog.database_mut(&target_db)
                            {
                                committed_db.allow_snapshot_isolation = *enabled;
                            }
                        } else {
                            committed.catalog.remove_database(&target_db);
                        }
                    }
                    ir::AlterDatabaseOption::ReadCommittedSnapshot(enabled) => {
                        let mut catalog = self.catalog_mut();
                        let live_db = catalog
                            .database_mut(&target_db)
                            .ok_or_else(|| EngineError::unknown_database(&target_db, 1))?;
                        let was_tracked =
                            live_db.allow_snapshot_isolation || live_db.read_committed_snapshot;
                        live_db.read_committed_snapshot = *enabled;
                        let keep =
                            live_db.allow_snapshot_isolation || live_db.read_committed_snapshot;
                        let mut committed = self
                            .committed
                            .write()
                            .unwrap_or_else(PoisonError::into_inner);
                        if keep {
                            if !was_tracked {
                                committed.catalog.insert_database(live_db.clone());
                            } else if let Some(committed_db) =
                                committed.catalog.database_mut(&target_db)
                            {
                                committed_db.read_committed_snapshot = *enabled;
                            }
                        } else {
                            committed.catalog.remove_database(&target_db);
                        }
                    }
                    ir::AlterDatabaseOption::Other => {}
                }
            }
            Statement::BeginTransaction => {
                self.begin_transaction(session);
            }
            Statement::CommitTransaction => {
                self.commit_transaction(session)?;
            }
            Statement::RollbackTransaction => {
                self.rollback_transaction(session)?;
            }
            Statement::RollbackSavepoint(name) => {
                self.rollback_to_savepoint(session, name)?;
            }
            Statement::SaveTransaction(name) => {
                self.save_transaction(session, name);
            }
            Statement::BatchSeparator => {
                for name in session.declared_variables.drain() {
                    session.variables.remove(&name);
                }
                if let Some(types) = session.variable_types.first_mut() {
                    types.clear();
                }
                // `GO` ends the batch scope, so its table variables go too.
                session.table_variables.clear();
            }
            Statement::CreateProcedure(procedure) | Statement::AlterProcedure(procedure) => {
                let database_name = Self::database_name(session);
                self.with_write(session, |catalog, _session| {
                    let database = catalog
                        .database_mut(&database_name)
                        .ok_or_else(|| EngineError::unknown_database(&database_name, 1))?;
                    ddl::create_procedure(database, procedure, 1)
                })?;
                session.touch_routine(&procedure.name);
            }
            Statement::DeclareTable(declare) => {
                self.execute_declare_table(session, declare)?;
            }
            Statement::AlterTable(alter) => {
                self.execute_alter_table(session, alter)?;
            }
            Statement::If {
                condition,
                then_branch,
                else_branch,
            } => {
                let branch = if self.eval_condition(session, condition)? {
                    then_branch
                } else {
                    else_branch
                };
                return self.execute_block(session, branch, outcome);
            }
            Statement::While { condition, body } => loop {
                if !self.eval_condition(session, condition)? {
                    break;
                }
                match self.execute_block(session, body, outcome)? {
                    Flow::Normal | Flow::Continue => {}
                    Flow::Break => break,
                    Flow::Return(value) => return Ok(Flow::Return(value)),
                }
            },
            Statement::Block(statements) => {
                return self.execute_block(session, statements, outcome);
            }
            Statement::TryCatch {
                try_block,
                catch_block,
            } => {
                session.try_depth += 1;
                let tried = self.execute_block(session, try_block, outcome);
                session.try_depth -= 1;
                let caught = match tried {
                    Ok(flow) => return Ok(flow),
                    Err(error) => error,
                };
                // A CATCH block hides the error from the client; keep it
                // visible to whoever is diagnosing a diverging procedure.
                tracing::debug!(
                    number = caught.number,
                    procedure = %caught.procedure,
                    message = %caught.message,
                    "error caught by TRY/CATCH"
                );
                session.error_info = Some(ErrorInfo::from(&caught));
                let result = self.execute_block(session, catch_block, outcome);
                session.error_info = None;
                return result;
            }
            Statement::Break => return Ok(Flow::Break),
            Statement::Continue => return Ok(Flow::Continue),
            Statement::Return(value) => {
                let status = match value {
                    Some(expr) => {
                        let value = self.eval(session, expr)?;
                        // T-SQL's return status is an int, but production
                        // procedures return sequence values that overflow it;
                        // the caller here only needs a status, so saturate
                        // instead of failing the whole procedure.
                        int_of(&value).unwrap_or(0)
                    }
                    None => 0,
                };
                return Ok(Flow::Return(status));
            }
        }
        Ok(Flow::Normal)
    }

    /// Executes one procedure call by name, as an RPC does. Parameters are
    /// supplied by name or position; `None` values mean `DEFAULT`. A failure
    /// is carried in [`CalledProcedure::outcome`] so result sets produced
    /// before the error are not lost to a `TRY/CATCH` caller.
    pub fn call_procedure(
        &self,
        session: &mut Session,
        name: &str,
        arguments: &[ProcedureArgument],
    ) -> CalledProcedure {
        let procedure = {
            let catalog = self.catalog();
            catalog
                .database(&session.database)
                .and_then(|database| database.procedure(name))
        };
        let Some(procedure) = procedure else {
            return CalledProcedure {
                outcome: BatchOutcome {
                    error: Some(EngineError::unknown_procedure(name, 1)),
                    ..BatchOutcome::default()
                },
                return_status: 0,
                parameters: Vec::new(),
            };
        };
        self.invoke(session, &procedure, arguments)
    }

    fn execute_fetch(
        &self,
        session: &mut Session,
        cursor: &str,
        into: &[String],
        outcome: &mut BatchOutcome,
    ) -> Result<(), EngineError> {
        let key = session.cursor_key(cursor);
        let fetched = {
            let Some(state) = session.cursors.get_mut(&key) else {
                return Err(cursor_does_not_exist(cursor));
            };
            if !state.open {
                return Err(EngineError::new(16_917, 16, 1, "Cursor is not open.", 1));
            }
            let Some(result) = state.result.as_ref() else {
                return Err(EngineError::new(16_917, 16, 1, "Cursor is not open.", 1));
            };
            if state.position < result.rows.len() {
                let row = result.rows[state.position].clone();
                let columns = result.columns.clone();
                state.position += 1;
                Some((columns, row))
            } else {
                None
            }
        };

        match fetched {
            Some((columns, row)) => {
                session.fetch_status = 0;
                if into.is_empty() {
                    let mut result = ResultSet::new(columns);
                    result.push_row(row);
                    outcome.result_sets.push(result);
                } else {
                    if into.len() != row.len() {
                        return Err(EngineError::new(
                            16_921,
                            16,
                            1,
                            "The number of variables declared in the INTO list does not match \
                             the number of columns in the cursor.",
                            1,
                        ));
                    }
                    for (name, value) in into.iter().zip(row) {
                        session.set_variable(name, value);
                    }
                }
            }
            None => session.fetch_status = -1,
        }
        Ok(())
    }

    fn execute_exec(
        &self,
        session: &mut Session,
        exec: &ir::ExecStatement,
        outcome: &mut BatchOutcome,
    ) -> Result<Flow, EngineError> {
        let procedure = normalize(&exec.procedure);
        if procedure == "sp_executesql" {
            return self.execute_sp_executesql(session, &exec.arguments, outcome);
        }
        if procedure == "sp_rename" {
            let arguments = self.evaluate_arguments(session, &exec.arguments)?;
            let values: Vec<String> = arguments
                .iter()
                .filter_map(|argument| argument.value.as_ref())
                .map(SqlValue::to_display_string)
                .collect();
            let (Some(old), Some(new)) = (values.first(), values.get(1)) else {
                return Err(EngineError::new(
                    201,
                    16,
                    1,
                    "Procedure or function 'sp_rename' expects parameter '@objname', which was \
                     not supplied.",
                    1,
                ));
            };
            let database_name = Self::database_name(session);
            let renamed = {
                let mut catalog = self.catalog_mut();
                let database = catalog
                    .database_mut(&database_name)
                    .ok_or_else(|| EngineError::unknown_database(&database_name, 1))?;
                // `'table.column'` renames a column; a bare name renames the
                // table, or the procedure, function or view of that name.
                match old.rsplit_once('.') {
                    Some((table, column)) if database.table(table).is_some() => {
                        database.rename_column(table, column, new)
                    }
                    _ if database.table(old).is_none() && database.rename_module(old, new) => {
                        session.touch_routine(old);
                        session.touch_routine(new);
                        session.touch_view(old);
                        session.touch_view(new);
                        true
                    }
                    _ => database.rename_table(old, new),
                }
            };
            let renamed_table = old
                .rsplit_once('.')
                .map_or(old.as_str(), |(table, _)| table);
            session.touch_table(renamed_table);
            session.touch_table(new);
            if !renamed {
                return Err(EngineError::invalid_object(old, 1));
            }
            if session.procedure_scopes.is_empty() {
                outcome.return_status = Some(0);
            }
            return Ok(Flow::Normal);
        }
        let bare_proc = normalize(resolve_name(&procedure));
        if matches!(
            bare_proc.as_str(),
            "sp_cdc_enable_table" | "sp_cdc_disable_table"
        ) {
            let arguments = self.evaluate_arguments(session, &exec.arguments)?;
            let schema = app_lock_argument(&arguments, "source_schema", 0)
                .unwrap_or_else(|| "dbo".to_owned());
            if let Some(source_name) = app_lock_argument(&arguments, "source_name", 1) {
                let qualified = format!("{schema}.{source_name}");
                let enable = bare_proc == "sp_cdc_enable_table";
                let _ = self.with_write(session, |catalog, session| {
                    if let Some(db) = catalog.database_mut(&session.database)
                        && let Some(table) = db.table_mut(&qualified)
                    {
                        table.is_tracked_by_cdc = enable;
                    }
                    Ok(())
                });
            }
            if session.procedure_scopes.is_empty() {
                outcome.return_status = Some(0);
            }
            return Ok(Flow::Normal);
        }
        if matches!(
            bare_proc.as_str(),
            "sp_configure" | "sp_cdc_enable_db" | "sp_cdc_disable_db"
        ) {
            if session.procedure_scopes.is_empty() {
                outcome.return_status = Some(0);
            }
            return Ok(Flow::Normal);
        }
        if procedure == "sp_set_session_context" {
            let arguments = self.evaluate_arguments(session, &exec.arguments)?;
            if let Some(key) = app_lock_argument(&arguments, "key", 0) {
                let value = arguments
                    .iter()
                    .find(|argument| {
                        argument.name.as_deref().is_some_and(|name| {
                            name.trim_start_matches('@').eq_ignore_ascii_case("value")
                        })
                    })
                    .or_else(|| arguments.get(1).filter(|argument| argument.name.is_none()))
                    .and_then(|argument| argument.value.clone())
                    .unwrap_or(SqlValue::Null);
                session.session_context.insert(key, value);
            }
            if session.procedure_scopes.is_empty() {
                outcome.return_status = Some(0);
            }
            return Ok(Flow::Normal);
        }
        if procedure == "sp_getapplock" || procedure == "sp_releaseapplock" {
            let arguments = self.evaluate_arguments(session, &exec.arguments)?;
            let status = if procedure == "sp_getapplock" {
                self.get_app_lock(session, &arguments)?
            } else {
                self.release_app_lock(session, &arguments)?
            };
            if let Some(name) = &exec.return_variable {
                if !session.variable_exists(name) {
                    return Err(must_declare(name));
                }
                session.set_variable(name, SqlValue::Int(status));
            }
            if session.procedure_scopes.is_empty() {
                outcome.return_status = Some(0);
            }
            return Ok(Flow::Normal);
        }
        let arguments = self.evaluate_arguments(session, &exec.arguments)?;
        let called = self.call_procedure(session, &exec.procedure, &arguments);
        let error = called.outcome.error.clone();
        if error.is_none() {
            self.write_output_arguments(session, exec, &called)?;
            if let Some(name) = &exec.return_variable {
                if !session.variable_exists(name) {
                    return Err(must_declare(name));
                }
                session.set_variable(name, SqlValue::Int(called.return_status));
            }
        }
        let top_level = session.procedure_scopes.is_empty();
        let return_status = called.return_status;
        let output_parameters = called.output_parameters();
        // The error propagates as `Err`, so a `TRY/CATCH` caller can handle
        // it; merging it into the outcome as well would leave a handled error
        // visible to the outer caller.
        let mut call_outcome = called.outcome;
        call_outcome.error = None;
        outcome.merge(call_outcome);
        if error.is_none() && top_level {
            outcome.return_status = Some(return_status);
            outcome.output_parameters = output_parameters;
        }
        match error {
            Some(error) => Err(error),
            None => Ok(Flow::Normal),
        }
    }

    /// `sp_getapplock`. Returns SQL Server's status: 0 granted at once, 1
    /// granted after a wait, -1 timed out, -3 chosen as deadlock victim, -999
    /// a parameter or validation error.
    fn get_app_lock(
        &self,
        session: &mut Session,
        arguments: &[ProcedureArgument],
    ) -> Result<i32, EngineError> {
        let argument = |name: &str, position: usize| app_lock_argument(arguments, name, position);
        let Some(resource) = argument("resource", 0) else {
            return Ok(-999);
        };
        let mode = match argument("lockmode", 1)
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str()
        {
            "shared" | "intentshared" => Mode::Shared,
            "update" | "intentexclusive" => Mode::Update,
            "exclusive" => Mode::Exclusive,
            _ => return Ok(-999),
        };
        let duration = match argument("lockowner", 2)
            .unwrap_or_else(|| "Transaction".to_owned())
            .to_ascii_lowercase()
            .as_str()
        {
            "transaction" if session.transaction_count > 0 => LockDuration::Transaction,
            "session" => LockDuration::Session,
            _ => return Ok(-999),
        };
        let timeout = match argument("locktimeout", 3).and_then(|value| value.parse::<i64>().ok()) {
            Some(milliseconds) => u64::try_from(milliseconds)
                .ok()
                .map(std::time::Duration::from_millis),
            None => session.lock_timeout(),
        };
        let requests = [Request::new(
            Resource::App(format!("{}.{resource}", normalize(&session.database))),
            mode,
        )];
        let mut waited = false;
        loop {
            if self
                .locks
                .try_acquire(session.id, &requests, duration)
                .is_ok()
            {
                return Ok(i32::from(waited));
            }
            if timeout == Some(std::time::Duration::ZERO) {
                return Ok(-1);
            }
            *session.lock_requests.borrow_mut() = requests.to_vec();
            match self.wait_for_locks(session) {
                Ok(()) => waited = true,
                Err(error) if error.number == 1222 => return Ok(-1),
                Err(error) if error.number == 1205 => return Ok(-3),
                Err(error) => return Err(error),
            }
        }
    }

    /// `sp_releaseapplock`: 0 when released; Msg 1223 when the lock is not
    /// held.
    fn release_app_lock(
        &self,
        session: &Session,
        arguments: &[ProcedureArgument],
    ) -> Result<i32, EngineError> {
        let Some(resource) = app_lock_argument(arguments, "resource", 0) else {
            return Ok(-999);
        };
        let principal =
            app_lock_argument(arguments, "dbprincipal", 2).unwrap_or_else(|| "public".to_owned());
        let lock = Resource::App(format!("{}.{resource}", normalize(&session.database)));
        if self.locks.release_resource(session.id, &lock) {
            return Ok(0);
        }
        Err(EngineError::new(
            1223,
            16,
            1,
            format!(
                "Cannot release the application lock (Database Principal: '{principal}', Resource: '{resource}') because it is not currently held."
            ),
            1,
        ))
    }

    /// Writes each `OUTPUT` argument back into the caller's variable.
    fn write_output_arguments(
        &self,
        session: &mut Session,
        exec: &ir::ExecStatement,
        called: &CalledProcedure,
    ) -> Result<(), EngineError> {
        let mut named = HashMap::new();
        if exec
            .arguments
            .iter()
            .any(|arg| arg.output && arg.name.is_some())
        {
            for parameter in &called.parameters {
                named.entry(normalize(&parameter.name)).or_insert(parameter);
            }
        }
        let mut next_positional = 0;
        for argument in &exec.arguments {
            let parameter = match &argument.name {
                Some(name) if argument.output => named.get(&normalize(name)).copied(),
                Some(_) => continue,
                None => {
                    let parameter = called.parameters.get(next_positional);
                    next_positional += 1;
                    parameter
                }
            };
            if !argument.output {
                continue;
            }
            let Some(parameter) = parameter else {
                continue;
            };
            let ir::ExecArgumentValue::Expr(Expr::Variable(name)) = &argument.value else {
                return Err(EngineError::new(
                    137,
                    15,
                    2,
                    "Must declare the scalar variable for the OUTPUT parameter.",
                    1,
                ));
            };
            if !session.variable_exists(name) {
                return Err(must_declare(name));
            }
            session.set_variable(name, parameter.value.clone());
        }
        Ok(())
    }

    fn evaluate_arguments(
        &self,
        session: &Session,
        arguments: &[ir::ExecArgument],
    ) -> Result<Vec<ProcedureArgument>, EngineError> {
        arguments
            .iter()
            .map(|argument| {
                let mut table = None;
                let value = match &argument.value {
                    ir::ExecArgumentValue::Expr(Expr::Variable(name)) => {
                        let candidate = format!("@{name}");
                        if let Some(source) = session.table_variable(&candidate) {
                            table = Some(source.clone());
                            None
                        } else {
                            Some(self.eval(session, &Expr::Variable(name.clone()))?)
                        }
                    }
                    ir::ExecArgumentValue::Expr(expr) => Some(self.eval(session, expr)?),
                    ir::ExecArgumentValue::Default => None,
                };
                Ok(ProcedureArgument {
                    name: argument.name.clone(),
                    value,
                    output: argument.output,
                    table,
                })
            })
            .collect()
    }

    /// `EXEC (@sql)`.
    fn execute_dynamic(
        &self,
        session: &mut Session,
        arguments: &[ir::ExecArgument],
        outcome: &mut BatchOutcome,
    ) -> Result<Flow, EngineError> {
        if arguments.len() != 1 {
            return Err(EngineError::unsupported(
                "EXEC() with parameter arguments",
                1,
            ));
        }
        let ir::ExecArgumentValue::Expr(expr) = &arguments[0].value else {
            return Err(EngineError::unsupported("EXEC() DEFAULT", 1));
        };
        let sql = self.eval(session, expr)?.to_display_string();
        self.execute_nested_batch(session, &sql, outcome)
    }

    /// `EXEC sp_executesql @sql, N'@a int', @a = @value`.
    fn execute_sp_executesql(
        &self,
        session: &mut Session,
        arguments: &[ir::ExecArgument],
        outcome: &mut BatchOutcome,
    ) -> Result<Flow, EngineError> {
        let Some(first) = arguments.first() else {
            return Err(EngineError::new(
                214,
                16,
                2,
                "Procedure expects parameter '@statement' of type 'ntext/nchar/nvarchar'.",
                1,
            ));
        };
        let ir::ExecArgumentValue::Expr(expr) = &first.value else {
            return Err(EngineError::new(
                214,
                16,
                2,
                "Procedure expects parameter '@statement' of type 'ntext/nchar/nvarchar'.",
                1,
            ));
        };
        let sql = self.eval(session, expr)?.to_display_string();

        // The second argument, when present, is the parameter declaration
        // list. It supplies the names for positionally bound values.
        let mut declarations = Vec::new();
        if let Some(declaration) = arguments.get(1)
            && let ir::ExecArgumentValue::Expr(expr) = &declaration.value
        {
            let text = self.eval(session, expr)?.to_display_string();
            declarations = sp_executesql_parameters(&text);
        }

        let mut frame = HashMap::new();
        let mut outputs = Vec::new();
        let output_names: HashSet<_> = declarations
            .iter()
            .filter(|(_, output)| *output)
            .map(|(name, _)| name.as_str())
            .collect();
        for (offset, argument) in arguments.iter().skip(2).enumerate() {
            let ir::ExecArgumentValue::Expr(expr) = &argument.value else {
                continue;
            };
            let value = self.eval(session, expr)?;
            let name = argument
                .name
                .as_deref()
                .or_else(|| declarations.get(offset).map(|(name, _)| name.as_str()));
            if let Some(name) = name {
                let key = normalize(name.trim_start_matches('@'));
                if argument.output
                    && let Expr::Variable(caller) = expr
                    && output_names.contains(key.as_str())
                {
                    outputs.push((key.clone(), caller));
                }
                frame.insert(key, value);
            }
        }

        session.enter_scope(frame);
        let result = self.execute_nested_batch(session, &sql, outcome);
        let frame = session.leave_scope();
        if result.is_ok() {
            for (key, caller) in outputs {
                if let Some(value) = frame.get(&key) {
                    session.set_variable(caller, value.clone());
                }
            }
        }
        result
    }

    fn bind_parameters(
        &self,
        session: &Session,
        procedure: &ir::Procedure,
        arguments: &[ProcedureArgument],
    ) -> Result<BoundArguments, EngineError> {
        let mut supplied: Vec<Option<&ProcedureArgument>> = vec![None; procedure.parameters.len()];
        let mut named = HashMap::new();
        if arguments.iter().any(|arg| arg.name.is_some()) {
            for (index, parameter) in procedure.parameters.iter().enumerate() {
                named.entry(normalize(&parameter.name)).or_insert(index);
            }
        }
        let mut next_positional = 0;
        for argument in arguments {
            let index = if let Some(name) = &argument.name {
                named.get(&normalize(name)).copied().ok_or_else(|| {
                    EngineError::new(
                        8145,
                        16,
                        2,
                        format!(
                            "'@{name}' is not a parameter for procedure {}.",
                            procedure.qualified_name()
                        ),
                        1,
                    )
                })?
            } else {
                while next_positional < supplied.len() && supplied[next_positional].is_some() {
                    next_positional += 1;
                }
                if next_positional >= supplied.len() {
                    return Err(too_many_arguments(procedure));
                }
                let index = next_positional;
                next_positional += 1;
                index
            };
            if supplied[index].is_some() {
                return Err(too_many_arguments(procedure));
            }
            supplied[index] = Some(argument);
        }

        let mut frame = HashMap::new();
        let mut tables = HashMap::new();
        for (parameter, argument) in procedure.parameters.iter().zip(supplied) {
            if parameter.table {
                let Some(source) = argument.and_then(|argument| argument.table.clone()) else {
                    return Err(EngineError::new(
                        201,
                        16,
                        2,
                        format!(
                            "Procedure or function '{}' expects parameter '@{}',                              which was not supplied.",
                            procedure.qualified_name(),
                            parameter.name
                        ),
                        1,
                    ));
                };
                tables.insert(format!("@{}", normalize(&parameter.name)), source);
                continue;
            }
            if argument.is_some_and(|argument| argument.table.is_some()) {
                return Err(EngineError::new(
                    206,
                    16,
                    1,
                    "Operand type clash: table is incompatible with the declared parameter type.",
                    1,
                ));
            }
            let value = match argument {
                Some(ProcedureArgument {
                    value: Some(value), ..
                }) => value.clone(),
                Some(ProcedureArgument { value: None, .. }) | None => match &parameter.default {
                    Some(default) => self.eval(session, default)?,
                    None => {
                        if argument.is_some() {
                            SqlValue::Null
                        } else {
                            return Err(EngineError::new(
                                201,
                                16,
                                2,
                                format!(
                                    "Procedure or function '{}' expects parameter '@{}', \
                                         which was not supplied.",
                                    procedure.qualified_name(),
                                    parameter.name
                                ),
                                1,
                            ));
                        }
                    }
                },
            };
            let value = relational::truncate_cast(
                self.coerce(value, parameter.data_type)?,
                parameter.data_type,
            );
            frame.insert(normalize(&parameter.name), value);
        }
        Ok((frame, tables))
    }

    fn invoke(
        &self,
        session: &mut Session,
        procedure: &ir::Procedure,
        arguments: &[ProcedureArgument],
    ) -> CalledProcedure {
        let (frame, tables) = match self.bind_parameters(session, procedure, arguments) {
            Ok(bound) => bound,
            Err(error) => {
                return CalledProcedure {
                    outcome: BatchOutcome {
                        error: Some(error),
                        ..BatchOutcome::default()
                    },
                    return_status: 0,
                    parameters: Vec::new(),
                };
            }
        };
        // A temp table created inside the procedure is local to the call, the
        // way SQL Server drops a `#t` created by a procedure at its exit.
        let inherited: HashSet<String> = session.temp_tables.keys().cloned().collect();
        // Table variables are scoped to the procedure: it cannot see the
        // caller's and its own end with the call.
        let outer_variables = std::mem::take(&mut session.table_variables);
        let inherited_cursors: HashSet<String> = session.cursors.keys().cloned().collect();
        // Table-valued parameters are table variables inside the body.
        session.table_variables.extend(tables);
        session.enter_scope(frame);
        for parameter in procedure
            .parameters
            .iter()
            .filter(|parameter| !parameter.table)
        {
            session.declare_variable_type(&parameter.name, parameter.data_type);
        }
        let mut outcome = BatchOutcome::default();
        let result = self.execute_block(session, &procedure.body, &mut outcome);
        let frame = session.leave_scope();
        session.temp_tables.retain(|key, _| inherited.contains(key));
        session.table_variables = outer_variables;
        session
            .cursors
            .retain(|name, _| inherited_cursors.contains(name));

        let parameters = procedure
            .parameters
            .iter()
            .filter(|parameter| !parameter.table)
            .map(|parameter| CalledParameter {
                name: parameter.name.clone(),
                data_type: parameter.data_type,
                output: parameter.output,
                value: self
                    .coerce(
                        frame
                            .get(&normalize(&parameter.name))
                            .cloned()
                            .unwrap_or(SqlValue::Null),
                        parameter.data_type,
                    )
                    // A value the declared type cannot hold would desynchronise
                    // the RETURNVALUE token; SQL Server would have raised 245 at
                    // the assignment instead.
                    .unwrap_or(SqlValue::Null),
            })
            .collect();

        {
            let catalog = self.catalog();
            if let Some(database) = catalog.database(&session.database)
                && let Some(object_id) =
                    crate::catalog::metadata::object_id(database, &procedure.name)
            {
                database.record_procedure(object_id);
            }
        }
        match result {
            Ok(flow) => {
                let return_status = match flow {
                    Flow::Return(status) => status,
                    _ => 0,
                };
                CalledProcedure {
                    outcome,
                    return_status,
                    parameters,
                }
            }
            Err(mut error) => {
                if error.procedure.is_empty() {
                    error.procedure = procedure.qualified_name();
                }
                outcome.error = Some(error);
                CalledProcedure {
                    outcome,
                    return_status: 0,
                    parameters,
                }
            }
        }
    }

    /// Runs a mutating statement under the catalog's write lock.
    ///
    /// `before` gives the statement atomicity: a failure puts the catalog back
    /// as it was. The clone is taken and restored under the same lock, so no
    /// other session can commit in between. A transaction additionally keeps
    /// the first-write snapshot and the objects it touched for rollback.
    fn with_write<T>(
        &self,
        session: &mut Session,
        statement: impl FnOnce(&mut Catalog, &Session) -> Result<T, EngineError>,
    ) -> Result<T, EngineError> {
        let mut catalog = self.catalog.write().unwrap_or_else(PoisonError::into_inner);
        // Snapshot only the session's database: another worker may be using a
        // different database on the same server, and a failed statement must
        // not replace the whole catalog.
        let before = catalog.database(&session.database).cloned();
        session.capture_before_write(&catalog);
        match statement(&mut catalog, session) {
            Ok(value) => Ok(value),
            Err(error) => {
                if let Some(before) = before {
                    catalog.insert_database(before);
                }
                Err(error)
            }
        }
    }

    /// DML validates replacement rows before publishing them. A database
    /// clone here would pin every table, forcing even a one-row append to
    /// copy its entire target. Keep only the transaction's first-write image.
    fn with_staged_write<T>(
        &self,
        session: &mut Session,
        insert_target: Option<&str>,
        statement: impl FnOnce(&mut Catalog, &Session) -> Result<T, EngineError>,
    ) -> Result<T, EngineError> {
        let mut catalog = self.catalog_mut();
        // A trigger starts a transaction per statement. Pinning a keyed
        // table here would force every append to copy all previous rows.
        if session.transaction_count > 0
            && session.snapshot.is_none()
            && !insert_target.is_some_and(|name| {
                catalog
                    .database(&session.database)
                    .and_then(|db| db.table(name))
                    .is_some_and(|table| table.primary_key.is_some())
            })
        {
            session.capture_before_write(&catalog);
        }
        statement(&mut catalog, session)
    }

    fn database_name(session: &Session) -> String {
        session.database.clone()
    }

    // -----------------------------------------------------------------------
    // SELECT
    // -----------------------------------------------------------------------

    fn execute_query(&self, session: &Session, query: &Query) -> Result<ResultSet, EngineError> {
        self.with_read_database(session, |session, database| {
            Ok(relational::execute(session, database, query)?.into_result_set())
        })
    }

    fn execute_select_into(&self, session: &mut Session, query: &Query) -> Result<(), EngineError> {
        let Some(select) = query.select() else {
            return Err(EngineError::syntax("SELECT INTO is missing its target", 1));
        };
        let Some(target) = select.into.clone() else {
            return Err(EngineError::syntax("SELECT INTO is missing its target", 1));
        };

        // `INTO` is the executor's business: the relational layer only needs
        // the row shape the select produces.
        let mut query = query.clone();
        if let ir::SetExpr::Select(select) = &mut query.body {
            select.into = None;
        }
        let query = &query;

        if is_temp_name(&target) {
            let key = temp_key(&target);
            if session.temp_tables.contains_key(&key) {
                return Err(EngineError::object_already_exists(&target, 1));
            }
            let result = self.execute_query(session, query)?;
            let columns = table_columns_from_result(&result);
            let mut table = Table::new("dbo", resolve_name(&target), columns);
            table.rows = result.rows;
            let affected = table.rows.len();
            session.temp_tables.insert(key, table);
            session.row_count = u64::try_from(affected).unwrap_or(0);
            return Ok(());
        }

        let database_name = Self::database_name(session);
        let affected = self.with_write(session, |catalog, session| {
            let result = {
                let database = catalog
                    .database(&database_name)
                    .ok_or_else(|| EngineError::unknown_database(&database_name, 1))?;
                relational::execute(session, database, query)?.into_result_set()
            };
            let database = catalog
                .database_mut(&database_name)
                .ok_or_else(|| EngineError::unknown_database(&database_name, 1))?;
            if database.table(&target).is_some() {
                return Err(EngineError::object_already_exists(&target, 1));
            }
            let columns = table_columns_from_result(&result);
            let (schema, name) = ddl::split_object_name(&target, 1)?;
            let mut table = Table::new(schema, name, columns);
            table.rows = result.rows;
            let affected = table.rows.len();
            database.insert_table(table);
            Ok(affected)
        })?;
        session.row_count = u64::try_from(affected).unwrap_or(0);
        Ok(())
    }

    // -----------------------------------------------------------------------
    // INSERT
    // -----------------------------------------------------------------------

    fn execute_insert(
        &self,
        session: &mut Session,
        insert: &Insert,
        outcome: &mut BatchOutcome,
    ) -> Result<(), EngineError> {
        // `INSERT … EXEC` takes the first result set the procedure (or the
        // dynamic batch) produces.
        let exec_rows = match &insert.source {
            InsertSource::Exec(exec) => {
                let mut nested = BatchOutcome::default();
                self.execute_exec(session, exec, &mut nested)?;
                Some(nested)
            }
            InsertSource::ExecDynamic(arguments) => {
                let mut nested = BatchOutcome::default();
                self.execute_dynamic(session, arguments, &mut nested)?;
                Some(nested)
            }
            _ => None,
        };
        if let Some(nested) = exec_rows {
            let rows = nested
                .result_sets
                .into_iter()
                .next()
                .map(|result| result.rows)
                .unwrap_or_default();
            let mut expanded = insert.clone();
            expanded.source = InsertSource::Values(
                rows.iter()
                    .map(|row| row.iter().cloned().map(Expr::Literal).collect())
                    .collect(),
            );
            return self.execute_insert(session, &expanded, outcome);
        }
        // `INSERT … SELECT` materialises the query first: the executor already
        // has the row values by the time the insert applies them, so the same
        // coercion and constraint path serves both forms.
        if let InsertSource::Query(query) = &insert.source {
            let result = self.execute_query(session, query)?;
            let mut expanded = insert.clone();
            expanded.source = InsertSource::Values(
                result
                    .rows
                    .iter()
                    .map(|row| row.iter().cloned().map(Expr::Literal).collect())
                    .collect(),
            );
            return self.execute_insert(session, &expanded, outcome);
        }
        if let Some(kind) = ScopedTable::of(&insert.table) {
            // The table leaves the session while the insert runs, so a loop
            // of single-row inserts does not copy it every time.
            let mut table = match session.take_scoped_table(kind, &insert.table) {
                Some(table) => table,
                // A table type declared outside the exported schema has no
                // column list until its first INSERT describes one.
                None if kind == ScopedTable::Variable => table_variable_from_insert(insert)?,
                None => return Err(missing_table(&insert.table, 1)),
            };
            let mutation = {
                let catalog = self.catalog();
                match catalog.database(&session.database) {
                    Some(database) => {
                        let resolver = Resolver {
                            catalog: Some(&catalog),
                            temp: Some(&session.temp_tables),
                            database: &session.database,
                        };
                        self.apply_insert(session, database, &mut table, &resolver, insert)
                    }
                    None => Err(EngineError::unknown_database(&session.database, 1)),
                }
            };
            let mutation = match mutation {
                Ok(mutation) => mutation,
                Err(error) => {
                    session.store_scoped_table(kind, &insert.table, table);
                    return Err(error);
                }
            };
            table.rows.extend(mutation.inserted.iter().cloned());
            table.remember_inserted_keys(&mutation.inserted);
            self.record_last_identity(session, &insert.table, &mutation.inserted);
            session.store_scoped_table(kind, &insert.table, table);
            self.finish_mutation(session, outcome, mutation.affected, mutation.output);
            return Ok(());
        }

        let instead_triggers =
            self.instead_of_triggers(session, &insert.table, TriggerEvent::Insert);
        if !instead_triggers.is_empty() {
            let target_table = self.materialize_target_for_instead_of(session, &insert.table)?;
            let attempted = self.build_instead_of_insert_rows(session, &target_table, insert)?;
            self.fire_triggers_for_table(
                session,
                &target_table.schema,
                &target_table.columns,
                &instead_triggers,
                &attempted,
                &[],
                &std::collections::BTreeSet::new(),
            )?;
            // `OUTPUT INSERTED…` still describes the statement's own rows
            // when an INSTEAD OF trigger performs the write, so the caller
            // (TypeORM captures keys through `OUTPUT … INTO @table`) sees
            // them. The catalog borrow ends before the statement finishes.
            let output = {
                let catalog = self.catalog();
                match catalog.database(&session.database) {
                    Some(database) => self.output_for_insert(
                        session,
                        database,
                        &target_table,
                        &insert.output,
                        &attempted,
                    )?,
                    None => None,
                }
            };
            if let Some(target) = &insert.output_into {
                if let Some(output) = output {
                    self.store_output_into(session, target, output)?;
                }
                self.finish_mutation(session, outcome, attempted.len(), None);
            } else {
                self.finish_mutation(session, outcome, attempted.len(), output);
            }
            return Ok(());
        }

        let triggers = self.after_triggers(session, &insert.table, TriggerEvent::Insert);
        let database_name = Self::database_name(session);
        if session.isolation_level() == 5
            && session.transaction_count > 0
            && session.tx_snapshot.is_none()
        {
            self.capture_tx_snapshot(session);
        }
        let mutation =
            self.with_staged_write(session, Some(&insert.table), |catalog, session| {
                let database = catalog
                    .database_mut(&database_name)
                    .ok_or_else(|| EngineError::unknown_database(&database_name, 1))?;
                if session.isolation_level() == 5 && !database.allow_snapshot_isolation {
                    return Err(EngineError::snapshot_not_allowed(&database_name, 1));
                }
                // Take the table out instead of cloning every row: a loop of
                // single-row inserts is otherwise quadratic. It goes back whatever
                // happens, and only appends after validation and locking.
                let key = database
                    .object_key(&insert.table)
                    .ok_or_else(|| EngineError::invalid_object(&insert.table, 1))?;
                let stored = database
                    .tables
                    .remove(&key)
                    .ok_or_else(|| EngineError::invalid_object(&insert.table, 1))?;
                let mut table = match Arc::try_unwrap(stored) {
                    Ok(table) => table,
                    Err(shared) => (*shared).clone(),
                };
                // A self-referencing FK is validated against the catalog, which
                // must still hold the table; that rare case keeps a copy in place.
                let bare = |name: &str| name.rsplit('.').next().unwrap_or(name).to_owned();
                let self_referenced = table.foreign_keys.iter().any(|fk| {
                    normalize(&bare(&fk.referenced_table)) == normalize(&bare(&table.name))
                }) || Self::values_contain_subquery(&insert.source);
                if self_referenced {
                    database.tables.insert(key.clone(), Arc::new(table.clone()));
                }
                let outcome = table.stage_insert(|table| {
                    let database = catalog
                        .database(&database_name)
                        .ok_or_else(|| EngineError::unknown_database(&database_name, 1))?;
                    let resolver = Resolver {
                        catalog: Some(catalog),
                        temp: Some(&session.temp_tables),
                        database: &session.database,
                    };
                    let mutation =
                        self.apply_insert(session, database, table, &resolver, insert)?;
                    self.lock_write(session, table, &mutation.deleted, &mutation.inserted)?;
                    table.rows.extend(mutation.inserted.iter().cloned());
                    table.remember_inserted_keys(&mutation.inserted);
                    Ok::<_, EngineError>(mutation)
                });
                catalog
                    .database_mut(&database_name)
                    .ok_or_else(|| EngineError::unknown_database(&database_name, 1))?
                    .tables
                    .insert(key, Arc::new(table));
                outcome
            })?;
        session.touch_table(&insert.table);
        self.record_last_identity(session, &insert.table, &mutation.inserted);
        self.record_insert_undo(session, &insert.table, &mutation.inserted);
        // A trigger's RAISERROR aborts the batch but SQL Server keeps the
        // statement that fired it; do not restore the pre-statement snapshot.
        self.fire_triggers(
            session,
            &insert.table,
            &triggers,
            &mutation.inserted,
            &mutation.deleted,
            &std::collections::BTreeSet::new(),
        )?;
        if let Some(target) = &insert.output_into {
            if let Some(output) = mutation.output {
                self.store_output_into(session, target, output)?;
            }
            self.finish_mutation(session, outcome, mutation.affected, None);
        } else {
            self.finish_mutation(session, outcome, mutation.affected, mutation.output);
        }
        Ok(())
    }

    fn values_contain_subquery(source: &InsertSource) -> bool {
        fn expr_has_subquery(expr: &Expr) -> bool {
            match expr {
                Expr::Subquery(_) | Expr::Exists { .. } | Expr::InSubquery { .. } => true,
                Expr::Binary { left, right, .. } => {
                    expr_has_subquery(left) || expr_has_subquery(right)
                }
                Expr::Unary { expr, .. }
                | Expr::IsNull { expr, .. }
                | Expr::Cast { expr, .. }
                | Expr::TryCast { expr, .. }
                | Expr::Collate { expr, .. } => expr_has_subquery(expr),
                Expr::Between {
                    expr, low, high, ..
                } => expr_has_subquery(expr) || expr_has_subquery(low) || expr_has_subquery(high),
                Expr::InList { expr, list, .. } => {
                    expr_has_subquery(expr) || list.iter().any(expr_has_subquery)
                }
                Expr::Like { expr, pattern, .. } => {
                    expr_has_subquery(expr) || expr_has_subquery(pattern)
                }
                Expr::Case {
                    operand,
                    conditions,
                    else_result,
                } => {
                    operand.as_deref().is_some_and(expr_has_subquery)
                        || conditions
                            .iter()
                            .any(|(c, r)| expr_has_subquery(c) || expr_has_subquery(r))
                        || else_result.as_deref().is_some_and(expr_has_subquery)
                }
                Expr::Function { args, .. } => args.iter().any(expr_has_subquery),
                _ => false,
            }
        }
        match source {
            InsertSource::Values(rows) => rows.iter().any(|row| row.iter().any(expr_has_subquery)),
            _ => false,
        }
    }

    /// `OUTPUT … INTO @table`: appends the output rows to the table variable.
    fn store_output_into(
        &self,
        session: &mut Session,
        target: &str,
        output: ResultSet,
    ) -> Result<(), EngineError> {
        let mut table = session
            .table_variable(target)
            .cloned()
            .ok_or_else(|| EngineError::undeclared_table_variable(target, 1))?;
        if table.columns.len() != output.columns.len() {
            return Err(EngineError::new(
                213,
                16,
                1,
                "Column name or number of supplied values does not match table definition.",
                1,
            ));
        }
        for row in output.rows {
            let mut coerced = Vec::with_capacity(row.len());
            for (value, column) in row.into_iter().zip(&table.columns) {
                coerced.push(relational::coerce(value, column.data_type)?);
            }
            table.push_row(coerced);
        }
        session.store_scoped_table(ScopedTable::Variable, target, table);
        Ok(())
    }

    fn apply_insert(
        &self,
        session: &Session,
        database: &Database,
        table: &mut Table,
        resolver: &Resolver<'_>,
        insert: &Insert,
    ) -> Result<Mutation, EngineError> {
        let defaults_only = matches!(&insert.source, InsertSource::DefaultValues);
        let targets = if defaults_only {
            Vec::new()
        } else {
            insert_targets(table, insert)?
        };
        let identity_index = table.identity_column();
        let supplied_rows: &[Vec<Expr>] = match &insert.source {
            InsertSource::Values(rows) => rows,
            InsertSource::Exec(_) | InsertSource::ExecDynamic(_) => &[],
            InsertSource::DefaultValues => &[Vec::new()],
            InsertSource::Query(_) => {
                return Err(EngineError::unsupported("INSERT ... SELECT", 1));
            }
        };
        if supplied_rows.is_empty() {
            return Ok(Mutation {
                rows: Vec::new(),
                affected: 0,
                output: None,
                inserted: Vec::new(),
                deleted: Vec::new(),
                variables: Vec::new(),
            });
        }

        let row_timer = profile::start();
        let mut parent_keys = ParentKeys::new();
        let mut rows = Vec::with_capacity(supplied_rows.len());
        for supplied in supplied_rows {
            if supplied.len() != targets.len() {
                return Err(EngineError::column_count(1));
            }
            let mut row = vec![SqlValue::Null; table.columns.len()];
            let mut provided = vec![false; table.columns.len()];
            for (index, expr) in targets.iter().zip(supplied) {
                if is_default_keyword(expr) {
                    if Some(*index) == identity_index {
                        // SQL Server rejects `DEFAULT` for an identity column;
                        // clients use that error to fall back to IDENTITY_INSERT.
                        return Err(EngineError::identity_insert(
                            &table.columns[*index].name,
                            &table.name,
                            1,
                        ));
                    } else {
                        let value = match &table.columns[*index].default {
                            // A DML statement holds the catalog write lock, so
                            // the default goes through the evaluator that takes
                            // the database rather than locking again.
                            Some(default) => {
                                relational::eval_row(session, database, default, &[], &[], "")?
                            }
                            None => SqlValue::Null,
                        };
                        row[*index] = self.column_value(session, table, *index, value, "INSERT")?;
                    }
                    provided[*index] = true;
                    continue;
                }
                if Some(*index) == identity_index {
                    let allowed = session
                        .identity_insert
                        .as_deref()
                        .is_some_and(|name| normalize(name) == normalize(&table.name));
                    if !allowed {
                        return Err(EngineError::identity_insert(
                            &table.columns[*index].name,
                            &table.name,
                            1,
                        ));
                    }
                    let value = relational::eval_row(session, database, expr, &[], &[], "")?;
                    let coerced = self.column_value(session, table, *index, value, "INSERT")?;
                    if let Ok(generated) = coerced.to_display_string().parse::<i64>() {
                        table.observe_identity(*index, generated);
                    }
                    row[*index] = coerced;
                    provided[*index] = true;
                    continue;
                }
                // `INSERT … SELECT` and `INSERT … EXEC` arrive as literals.
                let value = match expr {
                    Expr::Literal(value) => value.clone(),
                    expr => relational::eval_row(session, database, expr, &[], &[], "")?,
                };
                row[*index] = self.column_value(session, table, *index, value, "INSERT")?;
                provided[*index] = true;
            }
            for index in 0..table.columns.len() {
                if provided[index] {
                    continue;
                }
                if Some(index) == identity_index {
                    let data_type = table.columns[index].data_type;
                    let Some(next) = table.next_identity(index) else {
                        return Err(EngineError::unsupported("identity assignment", 1));
                    };
                    row[index] = self.coerce(SqlValue::BigInt(next), data_type)?;
                    continue;
                }
                let default = table.columns[index].default.clone();
                let value = match default {
                    Some(default) => {
                        relational::eval_row(session, database, &default, &[], &[], "")?
                    }
                    None => SqlValue::Null,
                };
                row[index] = self.column_value(session, table, index, value, "INSERT")?;
            }
            self.check_check_constraints(session, database, table, &row, "INSERT")?;
            self.check_foreign_keys(session, table, &row, resolver, &mut parent_keys, "INSERT")?;
            rows.push(row);
        }

        profile::finish(row_timer, "insert rows and constraints", rows.len());
        let key_timer = profile::start();
        self.check_unique_inserts(table, &rows)?;
        profile::finish(key_timer, "insert unique keys", rows.len());

        let output = self.output_for_insert(session, database, table, &insert.output, &rows)?;
        let affected = rows.len();
        // The caller appends `inserted` to the table; an insert's `rows` is
        // unused.
        Ok(Mutation {
            rows: Vec::new(),
            affected,
            output,
            inserted: rows,
            deleted: Vec::new(),
            variables: Vec::new(),
        })
    }

    // -----------------------------------------------------------------------
    // UPDATE
    // -----------------------------------------------------------------------

    /// `UPDATE … FROM … JOIN …`: the statement joins sources, and every row
    /// whose predicate holds updates the target row the join produced.
    ///
    /// The target is identified by its primary key, which SQL Server also
    /// requires in practice for an unambiguous update.
    fn apply_update_from(
        &self,
        session: &Session,
        database: &Database,
        table: &Table,
        resolver: &Resolver<'_>,
        update: &Update,
    ) -> Result<Mutation, EngineError> {
        // The target is implicitly part of the FROM list in SQL Server, as in
        // `UPDATE t SET … FROM inserted i WHERE t.id = i.id`.
        let mut from = update.from.clone();
        let target_present = from.iter().any(|item| {
            if let TableFactor::Table { name, alias, .. } = &item.relation {
                normalize(name) == normalize(&update.table)
                    || alias
                        .as_deref()
                        .is_some_and(|alias| normalize(alias) == normalize(&update.table))
            } else {
                false
            }
        });
        if !target_present {
            from.insert(
                0,
                ir::TableWithJoins {
                    relation: TableFactor::Table {
                        name: update.table.clone(),
                        alias: None,
                        hints: Vec::new(),
                    },
                    joins: Vec::new(),
                },
            );
        }
        let mut target: Option<(String, String)> = None;
        for item in &from {
            if let TableFactor::Table { name, alias, .. } = &item.relation {
                let qualifier = alias.as_deref().unwrap_or(name.as_str());
                let names_target = normalize(name) == normalize(&update.table)
                    || alias
                        .as_deref()
                        .is_some_and(|alias| normalize(alias) == normalize(&update.table));
                if names_target {
                    target = Some((resolve_name(name).to_owned(), qualifier.to_owned()));
                }
            }
        }
        let Some((target_table, qualifier)) = target else {
            return Err(EngineError::unsupported(
                "UPDATE … FROM whose target is not one of the joined sources",
                1,
            ));
        };
        if normalize(&target_table) != normalize(&table.name) {
            return Err(EngineError::unsupported(
                "UPDATE … FROM that targets a joined table",
                1,
            ));
        }
        let Some(primary_key) = table.primary_key.clone() else {
            return Err(EngineError::unsupported(
                "UPDATE … FROM on a table without a primary key",
                1,
            ));
        };
        let key_indices = primary_key
            .columns
            .iter()
            .map(|column| {
                table
                    .column_index(column)
                    .ok_or_else(|| invalid_column(column))
            })
            .collect::<Result<Vec<_>, _>>()?;

        let relation =
            relational::execute_from_tables_with_ctes(session, database, &from, &update.with)?;
        let limit = self.row_limit(session, update.limit.as_ref())?;
        let mut matched = 0_usize;
        let mut changed = vec![false; table.rows.len()];
        let mut replacements: Vec<Option<Vec<SqlValue>>> = vec![None; table.rows.len()];
        let positions = target_positions(table, &key_indices);
        for row in 0..relation.rows.len() {
            let matches = match &update.selection {
                Some(predicate) => {
                    relational::eval_relation_row(session, database, predicate, &relation, row)?
                        .as_sql_bool()
                        == Some(true)
                }
                None => true,
            };
            if !matches || limit.is_some_and(|limit| matched >= limit) {
                continue;
            }
            matched += 1;
            let mut key = Vec::with_capacity(key_indices.len());
            for column in &primary_key.columns {
                key.push(relational::eval_relation_row(
                    session,
                    database,
                    &Expr::CompoundIdentifier(vec![qualifier.clone(), column.clone()]),
                    &relation,
                    row,
                )?);
            }
            let Some(index) = target_key(key.iter()).and_then(|key| positions.get(&key).copied())
            else {
                continue;
            };
            let mut new_row = replacements[index]
                .clone()
                .unwrap_or_else(|| table.rows[index].clone());
            for assignment in &update.assignments {
                let column = resolve_name(&assignment.target).to_owned();
                let Some(position) = table.column_index(&column) else {
                    return Err(invalid_column(&column));
                };
                let value = if is_default_keyword(&assignment.value) {
                    match &table.columns[position].default {
                        Some(default) => {
                            relational::eval_row(session, database, default, &[], &[], "")?
                        }
                        None => SqlValue::Null,
                    }
                } else {
                    relational::eval_relation_row(
                        session,
                        database,
                        &assignment.value,
                        &relation,
                        row,
                    )?
                };
                new_row[position] = self.column_value(session, table, position, value, "UPDATE")?;
            }
            changed[index] = true;
            replacements[index] = Some(new_row);
        }

        let mut rows = table.rows.clone();
        let mut inserted_rows = Vec::new();
        let mut deleted_rows = Vec::new();
        let mut output_rows = Vec::new();
        let mut affected = 0usize;
        let mut parent_keys = ParentKeys::new();
        for (index, replacement) in replacements.into_iter().enumerate() {
            let Some(new_row) = replacement else {
                continue;
            };
            let old_row = rows[index].clone();
            self.check_check_constraints(session, database, table, &new_row, "UPDATE")?;
            self.check_foreign_keys(
                session,
                table,
                &new_row,
                resolver,
                &mut parent_keys,
                "UPDATE",
            )?;
            if let Some((constraint, child_table, child_column)) =
                self.blocking_reference_for_update(table, &old_row, &new_row, resolver)?
            {
                return Err(EngineError::reference_constraint(
                    "UPDATE",
                    &constraint,
                    &session.database,
                    &child_table,
                    &child_column,
                    1,
                ));
            }
            rows[index] = new_row.clone();
            affected += 1;
            inserted_rows.push(new_row.clone());
            deleted_rows.push(old_row.clone());
            if !update.output.is_empty() {
                output_rows.push(self.output_values(
                    session,
                    database,
                    &update.output,
                    table,
                    Some(&new_row),
                    Some(&old_row),
                )?);
            }
        }
        self.check_unique_updates(table, &rows, &changed)?;
        let output = self.output_from_rows(&update.output, table, output_rows);
        Ok(Mutation {
            rows,
            affected,
            output,
            inserted: inserted_rows,
            deleted: deleted_rows,
            variables: Vec::new(),
        })
    }

    fn execute_update(
        &self,
        session: &mut Session,
        update: &Update,
        outcome: &mut BatchOutcome,
    ) -> Result<(), EngineError> {
        // `UPDATE l … FROM table l`: the statement names an alias in FROM.
        let target = update_target(update);
        if let Some(kind) = ScopedTable::of(&target) {
            let original = session
                .scoped_table(kind, &target)
                .ok_or_else(|| missing_table(&target, 1))?;
            let point = scoped_update_position(session, original, update);
            let candidate = point.map(|i| original.with_rows(vec![original.rows[i].clone()]));
            let table = candidate.as_ref().unwrap_or(original);
            let mutation = {
                let catalog = self.catalog();
                let database = catalog
                    .database(&session.database)
                    .ok_or_else(|| EngineError::unknown_database(&session.database, 1))?;
                let resolver = Resolver {
                    catalog: Some(&catalog),
                    temp: Some(&session.temp_tables),
                    database: &session.database,
                };
                self.apply_update(session, database, table, &resolver, update)?
            };
            if let Some(i) = point {
                let mut original = session
                    .take_scoped_table(kind, &target)
                    .ok_or_else(|| missing_table(&target, 1))?;
                if let Some(row) = mutation.rows.into_iter().next() {
                    original.rows[i] = row;
                }
                session.store_scoped_table(kind, &target, original);
            } else {
                let table = table.with_rows(mutation.rows);
                table.invalidate_unique_keys();
                session.store_scoped_table(kind, &target, table);
            }
            self.finish_mutation(session, outcome, mutation.affected, mutation.output);
            return Ok(());
        }

        let instead_triggers = self.instead_of_triggers(session, &target, TriggerEvent::Update);
        if !instead_triggers.is_empty() {
            let target_table = self.materialize_target_for_instead_of(session, &target)?;
            let (deleted, inserted) =
                self.build_instead_of_update_rows(session, &target_table, update)?;
            let updated_columns: std::collections::BTreeSet<String> = update
                .assignments
                .iter()
                .map(|assignment| normalize(&assignment.target))
                .collect();
            self.fire_triggers_for_table(
                session,
                &target_table.schema,
                &target_table.columns,
                &instead_triggers,
                &inserted,
                &deleted,
                &updated_columns,
            )?;
            self.finish_mutation(session, outcome, inserted.len(), None);
            return Ok(());
        }

        let triggers = self.after_triggers(session, &target, TriggerEvent::Update);
        let has_cascade = self.has_cascade_update_children(session, &target);
        let cascade_rollback =
            has_cascade.then(|| self.catalog().database(&session.database).cloned());
        let database_name = Self::database_name(session);
        if session.isolation_level() == 5
            && session.transaction_count > 0
            && session.tx_snapshot.is_none()
        {
            self.capture_tx_snapshot(session);
        }
        let snapshot_view = self.snapshot_view_for_write(session);
        let mutation = self.with_staged_write(session, None, |catalog, session| {
            let database = catalog
                .database(&database_name)
                .ok_or_else(|| EngineError::unknown_database(&database_name, 1))?;
            if session.isolation_level() == 5 && !database.allow_snapshot_isolation {
                return Err(EngineError::snapshot_not_allowed(&database_name, 1));
            }
            let table = database
                .table(&target)
                .ok_or_else(|| EngineError::invalid_object(&target, 1))?;
            if let Some((_, ref snap_db)) = snapshot_view
                && let Some(snap_table) = snap_db.table(&target)
            {
                let mut snap_catalog = Catalog::new();
                snap_catalog.insert_database(snap_db.clone());
                let snap_resolver = Resolver {
                    catalog: Some(&snap_catalog),
                    temp: Some(&session.temp_tables),
                    database: &session.database,
                };
                let _guard = ReadingSnapshotGuard::enter(session, true);
                if let Ok(snap_mutation) =
                    self.apply_update(session, snap_db, snap_table, &snap_resolver, update)
                {
                    drop(_guard);
                    self.lock_write(session, snap_table, &snap_mutation.deleted, &[])?;
                    self.check_snapshot_write_conflict(
                        session,
                        snap_table,
                        &snap_mutation.deleted,
                    )?;
                }
            }
            let mut mutation = {
                let resolver = Resolver {
                    catalog: Some(catalog),
                    temp: Some(&session.temp_tables),
                    database: &session.database,
                };
                self.apply_update(session, database, table, &resolver, update)?
            };
            self.lock_write(session, table, &mutation.deleted, &mutation.inserted)?;
            self.check_snapshot_write_conflict(session, table, &mutation.deleted)?;
            let table = table.with_rows(std::mem::take(&mut mutation.rows));
            table.invalidate_unique_keys();
            catalog
                .database_mut(&database_name)
                .ok_or_else(|| EngineError::unknown_database(&database_name, 1))?
                .insert_table(table);
            Ok(mutation)
        })?;
        session.touch_table(&target);
        self.record_update_undo(session, &target, &mutation.deleted, &mutation.inserted);
        if has_cascade
            && let Err(error) =
                self.cascade_update_rows(session, &target, &mutation.deleted, &mutation.inserted)
        {
            if let Some(Some(before)) = cascade_rollback {
                self.catalog
                    .write()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert_database(before);
            }
            return Err(error);
        }
        for (variable, value) in &mutation.variables {
            // The IR stores variable names without their sigil.
            session.set_variable(variable.trim_start_matches('@'), value.clone());
        }
        let updated_columns: std::collections::BTreeSet<String> = update
            .assignments
            .iter()
            .map(|assignment| normalize(&assignment.target))
            .collect();
        // A trigger's RAISERROR aborts the batch but SQL Server keeps the
        // statement that fired it; do not restore the pre-statement snapshot.
        self.fire_triggers(
            session,
            &target,
            &triggers,
            &mutation.inserted,
            &mutation.deleted,
            &updated_columns,
        )?;
        self.finish_mutation(session, outcome, mutation.affected, mutation.output);
        Ok(())
    }

    /// Remembers the identity a statement generated in this session.
    fn record_last_identity(&self, session: &mut Session, table: &str, rows: &[Vec<SqlValue>]) {
        let Some(row) = rows.last() else {
            return;
        };
        let catalog = self.catalog();
        let Some(table) = catalog
            .database(&session.database)
            .and_then(|db| db.table(table))
        else {
            return;
        };
        let Some(index) = table.identity_column() else {
            return;
        };
        if let Some(value) = row.get(index).and_then(numeric_to_i64) {
            session.last_identity = value;
        }
    }

    /// Records the rows a statement inserted so a rollback removes them and a
    /// commit applies them to the committed snapshot.
    fn record_insert_undo(&self, session: &mut Session, table: &str, rows: &[Vec<SqlValue>]) {
        let Some(indices) = self.primary_key_indices(session, table) else {
            session
                .touched
                .unkeyed_table(&session.database.clone(), table);
            return;
        };
        let database = session.database.clone();
        for row in rows {
            let key = indices.iter().map(|index| row[*index].clone()).collect();
            session.touched.row(
                &database,
                table,
                crate::catalog::RowUndo {
                    key,
                    before: None,
                    after: Some(row.clone()),
                },
            );
        }
    }

    /// Records the before-image of every deleted row.
    fn record_delete_undo(&self, session: &mut Session, table: &str, rows: &[Vec<SqlValue>]) {
        let Some(indices) = self.primary_key_indices(session, table) else {
            session
                .touched
                .unkeyed_table(&session.database.clone(), table);
            return;
        };
        let database = session.database.clone();
        for row in rows {
            let key = indices.iter().map(|index| row[*index].clone()).collect();
            session.touched.row(
                &database,
                table,
                crate::catalog::RowUndo {
                    key,
                    before: Some(row.clone()),
                    after: None,
                },
            );
        }
    }

    /// Records the old row for every updated row. A changed primary key also
    /// removes the new key on rollback.
    fn record_update_undo(
        &self,
        session: &mut Session,
        table: &str,
        before: &[Vec<SqlValue>],
        after: &[Vec<SqlValue>],
    ) {
        let Some(indices) = self.primary_key_indices(session, table) else {
            session
                .touched
                .unkeyed_table(&session.database.clone(), table);
            return;
        };
        let database = session.database.clone();
        for (old, new) in before.iter().zip(after) {
            let old_key: Vec<SqlValue> = indices.iter().map(|index| old[*index].clone()).collect();
            let new_key: Vec<SqlValue> = indices.iter().map(|index| new[*index].clone()).collect();
            if old_key == new_key {
                session.touched.row(
                    &database,
                    table,
                    crate::catalog::RowUndo {
                        key: old_key,
                        before: Some(old.clone()),
                        after: Some(new.clone()),
                    },
                );
            } else {
                session.touched.row(
                    &database,
                    table,
                    crate::catalog::RowUndo {
                        key: old_key,
                        before: Some(old.clone()),
                        after: None,
                    },
                );
                session.touched.row(
                    &database,
                    table,
                    crate::catalog::RowUndo {
                        key: new_key,
                        before: None,
                        after: Some(new.clone()),
                    },
                );
            }
        }
    }

    fn primary_key_indices(&self, session: &Session, table: &str) -> Option<Vec<usize>> {
        let catalog = self.catalog();
        let table = catalog.database(&session.database)?.table(table)?;
        let primary_key = table.primary_key.as_ref()?;
        primary_key
            .columns
            .iter()
            .map(|column| table.column_index(column))
            .collect()
    }

    /// The lock duration of a write: the transaction's, or the statement's
    /// in autocommit mode.
    fn lock_duration(session: &Session) -> LockDuration {
        if session.transaction_count > 0 {
            LockDuration::Transaction
        } else {
            LockDuration::Statement
        }
    }

    /// Grants `requests` or records them for the wait the statement returns
    /// to with [`EngineError::lock_wait`].
    fn try_locks(&self, session: &Session, requests: &[Request]) -> Result<(), EngineError> {
        self.locks
            .try_acquire(session.id, requests, Self::lock_duration(session))
            .map_err(|blocked| {
                *session.lock_requests.borrow_mut() = blocked;
                EngineError::lock_wait()
            })
    }

    /// Locks a whole table, as a write to a table without a primary key does.
    fn lock_table(&self, session: &Session, table: &Table, mode: Mode) -> Result<(), EngineError> {
        let key = table_lock_key(&session.database, table);
        self.try_locks(session, &[Request::new(Resource::Table(key), mode)])
    }

    /// Locks a table's schema and data exclusively, as DDL and `TRUNCATE` do;
    /// even a `NOLOCK` reader waits for it.
    fn lock_schema(&self, session: &Session, table: &Table) -> Result<(), EngineError> {
        let key = table_lock_key(&session.database, table);
        self.try_locks(
            session,
            &[
                Request::new(Resource::Schema(key.clone()), Mode::Exclusive),
                Request::new(Resource::Table(key), Mode::Exclusive),
            ],
        )
    }

    /// Takes the exclusive row locks a write to `table` needs: every key it
    /// removed, changed or added. A table without a primary key is locked
    /// whole. Inside a transaction the old rows are kept as before-images, so
    /// another session's reader still waits on a row that moved or vanished.
    fn lock_write(
        &self,
        session: &Session,
        table: &Table,
        before: &[Vec<SqlValue>],
        after: &[Vec<SqlValue>],
    ) -> Result<(), EngineError> {
        if before.is_empty() && after.is_empty() {
            return Ok(());
        }
        let key = table_lock_key(&session.database, table);
        let Some(indices) = primary_key_positions(table) else {
            return self.lock_table(session, table, Mode::Exclusive);
        };
        let requests: std::collections::BTreeSet<Request> = before
            .iter()
            .chain(after)
            .map(|row| {
                Request::new(
                    Resource::Row(key.clone(), row_lock_key(row, &indices)),
                    Mode::Exclusive,
                )
            })
            .collect();
        let requests: Vec<Request> = requests.into_iter().collect();
        self.try_locks(session, &requests)?;
        if session.transaction_count > 0 {
            for row in before {
                self.locks
                    .add_ghost(session.id, &key, row_lock_key(row, &indices), row.clone());
            }
        }
        Ok(())
    }

    /// The row count of a `TOP (n)` clause, or `None` when the statement has
    /// no limit.
    fn row_limit(
        &self,
        session: &Session,
        limit: Option<&Expr>,
    ) -> Result<Option<usize>, EngineError> {
        let Some(limit) = limit else {
            return Ok(None);
        };
        let value = self.eval_scoped(session, limit, None)?;
        let count = numeric_to_i64(&value).unwrap_or(0).max(0);
        Ok(Some(usize::try_from(count).unwrap_or(usize::MAX)))
    }

    fn apply_update(
        &self,
        session: &Session,
        database: &Database,
        table: &Table,
        resolver: &Resolver<'_>,
        update: &Update,
    ) -> Result<Mutation, EngineError> {
        if !update.from.is_empty() {
            return self.apply_update_from(session, database, table, resolver, update);
        }
        let limit = self.row_limit(session, update.limit.as_ref())?;
        let (assignments, variables) = split_update_assignments(table, update)?;

        let mut rows = Vec::with_capacity(table.rows.len());
        let mut changed = vec![false; table.rows.len()];
        let mut output_rows = Vec::new();
        let mut inserted_rows = Vec::new();
        let mut deleted_rows = Vec::new();
        let mut assigned_variables = Vec::new();
        let mut affected = 0usize;

        let mut parent_keys = ParentKeys::new();
        for (position, old_row) in table.rows.iter().enumerate() {
            if crate::activity::is_cancelled(session.id) {
                return Err(EngineError::cancelled());
            }
            let old_scope = RowScope {
                columns: &table.columns,
                values: old_row,
                qualifier: &table.name,
                database,
                inserted: None,
                deleted: None,
            };
            let matches = match &update.selection {
                Some(predicate) => self
                    .eval_scoped(session, predicate, Some(&old_scope))?
                    .as_sql_bool()
                    .unwrap_or(false),
                None => true,
            };
            if !matches || limit.is_some_and(|limit| affected >= limit) {
                rows.push(old_row.clone());
                continue;
            }

            let mut new_row = old_row.clone();
            for (index, expr) in &assignments {
                let value = if is_default_keyword(expr) {
                    match &table.columns[*index].default {
                        Some(default) => {
                            relational::eval_row(session, database, default, &[], &[], "")?
                        }
                        None => SqlValue::Null,
                    }
                } else {
                    self.eval_scoped(session, expr, Some(&old_scope))?
                };
                new_row[*index] = self.column_value(session, table, *index, value, "UPDATE")?;
            }
            self.check_check_constraints(session, database, table, &new_row, "UPDATE")?;
            self.check_foreign_keys(
                session,
                table,
                &new_row,
                resolver,
                &mut parent_keys,
                "UPDATE",
            )?;
            if let Some((constraint, child_table, child_column)) =
                self.blocking_reference_for_update(table, old_row, &new_row, resolver)?
            {
                return Err(EngineError::reference_constraint(
                    "UPDATE",
                    &constraint,
                    &session.database,
                    &child_table,
                    &child_column,
                    1,
                ));
            }
            for (variable, column) in &variables {
                if let Some(index) = table.column_index(column) {
                    assigned_variables.push((variable.clone(), new_row[index].clone()));
                }
            }
            changed[position] = true;
            affected += 1;
            inserted_rows.push(new_row.clone());
            deleted_rows.push(old_row.clone());
            if !update.output.is_empty() {
                output_rows.push(self.output_values(
                    session,
                    database,
                    &update.output,
                    table,
                    Some(&new_row),
                    Some(old_row),
                )?);
            }
            rows.push(new_row);
        }

        self.check_unique_updates(table, &rows, &changed)?;
        let output = self.output_from_rows(&update.output, table, output_rows);
        Ok(Mutation {
            rows,
            affected,
            output,
            inserted: inserted_rows,
            deleted: deleted_rows,
            variables: assigned_variables,
        })
    }

    // -----------------------------------------------------------------------
    // DELETE
    // -----------------------------------------------------------------------

    fn execute_delete(
        &self,
        session: &mut Session,
        delete: &Delete,
        outcome: &mut BatchOutcome,
    ) -> Result<(), EngineError> {
        if let Some(kind) = ScopedTable::of(&delete.table) {
            let table = session
                .scoped_table(kind, &delete.table)
                .ok_or_else(|| missing_table(&delete.table, 1))?;
            let mutation = {
                let catalog = self.catalog();
                let database = catalog
                    .database(&session.database)
                    .ok_or_else(|| EngineError::unknown_database(&session.database, 1))?;
                let resolver = Resolver {
                    catalog: Some(&catalog),
                    temp: Some(&session.temp_tables),
                    database: &session.database,
                };
                self.apply_delete(session, database, table, &resolver, delete, false)?
            };
            let table = table.with_rows(mutation.rows);
            table.invalidate_unique_keys();
            session.store_scoped_table(kind, &delete.table, table);
            self.finish_mutation(session, outcome, mutation.affected, mutation.output);
            return Ok(());
        }

        let instead_triggers =
            self.instead_of_triggers(session, &delete.table, TriggerEvent::Delete);
        if !instead_triggers.is_empty() {
            let target_table = self.materialize_target_for_instead_of(session, &delete.table)?;
            let deleted = self.build_instead_of_delete_rows(session, &target_table, delete)?;
            self.fire_triggers_for_table(
                session,
                &target_table.schema,
                &target_table.columns,
                &instead_triggers,
                &[],
                &deleted,
                &std::collections::BTreeSet::new(),
            )?;
            self.finish_mutation(session, outcome, deleted.len(), None);
            return Ok(());
        }

        let triggers = self.after_triggers(session, &delete.table, TriggerEvent::Delete);
        let rollback =
            (!triggers.is_empty()).then(|| self.catalog().database(&session.database).cloned());
        let database_name = Self::database_name(session);
        if session.isolation_level() == 5
            && session.transaction_count > 0
            && session.tx_snapshot.is_none()
        {
            self.capture_tx_snapshot(session);
        }
        let snapshot_view = self.snapshot_view_for_write(session);
        let mutation = self.with_staged_write(session, None, |catalog, session| {
            let database = catalog
                .database(&database_name)
                .ok_or_else(|| EngineError::unknown_database(&database_name, 1))?;
            if session.isolation_level() == 5 && !database.allow_snapshot_isolation {
                return Err(EngineError::snapshot_not_allowed(&database_name, 1));
            }
            let table = database
                .table(&delete.table)
                .ok_or_else(|| EngineError::invalid_object(&delete.table, 1))?;
            if let Some((_, ref snap_db)) = snapshot_view
                && let Some(snap_table) = snap_db.table(&delete.table)
            {
                let mut snap_catalog = Catalog::new();
                snap_catalog.insert_database(snap_db.clone());
                let snap_resolver = Resolver {
                    catalog: Some(&snap_catalog),
                    temp: Some(&session.temp_tables),
                    database: &session.database,
                };
                let _guard = ReadingSnapshotGuard::enter(session, true);
                if let Ok(snap_mutation) =
                    self.apply_delete(session, snap_db, snap_table, &snap_resolver, delete, true)
                {
                    drop(_guard);
                    self.lock_write(session, snap_table, &snap_mutation.deleted, &[])?;
                    self.check_snapshot_write_conflict(
                        session,
                        snap_table,
                        &snap_mutation.deleted,
                    )?;
                }
            }
            let mut mutation = {
                let resolver = Resolver {
                    catalog: Some(catalog),
                    temp: Some(&session.temp_tables),
                    database: &session.database,
                };
                self.apply_delete(
                    session,
                    database,
                    table,
                    &resolver,
                    delete,
                    !triggers.is_empty(),
                )?
            };
            self.lock_write(session, table, &mutation.deleted, &mutation.inserted)?;
            self.check_snapshot_write_conflict(session, table, &mutation.deleted)?;
            let table = table.with_rows(std::mem::take(&mut mutation.rows));
            table.invalidate_unique_keys();
            catalog
                .database_mut(&database_name)
                .ok_or_else(|| EngineError::unknown_database(&database_name, 1))?
                .insert_table(table);
            Ok(mutation)
        })?;
        session.touch_table(&delete.table);
        self.record_delete_undo(session, &delete.table, &mutation.deleted);
        for (table, rows) in self.cascade_delete_rows(session, &delete.table, &mutation.deleted)? {
            session.touch_table(&table);
            self.record_delete_undo(session, &table, &rows);
        }
        // A trigger's RAISERROR aborts the batch but keeps the statement that
        // fired it, so the trigger error is returned without a restore.
        self.fire_triggers(
            session,
            &delete.table,
            &triggers,
            &mutation.inserted,
            &mutation.deleted,
            &std::collections::BTreeSet::new(),
        )?;
        // An AFTER DELETE trigger may remove the child rows the reference
        // check would otherwise reject, as SQL Server's do, so the check runs
        // again once the triggers have finished.
        let verified = if triggers.is_empty() {
            Ok(())
        } else {
            self.verify_deleted_references(session, &delete.table, &mutation.deleted)
        };
        if let Err(error) = verified {
            if let Some(Some(before)) = rollback {
                self.catalog
                    .write()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert_database(before);
            }
            return Err(error);
        }
        self.finish_mutation(session, outcome, mutation.affected, mutation.output);
        Ok(())
    }

    // -----------------------------------------------------------------------
    // MERGE
    // -----------------------------------------------------------------------

    fn execute_merge(
        &self,
        session: &mut Session,
        merge: &Merge,
        outcome: &mut BatchOutcome,
    ) -> Result<(), EngineError> {
        if let Some(kind) = ScopedTable::of(&merge.target) {
            let mut table = session
                .scoped_table(kind, &merge.target)
                .cloned()
                .ok_or_else(|| missing_table(&merge.target, 1))?;
            let result = self.with_read_database(session, |session, database| {
                let catalog = self.catalog();
                let resolver = Resolver {
                    catalog: Some(&catalog),
                    temp: Some(&session.temp_tables),
                    database: &session.database,
                };
                self.apply_merge(session, database, &mut table, &resolver, merge, false)
            })?;
            table.rows.clone_from(&result.rows);
            table.invalidate_unique_keys();
            self.record_last_identity(session, &merge.target, &result.inserted);
            session.store_scoped_table(kind, &merge.target, table);
            if let Some(target) = &merge.output_into {
                if let Some(output) = result.output {
                    self.store_merge_output_into(
                        session,
                        target,
                        &merge.output_into_columns,
                        output,
                    )?;
                }
                self.finish_mutation(session, outcome, result.affected, None);
            } else {
                self.finish_mutation(session, outcome, result.affected, result.output);
            }
            return Ok(());
        }

        // The three actions would each need their own INSTEAD OF dispatch and
        // a shared inserted/deleted view; until that exists, refuse the target
        // instead of running the base DML behind the trigger's back.
        for event in [
            TriggerEvent::Insert,
            TriggerEvent::Update,
            TriggerEvent::Delete,
        ] {
            if !self
                .instead_of_triggers(session, &merge.target, event)
                .is_empty()
            {
                return Err(EngineError::unsupported(
                    "MERGE on a target with an INSTEAD OF trigger",
                    1,
                ));
            }
        }

        let insert_triggers = self.after_triggers(session, &merge.target, TriggerEvent::Insert);
        let update_triggers = self.after_triggers(session, &merge.target, TriggerEvent::Update);
        let delete_triggers = self.after_triggers(session, &merge.target, TriggerEvent::Delete);
        let has_cascade_update = self.has_cascade_update_children(session, &merge.target);
        let rollback = (!delete_triggers.is_empty() || has_cascade_update)
            .then(|| self.catalog().database(&session.database).cloned());
        let database_name = Self::database_name(session);
        if session.isolation_level() == 5
            && session.transaction_count > 0
            && session.tx_snapshot.is_none()
        {
            self.capture_tx_snapshot(session);
        }
        let snapshot_view = self.snapshot_view_for_write(session);
        let result = self.with_write(session, |catalog, session| {
            let database = catalog
                .database(&database_name)
                .ok_or_else(|| EngineError::unknown_database(&database_name, 1))?;
            if session.isolation_level() == 5 && !database.allow_snapshot_isolation {
                return Err(EngineError::snapshot_not_allowed(&database_name, 1));
            }
            let mut table = database
                .table(&merge.target)
                .cloned()
                .ok_or_else(|| EngineError::invalid_object(&merge.target, 1))?;
            if let Some((_, ref snap_db)) = snapshot_view
                && let Some(mut snap_table) = snap_db.table(&merge.target).cloned()
            {
                let mut snap_catalog = Catalog::new();
                snap_catalog.insert_database(snap_db.clone());
                let snap_resolver = Resolver {
                    catalog: Some(&snap_catalog),
                    temp: Some(&session.temp_tables),
                    database: &session.database,
                };
                let _guard = ReadingSnapshotGuard::enter(session, true);
                if let Ok(snap_res) = self.apply_merge(
                    session,
                    snap_db,
                    &mut snap_table,
                    &snap_resolver,
                    merge,
                    true,
                ) {
                    drop(_guard);
                    let mut snap_modified = snap_res.deleted;
                    snap_modified.extend(snap_res.updated_before);
                    self.lock_write(session, &snap_table, &snap_modified, &[])?;
                    self.check_snapshot_write_conflict(session, &snap_table, &snap_modified)?;
                }
            }
            let result = {
                let resolver = Resolver {
                    catalog: Some(catalog),
                    temp: Some(&session.temp_tables),
                    database: &session.database,
                };
                self.apply_merge(
                    session,
                    database,
                    &mut table,
                    &resolver,
                    merge,
                    !delete_triggers.is_empty(),
                )?
            };
            let mut before_rows = result.deleted.clone();
            before_rows.extend(result.updated_before.iter().cloned());
            let mut after_rows = result.inserted.clone();
            after_rows.extend(result.updated_after.iter().cloned());
            self.lock_write(session, &table, &before_rows, &after_rows)?;
            self.check_snapshot_write_conflict(session, &table, &before_rows)?;
            table.rows.clone_from(&result.rows);
            table.invalidate_unique_keys();
            catalog
                .database_mut(&database_name)
                .ok_or_else(|| EngineError::unknown_database(&database_name, 1))?
                .insert_table(table);
            Ok(result)
        })?;

        session.touch_table(&merge.target);
        if !result.deleted.is_empty() {
            self.record_delete_undo(session, &merge.target, &result.deleted);
            for (table, rows) in
                self.cascade_delete_rows(session, &merge.target, &result.deleted)?
            {
                session.touch_table(&table);
                self.record_delete_undo(session, &table, &rows);
            }
        }
        if !result.updated_before.is_empty() {
            self.record_update_undo(
                session,
                &merge.target,
                &result.updated_before,
                &result.updated_after,
            );
        }
        if has_cascade_update
            && let Err(error) = self.cascade_update_rows(
                session,
                &merge.target,
                &result.updated_before,
                &result.updated_after,
            )
        {
            if let Some(Some(before)) = &rollback {
                self.catalog
                    .write()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert_database(before.clone());
            }
            return Err(error);
        }
        if !result.inserted.is_empty() {
            self.record_last_identity(session, &merge.target, &result.inserted);
            self.record_insert_undo(session, &merge.target, &result.inserted);
        }

        if !result.inserted.is_empty() && !insert_triggers.is_empty() {
            self.fire_triggers(
                session,
                &merge.target,
                &insert_triggers,
                &result.inserted,
                &[],
                &std::collections::BTreeSet::new(),
            )?;
        }
        if !result.updated_after.is_empty() && !update_triggers.is_empty() {
            self.fire_triggers(
                session,
                &merge.target,
                &update_triggers,
                &result.updated_after,
                &result.updated_before,
                &result.updated_columns,
            )?;
        }
        if !result.deleted.is_empty() && !delete_triggers.is_empty() {
            self.fire_triggers(
                session,
                &merge.target,
                &delete_triggers,
                &[],
                &result.deleted,
                &std::collections::BTreeSet::new(),
            )?;
            if let Err(error) =
                self.verify_deleted_references(session, &merge.target, &result.deleted)
            {
                if let Some(Some(before)) = rollback {
                    self.catalog
                        .write()
                        .unwrap_or_else(PoisonError::into_inner)
                        .insert_database(before);
                }
                return Err(error);
            }
        }

        if let Some(target) = &merge.output_into {
            if let Some(output) = result.output {
                self.store_merge_output_into(session, target, &merge.output_into_columns, output)?;
            }
            self.finish_mutation(session, outcome, result.affected, None);
        } else {
            self.finish_mutation(session, outcome, result.affected, result.output);
        }
        Ok(())
    }

    fn apply_merge(
        &self,
        session: &Session,
        database: &Database,
        table: &mut Table,
        resolver: &Resolver<'_>,
        merge: &Merge,
        defer_delete_references: bool,
    ) -> Result<MergeMutation, EngineError> {
        let source = relational::execute_from_tables_with_ctes(
            session,
            database,
            std::slice::from_ref(&merge.source),
            &merge.with,
        )?;
        let target_qualifier = merge
            .target_alias
            .as_deref()
            .unwrap_or_else(|| resolve_name(&merge.target))
            .to_owned();

        let mut combined_fields = Vec::with_capacity(table.columns.len() + source.fields.len());
        for column in &table.columns {
            combined_fields.push(relational::Field {
                name: column.name.clone(),
                qualifier: Some(target_qualifier.clone()),
                data_type: column.data_type,
            });
        }
        combined_fields.extend(source.fields.iter().cloned());
        let mut combined_rel = relational::Relation::from_fields(combined_fields, vec![Vec::new()]);
        let eval_combined = |rel: &mut relational::Relation,
                             expr: &Expr,
                             row: &[SqlValue]|
         -> Result<SqlValue, EngineError> {
            rel.rows[0].clear();
            rel.rows[0].extend_from_slice(row);
            relational::eval_relation_row(session, database, expr, rel, 0)
        };

        let limit = match &merge.limit {
            Some(expr) => {
                let value = relational::eval_row(session, database, expr, &[], &[], "")?;
                let count = int_of(&value).unwrap_or(0);
                if count < 0 {
                    return Err(EngineError::new(
                        1060,
                        15,
                        1,
                        "The number of rows provided for a TOP or FETCH clauses row count \
                         parameter must be an integer.",
                        1,
                    ));
                }
                Some(usize::try_from(count).unwrap_or(0))
            }
            None => None,
        };

        enum PlannedTarget<'a> {
            Update {
                assignments: &'a [ir::Assignment],
                combined_row: Vec<SqlValue>,
                source_idx: Option<usize>,
            },
            Delete {
                source_idx: Option<usize>,
            },
        }
        struct PlannedInsert<'a> {
            columns: &'a [String],
            values: Option<&'a [Expr]>,
            combined_row: Vec<SqlValue>,
            source_idx: usize,
        }

        let null_target = vec![SqlValue::Null; table.columns.len()];
        let null_source = vec![SqlValue::Null; source.fields.len()];
        let mut target_matched = vec![false; table.rows.len()];
        let mut source_matched = vec![false; source.rows.len()];
        let mut target_actions: Vec<Option<PlannedTarget<'_>>> =
            (0..table.rows.len()).map(|_| None).collect();
        let mut planned_inserts: Vec<PlannedInsert<'_>> = Vec::new();
        let mut total_actions = 0_usize;

        // Keep source-major, then target order, including duplicate matches.
        let index = MergeIndex::build(&merge.on, &combined_rel, table, &source);
        for (s_idx, s_row) in source.rows.iter().enumerate() {
            let candidates: Box<dyn Iterator<Item = usize> + '_> = match &index {
                Some(index) => Box::new(index.candidates(s_row).iter().copied()),
                None => Box::new(0..table.rows.len()),
            };
            for t_idx in candidates {
                let t_row = &table.rows[t_idx];
                let mut combined = Vec::with_capacity(t_row.len() + s_row.len());
                combined.extend_from_slice(t_row);
                combined.extend_from_slice(s_row);
                let matched = eval_combined(&mut combined_rel, &merge.on, &combined)?
                    .as_sql_bool()
                    .unwrap_or(false);
                if !matched {
                    continue;
                }
                target_matched[t_idx] = true;
                source_matched[s_idx] = true;
                for clause in &merge.clauses {
                    if clause.kind != MergeClauseKind::Matched {
                        continue;
                    }
                    let pred_ok = match &clause.predicate {
                        Some(pred) => eval_combined(&mut combined_rel, pred, &combined)?
                            .as_sql_bool()
                            .unwrap_or(false),
                        None => true,
                    };
                    if !pred_ok {
                        continue;
                    }
                    // SQL Server Msg 8672: a single target row cannot be updated or
                    // deleted more than once by MERGE.
                    if target_actions[t_idx].is_some() {
                        return Err(EngineError::merge_duplicate_match(1));
                    }
                    if limit.is_some_and(|cap| total_actions >= cap) {
                        break;
                    }
                    let planned = match &clause.action {
                        MergeAction::Update(assignments) => PlannedTarget::Update {
                            assignments,
                            combined_row: combined.clone(),
                            source_idx: Some(s_idx),
                        },
                        MergeAction::Delete => PlannedTarget::Delete {
                            source_idx: Some(s_idx),
                        },
                        MergeAction::Insert { .. } => {
                            return Err(EngineError::syntax_near("INSERT", 1));
                        }
                    };
                    target_actions[t_idx] = Some(planned);
                    total_actions += 1;
                    break;
                }
            }
        }

        // Pass 2: WHEN NOT MATCHED [BY TARGET] (unmatched source rows).
        for (s_idx, s_row) in source.rows.iter().enumerate() {
            if source_matched[s_idx] {
                continue;
            }
            if limit.is_some_and(|cap| total_actions >= cap) {
                break;
            }
            let mut combined = Vec::with_capacity(null_target.len() + s_row.len());
            combined.extend_from_slice(&null_target);
            combined.extend_from_slice(s_row);
            for clause in &merge.clauses {
                if clause.kind != MergeClauseKind::NotMatchedByTarget {
                    continue;
                }
                let pred_ok = match &clause.predicate {
                    Some(pred) => eval_combined(&mut combined_rel, pred, &combined)?
                        .as_sql_bool()
                        .unwrap_or(false),
                    None => true,
                };
                if !pred_ok {
                    continue;
                }
                if let MergeAction::Insert { columns, values } = &clause.action {
                    planned_inserts.push(PlannedInsert {
                        columns,
                        values: values.as_deref(),
                        combined_row: combined,
                        source_idx: s_idx,
                    });
                    total_actions += 1;
                }
                break;
            }
        }

        // Pass 3: WHEN NOT MATCHED BY SOURCE (unmatched target rows).
        for (t_idx, t_row) in table.rows.iter().enumerate() {
            if target_matched[t_idx] {
                continue;
            }
            if limit.is_some_and(|cap| total_actions >= cap) {
                break;
            }
            let mut combined = Vec::with_capacity(t_row.len() + null_source.len());
            combined.extend_from_slice(t_row);
            combined.extend_from_slice(&null_source);
            for clause in &merge.clauses {
                if clause.kind != MergeClauseKind::NotMatchedBySource {
                    continue;
                }
                let pred_ok = match &clause.predicate {
                    Some(pred) => eval_combined(&mut combined_rel, pred, &combined)?
                        .as_sql_bool()
                        .unwrap_or(false),
                    None => true,
                };
                if !pred_ok {
                    continue;
                }
                let planned = match &clause.action {
                    MergeAction::Update(assignments) => PlannedTarget::Update {
                        assignments,
                        combined_row: combined,
                        source_idx: None,
                    },
                    MergeAction::Delete => PlannedTarget::Delete { source_idx: None },
                    MergeAction::Insert { .. } => {
                        return Err(EngineError::syntax_near("INSERT", 1));
                    }
                };
                target_actions[t_idx] = Some(planned);
                total_actions += 1;
                break;
            }
        }

        // Pass 4: Materialize updated, deleted, and inserted rows.
        let identity_index = table.identity_column();
        let mut new_rows = Vec::with_capacity(table.rows.len() + planned_inserts.len());
        let mut changed_flags = Vec::with_capacity(table.rows.len() + planned_inserts.len());
        let mut updated_before = Vec::new();
        let mut updated_after = Vec::new();
        let mut deleted = Vec::new();
        let mut inserted = Vec::new();
        let mut updated_columns = std::collections::BTreeSet::new();
        let mut output_entries: Vec<MergeOutputEntry> = Vec::new();

        for (t_idx, action) in target_actions.into_iter().enumerate() {
            let old_row = &table.rows[t_idx];
            match action {
                None => {
                    new_rows.push(old_row.clone());
                    changed_flags.push(false);
                }
                Some(PlannedTarget::Delete { source_idx }) => {
                    if !defer_delete_references
                        && let Some((constraint, child_table, child_column)) =
                            self.blocking_reference(table, old_row, resolver)?
                    {
                        return Err(EngineError::reference_constraint(
                            "MERGE",
                            &constraint,
                            &session.database,
                            &child_table,
                            &child_column,
                            1,
                        ));
                    }
                    deleted.push(old_row.clone());
                    output_entries.push(MergeOutputEntry {
                        action: "DELETE",
                        inserted: None,
                        deleted: Some(old_row.clone()),
                        source_idx,
                    });
                }
                Some(PlannedTarget::Update {
                    assignments,
                    combined_row,
                    source_idx,
                }) => {
                    let mut new_row = old_row.clone();
                    for assignment in assignments {
                        let col_idx = table
                            .column_index(&assignment.target)
                            .ok_or_else(|| invalid_column(&assignment.target))?;
                        if Some(col_idx) == identity_index {
                            return Err(EngineError::identity_update(
                                &table.columns[col_idx].name,
                                1,
                            ));
                        }
                        let raw_val = if is_default_keyword(&assignment.value) {
                            match &table.columns[col_idx].default {
                                Some(default) => {
                                    relational::eval_row(session, database, default, &[], &[], "")?
                                }
                                None => SqlValue::Null,
                            }
                        } else {
                            eval_combined(&mut combined_rel, &assignment.value, &combined_row)?
                        };
                        new_row[col_idx] =
                            self.column_value(session, table, col_idx, raw_val, "UPDATE")?;
                        updated_columns.insert(normalize(&assignment.target));
                    }
                    // A MERGE UPDATE rekeys its target exactly like a plain
                    // UPDATE, so a NO ACTION child must block it before any
                    // row is written.
                    if let Some((constraint, child_table, child_column)) =
                        self.blocking_reference_for_update(table, old_row, &new_row, resolver)?
                    {
                        return Err(EngineError::reference_constraint(
                            "MERGE",
                            &constraint,
                            &session.database,
                            &child_table,
                            &child_column,
                            1,
                        ));
                    }
                    updated_before.push(old_row.clone());
                    updated_after.push(new_row.clone());
                    output_entries.push(MergeOutputEntry {
                        action: "UPDATE",
                        inserted: Some(new_row.clone()),
                        deleted: Some(old_row.clone()),
                        source_idx,
                    });
                    new_rows.push(new_row);
                    changed_flags.push(true);
                }
            }
        }

        for plan in planned_inserts {
            let defaults_only = plan.values.is_none();
            let targets: Vec<usize> = if defaults_only {
                Vec::new()
            } else if plan.columns.is_empty() {
                (0..table.columns.len())
                    .filter(|index| Some(*index) != identity_index)
                    .collect()
            } else {
                plan.columns
                    .iter()
                    .map(|name| table.column_index(name).ok_or_else(|| invalid_column(name)))
                    .collect::<Result<Vec<_>, _>>()?
            };
            let supplied = plan.values.unwrap_or(&[]);
            if !defaults_only && supplied.len() != targets.len() {
                return Err(EngineError::column_count(1));
            }
            let mut row = vec![SqlValue::Null; table.columns.len()];
            let mut provided = vec![false; table.columns.len()];
            for (index, expr) in targets.iter().zip(supplied) {
                if is_default_keyword(expr) {
                    if Some(*index) == identity_index {
                        return Err(EngineError::identity_insert(
                            &table.columns[*index].name,
                            &table.name,
                            1,
                        ));
                    }
                    let value = match &table.columns[*index].default {
                        Some(default) => {
                            relational::eval_row(session, database, default, &[], &[], "")?
                        }
                        None => SqlValue::Null,
                    };
                    row[*index] = self.column_value(session, table, *index, value, "INSERT")?;
                    provided[*index] = true;
                    continue;
                }
                if Some(*index) == identity_index {
                    let allowed = session
                        .identity_insert
                        .as_deref()
                        .is_some_and(|name| normalize(name) == normalize(&table.name));
                    if !allowed {
                        return Err(EngineError::identity_insert(
                            &table.columns[*index].name,
                            &table.name,
                            1,
                        ));
                    }
                    let value = eval_combined(&mut combined_rel, expr, &plan.combined_row)?;
                    let coerced = self.column_value(session, table, *index, value, "INSERT")?;
                    if let Ok(generated) = coerced.to_display_string().parse::<i64>() {
                        table.observe_identity(*index, generated);
                    }
                    row[*index] = coerced;
                    provided[*index] = true;
                    continue;
                }
                let value = eval_combined(&mut combined_rel, expr, &plan.combined_row)?;
                row[*index] = self.column_value(session, table, *index, value, "INSERT")?;
                provided[*index] = true;
            }
            for index in 0..table.columns.len() {
                if provided[index] {
                    continue;
                }
                if Some(index) == identity_index {
                    if let Some(generated) = table.next_identity(index) {
                        row[index] = self
                            .coerce(SqlValue::BigInt(generated), table.columns[index].data_type)?;
                    }
                } else if let Some(default) = table.columns[index].default.clone() {
                    let value = relational::eval_row(session, database, &default, &[], &[], "")?;
                    row[index] = self.column_value(session, table, index, value, "INSERT")?;
                } else if !table.columns[index].nullable {
                    return Err(EngineError::null_violation(
                        &table.columns[index].name,
                        &table.name,
                        "INSERT",
                        1,
                    ));
                }
            }
            inserted.push(row.clone());
            output_entries.push(MergeOutputEntry {
                action: "INSERT",
                inserted: Some(row.clone()),
                deleted: None,
                source_idx: Some(plan.source_idx),
            });
            new_rows.push(row);
            changed_flags.push(true);
        }

        // MERGE is INSERT/UPDATE/DELETE underneath, so the CHECK constraints
        // see the same rows those statements would produce.
        for row in &updated_after {
            self.check_check_constraints(session, database, table, row, "UPDATE")?;
        }
        for row in &inserted {
            self.check_check_constraints(session, database, table, row, "INSERT")?;
        }

        // Validate PK, UNIQUE constraints, and unique indexes on the resulting table.
        self.check_unique_updates(table, &new_rows, &changed_flags)?;

        // Validate foreign keys for updated and inserted rows.
        let mut parent_keys = ParentKeys::new();
        for row in updated_after.iter().chain(inserted.iter()) {
            self.check_foreign_keys(session, table, row, resolver, &mut parent_keys, "MERGE")?;
        }

        // Build OUTPUT result set if requested.
        let output = if merge.output.is_empty() {
            None
        } else {
            Some(self.build_merge_output(
                session,
                database,
                table,
                &source,
                &merge.output,
                &output_entries,
            )?)
        };

        let affected = deleted.len() + updated_after.len() + inserted.len();
        Ok(MergeMutation {
            rows: new_rows,
            affected,
            output,
            inserted,
            updated_before,
            updated_after,
            deleted,
            updated_columns,
        })
    }

    fn build_merge_output(
        &self,
        session: &Session,
        database: &Database,
        table: &Table,
        source: &relational::Relation,
        items: &[SelectItem],
        entries: &[MergeOutputEntry],
    ) -> Result<ResultSet, EngineError> {
        let mut fields = Vec::with_capacity(1 + table.columns.len() * 2 + source.fields.len());
        fields.push(relational::Field {
            name: "$action".to_owned(),
            qualifier: None,
            data_type: SqlType::NVarChar { length: 10 },
        });
        for column in &table.columns {
            fields.push(relational::Field {
                name: column.name.clone(),
                qualifier: Some("inserted".to_owned()),
                data_type: column.data_type,
            });
        }
        for column in &table.columns {
            fields.push(relational::Field {
                name: column.name.clone(),
                qualifier: Some("deleted".to_owned()),
                data_type: column.data_type,
            });
        }
        fields.extend(source.fields.iter().cloned());
        let mut output_rel = relational::Relation::from_fields(fields, vec![Vec::new()]);

        let mut columns = Vec::new();
        for item in items {
            match &item.expr {
                Expr::Star => {
                    columns.extend(table.columns.iter().map(TableColumn::result_column));
                }
                Expr::QualifiedWildcard(qualifier) => {
                    let lower = qualifier.to_ascii_lowercase();
                    if lower == "inserted" || lower == "deleted" {
                        columns.extend(table.columns.iter().map(TableColumn::result_column));
                    } else {
                        let matched: Vec<_> = source
                            .fields
                            .iter()
                            .filter(|f| {
                                f.qualifier
                                    .as_deref()
                                    .is_some_and(|q| q.eq_ignore_ascii_case(qualifier))
                            })
                            .map(|f| Column::new(f.name.clone(), f.data_type, true))
                            .collect();
                        if matched.is_empty() {
                            return Err(EngineError::new(
                                4104,
                                16,
                                1,
                                format!(
                                    "The multi-part identifier \"{qualifier}.*\" could not be bound."
                                ),
                                1,
                            ));
                        }
                        columns.extend(matched);
                    }
                }
                expr => {
                    let name = item.alias.clone().unwrap_or_else(|| output_name(expr));
                    let data_type = if matches!(expr, Expr::Identifier(id) if id.eq_ignore_ascii_case("$action"))
                    {
                        SqlType::NVarChar { length: 10 }
                    } else if let Expr::CompoundIdentifier(parts) = expr
                        && parts.len() == 2
                        && (parts[0].eq_ignore_ascii_case("inserted")
                            || parts[0].eq_ignore_ascii_case("deleted"))
                        && let Some(col) =
                            table.column_index(&parts[1]).and_then(|i| table.column(i))
                    {
                        col.data_type
                    } else {
                        SqlType::NVarChar { length: 4000 }
                    };
                    columns.push(Column::new(name, data_type, true));
                }
            }
        }

        let null_target = vec![SqlValue::Null; table.columns.len()];
        let null_source = vec![SqlValue::Null; source.fields.len()];
        let mut result = ResultSet::new(columns);
        for entry in entries {
            let ins_slice = entry.inserted.as_deref().unwrap_or(&null_target);
            let del_slice = entry.deleted.as_deref().unwrap_or(&null_target);
            let src_slice = entry
                .source_idx
                .and_then(|idx| source.rows.get(idx))
                .map(Vec::as_slice)
                .unwrap_or(&null_source);
            let mut full_row = Vec::with_capacity(output_rel.fields.len());
            full_row.push(SqlValue::String(entry.action.to_owned()));
            full_row.extend_from_slice(ins_slice);
            full_row.extend_from_slice(del_slice);
            full_row.extend_from_slice(src_slice);

            let mut out_row = Vec::new();
            for item in items {
                match &item.expr {
                    Expr::Star => {
                        let primary = entry
                            .inserted
                            .as_deref()
                            .or(entry.deleted.as_deref())
                            .unwrap_or(&null_target);
                        out_row.extend_from_slice(primary);
                    }
                    Expr::QualifiedWildcard(qualifier) => {
                        let lower = qualifier.to_ascii_lowercase();
                        if lower == "inserted" {
                            out_row.extend_from_slice(ins_slice);
                        } else if lower == "deleted" {
                            out_row.extend_from_slice(del_slice);
                        } else {
                            for (idx, field) in source.fields.iter().enumerate() {
                                if field
                                    .qualifier
                                    .as_deref()
                                    .is_some_and(|q| q.eq_ignore_ascii_case(qualifier))
                                {
                                    out_row.push(src_slice[idx].clone());
                                }
                            }
                        }
                    }
                    expr => {
                        output_rel.rows[0].clear();
                        output_rel.rows[0].extend_from_slice(&full_row);
                        let val =
                            relational::eval_relation_row(session, database, expr, &output_rel, 0)?;
                        out_row.push(val);
                    }
                }
            }
            result.push_row(out_row);
        }
        Ok(result)
    }

    fn store_merge_output_into(
        &self,
        session: &mut Session,
        target: &str,
        target_columns: &[String],
        output: ResultSet,
    ) -> Result<(), EngineError> {
        if let Some(kind) = ScopedTable::of(target) {
            let mut table = session
                .scoped_table(kind, target)
                .cloned()
                .ok_or_else(|| missing_table(target, 1))?;
            let indices: Vec<usize> = if target_columns.is_empty() {
                (0..table.columns.len()).collect()
            } else {
                target_columns
                    .iter()
                    .map(|c| table.column_index(c).ok_or_else(|| invalid_column(c)))
                    .collect::<Result<Vec<_>, _>>()?
            };
            if indices.len() != output.columns.len() {
                return Err(EngineError::column_count(1));
            }
            for out_row in output.rows {
                let mut row = vec![SqlValue::Null; table.columns.len()];
                for (val, &col_idx) in out_row.into_iter().zip(&indices) {
                    row[col_idx] = relational::coerce(val, table.columns[col_idx].data_type)?;
                }
                table.push_row(row);
            }
            session.store_scoped_table(kind, target, table);
            return Ok(());
        }

        // A real table would need the whole INSERT constraint path and the
        // same statement transaction as the MERGE; until that exists, refuse
        // it instead of appending unvalidated rows after the target changed.
        let _ = target_columns;
        Err(EngineError::unsupported(
            "MERGE … OUTPUT INTO a table (use a table variable)",
            1,
        ))
    }

    /// `DELETE [alias] FROM <sources>`: the source relation decides which
    /// target rows go; they are matched by primary key, like `UPDATE … FROM`.
    fn apply_delete_from(
        &self,
        session: &Session,
        database: &Database,
        table: &Table,
        resolver: &Resolver<'_>,
        delete: &Delete,
        defer_references: bool,
    ) -> Result<Mutation, EngineError> {
        let relation = relational::execute_from_tables_with_ctes(
            session,
            database,
            &delete.from,
            &delete.with,
        )?;
        // A table without a primary key is matched by every column, which is
        // how the desktop removes rows from its keyless work tables.
        let key_columns: Vec<String> = table
            .primary_key
            .as_ref()
            .map(|key| key.columns.clone())
            .unwrap_or_else(|| {
                table
                    .columns
                    .iter()
                    .map(|column| column.name.clone())
                    .collect()
            });
        let key_indices = key_columns
            .iter()
            .map(|column| {
                table
                    .column_index(column)
                    .ok_or_else(|| invalid_column(column))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let qualifier = delete.qualifier.as_deref().unwrap_or(&table.name);
        let mut keys = HashSet::new();
        for row in 0..relation.rows.len() {
            if crate::activity::is_cancelled(session.id) {
                return Err(EngineError::cancelled());
            }
            let matches = match &delete.selection {
                Some(predicate) => {
                    relational::eval_relation_row(session, database, predicate, &relation, row)?
                        .as_sql_bool()
                        == Some(true)
                }
                None => true,
            };
            if !matches {
                continue;
            }
            let mut key = Vec::with_capacity(key_indices.len());
            for column in &key_columns {
                key.push(relational::eval_relation_row(
                    session,
                    database,
                    &Expr::CompoundIdentifier(vec![qualifier.to_owned(), column.clone()]),
                    &relation,
                    row,
                )?);
            }
            if let Some(key) = target_key(key.iter()) {
                keys.insert(key);
            }
        }

        let limit = self.row_limit(session, delete.limit.as_ref())?;
        let mut rows = Vec::with_capacity(table.rows.len());
        let mut output_rows = Vec::new();
        let mut deleted_rows = Vec::new();
        let mut affected = 0usize;
        for row in &table.rows {
            let matches = target_key(key_indices.iter().map(|i| &row[*i]))
                .is_some_and(|key| keys.contains(&key));
            if !matches || limit.is_some_and(|limit| affected >= limit) {
                rows.push(row.clone());
                continue;
            }
            if !defer_references
                && let Some((constraint, child_table, child_column)) =
                    self.blocking_reference(table, row, resolver)?
            {
                return Err(EngineError::reference_constraint(
                    "DELETE",
                    &constraint,
                    &session.database,
                    &child_table,
                    &child_column,
                    1,
                ));
            }
            affected += 1;
            deleted_rows.push(row.clone());
            if !delete.output.is_empty() {
                output_rows.push(self.output_values(
                    session,
                    database,
                    &delete.output,
                    table,
                    None,
                    Some(row),
                )?);
            }
        }
        let output = self.output_from_rows(&delete.output, table, output_rows);
        Ok(Mutation {
            rows,
            affected,
            output,
            inserted: Vec::new(),
            deleted: deleted_rows,
            variables: Vec::new(),
        })
    }

    fn apply_delete(
        &self,
        session: &Session,
        database: &Database,
        table: &Table,
        resolver: &Resolver<'_>,
        delete: &Delete,
        defer_references: bool,
    ) -> Result<Mutation, EngineError> {
        if !delete.from.is_empty() {
            return self.apply_delete_from(
                session,
                database,
                table,
                resolver,
                delete,
                defer_references,
            );
        }
        let limit = self.row_limit(session, delete.limit.as_ref())?;
        let mut rows = Vec::with_capacity(table.rows.len());
        let mut output_rows = Vec::new();
        let mut deleted_rows = Vec::new();
        let mut affected = 0usize;
        for row in &table.rows {
            if crate::activity::is_cancelled(session.id) {
                return Err(EngineError::cancelled());
            }
            let scope = RowScope {
                columns: &table.columns,
                values: row,
                qualifier: &table.name,
                database,
                inserted: None,
                deleted: None,
            };
            let matches = match &delete.selection {
                Some(predicate) => self
                    .eval_scoped(session, predicate, Some(&scope))?
                    .as_sql_bool()
                    .unwrap_or(false),
                None => true,
            };
            if !matches || limit.is_some_and(|limit| affected >= limit) {
                rows.push(row.clone());
                continue;
            }
            if !defer_references
                && let Some((constraint, child_table, child_column)) =
                    self.blocking_reference(table, row, resolver)?
            {
                return Err(EngineError::reference_constraint(
                    "DELETE",
                    &constraint,
                    &session.database,
                    &child_table,
                    &child_column,
                    1,
                ));
            }
            affected += 1;
            deleted_rows.push(row.clone());
            if !delete.output.is_empty() {
                output_rows.push(self.output_values(
                    session,
                    database,
                    &delete.output,
                    table,
                    None,
                    Some(row),
                )?);
            }
        }
        let output = self.output_from_rows(&delete.output, table, output_rows);
        Ok(Mutation {
            rows,
            affected,
            output,
            inserted: Vec::new(),
            deleted: deleted_rows,
            variables: Vec::new(),
        })
    }

    // -----------------------------------------------------------------------
    // CREATE TABLE, TRUNCATE, DROP
    // -----------------------------------------------------------------------

    fn execute_create_table(
        &self,
        session: &mut Session,
        create: &ir::CreateTable,
        outcome: &mut BatchOutcome,
    ) -> Result<(), EngineError> {
        if is_temp_name(&create.name) {
            let table = ddl::build_table(create, 1)?;
            let key = temp_key(&create.name);
            if session.temp_tables.contains_key(&key) {
                return Err(EngineError::object_already_exists(&create.name, 1));
            }
            session.temp_tables.insert(key, table);
            session.row_count = 0;
            return Ok(());
        }
        let database_name = Self::database_name(session);
        self.with_write(session, |catalog, _session| {
            let database = catalog
                .database_mut(&database_name)
                .ok_or_else(|| EngineError::unknown_database(&database_name, 1))?;
            ddl::create_table(database, create, 1)
        })?;
        session.touch_table(&create.name);
        session.row_count = 0;
        outcome.rows_affected = 0;
        Ok(())
    }

    /// `DECLARE @t TABLE (…)`.
    ///
    /// The variable is a table in the session's batch scope: it takes the same
    /// column list `CREATE TABLE` does and the same uniqueness rules, but it is
    /// dropped when the batch ends. Declaring the same name twice in a scope is
    /// Msg 2714.
    fn execute_declare_table(
        &self,
        session: &mut Session,
        declare: &ir::TableVariable,
    ) -> Result<(), EngineError> {
        let name = format!("@{}", declare.name);
        let key = table_variable_key(&declare.name);
        if session.table_variables.contains_key(&key) {
            return Err(EngineError::object_already_exists(&name, 1));
        }
        let table = ddl::build_table(
            &ir::CreateTable {
                name: name.clone(),
                temporary: false,
                columns: declare.columns.clone(),
                constraints: declare.constraints.clone(),
            },
            1,
        )?;
        session.table_variables.insert(key, table);
        session.row_count = 0;
        Ok(())
    }

    fn execute_alter_table(
        &self,
        session: &mut Session,
        alter: &ir::AlterTable,
    ) -> Result<(), EngineError> {
        if let Some(kind) = ScopedTable::of(&alter.table) {
            let mut table = session
                .scoped_table(kind, &alter.table)
                .cloned()
                .ok_or_else(|| missing_table(&alter.table, 1))?;
            ddl::add_constraints(&mut table, &alter.constraints, 1)?;
            session.store_scoped_table(kind, &alter.table, table);
            session.row_count = 0;
            return Ok(());
        }
        let database_name = Self::database_name(session);
        self.with_write(session, |catalog, session| {
            // A schema change holds the table exclusively until its
            // transaction ends, as SQL Server's schema-modification lock does.
            let prev_checks: std::collections::BTreeSet<String> = if let Some(table) = catalog
                .database(&database_name)
                .and_then(|database| database.table(&alter.table))
            {
                self.lock_schema(session, table)?;
                table
                    .checks
                    .iter()
                    .map(|check| check.name.clone())
                    .collect()
            } else {
                std::collections::BTreeSet::new()
            };
            if alter.with_check {
                let mut preview_db = catalog
                    .database(&database_name)
                    .cloned()
                    .ok_or_else(|| EngineError::unknown_database(&database_name, 1))?;
                ddl::alter_table(&mut preview_db, alter, 1)?;
                if let Some(updated_table) = preview_db.table(&alter.table) {
                    // Diff by name, not by length: one ALTER may add a CHECK
                    // and drop another, leaving the count unchanged.
                    let new_checks: Vec<crate::catalog::CheckConstraint> = updated_table
                        .checks
                        .iter()
                        .filter(|check| !prev_checks.contains(&check.name))
                        .cloned()
                        .collect();
                    for row in &updated_table.rows {
                        self.check_check_slice(
                            session,
                            &preview_db,
                            updated_table,
                            &new_checks,
                            row,
                            "ALTER TABLE",
                        )?;
                    }
                }
                catalog.insert_database(preview_db);
                Ok(())
            } else {
                let database = catalog
                    .database_mut(&database_name)
                    .ok_or_else(|| EngineError::unknown_database(&database_name, 1))?;
                ddl::alter_table(database, alter, 1)
            }
        })?;
        session.touch_table(&alter.table);
        session.row_count = 0;
        Ok(())
    }

    fn execute_truncate(
        &self,
        session: &mut Session,
        truncate: &Truncate,
        outcome: &mut BatchOutcome,
    ) -> Result<(), EngineError> {
        if is_temp_name(&truncate.table) {
            let key = temp_key(&truncate.table);
            let table = session
                .temp_tables
                .get_mut(&key)
                .ok_or_else(|| EngineError::invalid_object(&truncate.table, 1))?;
            table.rows.clear();
            table.invalidate_unique_keys();
            table.reset_identity();
            self.finish_mutation(session, outcome, 0, None);
            return Ok(());
        }
        let database_name = Self::database_name(session);
        let affected = self.with_write(session, |catalog, session| {
            let resolver = Resolver {
                catalog: Some(catalog),
                temp: None,
                database: &session.database,
            };
            let table = catalog
                .database(&database_name)
                .and_then(|database| database.table(&truncate.table))
                .ok_or_else(|| EngineError::invalid_object(&truncate.table, 1))?;
            if let Some((_, _, _)) = self.referencing_tables(table, &resolver).first() {
                return Err(EngineError::truncate_referenced(&table.name, 1));
            }
            self.lock_schema(session, table)?;
            let rows = catalog
                .database_mut(&database_name)
                .and_then(|database| database.table_mut(&truncate.table))
                .ok_or_else(|| EngineError::invalid_object(&truncate.table, 1))?;
            rows.rows.clear();
            rows.invalidate_unique_keys();
            rows.reset_identity();
            Ok(0usize)
        })?;
        session.touch_table(&truncate.table);
        self.finish_mutation(session, outcome, affected, None);
        Ok(())
    }

    fn execute_drop_table(
        &self,
        session: &mut Session,
        name: &str,
        if_exists: bool,
        outcome: &mut BatchOutcome,
    ) -> Result<(), EngineError> {
        if is_temp_name(name) {
            let key = temp_key(name);
            if session.temp_tables.remove(&key).is_none() && !if_exists {
                return Err(EngineError::invalid_object(name, 1));
            }
            session.row_count = 0;
            return Ok(());
        }
        let database_name = Self::database_name(session);
        self.with_write(session, |catalog, session| {
            if let Some(table) = catalog
                .database(&database_name)
                .and_then(|database| database.table(name))
            {
                self.lock_schema(session, table)?;
            }
            let removed = catalog
                .database_mut(&database_name)
                .ok_or_else(|| EngineError::unknown_database(&database_name, 1))?
                .remove_table(name);
            if !removed && !if_exists {
                return Err(EngineError::invalid_object(name, 1));
            }
            Ok(())
        })?;
        session.touch_table(name);
        session.row_count = 0;
        outcome.rows_affected = 0;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Constraints
    // -----------------------------------------------------------------------

    fn column_value(
        &self,
        session: &Session,
        table: &Table,
        index: usize,
        value: SqlValue,
        statement: &str,
    ) -> Result<SqlValue, EngineError> {
        let column = &table.columns[index];
        if value.is_null() {
            if !column.nullable {
                return Err(EngineError::null_violation(
                    &column.name,
                    &format!("{}.dbo.{}", session.database, table.name),
                    statement,
                    1,
                ));
            }
            return Ok(SqlValue::Null);
        }
        let value = self.coerce(value, column.data_type)?;
        check_width(
            &value,
            column,
            &format!("{}.dbo.{}", session.database, table.name),
            session.verbose_truncation_warnings,
        )?;
        // Only trailing spaces can be past the length now; they are dropped.
        Ok(relational::truncate_cast(value, column.data_type))
    }

    fn check_unique_inserts(
        &self,
        table: &Table,
        rows: &[Vec<SqlValue>],
    ) -> Result<(), EngineError> {
        for (constraint, kind) in key_constraints(table) {
            let Some(position) = table.duplicate_insert(&constraint.columns, rows) else {
                continue;
            };
            return Err(duplicate_key(table, constraint, kind, &rows[position]));
        }
        for index in table.indexes.iter().filter(|index| index.unique) {
            let Some(position) = table.duplicate_insert(&index.columns, rows) else {
                continue;
            };
            return Err(duplicate_index_key(table, index, &rows[position]));
        }
        Ok(())
    }

    fn check_unique_updates(
        &self,
        table: &Table,
        rows: &[Vec<SqlValue>],
        changed: &[bool],
    ) -> Result<(), EngineError> {
        let is_changed = |index: usize| changed.get(index).copied().unwrap_or(false);
        for (constraint, kind) in key_constraints(table) {
            if let Some(index) = first_duplicate(table, &constraint.columns, rows, is_changed) {
                return Err(duplicate_key(table, constraint, kind, &rows[index]));
            }
        }
        self.check_unique_indexes(table, rows, is_changed)
    }

    /// A unique index rejects a duplicate the same way a key constraint does,
    /// with Msg 2601 instead of 2627. `checked` selects the rows this statement
    /// wrote; the others are the rows they may collide with.
    fn check_unique_indexes(
        &self,
        table: &Table,
        rows: &[Vec<SqlValue>],
        checked: impl Fn(usize) -> bool,
    ) -> Result<(), EngineError> {
        for index in table.indexes.iter().filter(|index| index.unique) {
            if let Some(candidate) = first_duplicate(table, &index.columns, rows, &checked) {
                return Err(duplicate_index_key(table, index, &rows[candidate]));
            }
        }
        Ok(())
    }

    /// Checks `row`'s foreign keys against their parent tables. `parent_keys`
    /// holds each parent's key set for the rest of the statement, which reads
    /// the catalog as it was when the statement started.
    fn check_check_constraints(
        &self,
        session: &Session,
        database: &Database,
        table: &Table,
        row: &[SqlValue],
        statement: &str,
    ) -> Result<(), EngineError> {
        if table.checks.is_empty() || table.constraints_disabled(None) {
            return Ok(());
        }
        self.check_check_slice(session, database, table, &table.checks, row, statement)
    }

    fn check_check_slice(
        &self,
        session: &Session,
        database: &Database,
        table: &Table,
        checks: &[crate::catalog::CheckConstraint],
        row: &[SqlValue],
        statement: &str,
    ) -> Result<(), EngineError> {
        let scope = RowScope {
            columns: &table.columns,
            values: row,
            qualifier: &table.name,
            database,
            inserted: None,
            deleted: None,
        };
        for check in checks {
            if table.constraints_disabled(Some(&check.name)) {
                continue;
            }
            let value = self.eval_scoped(session, &check.expr, Some(&scope))?;
            // SQL three-valued logic: TRUE and UNKNOWN (NULL) satisfy CHECK; only FALSE fails.
            if value.as_sql_bool() == Some(false) {
                return Err(EngineError::check_constraint(
                    statement,
                    &check.name,
                    &session.database,
                    &table.qualified_name(),
                    check.column.as_deref(),
                    1,
                ));
            }
        }
        Ok(())
    }

    fn check_foreign_keys(
        &self,
        session: &Session,
        table: &Table,
        row: &[SqlValue],
        resolver: &Resolver<'_>,
        parent_keys: &mut ParentKeys,
        statement: &str,
    ) -> Result<(), EngineError> {
        for (position, foreign_key) in table.foreign_keys.iter().enumerate() {
            if table.constraints_disabled(None)
                || table.constraints_disabled(foreign_key.name.as_deref())
            {
                continue;
            }
            let values = foreign_key
                .columns
                .iter()
                .map(|column| {
                    table
                        .column_index(column)
                        .map(|index| row[index].clone())
                        .ok_or_else(|| invalid_column(column))
                })
                .collect::<Result<Vec<_>, _>>()?;
            if values.iter().any(SqlValue::is_null) {
                continue;
            }
            let parent = resolver
                .table(&foreign_key.referenced_table)
                .ok_or_else(|| EngineError::invalid_object(&foreign_key.referenced_table, 1))?;
            let referenced_columns = if foreign_key.referenced_columns.is_empty() {
                parent
                    .primary_key
                    .as_ref()
                    .map(|key| key.columns.clone())
                    .unwrap_or_default()
            } else {
                foreign_key.referenced_columns.clone()
            };
            // The columns pair up with the values as far as both go.
            let paired = referenced_columns.len().min(values.len());
            let keys = parent_keys.entry(position).or_insert_with(|| {
                // A referenced column the parent lacks matches nothing.
                let Some(columns) = key_columns(parent, &referenced_columns[..paired]) else {
                    return HashSet::new();
                };
                parent
                    .rows
                    .iter()
                    .filter(|parent_row| columns.iter().all(|index| !parent_row[*index].is_null()))
                    .map(|parent_row| key_tuple(parent_row, &columns))
                    .collect()
            });
            let key: Vec<String> = values[..paired].iter().map(relational::value_key).collect();
            let matched = keys.contains(&key);
            if !matched {
                return Err(EngineError::foreign_key(
                    statement,
                    foreign_key.name.as_deref().unwrap_or(""),
                    &session.database,
                    &format!("dbo.{}", parent.name),
                    &referenced_columns.join(", "),
                    1,
                ));
            }
        }
        Ok(())
    }

    /// The foreign keys whose referenced rows would block deleting or
    /// re-keying `row`.
    /// Re-checks the rows a DELETE removed against the catalog left by its
    /// AFTER triggers.
    fn verify_deleted_references(
        &self,
        session: &Session,
        target: &str,
        rows: &[Vec<SqlValue>],
    ) -> Result<(), EngineError> {
        let catalog = self.catalog();
        let Some(database) = catalog.database(&session.database) else {
            return Ok(());
        };
        let Some(table) = database.table(target) else {
            return Ok(());
        };
        let resolver = Resolver {
            catalog: Some(&catalog),
            temp: Some(&session.temp_tables),
            database: &session.database,
        };
        for row in rows {
            if let Some((constraint, child_table, child_column)) =
                self.blocking_reference(table, row, &resolver)?
            {
                return Err(EngineError::reference_constraint(
                    "DELETE",
                    &constraint,
                    &session.database,
                    &child_table,
                    &child_column,
                    1,
                ));
            }
        }
        Ok(())
    }

    fn blocking_reference(
        &self,
        table: &Table,
        row: &[SqlValue],
        resolver: &Resolver<'_>,
    ) -> Result<Option<(String, String, String)>, EngineError> {
        for (child, foreign_key, child_column) in self.referencing_tables(table, resolver) {
            if foreign_key.on_delete_cascade {
                continue;
            }
            let parent_columns = if foreign_key.referenced_columns.is_empty() {
                table
                    .primary_key
                    .as_ref()
                    .map(|key| key.columns.clone())
                    .unwrap_or_default()
            } else {
                foreign_key.referenced_columns.clone()
            };
            let parent_values = parent_columns
                .iter()
                .map(|column| {
                    table
                        .column_index(column)
                        .map(|index| row[index].clone())
                        .ok_or_else(|| invalid_column(column))
                })
                .collect::<Result<Vec<_>, _>>()?;
            if parent_values.iter().any(SqlValue::is_null) {
                continue;
            }
            let child_indexes = foreign_key
                .columns
                .iter()
                .map(|column| {
                    child
                        .column_index(column)
                        .ok_or_else(|| invalid_column(column))
                })
                .collect::<Result<Vec<_>, _>>()?;
            let blocked = child.rows.iter().any(|child_row| {
                child_indexes
                    .iter()
                    .zip(&parent_values)
                    .all(|(index, value)| {
                        !child_row[*index].is_null() && values_equal(&child_row[*index], value)
                    })
            });
            if blocked {
                return Ok(Some((
                    foreign_key.name.clone().unwrap_or_default(),
                    format!("dbo.{}", child.name),
                    child_column,
                )));
            }
        }
        Ok(None)
    }

    fn blocking_reference_for_update(
        &self,
        table: &Table,
        old_row: &[SqlValue],
        new_row: &[SqlValue],
        resolver: &Resolver<'_>,
    ) -> Result<Option<(String, String, String)>, EngineError> {
        for (child, foreign_key, child_column) in self.referencing_tables(table, resolver) {
            if foreign_key.on_update_cascade {
                continue;
            }
            let parent_columns = if foreign_key.referenced_columns.is_empty() {
                table
                    .primary_key
                    .as_ref()
                    .map(|key| key.columns.clone())
                    .unwrap_or_default()
            } else {
                foreign_key.referenced_columns.clone()
            };
            let changed = parent_columns.iter().any(|column| {
                table
                    .column_index(column)
                    .is_some_and(|index| !values_equal(&old_row[index], &new_row[index]))
            });
            if !changed {
                continue;
            }
            let parent_values = parent_columns
                .iter()
                .map(|column| {
                    table
                        .column_index(column)
                        .map(|index| old_row[index].clone())
                        .ok_or_else(|| invalid_column(column))
                })
                .collect::<Result<Vec<_>, _>>()?;
            if parent_values.iter().any(SqlValue::is_null) {
                continue;
            }
            let child_indexes = foreign_key
                .columns
                .iter()
                .map(|column| {
                    child
                        .column_index(column)
                        .ok_or_else(|| invalid_column(column))
                })
                .collect::<Result<Vec<_>, _>>()?;
            let blocked = child.rows.iter().any(|child_row| {
                child_indexes
                    .iter()
                    .zip(&parent_values)
                    .all(|(index, value)| {
                        !child_row[*index].is_null() && values_equal(&child_row[*index], value)
                    })
            });
            if blocked {
                return Ok(Some((
                    foreign_key.name.clone().unwrap_or_default(),
                    format!("dbo.{}", child.name),
                    child_column,
                )));
            }
        }
        Ok(None)
    }

    fn has_cascade_update_children(&self, session: &Session, parent: &str) -> bool {
        let catalog = self.catalog();
        let Some(database) = catalog.database(&Self::database_name(session)) else {
            return false;
        };
        let target = resolve_name(parent);
        database.tables().any(|child| {
            !child.constraints_disabled(None)
                && child.foreign_keys.iter().any(|fk| {
                    fk.on_update_cascade
                        && !child.constraints_disabled(fk.name.as_deref())
                        && resolve_name(&fk.referenced_table).eq_ignore_ascii_case(target)
                })
        })
    }

    /// Propagates parent key updates to child tables declared with
    /// `ON UPDATE CASCADE`, recursively, enforcing child constraints and firing
    /// child `AFTER UPDATE` triggers.
    fn cascade_update_rows(
        &self,
        session: &mut Session,
        parent: &str,
        old_rows: &[Vec<SqlValue>],
        new_rows: &[Vec<SqlValue>],
    ) -> Result<(), EngineError> {
        self.cascade_update_into(session, parent, old_rows, new_rows, 0)
    }

    fn cascade_update_into(
        &self,
        session: &mut Session,
        parent: &str,
        old_rows: &[Vec<SqlValue>],
        new_rows: &[Vec<SqlValue>],
        depth: usize,
    ) -> Result<(), EngineError> {
        if old_rows.is_empty() || depth > 16 {
            return Ok(());
        }
        let database_name = Self::database_name(session);
        let plans: Vec<(String, Vec<String>, Vec<String>)> = {
            let catalog = self.catalog();
            let Some(database) = catalog.database(&database_name) else {
                return Ok(());
            };
            let Some(parent_table) = database.table(parent) else {
                return Ok(());
            };
            let mut plans = Vec::new();
            for child in database.tables() {
                if child.constraints_disabled(None) {
                    continue;
                }
                for foreign_key in &child.foreign_keys {
                    if !foreign_key.on_update_cascade
                        || child.constraints_disabled(foreign_key.name.as_deref())
                        || !resolve_name(&foreign_key.referenced_table)
                            .eq_ignore_ascii_case(resolve_name(parent))
                    {
                        continue;
                    }
                    let parent_columns = if foreign_key.referenced_columns.is_empty() {
                        parent_table
                            .primary_key
                            .as_ref()
                            .map(|key| key.columns.clone())
                            .unwrap_or_default()
                    } else {
                        foreign_key.referenced_columns.clone()
                    };
                    plans.push((
                        child.name.clone(),
                        foreign_key.columns.clone(),
                        parent_columns,
                    ));
                }
            }
            plans
        };
        for (child_name, child_columns, parent_columns) in plans {
            let parent_indices: Vec<usize> = {
                let catalog = self.catalog();
                let Some(database) = catalog.database(&database_name) else {
                    return Ok(());
                };
                let Some(parent_table) = database.table(parent) else {
                    return Ok(());
                };
                parent_columns
                    .iter()
                    .map(|column| {
                        parent_table
                            .column_index(column)
                            .ok_or_else(|| invalid_column(column))
                    })
                    .collect::<Result<Vec<_>, _>>()?
            };
            let key_pairs: Vec<(Vec<SqlValue>, Vec<SqlValue>)> = old_rows
                .iter()
                .zip(new_rows)
                .filter_map(|(old_row, new_row)| {
                    let old_key: Vec<SqlValue> = parent_indices
                        .iter()
                        .map(|index| old_row.get(*index).cloned().unwrap_or(SqlValue::Null))
                        .collect();
                    if old_key.iter().any(SqlValue::is_null) {
                        return None;
                    }
                    let new_key: Vec<SqlValue> = parent_indices
                        .iter()
                        .map(|index| new_row.get(*index).cloned().unwrap_or(SqlValue::Null))
                        .collect();
                    let changed = old_key
                        .iter()
                        .zip(&new_key)
                        .any(|(old_val, new_val)| !values_equal(old_val, new_val));
                    changed.then_some((old_key, new_key))
                })
                .collect();
            if key_pairs.is_empty() {
                continue;
            }
            let updated = self.with_write(session, |catalog, session| {
                let database = catalog
                    .database(&database_name)
                    .ok_or_else(|| EngineError::unknown_database(&database_name, 1))?;
                let mut child = database
                    .table(&child_name)
                    .cloned()
                    .ok_or_else(|| EngineError::invalid_object(&child_name, 1))?;
                let child_indices = child_columns
                    .iter()
                    .map(|column| {
                        child
                            .column_index(column)
                            .ok_or_else(|| invalid_column(column))
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let resolver = Resolver {
                    catalog: Some(catalog),
                    temp: Some(&session.temp_tables),
                    database: &session.database,
                };
                let mut rows = Vec::with_capacity(child.rows.len());
                let mut changed = vec![false; child.rows.len()];
                let mut child_deleted = Vec::new();
                let mut child_inserted = Vec::new();
                let mut parent_keys = ParentKeys::new();
                for (position, old_row) in child.rows.iter().enumerate() {
                    let matched = key_pairs.iter().find(|(old_key, _)| {
                        child_indices.iter().zip(old_key).all(|(index, value)| {
                            old_row.get(*index).is_some_and(|candidate| {
                                !candidate.is_null() && values_equal(candidate, value)
                            })
                        })
                    });
                    let Some((_, new_key)) = matched else {
                        rows.push(old_row.clone());
                        continue;
                    };
                    let mut new_row = old_row.clone();
                    for (child_idx, new_val) in child_indices.iter().zip(new_key) {
                        new_row[*child_idx] = self.column_value(
                            session,
                            &child,
                            *child_idx,
                            new_val.clone(),
                            "UPDATE",
                        )?;
                    }
                    self.check_check_constraints(session, database, &child, &new_row, "UPDATE")?;
                    self.check_foreign_keys(
                        session,
                        &child,
                        &new_row,
                        &resolver,
                        &mut parent_keys,
                        "UPDATE",
                    )?;
                    if let Some((constraint, grandchild_table, grandchild_column)) =
                        self.blocking_reference_for_update(&child, old_row, &new_row, &resolver)?
                    {
                        return Err(EngineError::reference_constraint(
                            "UPDATE",
                            &constraint,
                            &session.database,
                            &grandchild_table,
                            &grandchild_column,
                            1,
                        ));
                    }
                    changed[position] = true;
                    child_deleted.push(old_row.clone());
                    child_inserted.push(new_row.clone());
                    rows.push(new_row);
                }
                if child_inserted.is_empty() {
                    return Ok(None);
                }
                self.check_unique_updates(&child, &rows, &changed)?;
                self.lock_write(session, &child, &child_deleted, &child_inserted)?;
                child.rows = rows;
                catalog
                    .database_mut(&database_name)
                    .ok_or_else(|| EngineError::unknown_database(&database_name, 1))?
                    .insert_table(child);
                Ok(Some((child_deleted, child_inserted)))
            })?;
            let Some((child_deleted, child_inserted)) = updated else {
                continue;
            };
            session.touch_table(&child_name);
            self.record_update_undo(session, &child_name, &child_deleted, &child_inserted);
            let child_triggers = self.after_triggers(session, &child_name, TriggerEvent::Update);
            if !child_triggers.is_empty() {
                let updated_columns: std::collections::BTreeSet<String> = child_columns
                    .iter()
                    .map(|column| normalize(column))
                    .collect();
                self.fire_triggers(
                    session,
                    &child_name,
                    &child_triggers,
                    &child_inserted,
                    &child_deleted,
                    &updated_columns,
                )?;
            }
            self.cascade_update_into(
                session,
                &child_name,
                &child_deleted,
                &child_inserted,
                depth + 1,
            )?;
        }
        Ok(())
    }

    /// Deletes the rows `ON DELETE CASCADE` foreign keys attach to the rows
    /// this statement removed, recursively, and returns every table they came
    /// from so the caller can record undo and touch tracking.
    fn cascade_delete_rows(
        &self,
        session: &mut Session,
        parent: &str,
        deleted: &[Vec<SqlValue>],
    ) -> Result<CascadedRows, EngineError> {
        let mut cascaded = Vec::new();
        self.cascade_delete_into(session, parent, deleted, 0, &mut cascaded)?;
        Ok(cascaded)
    }

    fn cascade_delete_into(
        &self,
        session: &mut Session,
        parent: &str,
        deleted: &[Vec<SqlValue>],
        depth: usize,
        cascaded: &mut CascadedRows,
    ) -> Result<(), EngineError> {
        if deleted.is_empty() || depth > 16 {
            return Ok(());
        }
        let database_name = Self::database_name(session);
        let plans: Vec<(String, Vec<String>, Vec<String>)> = {
            let catalog = self.catalog();
            let Some(database) = catalog.database(&database_name) else {
                return Ok(());
            };
            let Some(parent_table) = database.table(parent) else {
                return Ok(());
            };
            let mut plans = Vec::new();
            for child in database.tables() {
                if child.constraints_disabled(None) {
                    continue;
                }
                for foreign_key in &child.foreign_keys {
                    if !foreign_key.on_delete_cascade
                        || child.constraints_disabled(foreign_key.name.as_deref())
                        || !resolve_name(&foreign_key.referenced_table)
                            .eq_ignore_ascii_case(resolve_name(parent))
                    {
                        continue;
                    }
                    let parent_columns = if foreign_key.referenced_columns.is_empty() {
                        parent_table
                            .primary_key
                            .as_ref()
                            .map(|key| key.columns.clone())
                            .unwrap_or_default()
                    } else {
                        foreign_key.referenced_columns.clone()
                    };
                    plans.push((
                        child.name.clone(),
                        foreign_key.columns.clone(),
                        parent_columns,
                    ));
                }
            }
            plans
        };
        for (child_name, child_columns, parent_columns) in plans {
            let parent_indices: Vec<usize> = {
                let catalog = self.catalog();
                let Some(database) = catalog.database(&database_name) else {
                    return Ok(());
                };
                let Some(parent_table) = database.table(parent) else {
                    return Ok(());
                };
                parent_columns
                    .iter()
                    .map(|column| {
                        parent_table
                            .column_index(column)
                            .ok_or_else(|| invalid_column(column))
                    })
                    .collect::<Result<Vec<_>, _>>()?
            };
            let keys: Vec<Vec<SqlValue>> = deleted
                .iter()
                .map(|row| {
                    parent_indices
                        .iter()
                        .map(|index| row.get(*index).cloned().unwrap_or(SqlValue::Null))
                        .collect()
                })
                .collect();
            let removed = self.with_write(session, |catalog, _session| {
                let Some(database) = catalog.database_mut(&database_name) else {
                    return Err(EngineError::unknown_database(&database_name, 1));
                };
                let Some(child) = database.table_mut(&child_name) else {
                    return Err(EngineError::invalid_object(&child_name, 1));
                };
                let child_indices = child_columns
                    .iter()
                    .map(|column| {
                        child
                            .column_index(column)
                            .ok_or_else(|| invalid_column(column))
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let mut removed = Vec::new();
                child.invalidate_unique_keys();
                child.rows.retain(|row| {
                    let matches = keys.iter().any(|key| {
                        child_indices.iter().zip(key).all(|(index, value)| {
                            row.get(*index)
                                .is_some_and(|candidate| values_equal(candidate, value))
                        })
                    });
                    if matches {
                        removed.push(row.clone());
                    }
                    !matches
                });
                Ok(removed)
            })?;
            if removed.is_empty() {
                continue;
            }
            cascaded.push((child_name.clone(), removed.clone()));
            self.cascade_delete_into(session, &child_name, &removed, depth + 1, cascaded)?;
        }
        Ok(())
    }

    fn referencing_tables<'a>(
        &self,
        table: &Table,
        resolver: &Resolver<'a>,
    ) -> Vec<(&'a Table, &'a ForeignKey, String)> {
        let target = resolve_name(&table.name);
        let mut referencing = Vec::new();
        for child in resolver.tables() {
            if child.constraints_disabled(None) {
                continue;
            }
            for foreign_key in &child.foreign_keys {
                if child.constraints_disabled(foreign_key.name.as_deref()) {
                    continue;
                }
                if resolve_name(&foreign_key.referenced_table).eq_ignore_ascii_case(target) {
                    referencing.push((child, foreign_key, foreign_key.columns.join(", ")));
                }
            }
        }
        referencing
    }

    // -----------------------------------------------------------------------
    // OUTPUT
    // -----------------------------------------------------------------------

    fn output_for_insert(
        &self,
        session: &Session,
        database: &Database,
        table: &Table,
        items: &[SelectItem],
        rows: &[Vec<SqlValue>],
    ) -> Result<Option<ResultSet>, EngineError> {
        if items.is_empty() {
            return Ok(None);
        }
        let mut output_rows = Vec::with_capacity(rows.len());
        for row in rows {
            output_rows.push(self.output_values(
                session,
                database,
                items,
                table,
                Some(row),
                None,
            )?);
        }
        Ok(self.output_from_rows(items, table, output_rows))
    }

    fn output_values(
        &self,
        session: &Session,
        database: &Database,
        items: &[SelectItem],
        table: &Table,
        inserted: Option<&[SqlValue]>,
        deleted: Option<&[SqlValue]>,
    ) -> Result<Vec<SqlValue>, EngineError> {
        let primary = inserted.or(deleted).unwrap_or(&[]);
        let scope = RowScope {
            columns: &table.columns,
            values: primary,
            qualifier: &table.name,
            database,
            inserted: inserted.map(|values| (table.columns.as_slice(), values)),
            deleted: deleted.map(|values| (table.columns.as_slice(), values)),
        };
        let mut values = Vec::new();
        for item in items {
            match &item.expr {
                Expr::Star => values.extend_from_slice(primary),
                Expr::QualifiedWildcard(qualifier) => {
                    let selected = match qualifier.to_ascii_lowercase().as_str() {
                        "inserted" => inserted,
                        "deleted" => deleted,
                        _ => None,
                    }
                    .ok_or_else(|| {
                        EngineError::new(
                            4104,
                            16,
                            1,
                            format!(
                                "The multi-part identifier \"{qualifier}.*\" could not be bound."
                            ),
                            1,
                        )
                    })?;
                    values.extend_from_slice(selected);
                }
                expr => values.push(self.eval_scoped(session, expr, Some(&scope))?),
            }
        }
        Ok(values)
    }

    fn output_from_rows(
        &self,
        items: &[SelectItem],
        table: &Table,
        rows: Vec<Vec<SqlValue>>,
    ) -> Option<ResultSet> {
        if items.is_empty() {
            return None;
        }
        let mut result = ResultSet::new(output_columns(items, table));
        for row in rows {
            result.push_row(row);
        }
        Some(result)
    }

    /// `AFTER` triggers attached to `table` for `event`.
    ///
    /// Nested triggers are on, SQL Server's server default: a trigger's DML
    /// fires the triggers of the tables it writes, bounded by
    /// [`MAX_TRIGGER_NESTING`]. A trigger that is already running does not
    /// fire again (`RECURSIVE_TRIGGERS` is off). `SET nested_triggers OFF`
    /// turns nesting off for the session.
    /// Runs an autocommit DML statement on a table with triggers as the
    /// implicit transaction SQL Server gives it: the triggers see
    /// `@@TRANCOUNT` 1, and an error they raise undoes the statement that
    /// fired them. A trigger's `RAISERROR` keeps it.
    fn with_trigger_transaction(
        &self,
        session: &mut Session,
        table: &str,
        statement: impl FnOnce(&mut Session) -> Result<(), EngineError>,
    ) -> Result<(), EngineError> {
        let implicit = session.transaction_count == 0
            && ScopedTable::of(table).is_none()
            && self
                .catalog()
                .database(&session.database)
                .is_some_and(|database| {
                    [
                        TriggerEvent::Insert,
                        TriggerEvent::Update,
                        TriggerEvent::Delete,
                    ]
                    .into_iter()
                    .any(|event| {
                        !database.triggers_for(table, event).is_empty()
                            || !database.instead_of_triggers_for(table, event).is_empty()
                    })
                });
        if !implicit {
            return statement(session);
        }
        self.begin_transaction(session);
        let result = statement(session);
        let keep = match &result {
            Ok(()) => true,
            Err(error) => error.from_raiserror,
        };
        if session.transaction_count > 0 {
            if keep {
                session.transaction_count = 1;
                self.commit_transaction(session)?;
            } else {
                let _ = self.rollback_transaction(session);
            }
        }
        session.deadlock_victim = false;
        result
    }

    fn after_triggers(
        &self,
        session: &Session,
        table: &str,
        event: TriggerEvent,
    ) -> Vec<Arc<Trigger>> {
        let nesting_off = session
            .options
            .get("nested_triggers")
            .and_then(SqlValue::as_sql_bool)
            == Some(false);
        if session.trigger_depth > 0 && nesting_off {
            return Vec::new();
        }
        let catalog = self.catalog();
        let Some(database) = catalog.database(&session.database) else {
            return Vec::new();
        };
        database
            .matching_triggers(table, event, ir::TriggerTiming::After)
            .filter(|trigger| !session.active_triggers.contains(&normalize(&trigger.name)))
            .cloned()
            .collect()
    }

    fn instead_of_triggers(
        &self,
        session: &Session,
        target: &str,
        event: TriggerEvent,
    ) -> Vec<Arc<Trigger>> {
        let nesting_off = session
            .options
            .get("nested_triggers")
            .and_then(SqlValue::as_sql_bool)
            == Some(false);
        if session.trigger_depth > 0 && nesting_off {
            return Vec::new();
        }
        let catalog = self.catalog();
        let Some(database) = catalog.database(&session.database) else {
            return Vec::new();
        };
        database
            .matching_triggers(target, event, ir::TriggerTiming::InsteadOf)
            .filter(|trigger| !session.active_triggers.contains(&normalize(&trigger.name)))
            .cloned()
            .collect()
    }

    /// Returns a [`Table`] representing either a base table or a materialized
    /// view, used to build `inserted`/`deleted` rows for `INSTEAD OF` triggers.
    fn materialize_target_for_instead_of(
        &self,
        session: &mut Session,
        target: &str,
    ) -> Result<Table, EngineError> {
        let view = {
            let catalog = self.catalog();
            let database = catalog
                .database(&session.database)
                .ok_or_else(|| EngineError::unknown_database(&session.database, 1))?;
            if let Some(table) = database.table(target) {
                return Ok(table.clone());
            }
            database.view(target).cloned()
        };
        let Some(view) = view else {
            return Err(EngineError::invalid_object(target, 1));
        };
        let result = self.execute_query(session, &view.query)?;
        let columns: Vec<TableColumn> = result
            .columns
            .iter()
            .enumerate()
            .map(|(index, column)| {
                let name = view
                    .columns
                    .get(index)
                    .cloned()
                    .unwrap_or_else(|| column.name.clone());
                TableColumn::nullable(name, column.data_type)
            })
            .collect();
        let mut table = Table::new(view.schema, view.name, columns);
        table.rows = result.rows;
        Ok(table)
    }

    /// Computes the attempted `inserted` rows for an `INSTEAD OF INSERT`
    /// trigger without enforcing base-table constraints or mutating the table.
    fn build_instead_of_insert_rows(
        &self,
        session: &Session,
        table: &Table,
        insert: &Insert,
    ) -> Result<Vec<Vec<SqlValue>>, EngineError> {
        let defaults_only = matches!(&insert.source, InsertSource::DefaultValues);
        let targets = if defaults_only {
            Vec::new()
        } else if insert.columns.is_empty() {
            let identity_index = table.identity_column();
            (0..table.columns.len())
                .filter(|index| Some(*index) != identity_index)
                .collect()
        } else {
            insert
                .columns
                .iter()
                .map(|column| {
                    table
                        .column_index(column)
                        .ok_or_else(|| invalid_column(column))
                })
                .collect::<Result<Vec<_>, _>>()?
        };
        let supplied_rows = match &insert.source {
            InsertSource::Values(rows) => rows.clone(),
            InsertSource::DefaultValues => vec![Vec::new()],
            InsertSource::Exec(_) | InsertSource::ExecDynamic(_) | InsertSource::Query(_) => {
                Vec::new()
            }
        };
        let catalog = self.catalog();
        let database = catalog
            .database(&session.database)
            .ok_or_else(|| EngineError::unknown_database(&session.database, 1))?;
        let identity_index = table.identity_column();
        let mut rows = Vec::with_capacity(supplied_rows.len());
        for supplied in supplied_rows {
            if supplied.len() != targets.len() {
                return Err(EngineError::column_count(1));
            }
            let mut row = vec![SqlValue::Null; table.columns.len()];
            let mut provided = vec![false; table.columns.len()];
            for (index, expr) in targets.iter().zip(&supplied) {
                let value = if is_default_keyword(expr) {
                    match &table.columns[*index].default {
                        Some(default) => {
                            relational::eval_row(session, database, default, &[], &[], "")?
                        }
                        None => SqlValue::Null,
                    }
                } else {
                    match expr {
                        Expr::Literal(value) => value.clone(),
                        expr => relational::eval_row(session, database, expr, &[], &[], "")?,
                    }
                };
                row[*index] = self.coerce(value, table.columns[*index].data_type)?;
                provided[*index] = true;
            }
            for index in 0..table.columns.len() {
                if provided[index] {
                    continue;
                }
                if Some(index) == identity_index {
                    row[index] = self
                        .coerce(SqlValue::Int(0), table.columns[index].data_type)
                        .unwrap_or(SqlValue::Null);
                    continue;
                }
                let value = match &table.columns[index].default {
                    Some(default) => {
                        relational::eval_row(session, database, default, &[], &[], "")?
                    }
                    None => SqlValue::Null,
                };
                row[index] = self.coerce(value, table.columns[index].data_type)?;
            }
            rows.push(row);
        }
        Ok(rows)
    }

    /// Computes `(deleted, inserted)` rows for an `INSTEAD OF UPDATE` trigger
    /// without enforcing base-table constraints or mutating the table.
    fn build_instead_of_update_rows(
        &self,
        session: &Session,
        table: &Table,
        update: &Update,
    ) -> Result<RowDelta, EngineError> {
        let catalog = self.catalog();
        let database = catalog
            .database(&session.database)
            .ok_or_else(|| EngineError::unknown_database(&session.database, 1))?;
        let limit = self.row_limit(session, update.limit.as_ref())?;
        if update.from.is_empty() {
            let (assignments, _) = split_update_assignments(table, update)?;
            let mut deleted = Vec::new();
            let mut inserted = Vec::new();
            for old_row in &table.rows {
                if crate::activity::is_cancelled(session.id) {
                    return Err(EngineError::cancelled());
                }
                let old_scope = RowScope {
                    columns: &table.columns,
                    values: old_row,
                    qualifier: &table.name,
                    database,
                    inserted: None,
                    deleted: None,
                };
                let matches = match &update.selection {
                    Some(predicate) => self
                        .eval_scoped(session, predicate, Some(&old_scope))?
                        .as_sql_bool()
                        .unwrap_or(false),
                    None => true,
                };
                if !matches || limit.is_some_and(|limit| inserted.len() >= limit) {
                    continue;
                }
                let mut new_row = old_row.clone();
                for (index, expr) in &assignments {
                    let value = if is_default_keyword(expr) {
                        match &table.columns[*index].default {
                            Some(default) => {
                                relational::eval_row(session, database, default, &[], &[], "")?
                            }
                            None => SqlValue::Null,
                        }
                    } else {
                        self.eval_scoped(session, expr, Some(&old_scope))?
                    };
                    new_row[*index] = self.coerce(value, table.columns[*index].data_type)?;
                }
                deleted.push(old_row.clone());
                inserted.push(new_row);
            }
            return Ok((deleted, inserted));
        }

        // `UPDATE target SET … FROM target JOIN …`: the joined rows decide
        // which target rows change, and assignments may read any source. The
        // simple path above would lose the join and put the target's own old
        // value into `inserted`.
        let mut from = update.from.clone();
        let target_present = from.iter().any(|item| {
            if let TableFactor::Table { name, alias, .. } = &item.relation {
                normalize(name) == normalize(&update.table)
                    || alias
                        .as_deref()
                        .is_some_and(|alias| normalize(alias) == normalize(&update.table))
            } else {
                false
            }
        });
        if !target_present {
            from.insert(
                0,
                ir::TableWithJoins {
                    relation: TableFactor::Table {
                        name: update.table.clone(),
                        alias: None,
                        hints: Vec::new(),
                    },
                    joins: Vec::new(),
                },
            );
        }
        let mut target: Option<(String, String)> = None;
        for item in &from {
            if let TableFactor::Table { name, alias, .. } = &item.relation {
                let qualifier = alias.as_deref().unwrap_or(name.as_str());
                let names_target = normalize(name) == normalize(&update.table)
                    || alias
                        .as_deref()
                        .is_some_and(|alias| normalize(alias) == normalize(&update.table));
                if names_target {
                    target = Some((resolve_name(name).to_owned(), qualifier.to_owned()));
                }
            }
        }
        let Some((target_table, qualifier)) = target else {
            return Err(EngineError::unsupported(
                "UPDATE … FROM whose target is not one of the joined sources",
                1,
            ));
        };
        if normalize(&target_table) != normalize(&table.name) {
            return Err(EngineError::unsupported(
                "UPDATE … FROM that targets a joined table",
                1,
            ));
        }
        let key_columns: Vec<String> = table
            .primary_key
            .as_ref()
            .map(|key| key.columns.clone())
            .unwrap_or_else(|| {
                table
                    .columns
                    .iter()
                    .map(|column| column.name.clone())
                    .collect()
            });
        let key_indices = key_columns
            .iter()
            .map(|column| {
                table
                    .column_index(column)
                    .ok_or_else(|| invalid_column(column))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let relation =
            relational::execute_from_tables_with_ctes(session, database, &from, &update.with)?;
        let mut matched = 0_usize;
        let mut replacements: Vec<Option<Vec<SqlValue>>> = vec![None; table.rows.len()];
        let positions = target_positions(table, &key_indices);
        for row in 0..relation.rows.len() {
            if crate::activity::is_cancelled(session.id) {
                return Err(EngineError::cancelled());
            }
            let matches = match &update.selection {
                Some(predicate) => {
                    relational::eval_relation_row(session, database, predicate, &relation, row)?
                        .as_sql_bool()
                        == Some(true)
                }
                None => true,
            };
            if !matches || limit.is_some_and(|limit| matched >= limit) {
                continue;
            }
            matched += 1;
            let mut key = Vec::with_capacity(key_indices.len());
            for column in &key_columns {
                key.push(relational::eval_relation_row(
                    session,
                    database,
                    &Expr::CompoundIdentifier(vec![qualifier.clone(), column.clone()]),
                    &relation,
                    row,
                )?);
            }
            let Some(index) = target_key(key.iter()).and_then(|key| positions.get(&key).copied())
            else {
                continue;
            };
            let mut new_row = replacements[index]
                .clone()
                .unwrap_or_else(|| table.rows[index].clone());
            for assignment in &update.assignments {
                let column = resolve_name(&assignment.target).to_owned();
                let Some(position) = table.column_index(&column) else {
                    return Err(invalid_column(&column));
                };
                let value = if is_default_keyword(&assignment.value) {
                    match &table.columns[position].default {
                        Some(default) => {
                            relational::eval_row(session, database, default, &[], &[], "")?
                        }
                        None => SqlValue::Null,
                    }
                } else {
                    relational::eval_relation_row(
                        session,
                        database,
                        &assignment.value,
                        &relation,
                        row,
                    )?
                };
                new_row[position] = self.coerce(value, table.columns[position].data_type)?;
            }
            replacements[index] = Some(new_row);
        }
        let mut deleted = Vec::new();
        let mut inserted = Vec::new();
        for (index, replacement) in replacements.into_iter().enumerate() {
            if let Some(new_row) = replacement {
                deleted.push(table.rows[index].clone());
                inserted.push(new_row);
            }
        }
        Ok((deleted, inserted))
    }

    /// Computes `deleted` rows for an `INSTEAD OF DELETE` trigger without
    /// modifying the base table or checking foreign-key references.
    fn build_instead_of_delete_rows(
        &self,
        session: &Session,
        table: &Table,
        delete: &Delete,
    ) -> Result<Vec<Vec<SqlValue>>, EngineError> {
        let catalog = self.catalog();
        let database = catalog
            .database(&session.database)
            .ok_or_else(|| EngineError::unknown_database(&session.database, 1))?;
        let limit = self.row_limit(session, delete.limit.as_ref())?;
        if delete.from.is_empty() {
            let mut deleted = Vec::new();
            for row in &table.rows {
                if crate::activity::is_cancelled(session.id) {
                    return Err(EngineError::cancelled());
                }
                let scope = RowScope {
                    columns: &table.columns,
                    values: row,
                    qualifier: &table.name,
                    database,
                    inserted: None,
                    deleted: None,
                };
                let matches = match &delete.selection {
                    Some(predicate) => self
                        .eval_scoped(session, predicate, Some(&scope))?
                        .as_sql_bool()
                        .unwrap_or(false),
                    None => true,
                };
                if matches && !limit.is_some_and(|limit| deleted.len() >= limit) {
                    deleted.push(row.clone());
                }
            }
            return Ok(deleted);
        }

        // `DELETE alias FROM target alias JOIN …`: the join decides which
        // target rows the trigger's `deleted` table contains.
        let relation = relational::execute_from_tables_with_ctes(
            session,
            database,
            &delete.from,
            &delete.with,
        )?;
        let key_columns: Vec<String> = table
            .primary_key
            .as_ref()
            .map(|key| key.columns.clone())
            .unwrap_or_else(|| {
                table
                    .columns
                    .iter()
                    .map(|column| column.name.clone())
                    .collect()
            });
        let key_indices = key_columns
            .iter()
            .map(|column| {
                table
                    .column_index(column)
                    .ok_or_else(|| invalid_column(column))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let qualifier = delete.qualifier.as_deref().unwrap_or(&table.name);
        let mut keys = HashSet::new();
        for row in 0..relation.rows.len() {
            if crate::activity::is_cancelled(session.id) {
                return Err(EngineError::cancelled());
            }
            let matches = match &delete.selection {
                Some(predicate) => {
                    relational::eval_relation_row(session, database, predicate, &relation, row)?
                        .as_sql_bool()
                        == Some(true)
                }
                None => true,
            };
            if !matches {
                continue;
            }
            let mut key = Vec::with_capacity(key_indices.len());
            for column in &key_columns {
                key.push(relational::eval_relation_row(
                    session,
                    database,
                    &Expr::CompoundIdentifier(vec![qualifier.to_owned(), column.clone()]),
                    &relation,
                    row,
                )?);
            }
            if let Some(key) = target_key(key.iter()) {
                keys.insert(key);
            }
        }
        let mut deleted = Vec::new();
        for row in &table.rows {
            if limit.is_some_and(|limit| deleted.len() >= limit) {
                break;
            }
            let matches = target_key(key_indices.iter().map(|i| &row[*i]))
                .is_some_and(|key| keys.contains(&key));
            if matches {
                deleted.push(row.clone());
            }
        }
        Ok(deleted)
    }

    /// Runs `trigger`'s body once, with `inserted`/`deleted` set to the
    /// statement's affected rows.
    ///
    /// The corpus treats both relations as one-row sets, so a multi-row DML
    /// statement exposes an arbitrary row (the first one here).
    fn fire_triggers(
        &self,
        session: &mut Session,
        table_name: &str,
        triggers: &[Arc<Trigger>],
        inserted: &[Vec<SqlValue>],
        deleted: &[Vec<SqlValue>],
        updated_columns: &std::collections::BTreeSet<String>,
    ) -> Result<(), EngineError> {
        if triggers.is_empty() {
            return Ok(());
        }
        // Only the column metadata is needed to expose `inserted`/`deleted`;
        // cloning the table would copy every row on each firing and turn a
        // row-at-a-time trigger loop into quadratic work.
        let Some((schema, columns)) = self
            .catalog()
            .database(&session.database)
            .and_then(|database| database.table(table_name))
            .map(|table| (table.schema.clone(), table.columns.clone()))
        else {
            return Ok(());
        };
        self.fire_triggers_for_table(
            session,
            &schema,
            &columns,
            triggers,
            inserted,
            deleted,
            updated_columns,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn fire_triggers_for_table(
        &self,
        session: &mut Session,
        schema: &str,
        columns: &[TableColumn],
        triggers: &[Arc<Trigger>],
        inserted: &[Vec<SqlValue>],
        deleted: &[Vec<SqlValue>],
        updated_columns: &std::collections::BTreeSet<String>,
    ) -> Result<(), EngineError> {
        if triggers.is_empty() {
            return Ok(());
        }
        if session.trigger_depth >= MAX_TRIGGER_NESTING {
            return Err(EngineError::new(
                217,
                16,
                1,
                "Maximum stored procedure, function, trigger, or view nesting level exceeded (limit 32).",
                1,
            ));
        }

        let inserted_relation = trigger_relation("inserted", schema, columns, inserted);
        let deleted_relation = trigger_relation("deleted", schema, columns, deleted);
        let previous_inserted = session
            .trigger_tables
            .insert("inserted".to_owned(), inserted_relation);
        let previous_deleted = session
            .trigger_tables
            .insert("deleted".to_owned(), deleted_relation);
        let saved_no_count = session.no_count;
        let saved_options = session.options.clone();
        // A `LOCAL` cursor declared by the trigger belongs to the firing: SQL
        // Server drops it when the trigger ends, even on an early `RETURN`.
        let inherited_cursors: HashSet<String> = session.cursors.keys().cloned().collect();
        let previous_updated = std::mem::replace(
            &mut session.trigger_updated_columns,
            updated_columns.clone(),
        );
        session.trigger_depth += 1;

        let mut result = Ok(());
        for trigger in triggers {
            let mut scratch = BatchOutcome::default();
            // A trigger body has its own variables and table variables, like
            // a procedure: a `FETCH … INTO @x` there must not change the
            // caller's `@x`.
            let outer_tables = std::mem::take(&mut session.table_variables);
            session.enter_scope(HashMap::new());
            session.active_triggers.push(normalize(&trigger.name));
            let fired = self.execute_block(session, &trigger.body, &mut scratch);
            session.active_triggers.pop();
            session.leave_scope();
            session.table_variables = outer_tables;
            match fired {
                // `RETURN` inside a trigger ends that trigger only.
                Ok(_) => {}
                Err(error) => {
                    result = Err(error);
                    break;
                }
            }
        }
        // A trigger runs with `XACT_ABORT` on: any error but `RAISERROR`
        // rolls the transaction back outside `TRY`, or dooms an explicit
        // transaction inside `TRY` so `CATCH` sees `XACT_STATE() = -1`.
        if let Err(error) = &result
            && !error.from_raiserror
            && session.transaction_count > 0
        {
            if session.try_depth == 0 {
                let _ = self.rollback_transaction(session);
            } else {
                session.transaction_doomed = true;
            }
        }

        session
            .cursors
            .retain(|name, _| inherited_cursors.contains(name));
        session.trigger_updated_columns = previous_updated;
        session.trigger_depth -= 1;
        restore_relation(&mut session.trigger_tables, "inserted", previous_inserted);
        restore_relation(&mut session.trigger_tables, "deleted", previous_deleted);
        // `SET NOCOUNT` and the other session options a trigger changes are
        // scoped to the trigger, as they are inside a stored procedure.
        session.no_count = saved_no_count;
        session.options = saved_options;
        result
    }

    fn finish_mutation(
        &self,
        session: &mut Session,
        outcome: &mut BatchOutcome,
        affected: usize,
        output: Option<ResultSet>,
    ) {
        let affected = u64::try_from(affected).unwrap_or(0);
        session.row_count = affected;
        outcome.rows_affected = outcome.rows_affected.saturating_add(affected);
        if let Some(result) = output {
            outcome.result_sets.push(result);
        }
    }

    // -----------------------------------------------------------------------
    // Expressions
    // -----------------------------------------------------------------------

    fn eval(&self, session: &Session, expr: &Expr) -> Result<SqlValue, EngineError> {
        self.eval_scoped(session, expr, None)
    }

    fn eval_scoped(
        &self,
        session: &Session,
        expr: &Expr,
        scope: Option<&RowScope<'_>>,
    ) -> Result<SqlValue, EngineError> {
        match expr {
            Expr::Literal(value) => Ok(value.clone()),
            Expr::Identity { seed, .. } => {
                Ok(SqlValue::Int(i32::try_from(*seed).unwrap_or(i32::MAX)))
            }
            Expr::Variable(name) => session.variable(name).cloned().ok_or_else(|| {
                EngineError::new(
                    137,
                    15,
                    2,
                    format!("Must declare the scalar variable \"@{name}\"."),
                    1,
                )
            }),
            Expr::Global(name) => self.eval_global(session, name),
            Expr::Identifier(name) => scope
                .and_then(|scope| lookup(scope.columns, scope.values, name))
                .ok_or_else(|| invalid_column(name)),
            Expr::CompoundIdentifier(parts) => {
                if let Some(scope) = scope {
                    if let Some((first, rest)) = parts.split_first() {
                        let pseudo = match first.to_ascii_lowercase().as_str() {
                            "inserted" => scope.inserted,
                            "deleted" => scope.deleted,
                            _ => None,
                        };
                        if let Some((columns, values)) = pseudo
                            && let Some(column) = rest.last()
                        {
                            return lookup(columns, values, column)
                                .ok_or_else(|| invalid_column(column));
                        }
                    }
                    if let Some(name) = parts.last()
                        && let Some(value) = lookup(scope.columns, scope.values, name)
                    {
                        return Ok(value);
                    }
                }
                Err(invalid_column(&parts.join(".")))
            }
            Expr::Star | Expr::QualifiedWildcard(_) => Err(EngineError::syntax_near("*", 1)),
            Expr::Unary { op, expr } => {
                let value = self.eval_scoped(session, expr, scope)?;
                match op {
                    UnaryOp::Negate => match value {
                        SqlValue::Null => Ok(SqlValue::Null),
                        // Integer negation keeps the integer type; promoting it
                        // to `decimal` would desynchronise the declared column
                        // type and the wire encoder writes zeros for it.
                        SqlValue::TinyInt(value) => Ok(SqlValue::Int(-i32::from(value))),
                        SqlValue::SmallInt(value) => Ok(SqlValue::Int(-i32::from(value))),
                        SqlValue::Int(value) => value
                            .checked_neg()
                            .map(SqlValue::Int)
                            .ok_or_else(arithmetic_overflow),
                        SqlValue::BigInt(value) => value
                            .checked_neg()
                            .map(SqlValue::BigInt)
                            .ok_or_else(arithmetic_overflow),
                        SqlValue::Decimal(value) => Ok(SqlValue::Decimal(-value)),
                        SqlValue::Real(value) => Ok(SqlValue::Real(-value)),
                        SqlValue::Float(value) => Ok(SqlValue::Float(-value)),
                        other => numeric_to_decimal(&other)
                            .map(|decimal| SqlValue::Decimal(-decimal))
                            .ok_or_else(|| type_mismatch(&other)),
                    },
                    UnaryOp::Not => Ok(match value.as_sql_bool() {
                        None => SqlValue::Null,
                        Some(flag) => SqlValue::Bit(!flag),
                    }),
                }
            }
            Expr::Binary { op, left, right } => {
                let left = self.eval_scoped(session, left, scope)?;
                // A deciding left side of `AND`/`OR` skips the right side.
                match (op, left.as_sql_bool()) {
                    (BinaryOp::And, Some(false)) => return Ok(SqlValue::Bit(false)),
                    (BinaryOp::Or, Some(true)) => return Ok(SqlValue::Bit(true)),
                    _ => {}
                }
                let right = self.eval_scoped(session, right, scope)?;
                eval_binary(*op, left, right)
            }
            Expr::Function {
                name, args, over, ..
            } => {
                if over.is_some() {
                    return Err(EngineError::unsupported("window function", 1));
                }
                self.eval_function(session, name, args, scope)
            }
            Expr::Cast { expr, data_type } => {
                let value = self.eval_scoped(session, expr, scope)?;
                self.coerce(value, *data_type)
                    .map(|value| relational::truncate_cast(value, *data_type))
            }
            Expr::TryCast { expr, data_type } => {
                let value = self.eval_scoped(session, expr, scope)?;
                Ok(self
                    .coerce(value, *data_type)
                    .map(|value| relational::truncate_cast(value, *data_type))
                    .unwrap_or(SqlValue::Null))
            }
            Expr::Convert {
                expr,
                data_type,
                style,
            } => {
                let value = self.eval_scoped(session, expr, scope)?;
                let cast = self.coerce(value, *data_type)?;
                match style {
                    Some(style)
                        if matches!(
                            data_type,
                            SqlType::Char { .. }
                                | SqlType::VarChar { .. }
                                | SqlType::NChar { .. }
                                | SqlType::NVarChar { .. }
                        ) =>
                    {
                        // A styled rendering still fits the declared length:
                        // `CONVERT(varchar(7), @d, 120)` is `yyyy-mm`.
                        let text = crate::datetime::format_with_style(&cast, *style)
                            .map_or(cast, SqlValue::String);
                        Ok(relational::truncate_cast(text, *data_type))
                    }
                    _ => Ok(relational::truncate_cast(cast, *data_type)),
                }
            }
            Expr::GeographyPoint { lat, lon, srid } => {
                let lat = self.eval_scoped(session, lat, scope)?;
                let lon = self.eval_scoped(session, lon, scope)?;
                let srid = self.eval_scoped(session, srid, scope)?;
                relational::geography_point(lat, lon, srid)
            }
            Expr::NextValueFor(name) => {
                if session.function_depth > 0 {
                    return Err(EngineError::invalid_function_operator("NEXT VALUE FOR", 1));
                }
                self.with_metadata_database(session, scope, |database| {
                    let sequence = database
                        .sequence(name)
                        .ok_or_else(|| EngineError::invalid_object(name, 1))?;
                    sequence.next_value(1)
                })
                .unwrap_or_else(|| Err(EngineError::unknown_database(&session.database, 1)))
            }
            Expr::MethodCall {
                receiver,
                name,
                args,
            } => {
                let receiver = self.eval_scoped(session, receiver, scope)?;
                let args = args
                    .iter()
                    .map(|argument| self.eval_scoped(session, argument, scope))
                    .collect::<Result<Vec<_>, _>>()?;
                relational::eval_method(receiver, name, args)
            }
            Expr::Collate { expr, .. } => self.eval_scoped(session, expr, scope),
            Expr::XmlValue {
                expr,
                path,
                data_type,
            } => {
                let value = self.eval_scoped(session, expr, scope)?;
                crate::xml::value(&value, path, *data_type)
            }
            Expr::IsNull { expr, negated } => {
                let value = self.eval_scoped(session, expr, scope)?;
                Ok(SqlValue::Bit(value.is_null() != *negated))
            }
            // Shapes the statement evaluator does not implement defer to the
            // relational evaluator, with the statement's row in scope when
            // there is one, so the procedural, DML and query surfaces agree.
            Expr::Between { .. }
            | Expr::InList { .. }
            | Expr::InSubquery { .. }
            | Expr::Like { .. }
            | Expr::Case { .. }
            | Expr::Subquery(_)
            | Expr::Exists { .. } => match scope {
                // A DML statement already holds the catalog write lock, so the
                // database comes from the scope rather than a new read lock.
                Some(scope) => relational::eval_row(
                    session,
                    scope.database,
                    expr,
                    scope.columns,
                    scope.values,
                    scope.qualifier,
                ),
                None => self.with_read_database(session, |session, database| {
                    relational::eval_statement(session, database, expr)
                }),
            },
        }
    }

    fn eval_global(&self, session: &Session, name: &str) -> Result<SqlValue, EngineError> {
        let upper = name.to_uppercase();
        Ok(match upper.as_str() {
            "VERSION" => SqlValue::String(version_string()),
            "SERVERNAME" => SqlValue::String("noelle".to_owned()),
            "TRANCOUNT" => SqlValue::Int(i32::try_from(session.transaction_count).unwrap_or(0)),
            "ROWCOUNT" => SqlValue::BigInt(i64::try_from(session.row_count).unwrap_or(0)),
            "IDENTITY" => SqlValue::Decimal(Decimal::from(session.last_identity)),
            "FETCH_STATUS" => SqlValue::Int(session.fetch_status),
            "DATEFIRST" => SqlValue::Int(7),
            "SPID" => SqlValue::Int(i32::try_from(session.id).unwrap_or(i32::MAX)),
            "LOCK_TIMEOUT" => SqlValue::Int(session.lock_timeout_ms()),
            "ERROR" => SqlValue::Int(0),
            _ => {
                return Err(EngineError::unsupported(format!("global @@{name}"), 1));
            }
        })
    }

    fn eval_function(
        &self,
        session: &Session,
        name: &str,
        args: &[Expr],
        scope: Option<&RowScope<'_>>,
    ) -> Result<SqlValue, EngineError> {
        let upper = name.to_uppercase();
        match upper.as_str() {
            "ISNULL" => {
                let first = self.eval_scoped(session, arg(args, 0)?, scope)?;
                if first.is_null() {
                    self.eval_scoped(session, arg(args, 1)?, scope)
                } else {
                    Ok(first)
                }
            }
            "COALESCE" => {
                for expr in args {
                    let value = self.eval_scoped(session, expr, scope)?;
                    if !value.is_null() {
                        return Ok(value);
                    }
                }
                Ok(SqlValue::Null)
            }
            "__IS_NULL" => {
                let value = self.eval_scoped(session, arg(args, 0)?, scope)?;
                Ok(SqlValue::Bit(value.is_null()))
            }
            "GETDATE" | "SYSDATETIME" => Ok(SqlValue::DateTime(session.now)),
            "NEWID" => {
                if session.function_depth > 0 {
                    return Err(EngineError::invalid_function_operator("NEWID", 1));
                }
                Ok(SqlValue::Guid(Uuid::new_v4()))
            }
            "DB_NAME" => Ok(SqlValue::String(session.database.clone())),
            "DB_ID" => {
                let name = match args.first() {
                    Some(argument) => self
                        .eval_scoped(session, argument, scope)?
                        .to_display_string(),
                    None => session.database.clone(),
                };
                Ok(SqlValue::Int(crate::catalog::metadata::database_id(&name)))
            }
            "SUSER_SNAME" | "SYSTEM_USER" => Ok(SqlValue::String(session.login.clone())),
            "USER_NAME" => Ok(SqlValue::String("dbo".to_owned())),
            "HOST_NAME" => Ok(SqlValue::String("noelle".to_owned())),
            "SCHEMA_NAME" => Ok(SqlValue::String("dbo".to_owned())),
            "DATEADD" => {
                let part = date_part_argument(arg(args, 0)?)
                    .ok_or_else(|| date_part_error(arg(args, 0).expect("checked argument")))?;
                let amount = self.eval_scoped(session, arg(args, 1)?, scope)?;
                let value = self.eval_scoped(session, arg(args, 2)?, scope)?;
                if amount.is_null() || value.is_null() {
                    return Ok(SqlValue::Null);
                }
                let amount = int_of(&amount).unwrap_or(0);
                let timestamp = crate::datetime::timestamp(&value)
                    .ok_or_else(|| conversion_error(&value, SqlType::DateTime))?;
                let shifted = crate::datetime::dateadd(part, i64::from(amount), timestamp)
                    .filter(|value| {
                        value.date()
                            <= NaiveDate::from_ymd_opt(9999, 12, 31).expect("9999-12-31 is valid")
                    })
                    .map(SqlValue::DateTime)
                    .ok_or_else(|| {
                        EngineError::new(
                            517,
                            16,
                            1,
                            "Adding a value to a 'datetime' column caused overflow.",
                            1,
                        )
                    })?;
                Ok(shifted)
            }
            "DATEDIFF" => {
                let part = date_part_argument(arg(args, 0)?)
                    .ok_or_else(|| date_part_error(arg(args, 0).expect("checked argument")))?;
                let start = self.eval_scoped(session, arg(args, 1)?, scope)?;
                let end = self.eval_scoped(session, arg(args, 2)?, scope)?;
                if start.is_null() || end.is_null() {
                    return Ok(SqlValue::Null);
                }
                let start = crate::datetime::timestamp(&start)
                    .ok_or_else(|| conversion_error(&start, SqlType::DateTime))?;
                let end = crate::datetime::timestamp(&end)
                    .ok_or_else(|| conversion_error(&end, SqlType::DateTime))?;
                Ok(
                    crate::datetime::datediff(part, start, end).map_or(SqlValue::Null, |value| {
                        SqlValue::Int(i32::try_from(value).unwrap_or(i32::MAX))
                    }),
                )
            }
            "DATEPART" => {
                let part = date_part_argument(arg(args, 0)?)
                    .ok_or_else(|| date_part_error(arg(args, 0).expect("checked argument")))?;
                let value = self.eval_scoped(session, arg(args, 1)?, scope)?;
                if value.is_null() {
                    return Ok(SqlValue::Null);
                }
                let timestamp = crate::datetime::timestamp(&value)
                    .ok_or_else(|| conversion_error(&value, SqlType::DateTime))?;
                Ok(
                    crate::datetime::datepart(part, timestamp).map_or(SqlValue::Null, |value| {
                        SqlValue::Int(i32::try_from(value).unwrap_or(i32::MAX))
                    }),
                )
            }
            "EOMONTH" => {
                let value = self.eval_scoped(session, arg(args, 0)?, scope)?;
                if value.is_null() {
                    return Ok(SqlValue::Null);
                }
                let timestamp = crate::datetime::timestamp(&value)
                    .ok_or_else(|| conversion_error(&value, SqlType::Date))?;
                let months = args
                    .get(1)
                    .map(|argument| self.eval_scoped(session, argument, scope))
                    .transpose()?
                    .and_then(|value| int_of(&value))
                    .unwrap_or(0);
                Ok(crate::datetime::eomonth(timestamp, i64::from(months))
                    .map_or(SqlValue::Null, SqlValue::Date))
            }
            "DATENAME" => {
                let part = date_part_argument(arg(args, 0)?)
                    .ok_or_else(|| date_part_error(arg(args, 0).expect("checked argument")))?;
                let value = self.eval_scoped(session, arg(args, 1)?, scope)?;
                if value.is_null() {
                    return Ok(SqlValue::Null);
                }
                let timestamp = crate::datetime::timestamp(&value)
                    .ok_or_else(|| conversion_error(&value, SqlType::DateTime))?;
                Ok(crate::datetime::datename(part, timestamp)
                    .map_or(SqlValue::Null, SqlValue::String))
            }
            "YEAR" | "MONTH" | "DAY" => {
                let value = self.eval_scoped(session, arg(args, 0)?, scope)?;
                if value.is_null() {
                    return Ok(SqlValue::Null);
                }
                let timestamp = crate::datetime::timestamp(&value)
                    .ok_or_else(|| conversion_error(&value, SqlType::DateTime))?;
                let part = if upper == "YEAR" {
                    crate::datetime::DatePart::Year
                } else if upper == "MONTH" {
                    crate::datetime::DatePart::Month
                } else {
                    crate::datetime::DatePart::Day
                };
                Ok(
                    crate::datetime::datepart(part, timestamp).map_or(SqlValue::Null, |value| {
                        SqlValue::Int(i32::try_from(value).unwrap_or(i32::MAX))
                    }),
                )
            }
            "CHAR" | "NCHAR" => {
                let code = self.eval_scoped(session, arg(args, 0)?, scope)?;
                if code.is_null() {
                    return Ok(SqlValue::Null);
                }
                Ok(relational::char_from_code(int_of(&code).unwrap_or(0))
                    .map_or(SqlValue::Null, SqlValue::String))
            }
            "ASCII" => {
                let value = self.eval_scoped(session, arg(args, 0)?, scope)?;
                if value.is_null() {
                    return Ok(SqlValue::Null);
                }
                let first = value.to_display_string().chars().next();
                Ok(first.map_or(SqlValue::Null, |character| {
                    SqlValue::Int(i32::from(u8::try_from(u32::from(character)).unwrap_or(0)))
                }))
            }
            "REVERSE" => {
                let value = self.eval_scoped(session, arg(args, 0)?, scope)?;
                if value.is_null() {
                    return Ok(SqlValue::Null);
                }
                Ok(SqlValue::String(
                    value.to_display_string().chars().rev().collect(),
                ))
            }
            "REPLICATE" => {
                let value = self.eval_scoped(session, arg(args, 0)?, scope)?;
                let count = self.eval_scoped(session, arg(args, 1)?, scope)?;
                if value.is_null() || count.is_null() {
                    return Ok(SqlValue::Null);
                }
                Ok(SqlValue::String(relational::text_repeat(
                    &value.to_display_string(),
                    int_of(&count).unwrap_or(0),
                )))
            }
            "SPACE" => {
                let count = self.eval_scoped(session, arg(args, 0)?, scope)?;
                if count.is_null() {
                    return Ok(SqlValue::Null);
                }
                Ok(SqlValue::String(relational::text_repeat(
                    " ",
                    int_of(&count).unwrap_or(0),
                )))
            }
            "DATALENGTH" => {
                // Outside a query the operand's declared type is not known;
                // a string counts one byte per character.
                let value = self.eval_scoped(session, arg(args, 0)?, scope)?;
                Ok(relational::data_length(&value, false))
            }
            "ISNUMERIC" => {
                let value = self.eval_scoped(session, arg(args, 0)?, scope)?;
                if value.is_null() {
                    return Ok(SqlValue::Null);
                }
                let numeric = value.to_display_string().trim().parse::<f64>().is_ok();
                Ok(SqlValue::Bit(numeric))
            }
            "QUOTENAME" => {
                let value = self.eval_scoped(session, arg(args, 0)?, scope)?;
                if value.is_null() {
                    return Ok(SqlValue::Null);
                }
                Ok(SqlValue::String(format!("[{}]", value.to_display_string())))
            }
            "REPLACE" => {
                let text = self.eval_scoped(session, arg(args, 0)?, scope)?;
                let find = self.eval_scoped(session, arg(args, 1)?, scope)?;
                let replacement = self.eval_scoped(session, arg(args, 2)?, scope)?;
                if text.is_null() || find.is_null() || replacement.is_null() {
                    return Ok(SqlValue::Null);
                }
                Ok(SqlValue::String(relational::text_replace(
                    &text.to_display_string(),
                    &find.to_display_string(),
                    &replacement.to_display_string(),
                )))
            }
            "STUFF" => {
                let text = self.eval_scoped(session, arg(args, 0)?, scope)?;
                let start = self.eval_scoped(session, arg(args, 1)?, scope)?;
                let length = self.eval_scoped(session, arg(args, 2)?, scope)?;
                let replacement = self.eval_scoped(session, arg(args, 3)?, scope)?;
                if text.is_null() || start.is_null() || length.is_null() || replacement.is_null() {
                    return Ok(SqlValue::Null);
                }
                let start = int_of(&start).unwrap_or(0);
                let length = int_of(&length).unwrap_or(0);
                Ok(relational::text_stuff(
                    &text.to_display_string(),
                    start,
                    length,
                    &replacement.to_display_string(),
                )
                .map_or(SqlValue::Null, SqlValue::String))
            }
            "CHARINDEX" => {
                let find = self.eval_scoped(session, arg(args, 0)?, scope)?;
                let text = self.eval_scoped(session, arg(args, 1)?, scope)?;
                let start = match args.get(2) {
                    Some(argument) => self.eval_scoped(session, argument, scope)?,
                    None => SqlValue::Int(1),
                };
                if find.is_null() || text.is_null() || start.is_null() {
                    return Ok(SqlValue::Null);
                }
                let start = int_of(&start).unwrap_or(1);
                Ok(relational::text_charindex(
                    &find.to_display_string(),
                    &text.to_display_string(),
                    start,
                )
                .map_or(SqlValue::Null, SqlValue::Int))
            }
            "LEFT" | "RIGHT" => {
                let value = self.eval_scoped(session, arg(args, 0)?, scope)?;
                let count = self.eval_scoped(session, arg(args, 1)?, scope)?;
                if value.is_null() || count.is_null() {
                    return Ok(SqlValue::Null);
                }
                let count = int_of(&count).unwrap_or(0);
                if count < 0 {
                    return Err(EngineError::new(
                        536,
                        16,
                        1,
                        "Invalid length parameter passed to the left or substring function.",
                        1,
                    ));
                }
                let text = value.to_display_string();
                let count = usize::try_from(count).unwrap_or(usize::MAX);
                let kept: String = if upper == "LEFT" {
                    text.chars().take(count).collect()
                } else {
                    let skip = text.chars().count().saturating_sub(count);
                    text.chars().skip(skip).collect()
                };
                Ok(SqlValue::String(kept))
            }
            "NULLIF" => {
                let first = self.eval_scoped(session, arg(args, 0)?, scope)?;
                let second = self.eval_scoped(session, arg(args, 1)?, scope)?;
                if first.is_null() {
                    return Ok(SqlValue::Null);
                }
                match compare_values(&first, &second) {
                    Some(Ordering::Equal) => Ok(SqlValue::Null),
                    _ => Ok(first),
                }
            }
            "CONTEXT_INFO" => Ok(session.context_info.clone().unwrap_or(SqlValue::Null)),
            "OBJECT_NAME" => {
                let id = self.eval_scoped(session, arg(args, 0)?, scope)?;
                if id.is_null() {
                    return Ok(SqlValue::Null);
                }
                let id = int_of(&id).unwrap_or(0);
                Ok(self
                    .with_metadata_database(session, scope, |database| {
                        crate::catalog::metadata::object_name(database, id)
                    })
                    .flatten()
                    .map_or(SqlValue::Null, SqlValue::String))
            }
            "SCOPE_IDENTITY" => Ok(SqlValue::Decimal(Decimal::from(session.last_identity))),
            "IDENT_CURRENT" => {
                let name = self
                    .eval_scoped(session, arg(args, 0)?, scope)?
                    .to_display_string();
                Ok(self
                    .with_metadata_database(session, scope, |database| {
                        let table = database.table(&name)?;
                        let index = table.identity_column()?;
                        table.current_identity(index)
                    })
                    .flatten()
                    .map_or(SqlValue::Null, |value| {
                        SqlValue::Decimal(Decimal::from(value))
                    }))
            }
            "UPDATE" => {
                let column = arg(args, 0)?;
                let column = match column {
                    Expr::Identifier(name) => name.clone(),
                    other => other.display_name(),
                };
                Ok(SqlValue::Bit(
                    session
                        .trigger_updated_columns
                        .contains(&normalize(&column)),
                ))
            }
            "CONCAT_WS" => {
                let separator = self
                    .eval_scoped(session, arg(args, 0)?, scope)?
                    .to_display_string();
                let mut text = String::new();
                let mut first = true;
                for argument in args.iter().skip(1) {
                    let value = self.eval_scoped(session, argument, scope)?;
                    if value.is_null() {
                        continue;
                    }
                    if !first {
                        text.push_str(&separator);
                    }
                    first = false;
                    text.push_str(&value.to_display_string());
                }
                Ok(SqlValue::String(text))
            }
            "FORMAT" => {
                if args.len() > 3 {
                    return Err(EngineError::new(
                        174,
                        15,
                        1,
                        "The format function requires 2 to 3 arguments.",
                        1,
                    ));
                }
                let value = self.eval_scoped(session, arg(args, 0)?, scope)?;
                let format = self.eval_scoped(session, arg(args, 1)?, scope)?;
                let culture = args
                    .get(2)
                    .map(|expr| self.eval_scoped(session, expr, scope))
                    .transpose()?;
                crate::format::format_value(&value, &format, culture.as_ref())
            }
            "CONCAT" => {
                let mut text = String::new();
                for argument in args {
                    let value = self.eval_scoped(session, argument, scope)?;
                    if !value.is_null() {
                        text.push_str(&value.to_display_string());
                    }
                }
                Ok(SqlValue::String(text))
            }
            "SERVERPROPERTY" => {
                let property = self
                    .eval_scoped(session, arg(args, 0)?, scope)?
                    .to_display_string();
                let value = match property.to_ascii_lowercase().as_str() {
                    "instancedefaultbackuppath" | "instancedefaultdatapath" => {
                        "/var/opt/mssql/data/".to_owned()
                    }
                    "servername" | "machinename" => "noelle".to_owned(),
                    "productversion" => "16.0.1000.6".to_owned(),
                    "productlevel" => "RTM".to_owned(),
                    "edition" => "Developer Edition (64-bit)".to_owned(),
                    "engineedition" => "3".to_owned(),
                    _ => return Ok(SqlValue::Null),
                };
                Ok(SqlValue::String(value))
            }
            "OBJECT_ID" => {
                let object = self.eval_scoped(session, arg(args, 0)?, scope)?;
                let object = object.to_display_string();
                let object_id = self
                    .with_metadata_database(session, scope, |database| {
                        crate::catalog::metadata::object_id(database, &object)
                    })
                    .flatten();
                // A temp table has no catalog id; it exists for the session
                // that made it, which is what the truthiness check needs.
                Ok(object_id
                    .or_else(|| session.temp_table(&object).map(|_| i32::MAX))
                    .map_or(SqlValue::Null, SqlValue::Int))
            }
            "COL_LENGTH" => {
                let table = self.eval_scoped(session, arg(args, 0)?, scope)?;
                let column = self.eval_scoped(session, arg(args, 1)?, scope)?;
                let (table, column) = (table.to_display_string(), column.to_display_string());
                Ok(self
                    .with_metadata_database(session, scope, |database| {
                        crate::catalog::metadata::column_length(database, &table, &column)
                    })
                    .flatten()
                    .map_or(SqlValue::Null, SqlValue::Int))
            }
            "LEN" => {
                let value = self.eval_scoped(session, arg(args, 0)?, scope)?;
                Ok(match value {
                    SqlValue::Null => SqlValue::Null,
                    other => SqlValue::Int(
                        i32::try_from(
                            other
                                .to_display_string()
                                .trim_end_matches(' ')
                                .chars()
                                .count(),
                        )
                        .unwrap_or(0),
                    ),
                })
            }
            "LTRIM" | "RTRIM" | "TRIM" | "UPPER" | "LOWER" => {
                let value = self.eval_scoped(session, arg(args, 0)?, scope)?;
                Ok(match value {
                    SqlValue::Null => SqlValue::Null,
                    other => {
                        let text = other.to_display_string();
                        SqlValue::String(match upper.as_str() {
                            "LTRIM" => text.trim_start().to_owned(),
                            "RTRIM" => text.trim_end().to_owned(),
                            "TRIM" => text.trim().to_owned(),
                            "UPPER" => text.to_uppercase(),
                            _ => text.to_lowercase(),
                        })
                    }
                })
            }
            "ABS" => {
                let value = self.eval_scoped(session, arg(args, 0)?, scope)?;
                Ok(match value {
                    SqlValue::Null => SqlValue::Null,
                    SqlValue::TinyInt(value) => SqlValue::TinyInt(value),
                    SqlValue::SmallInt(value) => SqlValue::SmallInt(value.saturating_abs()),
                    SqlValue::Int(value) => SqlValue::Int(value.saturating_abs()),
                    SqlValue::BigInt(value) => SqlValue::BigInt(value.saturating_abs()),
                    SqlValue::Money(value) => {
                        SqlValue::Money(noelle_types::Money(value.0.saturating_abs()))
                    }
                    SqlValue::Decimal(value) => SqlValue::Decimal(value.abs()),
                    SqlValue::Real(value) => SqlValue::Real(value.abs()),
                    SqlValue::Float(value) => SqlValue::Float(value.abs()),
                    other => other,
                })
            }
            "SUBSTRING" => {
                let value = self.eval_scoped(session, arg(args, 0)?, scope)?;
                if value.is_null() {
                    return Ok(SqlValue::Null);
                }
                let start = int_of(&self.eval_scoped(session, arg(args, 1)?, scope)?).unwrap_or(0);
                let length = int_of(&self.eval_scoped(session, arg(args, 2)?, scope)?).unwrap_or(0);
                if length < 0 || start > i32::MAX - length {
                    return Err(EngineError::new(
                        537,
                        16,
                        3,
                        "Invalid length parameter passed to the LEFT or SUBSTRING function.",
                        1,
                    ));
                }
                let text: Vec<char> = value.to_display_string().chars().collect();
                let start = i64::from(start);
                let length = i64::from(length);
                let begin = (start - 1).max(0).min(text.len() as i64);
                let remaining = (start + length - 1 - begin).max(0);
                let kept: String = text
                    .into_iter()
                    .skip(usize::try_from(begin).unwrap_or(0))
                    .take(usize::try_from(remaining).unwrap_or(0))
                    .collect();
                Ok(SqlValue::String(kept))
            }
            "COUNT" => Ok(SqlValue::Int(i32::try_from(args.len()).unwrap_or(0))),
            "ERROR_MESSAGE" => Ok(match &session.error_info {
                Some(error) => SqlValue::String(error.message.clone()),
                None => SqlValue::Null,
            }),
            "ERROR_NUMBER" => Ok(session.error_info.as_ref().map_or(SqlValue::Null, |error| {
                SqlValue::Int(i32::try_from(error.number).unwrap_or(i32::MAX))
            })),
            "ERROR_SEVERITY" => Ok(session.error_info.as_ref().map_or(SqlValue::Null, |error| {
                SqlValue::Int(i32::from(error.severity))
            })),
            "ERROR_STATE" => Ok(session.error_info.as_ref().map_or(SqlValue::Null, |error| {
                SqlValue::Int(i32::from(error.state))
            })),
            "ERROR_LINE" => Ok(session.error_info.as_ref().map_or(SqlValue::Null, |error| {
                SqlValue::Int(i32::try_from(error.line).unwrap_or(i32::MAX))
            })),
            "XACT_STATE" => Ok(SqlValue::SmallInt(session.xact_state())),
            other => {
                let routine = self
                    .with_metadata_database(session, scope, |database| {
                        database.routine(other).cloned()
                    })
                    .flatten();
                match routine {
                    Some(routine)
                        if routine.kind == crate::catalog::RoutineKind::ScalarFunction =>
                    {
                        self.call_scalar_function(session, &routine, args, scope)
                    }
                    // The query evaluator has the full built-in surface; its
                    // arguments are evaluated here, where the row scope is.
                    _ => {
                        let mut values = Vec::with_capacity(args.len());
                        for argument in args {
                            values.push(Expr::Literal(self.eval_scoped(session, argument, scope)?));
                        }
                        let call = Expr::Function {
                            name: other.to_owned(),
                            args: values,
                            distinct: false,
                            over: None,
                            within_group: Vec::new(),
                        };
                        self.with_metadata_database(session, scope, |database| {
                            relational::eval_row(session, database, &call, &[], &[], "")
                        })
                        .unwrap_or_else(|| {
                            Err(EngineError::unsupported(format!("function {other}()"), 1))
                        })
                    }
                }
            }
        }
    }

    /// Runs `f` against the database a scalar expression sees. A statement
    /// that is already mutating the catalog carries the database in its
    /// [`RowScope`]; taking a read lock while the write lock is held would
    /// deadlock on the same thread.
    fn with_metadata_database<T>(
        &self,
        session: &Session,
        scope: Option<&RowScope<'_>>,
        f: impl FnOnce(&Database) -> T,
    ) -> Option<T> {
        match scope {
            Some(scope) => Some(f(scope.database)),
            None => {
                let catalog = self.catalog();
                catalog.database(&session.database).map(f)
            }
        }
    }

    /// Evaluates a scalar user-defined function (single- or multi-statement).
    ///
    /// The parameters and local variables live in a session of their own, so a
    /// function cannot see or change the caller's variables or mutate base
    /// tables — matching SQL Server's rules.
    fn call_scalar_function(
        &self,
        session: &Session,
        routine: &crate::catalog::Routine,
        args: &[Expr],
        scope: Option<&RowScope<'_>>,
    ) -> Result<SqlValue, EngineError> {
        let mut evaluated = Vec::with_capacity(args.len());
        for argument in args {
            evaluated.push(self.eval_scoped(session, argument, scope)?);
        }
        self.with_metadata_database(session, scope, |database| {
            relational::eval_scalar_function(session, database, routine, &evaluated)
        })
        .unwrap_or_else(|| Err(EngineError::unknown_database(&session.database, 1)))
    }

    fn coerce(&self, value: SqlValue, target: SqlType) -> Result<SqlValue, EngineError> {
        // `datetime` holds 1/300 s and `smalldatetime` whole minutes: the
        // stored value rounds, not only its rendering, so a comparison sees
        // `02:59:59.999` as `03:00:00.000` as SQL Server does.
        Ok(match self.coerce_value(value, target)? {
            SqlValue::DateTime(datetime) if target == SqlType::DateTime => {
                SqlValue::DateTime(crate::datetime::round_datetime(datetime))
            }
            SqlValue::DateTime(datetime) if target == SqlType::SmallDateTime => {
                SqlValue::DateTime(crate::datetime::round_smalldatetime(datetime))
            }
            other => other,
        })
    }

    fn coerce_value(&self, value: SqlValue, target: SqlType) -> Result<SqlValue, EngineError> {
        if value.is_null() {
            return Ok(SqlValue::Null);
        }
        match target {
            SqlType::TinyInt => numeric_to_i64(&value)
                .and_then(|number| u8::try_from(number).ok())
                .map(SqlValue::TinyInt)
                .ok_or_else(|| conversion_error(&value, target)),
            SqlType::SmallInt => numeric_to_i64(&value)
                .and_then(|number| i16::try_from(number).ok())
                .map(SqlValue::SmallInt)
                .ok_or_else(|| conversion_error(&value, target)),
            SqlType::Int => numeric_to_i64(&value)
                .and_then(|number| i32::try_from(number).ok())
                .map(SqlValue::Int)
                .ok_or_else(|| conversion_error(&value, target)),
            SqlType::BigInt => numeric_to_i64(&value)
                .map(SqlValue::BigInt)
                .ok_or_else(|| conversion_error(&value, target)),
            SqlType::Bit => value
                .as_sql_bool()
                .map(SqlValue::Bit)
                .ok_or_else(|| conversion_error(&value, target)),
            // `numeric(p, s)` also has to fit its precision; that check lives
            // with the other coercions.
            SqlType::Decimal { .. } => relational::coerce(value, target),
            SqlType::Money | SqlType::SmallMoney => numeric_to_decimal(&value)
                .map(|decimal| SqlValue::Money(noelle_types::Money::from_decimal(decimal)))
                .ok_or_else(|| conversion_error(&value, target)),
            SqlType::Float => numeric_to_f64(&value)
                .map(SqlValue::Float)
                .ok_or_else(|| conversion_error(&value, target)),
            SqlType::Real => numeric_to_f64(&value)
                .map(|number| SqlValue::Real(number as f32))
                .ok_or_else(|| conversion_error(&value, target)),
            SqlType::Date => match value {
                SqlValue::Date(date) => Ok(SqlValue::Date(date)),
                SqlValue::DateTime(datetime) => Ok(SqlValue::Date(datetime.date())),
                SqlValue::String(text) => parse_date(&text)
                    .map(SqlValue::Date)
                    .ok_or_else(|| conversion_error(&SqlValue::String(text), target)),
                other => Err(conversion_error(&other, target)),
            },
            SqlType::Time { .. } => match value {
                SqlValue::Time(time) => Ok(SqlValue::Time(time)),
                SqlValue::DateTime(datetime) => Ok(SqlValue::Time(datetime.time())),
                SqlValue::String(text) => crate::datetime::parse_time(&text)
                    .map(SqlValue::Time)
                    .ok_or_else(|| conversion_error(&SqlValue::String(text), target)),
                other => Err(conversion_error(&other, target)),
            },
            SqlType::DateTime | SqlType::SmallDateTime | SqlType::DateTime2 { .. } => {
                let source_name = value
                    .data_type()
                    .map_or_else(|| "NULL".to_owned(), |data_type| data_type.display_name());
                let source_text = value.to_display_string();
                let converted = match value {
                    SqlValue::DateTime(datetime) => Ok(SqlValue::DateTime(datetime)),
                    // An integer counts days from 1900-01-01, as SQL Server converts it.
                    SqlValue::TinyInt(days) => Ok(SqlValue::DateTime(
                        NaiveDate::from_ymd_opt(1900, 1, 1)
                            .and_then(|date| {
                                date.checked_add_days(chrono::Days::new(u64::from(days)))
                            })
                            .and_then(|date| date.and_hms_opt(0, 0, 0))
                            .ok_or_else(|| conversion_error(&SqlValue::TinyInt(days), target))?,
                    )),
                    SqlValue::SmallInt(days) => Ok(SqlValue::DateTime(
                        NaiveDate::from_ymd_opt(1900, 1, 1)
                            .and_then(|date| {
                                date.checked_add_days(chrono::Days::new(u64::try_from(days).ok()?))
                            })
                            .and_then(|date| date.and_hms_opt(0, 0, 0))
                            .ok_or_else(|| conversion_error(&SqlValue::SmallInt(days), target))?,
                    )),
                    SqlValue::Int(days) => Ok(SqlValue::DateTime(
                        NaiveDate::from_ymd_opt(1900, 1, 1)
                            .and_then(|date| {
                                date.checked_add_days(chrono::Days::new(u64::try_from(days).ok()?))
                            })
                            .and_then(|date| date.and_hms_opt(0, 0, 0))
                            .ok_or_else(|| conversion_error(&SqlValue::Int(days), target))?,
                    )),
                    SqlValue::Date(date) => Ok(SqlValue::DateTime(
                        date.and_time(NaiveTime::from_hms_opt(0, 0, 0).expect("midnight is valid")),
                    )),
                    SqlValue::Time(time) => Ok(SqlValue::DateTime(
                        NaiveDate::from_ymd_opt(1900, 1, 1)
                            .expect("1900-01-01 is a valid date")
                            .and_time(time),
                    )),
                    SqlValue::String(text) => parse_datetime(&text)
                        .map(SqlValue::DateTime)
                        .ok_or_else(|| conversion_error(&SqlValue::String(text), target)),
                    ref other => Err(conversion_error(other, target)),
                };
                match converted {
                    Ok(SqlValue::DateTime(datetime))
                        if !crate::datetime::in_storage_range(datetime, target) =>
                    {
                        Err(out_of_range_error(&source_name, &source_text, target))
                    }
                    other => other,
                }
            }
            SqlType::UniqueIdentifier => match value {
                SqlValue::Guid(uuid) => Ok(SqlValue::Guid(uuid)),
                SqlValue::String(text) => Uuid::parse_str(&text)
                    .map(SqlValue::Guid)
                    .map_err(|_| conversion_error(&SqlValue::String(text), target)),
                other => Err(conversion_error(&other, target)),
            },
            SqlType::Char { length } | SqlType::NChar { length } => {
                // `char(n)` is space padded on the way in; clients read the
                // padding back, and procedures compare padded values. Excess
                // trailing spaces are trimmed, as SQL Server's assignment is.
                let mut text = value.to_display_string();
                let width = usize::from(length);
                let trimmed = text.trim_end_matches(' ');
                if trimmed.chars().count() <= width {
                    text = trimmed.to_owned();
                    let current = text.chars().count();
                    text.push_str(&" ".repeat(width - current));
                }
                Ok(SqlValue::String(text))
            }
            SqlType::VarChar { .. } | SqlType::NVarChar { .. } => {
                Ok(SqlValue::String(value.to_display_string()))
            }
            SqlType::Xml => Ok(SqlValue::Xml(value.to_display_string())),
            SqlType::Geography => match value {
                SqlValue::Geography { .. } => Ok(value),
                other => Err(conversion_error(&other, target)),
            },
            SqlType::Binary { .. } | SqlType::VarBinary { .. } => match value {
                SqlValue::Binary(bytes) => Ok(SqlValue::Binary(bytes)),
                // An integer converts to its big-endian bytes, matching the
                // query evaluator: CAST(1 AS varbinary(128)) is 0x00000001.
                SqlValue::TinyInt(number) => Ok(SqlValue::Binary(vec![number])),
                SqlValue::SmallInt(number) => Ok(SqlValue::Binary(number.to_be_bytes().to_vec())),
                SqlValue::Int(number) => Ok(SqlValue::Binary(number.to_be_bytes().to_vec())),
                SqlValue::BigInt(number) => Ok(SqlValue::Binary(number.to_be_bytes().to_vec())),
                SqlValue::String(text) | SqlValue::Xml(text) => Ok(SqlValue::Binary(
                    text.chars()
                        .map(|character| character as u32 as u8)
                        .collect(),
                )),
                other => Err(conversion_error(&other, target)),
            },
        }
    }
}

struct Mutation {
    rows: Vec<Vec<SqlValue>>,
    affected: usize,
    output: Option<ResultSet>,
    /// Rows the statement inserted (new versions for `UPDATE`).
    inserted: Vec<Vec<SqlValue>>,
    /// Rows the statement removed (old versions for `UPDATE`).
    deleted: Vec<Vec<SqlValue>>,
    /// Session variables the statement set, such as the chained
    /// `SET @sequencial = sequencial = …` form. Applied by the caller, which
    /// owns the session mutably once the write lock is released.
    variables: Vec<(String, SqlValue)>,
}

struct MergeMutation {
    rows: Vec<Vec<SqlValue>>,
    affected: usize,
    output: Option<ResultSet>,
    inserted: Vec<Vec<SqlValue>>,
    updated_before: Vec<Vec<SqlValue>>,
    updated_after: Vec<Vec<SqlValue>>,
    deleted: Vec<Vec<SqlValue>>,
    updated_columns: std::collections::BTreeSet<String>,
}

struct MergeOutputEntry {
    action: &'static str,
    inserted: Option<Vec<SqlValue>>,
    deleted: Option<Vec<SqlValue>>,
    source_idx: Option<usize>,
}

/// SQL Server's nesting limit for procedures, functions, triggers and views.
const MAX_TRIGGER_NESTING: usize = 32;

/// Builds the one-row `inserted`/`deleted` relation a trigger body sees.
///
/// The corpus assumes one-row sets; a multi-row statement exposes its first
/// affected row, which is the documented arbitrary row.
/// The `inserted` or `deleted` table a trigger sees: every row the firing
/// statement affected, as SQL Server passes them.
fn trigger_relation(
    name: &str,
    schema: &str,
    columns: &[TableColumn],
    rows: &[Vec<SqlValue>],
) -> Table {
    let mut relation = Table::new(schema.to_owned(), name, columns.to_vec());
    relation.rows = rows.to_vec();
    relation
}

fn restore_relation(tables: &mut BTreeMap<String, Table>, name: &str, previous: Option<Table>) {
    match previous {
        Some(table) => {
            tables.insert(name.to_owned(), table);
        }
        None => {
            tables.remove(name);
        }
    }
}

struct RowScope<'a> {
    columns: &'a [TableColumn],
    values: &'a [SqlValue],
    /// The table's name, which qualifies its columns in the scope.
    qualifier: &'a str,
    /// The database the statement runs against. A DML statement already holds
    /// the catalog write lock, so the evaluator must not take a read lock.
    database: &'a Database,
    inserted: Option<(&'a [TableColumn], &'a [SqlValue])>,
    deleted: Option<(&'a [TableColumn], &'a [SqlValue])>,
}

struct Resolver<'a> {
    catalog: Option<&'a Catalog>,
    temp: Option<&'a BTreeMap<String, Table>>,
    database: &'a str,
}

impl<'a> Resolver<'a> {
    fn table(&self, name: &str) -> Option<&'a Table> {
        if is_temp_name(name) {
            return self.temp.and_then(|tables| tables.get(&temp_key(name)));
        }
        let catalog = self.catalog?;
        catalog
            .database(self.database)
            .and_then(|database| database.table(name))
    }

    fn tables(&self) -> Vec<&'a Table> {
        let mut tables = Vec::new();
        if let Some(catalog) = self.catalog
            && let Some(database) = catalog.database(self.database)
        {
            tables.extend(database.tables.values().map(Arc::as_ref));
        }
        if let Some(temp) = self.temp {
            tables.extend(temp.values());
        }
        tables
    }
}

fn is_temp_name(name: &str) -> bool {
    normalize(resolve_name(name)).starts_with('#')
}

fn temp_key(name: &str) -> String {
    normalize(resolve_name(name))
}

/// A `@name` table reference. A T-SQL identifier can never start with `@`, so
/// the sigil alone tells a table variable from a base or temp table.
pub(crate) fn is_table_variable(name: &str) -> bool {
    normalize(resolve_name(name)).starts_with('@')
}

fn table_variable_key(name: &str) -> String {
    let name = normalize(resolve_name(name));
    if name.starts_with('@') {
        name
    } else {
        format!("@{name}")
    }
}

/// Whether a statement writes to the transaction log, and therefore must be
/// rejected once the transaction is doomed. Reads, session state and control
/// flow stay allowed; table variables live in the session and do not
/// participate in the transaction, so DML on them is the one mutation that
/// remains legal.
fn statement_writes_log(statement: &Statement) -> bool {
    match statement {
        Statement::Select(query) => query.select().is_some_and(|select| select.into.is_some()),
        Statement::SelectAssign(_)
        | Statement::Declare { .. }
        | Statement::DeclareTable(_)
        | Statement::DeclareCursor { .. }
        | Statement::OpenCursor { .. }
        | Statement::CloseCursor { .. }
        | Statement::DeallocateCursor { .. }
        | Statement::Fetch { .. }
        | Statement::Exec(_)
        | Statement::ExecDynamic { .. }
        | Statement::SetOption { .. }
        | Statement::SetVariable { .. }
        | Statement::Use(_)
        | Statement::If { .. }
        | Statement::While { .. }
        | Statement::Block(_)
        | Statement::TryCatch { .. }
        | Statement::Break
        | Statement::Continue
        | Statement::WaitFor { .. }
        | Statement::Return(_)
        | Statement::Print(_)
        | Statement::Raiserror { .. }
        | Statement::Throw(_)
        | Statement::BeginTransaction
        | Statement::CommitTransaction
        | Statement::RollbackTransaction
        | Statement::RollbackSavepoint(_)
        | Statement::SaveTransaction(_)
        | Statement::Kill(_)
        | Statement::SetTruncationWarnings(_)
        | Statement::NoOp
        | Statement::BatchSeparator => false,
        Statement::Insert(insert) => !is_table_variable(&insert.table),
        Statement::Update(update) => !is_table_variable(&update.table),
        Statement::Delete(delete) => !is_table_variable(&delete.table),
        Statement::Merge(merge) => !is_table_variable(&merge.target),
        _ => true,
    }
}

/// The error a DML statement gets when its target is not visible. A table
/// variable has its own message: SQL Server says "Must declare the table
/// variable" rather than "Invalid object name".
/// Builds the shape of a table variable from `INSERT INTO @t (a, b) VALUES …`
/// when the declaration named a table type the catalog does not carry.
fn table_variable_from_insert(insert: &Insert) -> Result<Table, EngineError> {
    let InsertSource::Values(rows) = &insert.source else {
        return Err(missing_table(&insert.table, 1));
    };
    let mut columns = Vec::with_capacity(insert.columns.len());
    for (index, name) in insert.columns.iter().enumerate() {
        let inferred = rows
            .iter()
            .filter_map(|row| row.get(index))
            .find_map(|expr| match expr {
                Expr::Literal(value) => value.data_type(),
                _ => None,
            });
        let data_type = match inferred {
            Some(SqlType::TinyInt | SqlType::SmallInt | SqlType::Int | SqlType::BigInt)
            | Some(SqlType::Decimal { .. }) => SqlType::Decimal {
                precision: 18,
                scale: 0,
            },
            Some(data_type) => data_type,
            None => SqlType::NVarChar {
                length: noelle_types::MAX_LENGTH,
            },
        };
        columns.push(TableColumn::nullable(name.clone(), data_type));
    }
    Ok(Table::new("dbo", insert.table.clone(), columns))
}

/// The lock-table key of a base table: `database.schema.table`, lowercased.
pub(crate) fn table_lock_key(database: &str, table: &Table) -> String {
    format!(
        "{}.{}",
        normalize(database),
        table.qualified_name().to_lowercase()
    )
}

/// The positions of `table`'s primary-key columns.
pub(crate) fn primary_key_positions(table: &Table) -> Option<Vec<usize>> {
    table
        .primary_key
        .as_ref()?
        .columns
        .iter()
        .map(|column| table.column_index(column))
        .collect()
}

/// The row-lock key of `row`: its primary-key values.
pub(crate) fn row_lock_key(row: &[SqlValue], indices: &[usize]) -> String {
    let values: Vec<SqlValue> = indices
        .iter()
        .map(|index| row.get(*index).cloned().unwrap_or(SqlValue::Null))
        .collect();
    crate::locks::row_key(&values)
}

/// One key part. Strings compare case-insensitively under the default
/// collation, so their lock keys do too.
pub(crate) fn lock_key_part(value: &SqlValue) -> String {
    match value {
        SqlValue::String(text) => text.to_lowercase(),
        other => format!("{other:?}"),
    }
}

/// An `sp_getapplock`/`sp_releaseapplock` argument by name, or by its
/// position when the caller passed it positionally.
fn app_lock_argument(
    arguments: &[ProcedureArgument],
    name: &str,
    position: usize,
) -> Option<String> {
    let named = arguments.iter().find(|argument| {
        argument
            .name
            .as_deref()
            .is_some_and(|given| given.trim_start_matches('@').eq_ignore_ascii_case(name))
    });
    let argument = named.or_else(|| {
        arguments
            .get(position)
            .filter(|argument| argument.name.is_none())
    })?;
    argument
        .value
        .as_ref()
        .filter(|value| !matches!(value, SqlValue::Null))
        .map(SqlValue::to_display_string)
}

/// Time per statement shape, collected when `NOELLE_PROFILE` is set and
/// logged after each top-level request, slowest first.
pub(crate) mod profile {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::sync::OnceLock;
    use std::time::Duration;

    use super::{Statement, statement_kind};

    pub(crate) fn enabled() -> bool {
        static ENABLED: OnceLock<bool> = OnceLock::new();
        *ENABLED.get_or_init(|| std::env::var_os("NOELLE_PROFILE").is_some())
    }

    thread_local! {
        static TOTALS: RefCell<HashMap<String, (u32, Duration)>> = RefCell::new(HashMap::new());
    }

    pub(super) fn record(statement: &Statement, elapsed: Duration) {
        if !enabled() || matches!(statement, Statement::Exec(_)) {
            return;
        }
        TOTALS.with(|totals| {
            let mut totals = totals.borrow_mut();
            let entry = totals.entry(statement_kind(statement)).or_default();
            entry.0 += 1;
            entry.1 += elapsed;
        });
    }

    pub(super) fn record_condition(condition: &super::Expr, elapsed: Duration) {
        if !enabled() {
            return;
        }
        let label: String = format!("condition {condition:?}")
            .chars()
            .take(160)
            .collect();
        TOTALS.with(|totals| {
            let mut totals = totals.borrow_mut();
            let entry = totals.entry(label).or_default();
            entry.0 += 1;
            entry.1 += elapsed;
        });
    }

    /// Time inside one query operator (a join, an `APPLY`, a CTE), inclusive
    /// of the operators nested in it.
    pub(crate) fn record_operator(label: impl FnOnce() -> String, elapsed: Duration) {
        if !enabled() {
            return;
        }
        TOTALS.with(|totals| {
            let mut totals = totals.borrow_mut();
            let entry = totals.entry(format!("op {}", label())).or_default();
            entry.0 += 1;
            entry.1 += elapsed;
        });
    }

    pub(crate) fn start() -> Option<std::time::Instant> {
        enabled().then(std::time::Instant::now)
    }

    pub(crate) fn finish(timer: Option<std::time::Instant>, phase: &str, rows: usize) {
        if let Some(timer) = timer {
            record_operator(|| format!("{phase} rows={rows}"), timer.elapsed());
        }
    }

    pub(super) fn report() {
        if !enabled() {
            return;
        }
        let mut rows: Vec<(String, (u32, Duration))> =
            TOTALS.with(|totals| totals.borrow_mut().drain().collect());
        if rows.is_empty() {
            return;
        }
        rows.sort_by_key(|row| std::cmp::Reverse(row.1.1));
        for (statement, (count, total)) in rows.into_iter().take(16) {
            tracing::info!(count, milliseconds = total.as_millis(), microseconds = total.as_micros(), %statement, "profile");
        }
    }
}

/// A short label for a statement in diagnostics.
fn statement_kind(statement: &Statement) -> String {
    let text = format!("{statement:?}");
    text.chars().take(160).collect()
}

fn missing_table(name: &str, line: u32) -> EngineError {
    if is_table_variable(name) {
        EngineError::undeclared_table_variable(name, line)
    } else {
        EngineError::invalid_object(name, line)
    }
}

fn lookup(columns: &[TableColumn], values: &[SqlValue], name: &str) -> Option<SqlValue> {
    let name = name.rsplit('.').next().unwrap_or(name);
    columns
        .iter()
        .position(|column| column.name.eq_ignore_ascii_case(name))
        .and_then(|index| values.get(index).cloned())
}

fn invalid_column(name: &str) -> EngineError {
    EngineError::new(207, 16, 1, format!("Invalid column name '{name}'."), 1)
}

/// Splits an `UPDATE`'s assignments into column assignments and the session
/// variables that take a column's new value.
///
/// `SET @sequencial = sequencial = sequencial + 1` is T-SQL's chained form: the
/// column is incremented and the variable receives the new value. The IR keeps
/// it as an assignment to `@sequencial` whose value is the comparison-shaped
/// pair, so it is unpacked here.
type UpdateAssignments<'a> = (Vec<(usize, &'a Expr)>, Vec<(String, String)>);

fn split_update_assignments<'a>(
    table: &Table,
    update: &'a Update,
) -> Result<UpdateAssignments<'a>, EngineError> {
    let mut assignments = Vec::with_capacity(update.assignments.len());
    let mut variables = Vec::new();
    for assignment in &update.assignments {
        if assignment.target.starts_with('@') {
            if let Expr::Binary {
                op: BinaryOp::Equal,
                left,
                right,
            } = &assignment.value
                && let Expr::Identifier(column) = left.as_ref()
            {
                let index = table
                    .column_index(column)
                    .ok_or_else(|| invalid_column(column))?;
                assignments.push((index, right.as_ref()));
                variables.push((assignment.target.clone(), column.clone()));
            }
            continue;
        }
        // `UPDATE t SET t.column = …`: the assignment may qualify the column
        // with the target's alias.
        let target = assignment
            .target
            .rsplit('.')
            .next()
            .unwrap_or(&assignment.target);
        let index = table
            .column_index(target)
            .ok_or_else(|| invalid_column(target))?;
        if table.columns[index].identity.is_some() {
            return Err(EngineError::identity_update(&table.columns[index].name, 1));
        }
        assignments.push((index, &assignment.value));
    }
    Ok((assignments, variables))
}

/// A single-row view is sufficient only when no assignment can change
/// uniqueness and the comparison needs no cross-family conversion.
fn scoped_update_position(session: &Session, table: &Table, update: &Update) -> Option<usize> {
    if !update.from.is_empty()
        || !table.uniques.is_empty()
        || table.indexes.iter().any(|index| index.unique)
    {
        return None;
    }
    let Expr::Binary {
        op: BinaryOp::Equal,
        left,
        right,
    } = update.selection.as_ref()?
    else {
        return None;
    };
    let Expr::Identifier(name) = left.as_ref() else {
        return None;
    };
    let [key] = table.primary_key.as_ref()?.columns.as_slice() else {
        return None;
    };
    let column = table.column_index(name)?;
    if table.column_index(key)? != column
        || !matches!(
            table.columns[column].data_type,
            SqlType::Int | SqlType::BigInt
        )
        || split_update_assignments(table, update)
            .ok()?
            .0
            .iter()
            .any(|(i, _)| *i == column)
    {
        return None;
    }
    let value = match right.as_ref() {
        Expr::Literal(value) => value,
        Expr::Variable(name) => session.variable(name)?,
        _ => return None,
    };
    if !matches!(value, SqlValue::Int(_) | SqlValue::BigInt(_)) {
        return None;
    }
    table.primary_position(value)
}

/// The table an `UPDATE` targets: the name itself, or the table an alias in
/// the `FROM` clause stands for.
fn update_target(update: &Update) -> String {
    for item in &update.from {
        if let TableFactor::Table { name, alias, .. } = &item.relation {
            let matches = normalize(name) == normalize(&update.table)
                || alias
                    .as_deref()
                    .is_some_and(|alias| normalize(alias) == normalize(&update.table));
            if matches {
                return resolve_name(name).to_owned();
            }
        }
    }
    update.table.clone()
}

fn is_default_keyword(expr: &Expr) -> bool {
    matches!(expr, Expr::Identifier(name) if name.eq_ignore_ascii_case("DEFAULT"))
}

fn insert_targets(table: &Table, insert: &Insert) -> Result<Vec<usize>, EngineError> {
    let identity = table.identity_column();
    if insert.columns.is_empty() {
        return Ok((0..table.columns.len())
            .filter(|index| Some(*index) != identity)
            .collect());
    }
    let mut targets = Vec::with_capacity(insert.columns.len());
    for name in &insert.columns {
        let index = table
            .column_index(name)
            .ok_or_else(|| invalid_column(name))?;
        if targets.contains(&index) {
            return Err(duplicate_column(&table.columns[index].name, &table.name));
        }
        targets.push(index);
    }
    Ok(targets)
}

/// The date part a `DATEADD`/`DATEDIFF`/`DATEPART` argument spells.
fn date_part_argument(expr: &Expr) -> Option<crate::datetime::DatePart> {
    match expr {
        Expr::Identifier(name) => crate::datetime::DatePart::parse(name),
        Expr::Literal(SqlValue::String(name)) => crate::datetime::DatePart::parse(name),
        _ => None,
    }
}

fn date_part_error(expr: &Expr) -> EngineError {
    EngineError::new(
        155,
        15,
        1,
        format!(
            "'{}' is not a recognized datepart option.",
            expr.display_name()
        ),
        1,
    )
}

fn duplicate_column(column: &str, table: &str) -> EngineError {
    EngineError::new(
        2705,
        16,
        1,
        format!(
            "Column names in each table must be unique. Column name '{column}' in table \
             '{table}' is specified more than once."
        ),
        1,
    )
}

fn key_constraints(table: &Table) -> Vec<(&KeyConstraint, &'static str)> {
    let mut constraints = Vec::new();
    if let Some(primary) = &table.primary_key {
        constraints.push((primary, "PRIMARY KEY"));
    }
    for unique in &table.uniques {
        constraints.push((unique, "UNIQUE"));
    }
    constraints
}

/// Each foreign key's parent key set, by the key's position in the child
/// table, built on its first use in a statement.
type ParentKeys = HashMap<usize, HashSet<Vec<String>>>;

/// The positions of `columns` in `table`, `None` when one is missing (such a
/// key never collides).
fn key_columns(table: &Table, columns: &[String]) -> Option<Vec<usize>> {
    columns
        .iter()
        .map(|column| table.column_index(column))
        .collect()
}

/// A row's key under `columns`, equal for two rows when they collide: NULLs
/// equal each other, as in SQL Server's unique index, and values compare as
/// `=` does.
fn key_tuple(row: &[SqlValue], columns: &[usize]) -> Vec<String> {
    columns
        .iter()
        .map(|index| relational::value_key(&row[*index]))
        .collect()
}

/// Narrow a simple MERGE equality to candidate target positions. Resolve
/// against the combined fields just like ON, and never guess at conversions
/// for mixed VALUES, ambiguous names, or more complex predicates.
struct MergeIndex {
    source_column: usize,
    positions: HashMap<Decimal, Vec<usize>>,
}

impl MergeIndex {
    fn build(
        on: &Expr,
        combined: &relational::Relation,
        table: &Table,
        source: &relational::Relation,
    ) -> Option<Self> {
        let Expr::Binary {
            op: BinaryOp::Equal,
            left,
            right,
        } = on
        else {
            return None;
        };
        let position = |expr: &Expr| match expr {
            Expr::CompoundIdentifier(parts) if parts.len() == 2 => combined
                .field_index(Some(&parts[0]), &parts[1])
                .ok()
                .flatten(),
            _ => None,
        };
        let (a, b) = (position(left)?, position(right)?);
        let width = table.columns.len();
        let target_column = a.min(b);
        let source_column = a.max(b).checked_sub(width)?;
        if target_column >= width
            || source.rows.iter().any(|row| {
                row.get(source_column)
                    .is_none_or(|v| !v.is_null() && exact_numeric(v).is_none())
            })
        {
            return None;
        }
        let mut positions = HashMap::<Decimal, Vec<usize>>::new();
        for (index, row) in table.rows.iter().enumerate() {
            let value = row.get(target_column)?;
            if !value.is_null() {
                positions
                    .entry(exact_numeric(value)?)
                    .or_default()
                    .push(index);
            }
        }
        Some(Self {
            source_column,
            positions,
        })
    }

    fn candidates(&self, row: &[SqlValue]) -> &[usize] {
        exact_numeric(&row[self.source_column])
            .and_then(|key| self.positions.get(&key))
            .map_or(&[], Vec::as_slice)
    }
}

/// Joined UPDATE/DELETE project the target's own columns back out of the
/// join. Both sides therefore have the same column types. Unlike a UNIQUE
/// key, a tuple containing NULL must never match. Keep the executor's string
/// equality (including numeric strings), not the GROUP BY collation.
#[derive(Eq, Hash, PartialEq)]
pub(crate) enum TargetPart {
    Exact(Decimal),
    Approx(u64),
    Text(String),
    Date(NaiveDate),
    DateTime(NaiveDateTime),
    Guid(Uuid),
    Binary(Vec<u8>),
}

pub(crate) fn target_key<'a>(
    values: impl Iterator<Item = &'a SqlValue>,
) -> Option<Vec<TargetPart>> {
    values
        .map(|value| {
            if let Some(number) = exact_numeric(value) {
                return Some(TargetPart::Exact(number));
            }
            if let Some(number) = numeric_to_f64(value) {
                // NaN is unequal even to itself; signed zeros compare equal.
                return (!number.is_nan())
                    .then(|| TargetPart::Approx(if number == 0.0 { 0 } else { number.to_bits() }));
            }
            match value {
                SqlValue::String(text) => {
                    Some(TargetPart::Text(text.trim_end_matches(' ').to_lowercase()))
                }
                SqlValue::Xml(text) => Some(TargetPart::Text(text.to_lowercase())),
                SqlValue::Date(date) => Some(TargetPart::Date(*date)),
                SqlValue::DateTime(dt) => Some(TargetPart::DateTime(*dt)),
                SqlValue::Guid(id) => Some(TargetPart::Guid(*id)),
                SqlValue::Binary(bytes) => Some(TargetPart::Binary(bytes.clone())),
                // Other pairs do not compare equal in compare_values.
                _ => None,
            }
        })
        .collect()
}

fn target_positions(table: &Table, columns: &[usize]) -> HashMap<Vec<TargetPart>, usize> {
    let mut positions = HashMap::with_capacity(table.rows.len());
    for (index, row) in table.rows.iter().enumerate() {
        if let Some(key) = target_key(columns.iter().map(|i| &row[*i])) {
            // Keyless INSTEAD OF targets historically pick the first match.
            positions.entry(key).or_insert(index);
        }
    }
    positions
}

/// The first row `checked` selects whose key another row of `rows` shares.
fn first_duplicate(
    table: &Table,
    columns: &[String],
    rows: &[Vec<SqlValue>],
    checked: impl Fn(usize) -> bool,
) -> Option<usize> {
    let columns = key_columns(table, columns)?;
    let keys: Vec<Vec<String>> = rows.iter().map(|row| key_tuple(row, &columns)).collect();
    let mut counts: HashMap<&[String], usize> = HashMap::with_capacity(keys.len());
    for key in &keys {
        *counts.entry(key.as_slice()).or_default() += 1;
    }
    (0..rows.len()).find(|index| checked(*index) && counts[keys[*index].as_slice()] > 1)
}

fn duplicate_key(
    table: &Table,
    constraint: &KeyConstraint,
    kind: &str,
    row: &[SqlValue],
) -> EngineError {
    let key = constraint
        .columns
        .iter()
        .filter_map(|column| table.column_index(column))
        .map(|index| row[index].to_display_string())
        .collect::<Vec<_>>()
        .join(", ");
    EngineError::duplicate_key(
        constraint.name.as_deref().unwrap_or(""),
        kind,
        &format!("dbo.{}", table.name),
        &key,
        1,
    )
}

fn duplicate_index_key(table: &Table, index: &Index, row: &[SqlValue]) -> EngineError {
    let key = index
        .columns
        .iter()
        .filter_map(|column| table.column_index(column))
        .map(|index| row[index].to_display_string())
        .collect::<Vec<_>>()
        .join(", ");
    EngineError::duplicate_index_key(&index.name, &format!("dbo.{}", table.name), &key, 1)
}

fn check_width(
    value: &SqlValue,
    column: &TableColumn,
    table: &str,
    verbose: bool,
) -> Result<(), EngineError> {
    let too_wide = match (value, column.data_type) {
        (SqlValue::String(text), SqlType::Char { length }) => {
            // Assignment trims trailing spaces, so `char(10)` value `'1'`
            // fits a `char(3)` column. CP1252 is a single-byte code page, so
            // accented Latin-1 characters are 1 byte each, not their UTF-8 len.
            length != noelle_types::MAX_LENGTH
                && text.trim_end_matches(' ').chars().count() > usize::from(length)
        }
        // Trailing spaces that do not fit are dropped without an error, for
        // the variable-length types too.
        (SqlValue::String(text), SqlType::VarChar { length }) => {
            length != noelle_types::MAX_LENGTH
                && text.trim_end_matches(' ').chars().count() > usize::from(length)
        }
        (SqlValue::String(text), SqlType::NChar { length }) => {
            length != noelle_types::MAX_LENGTH
                && text.trim_end_matches(' ').encode_utf16().count() > usize::from(length)
        }
        (SqlValue::String(text), SqlType::NVarChar { length }) => {
            length != noelle_types::MAX_LENGTH
                && text.trim_end_matches(' ').encode_utf16().count() > usize::from(length)
        }
        (SqlValue::Binary(bytes), SqlType::VarBinary { length } | SqlType::Binary { length }) => {
            length != noelle_types::MAX_LENGTH && bytes.len() > usize::from(length)
        }
        _ => false,
    };
    if too_wide {
        return Err(EngineError::truncation(
            &column.name,
            table,
            &value.to_display_string(),
            1,
            verbose,
        ));
    }
    Ok(())
}

fn table_columns_from_result(result: &ResultSet) -> Vec<TableColumn> {
    result
        .columns
        .iter()
        .map(|column| TableColumn {
            name: column.name.clone(),
            declared_numeric: false,
            data_type: column.data_type,
            is_numeric: false,
            nullable: true,
            identity: None,
            default: None,
            default_constraint: None,
        })
        .collect()
}

fn output_columns(items: &[SelectItem], table: &Table) -> Vec<Column> {
    let mut columns = Vec::new();
    for item in items {
        match &item.expr {
            Expr::Star => columns.extend(table.result_columns()),
            Expr::QualifiedWildcard(_) => columns.extend(table.result_columns()),
            expr => {
                let name = item.alias.clone().unwrap_or_else(|| output_name(expr));
                let data_type = match expr {
                    Expr::Identifier(_) | Expr::CompoundIdentifier(_) => {
                        let last = match expr {
                            Expr::Identifier(name) => name.as_str(),
                            Expr::CompoundIdentifier(parts) => {
                                parts.last().map_or("", String::as_str)
                            }
                            _ => "",
                        };
                        table.column_index(last).map_or_else(
                            || static_type(expr, Some(table)),
                            |index| table.columns[index].data_type,
                        )
                    }
                    _ => static_type(expr, Some(table)),
                };
                columns.push(Column::nullable(name, data_type));
            }
        }
    }
    columns
}

fn output_name(expr: &Expr) -> String {
    match expr {
        Expr::Identifier(name) => name.clone(),
        Expr::CompoundIdentifier(parts) => {
            parts.last().cloned().unwrap_or_else(|| expr.display_name())
        }
        // `SELECT @x` names its column "" in SQL Server.
        Expr::Variable(_) | Expr::Global(_) => String::new(),
        _ => expr.display_name(),
    }
}

fn static_type(expr: &Expr, table: Option<&Table>) -> SqlType {
    match expr {
        Expr::Literal(value) => value.data_type().unwrap_or(SqlType::Int),
        Expr::Identifier(name) => table
            .and_then(|table| table.column_index(name))
            .map_or(SqlType::Int, |index| {
                table.expect("checked").columns[index].data_type
            }),
        Expr::CompoundIdentifier(parts) => table
            .and_then(|table| table.column_index(parts.last().map_or("", String::as_str)))
            .map_or(SqlType::Int, |index| {
                table.expect("checked").columns[index].data_type
            }),
        Expr::Cast { data_type, .. } => *data_type,
        Expr::GeographyPoint { .. } => SqlType::Geography,
        Expr::NextValueFor(_) => SqlType::BigInt,
        Expr::MethodCall { name, .. } => match name.to_uppercase().as_str() {
            "STDISTANCE" => SqlType::Float,
            _ => SqlType::Int,
        },
        Expr::Collate { expr, .. } => static_type(expr, table),
        Expr::XmlValue { data_type, .. } => *data_type,
        Expr::Unary { op, .. } => match op {
            UnaryOp::Not => SqlType::Bit,
            UnaryOp::Negate => SqlType::Decimal {
                precision: 18,
                scale: 0,
            },
        },
        Expr::Binary { op, .. } => match op {
            BinaryOp::Equal
            | BinaryOp::NotEqual
            | BinaryOp::Less
            | BinaryOp::LessOrEqual
            | BinaryOp::Greater
            | BinaryOp::GreaterOrEqual
            | BinaryOp::And
            | BinaryOp::Or => SqlType::Bit,
            _ => SqlType::Decimal {
                precision: 18,
                scale: 0,
            },
        },
        Expr::Function { name, .. } => match name.to_uppercase().as_str() {
            "GETDATE" | "SYSDATETIME" => SqlType::DateTime,
            "NEWID" => SqlType::UniqueIdentifier,
            "LEN" | "COUNT" => SqlType::Int,
            "CONCAT" | "LEFT" | "RIGHT" | "REPLACE" | "STUFF" => SqlType::NVarChar {
                length: noelle_types::MAX_LENGTH,
            },
            "CONTEXT_INFO" => SqlType::VarBinary {
                length: noelle_types::MAX_LENGTH,
            },
            "UPDATE" => SqlType::Bit,
            "OBJECT_NAME" => SqlType::NVarChar { length: 128 },
            "IDENT_CURRENT" => SqlType::Decimal {
                precision: 38,
                scale: 0,
            },
            "CHARINDEX" | "ASCII" | "DATALENGTH" | "ISNUMERIC" | "DATEDIFF" | "DATEPART"
            | "YEAR" | "MONTH" | "DAY" => SqlType::Int,
            "QUOTENAME" => SqlType::NVarChar { length: 258 },
            "DATEADD" => SqlType::DateTime2 { scale: 3 },
            "DATENAME" => SqlType::NVarChar { length: 30 },
            "FORMAT" => SqlType::NVarChar { length: 4000 },
            "CHAR" | "NCHAR" | "REVERSE" | "REPLICATE" | "SPACE" => SqlType::NVarChar {
                length: noelle_types::MAX_LENGTH,
            },
            _ => SqlType::Int,
        },
        Expr::IsNull { .. }
        | Expr::Between { .. }
        | Expr::InList { .. }
        | Expr::InSubquery { .. }
        | Expr::Like { .. } => SqlType::Bit,
        _ => SqlType::Int,
    }
}

fn arg(args: &[Expr], index: usize) -> Result<&Expr, EngineError> {
    args.get(index).ok_or_else(|| {
        EngineError::new(
            174,
            15,
            1,
            "The function requires more arguments than were supplied.",
            1,
        )
    })
}

fn must_declare(name: &str) -> EngineError {
    EngineError::new(
        137,
        15,
        2,
        format!("Must declare the scalar variable \"@{name}\"."),
        1,
    )
}

fn cursor_does_not_exist(name: &str) -> EngineError {
    EngineError::new(16_916, 16, 1, format!("Cursor '{name}' does not exist."), 1)
}

fn too_many_arguments(procedure: &ir::Procedure) -> EngineError {
    EngineError::new(
        8144,
        16,
        2,
        format!(
            "Procedure or function {} has too many arguments specified.",
            procedure.qualified_name()
        ),
        1,
    )
}

/// Keep commas inside types such as decimal(18, 2) in the declaration.
fn sp_executesql_parameters(declaration: &str) -> Vec<(String, bool)> {
    let mut depth = 0_usize;
    declaration
        .split(|c| match c {
            '(' => {
                depth += 1;
                false
            }
            ')' => {
                depth = depth.saturating_sub(1);
                false
            }
            _ => c == ',' && depth == 0,
        })
        .filter_map(|part| {
            let mut words = part.trim().strip_prefix('@')?.split_whitespace();
            let name = normalize(words.next()?);
            let output = words.next_back().is_some_and(|word| {
                word.eq_ignore_ascii_case("out") || word.eq_ignore_ascii_case("output")
            });
            Some((name, output))
        })
        .collect()
}

fn int_of(value: &SqlValue) -> Option<i32> {
    numeric_to_i64(value).and_then(|number| i32::try_from(number).ok())
}

/// Equality under the server collation: strings compare case-insensitively.
pub(crate) fn values_equal(left: &SqlValue, right: &SqlValue) -> bool {
    compare_values(left, right) == Some(Ordering::Equal)
}

fn eval_binary(op: BinaryOp, left: SqlValue, right: SqlValue) -> Result<SqlValue, EngineError> {
    match op {
        BinaryOp::And => Ok(match (left.as_sql_bool(), right.as_sql_bool()) {
            (Some(false), _) | (_, Some(false)) => SqlValue::Bit(false),
            (Some(true), Some(true)) => SqlValue::Bit(true),
            _ => SqlValue::Null,
        }),
        BinaryOp::Or => Ok(match (left.as_sql_bool(), right.as_sql_bool()) {
            (Some(true), _) | (_, Some(true)) => SqlValue::Bit(true),
            (Some(false), Some(false)) => SqlValue::Bit(false),
            _ => SqlValue::Null,
        }),
        BinaryOp::Equal
        | BinaryOp::NotEqual
        | BinaryOp::Less
        | BinaryOp::LessOrEqual
        | BinaryOp::Greater
        | BinaryOp::GreaterOrEqual => compare(op, &left, &right),
        BinaryOp::Add if is_stringy(&left) || is_stringy(&right) => {
            if left.is_null() || right.is_null() {
                return Ok(SqlValue::Null);
            }
            Ok(SqlValue::String(format!(
                "{}{}",
                left.to_display_string(),
                right.to_display_string()
            )))
        }
        BinaryOp::Add
        | BinaryOp::Subtract
        | BinaryOp::Multiply
        | BinaryOp::Divide
        | BinaryOp::Modulo => relational::arithmetic(op, left, right),
    }
}

fn is_stringy(value: &SqlValue) -> bool {
    matches!(
        value,
        SqlValue::String(_) | SqlValue::Xml(_) | SqlValue::Guid(_)
    )
}

fn compare(op: BinaryOp, left: &SqlValue, right: &SqlValue) -> Result<SqlValue, EngineError> {
    if left.is_null() || right.is_null() {
        return Ok(SqlValue::Null);
    }
    relational::validate_numeric_string_compare(left, right)?;
    let ordering = compare_values(left, right);
    let Some(ordering) = ordering else {
        return Ok(SqlValue::Null);
    };
    let matches = match op {
        BinaryOp::Equal => ordering == Ordering::Equal,
        BinaryOp::NotEqual => ordering != Ordering::Equal,
        BinaryOp::Less => ordering == Ordering::Less,
        BinaryOp::LessOrEqual => ordering != Ordering::Greater,
        BinaryOp::Greater => ordering == Ordering::Greater,
        BinaryOp::GreaterOrEqual => ordering != Ordering::Less,
        _ => false,
    };
    Ok(SqlValue::Bit(matches))
}

fn compare_values(left: &SqlValue, right: &SqlValue) -> Option<Ordering> {
    if let (SqlValue::Null, _) | (_, SqlValue::Null) = (left, right) {
        return None;
    }
    // Exact numerics compare exactly, as SQL Server does, and without the
    // float conversion.
    if let (Some(left), Some(right)) = (exact_numeric(left), exact_numeric(right)) {
        return Some(left.cmp(&right));
    }
    if let (Some(left), Some(right)) = (numeric_to_f64(left), numeric_to_f64(right)) {
        return left.partial_cmp(&right);
    }
    if let (SqlValue::String(left), SqlValue::String(right)) = (left, right) {
        // SQL Server's default collation ignores trailing spaces in
        // comparisons; `char` values are padded, literals usually are not.
        return Some(
            left.trim_end_matches(' ')
                .to_lowercase()
                .cmp(&right.trim_end_matches(' ').to_lowercase()),
        );
    }
    if let (SqlValue::Date(left), SqlValue::Date(right)) = (left, right) {
        return Some(left.cmp(right));
    }
    if let (SqlValue::DateTime(left), SqlValue::DateTime(right)) = (left, right) {
        return Some(left.cmp(right));
    }
    if let (SqlValue::Date(left), SqlValue::String(right))
    | (SqlValue::String(right), SqlValue::Date(left)) = (left, right)
    {
        return parse_date(right).map(|right| left.cmp(&right));
    }
    if let (SqlValue::DateTime(left), SqlValue::String(right))
    | (SqlValue::String(right), SqlValue::DateTime(left)) = (left, right)
    {
        return parse_datetime(right).map(|right| left.cmp(&right));
    }
    if let (SqlValue::Time(left), SqlValue::String(right))
    | (SqlValue::String(right), SqlValue::Time(left)) = (left, right)
    {
        return crate::datetime::parse_time(right).map(|right| left.cmp(&right));
    }
    if let (SqlValue::Bit(left), SqlValue::Bit(right)) = (left, right) {
        return Some(left.cmp(right));
    }
    if let (SqlValue::Guid(left), SqlValue::Guid(right)) = (left, right) {
        return Some(left.cmp(right));
    }
    if let (SqlValue::Binary(left), SqlValue::Binary(right)) = (left, right) {
        return Some(left.cmp(right));
    }
    if let (SqlValue::Xml(left), SqlValue::Xml(right))
    | (SqlValue::String(left), SqlValue::Xml(right))
    | (SqlValue::Xml(left), SqlValue::String(right)) = (left, right)
    {
        return Some(left.to_lowercase().cmp(&right.to_lowercase()));
    }
    None
}

fn type_mismatch(value: &SqlValue) -> EngineError {
    EngineError::new(
        245,
        16,
        1,
        format!(
            "Conversion failed when converting the value '{}' to a numeric type.",
            value.to_display_string()
        ),
        1,
    )
}

fn out_of_range_error(source: &str, value: &str, target: SqlType) -> EngineError {
    let _ = value;
    EngineError::new(
        242,
        16,
        1,
        format!(
            "The conversion of a {source} data type to a {} data type resulted in an out-of-range value.",
            target.display_name()
        ),
        1,
    )
}

fn conversion_error(value: &SqlValue, target: SqlType) -> EngineError {
    EngineError::new(
        245,
        16,
        1,
        format!(
            "Conversion failed when converting the {} value '{}' to data type {}.",
            value
                .data_type()
                .map_or_else(|| "NULL".to_owned(), |data_type| data_type.display_name()),
            value.to_display_string(),
            target.display_name()
        ),
        1,
    )
}

fn numeric_to_i64(value: &SqlValue) -> Option<i64> {
    match value {
        SqlValue::TinyInt(value) => Some(i64::from(*value)),
        SqlValue::SmallInt(value) => Some(i64::from(*value)),
        SqlValue::Int(value) => Some(i64::from(*value)),
        SqlValue::BigInt(value) => Some(*value),
        SqlValue::Bit(value) => Some(i64::from(*value)),
        SqlValue::Decimal(value) => value.trunc().to_string().parse().ok(),
        SqlValue::Money(value) => Some(value.0 / 10_000),
        SqlValue::Float(value) => Some(*value as i64),
        SqlValue::Real(value) => Some(f64::from(*value) as i64),
        SqlValue::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

fn numeric_to_f64(value: &SqlValue) -> Option<f64> {
    match value {
        SqlValue::TinyInt(value) => Some(f64::from(*value)),
        SqlValue::SmallInt(value) => Some(f64::from(*value)),
        SqlValue::Int(value) => Some(f64::from(*value)),
        SqlValue::BigInt(value) => Some(*value as f64),
        SqlValue::Bit(value) => Some(if *value { 1.0 } else { 0.0 }),
        SqlValue::Decimal(value) => value.to_string().parse().ok(),
        SqlValue::Money(value) => Some(value.0 as f64 / 10_000.0),
        SqlValue::Float(value) => Some(*value),
        SqlValue::Real(value) => Some(f64::from(*value)),
        SqlValue::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

/// An exact numeric value (integer, bit, decimal, money) as a decimal.
fn exact_numeric(value: &SqlValue) -> Option<Decimal> {
    match value {
        SqlValue::TinyInt(value) => Some(Decimal::from(*value)),
        SqlValue::SmallInt(value) => Some(Decimal::from(*value)),
        SqlValue::Int(value) => Some(Decimal::from(*value)),
        SqlValue::BigInt(value) => Some(Decimal::from(*value)),
        SqlValue::Bit(value) => Some(Decimal::from(u8::from(*value))),
        SqlValue::Decimal(value) => Some(*value),
        SqlValue::Money(value) => Some(value.to_decimal()),
        _ => None,
    }
}

fn numeric_to_decimal(value: &SqlValue) -> Option<Decimal> {
    match value {
        SqlValue::TinyInt(value) => Some(Decimal::from(*value)),
        SqlValue::SmallInt(value) => Some(Decimal::from(*value)),
        SqlValue::Int(value) => Some(Decimal::from(*value)),
        SqlValue::BigInt(value) => Some(Decimal::from(*value)),
        SqlValue::Bit(value) => Some(Decimal::from(u8::from(*value))),
        SqlValue::Decimal(value) => Some(*value),
        SqlValue::Money(value) => Some(value.to_decimal()),
        SqlValue::Float(value) => Decimal::from_str_exact(&value.to_string()).ok(),
        SqlValue::Real(value) => Decimal::from_str_exact(&value.to_string()).ok(),
        SqlValue::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

fn parse_date(text: &str) -> Option<NaiveDate> {
    crate::datetime::parse_date(text)
}

fn parse_datetime(text: &str) -> Option<NaiveDateTime> {
    crate::datetime::parse_timestamp(text)
}

/// `@@VERSION`. It names noelle, not Microsoft's product, but keeps the
/// "SQL Server 2022" text and the `16.0.1000.6` build that version parsers
/// read; `SERVERPROPERTY('ProductVersion')` and LOGINACK report the same build.
pub(crate) fn version_string() -> String {
    format!(
        "noelle {} (SQL Server 2022 compatible) - 16.0.1000.6 (X64)\n\t\
         A fast, ARM-ready, in-memory SQL Server-compatible database for tests",
        env!("CARGO_PKG_VERSION")
    )
}

enum BackupSource {
    Native(Vec<u8>),
    Legacy(String),
}
impl Engine {
    fn resolve_backup_logical_name(&self, path: &str) -> Result<BackupSource, EngineError> {
        if let Some(snapshot) = self
            .backups
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&normalize(path))
        {
            return Ok(BackupSource::Legacy(snapshot.name.clone()));
        }
        let disk_path = std::path::Path::new(path);
        if disk_path.is_file() {
            let bytes = crate::backup::read(disk_path)?;
            if is_binary_bak_magic(&bytes)
                || disk_path
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("bak"))
            {
                return Ok(BackupSource::Native(bytes));
            }
        }
        if disk_path.is_file() || companion_sql_path(disk_path).is_some() {
            let stem = disk_path
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("database");
            return Ok(BackupSource::Legacy(stem.to_owned()));
        }
        Err(backup_not_found(path))
    }
}

fn backup_not_found(path: &str) -> EngineError {
    EngineError::new(
        3201,
        16,
        1,
        format!(
            "Cannot open backup device '{path}'. Operating system error 2(The system cannot find the file specified.)."
        ),
        1,
    )
}

fn companion_sql_path(disk_path: &std::path::Path) -> Option<std::path::PathBuf> {
    let with_sql_ext = disk_path.with_extension("sql");
    if with_sql_ext != disk_path && with_sql_ext.is_file() {
        return Some(with_sql_ext);
    }
    let mut appended = disk_path.as_os_str().to_os_string();
    appended.push(".sql");
    let appended_path = std::path::PathBuf::from(appended);
    if appended_path.is_file() {
        return Some(appended_path);
    }
    None
}

fn is_binary_bak_magic(bytes: &[u8]) -> bool {
    bytes.starts_with(b"MSSQLBAK") || bytes.starts_with(b"TAPE")
}

enum DiskRestore {
    Script(String),
    Native(Vec<u8>),
}
fn read_disk_restore(path: &str) -> Result<DiskRestore, EngineError> {
    let disk_path = std::path::Path::new(path);
    if disk_path.is_file() {
        let bytes = crate::backup::read(disk_path)?;
        if is_binary_bak_magic(&bytes)
            || disk_path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("bak"))
        {
            return Ok(DiskRestore::Native(bytes));
        }
        return String::from_utf8(bytes)
            .map(DiskRestore::Script)
            .map_err(|_| EngineError::unsupported("native database restore", 1));
    }
    if let Some(companion) = companion_sql_path(disk_path) {
        return std::fs::read_to_string(&companion)
            .map(DiskRestore::Script)
            .map_err(|_| backup_not_found(path));
    }
    Err(backup_not_found(path))
}

/// `-2147483648` negated, and its siblings: SQL Server reports an arithmetic
/// overflow rather than wrapping.
fn arithmetic_overflow() -> EngineError {
    EngineError::new(
        8115,
        16,
        1,
        "Arithmetic overflow error converting expression to data type int.",
        1,
    )
}
#[cfg(test)]
mod tests {
    use super::*;

    fn session() -> Session {
        Session::new("demo", "sa")
    }

    #[test]
    fn select_literals_and_arithmetic() {
        let engine = Engine::new();
        let outcome = engine.execute(&mut session(), "SELECT 1 + 2 AS total, 'a' + 'b' AS text");
        assert!(outcome.error.is_none());
        let result = &outcome.result_sets[0];
        assert_eq!(result.columns[0].name, "total");
        assert_eq!(result.rows[0][0], SqlValue::Int(3));
        assert_eq!(result.rows[0][1], SqlValue::String("ab".to_owned()));
    }

    #[test]
    fn divide_by_zero_is_msg_8134() {
        let engine = Engine::new();
        let outcome = engine.execute(&mut session(), "SELECT 1 / 0");
        assert_eq!(outcome.error.unwrap().number, 8134);
    }

    #[test]
    fn set_variable_and_print() {
        let engine = Engine::new();
        let outcome = engine.execute(
            &mut session(),
            "DECLARE @x int = 4\nSET @x = @x * 2\nPRINT @x",
        );
        assert!(outcome.error.is_none());
        assert_eq!(outcome.infos[0].message, "8");
    }

    #[test]
    fn raiserror_above_severity_ten_is_an_error() {
        let engine = Engine::new();
        let outcome = engine.execute(&mut session(), "RAISERROR('boom', 16, 1)");
        let error = outcome.error.unwrap();
        assert_eq!(error.number, 50_000);
        assert_eq!(error.message, "boom");
    }

    #[test]
    fn unknown_procedure_is_msg_2812() {
        let engine = Engine::new();
        let outcome = engine.execute(&mut session(), "EXEC p_does_not_exist");
        assert_eq!(outcome.error.unwrap().number, 2812);
    }

    #[test]
    fn version_global_is_a_sql_server_version() {
        let engine = Engine::new();
        let outcome = engine.execute(&mut session(), "SELECT @@VERSION AS v");
        let value = &outcome.result_sets[0].rows[0][0];
        assert!(value.to_display_string().contains("SQL Server 2022"));
        assert!(value.to_display_string().starts_with("noelle "));
        assert!(!value.to_display_string().contains("Microsoft"));
    }

    #[test]
    fn server_name_property_matches_servername_global() {
        let engine = Engine::new();
        let outcome = engine.execute(
            &mut session(),
            "SELECT CAST(SERVERPROPERTY('ServerName') AS nvarchar(128)), \
             CAST(SERVERPROPERTY('MachineName') AS nvarchar(128)), @@SERVERNAME",
        );
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        assert_eq!(
            outcome.result_sets[0].rows[0],
            vec![
                SqlValue::String("noelle".to_owned()),
                SqlValue::String("noelle".to_owned()),
                SqlValue::String("noelle".to_owned()),
            ]
        );
    }

    #[test]
    fn string_concat_propagates_null() {
        let engine = Engine::new();
        let outcome = engine.execute(&mut session(), "SELECT 'a' + NULL");
        assert_eq!(outcome.result_sets[0].rows[0][0], SqlValue::Null);
    }

    #[test]
    fn cast_truncates_to_integer() {
        let engine = Engine::new();
        let outcome = engine.execute(&mut session(), "SELECT CAST(1.9 AS int)");
        assert_eq!(outcome.result_sets[0].rows[0][0], SqlValue::Int(1));
    }

    #[test]
    fn nocount_is_recorded() {
        let mut session = session();
        let engine = Engine::new();
        assert!(
            engine
                .execute(&mut session, "SET NOCOUNT ON")
                .error
                .is_none()
        );
        assert!(session.no_count);
    }

    #[test]
    fn missing_table_is_msg_208() {
        let engine = Engine::new();
        let outcome = engine.execute(&mut session(), "SELECT 1 FROM airport");
        assert_eq!(outcome.error.unwrap().number, 208);
    }

    #[test]
    fn missing_rollback_is_msg_3903() {
        let engine = Engine::new();
        let outcome = engine.execute(&mut session(), "ROLLBACK");
        assert_eq!(outcome.error.unwrap().number, 3903);
    }
}
