//! The lock manager behind READ COMMITTED isolation.
//!
//! SQL Server's default isolation (read-committed snapshot off) is lock-based:
//! a writer holds exclusive row locks until its transaction ends, a reader
//! waits on them, and `NOLOCK` skips the wait. The engine keeps every row in
//! memory and runs each statement under the catalog latch, so it cannot block
//! in the middle of a statement. A statement instead *tries* its locks; on a
//! conflict it fails with [`EngineError::lock_wait`], which undoes it, and the
//! executor waits here with no latch held before running the statement again.
//!
//! Locks are granted per session. Modes follow SQL Server's matrix for the
//! three it uses on rows and tables: shared, update and exclusive. A table lock
//! covers every row of the table. Rows are keyed by primary-key values.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use noelle_types::SqlValue;

use crate::error::EngineError;

/// One lockable resource. Tables are `database.schema.table` keys.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Resource {
    /// A whole table.
    Table(String),
    /// One primary-key value of a table, encoded by [`row_key`].
    Row(String, String),
    /// An `sp_getapplock` resource, scoped to a database.
    App(String),
    /// A table's schema. DDL holds it exclusively (SQL Server's Sch-M); every
    /// reader, `NOLOCK` included, needs it shared (Sch-S).
    Schema(String),
}

/// A lock mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Mode {
    Shared,
    Update,
    Exclusive,
}

impl Mode {
    fn compatible(self, other: Self) -> bool {
        matches!(
            (self, other),
            (Self::Shared, Self::Shared | Self::Update) | (Self::Update, Self::Shared)
        )
    }

    /// The `wait_type` `sys.dm_exec_requests` reports for a waiter.
    #[must_use]
    pub(crate) fn wait_type(self) -> &'static str {
        match self {
            Self::Shared => "LCK_M_S",
            Self::Update => "LCK_M_U",
            Self::Exclusive => "LCK_M_X",
        }
    }
}

/// How long a granted lock lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum LockDuration {
    /// Released when the statement ends (autocommit writes, statement-scoped
    /// hints outside a transaction).
    Statement,
    /// Released by `COMMIT`/`ROLLBACK`.
    Transaction,
    /// Released by `sp_releaseapplock` or when the connection closes.
    Session,
}

/// One lock a statement asks for.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct Request {
    pub resource: Resource,
    pub mode: Mode,
}

impl Request {
    pub(crate) fn new(resource: Resource, mode: Mode) -> Self {
        Self { resource, mode }
    }
}

#[derive(Debug, Clone, Copy)]
struct Grant {
    mode: Mode,
    duration: LockDuration,
}

/// The before-image of a row a transaction changed, which readers test their
/// predicate against: SQL Server's reader still meets the old row and waits.
#[derive(Debug, Clone)]
pub(crate) struct Ghost {
    pub key: String,
    pub row: Vec<SqlValue>,
}

type GhostRows = HashMap<(u64, String), Vec<SqlValue>>;

#[derive(Debug, Default)]
struct State {
    grants: HashMap<Resource, BTreeMap<u64, Grant>>,
    /// Row resources with at least one grant, per table, for table-level checks.
    rows_by_table: HashMap<String, BTreeSet<Resource>>,
    /// Resources each session holds.
    by_session: HashMap<u64, BTreeSet<Resource>>,
    /// The statement-duration grants each session took, so the release after
    /// every statement does not walk a long transaction's locks.
    statement_held: HashMap<u64, Vec<Resource>>,
    /// How many row locks each session holds per table, so a reader can tell
    /// whether another session locks anything there without walking them.
    row_holders: HashMap<String, BTreeMap<u64, usize>>,
    /// Before-images of rows each session changed, per table.
    ghosts: HashMap<String, GhostRows>,
    /// The sessions each waiting session is blocked by.
    waiting: BTreeMap<u64, BTreeSet<u64>>,
}

impl State {
    /// The other sessions whose grants block `request` for `session`.
    fn blockers(&self, session: u64, request: &Request, out: &mut BTreeSet<u64>) {
        let mut check = |resource: &Resource, requested: Mode| {
            if let Some(grants) = self.grants.get(resource) {
                for (holder, grant) in grants {
                    if *holder != session && !requested.compatible(grant.mode) {
                        out.insert(*holder);
                    }
                }
            }
        };
        check(&request.resource, request.mode);
        match &request.resource {
            // A row is also covered by a lock on its table.
            Resource::Row(table, _) => check(&Resource::Table(table.clone()), request.mode),
            // A table lock conflicts with any incompatible row lock in it.
            Resource::Table(table) => {
                if let Some(rows) = self.rows_by_table.get(table) {
                    for row in rows {
                        check(row, request.mode);
                    }
                }
            }
            Resource::App(_) | Resource::Schema(_) => {}
        }
    }

    fn grant(&mut self, session: u64, request: &Request, duration: LockDuration) {
        let grants = self.grants.entry(request.resource.clone()).or_default();
        let fresh = !grants.contains_key(&session);
        let grant = grants.entry(session).or_insert(Grant {
            mode: request.mode,
            duration,
        });
        grant.mode = grant.mode.max(request.mode);
        grant.duration = grant.duration.max(duration);
        if fresh && grant.duration == LockDuration::Statement {
            self.statement_held
                .entry(session)
                .or_default()
                .push(request.resource.clone());
        }
        if let Resource::Row(table, _) = &request.resource {
            self.rows_by_table
                .entry(table.clone())
                .or_default()
                .insert(request.resource.clone());
            if fresh {
                *self
                    .row_holders
                    .entry(table.clone())
                    .or_default()
                    .entry(session)
                    .or_default() += 1;
            }
        }
        self.by_session
            .entry(session)
            .or_default()
            .insert(request.resource.clone());
    }

    fn release_where(&mut self, session: u64, keep: impl Fn(&Resource, &Grant) -> bool) {
        let Some(held) = self.by_session.remove(&session) else {
            return;
        };
        let mut kept = BTreeSet::new();
        for resource in held {
            let Some(grants) = self.grants.get_mut(&resource) else {
                continue;
            };
            if let Some(grant) = grants.get(&session)
                && keep(&resource, grant)
            {
                kept.insert(resource);
                continue;
            }
            self.drop_grant(session, &resource);
        }
        if !kept.is_empty() {
            self.by_session.insert(session, kept);
        }
        self.statement_held.remove(&session);
    }

    /// Removes `session`'s grant on `resource` and the indexes over it. The
    /// caller keeps `by_session` up to date.
    fn drop_grant(&mut self, session: u64, resource: &Resource) {
        let Some(grants) = self.grants.get_mut(resource) else {
            return;
        };
        if grants.remove(&session).is_none() {
            return;
        }
        if let Resource::Row(table, _) = resource
            && let Some(holders) = self.row_holders.get_mut(table)
            && let Some(count) = holders.get_mut(&session)
        {
            *count -= 1;
            if *count == 0 {
                holders.remove(&session);
                if holders.is_empty() {
                    self.row_holders.remove(table);
                }
            }
        }
        if grants.is_empty() {
            self.grants.remove(resource);
            if let Resource::Row(table, _) = resource
                && let Some(rows) = self.rows_by_table.get_mut(table)
            {
                rows.remove(resource);
                if rows.is_empty() {
                    self.rows_by_table.remove(table);
                }
            }
        }
    }

    /// Drops `session`'s statement-duration grants only.
    fn release_statement_grants(&mut self, session: u64) {
        let Some(resources) = self.statement_held.remove(&session) else {
            return;
        };
        for resource in resources {
            let still_statement = self
                .grants
                .get(&resource)
                .and_then(|grants| grants.get(&session))
                .is_some_and(|grant| grant.duration == LockDuration::Statement);
            if !still_statement {
                continue;
            }
            self.drop_grant(session, &resource);
            if let Some(held) = self.by_session.get_mut(&session) {
                held.remove(&resource);
                if held.is_empty() {
                    self.by_session.remove(&session);
                }
            }
        }
    }

    fn drop_ghosts(&mut self, session: u64) {
        self.ghosts.retain(|_, ghosts| {
            ghosts.retain(|(owner, _), _| *owner != session);
            !ghosts.is_empty()
        });
    }
}

/// Process-wide lock table.
#[derive(Debug)]
pub(crate) struct LockManager {
    state: Mutex<State>,
    ready: Condvar,
}

/// How a wait ended without the lock becoming free.
#[derive(Debug)]
pub(crate) enum WaitError {
    Deadlock,
    Timeout,
    Cancelled,
}

impl WaitError {
    pub(crate) fn into_engine_error(self, session: u64) -> EngineError {
        match self {
            Self::Deadlock => deadlock(session),
            Self::Timeout => {
                EngineError::new(1222, 16, 51, "Lock request time out period exceeded.", 1)
            }
            Self::Cancelled => EngineError::cancelled(),
        }
    }
}

impl LockManager {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(State::default()),
            ready: Condvar::new(),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Grants every request or none. On a conflict, returns the requests that
    /// could not be granted.
    pub(crate) fn try_acquire(
        &self,
        session: u64,
        requests: &[Request],
        duration: LockDuration,
    ) -> Result<(), Vec<Request>> {
        if requests.is_empty() {
            return Ok(());
        }
        let mut state = self.state();
        let blocked: Vec<Request> = requests
            .iter()
            .filter(|request| {
                let mut blockers = BTreeSet::new();
                state.blockers(session, request, &mut blockers);
                !blockers.is_empty()
            })
            .cloned()
            .collect();
        if !blocked.is_empty() {
            return Err(blocked);
        }
        for request in requests {
            state.grant(session, request, duration);
        }
        Ok(())
    }

    pub(crate) fn database_busy(&self, database: &str) -> bool {
        let prefix = format!("{database}.");
        self.state().grants.keys().any(|key| match key {
            Resource::Table(t) | Resource::Schema(t) | Resource::Row(t, _) => {
                t.starts_with(&prefix)
            }
            Resource::App(_) => false,
        })
    }

    /// Whether another session holds any lock in `table`. Readers skip their
    /// row checks when it does not.
    pub(crate) fn foreign_locks_in(&self, session: u64, table: &str) -> bool {
        let state = self.state();
        let foreign = |resource: &Resource| {
            state
                .grants
                .get(resource)
                .is_some_and(|grants| grants.keys().any(|holder| *holder != session))
        };
        foreign(&Resource::Table(table.to_owned()))
            || foreign(&Resource::Schema(table.to_owned()))
            || state
                .row_holders
                .get(table)
                .is_some_and(|holders| holders.keys().any(|holder| *holder != session))
    }

    /// The row keys of `table` another session holds in a mode a shared
    /// reader cannot pass, and whether the table itself is locked that way.
    pub(crate) fn foreign_exclusive_rows(
        &self,
        session: u64,
        table: &str,
    ) -> (bool, Vec<String>, Vec<Ghost>) {
        let state = self.state();
        let blocks_reader = |resource: &Resource| {
            state.grants.get(resource).is_some_and(|grants| {
                grants.iter().any(|(holder, grant)| {
                    *holder != session && !Mode::Shared.compatible(grant.mode)
                })
            })
        };
        let table_locked = blocks_reader(&Resource::Table(table.to_owned()));
        let rows = state
            .rows_by_table
            .get(table)
            .map(|rows| {
                rows.iter()
                    .filter(|resource| blocks_reader(resource))
                    .filter_map(|resource| match resource {
                        Resource::Row(_, key) => Some(key.clone()),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default();
        let ghosts = state
            .ghosts
            .get(table)
            .map(|ghosts| {
                ghosts
                    .iter()
                    .filter(|((owner, _), _)| *owner != session)
                    .map(|((_, key), row)| Ghost {
                        key: key.clone(),
                        row: row.clone(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        (table_locked, rows, ghosts)
    }

    /// Whether another session holds `table`'s schema exclusively.
    pub(crate) fn schema_locked(&self, session: u64, table: &str) -> bool {
        self.state()
            .grants
            .get(&Resource::Schema(table.to_owned()))
            .is_some_and(|grants| {
                grants
                    .iter()
                    .any(|(holder, grant)| *holder != session && grant.mode == Mode::Exclusive)
            })
    }

    /// Records the before-image of a row `session` changed under an
    /// exclusive lock. Only the first image of a key is kept.
    pub(crate) fn add_ghost(&self, session: u64, table: &str, key: String, row: Vec<SqlValue>) {
        let mut state = self.state();
        let ghosts = state.ghosts.entry(table.to_owned()).or_default();
        ghosts.entry((session, key)).or_insert(row);
    }

    /// Waits until no other session blocks `requests`. Grants nothing.
    ///
    /// A cycle in the waits-for graph makes `session` the victim. `timeout`
    /// of `None` waits indefinitely, SQL Server's `LOCK_TIMEOUT -1`.
    pub(crate) fn wait(
        &self,
        session: u64,
        requests: &[Request],
        timeout: Option<Duration>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(), WaitError> {
        let deadline = timeout.map(|timeout| Instant::now() + timeout);
        let mut state = self.state();
        loop {
            let mut blockers = BTreeSet::new();
            for request in requests {
                state.blockers(session, request, &mut blockers);
            }
            if blockers.is_empty() {
                state.waiting.remove(&session);
                return Ok(());
            }
            state.waiting.insert(session, blockers);
            if reaches(&state, session, session) {
                state.waiting.remove(&session);
                self.ready.notify_all();
                return Err(WaitError::Deadlock);
            }
            if cancelled() {
                state.waiting.remove(&session);
                return Err(WaitError::Cancelled);
            }
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                state.waiting.remove(&session);
                return Err(WaitError::Timeout);
            }
            let (next, _) = self
                .ready
                .wait_timeout(state, Duration::from_millis(20))
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state = next;
        }
    }

    /// The first session blocking `requests` for `session`, for
    /// `sys.dm_exec_requests.blocking_session_id`.
    pub(crate) fn first_blocker(&self, session: u64, requests: &[Request]) -> Option<u64> {
        let state = self.state();
        let mut blockers = BTreeSet::new();
        for request in requests {
            state.blockers(session, request, &mut blockers);
        }
        blockers.into_iter().next()
    }

    /// Drops the statement-scoped locks `session` took.
    pub(crate) fn release_statement(&self, session: u64) {
        let mut state = self.state();
        if state.statement_held.contains_key(&session) {
            state.release_statement_grants(session);
            self.ready.notify_all();
        }
    }

    /// Drops every lock the transaction held, and its row before-images.
    /// Session-owned application locks stay.
    pub(crate) fn release_transaction(&self, session: u64) {
        let mut state = self.state();
        state.release_where(session, |_, grant| grant.duration == LockDuration::Session);
        state.drop_ghosts(session);
        state.waiting.remove(&session);
        self.ready.notify_all();
    }

    /// Drops one resource, `sp_releaseapplock`. Returns whether it was held.
    pub(crate) fn release_resource(&self, session: u64, resource: &Resource) -> bool {
        let mut state = self.state();
        let held = state
            .grants
            .get(resource)
            .is_some_and(|grants| grants.contains_key(&session));
        state.release_where(session, |held, _| held != resource);
        self.ready.notify_all();
        held
    }

    /// Drops everything `session` holds: the connection closed or was killed.
    pub(crate) fn release(&self, session: u64) {
        let mut state = self.state();
        state.release_where(session, |_, _| false);
        state.drop_ghosts(session);
        state.waiting.remove(&session);
        self.ready.notify_all();
    }

    /// Every table another session holds a lock in, for diagnostics.
    #[cfg(test)]
    fn locked_tables(&self) -> BTreeSet<String> {
        let state = self.state();
        state
            .grants
            .keys()
            .filter_map(|resource| match resource {
                Resource::Table(table) | Resource::Row(table, _) => Some(table.clone()),
                Resource::App(_) | Resource::Schema(_) => None,
            })
            .collect()
    }
}

/// Encodes a primary-key tuple as a row resource key.
pub(crate) fn row_key(values: &[SqlValue]) -> String {
    let mut key = String::new();
    for (index, value) in values.iter().enumerate() {
        if index > 0 {
            key.push('\u{1}');
        }
        key.push_str(&crate::executor::lock_key_part(value));
    }
    key
}

/// True when `from` can reach `target` through the waits-for graph.
fn reaches(state: &State, from: u64, target: u64) -> bool {
    fn visit(state: &State, node: u64, target: u64, seen: &mut BTreeSet<u64>) -> bool {
        if node == target {
            return true;
        }
        if !seen.insert(node) {
            return false;
        }
        state.waiting.get(&node).is_some_and(|blockers| {
            blockers
                .iter()
                .any(|blocker| visit(state, *blocker, target, seen))
        })
    }
    state.waiting.get(&from).is_some_and(|blockers| {
        blockers
            .iter()
            .any(|blocker| visit(state, *blocker, target, &mut BTreeSet::new()))
    })
}

fn deadlock(session: u64) -> EngineError {
    EngineError::new(
        1205,
        13,
        51,
        format!(
            "Transaction (Process ID {session}) was deadlocked on lock resources with another process and has been chosen as the deadlock victim. Rerun the transaction."
        ),
        1,
    )
}

#[cfg(test)]
mod tests {
    use super::{LockDuration, LockManager, Mode, Request, Resource, WaitError};

    fn row(key: &str) -> Resource {
        Resource::Row("db.dbo.t".to_owned(), key.to_owned())
    }

    fn x(resource: Resource) -> Request {
        Request::new(resource, Mode::Exclusive)
    }

    #[test]
    fn first_before_image_is_scoped_to_the_owner() {
        use noelle_types::SqlValue;
        let locks = LockManager::new();
        for (session, value) in [(1, 10), (1, 20), (2, 30)] {
            locks.add_ghost(session, "t", "key".into(), vec![SqlValue::Int(value)]);
        }
        assert_eq!(
            locks.foreign_exclusive_rows(2, "t").2[0].row,
            [SqlValue::Int(10)]
        );
        locks.release_transaction(1);
        assert!(locks.foreign_exclusive_rows(2, "t").2.is_empty());
        assert_eq!(
            locks.foreign_exclusive_rows(1, "t").2[0].row,
            [SqlValue::Int(30)]
        );
    }

    #[test]
    fn shared_and_update_are_compatible_but_two_updates_are_not() {
        let locks = LockManager::new();
        let shared = Request::new(row("1"), Mode::Shared);
        let update = Request::new(row("1"), Mode::Update);
        locks
            .try_acquire(1, std::slice::from_ref(&shared), LockDuration::Transaction)
            .expect("shared");
        locks
            .try_acquire(2, std::slice::from_ref(&update), LockDuration::Transaction)
            .expect("update beside shared");
        assert!(
            locks
                .try_acquire(3, &[update], LockDuration::Transaction)
                .is_err()
        );
    }

    #[test]
    fn a_table_lock_covers_its_rows() {
        let locks = LockManager::new();
        locks
            .try_acquire(
                1,
                &[x(Resource::Table("db.dbo.t".to_owned()))],
                LockDuration::Transaction,
            )
            .expect("table");
        assert!(
            locks
                .try_acquire(
                    2,
                    &[Request::new(row("9"), Mode::Shared)],
                    LockDuration::Statement
                )
                .is_err()
        );
        locks.release_transaction(1);
        assert!(locks.locked_tables().is_empty());
    }

    #[test]
    fn a_row_lock_blocks_a_table_lock() {
        let locks = LockManager::new();
        locks
            .try_acquire(1, &[x(row("1"))], LockDuration::Transaction)
            .expect("row");
        assert!(
            locks
                .try_acquire(
                    2,
                    &[Request::new(
                        Resource::Table("db.dbo.t".to_owned()),
                        Mode::Shared
                    )],
                    LockDuration::Transaction,
                )
                .is_err()
        );
        assert!(locks.foreign_locks_in(2, "db.dbo.t"));
        assert!(!locks.foreign_locks_in(1, "db.dbo.t"));
    }

    #[test]
    fn statement_locks_go_at_statement_end() {
        let locks = LockManager::new();
        locks
            .try_acquire(1, &[x(row("1"))], LockDuration::Statement)
            .expect("row");
        locks.release_statement(1);
        locks
            .try_acquire(2, &[x(row("1"))], LockDuration::Transaction)
            .expect("free after statement");
    }

    #[test]
    fn a_wait_times_out_with_1222() {
        let locks = LockManager::new();
        locks
            .try_acquire(1, &[x(row("1"))], LockDuration::Transaction)
            .expect("row");
        let waited = locks.wait(
            2,
            &[x(row("1"))],
            Some(std::time::Duration::from_millis(30)),
            &|| false,
        );
        assert!(matches!(waited, Err(WaitError::Timeout)));
        assert_eq!(WaitError::Timeout.into_engine_error(2).number, 1222);
    }

    #[test]
    fn crossed_waits_pick_one_victim() {
        let locks = LockManager::new();
        locks
            .try_acquire(1, &[x(row("1"))], LockDuration::Transaction)
            .expect("first");
        locks
            .try_acquire(2, &[x(row("2"))], LockDuration::Transaction)
            .expect("second");
        let results = std::thread::scope(|scope| {
            let one = scope.spawn(|| {
                let result = locks.wait(1, &[x(row("2"))], None, &|| false);
                if result.is_err() {
                    locks.release(1);
                }
                result
            });
            std::thread::sleep(std::time::Duration::from_millis(50));
            let two = scope.spawn(|| {
                let result = locks.wait(2, &[x(row("1"))], None, &|| false);
                if result.is_err() {
                    locks.release(2);
                }
                result
            });
            (one.join().expect("thread"), two.join().expect("thread"))
        });
        let victims = [results.0, results.1]
            .into_iter()
            .filter(|result| matches!(result, Err(WaitError::Deadlock)))
            .count();
        assert_eq!(victims, 1, "exactly one victim");
    }
}
