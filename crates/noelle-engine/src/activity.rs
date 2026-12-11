//! Requests currently running, which `sys.dm_exec_requests` reports.
//!
//! The registry is process-wide because the DMV is a server view: any session
//! that runs the query sees requests from every other session. Only statements
//! that can run for a noticeable time (`WAITFOR`) register; everything else is
//! too fast for a polling client to observe.
//!
//! One server runs per process, so two [`crate::Engine`]s in one process see
//! each other's requests and sessions here. Tests that read these views run
//! under nextest, which gives each test its own process.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, OnceLock};

/// One row of `sys.dm_exec_requests`.
#[derive(Debug, Clone)]
pub struct ActiveRequest {
    /// The session key, which `sql_handle` also encodes.
    pub key: u64,
    pub session_id: i32,
    pub database_id: i32,
    pub command: String,
    /// The batch text, reported by `sys.dm_exec_sql_text`.
    pub sql: String,
    /// The session whose lock this request waits on, when it is blocked.
    pub blocking_session_id: Option<i32>,
    pub wait_type: Option<String>,
}

static KILLED: OnceLock<Mutex<std::collections::BTreeSet<u64>>> = OnceLock::new();

/// Marks a session as killed; its `WAITFOR` stops at the next poll.
pub fn kill_session(session: u64) {
    KILLED
        .get_or_init(|| Mutex::new(std::collections::BTreeSet::new()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(session);
}

/// Consumes the kill flag for `session`.
#[must_use]
pub fn take_killed(session: u64) -> bool {
    KILLED
        .get_or_init(|| Mutex::new(std::collections::BTreeSet::new()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&session)
}

static ACTIVE: OnceLock<Mutex<BTreeMap<u64, ActiveRequest>>> = OnceLock::new();
static SESSIONS: OnceLock<Mutex<BTreeMap<u64, SessionInfo>>> = OnceLock::new();

/// One row of `sys.dm_exec_sessions`.
#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub key: u64,
    pub session_id: i32,
    pub database_id: i32,
    pub program_name: String,
}

fn sessions() -> MutexGuard<'static, BTreeMap<u64, SessionInfo>> {
    SESSIONS
        .get_or_init(|| Mutex::new(BTreeMap::new()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Registers a connection's session until the returned guard is dropped.
#[derive(Debug)]
pub struct SessionGuard {
    key: u64,
}

impl SessionGuard {
    #[must_use]
    pub fn new(key: u64, session_id: i32, database_id: i32, program_name: &str) -> Self {
        sessions().insert(
            key,
            SessionInfo {
                key,
                session_id,
                database_id,
                program_name: program_name.to_owned(),
            },
        );
        Self { key }
    }
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        sessions().remove(&self.key);
        reads().remove(&self.key);
        cancelled().remove(&self.key);
    }
}

static CANCELLED: OnceLock<Mutex<std::collections::BTreeSet<u64>>> = OnceLock::new();

fn cancelled() -> MutexGuard<'static, std::collections::BTreeSet<u64>> {
    CANCELLED
        .get_or_init(|| Mutex::new(std::collections::BTreeSet::new()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Marks the request running on `key` as cancelled. The engine checks this
/// between rows, so a long query stops soon after ATTENTION arrives.
pub fn cancel_session(key: u64) {
    cancelled().insert(key);
}

/// Clears a previous cancellation when a new request starts.
pub fn clear_cancelled(key: u64) {
    cancelled().remove(&key);
}

/// Whether the running request has been cancelled.
#[must_use]
pub fn is_cancelled(key: u64) -> bool {
    cancelled().contains(&key)
}

static READS: OnceLock<Mutex<BTreeMap<u64, i64>>> = OnceLock::new();

fn reads() -> MutexGuard<'static, BTreeMap<u64, i64>> {
    READS
        .get_or_init(|| Mutex::new(BTreeMap::new()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Counts one executed statement as a logical read, which is enough for the
/// cost comparisons the application makes between its plain SQL and a
/// procedure.
pub fn count_statement(key: u64) {
    *reads().entry(key).or_insert(0) += 1;
}

/// Adds the rows a scan touched to the session's logical-read estimate.
pub fn add_reads(key: u64, rows: usize) {
    *reads().entry(key).or_insert(0) += i64::try_from(rows).unwrap_or(i64::MAX);
}

/// The `logical_reads` this session reports.
#[must_use]
pub fn logical_reads(key: u64) -> i64 {
    reads().get(&key).copied().unwrap_or(0)
}

/// Every live connection, ordered by session id.
#[must_use]
pub fn live_sessions() -> Vec<SessionInfo> {
    sessions().values().cloned().collect()
}

fn active() -> MutexGuard<'static, BTreeMap<u64, ActiveRequest>> {
    ACTIVE
        .get_or_init(|| Mutex::new(BTreeMap::new()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Registers a request until the returned guard is dropped.
#[derive(Debug)]
pub struct ActiveGuard {
    key: u64,
}

impl ActiveGuard {
    #[must_use]
    pub fn new(key: u64, session_id: i32, database_id: i32, command: &str, sql: &str) -> Self {
        active().insert(
            key,
            ActiveRequest {
                key,
                session_id,
                database_id,
                command: command.to_owned(),
                sql: sql.to_owned(),
                blocking_session_id: None,
                wait_type: None,
            },
        );
        Self { key }
    }

    /// Registers a request waiting on another session's lock.
    #[must_use]
    pub fn blocked(
        key: u64,
        session_id: i32,
        database_id: i32,
        command: &str,
        blocking_session_id: i32,
        sql: &str,
    ) -> Self {
        active().insert(
            key,
            ActiveRequest {
                key,
                session_id,
                database_id,
                command: command.to_owned(),
                sql: sql.to_owned(),
                blocking_session_id: Some(blocking_session_id),
                wait_type: Some("LCK_M_S".to_owned()),
            },
        );
        Self { key }
    }

    /// Registers a statement waiting for another session's lock in `mode`'s
    /// wait type (`LCK_M_S`, `LCK_M_U`, `LCK_M_X`).
    #[must_use]
    pub fn waiting(
        key: u64,
        session_id: i32,
        database_id: i32,
        blocking_session_id: i32,
        wait_type: &str,
        sql: &str,
    ) -> Self {
        active().insert(
            key,
            ActiveRequest {
                key,
                session_id,
                database_id,
                command: "SELECT".to_owned(),
                sql: sql.to_owned(),
                blocking_session_id: Some(blocking_session_id),
                wait_type: Some(wait_type.to_owned()),
            },
        );
        Self { key }
    }
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        active().remove(&self.key);
    }
}

/// True while `session_id` is running a registered request.
#[must_use]
pub fn session_is_active(session_id: i32) -> bool {
    active()
        .values()
        .any(|request| request.session_id == session_id)
}

/// Every request currently registered, ordered by session id.
#[must_use]
pub fn requests() -> Vec<ActiveRequest> {
    active().values().cloned().collect()
}

/// The batch text behind a `sys.dm_exec_requests.sql_handle`, which is the
/// session key in little-endian bytes.
#[must_use]
pub fn request_sql(handle: &[u8]) -> Option<String> {
    let bytes: [u8; 8] = handle.try_into().ok()?;
    let key = u64::from_le_bytes(bytes);
    active().get(&key).map(|request| request.sql.clone())
}

/// The handle `sys.dm_exec_requests` reports for a request.
#[must_use]
pub fn sql_handle(key: u64) -> Vec<u8> {
    key.to_le_bytes().to_vec()
}
