//! The in-memory catalog.
//!
//! Schema objects are loaded from a T-SQL script (`--schema`); procedures,
//! functions and views keep their parsed bodies here. The catalog is
//! deliberately separate from the executor so the loader can populate it
//! without a storage engine, and one `RwLock<Catalog>` covers every database.

pub mod ddl;
pub mod metadata;
pub mod routine;
pub mod sequence;
pub mod table;
pub mod trigger;
pub mod view;

use std::collections::BTreeMap;
use std::sync::Arc;

pub use routine::{Routine, RoutineKind, RoutineParameter};
pub use sequence::Sequence;
pub use table::{CheckConstraint, ForeignKey, Index, KeyConstraint, Table, TableColumn};
pub use trigger::{Trigger, TriggerEvent, TriggerEvents};
pub use view::View;

/// The canonical key of an object name: `schema.name`, lower-cased, with the
/// schema defaulting to `dbo`. It is a pure function of the text, so callers
/// can use it without holding the catalog.
#[must_use]
pub fn object_key(name: &str) -> Option<String> {
    let parts: Vec<String> = name
        .split('.')
        .map(|part| {
            part.trim()
                .trim_matches(|character: char| character == '[' || character == ']')
                .to_lowercase()
        })
        .collect();
    match parts.as_slice() {
        [object] if !object.is_empty() => Some(format!("dbo.{object}")),
        [schema, object] if !schema.is_empty() && !object.is_empty() => {
            Some(format!("{schema}.{object}"))
        }
        _ => None,
    }
}

/// The objects a transaction has written, which is what a rollback restores.
///
/// A rollback used to reinstate a whole catalog snapshot, so it had to hold an
/// engine-wide writer gate. Restoring only the touched objects lets sessions
/// run concurrently; the cost is documented in `docs/COMPATIBILITY.md`.
#[derive(Debug, Clone, Default)]
pub struct Touched {
    pub database: String,
    pub tables: std::collections::BTreeSet<String>,
    pub views: std::collections::BTreeSet<String>,
    pub routines: std::collections::BTreeSet<String>,
    pub triggers: std::collections::BTreeSet<String>,
    pub sequences: std::collections::BTreeSet<String>,
    /// The before-image of each row an `INSERT`, `UPDATE` or `DELETE` changed,
    /// so a rollback does not have to replace a table another session wrote.
    pub rows: BTreeMap<String, Vec<RowUndo>>,
    /// Tables whose rows could not be keyed (they have no primary key).
    pub unkeyed: std::collections::BTreeSet<String>,
    /// Every touch in order, so a savepoint can tell what came after it.
    log: Vec<(ObjectKind, String)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ObjectKind {
    Table,
    View,
    Routine,
    Trigger,
    Sequence,
}

/// One row a transaction changed.
#[derive(Debug, Clone)]
pub struct RowUndo {
    pub key: Vec<noelle_types::SqlValue>,
    pub before: Option<Vec<noelle_types::SqlValue>>,
    pub after: Option<Vec<noelle_types::SqlValue>>,
}

impl Touched {
    fn remember(&mut self, database: &str, name: &str) -> Option<String> {
        self.database = database.to_owned();
        object_key(name)
    }

    pub fn table(&mut self, database: &str, name: &str) {
        if let Some(key) = self.remember(database, name) {
            self.log.push((ObjectKind::Table, key.clone()));
            self.tables.insert(key);
        }
    }

    pub fn view(&mut self, database: &str, name: &str) {
        if let Some(key) = self.remember(database, name) {
            self.log.push((ObjectKind::View, key.clone()));
            self.views.insert(key);
        }
    }

    pub fn routine(&mut self, database: &str, name: &str) {
        if let Some(key) = self.remember(database, name) {
            self.log.push((ObjectKind::Routine, key.clone()));
            self.routines.insert(key);
        }
    }

    pub fn trigger(&mut self, database: &str, name: &str) {
        if let Some(key) = self.remember(database, name) {
            self.log.push((ObjectKind::Trigger, key.clone()));
            self.triggers.insert(key);
        }
    }

    pub fn sequence(&mut self, database: &str, name: &str) {
        if let Some(key) = self.remember(database, name) {
            self.log.push((ObjectKind::Sequence, key.clone()));
            self.sequences.insert(key);
        }
    }

    /// What was touched after `earlier`, a copy taken at a savepoint. Row
    /// changes keep only the entries recorded since then.
    #[must_use]
    pub fn since(&self, earlier: &Touched) -> Touched {
        let mut delta = Touched {
            database: self.database.clone(),
            ..Touched::default()
        };
        for (kind, key) in self.log.iter().skip(earlier.log.len()) {
            let set = match kind {
                ObjectKind::Table => &mut delta.tables,
                ObjectKind::View => &mut delta.views,
                ObjectKind::Routine => &mut delta.routines,
                ObjectKind::Trigger => &mut delta.triggers,
                ObjectKind::Sequence => &mut delta.sequences,
            };
            set.insert(key.clone());
        }
        for (key, rows) in &self.rows {
            let already = earlier.rows.get(key).map_or(0, Vec::len);
            if rows.len() > already {
                delta.tables.insert(key.clone());
                delta.rows.insert(key.clone(), rows[already..].to_vec());
            }
        }
        for key in &self.unkeyed {
            if delta.tables.contains(key) {
                delta.unkeyed.insert(key.clone());
            }
        }
        delta
    }

    /// Records one row's before-image, keyed by its primary-key values.
    pub fn row(&mut self, database: &str, table: &str, undo: RowUndo) {
        if let Some(key) = self.remember(database, table) {
            self.rows.entry(key).or_default().push(undo);
        }
    }

    /// A table without a primary key falls back to a whole-table restore.
    pub fn unkeyed_table(&mut self, database: &str, table: &str) {
        if let Some(key) = self.remember(database, table) {
            self.unkeyed.insert(key);
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tables.is_empty()
            && self.views.is_empty()
            && self.routines.is_empty()
            && self.triggers.is_empty()
            && self.sequences.is_empty()
    }
}

/// Reverts the row changes recorded for one table, newest first.
fn restore_rows(table: &mut Table, rows: &[RowUndo]) {
    replay_rows(table, rows.iter().rev(), false);
}

/// Applies the row changes recorded for one table forward, oldest first.
pub(crate) fn apply_rows(table: &mut Table, rows: &[RowUndo]) {
    replay_rows(table, rows.iter(), true);
}

/// Keep slots stable through a batch. A delete followed by an insert must
/// append at the end, whereas an update must retain the original slot.
fn replay_rows<'a>(
    table: &mut Table,
    rows: impl ExactSizeIterator<Item = &'a RowUndo>,
    forward: bool,
) {
    use crate::executor::target_key;
    use std::collections::{HashMap, VecDeque};

    let Some(primary_key) = &table.primary_key else {
        return;
    };
    let Some(indices) = primary_key
        .columns
        .iter()
        .map(|column| table.column_index(column))
        .collect::<Option<Vec<_>>>()
    else {
        return;
    };
    let row_key = |row: &[noelle_types::SqlValue]| target_key(indices.iter().map(|i| &row[*i]));
    // Build lazily: append-only loads need no index, and a single lookup
    // is cheaper as a scan. Queues preserve first-match order for SQL-equal keys.
    let mut positions = None;
    let mut deleted = Vec::new();
    let mut changed = false;
    let mut rows = rows.peekable();
    while let Some(undo) = rows.next() {
        let image = if forward { &undo.after } else { &undo.before };
        let append = forward && undo.before.is_none() && image.is_some();
        if !append && positions.is_none() && rows.peek().is_some() {
            let mut map = HashMap::with_capacity(table.rows.len());
            for (i, row) in table.rows.iter().enumerate() {
                if let Some(key) = row_key(row) {
                    map.entry(key).or_insert_with(VecDeque::new).push_back(i);
                }
            }
            positions = Some(map);
        }
        let position = if append {
            None
        } else if let Some(map) = &mut positions {
            target_key(undo.key.iter()).and_then(|key| {
                let slots = map.get_mut(&key)?;
                if image.is_none() {
                    slots.pop_front()
                } else {
                    slots.front().copied()
                }
            })
        } else {
            table.rows.iter().position(|row| {
                indices
                    .iter()
                    .zip(&undo.key)
                    .all(|(index, value)| crate::executor::values_equal(&row[*index], value))
            })
        };
        match (image, position) {
            (Some(row), Some(i)) => {
                if table.rows[i] != *row {
                    table.rows[i].clone_from(row);
                    changed = true;
                }
            }
            (Some(row), None) => {
                if let Some(map) = &mut positions
                    && let Some(key) = row_key(row)
                {
                    map.entry(key).or_default().push_back(table.rows.len());
                }
                table.rows.push(row.clone());
                if append && !changed {
                    table.remember_inserted_keys(std::slice::from_ref(row));
                } else {
                    changed = true;
                }
            }
            (None, Some(i)) => {
                deleted.resize(table.rows.len(), false);
                deleted[i] = true;
                changed = true;
            }
            (None, None) => {}
        }
    }
    if !deleted.is_empty() {
        let mut removed = deleted.into_iter();
        table.rows.retain(|_| !removed.next().unwrap_or(false));
    }
    if changed {
        table.invalidate_unique_keys();
    }
}

/// Canonical string key for a primary-key value tuple, matching
/// `executor::row_lock_key`.
pub(crate) fn row_key_string(key: &[noelle_types::SqlValue]) -> String {
    crate::locks::row_key(key)
}

/// One database. A tenant maps to one of these.
///
/// Objects are shared behind `Arc`, so cloning a database (a statement's
/// before-image, a transaction's first-write snapshot) copies pointers; a
/// write copies only the object it changes.
#[derive(Debug, Clone)]
pub struct Database {
    pub name: String,
    /// Base tables keyed by their canonical `schema.name`.
    pub tables: BTreeMap<String, Arc<Table>>,
    /// Views keyed by their canonical `schema.name`.
    pub views: BTreeMap<String, Arc<View>>,
    /// Procedures and functions keyed by their canonical `schema.name`.
    pub routines: BTreeMap<String, Arc<Routine>>,
    /// DML triggers keyed by their canonical `schema.name`.
    pub triggers: BTreeMap<String, Arc<Trigger>>,
    /// Sequence objects keyed by their canonical `schema.name`.
    pub sequences: BTreeMap<String, Arc<Sequence>>,
    /// Completed executions per procedure `object_id`, which
    /// `sys.dm_exec_procedure_stats` reports. Clones share it, so a rolled-back
    /// statement or transaction keeps its counts, as SQL Server's plan cache
    /// does; each engine's databases start from zero.
    pub procedure_stats: Arc<std::sync::Mutex<BTreeMap<i32, i64>>>,
    /// `ALTER DATABASE <db> SET ALLOW_SNAPSHOT_ISOLATION ON/OFF`.
    pub allow_snapshot_isolation: bool,
    /// `ALTER DATABASE <db> SET READ_COMMITTED_SNAPSHOT ON/OFF`.
    pub read_committed_snapshot: bool,
}

impl Database {
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            tables: BTreeMap::new(),
            views: BTreeMap::new(),
            routines: BTreeMap::new(),
            triggers: BTreeMap::new(),
            sequences: BTreeMap::new(),
            procedure_stats: Arc::default(),
            allow_snapshot_isolation: false,
            read_committed_snapshot: false,
        }
    }

    /// Overlays a session's own uncommitted `touched` changes (from `live`) onto
    /// this snapshot database so a `SNAPSHOT` or `RCSI` transaction sees its own
    /// uncommitted writes without seeing any other session's uncommitted writes.
    pub(crate) fn apply_touched_overlay(&mut self, live: &Database, touched: &Touched) {
        if touched.is_empty() || normalize(&touched.database) != normalize(&self.name) {
            return;
        }
        for key in &touched.tables {
            let Some(live_table) = live.tables.get(key) else {
                self.tables.remove(key);
                continue;
            };
            if !self.tables.contains_key(key)
                || touched.unkeyed.contains(key)
                || !touched.rows.contains_key(key)
            {
                self.tables.insert(key.clone(), Arc::clone(live_table));
                continue;
            }
            if let Some(rows) = touched.rows.get(key)
                && let Some(table) = self.tables.get_mut(key).map(Arc::make_mut)
            {
                apply_rows(table, rows);
            }
        }
        for key in &touched.views {
            match live.views.get(key) {
                Some(view) => {
                    self.views.insert(key.clone(), Arc::clone(view));
                }
                None => {
                    self.views.remove(key);
                }
            }
        }
        for key in &touched.routines {
            match live.routines.get(key) {
                Some(routine) => {
                    self.routines.insert(key.clone(), Arc::clone(routine));
                }
                None => {
                    self.routines.remove(key);
                }
            }
        }
        for key in &touched.triggers {
            match live.triggers.get(key) {
                Some(trigger) => {
                    self.triggers.insert(key.clone(), Arc::clone(trigger));
                }
                None => {
                    self.triggers.remove(key);
                }
            }
        }
        // A sequence created or altered in this transaction must be visible
        // to its own snapshot reads; the runtime counter is shared through the
        // Arc, so cloning the entry keeps one allocator per sequence.
        for key in &touched.sequences {
            match live.sequences.get(key) {
                Some(sequence) => {
                    self.sequences.insert(key.clone(), Arc::clone(sequence));
                }
                None => {
                    self.sequences.remove(key);
                }
            }
        }
    }

    /// Counts one completed execution of the procedure `object_id`.
    pub fn record_procedure(&self, object_id: i32) {
        *self
            .procedure_stats
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(object_id)
            .or_insert(0) += 1;
    }

    /// The `(object_id, execution_count)` pairs this database reports.
    #[must_use]
    pub fn procedure_executions(&self) -> Vec<(i32, i64)> {
        self.procedure_stats
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|(object, count)| (*object, *count))
            .collect()
    }

    /// Canonical key for an object name: `name` means `dbo.name`, and every
    /// part is lowercased with brackets stripped.
    #[must_use]
    pub fn object_key(&self, name: &str) -> Option<String> {
        let parts: Vec<String> = name
            .split('.')
            .map(|part| {
                part.trim()
                    .trim_matches(|character| character == '[' || character == ']')
                    .to_lowercase()
            })
            .collect();
        match parts.as_slice() {
            [object] if !object.is_empty() => Some(format!("dbo.{object}")),
            [schema, object] if !schema.is_empty() && !object.is_empty() => {
                Some(format!("{schema}.{object}"))
            }
            _ => None,
        }
    }

    #[must_use]
    pub fn table(&self, name: &str) -> Option<&Table> {
        self.tables.get(&self.object_key(name)?).map(Arc::as_ref)
    }

    pub fn table_mut(&mut self, name: &str) -> Option<&mut Table> {
        let key = self.object_key(name)?;
        self.tables.get_mut(&key).map(Arc::make_mut)
    }

    pub fn insert_table(&mut self, table: Table) {
        self.tables
            .insert(table.qualified_name().to_lowercase(), Arc::new(table));
    }

    pub fn remove_table(&mut self, name: &str) -> bool {
        self.object_key(name)
            .is_some_and(|key| self.tables.remove(&key).is_some())
    }

    /// `sp_rename`: renames a table, keeping its schema. Returns whether the
    /// old name existed.
    pub fn rename_table(&mut self, old: &str, new: &str) -> bool {
        let Some(key) = self.object_key(old) else {
            return false;
        };
        let Some(table) = self.tables.remove(&key) else {
            return false;
        };
        let mut table = Arc::unwrap_or_clone(table);
        table.name = normalize(resolve_name(new));
        self.insert_table(table);
        true
    }

    /// `sp_rename` on a procedure, function or view. Returns whether the old
    /// name existed.
    pub fn rename_module(&mut self, old: &str, new: &str) -> bool {
        let Some(key) = self.object_key(old) else {
            return false;
        };
        if let Some(routine) = self.routines.remove(&key) {
            let mut routine = Arc::unwrap_or_clone(routine);
            routine.name = normalize(resolve_name(new));
            self.insert_routine(routine);
            return true;
        }
        if let Some(view) = self.views.remove(&key) {
            let mut view = Arc::unwrap_or_clone(view);
            view.name = normalize(resolve_name(new));
            self.insert_view(view);
            return true;
        }
        false
    }

    /// `sp_rename '<table>.<column>', '<new column>'`.
    pub fn rename_column(&mut self, table: &str, old: &str, new: &str) -> bool {
        let Some(table) = self.table_mut(table) else {
            return false;
        };
        let Some(index) = table.column_index(old) else {
            return false;
        };
        table.columns[index].name = new.to_owned();
        true
    }

    #[must_use]
    pub fn view(&self, name: &str) -> Option<&View> {
        self.views.get(&self.object_key(name)?).map(Arc::as_ref)
    }

    pub fn insert_view(&mut self, view: View) {
        self.views
            .insert(view.qualified_name().to_lowercase(), Arc::new(view));
    }

    pub fn remove_view(&mut self, name: &str) -> bool {
        self.object_key(name)
            .is_some_and(|key| self.views.remove(&key).is_some())
    }

    /// The parsed procedure body for `name`, when the routine is a procedure.
    #[must_use]
    pub fn procedure(&self, name: &str) -> Option<crate::ir::Procedure> {
        let routine = self.routine(name)?;
        (routine.kind == RoutineKind::Procedure).then(|| crate::ir::Procedure {
            schema: Some(routine.schema.clone()),
            name: routine.name.clone(),
            parameters: routine
                .parameters
                .iter()
                .map(|parameter| crate::ir::Parameter {
                    name: parameter.name.clone(),
                    data_type: parameter.data_type,
                    output: parameter.output,
                    default: parameter.default.clone(),
                    table: parameter.table,
                })
                .collect(),
            body: routine.body.clone(),
        })
    }

    #[must_use]
    pub fn routine(&self, name: &str) -> Option<&Routine> {
        self.routines.get(&self.object_key(name)?).map(Arc::as_ref)
    }

    pub fn insert_routine(&mut self, routine: Routine) {
        self.routines
            .insert(routine.qualified_name().to_lowercase(), Arc::new(routine));
    }

    pub fn remove_routine(&mut self, name: &str) -> bool {
        self.object_key(name)
            .is_some_and(|key| self.routines.remove(&key).is_some())
    }

    #[must_use]
    pub fn trigger(&self, name: &str) -> Option<&Trigger> {
        self.triggers.get(&self.object_key(name)?).map(Arc::as_ref)
    }

    pub fn insert_trigger(&mut self, trigger: Trigger) {
        self.triggers
            .insert(trigger.qualified_name().to_lowercase(), Arc::new(trigger));
    }

    /// Enables or disables the triggers on `table`. `name` of `None` means
    /// every trigger on the table, the `ALL` form. Returns whether any trigger
    /// matched.
    pub fn set_trigger_disabled(
        &mut self,
        table: &str,
        name: Option<&str>,
        disabled: bool,
    ) -> bool {
        let Some(key) = self.object_key(table) else {
            return false;
        };
        let mut matched = false;
        for trigger in self.triggers.values_mut() {
            if trigger.table != key {
                continue;
            }
            if name.is_some_and(|name| normalize(name) != normalize(&trigger.name)) {
                continue;
            }
            Arc::make_mut(trigger).disabled = disabled;
            matched = true;
        }
        matched || name.is_none()
    }

    pub fn remove_trigger(&mut self, name: &str) -> bool {
        self.object_key(name)
            .is_some_and(|key| self.triggers.remove(&key).is_some())
    }

    #[must_use]
    pub fn sequence(&self, name: &str) -> Option<&Sequence> {
        self.sequences.get(&self.object_key(name)?).map(Arc::as_ref)
    }

    pub fn insert_sequence(&mut self, sequence: Sequence) {
        self.sequences
            .insert(sequence.qualified_name().to_lowercase(), Arc::new(sequence));
    }

    pub fn remove_sequence(&mut self, name: &str) -> bool {
        self.object_key(name)
            .is_some_and(|key| self.sequences.remove(&key).is_some())
    }

    pub fn sequences(&self) -> impl Iterator<Item = &Sequence> {
        self.sequences.values().map(Arc::as_ref)
    }

    pub(crate) fn matching_triggers(
        &self,
        table: &str,
        event: TriggerEvent,
        timing: crate::ir::TriggerTiming,
    ) -> impl Iterator<Item = &Arc<Trigger>> {
        let key = self.object_key(table);
        self.triggers.values().filter(move |trigger| {
            key.as_deref() == Some(trigger.table.as_str())
                && trigger.timing == timing
                && !trigger.disabled
                && trigger.listens_to(event)
        })
    }

    /// `AFTER` triggers attached to `table` that listen for `event`, ordered by
    /// name so firing is deterministic.
    #[must_use]
    pub fn triggers_for(&self, table: &str, event: TriggerEvent) -> Vec<&Trigger> {
        self.matching_triggers(table, event, crate::ir::TriggerTiming::After)
            .map(Arc::as_ref)
            .collect()
    }

    /// `INSTEAD OF` triggers attached to `target` (a table or view) that listen
    /// for `event`, ordered by name so firing is deterministic.
    #[must_use]
    pub fn instead_of_triggers_for(&self, target: &str, event: TriggerEvent) -> Vec<&Trigger> {
        self.matching_triggers(target, event, crate::ir::TriggerTiming::InsteadOf)
            .map(Arc::as_ref)
            .collect()
    }

    pub fn tables(&self) -> impl Iterator<Item = &Table> {
        self.tables.values().map(Arc::as_ref)
    }

    pub fn views(&self) -> impl Iterator<Item = &View> {
        self.views.values().map(Arc::as_ref)
    }

    pub fn routines(&self) -> impl Iterator<Item = &Routine> {
        self.routines.values().map(Arc::as_ref)
    }

    pub fn triggers(&self) -> impl Iterator<Item = &Trigger> {
        self.triggers.values().map(Arc::as_ref)
    }
}

/// All databases known to this server.
#[derive(Debug, Clone)]
pub struct Catalog {
    // A transaction's first write must not clone the object maps of every
    // other database hosted by the same server.
    databases: BTreeMap<String, Arc<Database>>,
}

impl Default for Catalog {
    fn default() -> Self {
        Self::new()
    }
}

impl Catalog {
    /// Before a full transaction snapshot is needed, keyed INSERTs have
    /// already recorded every row needed to reconstruct the original state.
    pub(crate) fn undo_keyed_inserts(&mut self, touched: &Touched) {
        if touched.rows.is_empty() {
            return;
        }
        if let Some(db) = self.database_mut(&touched.database) {
            for (key, rows) in &touched.rows {
                if let Some(table) = db.table_mut(key) {
                    restore_rows(table, rows);
                }
            }
        }
    }

    /// Puts back the objects a rolled-back transaction touched.
    ///
    /// Each touched object is restored from the snapshot, or removed when the
    /// transaction created it. Objects the transaction never wrote keep the
    /// value another session committed while it was open.
    pub fn restore_touched(&mut self, snapshot: &Catalog, touched: &Touched) {
        let (Some(current), Some(before)) = (
            self.database_mut(&touched.database),
            snapshot.database(&touched.database),
        ) else {
            return;
        };
        for key in &touched.tables {
            let created = !before.tables.contains_key(key);
            let snapshot = before.tables.get(key).cloned();
            if created {
                current.remove_table(key);
                continue;
            }
            if touched.unkeyed.contains(key) {
                if let Some(table) = snapshot {
                    current.tables.insert(key.clone(), table);
                }
                continue;
            }
            if let Some(rows) = touched.rows.get(key) {
                if let Some(table) = current.table_mut(key) {
                    restore_rows(table, rows);
                }
                continue;
            }
            if let Some(table) = snapshot {
                current.tables.insert(key.clone(), table);
            }
        }
        for key in &touched.views {
            match before.views.get(key) {
                Some(view) => {
                    current.views.insert(key.clone(), Arc::clone(view));
                }
                None => {
                    current.remove_view(key);
                }
            }
        }
        for key in &touched.routines {
            match before.routines.get(key) {
                Some(routine) => {
                    current.routines.insert(key.clone(), Arc::clone(routine));
                }
                None => {
                    current.remove_routine(key);
                }
            }
        }
        for key in &touched.triggers {
            match before.triggers.get(key) {
                Some(trigger) => {
                    current.triggers.insert(key.clone(), Arc::clone(trigger));
                }
                None => {
                    current.remove_trigger(key);
                }
            }
        }
        for key in &touched.sequences {
            match before.sequences.get(key) {
                Some(sequence) => {
                    current.sequences.insert(key.clone(), Arc::clone(sequence));
                }
                None => {
                    current.remove_sequence(key);
                }
            }
        }
    }

    /// Applies the committed changes in `touched` (using `live` for DDL and
    /// unkeyed tables) into this committed catalog, and records the commit
    /// sequence number for every modified row/table in `row_versions`.
    pub(crate) fn apply_touched(
        &mut self,
        live: &Catalog,
        touched: &Touched,
        commit_seq: u64,
        row_versions: &mut std::collections::HashMap<(String, String, String), u64>,
    ) {
        if touched.is_empty() {
            return;
        }
        let db_norm = normalize(&touched.database);
        let (Some(committed), Some(live_db)) = (
            self.database_mut(&touched.database),
            live.database(&touched.database),
        ) else {
            return;
        };
        for key in &touched.tables {
            let Some(live_table) = live_db.tables.get(key) else {
                committed.tables.remove(key);
                row_versions.insert((db_norm.clone(), key.clone(), String::new()), commit_seq);
                continue;
            };
            if !committed.tables.contains_key(key)
                || touched.unkeyed.contains(key)
                || !touched.rows.contains_key(key)
            {
                committed.tables.insert(key.clone(), Arc::clone(live_table));
                row_versions.insert((db_norm.clone(), key.clone(), String::new()), commit_seq);
                continue;
            }
            if let Some(rows) = touched.rows.get(key)
                && let Some(table) = committed.tables.get_mut(key).map(Arc::make_mut)
            {
                apply_rows(table, rows);
                for undo in rows {
                    let row_key = row_key_string(&undo.key);
                    row_versions.insert((db_norm.clone(), key.clone(), row_key), commit_seq);
                }
            }
        }
        for key in &touched.views {
            match live_db.views.get(key) {
                Some(view) => {
                    committed.views.insert(key.clone(), Arc::clone(view));
                }
                None => {
                    committed.views.remove(key);
                }
            }
        }
        for key in &touched.routines {
            match live_db.routines.get(key) {
                Some(routine) => {
                    committed.routines.insert(key.clone(), Arc::clone(routine));
                }
                None => {
                    committed.routines.remove(key);
                }
            }
        }
        for key in &touched.triggers {
            match live_db.triggers.get(key) {
                Some(trigger) => {
                    committed.triggers.insert(key.clone(), Arc::clone(trigger));
                }
                None => {
                    committed.triggers.remove(key);
                }
            }
        }
        for key in &touched.sequences {
            match live_db.sequences.get(key) {
                Some(sequence) => {
                    committed
                        .sequences
                        .insert(key.clone(), Arc::clone(sequence));
                }
                None => {
                    committed.sequences.remove(key);
                }
            }
        }
    }

    /// A catalog with `master`, `tempdb` and the default `demo` database.
    #[must_use]
    pub fn new() -> Self {
        let mut databases = BTreeMap::new();
        for name in ["master", "tempdb", "demo"] {
            databases.insert(normalize(name), Arc::new(Database::new(name)));
        }
        Self { databases }
    }

    /// Adds a database if it is not already present.
    pub fn ensure_database(&mut self, name: &str) {
        self.databases
            .entry(normalize(name))
            .or_insert_with(|| Arc::new(Database::new(name)));
    }

    /// Adds or replaces a database, as `RESTORE DATABASE … WITH REPLACE` does.
    pub fn insert_database(&mut self, database: Database) {
        let key = normalize(database.name.as_str());
        self.databases.insert(key, Arc::new(database));
    }

    /// `DROP DATABASE`: removes the database and everything in it.
    pub fn remove_database(&mut self, name: &str) -> bool {
        self.databases.remove(&normalize(name)).is_some()
    }

    #[must_use]
    pub fn database(&self, name: &str) -> Option<&Database> {
        self.databases.get(&normalize(name)).map(Arc::as_ref)
    }

    pub fn database_mut(&mut self, name: &str) -> Option<&mut Database> {
        self.databases.get_mut(&normalize(name)).map(Arc::make_mut)
    }

    #[must_use]
    pub fn contains_database(&self, name: &str) -> bool {
        self.databases.contains_key(&normalize(name))
    }

    pub fn databases(&self) -> impl Iterator<Item = &Database> {
        self.databases.values().map(Arc::as_ref)
    }
}

/// SQL Server identifiers are case-insensitive under the default collation.
#[must_use]
pub fn normalize(identifier: &str) -> String {
    identifier
        .trim_matches(|character: char| character == '[' || character == ']')
        .to_lowercase()
}

/// The object name without a database or schema prefix.
#[must_use]
pub fn resolve_name(identifier: &str) -> &str {
    identifier
        .rsplit('.')
        .map(|part| part.trim_matches(|character| character == '[' || character == ']'))
        .find(|part| !part.is_empty())
        .unwrap_or(identifier)
}
