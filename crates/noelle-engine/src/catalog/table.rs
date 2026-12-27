//! Base tables and their declared shape.
//!
//! A [`Table`] carries everything the schema script declared: the column list
//! with declared types and nullability, identity columns, defaults, keys and
//! indexes. Rows are stored inline; there is no storage engine behind them.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Mutex, PoisonError};

use noelle_types::{Column, SqlType, SqlValue};

use crate::ir::{Expr, Identity};

/// One declared column.
#[derive(Debug, Clone)]
pub struct TableColumn {
    pub name: String,
    /// NUMERIC shares DECIMAL's representation but retains its catalog name.
    pub declared_numeric: bool,
    pub data_type: SqlType,
    /// `true` when declared `NUMERIC` (system_type_id 108) rather than
    /// `DECIMAL` (system_type_id 106).
    pub is_numeric: bool,
    pub nullable: bool,
    pub identity: Option<Identity>,
    /// The `DEFAULT` expression, unevaluated until a row omits the column.
    pub default: Option<Expr>,
    /// The name given by `CONSTRAINT <name> DEFAULT …`, which `ALTER TABLE …
    /// DROP CONSTRAINT` addresses.
    pub default_constraint: Option<String>,
}

impl TableColumn {
    #[must_use]
    pub fn new(name: impl Into<String>, data_type: SqlType, nullable: bool) -> Self {
        Self {
            name: name.into(),
            declared_numeric: false,
            data_type,
            is_numeric: false,
            nullable,
            identity: None,
            default: None,
            default_constraint: None,
        }
    }

    #[must_use]
    pub fn not_null(name: impl Into<String>, data_type: SqlType) -> Self {
        Self::new(name, data_type, false)
    }

    #[must_use]
    pub fn nullable(name: impl Into<String>, data_type: SqlType) -> Self {
        Self::new(name, data_type, true)
    }

    #[must_use]
    pub fn with_identity(mut self, identity: Identity) -> Self {
        self.identity = Some(identity);
        self
    }

    #[must_use]
    pub fn with_default(mut self, default: Expr) -> Self {
        self.default = Some(default);
        self
    }

    /// The column as the wire protocol advertises it.
    #[must_use]
    pub fn result_column(&self) -> Column {
        Column::new(self.name.clone(), self.data_type, self.nullable)
    }
}

/// A primary-key or unique constraint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyConstraint {
    pub name: Option<String>,
    pub columns: Vec<String>,
    pub clustered: bool,
}

impl KeyConstraint {
    #[must_use]
    pub fn new<N, C>(name: N, columns: C) -> Self
    where
        N: Into<String>,
        C: IntoIterator,
        C::Item: Into<String>,
    {
        Self {
            name: Some(name.into()),
            columns: columns.into_iter().map(Into::into).collect(),
            clustered: false,
        }
    }

    #[must_use]
    pub fn with_clustered(mut self, clustered: bool) -> Self {
        self.clustered = clustered;
        self
    }
}

/// A foreign-key constraint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignKey {
    pub name: Option<String>,
    pub columns: Vec<String>,
    pub referenced_table: String,
    pub referenced_columns: Vec<String>,
    /// `ON DELETE CASCADE`: the parent delete removes the child rows.
    pub on_delete_cascade: bool,
    /// `ON UPDATE CASCADE`: the parent key update propagates to the child rows.
    pub on_update_cascade: bool,
}

impl ForeignKey {
    #[must_use]
    pub fn new<N, C, T, R>(name: N, columns: C, referenced_table: T, referenced_columns: R) -> Self
    where
        N: Into<String>,
        C: IntoIterator,
        C::Item: Into<String>,
        T: Into<String>,
        R: IntoIterator,
        R::Item: Into<String>,
    {
        Self {
            name: Some(name.into()),
            columns: columns.into_iter().map(Into::into).collect(),
            referenced_table: referenced_table.into(),
            referenced_columns: referenced_columns.into_iter().map(Into::into).collect(),
            on_delete_cascade: false,
            on_update_cascade: false,
        }
    }
}

/// A `CHECK` constraint declared on a table or a column.
#[derive(Debug, Clone, PartialEq)]
pub struct CheckConstraint {
    pub name: String,
    /// The column this constraint was declared on, if column-level.
    pub column: Option<String>,
    pub expr: Expr,
}

/// A secondary index declared with `CREATE INDEX`.
#[derive(Debug, Clone, PartialEq)]
pub struct Index {
    pub name: String,
    pub columns: Vec<String>,
    /// Covering columns from `INCLUDE (…)`, not part of the key.
    pub include: Vec<String>,
    pub unique: bool,
    /// `WHERE <predicate>` from a filtered index. Stored as catalog metadata:
    /// the simulator keeps one row list per table, so the predicate does not
    /// change which rows exist.
    pub filter: Option<Expr>,
}

type KeyPositions = HashMap<Vec<String>, usize>;
type UniqueCache = Mutex<HashMap<String, (usize, KeyPositions)>>;

/// A table and its rows.
#[derive(Debug)]
pub struct Table {
    pub schema: String,
    pub name: String,
    pub columns: Vec<TableColumn>,
    pub rows: Vec<Vec<SqlValue>>,
    pub primary_key: Option<KeyConstraint>,
    pub uniques: Vec<KeyConstraint>,
    pub foreign_keys: Vec<ForeignKey>,
    pub checks: Vec<CheckConstraint>,
    pub indexes: Vec<Index>,
    /// Whether Change Data Capture (`sys.sp_cdc_enable_table`) is enabled on this table.
    pub is_tracked_by_cdc: bool,
    /// Constraints disabled with `ALTER TABLE … NOCHECK CONSTRAINT`, by name.
    /// The `ALL` form expands to every constraint that exists at that moment,
    /// so a constraint added later starts enabled.
    disabled_constraints: BTreeSet<String>,
    /// Next value per identity column, keyed by column position.
    identity_next: BTreeMap<usize, i64>,
    /// Whether the identity has handed out (or observed) a value since the
    /// table was created or truncated. `DBCC CHECKIDENT … RESEED n` on an
    /// unused identity makes `n` itself the next value, as SQL Server does.
    identity_used: bool,
    /// Key tuples of the primary and unique constraints, built from `rows`
    /// on first use, together with the row count they describe. Appends
    /// extend the cache. A replacement gets its own index: snapshots can
    /// have the same cardinality and different keys.
    unique_cache: UniqueCache,
    /// (column, rows examined, position of maximum). Unlike an `Arc<Table>`,
    /// a row replacement must start with an independent empty cache.
    primary_max: Mutex<Option<(usize, usize, usize)>>,
}

impl Clone for Table {
    fn clone(&self) -> Self {
        self.with_rows(self.rows.clone())
    }
}

impl Table {
    pub(crate) fn with_rows(&self, rows: Vec<Vec<SqlValue>>) -> Self {
        Self {
            schema: self.schema.clone(),
            name: self.name.clone(),
            columns: self.columns.clone(),
            rows,
            primary_key: self.primary_key.clone(),
            uniques: self.uniques.clone(),
            foreign_keys: self.foreign_keys.clone(),
            checks: self.checks.clone(),
            indexes: self.indexes.clone(),
            is_tracked_by_cdc: self.is_tracked_by_cdc,
            disabled_constraints: self.disabled_constraints.clone(),
            identity_next: self.identity_next.clone(),
            identity_used: self.identity_used,
            unique_cache: Mutex::default(),
            primary_max: Mutex::default(),
        }
    }
}

impl Table {
    #[must_use]
    pub fn new(
        schema: impl Into<String>,
        name: impl Into<String>,
        columns: Vec<TableColumn>,
    ) -> Self {
        Self {
            schema: schema.into(),
            name: name.into(),
            columns,
            rows: Vec::new(),
            primary_key: None,
            uniques: Vec::new(),
            foreign_keys: Vec::new(),
            checks: Vec::new(),
            indexes: Vec::new(),
            is_tracked_by_cdc: false,
            disabled_constraints: BTreeSet::new(),
            identity_next: BTreeMap::new(),
            identity_used: false,
            unique_cache: Mutex::default(),
            primary_max: Mutex::default(),
        }
    }

    #[must_use]
    pub fn with_primary_key(mut self, constraint: KeyConstraint) -> Self {
        self.primary_key = Some(constraint);
        self
    }

    #[must_use]
    pub fn with_unique(mut self, constraint: KeyConstraint) -> Self {
        self.uniques.push(constraint);
        self
    }

    #[must_use]
    pub fn with_foreign_key(mut self, constraint: ForeignKey) -> Self {
        self.foreign_keys.push(constraint);
        self
    }

    #[must_use]
    pub fn with_check(mut self, constraint: CheckConstraint) -> Self {
        self.checks.push(constraint);
        self
    }

    /// `schema.name`, as the catalog stores and reports it.
    #[must_use]
    pub fn qualified_name(&self) -> String {
        format!("{}.{}", self.schema, self.name)
    }

    #[must_use]
    pub fn column_index(&self, name: &str) -> Option<usize> {
        let name = name.trim_matches(|character| character == '[' || character == ']');
        self.columns
            .iter()
            .position(|column| column.name.eq_ignore_ascii_case(name))
    }

    #[must_use]
    pub fn column(&self, index: usize) -> Option<&TableColumn> {
        self.columns.get(index)
    }

    /// Turns foreign-key enforcement off for `name`, or for every constraint
    /// when `name` is `None` (`NOCHECK CONSTRAINT ALL`).
    ///
    /// `ALL` records the constraints that exist now rather than a sentinel:
    /// a constraint added later is a new object and starts enabled.
    pub fn disable_constraints(&mut self, name: Option<&str>) {
        match name {
            Some(name) => {
                self.disabled_constraints.insert(constraint_key(name));
            }
            None => {
                self.disabled_constraints.clear();
                for (index, foreign_key) in self.foreign_keys.iter().enumerate() {
                    let key = foreign_key
                        .name
                        .as_deref()
                        .map_or_else(|| format!("#fk:{index}"), constraint_key);
                    self.disabled_constraints.insert(key);
                }
                for check in &self.checks {
                    self.disabled_constraints
                        .insert(constraint_key(&check.name));
                }
            }
        }
    }

    /// Re-enables the constraints disabled by [`Table::disable_constraints`].
    /// SQL Server validates existing rows only for the `WITH CHECK` spelling;
    /// the `WITH NOCHECK` spelling enables enforcement without a scan.
    pub fn enable_constraints(&mut self, name: Option<&str>) {
        match name {
            Some(name) => {
                self.disabled_constraints.remove(&constraint_key(name));
            }
            None => self.disabled_constraints.clear(),
        }
    }

    /// Whether `name` is off. With `None`, true only when every constraint
    /// that exists is off (the `ALL` form).
    #[must_use]
    pub fn constraints_disabled(&self, name: Option<&str>) -> bool {
        match name {
            Some(name) => self.disabled_constraints.contains(&constraint_key(name)),
            None => {
                let all_checks = self
                    .checks
                    .iter()
                    .all(|check| self.constraints_disabled(Some(&check.name)));
                let all_foreign_keys = self.foreign_keys.iter().enumerate().all(|(index, fk)| {
                    fk.name.as_deref().map_or_else(
                        || self.disabled_constraints.contains(&format!("#fk:{index}")),
                        |name| self.constraints_disabled(Some(name)),
                    )
                });
                (!self.checks.is_empty() || !self.foreign_keys.is_empty())
                    && all_checks
                    && all_foreign_keys
            }
        }
    }

    /// The single identity column, if the table declares one.
    #[must_use]
    pub fn identity_column(&self) -> Option<usize> {
        self.columns
            .iter()
            .position(|column| column.identity.is_some())
    }

    /// INSERT allocates identities during validation, before publishing rows.
    /// Restore the counter on statement failure, including lock waits.
    pub(crate) fn stage_insert<T, E>(
        &mut self,
        apply: impl FnOnce(&mut Self) -> Result<T, E>,
    ) -> Result<T, E> {
        let next = self.identity_next.clone();
        let used = self.identity_used;
        let result = apply(self);
        if result.is_err() {
            self.identity_next = next;
            self.identity_used = used;
        }
        result
    }

    /// Resets `IDENTITY` to its seed, which is what `TRUNCATE` and
    /// `DBCC CHECKIDENT(table, RESEED)` do.
    pub fn reset_identity(&mut self) {
        let Some(index) = self.identity_column() else {
            return;
        };
        let seed = self.columns[index]
            .identity
            .map_or(1, |identity| identity.seed);
        self.identity_next.insert(index, seed);
        self.identity_used = false;
    }

    /// Assigns the next value for an identity column and advances the seed.
    ///
    /// Returns `None` when the column is not an identity.
    pub fn next_identity(&mut self, index: usize) -> Option<i64> {
        let identity = self.columns.get(index)?.identity?;
        if !self.identity_next.contains_key(&index) {
            // Explicit `IDENTITY_INSERT` values move the generator past them,
            // as SQL Server does; an empty table starts at the declared seed.
            let highest = self
                .rows
                .iter()
                .filter_map(|row| row.get(index))
                .filter_map(Self::integer_value)
                .max();
            let next = highest.map_or(identity.seed, |value| {
                value.saturating_add(identity.increment)
            });
            self.identity_next.insert(index, next);
        }
        let next = self.identity_next.get_mut(&index)?;
        let value = *next;
        *next = next.saturating_add(identity.increment);
        self.identity_used = true;
        Some(value)
    }

    /// The integer an identity column holds, if it is numeric.
    fn integer_value(value: &SqlValue) -> Option<i64> {
        match value {
            SqlValue::TinyInt(value) => Some(i64::from(*value)),
            SqlValue::SmallInt(value) => Some(i64::from(*value)),
            SqlValue::Int(value) => Some(i64::from(*value)),
            SqlValue::BigInt(value) => Some(*value),
            SqlValue::Decimal(value) => value.to_string().parse::<i64>().ok(),
            _ => None,
        }
    }

    /// `DBCC CHECKIDENT … RESEED`: the next generated value is one increment
    /// past `current`, or `current` itself when the identity has not been used
    /// since the table was created or truncated.
    pub fn reseed_identity(&mut self, current: Option<i64>) {
        let Some(index) = self.identity_column() else {
            return;
        };
        // `DBCC CHECKIDENT(table)` without a value moves the current identity
        // up to the column's highest value when it is behind, and never down.
        let Some(value) = current else {
            let Some(identity) = self.columns[index].identity else {
                return;
            };
            let highest = self
                .rows
                .iter()
                .filter_map(|row| row.get(index))
                .filter_map(Self::integer_value)
                .max();
            if let Some(highest) = highest {
                let next = highest.saturating_add(identity.increment);
                let current = self.identity_next.entry(index).or_insert(identity.seed);
                if *current < next {
                    *current = next;
                }
                self.identity_used = true;
            }
            return;
        };
        let increment = self.columns[index]
            .identity
            .map_or(1, |identity| identity.increment);
        let used = self.identity_used || !self.rows.is_empty();
        let next = if used {
            value.saturating_add(increment)
        } else {
            value
        };
        self.identity_next.insert(index, next);
    }

    /// The current identity value, for `DBCC CHECKIDENT` without `RESEED`.
    #[must_use]
    pub fn current_identity(&self, index: usize) -> Option<i64> {
        let identity = self.columns.get(index)?.identity?;
        let next = self
            .identity_next
            .get(&index)
            .copied()
            .unwrap_or(identity.seed);
        // An unused identity reports the value its first insert will get.
        if !self.identity_used && self.rows.is_empty() {
            return Some(next);
        }
        Some(next.saturating_sub(identity.increment))
    }

    /// Moves the identity sequence past a value inserted under
    /// `SET IDENTITY_INSERT … ON`, so later generated values stay unique.
    pub fn observe_identity(&mut self, index: usize, value: i64) {
        let Some(identity) = self.columns.get(index).and_then(|column| column.identity) else {
            return;
        };
        let next = self.identity_next.entry(index).or_insert(identity.seed);
        let candidate = value.saturating_add(identity.increment);
        if candidate > *next {
            *next = candidate;
        }
        self.identity_used = true;
    }

    /// The column shapes a `SELECT` advertises before any row is produced.
    #[must_use]
    pub fn result_columns(&self) -> Vec<Column> {
        self.columns
            .iter()
            .map(TableColumn::result_column)
            .collect()
    }

    pub fn push_row(&mut self, row: Vec<SqlValue>) {
        debug_assert_eq!(
            row.len(),
            self.columns.len(),
            "row arity must match the table columns"
        );
        self.rows.push(row);
        self.invalidate_unique_keys();
    }

    pub(crate) fn maximum_key_row(
        &self,
        column: usize,
        greater: impl Fn(&SqlValue, &SqlValue) -> bool,
    ) -> Option<&Vec<SqlValue>> {
        let mut cache = self
            .primary_max
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (start, mut best) = match *cache {
            Some((index, count, best)) if index == column && count <= self.rows.len() => {
                (count, best)
            }
            _ => {
                self.rows.first()?.get(column)?;
                (1, 0)
            }
        };
        for i in start..self.rows.len() {
            if greater(self.rows[i].get(column)?, self.rows[best].get(column)?) {
                best = i;
            }
        }
        *cache = Some((column, self.rows.len(), best));
        self.rows.get(best)
    }

    /// Clears the cached key sets after any row mutation other than an
    /// append. An insert that appends calls [`Self::remember_inserted_keys`].
    pub fn invalidate_unique_keys(&self) {
        *self
            .primary_max
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
        self.unique_cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    /// The first row of `rows` whose key duplicates an existing row or an
    /// earlier row of the same statement. `None` also means the key columns
    /// do not resolve on this table.
    #[must_use]
    pub fn duplicate_insert(&self, columns: &[String], rows: &[Vec<SqlValue>]) -> Option<usize> {
        let indices = self.key_indices(columns)?;
        let cache_key = key_cache_key(columns);
        let mut cache = self
            .unique_cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let current = cache
            .get(&cache_key)
            .is_some_and(|(count, _)| *count == self.rows.len());
        if !current {
            let rebuilt: KeyPositions = self
                .rows
                .iter()
                .enumerate()
                .map(|(i, row)| (key_tuple(row, &indices), i))
                .collect();
            let entry = cache.entry(cache_key.clone()).or_default();
            *entry = (self.rows.len(), rebuilt);
        }
        let seen = &cache[&cache_key].1;
        let mut fresh = HashSet::with_capacity(rows.len());
        for (position, row) in rows.iter().enumerate() {
            let key = key_tuple(row, &indices);
            if seen.contains_key(&key) || !fresh.insert(key) {
                return Some(position);
            }
        }
        None
    }

    /// Adds the keys of rows that were appended to `rows`. Call it only after
    /// the rows are part of the table; an entry that describes a different
    /// row count is dropped and the next check rebuilds it from the rows.
    pub fn remember_inserted_keys(&self, rows: &[Vec<SqlValue>]) {
        if rows.is_empty() {
            return;
        }
        let mut cache = self
            .unique_cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if cache.is_empty() {
            return;
        }
        let before = self.rows.len() - rows.len();
        let keys = self
            .primary_key
            .iter()
            .chain(&self.uniques)
            .map(|key| key.columns.as_slice())
            .chain(
                self.indexes
                    .iter()
                    .filter(|index| index.unique)
                    .map(|index| index.columns.as_slice()),
            );
        for columns in keys {
            let key = key_cache_key(columns);
            let Some((count, seen)) = cache.get_mut(&key) else {
                continue;
            };
            if *count != before {
                cache.remove(&key);
                continue;
            }
            let Some(indices) = self.key_indices(columns) else {
                cache.remove(&key);
                continue;
            };
            for (i, row) in rows.iter().enumerate() {
                seen.insert(key_tuple(row, &indices), before + i);
            }
            *count = self.rows.len();
        }
    }

    /// A position is only a candidate: scoped UPDATE rechecks its predicate.
    pub(crate) fn primary_position(&self, value: &SqlValue) -> Option<usize> {
        let columns = &self.primary_key.as_ref()?.columns;
        let indices = self.key_indices(columns)?;
        let mut cache = self
            .unique_cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (count, positions) = cache.entry(key_cache_key(columns)).or_default();
        if *count != self.rows.len() {
            *positions = self
                .rows
                .iter()
                .enumerate()
                .map(|(i, row)| (key_tuple(row, &indices), i))
                .collect();
            *count = self.rows.len();
        }
        positions
            .get(&[crate::relational::value_key(value)][..])
            .copied()
    }

    fn key_indices(&self, columns: &[String]) -> Option<Vec<usize>> {
        columns.iter().map(|name| self.column_index(name)).collect()
    }
}

fn key_cache_key(columns: &[String]) -> String {
    columns
        .iter()
        .map(|column| column.to_ascii_lowercase())
        .collect::<Vec<_>>()
        .join("\u{1f}")
}

fn key_tuple(row: &[SqlValue], indices: &[usize]) -> Vec<String> {
    indices
        .iter()
        .map(|index| crate::relational::value_key(&row[*index]))
        .collect()
}

/// Case-insensitive key for a constraint name.
fn constraint_key(name: &str) -> String {
    name.trim_matches(|character| character == '[' || character == ']')
        .to_ascii_lowercase()
}
