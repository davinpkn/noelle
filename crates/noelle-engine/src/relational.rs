//! Relational execution: scans, joins, grouping, windows and set operations.
//!
//! The executor materialises relations ([`Relation`]) and evaluates the IR over
//! them. Column references resolve against a stack of frames: an inner query's
//! tables shadow an outer query's, which is what makes correlated `APPLY`,
//! scalar subqueries and `EXISTS` work. CTE bindings are carried in the same
//! context but are scoped to one statement: they are never stored on the
//! session, so a later statement that names one gets Msg 208.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use chrono::{NaiveDate, NaiveDateTime, NaiveTime, Timelike};
use noelle_types::{Collation, Column, MAX_LENGTH, ResultSet, SqlType, SqlValue};
use rust_decimal::Decimal;
use uuid::Uuid;

use crate::catalog::{Database, normalize};
use crate::error::EngineError;
use crate::executor::Session;
use crate::ir::{
    BinaryOp, Cte, Expr, ForXml, Join, JoinConstraint, JoinOperator, OrderByExpr, Query, Select,
    SetExpr, SetOperator, TableFactor, TableWithJoins, Top, UnaryOp, WindowFrame, WindowFrameBound,
    WindowFrameUnits, WindowSpec,
};
use crate::locks::{Mode, Request, Resource};

/// Marker for the representative row of an empty aggregate group.
const NO_ROW: usize = usize::MAX;

/// One column of a relation, with the qualifier it was exposed under.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Field {
    pub name: String,
    pub qualifier: Option<String>,
    pub data_type: SqlType,
}

/// A materialised relation: the shape every relational node produces.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Relation {
    pub fields: Vec<Field>,
    pub rows: Vec<Vec<SqlValue>>,
    /// Field positions by normalised name, built on the first column lookup.
    names: NameIndex,
}

/// A relation's field positions by normalised name. A column reference is
/// resolved once per row, and a wide join result has hundreds of fields, so
/// scanning them per reference dominated query time. A clone starts empty,
/// and an index built for a different field count is rebuilt.
#[derive(Default)]
struct NameIndex(std::cell::OnceCell<(usize, HashMap<String, Vec<usize>>)>);

impl Clone for NameIndex {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl PartialEq for NameIndex {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl std::fmt::Debug for NameIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NameIndex")
    }
}

impl Relation {
    pub(crate) fn from_fields(fields: Vec<Field>, rows: Vec<Vec<SqlValue>>) -> Self {
        Self {
            fields,
            rows,
            names: NameIndex::default(),
        }
    }

    /// Resolve without cloning a vector of candidates for every row.
    pub(crate) fn field_index(
        &self,
        qualifier: Option<&str>,
        name: &str,
    ) -> Result<Option<usize>, EngineError> {
        // Correlated seeks frequently yield zero or one row. Building a map
        // and one Vec per column costs more than a few direct comparisons.
        let qualified = |index: &usize| {
            qualifier.is_none_or(|q| {
                self.fields[*index]
                    .qualifier
                    .as_deref()
                    .is_some_and(|owner| qualifier_equals(owner, q))
            })
        };
        if self.fields.len() <= 8 || (self.rows.len() <= 1 && self.fields.len() <= 32) {
            let mut matches = (0..self.fields.len())
                .filter(|&i| identifiers_equal(&self.fields[i].name, name))
                .filter(qualified);
            let first = matches.next();
            return if matches.next().is_some() {
                Err(ambiguous_column(name))
            } else {
                Ok(first)
            };
        }
        let build = || {
            let mut map: HashMap<String, Vec<usize>> = HashMap::with_capacity(self.fields.len());
            for (index, field) in self.fields.iter().enumerate() {
                map.entry(normalize(&field.name)).or_default().push(index);
            }
            (self.fields.len(), map)
        };
        let (count, map) = self.names.0.get_or_init(build);
        let rebuilt;
        let map = if *count == self.fields.len() {
            map
        } else {
            rebuilt = build();
            &rebuilt.1
        };
        let Some(indices) = map.get(&normalize(name)) else {
            return Ok(None);
        };
        let mut matches = indices.iter().copied().filter(qualified);
        let first = matches.next();
        if matches.next().is_some() {
            return Err(ambiguous_column(name));
        }
        Ok(first)
    }
}

impl Relation {
    fn single_empty_row() -> Self {
        Self {
            names: NameIndex::default(),
            fields: Vec::new(),
            rows: vec![Vec::new()],
        }
    }

    fn from_table(alias: Option<&str>, name: &str, table: &crate::catalog::Table) -> Self {
        Self::table_with_rows(alias, name, table, table.rows.clone())
    }

    fn from_schema(
        alias: Option<&str>,
        name: &str,
        columns: &[crate::catalog::TableColumn],
        rows: Vec<Vec<SqlValue>>,
    ) -> Self {
        let object = name.rsplit_once('.').map_or(name, |(_, object)| object);
        let qualifier = alias.unwrap_or(object).to_owned();
        Self {
            names: NameIndex::default(),
            fields: columns
                .iter()
                .map(|column| Field {
                    name: column.name.clone(),
                    qualifier: Some(qualifier.clone()),
                    data_type: column.data_type,
                })
                .collect(),
            rows,
        }
    }

    fn table_with_rows(
        alias: Option<&str>,
        name: &str,
        table: &crate::catalog::Table,
        rows: Vec<Vec<SqlValue>>,
    ) -> Self {
        Self::from_schema(alias, name, &table.columns, rows)
    }

    fn with_qualifier(mut self, alias: Option<&str>) -> Self {
        if let Some(alias) = alias {
            for field in &mut self.fields {
                field.qualifier = Some(alias.to_owned());
            }
        }
        self
    }

    fn rename_columns(mut self, columns: &[String], object: &str) -> Result<Self, EngineError> {
        if columns.is_empty() {
            return Ok(self);
        }
        if columns.len() > self.fields.len() {
            return Err(EngineError::new(
                8158,
                16,
                1,
                format!("'{object}' has more columns than were specified in the column list."),
                1,
            ));
        }
        for (field, name) in self.fields.iter_mut().zip(columns) {
            field.name.clone_from(name);
        }
        Ok(self)
    }

    pub(crate) fn into_result_set(self) -> ResultSet {
        let columns = self
            .fields
            .into_iter()
            .map(|field| Column::nullable(field.name, field.data_type))
            .collect();
        ResultSet {
            columns,
            rows: self.rows,
        }
    }
}

/// One row of an evaluation frame. `group` is set while evaluating the select
/// list or `HAVING` of a grouped query. `ordinal` is the logical row number
/// used to index window results; it differs from `row` for grouped queries.
#[derive(Debug, Clone, Copy)]
struct Frame<'a> {
    relation: &'a Relation,
    row: usize,
    ordinal: usize,
    group: Option<&'a [usize]>,
}

/// A set of source rows that form one group.
#[derive(Debug, Clone)]
struct Group {
    representative: usize,
    rows: Vec<usize>,
}

/// Pre-computed window-function results, keyed by their IR expression.
type Windows = Vec<(Expr, Vec<SqlValue>)>;

/// Evaluation context: the session, the frame stack (innermost last) and the
/// CTE environments visible to the current statement (innermost last).
#[derive(Debug, Clone)]
struct Ctx<'a> {
    session: &'a Session,
    frames: Vec<Frame<'a>>,
    ctes: Rc<Vec<(String, Relation)>>,
    windows: Option<Rc<Windows>>,
    /// Parameters of the scalar function being evaluated. They shadow the
    /// session's variables, which a function cannot see anyway.
    variables: Option<Rc<HashMap<String, SqlValue>>>,
    /// The `WHERE` conjuncts of the innermost `SELECT`. A reader only waits
    /// on another session's locked row when the row could pass them, and a
    /// scan seeks on an equality among them.
    filters: Option<Rc<Vec<&'a Expr>>>,
    /// The names the innermost `SELECT`'s `FROM` exposes. A seek value must
    /// not come from one of them: those rows are not bound yet.
    from_names: Rc<Vec<String>>,
}

impl<'a> Ctx<'a> {
    fn root(session: &'a Session) -> Self {
        Self {
            session,
            frames: Vec::new(),
            ctes: Rc::new(Vec::new()),
            windows: None,
            variables: None,
            filters: None,
            from_names: Rc::new(Vec::new()),
        }
    }

    fn with_filters(&self, selection: Option<&'a Expr>, from: &[TableWithJoins]) -> Self {
        let mut next = self.clone();
        let mut names = Vec::new();
        for item in from {
            collect_from_names(item, &mut names);
        }
        next.from_names = Rc::new(names);
        next.filters = selection.map(|selection| {
            let mut conjuncts = Vec::new();
            collect_conjuncts(selection, &mut conjuncts);
            Rc::new(conjuncts)
        });
        next
    }

    fn with_frame(&self, frame: Frame<'a>) -> Self {
        let mut next = self.clone();
        next.frames.push(frame);
        next
    }

    fn with_ctes(&self, ctes: Rc<Vec<(String, Relation)>>) -> Self {
        let mut next = self.clone();
        next.ctes = ctes;
        next
    }

    fn with_windows(&self, windows: Rc<Windows>) -> Self {
        let mut next = self.clone();
        next.windows = Some(windows);
        next
    }

    fn with_last_row(&self, row: usize) -> Self {
        let mut next = self.clone();
        if let Some(frame) = next.frames.last_mut() {
            frame.row = row;
            frame.ordinal = row;
            frame.group = None;
        }
        next
    }

    fn lookup_cte(&self, name: &str) -> Option<&Relation> {
        let key = normalize(name);
        self.ctes
            .iter()
            .rev()
            .find_map(|(cte, relation)| (cte == &key).then_some(relation))
    }
}

/// Builds the logical frame for row `index` of a select's source relation.
fn logical_frame<'a>(
    relation: &'a Relation,
    groups: Option<&'a [Group]>,
    index: usize,
) -> Frame<'a> {
    match groups {
        Some(groups) => Frame {
            relation,
            row: groups[index].representative,
            ordinal: index,
            group: Some(&groups[index].rows),
        },
        None => Frame {
            relation,
            row: index,
            ordinal: index,
            group: None,
        },
    }
}

fn logical_count(relation: &Relation, groups: Option<&[Group]>) -> usize {
    groups.map_or(relation.rows.len(), <[Group]>::len)
}

/// Executes one statement-level query.
pub(crate) fn execute(
    session: &Session,
    database: &Database,
    query: &Query,
) -> Result<Relation, EngineError> {
    QueryExecutor::new(database).execute_query(&Ctx::root(session), query)
}

/// Evaluates `SELECT @v = expr, … FROM …` row-by-row so expressions like
/// `SELECT @s = @s + col FROM …` accumulate across rows, matching SQL Server.
/// Returns `Ok(None)` when the query has aggregates, windows, `DISTINCT`,
/// `TOP`, `ORDER BY`, `OFFSET`/`FETCH`, or CTEs so the caller falls back to
/// `execute_query`.
pub(crate) fn execute_select_assign_accumulating(
    session: &mut Session,
    database: &Database,
    assign: &crate::ir::SelectAssign,
) -> Result<Option<usize>, EngineError> {
    if !assign.query.with.is_empty()
        || assign.query.offset.is_some()
        || assign.query.fetch.is_some()
    {
        return Ok(None);
    }
    let SetExpr::Select(select) = &assign.query.body else {
        return Ok(None);
    };
    if select.distinct
        || select.top.is_some()
        || !select.group_by.is_empty()
        || select.having.is_some()
        || select.from.is_empty()
        || select.projection.iter().any(|item| {
            let mut wins = Vec::new();
            collect_window_exprs(&item.expr, &mut wins);
            contains_aggregate(&item.expr) || !wins.is_empty()
        })
    {
        return Ok(None);
    }
    let executor = QueryExecutor::new(database);
    let source = {
        let ctx = Ctx::root(session);
        let scan_ctx = ctx.with_filters(select.selection.as_ref(), &select.from);
        let (source, selection) = executor.execute_from_with_predicate(
            &scan_ctx,
            &select.from,
            select.selection.as_ref(),
            None,
        )?;
        match &selection {
            Some(predicate) => {
                let frame = Frame {
                    relation: &source,
                    row: NO_ROW,
                    ordinal: 0,
                    group: None,
                };
                let filter_ctx = ctx.with_frame(frame);
                let mut rows = Vec::with_capacity(source.rows.len());
                for (index, row) in source.rows.iter().enumerate() {
                    let row_ctx = filter_ctx.with_last_row(index);
                    if executor.eval(&row_ctx, predicate)?.as_sql_bool() == Some(true) {
                        rows.push(row.clone());
                    }
                }
                Relation {
                    names: NameIndex::default(),
                    fields: source.fields,
                    rows,
                }
            }
            None => source,
        }
    };
    let row_count = source.rows.len();
    let order: Vec<usize> = if assign.query.order_by.is_empty() {
        (0..row_count).collect()
    } else {
        let mut keyed = Vec::with_capacity(row_count);
        {
            let ctx = Ctx::root(session);
            for index in 0..row_count {
                let row_ctx = ctx.with_frame(Frame {
                    relation: &source,
                    row: index,
                    ordinal: index,
                    group: None,
                });
                let mut keys = Vec::with_capacity(assign.query.order_by.len());
                for item in &assign.query.order_by {
                    keys.push(executor.eval(&row_ctx, &item.expr)?);
                }
                keyed.push((index, keys));
            }
        }
        keyed.sort_by(|(_, a), (_, b)| {
            for ((left, right), item) in a.iter().zip(b).zip(&assign.query.order_by) {
                let ord = match (left.is_null(), right.is_null()) {
                    (true, true) => Ordering::Equal,
                    (true, false) => Ordering::Less,
                    (false, true) => Ordering::Greater,
                    (false, false) => compare_values(left, right).unwrap_or(Ordering::Equal),
                };
                let ord = if item.asc.unwrap_or(true) {
                    ord
                } else {
                    ord.reverse()
                };
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            Ordering::Equal
        });
        keyed.into_iter().map(|(index, _)| index).collect()
    };
    for (ordinal, index) in order.into_iter().enumerate() {
        let mut updates = Vec::with_capacity(assign.targets.len());
        {
            let ctx = Ctx::root(session).with_frame(Frame {
                relation: &source,
                row: index,
                ordinal,
                group: None,
            });
            for (target, item) in assign.targets.iter().zip(&select.projection) {
                updates.push((target.clone(), executor.eval(&ctx, &item.expr)?));
            }
        }
        for (target, val) in updates {
            session.set_variable(&target, val);
        }
    }
    Ok(Some(row_count))
}

/// SQL Server's nesting limit for procedures, functions, triggers and views.
const MAX_FUNCTION_NESTING: usize = 32;

/// Control flow inside a scalar user-defined function body.
enum ScalarFlow {
    Normal,
    Break,
    Continue,
    Return(SqlValue),
}

/// Evaluates a scalar user-defined function with pre-evaluated arguments.
///
/// The function runs in an isolated [`Session::function_session`] so it cannot
/// see or mutate the caller's variables, temp tables, table variables, or base
/// tables, and recursive / nested calls are bounded at [`MAX_FUNCTION_NESTING`].
pub(crate) fn eval_scalar_function(
    session: &Session,
    database: &Database,
    routine: &crate::catalog::Routine,
    evaluated_args: &[SqlValue],
) -> Result<SqlValue, EngineError> {
    if session.function_depth >= MAX_FUNCTION_NESTING {
        return Err(EngineError::new(
            217,
            16,
            1,
            "Maximum stored procedure, function, trigger, or view nesting level exceeded (limit 32).",
            1,
        ));
    }
    if evaluated_args.len() > routine.parameters.len() {
        return Err(EngineError::new(
            174,
            15,
            1,
            "The function requires more arguments than were supplied.",
            1,
        ));
    }
    let mut local = Box::new(session.function_session());
    local.function_depth = session.function_depth + 1;
    let executor = QueryExecutor::new(database);
    for (index, parameter) in routine.parameters.iter().enumerate() {
        let value = match evaluated_args.get(index) {
            Some(value) => value.clone(),
            None => match parameter.default.as_ref() {
                Some(expr) => executor.eval(&Ctx::root(&local), expr)?,
                None => SqlValue::Null,
            },
        };
        local.declare_variable_type(&parameter.name, parameter.data_type);
        local.set_variable(&normalize(&parameter.name), value);
    }
    let value = match executor.execute_scalar_block(&mut local, &routine.body)? {
        ScalarFlow::Return(value) => value,
        ScalarFlow::Normal | ScalarFlow::Break | ScalarFlow::Continue => SqlValue::Null,
    };
    match routine.returns {
        Some(data_type) => Ok(truncate_cast(coerce(value, data_type)?, data_type)),
        None => Ok(value),
    }
}

/// Evaluates a scalar expression with no row in scope. Procedural statements
/// (`IF`, `WHILE`, `SET`, `PRINT`) use it so `EXISTS`, `IN (SELECT …)`,
/// `CASE`, `LIKE` and `BETWEEN` behave the same as they do inside a query.
pub(crate) fn eval_statement(
    session: &Session,
    database: &Database,
    expr: &Expr,
) -> Result<SqlValue, EngineError> {
    QueryExecutor::new(database).eval(&Ctx::root(session), expr)
}

/// Builds the relation a `FROM` list produces, for statements that are not
/// queries (`UPDATE … FROM`).
/// Like [`execute_from_tables`], with a CTE list visible to the sources.
pub(crate) fn execute_from_tables_with_ctes(
    session: &Session,
    database: &Database,
    from: &[TableWithJoins],
    with: &[Cte],
) -> Result<Relation, EngineError> {
    let executor = QueryExecutor::new(database);
    let ctx = Ctx::root(session);
    let mut ctes = Vec::new();
    for cte in with {
        let visible = ctx.with_ctes(Rc::new(ctes.clone()));
        let relation = executor.execute_cte(&visible, cte)?;
        ctes.push((normalize(&cte.name), relation));
    }
    let ctx = ctx.with_ctes(Rc::new(ctes));
    executor.execute_from(&ctx, from)
}

/// Evaluates a scalar expression over one row of a joined relation.
pub(crate) fn eval_relation_row(
    session: &Session,
    database: &Database,
    expr: &Expr,
    relation: &Relation,
    row: usize,
) -> Result<SqlValue, EngineError> {
    let frame = Frame {
        relation,
        row,
        ordinal: row,
        group: None,
    };
    QueryExecutor::new(database).eval(&Ctx::root(session).with_frame(frame), expr)
}

/// Evaluates a scalar expression over one row of a table: the shape a `SET`
/// assignment or a `WHERE` predicate of `UPDATE`/`DELETE` sees. Columns are
/// exposed under the table's name, as SQL Server does.
pub(crate) fn eval_row(
    session: &Session,
    database: &Database,
    expr: &Expr,
    columns: &[crate::catalog::TableColumn],
    values: &[SqlValue],
    qualifier: &str,
) -> Result<SqlValue, EngineError> {
    let relation = Relation {
        names: NameIndex::default(),
        fields: columns
            .iter()
            .map(|column| Field {
                name: column.name.clone(),
                qualifier: Some(qualifier.to_owned()),
                data_type: column.data_type,
            })
            .collect(),
        rows: vec![values.to_vec()],
    };
    let frame = Frame {
        relation: &relation,
        row: 0,
        ordinal: 0,
        group: None,
    };
    QueryExecutor::new(database).eval(&Ctx::root(session).with_frame(frame), expr)
}

/// A hash index on one column of a base table: normalised key to row
/// positions.
type SeekIndex = HashMap<String, Vec<usize>>;
type SeekColumns = (String, usize, Option<usize>);

/// A hash index on an equality column, with each bucket ordered by a second
/// date/time column so a correlated `col = ? AND dt BETWEEN ? AND ?` can
/// binary-search its slice instead of scanning the bucket.
type RangeSeekIndex = HashMap<String, Vec<(i64, usize)>>;

/// Which rows of a table a read can reach.
type RowFilter<'a> = dyn Fn(&[SqlValue]) -> bool + 'a;

/// A subquery and its rows, or `None` when it depends on an outer row.
type CachedSubquery = (Query, Option<Rc<Relation>>);

/// A correlated `EXISTS` run as a hash semi-join: the outer expressions each
/// outer row probes with, the kind of key each inner column holds, and the
/// inner rows' key tuples.
struct SemiJoin {
    outer: Vec<Expr>,
    kinds: Vec<Option<char>>,
    keys: HashSet<Vec<String>>,
}

/// An `EXISTS` subquery and its semi-join, or `None` when it has another
/// shape.
type CachedSemiJoin = (Query, Option<Rc<SemiJoin>>);

struct QueryExecutor<'a> {
    database: &'a Database,
    /// Indexes built for equality seeks during this statement. The catalog
    /// cannot change while a statement runs, so they stay valid until it ends;
    /// a correlated subquery re-run per outer row reuses them.
    seek_indexes: std::cell::RefCell<HashMap<SeekColumns, Rc<SeekIndex>>>,
    /// Range indexes built for equality-plus-date-range seeks, keyed by the
    /// table and its two columns. Like `seek_indexes`, they last one statement.
    range_indexes: std::cell::RefCell<HashMap<(String, usize, usize), Rc<RangeSeekIndex>>>,
    /// Results of subqueries that do not depend on an outer row, keyed by
    /// the subquery's address and checked against the query itself (an
    /// address can be reused by a clone); `None` marks a correlated one.
    subqueries: std::cell::RefCell<HashMap<usize, CachedSubquery>>,
    /// Semi-joins built for correlated `EXISTS` subqueries, keyed like
    /// `subqueries`.
    semi_joins: std::cell::RefCell<HashMap<usize, CachedSemiJoin>>,
    /// Hash sets for large constant/variable `IN (...)` lists.
    in_lists: std::cell::RefCell<HashMap<usize, Option<CachedInSet>>>,
    /// Hash sets for uncorrelated `IN (SELECT ...)` subqueries.
    in_subqueries: std::cell::RefCell<HashMap<usize, CachedInSet>>,
    /// Materialised `sys.*` / `INFORMATION_SCHEMA.*` tables, built at most
    /// once per statement so correlated subqueries and joins reuse both the
    /// table and any `seek_indexes` built on it.
    metadata_tables: std::cell::RefCell<HashMap<String, Rc<crate::catalog::Table>>>,
}

struct CachedInSet {
    keys: HashSet<String>,
    has_null: bool,
}

impl<'a> QueryExecutor<'a> {
    fn new(database: &'a Database) -> Self {
        Self {
            database,
            seek_indexes: std::cell::RefCell::new(HashMap::new()),
            range_indexes: std::cell::RefCell::new(HashMap::new()),
            subqueries: std::cell::RefCell::new(HashMap::new()),
            semi_joins: std::cell::RefCell::new(HashMap::new()),
            in_lists: std::cell::RefCell::new(HashMap::new()),
            in_subqueries: std::cell::RefCell::new(HashMap::new()),
            metadata_tables: std::cell::RefCell::new(HashMap::new()),
        }
    }

    fn metadata_table(&self, name: &str) -> Option<Rc<crate::catalog::Table>> {
        let key = name.to_ascii_lowercase();
        if let Some(cached) = self.metadata_tables.borrow().get(&key) {
            return Some(Rc::clone(cached));
        }
        let table = Rc::new(crate::catalog::metadata::source(self.database, name)?);
        self.metadata_tables
            .borrow_mut()
            .insert(key, Rc::clone(&table));
        Some(table)
    }

    // -----------------------------------------------------------------------
    // Queries and set operations
    // -----------------------------------------------------------------------

    fn execute_query(&self, ctx: &Ctx<'_>, query: &Query) -> Result<Relation, EngineError> {
        // Correlated queries run once per outer row. Share the enclosing
        // relations until a local WITH actually extends their scope.
        let mut ctx = ctx.clone();
        for cte in &query.with {
            let started = std::time::Instant::now();
            let relation = self.execute_cte(&ctx, cte)?;
            crate::executor::profile::record_operator(
                || format!("cte {}", cte.name),
                started.elapsed(),
            );
            Rc::make_mut(&mut ctx.ctes).push((normalize(&cte.name), relation));
        }

        let relation = match &query.body {
            SetExpr::Select(select) => self.execute_select(&ctx, select, &query.order_by)?,
            body => {
                let relation = self.execute_set_expr(&ctx, body)?;
                if query.order_by.is_empty() {
                    relation
                } else {
                    let order_by = set_order_by(body, &query.order_by);
                    self.sort_by_output(&ctx, &relation, &order_by)?
                }
            }
        };
        let mut relation = relation;
        if query.offset.is_some() || query.fetch.is_some() {
            let to_count = |value: &SqlValue| -> usize {
                let n = match value {
                    SqlValue::BigInt(v) => *v,
                    SqlValue::Int(v) => i64::from(*v),
                    SqlValue::SmallInt(v) => i64::from(*v),
                    SqlValue::TinyInt(v) => i64::from(*v),
                    SqlValue::Decimal(d) => i64::try_from(d.trunc()).unwrap_or(0),
                    _ => i64::from(int_of(value).unwrap_or(0)),
                };
                usize::try_from(n).unwrap_or(0)
            };
            let offset = match &query.offset {
                Some(expr) => to_count(&self.eval(&ctx, expr)?),
                None => 0,
            };
            let total = relation.rows.len();
            let start = offset.min(total);
            let end = match &query.fetch {
                Some(fetch) if fetch.percent => {
                    return Err(EngineError::unsupported("FETCH … PERCENT", 1));
                }
                Some(fetch) => {
                    let quantity = match &fetch.quantity {
                        Some(expr) => to_count(&self.eval(&ctx, expr)?),
                        None => 1,
                    };
                    start.saturating_add(quantity).min(total)
                }
                None => total,
            };
            relation.rows = relation.rows[start..end].to_vec();
        }
        if let Some(for_json) = &query.for_json {
            return json_relation(relation, for_json);
        }
        match &query.for_xml {
            Some(for_xml) => for_xml_relation(relation, for_xml),
            None => Ok(relation),
        }
    }

    fn execute_set_expr(&self, ctx: &Ctx<'_>, body: &SetExpr) -> Result<Relation, EngineError> {
        match body {
            SetExpr::Select(select) => self.execute_select(ctx, select, &[]),
            SetExpr::Query(query) => self.execute_query(ctx, query),
            SetExpr::SetOperation {
                op,
                all,
                left,
                right,
            } => {
                let left = self.execute_set_expr(ctx, left)?;
                let right = self.execute_set_expr(ctx, right)?;
                combine_sets(*op, *all, left, right)
            }
        }
    }

    /// Evaluates a CTE. A body that names its own CTE is recursive: the anchor
    /// is evaluated once and the recursive member is run against the previous
    /// iteration until it produces no new rows (`UNION`) or until SQL Server's
    /// default `MAXRECURSION` of 100 is exhausted (`UNION ALL`).
    fn execute_cte(&self, ctx: &Ctx<'_>, cte: &Cte) -> Result<Relation, EngineError> {
        let name = normalize(&cte.name);
        let relation = if set_expr_references(&cte.query.body, &name) {
            self.execute_recursive_cte(ctx, &name, cte)?
        } else {
            self.execute_query(ctx, &cte.query)?
        };
        relation.rename_columns(&cte.columns, &cte.name)
    }

    fn execute_recursive_cte(
        &self,
        ctx: &Ctx<'_>,
        name: &str,
        cte: &Cte,
    ) -> Result<Relation, EngineError> {
        let SetExpr::SetOperation {
            op: SetOperator::Union,
            all,
            left,
            right,
        } = &cte.query.body
        else {
            return Err(EngineError::unsupported(
                "recursive CTE without a UNION anchor",
                1,
            ));
        };
        // The column list names the anchor before the recursive member runs;
        // otherwise `numcargo` in the recursive branch is unknown.
        let anchor = self
            .execute_set_expr(ctx, left)?
            .rename_columns(&cte.columns, &cte.name)?;
        let mut accumulated = anchor;
        if !*all {
            let mut seen = HashSet::new();
            accumulated.rows.retain(|row| seen.insert(row_key(row)));
        }
        let mut working = accumulated.clone();
        let mut iterations = 0_u32;
        while !working.rows.is_empty() {
            iterations += 1;
            if iterations > 100 {
                return Err(EngineError::new(
                    530,
                    16,
                    1,
                    "The statement terminated. The maximum recursion 100 has been exhausted before statement completion.",
                    1,
                ));
            }
            let mut ctes = (*ctx.ctes).clone();
            ctes.push((name.to_owned(), working.clone()));
            let step_ctx = ctx.with_ctes(Rc::new(ctes));
            let step = self.execute_set_expr(&step_ctx, right)?;
            if step.fields.len() != accumulated.fields.len() {
                return Err(set_column_mismatch());
            }
            if *all {
                accumulated.rows.extend(step.rows.iter().cloned());
                working = Relation {
                    names: NameIndex::default(),
                    fields: accumulated.fields.clone(),
                    rows: step.rows,
                };
            } else {
                let mut seen: HashSet<String> =
                    accumulated.rows.iter().map(|row| row_key(row)).collect();
                let fresh: Vec<Vec<SqlValue>> = step
                    .rows
                    .into_iter()
                    .filter(|row| seen.insert(row_key(row)))
                    .collect();
                if fresh.is_empty() {
                    break;
                }
                accumulated.rows.extend(fresh.iter().cloned());
                working = Relation {
                    names: NameIndex::default(),
                    fields: accumulated.fields.clone(),
                    rows: fresh,
                };
            }
        }
        Ok(accumulated)
    }

    // -----------------------------------------------------------------------
    // SELECT blocks
    // -----------------------------------------------------------------------

    /// For an unfiltered MAX on a single numeric primary key the winning
    /// row suffices. Leave scalar evaluation, empty input and typing to the
    /// normal aggregate path, and check locks over the entire input first.
    fn maximum_key_source(
        &self,
        ctx: &Ctx<'_>,
        select: &Select,
    ) -> Result<Option<Relation>, EngineError> {
        let ([item], [from]) = (select.projection.as_slice(), select.from.as_slice()) else {
            return Ok(None);
        };
        if select.selection.is_some()
            || select.having.is_some()
            || !select.group_by.is_empty()
            || !from.joins.is_empty()
            || select.top.is_some()
        {
            return Ok(None);
        }
        let mut expr = &item.expr;
        if let Expr::Binary {
            op: BinaryOp::Add,
            left,
            right,
        } = expr
            && matches!(right.as_ref(), Expr::Literal(_))
        {
            expr = left;
        }
        if let Expr::Function {
            name,
            args,
            over: None,
            ..
        } = expr
            && name.eq_ignore_ascii_case("ISNULL")
            && let [value, Expr::Literal(_)] = args.as_slice()
        {
            expr = value;
        }
        let Expr::Function {
            name: function,
            args,
            over: None,
            within_group,
            ..
        } = expr
        else {
            return Ok(None);
        };
        let TableFactor::Table { name, alias, hints } = &from.relation else {
            return Ok(None);
        };
        if !function.eq_ignore_ascii_case("MAX")
            || !within_group.is_empty()
            || ctx.lookup_cte(name).is_some()
            || ctx.session.trigger_table(name).is_some()
            || ctx.session.temp_table(name).is_some()
            || crate::executor::is_table_variable(name)
        {
            return Ok(None);
        }
        let ([Expr::Identifier(column)], Some(table)) =
            (args.as_slice(), self.database.table(name))
        else {
            return Ok(None);
        };
        let Some(index) = table.column_index(column) else {
            return Ok(None);
        };
        if !table.primary_key.as_ref().is_some_and(
            |key| matches!(key.columns.as_slice(), [key] if identifiers_equal(key, column)),
        ) || !matches!(
            table.columns[index].data_type,
            SqlType::TinyInt
                | SqlType::SmallInt
                | SqlType::Int
                | SqlType::BigInt
                | SqlType::Decimal { .. }
        ) {
            return Ok(None);
        }
        self.check_read_locks(ctx, alias.as_deref().unwrap_or(name), table, hints, None)?;
        crate::activity::add_reads(ctx.session.id, scan_pages(table));
        let winner = table.maximum_key_row(index, |a, b| {
            compare_values(a, b) == Some(Ordering::Greater)
        });
        Ok(Some(Relation::table_with_rows(
            alias.as_deref(),
            name,
            table,
            winner.into_iter().cloned().collect(),
        )))
    }

    fn execute_select(
        &self,
        ctx: &Ctx<'_>,
        select: &Select,
        order_by: &[OrderByExpr],
    ) -> Result<Relation, EngineError> {
        if select.into.is_some() {
            return Err(EngineError::unsupported("SELECT INTO", 1));
        }
        // `FROM a, b WHERE a.x = b.x` is T-SQL's old comma join: the predicate
        // belongs to the join. Without pushing it down the executor would
        // materialise the cartesian product first, which a report query with
        // eight comma-separated items cannot afford.
        let cross_limit = self.cross_join_top_limit(ctx, select, order_by)?;
        let scan_ctx = ctx.with_filters(select.selection.as_ref(), &select.from);
        let from_timer = crate::executor::profile::start();
        let (source, selection) = if order_by.is_empty()
            && let Some(source) = self.maximum_key_source(&scan_ctx, select)?
        {
            (source, None)
        } else {
            self.execute_from_with_predicate(
                &scan_ctx,
                &select.from,
                select.selection.as_ref(),
                cross_limit,
            )?
        };
        crate::executor::profile::finish(from_timer, "from", source.rows.len());

        let source = match &selection {
            Some(predicate) => {
                let frame = Frame {
                    relation: &source,
                    row: NO_ROW,
                    ordinal: 0,
                    group: None,
                };
                let filter_ctx = ctx.with_frame(frame);
                if source.rows.is_empty() {
                    // SQL Server evaluates a predicate's scalar expressions
                    // even when the source is empty (a `DATEADD` over a
                    // variable still overflows), so evaluate it once against a
                    // null probe row and keep any error.
                    let probe = Relation {
                        names: NameIndex::default(),
                        fields: source.fields.clone(),
                        rows: vec![null_row(source.fields.len())],
                    };
                    let probe_frame = Frame {
                        relation: &probe,
                        row: NO_ROW,
                        ordinal: 0,
                        group: None,
                    };
                    let probe_ctx = ctx.with_frame(probe_frame).with_last_row(0);
                    let _ = self.eval(&probe_ctx, predicate)?;
                }
                let mut rows = Vec::with_capacity(source.rows.len());
                for (index, row) in source.rows.iter().enumerate() {
                    if crate::activity::is_cancelled(ctx.session.id) {
                        return Err(EngineError::cancelled());
                    }
                    let row_ctx = filter_ctx.with_last_row(index);
                    if self.eval(&row_ctx, predicate)?.as_sql_bool() == Some(true) {
                        rows.push(row.clone());
                    }
                }
                Relation {
                    names: NameIndex::default(),
                    fields: source.fields.clone(),
                    rows,
                }
            }
            None => source,
        };

        let aggregated = !select.group_by.is_empty()
            || select.having.is_some()
            || select
                .projection
                .iter()
                .any(|item| contains_aggregate(&item.expr))
            || order_by.iter().any(|order| contains_aggregate(&order.expr));

        let groups = if aggregated {
            let groups = self.group_rows(ctx, &source, &select.group_by)?;
            let filtered = match &select.having {
                Some(having) => {
                    let mut kept = Vec::with_capacity(groups.len());
                    for group in groups {
                        let frame = logical_frame(&source, Some(std::slice::from_ref(&group)), 0);
                        let row_ctx = ctx.with_frame(frame);
                        if self.eval(&row_ctx, having)?.as_sql_bool() == Some(true) {
                            kept.push(group);
                        }
                    }
                    kept
                }
                None => groups,
            };
            Some(filtered)
        } else {
            None
        };

        let windows = self.collect_windows(select, order_by);
        let windows = if windows.is_empty() {
            None
        } else {
            let timer = crate::executor::profile::start();
            let values = self.compute_windows(ctx, &source, groups.as_deref(), &windows)?;
            crate::executor::profile::finish(timer, "windows", source.rows.len());
            Some(Rc::new(values))
        };
        let type_frame = Frame {
            relation: &source,
            row: NO_ROW,
            ordinal: 0,
            group: None,
        };
        let type_ctx = ctx.with_frame(type_frame);
        let projection = self.build_projection(&type_ctx, &source, select)?;

        let count = logical_count(&source, groups.as_deref());
        let project_timer = crate::executor::profile::start();
        let mut projected: Vec<ProjectedRow> = Vec::with_capacity(count);
        for index in 0..count {
            let frame = logical_frame(&source, groups.as_deref(), index);
            let mut row_ctx = ctx.with_frame(frame);
            if let Some(windows) = &windows {
                row_ctx = row_ctx.with_windows(Rc::clone(windows));
            }
            let values = self.project_row(&row_ctx, &source, frame, &projection)?;
            let keys = self.order_keys(&row_ctx, &values, &projection, order_by)?;
            projected.push(ProjectedRow { values, keys });
        }
        crate::executor::profile::finish(project_timer, "projection", count);

        if select.distinct {
            let mut seen = HashSet::new();
            projected.retain(|row| seen.insert(row_key(&row.values)));
        }

        if !order_by.is_empty() {
            projected.sort_by(|left, right| compare_keys(order_by, &left.keys, &right.keys));
        }

        if let Some(top) = &select.top {
            projected = self.apply_top(ctx, top, projected, order_by)?;
        }

        let fields = projection
            .iter()
            .map(|item| item.field().clone())
            .collect::<Vec<_>>();
        Ok(Relation {
            names: NameIndex::default(),
            fields,
            rows: projected.into_iter().map(|row| row.values).collect(),
        })
    }

    /// Sorts a relation produced by a set operation. Only output column names
    /// and ordinals are in scope here; a source-column reference is invalid.
    fn sort_by_output(
        &self,
        ctx: &Ctx<'_>,
        relation: &Relation,
        order_by: &[OrderByExpr],
    ) -> Result<Relation, EngineError> {
        let mut keys = Vec::with_capacity(relation.rows.len());
        for index in 0..relation.rows.len() {
            let frame = Frame {
                relation,
                row: index,
                ordinal: index,
                group: None,
            };
            let row_ctx = ctx.with_frame(frame);
            let mut row_keys = Vec::with_capacity(order_by.len());
            for order in order_by {
                row_keys.push(self.output_key(&row_ctx, relation, index, &order.expr)?);
            }
            keys.push(row_keys);
        }
        let mut indices: Vec<usize> = (0..relation.rows.len()).collect();
        indices.sort_by(|left, right| compare_keys(order_by, &keys[*left], &keys[*right]));
        Ok(Relation {
            names: NameIndex::default(),
            fields: relation.fields.clone(),
            rows: indices
                .into_iter()
                .map(|index| relation.rows[index].clone())
                .collect(),
        })
    }

    fn output_key(
        &self,
        ctx: &Ctx<'_>,
        relation: &Relation,
        row: usize,
        expr: &Expr,
    ) -> Result<SqlValue, EngineError> {
        if let Some(index) = ordinal(expr) {
            return relation.rows[row].get(index - 1).cloned().ok_or_else(|| {
                EngineError::new(
                    108,
                    15,
                    1,
                    "The ORDER BY position number is out of range of the number of items in the select list.",
                    1,
                )
            });
        }
        if let Some(name) = simple_identifier(expr) {
            let matches: Vec<usize> = relation
                .fields
                .iter()
                .enumerate()
                .filter_map(|(index, field)| {
                    (normalize(&field.name) == normalize(name)).then_some(index)
                })
                .collect();
            match matches.as_slice() {
                [index] => return Ok(relation.rows[row][*index].clone()),
                [] => {}
                _ => return Err(ambiguous_column(name)),
            }
        }
        self.eval(ctx, expr)
    }

    fn order_keys(
        &self,
        ctx: &Ctx<'_>,
        values: &[SqlValue],
        projection: &[ProjectionItem<'_>],
        order_by: &[OrderByExpr],
    ) -> Result<Vec<SqlValue>, EngineError> {
        let mut keys = Vec::with_capacity(order_by.len());
        for order in order_by {
            if let Some(index) = ordinal(&order.expr) {
                keys.push(values.get(index - 1).cloned().ok_or_else(|| {
                    EngineError::new(
                        108,
                        15,
                        1,
                        "The ORDER BY position number is out of range of the number of items in the select list.",
                        1,
                    )
                })?);
                continue;
            }
            if let Some(name) = simple_identifier(&order.expr) {
                let matches: Vec<usize> = projection
                    .iter()
                    .enumerate()
                    .filter_map(|(index, item)| {
                        (normalize(&item.field().name) == normalize(name)).then_some(index)
                    })
                    .collect();
                match matches.as_slice() {
                    [index] => {
                        keys.push(values[*index].clone());
                        continue;
                    }
                    [] => {}
                    _ => return Err(ambiguous_column(name)),
                }
            }
            keys.push(self.eval(ctx, &order.expr)?);
        }
        Ok(keys)
    }

    fn apply_top(
        &self,
        ctx: &Ctx<'_>,
        top: &Top,
        rows: Vec<ProjectedRow>,
        order_by: &[OrderByExpr],
    ) -> Result<Vec<ProjectedRow>, EngineError> {
        let quantity = self.eval(ctx, &top.quantity)?;
        let quantity = int_of(&quantity).unwrap_or(0);
        let quantity = usize::try_from(quantity.max(0)).unwrap_or(usize::MAX);
        let limit = if top.percent {
            let percent = quantity.min(100);
            rows.len().saturating_mul(percent).div_ceil(100)
        } else {
            quantity
        };
        if top.with_ties {
            if order_by.is_empty() {
                return Err(EngineError::syntax("TOP WITH TIES requires ORDER BY", 1));
            }
            if limit == 0 {
                return Ok(Vec::new());
            }
            if limit >= rows.len() {
                return Ok(rows);
            }
            let last = rows[limit - 1].keys.clone();
            let mut kept = rows;
            let mut end = limit;
            while end < kept.len()
                && compare_keys(order_by, &kept[end].keys, &last) == Ordering::Equal
            {
                end += 1;
            }
            kept.truncate(end);
            return Ok(kept);
        }
        let mut rows = rows;
        rows.truncate(limit);
        Ok(rows)
    }

    // -----------------------------------------------------------------------
    // FROM, joins and APPLY
    // -----------------------------------------------------------------------

    /// Builds the `FROM` relation, pushing `WHERE` conjuncts into the comma
    /// and `CROSS JOIN` items where they can be evaluated.
    ///
    /// Each such item is a cross join filtered by `WHERE`: a conjunct that
    /// reads one item only filters that item before it is joined, and one
    /// that resolves against the relations built so far becomes their join
    /// condition. The relation is the same, but the executor's hash join
    /// applies and the intermediate cartesian product never exists.
    fn cross_join_top_limit(
        &self,
        ctx: &Ctx<'_>,
        select: &Select,
        order_by: &[OrderByExpr],
    ) -> Result<Option<usize>, EngineError> {
        let Some(top) = &select.top else {
            return Ok(None);
        };
        if top.percent
            || top.with_ties
            || !matches!(top.quantity, Expr::Literal(_) | Expr::Variable(_))
            || select.selection.is_some()
            || !select.group_by.is_empty()
            || select.having.is_some()
            || select.distinct
            || !order_by.is_empty()
            || select
                .projection
                .iter()
                .any(|item| contains_aggregate(&item.expr) || has_global_window(&item.expr))
        {
            return Ok(None);
        }
        let quantity = self.eval(ctx, &top.quantity)?;
        let quantity = int_of(&quantity).unwrap_or(0);
        Ok(Some(usize::try_from(quantity.max(0)).unwrap_or(usize::MAX)))
    }

    fn execute_from_with_predicate(
        &self,
        ctx: &Ctx<'_>,
        from: &[TableWithJoins],
        selection: Option<&Expr>,
        cross_limit: Option<usize>,
    ) -> Result<(Relation, Option<Expr>), EngineError> {
        // `a CROSS JOIN b` is `a, b`; any other join keeps its item whole.
        let mut items: Vec<Result<&TableFactor, &TableWithJoins>> = Vec::new();
        for item in from {
            if item
                .joins
                .iter()
                .all(|join| matches!(join.operator, JoinOperator::Cross))
            {
                items.push(Ok(&item.relation));
                items.extend(item.joins.iter().map(|join| Ok(&join.relation)));
            } else {
                items.push(Err(item));
            }
        }
        let mut remaining = Vec::new();
        if let Some(selection) = selection {
            collect_conjuncts(selection, &mut remaining);
        } else if cross_limit.is_none() {
            return Ok((self.execute_from(ctx, from)?, None));
        }
        let mut relation: Option<Relation> = None;
        for item in items {
            let right = match item {
                Ok(factor) => self.execute_table_factor(ctx, factor)?,
                // The first table of an explicit join chain is filtered
                // before it drives the joins, unless a RIGHT or FULL join
                // could still add rows it would have dropped.
                Err(item)
                    if !item.joins.iter().any(|join| {
                        matches!(
                            join.operator,
                            JoinOperator::Right(_) | JoinOperator::Full(_)
                        )
                    }) =>
                {
                    let first = self.execute_table_factor(ctx, &item.relation)?;
                    let (own, kept): (Vec<&Expr>, Vec<&Expr>) = remaining
                        .into_iter()
                        .partition(|conjunct| resolves_over(conjunct, &[&first]));
                    remaining = kept;
                    let mut joined = self.filter_relation(ctx, first, &own)?;
                    for join in &item.joins {
                        joined = self.execute_join(ctx, joined, join)?;
                    }
                    joined
                }
                Err(item) => self.execute_table_with_joins(ctx, item)?,
            };
            let (own, kept): (Vec<&Expr>, Vec<&Expr>) = remaining
                .into_iter()
                .partition(|conjunct| resolves_over(conjunct, &[&right]));
            remaining = kept;
            let right = self.filter_relation(ctx, right, &own)?;
            let Some(left) = relation.take() else {
                relation = Some(right);
                continue;
            };
            let (pushed, kept): (Vec<&Expr>, Vec<&Expr>) = remaining
                .into_iter()
                .partition(|conjunct| resolves_over(conjunct, &[&left, &right]));
            remaining = kept;
            relation = Some(match and_all(&pushed) {
                Some(constraint) => self.join_on(
                    ctx,
                    left,
                    right,
                    &JoinConstraint::On(constraint),
                    JoinKind::Inner,
                )?,
                // No predicate links the two sides yet; keep the cross join
                // so a later predicate can still resolve across both. When the
                // outer SELECT only needs `TOP (n)` rows without filtering,
                // sorting or grouping, cap the cartesian product at `n`.
                None => cross_join_limited(left, right, cross_limit),
            });
        }
        let relation = relation.unwrap_or_else(Relation::single_empty_row);
        Ok((relation, and_all(&remaining)))
    }

    /// The rows of `relation` for which every one of `conjuncts` is true.
    fn filter_relation(
        &self,
        ctx: &Ctx<'_>,
        relation: Relation,
        conjuncts: &[&Expr],
    ) -> Result<Relation, EngineError> {
        let combined = (conjuncts.len() > 1).then(|| and_all(conjuncts)).flatten();
        let Some(predicate) = combined.as_ref().or_else(|| conjuncts.first().copied()) else {
            return Ok(relation);
        };
        let frame = Frame {
            relation: &relation,
            row: NO_ROW,
            ordinal: 0,
            group: None,
        };
        let filter_ctx = ctx.with_frame(frame);
        if relation.rows.is_empty() {
            // SQL Server evaluates a predicate's scalar expressions even over
            // no rows (a `DATEADD` over a variable still overflows).
            let probe = Relation {
                names: NameIndex::default(),
                fields: relation.fields.clone(),
                rows: vec![null_row(relation.fields.len())],
            };
            let probe_frame = Frame {
                relation: &probe,
                row: NO_ROW,
                ordinal: 0,
                group: None,
            };
            let _ = self.eval(&ctx.with_frame(probe_frame).with_last_row(0), predicate)?;
        }
        let mut keep = Vec::with_capacity(relation.rows.len());
        for index in 0..relation.rows.len() {
            if crate::activity::is_cancelled(ctx.session.id) {
                return Err(EngineError::cancelled());
            }
            keep.push(
                self.eval(&filter_ctx.with_last_row(index), predicate)?
                    .as_sql_bool()
                    == Some(true),
            );
        }
        drop(filter_ctx);
        let Relation { fields, rows, .. } = relation;
        let rows = rows
            .into_iter()
            .zip(keep)
            .filter_map(|(row, keep)| keep.then_some(row))
            .collect();
        Ok(Relation {
            names: NameIndex::default(),
            fields,
            rows,
        })
    }

    fn execute_from(
        &self,
        ctx: &Ctx<'_>,
        from: &[TableWithJoins],
    ) -> Result<Relation, EngineError> {
        if from.is_empty() {
            return Ok(Relation::single_empty_row());
        }
        let mut relation: Option<Relation> = None;
        for table in from {
            let next = self.execute_table_with_joins(ctx, table)?;
            relation = Some(match relation {
                Some(left) => cross_join(left, next),
                None => next,
            });
        }
        Ok(relation.unwrap_or_else(Relation::single_empty_row))
    }

    fn execute_table_with_joins(
        &self,
        ctx: &Ctx<'_>,
        table: &TableWithJoins,
    ) -> Result<Relation, EngineError> {
        let mut relation = self.execute_table_factor(ctx, &table.relation)?;
        for join in &table.joins {
            relation = self.execute_join(ctx, relation, join)?;
        }
        Ok(relation)
    }

    /// The rows of a base table the statement reads, through a `WHERE`
    /// equality seek or a scan, counting their logical reads. Locks are
    /// checked by the caller.
    fn read_base_table(
        &self,
        ctx: &Ctx<'_>,
        alias: Option<&str>,
        name: &str,
        table: &crate::catalog::Table,
    ) -> Relation {
        let exposed =
            alias.unwrap_or_else(|| name.rsplit_once('.').map_or(name, |(_, object)| object));
        if let Some(rows) = self.seek(ctx, exposed, table) {
            // A seek descends the index (two pages) and reads the pages its
            // rows sit on.
            crate::activity::add_reads(
                ctx.session.id,
                2 + pages_for(table, rows.len()).saturating_sub(1),
            );
            return Relation::table_with_rows(alias, name, table, rows);
        }
        crate::activity::add_reads(ctx.session.id, scan_pages(table));
        Relation::from_table(alias, name, table)
    }

    fn execute_table_factor(
        &self,
        ctx: &Ctx<'_>,
        factor: &TableFactor,
    ) -> Result<Relation, EngineError> {
        match factor {
            TableFactor::Table { name, alias, hints } => {
                let qualifier = alias.as_deref().unwrap_or(name.as_str());
                if let Some(relation) = ctx.lookup_cte(name) {
                    let relation = relation.clone().with_qualifier(Some(qualifier));
                    return Ok(relation);
                }
                // `inserted`/`deleted` only exist while a trigger body runs; the
                // session clears them before the next statement.
                if let Some(table) = ctx.session.trigger_table(name) {
                    return Ok(Relation::from_table(alias.as_deref(), name, table));
                }
                if crate::executor::is_table_variable(name) {
                    let Some(table) = ctx.session.table_variable(name) else {
                        return Err(EngineError::undeclared_table_variable(name, 1));
                    };
                    return Ok(self.scan_or_seek(ctx, alias.as_deref(), name, table));
                }
                if let Some(table) = ctx.session.temp_table(name) {
                    return Ok(self.scan_or_seek(ctx, alias.as_deref(), name, table));
                }
                if let Some(table) = self.database.table(name) {
                    self.check_read_locks(ctx, qualifier, table, hints, None)?;
                    return Ok(self.read_base_table(ctx, alias.as_deref(), name, table));
                }
                if let Some(table) = self.metadata_table(name) {
                    return Ok(self.scan_or_seek(ctx, alias.as_deref(), name, &table));
                }
                if let Some(view) = self.database.view(name) {
                    let relation = self.execute_query(ctx, &view.query)?;
                    return Ok(relation.with_qualifier(Some(qualifier)));
                }
                Err(EngineError::invalid_object(name, 1))
            }
            TableFactor::Derived {
                query,
                alias,
                columns,
            } => {
                let relation = self.execute_query(ctx, query)?;
                let relation = relation
                    .rename_columns(columns, alias.as_deref().unwrap_or("derived table"))?;
                Ok(relation.with_qualifier(alias.as_deref()))
            }
            TableFactor::NestedJoin { table, alias } => {
                let relation = self.execute_table_with_joins(ctx, table)?;
                Ok(relation.with_qualifier(alias.as_deref()))
            }
            TableFactor::Pivot { source, .. } => {
                let relation = self.execute_table_factor(ctx, source)?;
                pivot_relation(self, ctx, &relation, factor)
            }
            TableFactor::Unpivot { source, .. } => {
                let relation = self.execute_table_factor(ctx, source)?;
                unpivot_relation(&relation, factor)
            }
            TableFactor::OpenJson {
                json,
                path,
                columns,
                alias,
            } => {
                let fields: Vec<Field> = if columns.is_empty() {
                    vec![
                        Field {
                            name: "key".to_owned(),
                            qualifier: alias.clone(),
                            data_type: SqlType::NVarChar { length: 4000 },
                        },
                        Field {
                            name: "value".to_owned(),
                            qualifier: alias.clone(),
                            data_type: SqlType::NVarChar { length: MAX_LENGTH },
                        },
                        Field {
                            name: "type".to_owned(),
                            qualifier: alias.clone(),
                            data_type: SqlType::Int,
                        },
                    ]
                } else {
                    columns
                        .iter()
                        .map(|column| Field {
                            name: column.name.clone(),
                            qualifier: alias.clone(),
                            data_type: column.data_type,
                        })
                        .collect()
                };
                let document = match self.eval(ctx, json)? {
                    SqlValue::Null => {
                        return Ok(Relation {
                            names: NameIndex::default(),
                            fields,
                            rows: Vec::new(),
                        });
                    }
                    SqlValue::Xml(text) | SqlValue::String(text) => text,
                    other => other.to_display_string(),
                };
                let rows = crate::json::rows(&document, path.as_deref())?;
                let rows = if columns.is_empty() {
                    rows.into_iter()
                        .map(|row| {
                            vec![
                                SqlValue::String(row.key),
                                SqlValue::String(crate::json::value_text(&row.value)),
                                SqlValue::Int(crate::json::type_id(&row.value)),
                            ]
                        })
                        .collect()
                } else {
                    rows.iter()
                        .map(|row| {
                            columns
                                .iter()
                                .map(|column| {
                                    let selected = match &column.path {
                                        Some(path) => crate::json::at(&row.value, path),
                                        None => Some(&row.value),
                                    };
                                    match selected {
                                        Some(value) => {
                                            coerce(crate::json::to_value(value), column.data_type)
                                        }
                                        None => Ok(SqlValue::Null),
                                    }
                                })
                                .collect::<Result<Vec<_>, _>>()
                        })
                        .collect::<Result<Vec<_>, _>>()?
                };
                Ok(Relation {
                    names: NameIndex::default(),
                    fields,
                    rows,
                })
            }
            TableFactor::StringSplit {
                value,
                separator,
                alias,
            } => {
                let value = self.eval(ctx, value)?.to_display_string();
                let separator = self.eval(ctx, separator)?.to_display_string();
                let fields = vec![
                    Field {
                        name: "value".to_owned(),
                        qualifier: alias.clone(),
                        data_type: SqlType::NVarChar { length: MAX_LENGTH },
                    },
                    Field {
                        name: "ordinal".to_owned(),
                        qualifier: alias.clone(),
                        data_type: SqlType::Int,
                    },
                ];
                let pieces: Vec<&str> = if separator.is_empty() {
                    vec![value.as_str()]
                } else {
                    value.split(separator.as_str()).collect()
                };
                let rows = pieces
                    .into_iter()
                    .enumerate()
                    .map(|(index, piece)| {
                        vec![
                            SqlValue::String(piece.to_owned()),
                            SqlValue::Int(i32::try_from(index + 1).unwrap_or(i32::MAX)),
                        ]
                    })
                    .collect();
                Ok(Relation {
                    names: NameIndex::default(),
                    fields,
                    rows,
                })
            }
            TableFactor::DmExecSqlText { handle, alias } => {
                let fields = vec![
                    Field {
                        name: "dbid".to_owned(),
                        qualifier: alias.clone(),
                        data_type: SqlType::Int,
                    },
                    Field {
                        name: "objectid".to_owned(),
                        qualifier: alias.clone(),
                        data_type: SqlType::Int,
                    },
                    Field {
                        name: "number".to_owned(),
                        qualifier: alias.clone(),
                        data_type: SqlType::Int,
                    },
                    Field {
                        name: "encrypted".to_owned(),
                        qualifier: alias.clone(),
                        data_type: SqlType::Bit,
                    },
                    Field {
                        name: "text".to_owned(),
                        qualifier: alias.clone(),
                        data_type: SqlType::NVarChar { length: MAX_LENGTH },
                    },
                ];
                let handle = self.eval(ctx, handle)?;
                let text = match handle {
                    SqlValue::Binary(bytes) => crate::activity::request_sql(&bytes),
                    SqlValue::Null => None,
                    other => {
                        return Err(EngineError::unsupported(
                            format!(
                                "sys.dm_exec_sql_text on {}",
                                other
                                    .data_type()
                                    .map_or_else(|| "NULL".to_owned(), SqlType::display_name)
                            ),
                            1,
                        ));
                    }
                };
                let rows = text
                    .map(|text| {
                        vec![vec![
                            SqlValue::Int(0),
                            SqlValue::Int(0),
                            SqlValue::Int(0),
                            SqlValue::Bit(false),
                            SqlValue::String(text),
                        ]]
                    })
                    .unwrap_or_default();
                Ok(Relation {
                    names: NameIndex::default(),
                    fields,
                    rows,
                })
            }
            TableFactor::Values {
                rows,
                alias,
                columns,
            } => {
                let mut evaluated = Vec::with_capacity(rows.len());
                let mut width = columns.len();
                for row in rows {
                    let values = row
                        .iter()
                        .map(|expr| self.eval(ctx, expr))
                        .collect::<Result<Vec<_>, _>>()?;
                    width = width.max(values.len());
                    evaluated.push(values);
                }
                let fields: Vec<Field> = (0..width)
                    .map(|index| {
                        let data_type = evaluated
                            .iter()
                            .filter_map(|row| row.get(index))
                            .find(|value| !value.is_null())
                            .and_then(SqlValue::data_type)
                            .unwrap_or(SqlType::NVarChar { length: MAX_LENGTH });
                        Field {
                            name: columns
                                .get(index)
                                .cloned()
                                .unwrap_or_else(|| format!("column{}", index + 1)),
                            qualifier: alias.clone(),
                            data_type,
                        }
                    })
                    .collect();
                let rows = evaluated
                    .into_iter()
                    .map(|mut row| {
                        row.resize(width, SqlValue::Null);
                        row
                    })
                    .collect();
                Ok(Relation {
                    names: NameIndex::default(),
                    fields,
                    rows,
                })
            }
            TableFactor::XmlNodes {
                expr,
                path,
                alias,
                column,
            } => {
                let value = self.eval(ctx, expr)?;
                let fields = vec![Field {
                    name: column.clone().unwrap_or_else(|| "value".to_owned()),
                    qualifier: alias.clone(),
                    data_type: SqlType::Xml,
                }];
                let nodes = match value {
                    SqlValue::Null => Vec::new(),
                    SqlValue::Xml(text) | SqlValue::String(text) => crate::xml::nodes(&text, path)?,
                    other => {
                        return Err(EngineError::unsupported(
                            format!(
                                "XML nodes() on {}",
                                other
                                    .data_type()
                                    .map_or_else(|| "NULL".to_owned(), SqlType::display_name)
                            ),
                            1,
                        ));
                    }
                };
                Ok(Relation {
                    names: NameIndex::default(),
                    fields,
                    rows: nodes
                        .into_iter()
                        .map(|node| vec![SqlValue::Xml(node)])
                        .collect(),
                })
            }
        }
    }

    /// A temp table or table variable read whole, or through a seek when
    /// the statement filters it on an equality.
    fn scan_or_seek(
        &self,
        ctx: &Ctx<'_>,
        alias: Option<&str>,
        name: &str,
        table: &crate::catalog::Table,
    ) -> Relation {
        let exposed =
            alias.unwrap_or_else(|| name.rsplit_once('.').map_or(name, |(_, object)| object));
        if let Some(rows) = self.seek(ctx, exposed, table) {
            crate::activity::add_reads(
                ctx.session.id,
                2 + pages_for(table, rows.len()).saturating_sub(1),
            );
            return Relation::table_with_rows(alias, name, table, rows);
        }
        crate::activity::add_reads(ctx.session.id, scan_pages(table));
        Relation::from_table(alias, name, table)
    }

    /// The rows of `table` a `WHERE` equality `column = value` selects, when
    /// the statement has one whose value does not depend on this `FROM`.
    /// The full predicate still runs afterwards; the seek only skips rows
    /// that cannot pass it.
    fn seek(
        &self,
        ctx: &Ctx<'_>,
        qualifier: &str,
        table: &crate::catalog::Table,
    ) -> Option<Vec<Vec<SqlValue>>> {
        let filters = ctx.filters.as_ref()?;
        if table.rows.len() < 16 {
            return None;
        }
        for (offset, conjunct) in filters.iter().enumerate() {
            let Expr::Binary {
                op: BinaryOp::Equal,
                left,
                right,
            } = conjunct
            else {
                continue;
            };
            for (column_side, value_side) in [(left, right), (right, left)] {
                let Some(index) = self.seek_column(qualifier, table, column_side) else {
                    continue;
                };
                if !self.independent_of_from(ctx, value_side) {
                    continue;
                }
                let Ok(value) = self.eval(ctx, value_side) else {
                    continue;
                };
                // A comparison across type families converts one side; the
                // normalised keys only agree within a family.
                if !same_family(table.columns[index].data_type, &value) {
                    continue;
                }
                let Some(key) = join_key_value(&value) else {
                    return Some(Vec::new());
                };
                if let Some(rows) = self.range_seek(ctx, qualifier, table, index, &key) {
                    return Some(rows);
                }
                // A low-cardinality first key can leave almost the entire
                // table to scan per outer row. Use a second equality when
                // both are bound before the inner scan. Never evaluate an
                // extra function or subquery to discover a key.
                let mut key = key;
                let mut second = None;
                if !ctx.frames.is_empty() {
                    'next: for other in &filters[offset + 1..] {
                        let Expr::Binary {
                            op: BinaryOp::Equal,
                            left,
                            right,
                        } = other
                        else {
                            continue;
                        };
                        for (candidate, bound) in [(left, right), (right, left)] {
                            let Some(column) = self.seek_column(qualifier, table, candidate) else {
                                continue;
                            };
                            if column == index
                                || !matches!(
                                    bound.as_ref(),
                                    Expr::CompoundIdentifier(_)
                                        | Expr::Variable(_)
                                        | Expr::Literal(_)
                                )
                                || !self.independent_of_from(ctx, bound)
                            {
                                continue;
                            }
                            let Ok(value) = self.eval(ctx, bound) else {
                                continue;
                            };
                            if !same_family(table.columns[column].data_type, &value) {
                                continue;
                            }
                            let Some(part) = join_key_value(&value) else {
                                continue;
                            };
                            key.push('\u{1f}');
                            key.push_str(&part);
                            second = Some(column);
                            break 'next;
                        }
                    }
                }
                let index = self.seek_index(table, index, second);
                return Some(
                    index
                        .get(&key)
                        .map(|positions| {
                            positions
                                .iter()
                                .map(|position| table.rows[*position].clone())
                                .collect()
                        })
                        .unwrap_or_default(),
                );
            }
        }
        None
    }

    /// The rows of an equality bucket that also pass a `BETWEEN` on a second
    /// date/time column, when the statement has one whose bounds do not
    /// depend on this `FROM`. The bucket is ordered on that column, so the
    /// slice is found with two binary searches instead of scanning every row
    /// of the crew. The full predicate still runs afterwards.
    fn range_seek(
        &self,
        ctx: &Ctx<'_>,
        qualifier: &str,
        table: &crate::catalog::Table,
        equality: usize,
        key: &str,
    ) -> Option<Vec<Vec<SqlValue>>> {
        let filters = ctx.filters.as_ref()?;
        for conjunct in filters.iter() {
            let Expr::Between {
                expr,
                negated: false,
                low,
                high,
            } = conjunct
            else {
                continue;
            };
            let Some(column) = self.seek_column(qualifier, table, expr) else {
                continue;
            };
            if column == equality || !Self::is_datetime_column(table, column) {
                continue;
            }
            if !self.independent_of_from(ctx, low) || !self.independent_of_from(ctx, high) {
                continue;
            }
            let (Ok(low), Ok(high)) = (self.eval(ctx, low), self.eval(ctx, high)) else {
                continue;
            };
            let (Some(low), Some(high)) = (
                Self::datetime_sort_key(&low, table, column),
                Self::datetime_sort_key(&high, table, column),
            ) else {
                continue;
            };
            let index = self.range_index(table, equality, column);
            let Some(bucket) = index.get(key) else {
                return Some(Vec::new());
            };
            let start = bucket.partition_point(|(value, _)| *value < low);
            let end = bucket.partition_point(|(value, _)| *value <= high);
            if start >= end {
                return Some(Vec::new());
            }
            return Some(
                bucket[start..end]
                    .iter()
                    .map(|(_, position)| table.rows[*position].clone())
                    .collect(),
            );
        }
        None
    }

    fn range_index(
        &self,
        table: &crate::catalog::Table,
        equality: usize,
        column: usize,
    ) -> Rc<RangeSeekIndex> {
        let key = (table.qualified_name(), equality, column);
        if let Some(index) = self.range_indexes.borrow().get(&key) {
            return Rc::clone(index);
        }
        let mut index: RangeSeekIndex = HashMap::new();
        for (position, row) in table.rows.iter().enumerate() {
            let Some(equality_key) = join_key_value(&row[equality]) else {
                continue;
            };
            let Some(value) = Self::datetime_sort_key(&row[column], table, column) else {
                continue;
            };
            index
                .entry(equality_key)
                .or_default()
                .push((value, position));
        }
        for bucket in index.values_mut() {
            bucket.sort_unstable_by_key(|(value, _)| *value);
        }
        let index = Rc::new(index);
        self.range_indexes
            .borrow_mut()
            .insert(key, Rc::clone(&index));
        index
    }
    /// The position of the column `expr` names in `table`, when `expr` is a
    /// reference to it under `qualifier` or unqualified.
    fn seek_column(
        &self,
        qualifier: &str,
        table: &crate::catalog::Table,
        expr: &Expr,
    ) -> Option<usize> {
        let index = match expr {
            Expr::Identifier(name) => table.column_index(name)?,
            Expr::CompoundIdentifier(parts) if parts.len() >= 2 => {
                let owner = &parts[parts.len() - 2];
                if !owner.eq_ignore_ascii_case(qualifier) {
                    return None;
                }
                table.column_index(&parts[parts.len() - 1])?
            }
            _ => return None,
        };
        // A string column compares under its collation; the normalised key
        // only matches the default one.
        Some(index)
    }

    /// Whether `expr` can be evaluated before the current `FROM` is bound: a
    /// literal, a variable, or a column qualified by an outer query's name.
    fn independent_of_from(&self, ctx: &Ctx<'_>, expr: &Expr) -> bool {
        match expr {
            Expr::Literal(_) | Expr::Variable(_) | Expr::Global(_) => true,
            Expr::CompoundIdentifier(parts) if parts.len() >= 2 => {
                let owner = &parts[parts.len() - 2];
                !ctx.from_names
                    .iter()
                    .any(|name| name.eq_ignore_ascii_case(owner))
                    && !ctx.frames.is_empty()
            }
            Expr::Unary { expr, .. } | Expr::Cast { expr, .. } | Expr::Convert { expr, .. } => {
                self.independent_of_from(ctx, expr)
            }
            // A bound like `DATEADD(DAY, -3, outer.start_date)` is as
            // independent as the columns it reads.
            Expr::Function { args, .. } => args
                .iter()
                .all(|argument| self.independent_of_from(ctx, argument)),
            _ => false,
        }
    }

    fn is_datetime_column(table: &crate::catalog::Table, column: usize) -> bool {
        matches!(
            table.columns[column].data_type,
            SqlType::Date
                | SqlType::Time { .. }
                | SqlType::DateTime
                | SqlType::DateTime2 { .. }
                | SqlType::SmallDateTime
        )
    }

    /// An orderable key for a date/time value: microseconds since the epoch (or
    /// since midnight for `time`). The display strings `value_key` builds are not
    /// safe to sort when fractional seconds are printed with a variable width.
    fn datetime_sort_key(
        value: &SqlValue,
        table: &crate::catalog::Table,
        column: usize,
    ) -> Option<i64> {
        if !Self::is_datetime_column(table, column) {
            return None;
        }
        match value {
            SqlValue::Time(time) => Some(
                i64::from(time.num_seconds_from_midnight()) * 1_000_000
                    + i64::from(time.nanosecond() / 1_000),
            ),
            other => crate::datetime::timestamp(other)
                .map(|timestamp| timestamp.and_utc().timestamp_micros()),
        }
    }
    fn seek_index(
        &self,
        table: &crate::catalog::Table,
        column: usize,
        second: Option<usize>,
    ) -> Rc<SeekIndex> {
        let key = (table.qualified_name(), column, second);
        if let Some(index) = self.seek_indexes.borrow().get(&key) {
            return Rc::clone(index);
        }
        let mut index: SeekIndex = HashMap::new();
        for (position, row) in table.rows.iter().enumerate() {
            if let Some(mut value) = row.get(column).and_then(join_key_value) {
                if let Some(other) = second {
                    let Some(part) = row.get(other).and_then(join_key_value) else {
                        continue;
                    };
                    value.push('\u{1f}');
                    value.push_str(&part);
                }
                index.entry(value).or_default().push(position);
            }
        }
        let index = Rc::new(index);
        self.seek_indexes
            .borrow_mut()
            .insert(key, Rc::clone(&index));
        index
    }

    /// The locks a read of `table` takes or waits for.
    ///
    /// READ COMMITTED (no hint) releases each shared lock as soon as the row
    /// is read, so the reader takes none: it only waits for rows another
    /// session changed and has not committed, when they could satisfy the
    /// statement's filter. Both the current row and its before-image are
    /// tested, because SQL Server's reader meets the locked row whichever
    /// version its access path reaches. `NOLOCK` and `READ UNCOMMITTED` skip
    /// the wait. `UPDLOCK`, `XLOCK`, `HOLDLOCK` (and the repeatable-read and
    /// serializable levels) and `TABLOCK[X]` take real locks; see
    /// [`Self::take_read_locks`]. `reachable`, when given, narrows the rows
    /// the read can reach, as the keys of a nested-loop join do.
    fn check_read_locks(
        &self,
        ctx: &Ctx<'_>,
        qualifier: &str,
        table: &crate::catalog::Table,
        hints: &[String],
        reachable: Option<&RowFilter<'_>>,
    ) -> Result<(), EngineError> {
        let session = ctx.session;
        if session.isolation_level() == 5 && !self.database.allow_snapshot_isolation {
            return Err(EngineError::snapshot_not_allowed(&self.database.name, 1));
        }
        let Some(locks) = &session.lock_manager else {
            return Ok(());
        };
        let reachable = |row: &[SqlValue]| reachable.is_none_or(|reachable| reachable(row));
        let hinted = |name: &str| hints.iter().any(|hint| hint.eq_ignore_ascii_case(name));
        let key = crate::executor::table_lock_key(&session.database, table);
        if locks.schema_locked(session.id, &key) {
            *session.lock_requests.borrow_mut() =
                vec![Request::new(Resource::Schema(key), Mode::Shared)];
            return Err(EngineError::lock_wait());
        }
        let hold = hinted("HOLDLOCK")
            || hinted("SERIALIZABLE")
            || hinted("REPEATABLEREAD")
            || matches!(session.isolation_level(), 3 | 4);
        let mode = if hinted("XLOCK") || hinted("TABLOCKX") {
            Some(Mode::Exclusive)
        } else if hinted("UPDLOCK") {
            Some(Mode::Update)
        } else if hold || hinted("TABLOCK") {
            Some(Mode::Shared)
        } else {
            None
        };
        if let Some(mode) = mode {
            let whole_table = hinted("TABLOCK") || hinted("TABLOCKX");
            return self.take_read_locks(ctx, qualifier, table, &key, mode, whole_table, hold);
        }
        if hinted("NOLOCK")
            || hinted("READUNCOMMITTED")
            || hinted("READPAST")
            || session.reads_uncommitted()
            || session.is_reading_snapshot()
        {
            return Ok(());
        }
        if !locks.foreign_locks_in(session.id, &key) {
            return Ok(());
        }
        let (table_locked, rows, ghosts) = locks.foreign_exclusive_rows(session.id, &key);
        let mut blocked = Vec::new();
        if table_locked {
            blocked.push(Request::new(Resource::Table(key.clone()), Mode::Shared));
        } else if !rows.is_empty()
            && let Some(indices) = crate::executor::primary_key_positions(table)
        {
            let locked: std::collections::BTreeSet<&String> = rows.iter().collect();
            let mut waits = std::collections::BTreeSet::new();
            for row in &table.rows {
                let row_key = crate::executor::row_lock_key(row, &indices);
                if locked.contains(&row_key)
                    && !waits.contains(&row_key)
                    && reachable(row)
                    && self.row_may_match(ctx, qualifier, table, row)
                {
                    waits.insert(row_key);
                }
            }
            for ghost in &ghosts {
                if locked.contains(&ghost.key)
                    && !waits.contains(&ghost.key)
                    && reachable(&ghost.row)
                    && self.row_may_match(ctx, qualifier, table, &ghost.row)
                {
                    waits.insert(ghost.key.clone());
                }
            }
            blocked.extend(
                waits
                    .into_iter()
                    .map(|row| Request::new(Resource::Row(key.clone(), row), Mode::Shared)),
            );
        }
        if blocked.is_empty() {
            return Ok(());
        }
        *session.lock_requests.borrow_mut() = blocked;
        Err(EngineError::lock_wait())
    }

    /// Takes `mode` on the rows of `table` the statement reads, or on the
    /// whole table. Outside a transaction the locks last for the statement.
    ///
    /// `HOLDLOCK` that finds no row stands in for SQL Server's key-range lock:
    /// it locks the primary-key value the filter names, or the table when the
    /// filter names none, so a concurrent insert of that key waits.
    #[allow(clippy::too_many_arguments)]
    fn take_read_locks(
        &self,
        ctx: &Ctx<'_>,
        qualifier: &str,
        table: &crate::catalog::Table,
        key: &str,
        mode: Mode,
        whole_table: bool,
        hold: bool,
    ) -> Result<(), EngineError> {
        let session = ctx.session;
        if session.isolation_level() == 5 && !self.database.allow_snapshot_isolation {
            return Err(EngineError::snapshot_not_allowed(&self.database.name, 1));
        }
        let Some(locks) = &session.lock_manager else {
            return Ok(());
        };
        let indices = crate::executor::primary_key_positions(table);
        let mut requests = Vec::new();
        match (&indices, whole_table) {
            (Some(indices), false) => {
                for row in &table.rows {
                    if self.row_may_match(ctx, qualifier, table, row) {
                        requests.push(Request::new(
                            Resource::Row(
                                key.to_owned(),
                                crate::executor::row_lock_key(row, indices),
                            ),
                            mode,
                        ));
                    }
                }
                if requests.is_empty() && hold {
                    let resource = match self.filtered_key(ctx, qualifier, table, indices) {
                        Some(row) => Resource::Row(key.to_owned(), row),
                        None => Resource::Table(key.to_owned()),
                    };
                    requests.push(Request::new(resource, mode));
                }
            }
            _ => requests.push(Request::new(Resource::Table(key.to_owned()), mode)),
        }
        let duration = if session.transaction_count > 0 && (hold || mode != Mode::Shared) {
            crate::locks::LockDuration::Transaction
        } else {
            crate::locks::LockDuration::Statement
        };
        locks
            .try_acquire(session.id, &requests, duration)
            .map_err(|blocked| {
                *session.lock_requests.borrow_mut() = blocked;
                EngineError::lock_wait()
            })
    }

    /// The primary-key value the filter pins with `column = <value>` for every
    /// key column, evaluated without the table's row.
    fn filtered_key(
        &self,
        ctx: &Ctx<'_>,
        qualifier: &str,
        table: &crate::catalog::Table,
        indices: &[usize],
    ) -> Option<String> {
        let filters = ctx.filters.as_ref()?;
        let mut values = Vec::with_capacity(indices.len());
        for index in indices {
            let column = &table.columns[*index];
            let value = filters.iter().find_map(|conjunct| {
                let Expr::Binary {
                    op: BinaryOp::Equal,
                    left,
                    right,
                } = conjunct
                else {
                    return None;
                };
                let names_column = |expr: &Expr| match expr {
                    Expr::Identifier(name) => name.eq_ignore_ascii_case(&column.name),
                    Expr::CompoundIdentifier(parts) => {
                        parts.len() == 2
                            && parts[0].eq_ignore_ascii_case(qualifier)
                            && parts[1].eq_ignore_ascii_case(&column.name)
                    }
                    _ => false,
                };
                let other = if names_column(left) {
                    right
                } else if names_column(right) {
                    left
                } else {
                    return None;
                };
                let value = self.eval(ctx, other).ok()?;
                coerce(value, column.data_type).ok()
            })?;
            values.push(value);
        }
        Some(crate::locks::row_key(&values))
    }

    /// Whether `row` of `table` could pass every filter conjunct that only
    /// names the table. A conjunct that names anything else, or fails to
    /// evaluate, does not rule the row out.
    fn row_may_match(
        &self,
        ctx: &Ctx<'_>,
        qualifier: &str,
        table: &crate::catalog::Table,
        row: &[SqlValue],
    ) -> bool {
        let Some(filters) = &ctx.filters else {
            return true;
        };
        let relation = Relation {
            names: NameIndex::default(),
            fields: table
                .columns
                .iter()
                .map(|column| Field {
                    name: column.name.clone(),
                    qualifier: Some(qualifier.to_owned()),
                    data_type: column.data_type,
                })
                .collect(),
            rows: vec![row.to_vec()],
        };
        let frame = Frame {
            relation: &relation,
            row: 0,
            ordinal: 0,
            group: None,
        };
        let row_ctx = ctx.with_frame(frame);
        filters
            .iter()
            .filter(|conjunct| resolves_over(conjunct, &[&relation]))
            .all(|conjunct| {
                !matches!(
                    self.eval(&row_ctx, conjunct)
                        .map(|value| value.as_sql_bool()),
                    Ok(Some(false) | None)
                )
            })
    }

    fn execute_join(
        &self,
        ctx: &Ctx<'_>,
        left: Relation,
        join: &Join,
    ) -> Result<Relation, EngineError> {
        if !crate::executor::profile::enabled() {
            return self.execute_join_unprofiled(ctx, left, join);
        }
        let started = std::time::Instant::now();
        let result = self.execute_join_unprofiled(ctx, left, join);
        crate::executor::profile::record_operator(
            || {
                let kind = match &join.operator {
                    JoinOperator::Inner(_) => "inner join",
                    JoinOperator::Left(_) => "left join",
                    JoinOperator::Right(_) => "right join",
                    JoinOperator::Full(_) => "full join",
                    JoinOperator::Cross => "cross join",
                    JoinOperator::CrossApply => "cross apply",
                    JoinOperator::OuterApply => "outer apply",
                };
                format!("{kind} {}", factor_label(&join.relation))
            },
            started.elapsed(),
        );
        result
    }

    fn execute_join_unprofiled(
        &self,
        ctx: &Ctx<'_>,
        left: Relation,
        join: &Join,
    ) -> Result<Relation, EngineError> {
        match &join.operator {
            JoinOperator::Cross => {
                let right = self.execute_table_factor(ctx, &join.relation)?;
                Ok(cross_join(left, right))
            }
            JoinOperator::CrossApply => self.execute_apply(ctx, left, &join.relation, false),
            JoinOperator::OuterApply => self.execute_apply(ctx, left, &join.relation, true),
            JoinOperator::Inner(constraint) => {
                self.join_table(ctx, left, &join.relation, constraint, JoinKind::Inner)
            }
            JoinOperator::Left(constraint) => {
                self.join_table(ctx, left, &join.relation, constraint, JoinKind::Left)
            }
            JoinOperator::Right(constraint) => {
                let right = self.execute_table_factor(ctx, &join.relation)?;
                self.join_on(ctx, left, right, constraint, JoinKind::Right)
            }
            JoinOperator::Full(constraint) => {
                let right = self.execute_table_factor(ctx, &join.relation)?;
                self.join_on(ctx, left, right, constraint, JoinKind::Full)
            }
        }
    }

    /// The right side of an inner or left join, read through an index probe:
    /// only the base-table rows whose `ON` equality column matches some left
    /// row's value. Rows outside that set cannot satisfy the `ON`, so the join
    /// over them gives the same result as over the whole table. Compound
    /// predicates still run in full in [`Self::join_on`].
    ///
    /// Logical reads are what SQL Server's optimizer would pick: one probe
    /// per left row (two index pages each) or a scan, whichever is cheaper.
    fn join_table(
        &self,
        ctx: &Ctx<'_>,
        left: Relation,
        factor: &TableFactor,
        constraint: &JoinConstraint,
        kind: JoinKind,
    ) -> Result<Relation, EngineError> {
        let fallback = |left| {
            let right = self.execute_table_factor(ctx, factor)?;
            self.join_on(ctx, left, right, constraint, kind)
        };
        let TableFactor::Table { name, alias, hints } = factor else {
            return fallback(left);
        };
        let JoinConstraint::On(on) = constraint else {
            return fallback(left);
        };
        if ctx.lookup_cte(name).is_some() || ctx.session.trigger_table(name).is_some() {
            return fallback(left);
        }
        let owned_meta: Option<Rc<crate::catalog::Table>>;
        let (table, is_base): (&crate::catalog::Table, bool) =
            if crate::executor::is_table_variable(name) {
                let Some(table) = ctx.session.table_variable(name) else {
                    return fallback(left);
                };
                (table, false)
            } else if let Some(table) = ctx.session.temp_table(name) {
                (table, false)
            } else if let Some(table) = self.database.table(name) {
                (table, true)
            } else if let Some(meta) = self.metadata_table(name) {
                owned_meta = Some(meta);
                (owned_meta.as_deref().unwrap(), false)
            } else {
                return fallback(left);
            };
        // A small table is read whole, as SQL Server scans it; its lock
        // check still only meets the rows the join's keys reach.
        let small = table.rows.len() < 64;
        let exposed = alias.as_deref().unwrap_or_else(|| {
            name.rsplit_once('.')
                .map_or(name.as_str(), |(_, object)| object)
        });
        let mut conjuncts = Vec::new();
        collect_conjuncts(on, &mut conjuncts);
        let probe = conjuncts.into_iter().find_map(|conjunct| {
            let Expr::Binary {
                op: BinaryOp::Equal,
                left: one,
                right: other,
            } = conjunct
            else {
                return None;
            };
            [(one, other), (other, one)]
                .into_iter()
                .find_map(|(column_side, value_side)| {
                    let column = self.seek_column(exposed, table, column_side)?;
                    let mentions_right = expression_references(value_side, exposed)
                        || matches!(value_side.as_ref(), Expr::Identifier(name) if table.column_index(name).is_some());
                    (!mentions_right && resolves_over(value_side, &[&left]))
                        .then_some((column, value_side.as_ref()))
                })
        });
        let Some((column, value_expr)) = probe else {
            return fallback(left);
        };
        let qualifier = alias.as_deref().unwrap_or(name.as_str());
        // A qualified column equality needs no materialized right relation
        // or second hash table. Keep the original left-major order and
        // compare the actual values, since the hash is only a candidate key.
        let direct = match (on, value_expr) {
            (
                Expr::Binary {
                    op: BinaryOp::Equal,
                    ..
                },
                Expr::CompoundIdentifier(parts),
            ) if parts.len() == 2 => left.field_index(Some(&parts[0]), &parts[1])?,
            _ => None,
        };
        let mut keys = Vec::with_capacity(left.rows.len());
        for (row, values) in left.rows.iter().enumerate() {
            let key = if let Some(position) = direct {
                join_key_value(&values[position])
            } else {
                let frame = Frame {
                    relation: &left,
                    row,
                    ordinal: row,
                    group: None,
                };
                join_key_value(&self.eval(&ctx.with_frame(frame), value_expr)?)
            };
            keys.push(key);
        }
        let probe_keys: HashSet<&str> = keys.iter().filter_map(Option::as_deref).collect();
        if is_base {
            let reachable = |row: &[SqlValue]| {
                row.get(column)
                    .and_then(join_key_value)
                    .is_some_and(|key| probe_keys.contains(key.as_str()))
            };
            self.check_read_locks(ctx, qualifier, table, hints, Some(&reachable))?;
        }
        if let Some(rows) = self.seek(ctx, exposed, table) {
            crate::activity::add_reads(
                ctx.session.id,
                2 + pages_for(table, rows.len()).saturating_sub(1),
            );
            let right = Relation::table_with_rows(alias.as_deref(), name, table, rows);
            return self.join_on(ctx, left, right, constraint, kind);
        }
        let index = self.seek_index(table, column, None);
        let reads = if small {
            scan_pages(table)
        } else {
            let count = probe_keys
                .iter()
                .filter_map(|key| index.get(*key))
                .map(Vec::len)
                .sum();
            let probes = 2 * left.rows.len() + pages_for(table, count);
            if leads_an_index(table, column) {
                probes
            } else {
                probes.min(scan_pages(table))
            }
        };
        crate::activity::add_reads(ctx.session.id, reads);
        let mut right = Relation::table_with_rows(alias.as_deref(), name, table, Vec::new());
        if let Some(position) = direct {
            let fields = combined_fields(&left, &right);
            let mut rows = Vec::with_capacity(left.rows.len());
            for (mut row, key) in left.rows.into_iter().zip(keys) {
                let mut found = key
                    .as_ref()
                    .and_then(|key| index.get(key))
                    .into_iter()
                    .flatten()
                    .filter(|i| {
                        compare_values(&row[position], &table.rows[**i][column])
                            == Some(Ordering::Equal)
                    })
                    .peekable();
                if found.peek().is_none() && kind == JoinKind::Left {
                    row.resize(fields.len(), SqlValue::Null);
                    rows.push(row);
                    continue;
                }
                while let Some(&i) = found.next() {
                    if found.peek().is_none() {
                        row.extend(table.rows[i].iter().cloned());
                        rows.push(row);
                        break;
                    }
                    rows.push(combined_row(&row, &table.rows[i]));
                }
            }
            return Ok(Relation::from_fields(fields, rows));
        }
        if small {
            right.rows = table.rows.clone();
        } else {
            let mut positions = Vec::new();
            for key in probe_keys {
                if let Some(found) = index.get(key) {
                    positions.extend(found.iter().copied());
                }
            }
            positions.sort_unstable();
            right.rows = positions
                .into_iter()
                .map(|i| table.rows[i].clone())
                .collect();
        }
        self.join_on(ctx, left, right, constraint, kind)
    }

    /// Nested-loop join for the four comparison joins. Column order is always
    /// left then right, including for `RIGHT JOIN`.
    ///
    /// An `ON` whose conjunctions include provable equalities between the two
    /// sides takes a hash path instead: building a probe table costs one pass
    /// over the right relation, so an ORM introspection join over thousands of
    /// metadata rows finishes in milliseconds rather than minutes. Every
    /// candidate pair is still checked against the whole `ON` expression, so
    /// residual predicates and `NULL` semantics are unchanged, and rows come
    /// out in the same left-major order as the nested loop.
    fn join_on(
        &self,
        ctx: &Ctx<'_>,
        left: Relation,
        right: Relation,
        constraint: &JoinConstraint,
        kind: JoinKind,
    ) -> Result<Relation, EngineError> {
        let fields = combined_fields(&left, &right);
        let keep_left = matches!(kind, JoinKind::Left | JoinKind::Full);
        if let Some(keys) = equi_join_keys(constraint, &left, &right) {
            let matches = self.hash_join(ctx, &left, &right, constraint, &keys)?;
            let mut matched_right = vec![false; right.rows.len()];
            for found in &matches {
                for right_index in found {
                    if let Some(matched) = matched_right.get_mut(*right_index) {
                        *matched = true;
                    }
                }
            }
            let left_width = left.fields.len();
            let mut rows = assemble_join(left.rows, &right, matches, keep_left);
            if matches!(kind, JoinKind::Right | JoinKind::Full) {
                for (right_index, right_row) in right.rows.iter().enumerate() {
                    if !matched_right[right_index] {
                        rows.push(combined_row(&null_row(left_width), right_row));
                    }
                }
            }
            return Ok(Relation {
                names: NameIndex::default(),
                fields,
                rows,
            });
        }
        let mut matches = Vec::with_capacity(left.rows.len());
        let mut matched_right = vec![false; right.rows.len()];
        for left_index in 0..left.rows.len() {
            let mut found = Vec::new();
            for (right_index, matched) in matched_right.iter_mut().enumerate() {
                if self.join_matches(ctx, &left, left_index, &right, right_index, constraint)? {
                    *matched = true;
                    found.push(right_index);
                }
            }
            matches.push(found);
        }
        let left_width = left.fields.len();
        let mut rows = assemble_join(left.rows, &right, matches, keep_left);
        if matches!(kind, JoinKind::Right | JoinKind::Full) {
            for (right_index, right_row) in right.rows.iter().enumerate() {
                if !matched_right[right_index] {
                    rows.push(combined_row(&null_row(left_width), right_row));
                }
            }
        }
        Ok(Relation {
            names: NameIndex::default(),
            fields,
            rows,
        })
    }

    fn join_matches(
        &self,
        ctx: &Ctx<'_>,
        left: &Relation,
        left_index: usize,
        right: &Relation,
        right_index: usize,
        constraint: &JoinConstraint,
    ) -> Result<bool, EngineError> {
        let frame = Frame {
            relation: left,
            row: left_index,
            ordinal: 0,
            group: None,
        };
        let row_ctx = ctx.with_frame(frame);
        let frame = Frame {
            relation: right,
            row: right_index,
            ordinal: 0,
            group: None,
        };
        let row_ctx = row_ctx.with_frame(frame);
        match constraint {
            JoinConstraint::None => Ok(true),
            JoinConstraint::On(expr) => Ok(self.eval(&row_ctx, expr)?.as_sql_bool() == Some(true)),
            JoinConstraint::Using(columns) => {
                for column in columns {
                    let left_value = lookup_in_relation(left, left_index, column)?;
                    let right_value = lookup_in_relation(right, right_index, column)?;
                    if left_value.is_null() || right_value.is_null() {
                        return Ok(false);
                    }
                    if compare_values(&left_value, &right_value) != Some(Ordering::Equal) {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
        }
    }

    /// Hash join over the provable equality keys extracted from the `ON`
    /// clause. Rows whose key contains `NULL` never match, which is exactly
    /// what the nested loop does.
    fn hash_join(
        &self,
        ctx: &Ctx<'_>,
        left: &Relation,
        right: &Relation,
        constraint: &JoinConstraint,
        keys: &[(Expr, Expr)],
    ) -> Result<Vec<Vec<usize>>, EngineError> {
        let mut probes: HashMap<String, Vec<usize>> = HashMap::new();
        for (index, _) in right.rows.iter().enumerate() {
            let expressions = keys.iter().map(|(_, right)| right);
            if let Some(key) = self.join_key(ctx, right, index, expressions)? {
                probes.entry(key).or_default().push(index);
            }
        }
        let mut matches = Vec::with_capacity(left.rows.len());
        let empty: Vec<usize> = Vec::new();
        for left_index in 0..left.rows.len() {
            let expressions = keys.iter().map(|(left, _)| left);
            let candidates = self
                .join_key(ctx, left, left_index, expressions)?
                .and_then(|key| probes.get(&key))
                .unwrap_or(&empty);
            let mut found = Vec::new();
            for right_index in candidates {
                if self.join_matches(ctx, left, left_index, right, *right_index, constraint)? {
                    found.push(*right_index);
                }
            }
            matches.push(found);
        }
        Ok(matches)
    }

    /// Evaluates one side's equality keys for a single row. `None` means the
    /// row cannot participate in a hash match (a `NULL` key, or a value whose
    /// type the comparison would not call equal).
    fn join_key<'e>(
        &self,
        ctx: &Ctx<'_>,
        relation: &Relation,
        index: usize,
        expressions: impl Iterator<Item = &'e Expr>,
    ) -> Result<Option<String>, EngineError> {
        let frame = Frame {
            relation,
            row: index,
            ordinal: 0,
            group: None,
        };
        let row_ctx = ctx.with_frame(frame);
        let mut key = String::new();
        for expression in expressions {
            let value = self.eval(&row_ctx, expression)?;
            match join_key_value(&value) {
                Some(part) => {
                    key.push_str(&part);
                    key.push('\u{1f}');
                }
                None => return Ok(None),
            }
        }
        Ok(Some(key))
    }

    fn execute_apply(
        &self,
        ctx: &Ctx<'_>,
        mut left: Relation,
        factor: &TableFactor,
        outer: bool,
    ) -> Result<Relation, EngineError> {
        if left.rows.is_empty() {
            let probe = Relation {
                names: NameIndex::default(),
                fields: left.fields.clone(),
                rows: vec![null_row(left.fields.len())],
            };
            let frame = Frame {
                relation: &probe,
                row: 0,
                ordinal: 0,
                group: None,
            };
            let probe_ctx = ctx.with_frame(frame);
            let right = self.execute_table_factor(&probe_ctx, factor)?;
            return Ok(Relation {
                names: NameIndex::default(),
                fields: combined_fields(&left, &right),
                rows: Vec::new(),
            });
        }

        if left.rows.len() >= 4
            && let Some(relation) = self.try_hash_apply(ctx, &left, factor, outer)?
        {
            return Ok(relation);
        }

        let mut fields: Option<Vec<Field>> = None;
        let mut rows = Vec::with_capacity(left.rows.len());
        for index in 0..left.rows.len() {
            let frame = Frame {
                relation: &left,
                row: index,
                ordinal: 0,
                group: None,
            };
            let row_ctx = ctx.with_frame(frame);
            let mut right = self.execute_table_factor(&row_ctx, factor)?;
            if fields.is_none() {
                fields = Some(combined_fields(&left, &right));
            }
            // The lateral query has finished reading this row. Only fan-out
            // requires copies; the common TOP 1 / aggregate case moves both.
            let mut left_row = std::mem::take(&mut left.rows[index]);
            if let Some(last) = right.rows.pop() {
                for right_row in right.rows {
                    let mut joined = left_row.clone();
                    joined.extend(right_row);
                    rows.push(joined);
                }
                left_row.extend(last);
                rows.push(left_row);
            } else if outer {
                left_row.resize(left_row.len() + right.fields.len(), SqlValue::Null);
                rows.push(left_row);
            }
        }
        Ok(Relation {
            names: NameIndex::default(),
            fields: fields.unwrap_or_else(|| left.fields.clone()),
            rows,
        })
    }

    /// Decorrelated hash-indexed `CROSS APPLY` / `OUTER APPLY` for derived
    /// subqueries whose only correlation to `left` is equality predicates in
    /// `WHERE` (`inner_expr = outer_expr`). Evaluates the inner `FROM` once,
    /// partitions rows into hash buckets, and runs `ORDER BY`/`TOP`/projection
    /// only on each outer row's matching bucket.
    fn try_hash_apply(
        &self,
        ctx: &Ctx<'_>,
        left: &Relation,
        factor: &TableFactor,
        outer: bool,
    ) -> Result<Option<Relation>, EngineError> {
        let TableFactor::Derived {
            query,
            alias,
            columns,
        } = factor
        else {
            return Ok(None);
        };
        let SetExpr::Select(select) = &query.body else {
            return Ok(None);
        };
        if !query.with.is_empty()
            || query.offset.is_some()
            || query.fetch.is_some()
            || query.for_xml.is_some()
            || query.for_json.is_some()
            || select.into.is_some()
            || !select.group_by.is_empty()
            || select.having.is_some()
            || select.from.is_empty()
            || select.projection.iter().any(|item| {
                let mut wins = Vec::new();
                collect_window_exprs(&item.expr, &mut wins);
                contains_aggregate(&item.expr) || !wins.is_empty()
            })
            || query.order_by.iter().any(|item| {
                let mut wins = Vec::new();
                collect_window_exprs(&item.expr, &mut wins);
                contains_aggregate(&item.expr) || !wins.is_empty()
            })
        {
            return Ok(None);
        }
        let Some(selection) = &select.selection else {
            return Ok(None);
        };
        let mut names = Vec::new();
        for item in &select.from {
            if !from_is_decorrelatable(item) {
                return Ok(None);
            }
            collect_from_names(item, &mut names);
        }
        if names.is_empty() {
            return Ok(None);
        }
        if select
            .top
            .as_ref()
            .is_some_and(|top| references_outer(&top.quantity, &names))
        {
            return Ok(None);
        }
        for item in &select.from {
            for join in &item.joins {
                let on_expr = match &join.operator {
                    JoinOperator::Inner(JoinConstraint::On(e))
                    | JoinOperator::Left(JoinConstraint::On(e))
                    | JoinOperator::Right(JoinConstraint::On(e))
                    | JoinOperator::Full(JoinConstraint::On(e)) => Some(e),
                    _ => None,
                };
                if on_expr.is_some_and(|e| references_outer(e, &names)) {
                    return Ok(None);
                }
            }
        }

        let mut conjuncts = Vec::new();
        collect_conjuncts(selection, &mut conjuncts);
        let mut inner_keys = Vec::new();
        let mut outer_keys = Vec::new();
        let mut residual_outer: Vec<Expr> = Vec::new();
        let mut rest: Option<Expr> = None;
        for conjunct in conjuncts {
            if let Expr::Binary {
                op: BinaryOp::Equal,
                left: l,
                right: r,
            } = conjunct
                && !contains_collate(conjunct)
            {
                let pair = match (
                    references_outer(l, &names),
                    references_inner(l, &names),
                    references_outer(r, &names),
                    references_inner(r, &names),
                ) {
                    (false, _, true, false) => Some((l, r)),
                    (true, false, false, _) => Some((r, l)),
                    _ => None,
                };
                if let Some((inner_side, outer_side)) = pair {
                    inner_keys.push(inner_side.as_ref().clone());
                    outer_keys.push(outer_side.as_ref().clone());
                    continue;
                }
            }
            if references_outer(conjunct, &names) {
                residual_outer.push(conjunct.clone());
                continue;
            }
            rest = Some(match rest {
                None => conjunct.clone(),
                Some(previous) => Expr::Binary {
                    op: BinaryOp::And,
                    left: Box::new(previous),
                    right: Box::new(conjunct.clone()),
                },
            });
        }
        if outer_keys.is_empty() {
            return Ok(None);
        }

        // Execute the decorrelated inner FROM + pure-inner WHERE once.
        let mut detached = ctx.clone();
        detached.frames.clear();
        detached.windows = None;
        detached.filters = None;
        let scan_ctx = detached.with_filters(rest.as_ref(), &select.from);
        let (mut inner_rel, leftover) =
            match self.execute_from_with_predicate(&scan_ctx, &select.from, rest.as_ref(), None) {
                Ok(result) => result,
                Err(error) if error.is_lock_wait() => return Err(error),
                Err(_) => return Ok(None),
            };
        if let Some(predicate) = leftover {
            let mut rem = Vec::new();
            collect_conjuncts(&predicate, &mut rem);
            inner_rel = match self.filter_relation(&detached, inner_rel, &rem) {
                Ok(rel) => rel,
                Err(error) if error.is_lock_wait() => return Err(error),
                Err(_) => return Ok(None),
            };
        }

        // Build projection with both outer (`left`) and inner (`inner_rel`) frames
        // in scope so projections/ORDER BY referencing outer columns resolve.
        let outer_type_frame = Frame {
            relation: left,
            row: NO_ROW,
            ordinal: 0,
            group: None,
        };
        let inner_type_frame = Frame {
            relation: &inner_rel,
            row: NO_ROW,
            ordinal: 0,
            group: None,
        };
        let type_ctx = ctx
            .with_frame(outer_type_frame)
            .with_frame(inner_type_frame);
        let projection = match self.build_projection(&type_ctx, &inner_rel, select) {
            Ok(proj) => proj,
            Err(_) => return Ok(None),
        };
        let raw_right_fields: Vec<Field> =
            projection.iter().map(|item| item.field().clone()).collect();
        let right_shell = Relation {
            names: NameIndex::default(),
            fields: raw_right_fields,
            rows: Vec::new(),
        }
        .rename_columns(columns, alias.as_deref().unwrap_or("derived table"))?
        .with_qualifier(alias.as_deref());
        let right_fields = right_shell.fields;
        let out_fields = {
            let mut f = left.fields.clone();
            f.extend(right_fields.iter().cloned());
            f
        };

        // Partition inner rows by their correlation key tuple.
        let mut buckets: HashMap<Vec<String>, Vec<usize>> = HashMap::new();
        let mut kinds: Vec<Option<char>> = vec![None; inner_keys.len()];
        let mut key_buf = Vec::with_capacity(inner_keys.len());
        for row_idx in 0..inner_rel.rows.len() {
            let frame = Frame {
                relation: &inner_rel,
                row: row_idx,
                ordinal: row_idx,
                group: None,
            };
            let row_ctx = detached.with_frame(frame);
            key_buf.clear();
            let mut has_null = false;
            for (pos, key_expr) in inner_keys.iter().enumerate() {
                let value = match self.eval(&row_ctx, key_expr) {
                    Ok(v) => v,
                    Err(error) if error.is_lock_wait() => return Err(error),
                    Err(_) => return Ok(None),
                };
                let Some(key) = join_key_value(&value) else {
                    has_null = true;
                    break;
                };
                let prefix = key.chars().next();
                if let Some(expected) = kinds[pos] {
                    if prefix != Some(expected) {
                        return Ok(None);
                    }
                } else {
                    kinds[pos] = prefix;
                }
                key_buf.push(key);
            }
            if !has_null {
                buckets.entry(key_buf.clone()).or_default().push(row_idx);
            }
        }

        let order_by = &query.order_by;
        let mut out_rows = Vec::with_capacity(left.rows.len());
        let null_right = null_row(right_fields.len());
        let mut probe = Vec::with_capacity(outer_keys.len());

        for (left_idx, left_row) in left.rows.iter().enumerate() {
            let left_frame = Frame {
                relation: left,
                row: left_idx,
                ordinal: 0,
                group: None,
            };
            let left_ctx = ctx.with_frame(left_frame);
            probe.clear();
            let mut has_null = false;
            for (expr, kind) in outer_keys.iter().zip(&kinds) {
                let value = self.eval(&left_ctx, expr)?;
                let Some(key) = join_key_value(&value) else {
                    has_null = true;
                    break;
                };
                if kind.is_some_and(|k| !key.starts_with(k)) {
                    return Ok(None);
                }
                probe.push(key);
            }
            let matching = if has_null { None } else { buckets.get(&probe) };
            let Some(bucket) = matching else {
                if outer {
                    out_rows.push(combined_row(left_row, &null_right));
                }
                continue;
            };

            let mut projected: Vec<ProjectedRow> = Vec::with_capacity(bucket.len());
            for &row_idx in bucket {
                let frame = Frame {
                    relation: &inner_rel,
                    row: row_idx,
                    ordinal: projected.len(),
                    group: None,
                };
                let row_ctx = left_ctx.with_frame(frame);
                if !residual_outer.is_empty() {
                    let mut passes = true;
                    for pred in &residual_outer {
                        if self.eval(&row_ctx, pred)?.as_sql_bool() != Some(true) {
                            passes = false;
                            break;
                        }
                    }
                    if !passes {
                        continue;
                    }
                }
                let values = self.project_row(&row_ctx, &inner_rel, frame, &projection)?;
                let keys = self.order_keys(&row_ctx, &values, &projection, order_by)?;
                projected.push(ProjectedRow { values, keys });
            }
            if select.distinct {
                let mut seen = HashSet::new();
                projected.retain(|row| seen.insert(row_key(&row.values)));
            }
            if !order_by.is_empty() {
                projected.sort_by(|l, r| compare_keys(order_by, &l.keys, &r.keys));
            }
            if let Some(top) = &select.top {
                projected = self.apply_top(&detached, top, projected, order_by)?;
            }
            if projected.is_empty() {
                if outer {
                    out_rows.push(combined_row(left_row, &null_right));
                }
            } else {
                for row in projected {
                    out_rows.push(combined_row(left_row, &row.values));
                }
            }
        }

        Ok(Some(Relation {
            names: NameIndex::default(),
            fields: out_fields,
            rows: out_rows,
        }))
    }

    // -----------------------------------------------------------------------
    // Projection, grouping and windows
    // -----------------------------------------------------------------------

    fn build_projection<'q>(
        &self,
        ctx: &Ctx<'_>,
        source: &Relation,
        select: &'q Select,
    ) -> Result<Vec<ProjectionItem<'q>>, EngineError> {
        let mut items = Vec::with_capacity(select.projection.len());
        for item in &select.projection {
            match &item.expr {
                Expr::Star => {
                    for (index, field) in source.fields.iter().enumerate() {
                        items.push(ProjectionItem::Field {
                            index,
                            field: field.clone(),
                        });
                    }
                }
                Expr::QualifiedWildcard(alias) => {
                    let mut matched = false;
                    for (index, field) in source.fields.iter().enumerate() {
                        if field
                            .qualifier
                            .as_deref()
                            .is_some_and(|qualifier| qualifier_equals(qualifier, alias))
                        {
                            matched = true;
                            items.push(ProjectionItem::Field {
                                index,
                                field: field.clone(),
                            });
                        }
                    }
                    if !matched {
                        return Err(column_not_found(alias));
                    }
                }
                expr => {
                    let data_type = self.infer_type(ctx, expr)?;
                    let name = item.alias.clone().unwrap_or_else(|| output_label(expr));
                    items.push(ProjectionItem::Expr {
                        expr,
                        field: Field {
                            name,
                            qualifier: None,
                            data_type,
                        },
                    });
                }
            }
        }
        Ok(items)
    }

    fn project_row(
        &self,
        ctx: &Ctx<'_>,
        source: &Relation,
        frame: Frame<'_>,
        projection: &[ProjectionItem<'_>],
    ) -> Result<Vec<SqlValue>, EngineError> {
        let mut values = Vec::with_capacity(projection.len());
        for item in projection {
            values.push(match item {
                ProjectionItem::Field { index, .. } => {
                    if frame.row == NO_ROW {
                        SqlValue::Null
                    } else {
                        source.rows[frame.row][*index].clone()
                    }
                }
                ProjectionItem::Expr { expr, .. } => self.eval(ctx, expr)?,
            });
        }
        Ok(values)
    }

    fn group_rows(
        &self,
        ctx: &Ctx<'_>,
        source: &Relation,
        group_by: &[Expr],
    ) -> Result<Vec<Group>, EngineError> {
        if group_by.is_empty() {
            let representative = if source.rows.is_empty() { NO_ROW } else { 0 };
            return Ok(vec![Group {
                representative,
                rows: (0..source.rows.len()).collect(),
            }]);
        }
        let mut order: Vec<String> = Vec::new();
        let mut buckets: HashMap<String, Group> = HashMap::new();
        for (index, _) in source.rows.iter().enumerate() {
            let frame = Frame {
                relation: source,
                row: index,
                ordinal: index,
                group: None,
            };
            let row_ctx = ctx.with_frame(frame);
            let mut key = Vec::with_capacity(group_by.len());
            for expr in group_by {
                key.push(self.eval(&row_ctx, expr)?);
            }
            let key = row_key(&key);
            match buckets.get_mut(&key) {
                Some(group) => group.rows.push(index),
                None => {
                    order.push(key.clone());
                    buckets.insert(
                        key,
                        Group {
                            representative: index,
                            rows: vec![index],
                        },
                    );
                }
            }
        }
        Ok(order
            .into_iter()
            .filter_map(|key| buckets.remove(&key))
            .collect())
    }

    fn collect_windows(&self, select: &Select, order_by: &[OrderByExpr]) -> Vec<Expr> {
        let mut windows = Vec::new();
        for item in &select.projection {
            collect_window_exprs(&item.expr, &mut windows);
        }
        for order in order_by {
            collect_window_exprs(&order.expr, &mut windows);
        }
        windows
    }

    fn compute_windows(
        &self,
        ctx: &Ctx<'_>,
        source: &Relation,
        groups: Option<&[Group]>,
        windows: &[Expr],
    ) -> Result<Windows, EngineError> {
        // The aggregate rows below update the last frame; it must be the
        // source relation, not an outer APPLY's row.
        let window_ctx = ctx.with_frame(Frame {
            relation: source,
            row: 0,
            ordinal: 0,
            group: None,
        });
        let count = logical_count(source, groups);
        let mut results: Windows = Vec::with_capacity(windows.len());
        for window in windows {
            let Expr::Function {
                name,
                args,
                distinct,
                over: Some(spec),
                ..
            } = window
            else {
                continue;
            };
            let mut values = vec![SqlValue::Null; count];
            let partitions = self.window_partitions(&window_ctx, source, groups, spec, count)?;
            for partition in partitions {
                let sorted = self.sort_partition(&window_ctx, source, groups, spec, &partition)?;
                self.assign_window(
                    &window_ctx,
                    name,
                    args,
                    *distinct,
                    spec,
                    source,
                    groups,
                    &sorted,
                    &mut values,
                )?;
            }
            results.push((window.clone(), values));
        }
        Ok(results)
    }

    fn window_partitions(
        &self,
        ctx: &Ctx<'_>,
        source: &Relation,
        groups: Option<&[Group]>,
        spec: &WindowSpec,
        count: usize,
    ) -> Result<Vec<Vec<usize>>, EngineError> {
        let mut order: Vec<String> = Vec::new();
        let mut buckets: HashMap<String, Vec<usize>> = HashMap::new();
        for index in 0..count {
            let frame = logical_frame(source, groups, index);
            let row_ctx = ctx.with_frame(frame);
            let mut key = Vec::with_capacity(spec.partition_by.len());
            for expr in &spec.partition_by {
                key.push(self.eval(&row_ctx, expr)?);
            }
            let key = row_key(&key);
            match buckets.get_mut(&key) {
                Some(rows) => rows.push(index),
                None => {
                    order.push(key.clone());
                    buckets.insert(key, vec![index]);
                }
            }
        }
        Ok(order
            .into_iter()
            .filter_map(|key| buckets.remove(&key))
            .collect())
    }

    fn sort_partition(
        &self,
        ctx: &Ctx<'_>,
        source: &Relation,
        groups: Option<&[Group]>,
        spec: &WindowSpec,
        partition: &[usize],
    ) -> Result<Vec<usize>, EngineError> {
        // A stable sort on identical keys preserves the input order. Tally
        // queries commonly spell this as ORDER BY (SELECT NULL).
        if spec
            .order_by
            .iter()
            .all(|order| is_constant_order_expr(&order.expr))
        {
            return Ok(partition.to_vec());
        }
        let mut keyed: Vec<(Vec<SqlValue>, usize)> = Vec::with_capacity(partition.len());
        for &index in partition {
            let frame = logical_frame(source, groups, index);
            let row_ctx = ctx.with_frame(frame);
            let mut key = Vec::with_capacity(spec.order_by.len());
            for order in &spec.order_by {
                key.push(self.eval(&row_ctx, &order.expr)?);
            }
            keyed.push((key, index));
        }
        keyed.sort_by(|left, right| compare_keys(&spec.order_by, &left.0, &right.0));
        Ok(keyed.into_iter().map(|(_, index)| index).collect())
    }

    #[allow(clippy::too_many_arguments)]
    fn assign_window(
        &self,
        ctx: &Ctx<'_>,
        name: &str,
        args: &[Expr],
        distinct: bool,
        spec: &WindowSpec,
        source: &Relation,
        groups: Option<&[Group]>,
        sorted: &[usize],
        values: &mut [SqlValue],
    ) -> Result<(), EngineError> {
        let upper = name.to_uppercase();
        let physical = |index: usize| match groups {
            Some(groups) => groups[index].representative,
            None => index,
        };
        match upper.as_str() {
            "ROW_NUMBER" | "RANK" | "DENSE_RANK" | "NTILE" => {
                let tiles = if upper == "NTILE" {
                    let arg = arg(args, 0)?;
                    let frame = logical_frame(source, groups, sorted.first().copied().unwrap_or(0));
                    let row_ctx = ctx.with_frame(frame);
                    usize::try_from(int_of(&self.eval(&row_ctx, arg)?).unwrap_or(0)).unwrap_or(0)
                } else {
                    0
                };
                let mut rank = 0_usize;
                let mut dense = 0_usize;
                for (position, &index) in sorted.iter().enumerate() {
                    let same = position > 0
                        && self.window_keys_equal(
                            ctx,
                            source,
                            groups,
                            spec,
                            sorted[position - 1],
                            index,
                        )?;
                    if !same {
                        rank = position + 1;
                        dense += 1;
                    }
                    values[index] = match upper.as_str() {
                        "ROW_NUMBER" => SqlValue::BigInt(i64::try_from(position + 1).unwrap_or(0)),
                        "RANK" => SqlValue::BigInt(i64::try_from(rank).unwrap_or(0)),
                        "DENSE_RANK" => SqlValue::BigInt(i64::try_from(dense).unwrap_or(0)),
                        _ => {
                            if tiles == 0 {
                                SqlValue::BigInt(0)
                            } else {
                                let bucket = position
                                    .saturating_mul(tiles)
                                    .checked_div(sorted.len())
                                    .unwrap_or(0);
                                SqlValue::BigInt(i64::try_from(bucket + 1).unwrap_or(0))
                            }
                        }
                    };
                }
                Ok(())
            }
            "LEAD" | "LAG" => {
                for (position, &index) in sorted.iter().enumerate() {
                    let frame = logical_frame(source, groups, index);
                    let row_ctx = ctx.with_frame(frame);
                    let offset = args
                        .get(1)
                        .map(|argument| self.eval(&row_ctx, argument))
                        .transpose()?
                        .and_then(|value| int_of(&value))
                        .unwrap_or(1);
                    let offset = usize::try_from(offset).unwrap_or(0);
                    if upper == "LAG" && offset > position {
                        let default = args
                            .get(2)
                            .map(|argument| self.eval(&row_ctx, argument))
                            .transpose()?;
                        values[index] = default.unwrap_or(SqlValue::Null);
                        continue;
                    }
                    let target = if upper == "LEAD" {
                        position.saturating_add(offset)
                    } else {
                        position.saturating_sub(offset)
                    };
                    if target >= sorted.len() {
                        let default = args
                            .get(2)
                            .map(|argument| self.eval(&row_ctx, argument))
                            .transpose()?;
                        values[index] = default.unwrap_or(SqlValue::Null);
                        continue;
                    }
                    let frame = logical_frame(source, groups, sorted[target]);
                    let row_ctx = ctx.with_frame(frame);
                    values[index] = self.eval(&row_ctx, arg(args, 0)?)?;
                }
                Ok(())
            }
            "FIRST_VALUE" | "LAST_VALUE" => {
                let peers = self.compute_peer_bounds(ctx, source, groups, spec, sorted)?;
                let range_keys = self.compute_range_keys(ctx, source, groups, spec, sorted)?;
                for (position, &index) in sorted.iter().enumerate() {
                    let slice = self.window_frame_slice(
                        ctx,
                        source,
                        groups,
                        spec,
                        sorted,
                        &peers,
                        range_keys.as_deref(),
                        position,
                        index,
                    )?;
                    let chosen = if upper == "FIRST_VALUE" {
                        slice.first().copied()
                    } else {
                        slice.last().copied()
                    };
                    values[index] = match chosen {
                        Some(source_row) => {
                            let frame = logical_frame(source, groups, source_row);
                            let row_ctx = ctx.with_frame(frame);
                            self.eval(&row_ctx, arg(args, 0)?)?
                        }
                        None => SqlValue::Null,
                    };
                }
                Ok(())
            }
            _ => {
                let peers = self.compute_peer_bounds(ctx, source, groups, spec, sorted)?;
                let range_keys = self.compute_range_keys(ctx, source, groups, spec, sorted)?;
                for (position, &index) in sorted.iter().enumerate() {
                    let slice = self.window_frame_slice(
                        ctx,
                        source,
                        groups,
                        spec,
                        sorted,
                        &peers,
                        range_keys.as_deref(),
                        position,
                        index,
                    )?;
                    let rows: Vec<usize> = slice.iter().map(|&row| physical(row)).collect();
                    values[index] = self.eval_aggregate_rows(ctx, name, args, distinct, &rows)?;
                }
                Ok(())
            }
        }
    }

    /// Precomputes `(peer_start, peer_end)` inclusive indices for every position
    /// in `sorted`. Rows with equal `ORDER BY` keys share the same peer group.
    fn compute_peer_bounds(
        &self,
        ctx: &Ctx<'_>,
        source: &Relation,
        groups: Option<&[Group]>,
        spec: &WindowSpec,
        sorted: &[usize],
    ) -> Result<Vec<(usize, usize)>, EngineError> {
        let len = sorted.len();
        if len == 0 {
            return Ok(Vec::new());
        }
        if spec.order_by.is_empty() {
            return Ok(vec![(0, len - 1); len]);
        }
        let mut bounds = vec![(0_usize, 0_usize); len];
        let mut start = 0_usize;
        while start < len {
            let mut end = start;
            while end + 1 < len
                && self.window_keys_equal(
                    ctx,
                    source,
                    groups,
                    spec,
                    sorted[start],
                    sorted[end + 1],
                )?
            {
                end += 1;
            }
            for slot in &mut bounds[start..=end] {
                *slot = (start, end);
            }
            start = end + 1;
        }
        Ok(bounds)
    }

    /// Evaluates the single `ORDER BY` key when a `RANGE` frame uses numeric
    /// `<n> PRECEDING` / `<n> FOLLOWING` bounds.
    fn compute_range_keys(
        &self,
        ctx: &Ctx<'_>,
        source: &Relation,
        groups: Option<&[Group]>,
        spec: &WindowSpec,
        sorted: &[usize],
    ) -> Result<Option<Vec<SqlValue>>, EngineError> {
        let Some(frame) = &spec.frame else {
            return Ok(None);
        };
        if frame.units != WindowFrameUnits::Range {
            return Ok(None);
        }
        let has_offset = matches!(
            frame.start_bound,
            WindowFrameBound::Preceding(_) | WindowFrameBound::Following(_)
        ) || matches!(
            frame.end_bound,
            WindowFrameBound::Preceding(_) | WindowFrameBound::Following(_)
        );
        if !has_offset {
            return Ok(None);
        }
        if spec.order_by.len() != 1 {
            return Err(EngineError::new(
                10751,
                15,
                1,
                "The ORDER BY in window frame with RANGE offset must contain exactly one expression.",
                1,
            ));
        }
        let mut keys = Vec::with_capacity(sorted.len());
        for &index in sorted {
            let frame_ctx = logical_frame(source, groups, index);
            let row_ctx = ctx.with_frame(frame_ctx);
            keys.push(self.eval(&row_ctx, &spec.order_by[0].expr)?);
        }
        Ok(Some(keys))
    }

    #[allow(clippy::too_many_arguments)]
    fn window_frame_slice<'s>(
        &self,
        ctx: &Ctx<'_>,
        source: &Relation,
        groups: Option<&[Group]>,
        spec: &WindowSpec,
        sorted: &'s [usize],
        peers: &[(usize, usize)],
        range_keys: Option<&[SqlValue]>,
        position: usize,
        index: usize,
    ) -> Result<&'s [usize], EngineError> {
        let len = sorted.len();
        if len == 0 {
            return Ok(&[]);
        }
        let default_frame = if spec.order_by.is_empty() {
            WindowFrame {
                units: WindowFrameUnits::Rows,
                start_bound: WindowFrameBound::UnboundedPreceding,
                end_bound: WindowFrameBound::UnboundedFollowing,
            }
        } else {
            WindowFrame {
                units: WindowFrameUnits::Range,
                start_bound: WindowFrameBound::UnboundedPreceding,
                end_bound: WindowFrameBound::CurrentRow,
            }
        };
        let frame = spec.frame.as_ref().unwrap_or(&default_frame);

        match frame.units {
            WindowFrameUnits::Rows => {
                let row_frame = logical_frame(source, groups, index);
                let row_ctx = ctx.with_frame(row_frame);
                let pos = isize::try_from(position).unwrap_or(0);
                let last = isize::try_from(len - 1).unwrap_or(0);
                let start = match &frame.start_bound {
                    WindowFrameBound::UnboundedPreceding => 0,
                    WindowFrameBound::CurrentRow => pos,
                    WindowFrameBound::UnboundedFollowing => last,
                    WindowFrameBound::Preceding(expr) => {
                        pos - self.eval_frame_row_offset(&row_ctx, expr)?
                    }
                    WindowFrameBound::Following(expr) => {
                        pos + self.eval_frame_row_offset(&row_ctx, expr)?
                    }
                };
                let end = match &frame.end_bound {
                    WindowFrameBound::UnboundedPreceding => 0,
                    WindowFrameBound::CurrentRow => pos,
                    WindowFrameBound::UnboundedFollowing => last,
                    WindowFrameBound::Preceding(expr) => {
                        pos - self.eval_frame_row_offset(&row_ctx, expr)?
                    }
                    WindowFrameBound::Following(expr) => {
                        pos + self.eval_frame_row_offset(&row_ctx, expr)?
                    }
                };
                if start > end || end < 0 || start > last {
                    return Ok(&[]);
                }
                let lo = usize::try_from(start.max(0)).unwrap_or(0);
                let hi = usize::try_from(end.min(last)).unwrap_or(len - 1);
                Ok(&sorted[lo..=hi])
            }
            WindowFrameUnits::Range => {
                let (peer_start, peer_end) = peers[position];
                let asc = spec
                    .order_by
                    .first()
                    .and_then(|order| order.asc)
                    .unwrap_or(true);
                let row_frame = logical_frame(source, groups, index);
                let row_ctx = ctx.with_frame(row_frame);

                let lo = match &frame.start_bound {
                    WindowFrameBound::UnboundedPreceding => 0,
                    WindowFrameBound::CurrentRow => peer_start,
                    WindowFrameBound::UnboundedFollowing => len - 1,
                    WindowFrameBound::Preceding(expr) => {
                        let offset = self.eval_frame_range_offset(&row_ctx, expr)?;
                        range_start_index(range_keys, position, peer_start, offset, true, asc)
                    }
                    WindowFrameBound::Following(expr) => {
                        let offset = self.eval_frame_range_offset(&row_ctx, expr)?;
                        range_start_index(range_keys, position, peer_start, offset, false, asc)
                    }
                };
                let hi_opt = match &frame.end_bound {
                    WindowFrameBound::UnboundedPreceding => Some(0),
                    WindowFrameBound::CurrentRow => Some(peer_end),
                    WindowFrameBound::UnboundedFollowing => Some(len - 1),
                    WindowFrameBound::Preceding(expr) => {
                        let offset = self.eval_frame_range_offset(&row_ctx, expr)?;
                        range_end_index(range_keys, position, peer_end, offset, true, asc)
                    }
                    WindowFrameBound::Following(expr) => {
                        let offset = self.eval_frame_range_offset(&row_ctx, expr)?;
                        range_end_index(range_keys, position, peer_end, offset, false, asc)
                    }
                };
                let Some(hi) = hi_opt else {
                    return Ok(&[]);
                };
                if lo > hi || lo >= len {
                    return Ok(&[]);
                }
                Ok(&sorted[lo..=hi.min(len - 1)])
            }
        }
    }

    fn eval_frame_row_offset(&self, ctx: &Ctx<'_>, expr: &Expr) -> Result<isize, EngineError> {
        let value = self.eval(ctx, expr)?;
        let Some(n) = int_of(&value) else {
            return Err(EngineError::new(
                10759,
                15,
                1,
                "The number of rows provided for a window frame must be a positive integer.",
                1,
            ));
        };
        if n < 0 {
            return Err(EngineError::new(
                10759,
                15,
                1,
                "The number of rows provided for a window frame must be a positive integer.",
                1,
            ));
        }
        Ok(isize::try_from(n).unwrap_or(isize::MAX))
    }

    fn eval_frame_range_offset(&self, ctx: &Ctx<'_>, expr: &Expr) -> Result<Decimal, EngineError> {
        let value = self.eval(ctx, expr)?;
        let Some(d) = numeric_to_decimal(&value) else {
            return Err(EngineError::new(
                10759,
                15,
                1,
                "The offset provided for a window frame must be a non-negative number.",
                1,
            ));
        };
        if d.is_sign_negative() {
            return Err(EngineError::new(
                10759,
                15,
                1,
                "The offset provided for a window frame must be a non-negative number.",
                1,
            ));
        }
        Ok(d)
    }

    fn window_keys_equal(
        &self,
        ctx: &Ctx<'_>,
        source: &Relation,
        groups: Option<&[Group]>,
        spec: &WindowSpec,
        left: usize,
        right: usize,
    ) -> Result<bool, EngineError> {
        for order in &spec.order_by {
            let frame = logical_frame(source, groups, left);
            let left_ctx = ctx.with_frame(frame);
            let left_value = self.eval(&left_ctx, &order.expr)?;
            let frame = logical_frame(source, groups, right);
            let right_ctx = ctx.with_frame(frame);
            let right_value = self.eval(&right_ctx, &order.expr)?;
            if sort_cmp(
                &left_value,
                &right_value,
                order.asc.unwrap_or(true),
                order.nulls_first,
                collation_of(&order.expr).unwrap_or_default(),
            ) != Ordering::Equal
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    // -----------------------------------------------------------------------
    // Expression evaluation
    // -----------------------------------------------------------------------

    fn eval(&self, ctx: &Ctx<'_>, expr: &Expr) -> Result<SqlValue, EngineError> {
        match expr {
            Expr::Literal(value) => Ok(value.clone()),
            Expr::Identity { seed, increment } => {
                let ordinal = ctx.frames.last().map_or(0, |frame| frame.ordinal);
                let value = seed
                    .saturating_add(increment.saturating_mul(i64::try_from(ordinal).unwrap_or(0)));
                Ok(SqlValue::Int(i32::try_from(value).unwrap_or(i32::MAX)))
            }
            Expr::Variable(name) => ctx
                .variables
                .as_deref()
                .and_then(|variables| variables.get(&normalize(name)).cloned())
                .or_else(|| ctx.session.variable(name).cloned())
                .ok_or_else(|| {
                    EngineError::new(
                        137,
                        15,
                        2,
                        format!("Must declare the scalar variable \"@{name}\"."),
                        1,
                    )
                }),
            Expr::Global(name) => self.eval_global(ctx, name),
            Expr::Identifier(name) => self.lookup_column(ctx, None, name),
            Expr::CompoundIdentifier(parts) if parts.len() == 2 => {
                self.lookup_column(ctx, Some(&parts[0]), &parts[1])
            }
            Expr::CompoundIdentifier(parts) => {
                if parts.is_empty() {
                    return Err(column_not_found(""));
                }
                let name = parts.last().expect("non-empty").clone();
                let qualifier = parts[..parts.len() - 1].join(".");
                self.lookup_column(ctx, Some(&qualifier), &name)
            }
            Expr::Star | Expr::QualifiedWildcard(_) => Err(EngineError::syntax_near("*", 1)),
            Expr::Unary { op, expr } => {
                let value = self.eval(ctx, expr)?;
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
                let collation = binary_collation(left, right);
                let left_value = self.eval(ctx, left)?;
                // `AND`/`OR` stop at a deciding left side, so a conjunct that
                // guards another (`x BETWEEN … AND CAST(x - … AS int) …`)
                // keeps the right side from failing on rows it excludes.
                match (op, left_value.as_sql_bool()) {
                    (BinaryOp::And, Some(false)) => return Ok(SqlValue::Bit(false)),
                    (BinaryOp::Or, Some(true)) => return Ok(SqlValue::Bit(true)),
                    _ => {}
                }
                let right_value = self.eval(ctx, right)?;
                if is_arithmetic(*op) && !is_stringy(&left_value) && !is_stringy(&right_value) {
                    let result = arithmetic_exact(*op, left_value, right_value)?;
                    if !matches!(result, SqlValue::Decimal(_)) {
                        return Ok(result);
                    }
                    return Ok(
                        match self
                            .numeric_shape(ctx, left)
                            .zip(self.numeric_shape(ctx, right))
                        {
                            Some((left, right)) => {
                                fit_decimal(result, *op, result_shape(*op, left, right))
                            }
                            None => result,
                        },
                    );
                }
                eval_binary_with(*op, left_value, right_value, collation)
            }
            Expr::Function {
                name,
                args,
                distinct,
                over,
                within_group,
            } => match over {
                Some(_) => self.eval_window(ctx, expr),
                None => {
                    if is_aggregate(name) {
                        return self.eval_aggregate(ctx, name, args, *distinct, within_group);
                    }
                    self.eval_function(ctx, name, args)
                }
            },
            Expr::Cast { expr, data_type } => {
                let value = self.eval(ctx, expr)?;
                coerce(value, *data_type).map(|value| truncate_cast(value, *data_type))
            }
            Expr::TryCast { expr, data_type } => {
                let value = self.eval(ctx, expr)?;
                if is_temporal(*data_type) && !datetime_literal_matches_session(ctx, &value) {
                    return Ok(SqlValue::Null);
                }
                Ok(coerce(value, *data_type)
                    .map(|value| truncate_cast(value, *data_type))
                    .unwrap_or(SqlValue::Null))
            }
            Expr::Convert {
                expr,
                data_type,
                style,
            } => {
                let value = self.eval(ctx, expr)?;
                convert(value, *data_type, *style)
            }
            Expr::GeographyPoint { lat, lon, srid } => {
                let lat = self.eval(ctx, lat)?;
                let lon = self.eval(ctx, lon)?;
                let srid = self.eval(ctx, srid)?;
                geography_point(lat, lon, srid)
            }
            Expr::NextValueFor(name) => {
                // A sequence advances outside the transaction, so a function
                // that calls it is not the read-only body SQL Server compiles.
                if ctx.session.function_depth > 0 {
                    return Err(EngineError::invalid_function_operator("NEXT VALUE FOR", 1));
                }
                let sequence = self
                    .database
                    .sequence(name)
                    .ok_or_else(|| EngineError::invalid_object(name, 1))?;
                sequence.next_value(1)
            }
            Expr::MethodCall {
                receiver,
                name,
                args,
            } => {
                let receiver = self.eval(ctx, receiver)?;
                let args = args
                    .iter()
                    .map(|argument| self.eval(ctx, argument))
                    .collect::<Result<Vec<_>, _>>()?;
                eval_method(receiver, name, args)
            }
            Expr::Collate { expr, .. } => self.eval(ctx, expr),
            Expr::XmlValue {
                expr,
                path,
                data_type,
            } => {
                let value = self.eval(ctx, expr)?;
                crate::xml::value(&value, path, *data_type)
            }
            Expr::IsNull { expr, negated } => {
                let value = self.eval(ctx, expr)?;
                Ok(SqlValue::Bit(value.is_null() != *negated))
            }
            Expr::Between {
                expr,
                negated,
                low,
                high,
            } => {
                let value = self.eval(ctx, expr)?;
                let low = self.eval(ctx, low)?;
                let high = self.eval(ctx, high)?;
                let collation = collation_of(expr).unwrap_or_default();
                let matches = between_with(&value, &low, &high, collation);
                Ok(match matches {
                    None => SqlValue::Null,
                    Some(flag) => SqlValue::Bit(flag != *negated),
                })
            }
            Expr::InList {
                expr,
                list,
                negated,
            } => {
                let value = self.eval(ctx, expr)?;
                let collation = collation_of(expr).unwrap_or_default();
                if list.len() >= 16 && collation == Collation::DEFAULT {
                    let key = list.as_ptr() as usize;
                    let cached = {
                        let mut cache = self.in_lists.borrow_mut();
                        if let std::collections::hash_map::Entry::Vacant(entry) = cache.entry(key) {
                            let built = if list
                                .iter()
                                .all(|e| matches!(e, Expr::Literal(_) | Expr::Variable(_)))
                            {
                                let mut keys = HashSet::with_capacity(list.len());
                                let mut has_null = false;
                                let mut all_hashable = true;
                                for item in list {
                                    let val = self.eval(ctx, item)?;
                                    if val.is_null() {
                                        has_null = true;
                                    } else if let Some(k) = join_key_value(&val) {
                                        keys.insert(k);
                                    } else {
                                        all_hashable = false;
                                        break;
                                    }
                                }
                                all_hashable.then_some(CachedInSet { keys, has_null })
                            } else {
                                None
                            };
                            entry.insert(built);
                        }
                        cache.get(&key).and_then(|v| v.as_ref()).map(|set| {
                            if value.is_null() {
                                (false, true)
                            } else if let Some(k) = join_key_value(&value) {
                                (set.keys.contains(&k), set.has_null)
                            } else {
                                (false, set.has_null)
                            }
                        })
                    };
                    if let Some((found, unknown)) = cached {
                        return Ok(if found {
                            SqlValue::Bit(!*negated)
                        } else if unknown {
                            SqlValue::Null
                        } else {
                            SqlValue::Bit(*negated)
                        });
                    }
                }
                let mut unknown = value.is_null();
                let mut found = false;
                for item in list {
                    let item = self.eval(ctx, item)?;
                    match (value.is_null(), item.is_null()) {
                        (true, _) | (_, true) => unknown = true,
                        _ => {
                            if compare_values_with(&value, &item, collation)
                                == Some(Ordering::Equal)
                            {
                                found = true;
                                break;
                            }
                        }
                    }
                }
                Ok(if found {
                    SqlValue::Bit(!*negated)
                } else if unknown {
                    SqlValue::Null
                } else {
                    SqlValue::Bit(*negated)
                })
            }
            Expr::InSubquery {
                expr,
                subquery,
                negated,
            } => {
                let value = self.eval(ctx, expr)?;
                let relation = self.subquery(ctx, subquery)?;
                if relation.rows.len() >= 16 {
                    let rkey = Rc::as_ptr(&relation) as usize;
                    let probed = {
                        let mut cache = self.in_subqueries.borrow_mut();
                        let entry = cache.entry(rkey).or_insert_with(|| {
                            let mut keys = HashSet::with_capacity(relation.rows.len());
                            let mut has_null = false;
                            for row in &relation.rows {
                                let Some(item) = row.first() else { continue };
                                if item.is_null() {
                                    has_null = true;
                                } else if let Some(k) = join_key_value(item) {
                                    keys.insert(k);
                                }
                            }
                            CachedInSet { keys, has_null }
                        });
                        if value.is_null() {
                            Some((false, true))
                        } else {
                            join_key_value(&value)
                                .map(|k| (entry.keys.contains(&k), entry.has_null))
                        }
                    };
                    if let Some((found, unknown)) = probed {
                        return Ok(if found {
                            SqlValue::Bit(!*negated)
                        } else if unknown {
                            SqlValue::Null
                        } else {
                            SqlValue::Bit(*negated)
                        });
                    }
                }
                let mut unknown = value.is_null();
                let mut found = false;
                for row in &relation.rows {
                    let Some(item) = row.first() else {
                        continue;
                    };
                    match (value.is_null(), item.is_null()) {
                        (true, _) | (_, true) => unknown = true,
                        _ => {
                            if compare_values(&value, item) == Some(Ordering::Equal) {
                                found = true;
                                break;
                            }
                        }
                    }
                }
                Ok(if found {
                    SqlValue::Bit(!*negated)
                } else if unknown {
                    SqlValue::Null
                } else {
                    SqlValue::Bit(*negated)
                })
            }
            Expr::Like {
                expr,
                pattern,
                negated,
            } => {
                let value = self.eval(ctx, expr)?;
                let pattern = self.eval(ctx, pattern)?;
                if value.is_null() || pattern.is_null() {
                    return Ok(SqlValue::Null);
                }
                let collation = collation_of(expr).unwrap_or_default();
                let matches = like_matches(
                    &value.to_display_string(),
                    &pattern.to_display_string(),
                    collation,
                );
                Ok(SqlValue::Bit(matches != *negated))
            }
            Expr::Case {
                operand,
                conditions,
                else_result,
            } => {
                let operand = match operand {
                    Some(operand) => Some(self.eval(ctx, operand)?),
                    None => None,
                };
                for (condition, result) in conditions {
                    let matched = match &operand {
                        Some(operand) => {
                            let condition = self.eval(ctx, condition)?;
                            compare_values(operand, &condition) == Some(Ordering::Equal)
                        }
                        None => self.eval(ctx, condition)?.as_sql_bool() == Some(true),
                    };
                    if matched {
                        return self.eval(ctx, result);
                    }
                }
                match else_result {
                    Some(result) => self.eval(ctx, result),
                    None => Ok(SqlValue::Null),
                }
            }
            Expr::Subquery(query) => {
                let relation = self.subquery(ctx, query)?;
                if relation.rows.len() > 1 {
                    return Err(EngineError::new(
                        512,
                        16,
                        1,
                        "Subquery returned more than 1 value. This is not permitted when the subquery follows =, !=, <, <= , >, >= or when the subquery is used as an expression.",
                        1,
                    ));
                }
                Ok(relation
                    .rows
                    .first()
                    .and_then(|row| row.first())
                    .cloned()
                    .unwrap_or(SqlValue::Null))
            }
            Expr::Exists { subquery, negated } => {
                if let Some(found) = self.semi_join_exists(ctx, subquery)? {
                    return Ok(SqlValue::Bit(found != *negated));
                }
                if let Some(found) = self.fast_single_table_exists(ctx, subquery)? {
                    return Ok(SqlValue::Bit(found != *negated));
                }
                let relation = self.subquery(ctx, subquery)?;
                Ok(SqlValue::Bit(!relation.rows.is_empty() != *negated))
            }
        }
    }

    /// A subquery's rows. One that runs without any outer row (it names no
    /// outer column) gives the same rows for every outer row, so it runs once
    /// per statement; a correlated one runs each time.
    fn subquery(&self, ctx: &Ctx<'_>, query: &Query) -> Result<Rc<Relation>, EngineError> {
        if ctx.frames.is_empty() {
            return self.execute_query(ctx, query).map(Rc::new);
        }
        let key = std::ptr::from_ref(query) as usize;
        let cached = self
            .subqueries
            .borrow()
            .get(&key)
            .filter(|(stored, _)| stored == query)
            .map(|(_, result)| result.clone());
        match cached {
            Some(Some(relation)) => return Ok(relation),
            Some(None) => {
                let started = std::time::Instant::now();
                let result = self.execute_query(ctx, query).map(Rc::new);
                crate::executor::profile::record_operator(
                    || format!("correlated subquery {}", query_label(query)),
                    started.elapsed(),
                );
                return result;
            }
            None => {}
        }
        let mut detached = ctx.clone();
        detached.frames.clear();
        detached.windows = None;
        detached.filters = None;
        match self.execute_query(&detached, query) {
            Ok(relation) => {
                let relation = Rc::new(relation);
                self.subqueries
                    .borrow_mut()
                    .insert(key, (query.clone(), Some(Rc::clone(&relation))));
                Ok(relation)
            }
            Err(error) if error.is_lock_wait() => Err(error),
            Err(_) => {
                self.subqueries
                    .borrow_mut()
                    .insert(key, (query.clone(), None));
                self.execute_query(ctx, query).map(Rc::new)
            }
        }
    }

    /// `EXISTS` over a subquery whose only links to the outer row are
    /// equalities `inner = outer.column`: the inner rows run once, without
    /// those equalities, into a set of key tuples each outer row probes.
    /// `None` when the subquery has another shape, or when an outer value is
    /// of another kind than the keys and needs SQL Server's conversion; the
    /// caller then runs the subquery per row.
    fn semi_join_exists(&self, ctx: &Ctx<'_>, query: &Query) -> Result<Option<bool>, EngineError> {
        if ctx.frames.is_empty() {
            return Ok(None);
        }
        let key = std::ptr::from_ref(query) as usize;
        let cached = self
            .semi_joins
            .borrow()
            .get(&key)
            .filter(|(stored, _)| stored == query)
            .map(|(_, plan)| plan.clone());
        let plan = match cached {
            Some(plan) => plan,
            None => {
                let plan = match self.plan_semi_join(ctx, query) {
                    Ok(plan) => plan.map(Rc::new),
                    Err(error) if error.is_lock_wait() => return Err(error),
                    Err(_) => None,
                };
                self.semi_joins
                    .borrow_mut()
                    .insert(key, (query.clone(), plan.clone()));
                plan
            }
        };
        let Some(plan) = plan else {
            return Ok(None);
        };
        let mut probe = Vec::with_capacity(plan.outer.len());
        for (expr, kind) in plan.outer.iter().zip(&plan.kinds) {
            let value = self.eval(ctx, expr)?;
            // `= NULL` matches nothing.
            let Some(key) = join_key_value(&value) else {
                return Ok(Some(false));
            };
            if kind.is_some_and(|kind| !key.starts_with(kind)) {
                return Ok(None);
            }
            probe.push(key);
        }
        Ok(Some(plan.keys.contains(&probe)))
    }

    /// Zero-copy fast path for `EXISTS (SELECT ... FROM single_table WHERE ...)`
    /// that projects only the columns referenced by `WHERE` and returns as soon
    /// as the first matching row is found.
    fn fast_single_table_exists(
        &self,
        ctx: &Ctx<'_>,
        query: &Query,
    ) -> Result<Option<bool>, EngineError> {
        let SetExpr::Select(select) = &query.body else {
            return Ok(None);
        };
        if !query.with.is_empty()
            || query.offset.is_some()
            || query.fetch.is_some()
            || query.for_xml.is_some()
            || query.for_json.is_some()
            || select.top.is_some()
            || select.into.is_some()
            || !select.group_by.is_empty()
            || select.having.is_some()
            || select.from.len() != 1
            || !select.from[0].joins.is_empty()
            || select.projection.iter().any(|item| {
                let mut wins = Vec::new();
                collect_window_exprs(&item.expr, &mut wins);
                contains_aggregate(&item.expr) || !wins.is_empty()
            })
        {
            return Ok(None);
        }
        let Some(selection) = &select.selection else {
            return Ok(None);
        };
        let TableFactor::Table { name, alias, hints } = &select.from[0].relation else {
            return Ok(None);
        };
        if ctx.ctes.iter().any(|(n, _)| n.eq_ignore_ascii_case(name))
            || ctx.session.trigger_table(name).is_some()
        {
            return Ok(None);
        }
        let qualifier = alias
            .as_deref()
            .unwrap_or_else(|| name.rsplit_once('.').map_or(name.as_str(), |(_, o)| o));
        let table: &crate::catalog::Table = if crate::executor::is_table_variable(name) {
            let Some(t) = ctx.session.table_variable(name) else {
                return Ok(None);
            };
            t
        } else if let Some(t) = ctx.session.temp_table(name) {
            t
        } else if let Some(t) = self.database.table(name) {
            self.check_read_locks(ctx, qualifier, t, hints, None)?;
            t
        } else {
            return Ok(None);
        };
        if table.rows.len() < 16 {
            return Ok(None);
        }

        // If an equality seek applies, use it directly (fall back when empty so
        // constant-folding errors in residual WHERE predicates still surface).
        let scan_ctx = ctx.with_filters(Some(selection), &select.from);
        if let Some(rows) = self.seek(&scan_ctx, qualifier, table) {
            if rows.is_empty() {
                return Ok(None);
            }
            let rel = Relation::from_schema(alias.as_deref(), name, &table.columns, rows);
            for row_idx in 0..rel.rows.len() {
                let frame = Frame {
                    relation: &rel,
                    row: row_idx,
                    ordinal: row_idx,
                    group: None,
                };
                let row_ctx = ctx.with_frame(frame);
                if self.eval(&row_ctx, selection)?.as_sql_bool() == Some(true) {
                    return Ok(Some(true));
                }
            }
            return Ok(Some(false));
        }

        // Only project the columns referenced in `selection` into a reusable
        // 1-row buffer so scanning a wide table (e.g. 40 columns) never clones
        // the whole table. Bail out if `selection` contains a nested subquery
        // (whose correlated column references are not walked by
        // `collect_column_names`).
        if contains_subquery(selection) {
            return Ok(None);
        }
        let mut needed_vec = Vec::new();
        collect_column_names(selection, &mut needed_vec);
        let needed_names: HashSet<String> = needed_vec
            .into_iter()
            .map(|s| s.rsplit('.').next().unwrap_or(&s).to_ascii_lowercase())
            .collect();
        let mut col_indices = Vec::new();
        let mut fields = Vec::new();
        for (idx, col) in table.columns.iter().enumerate() {
            if needed_names.contains(&col.name.to_ascii_lowercase()) {
                col_indices.push(idx);
                fields.push(Field {
                    name: col.name.clone(),
                    qualifier: Some(qualifier.to_owned()),
                    data_type: col.data_type,
                });
            }
        }
        let mut rel = Relation {
            names: NameIndex::default(),
            fields,
            rows: vec![vec![SqlValue::Null; col_indices.len()]],
        };
        for (ordinal, src_row) in table.rows.iter().enumerate() {
            let dst = &mut rel.rows[0];
            for (dst_idx, &src_idx) in col_indices.iter().enumerate() {
                dst[dst_idx] = src_row[src_idx].clone();
            }
            let frame = Frame {
                relation: &rel,
                row: 0,
                ordinal,
                group: None,
            };
            let row_ctx = ctx.with_frame(frame);
            if self.eval(&row_ctx, selection)?.as_sql_bool() == Some(true) {
                return Ok(Some(true));
            }
        }
        Ok(Some(false))
    }

    fn plan_semi_join(
        &self,
        ctx: &Ctx<'_>,
        query: &Query,
    ) -> Result<Option<SemiJoin>, EngineError> {
        let SetExpr::Select(select) = &query.body else {
            return Ok(None);
        };
        if !query.with.is_empty()
            || query.offset.is_some()
            || query.fetch.is_some()
            || query.for_xml.is_some()
            || query.for_json.is_some()
            || select.top.is_some()
            || select.into.is_some()
            || !select.group_by.is_empty()
            || select.having.is_some()
            || select
                .projection
                .iter()
                .any(|item| contains_aggregate(&item.expr))
        {
            return Ok(None);
        }
        let Some(selection) = &select.selection else {
            return Ok(None);
        };
        let mut names = Vec::new();
        for item in &select.from {
            collect_from_names(item, &mut names);
        }
        if names.is_empty() {
            return Ok(None);
        }
        let mut conjuncts = Vec::new();
        collect_conjuncts(selection, &mut conjuncts);
        let mut inner = Vec::new();
        let mut outer = Vec::new();
        let mut rest: Option<Expr> = None;
        for conjunct in conjuncts {
            if let Expr::Binary {
                op: BinaryOp::Equal,
                left,
                right,
            } = conjunct
                && !contains_collate(conjunct)
            {
                let pair = match (
                    references_outer(left, &names),
                    references_inner(left, &names),
                    references_outer(right, &names),
                    references_inner(right, &names),
                ) {
                    (false, _, true, false) => Some((left, right)),
                    (true, false, false, _) => Some((right, left)),
                    _ => None,
                };
                if let Some((inner_side, outer_side)) = pair {
                    inner.push(crate::ir::SelectItem {
                        expr: inner_side.as_ref().clone(),
                        alias: None,
                    });
                    outer.push(outer_side.as_ref().clone());
                    continue;
                }
            }
            rest = Some(match rest {
                None => conjunct.clone(),
                Some(previous) => Expr::Binary {
                    op: BinaryOp::And,
                    left: Box::new(previous),
                    right: Box::new(conjunct.clone()),
                },
            });
        }
        if outer.is_empty() {
            return Ok(None);
        }
        let mut uncorrelated = select.as_ref().clone();
        uncorrelated.distinct = false;
        uncorrelated.projection = inner;
        uncorrelated.selection = rest;
        let uncorrelated = Query {
            body: SetExpr::Select(Box::new(uncorrelated)),
            order_by: Vec::new(),
            ..query.clone()
        };
        // Run with no outer row: an inner side or a remaining condition that
        // reads one fails here and leaves the subquery to the per-row path.
        let mut detached = ctx.clone();
        detached.frames.clear();
        detached.windows = None;
        detached.filters = None;
        let relation = self.execute_query(&detached, &uncorrelated)?;
        let mut kinds: Vec<Option<char>> = vec![None; outer.len()];
        let mut keys = HashSet::new();
        'rows: for row in &relation.rows {
            let mut tuple = Vec::with_capacity(row.len());
            for value in row {
                let Some(key) = join_key_value(value) else {
                    continue 'rows;
                };
                tuple.push(key);
            }
            for (kind, key) in kinds.iter_mut().zip(&tuple) {
                let first = key.chars().next();
                match kind {
                    None => *kind = first,
                    Some(existing) if Some(*existing) != first => return Ok(None),
                    Some(_) => {}
                }
            }
            keys.insert(tuple);
        }
        Ok(Some(SemiJoin { outer, kinds, keys }))
    }

    fn eval_window(&self, ctx: &Ctx<'_>, expr: &Expr) -> Result<SqlValue, EngineError> {
        let Some(windows) = &ctx.windows else {
            return Err(EngineError::new(
                4108,
                15,
                1,
                "Windowed functions can only appear in the SELECT or ORDER BY clauses.",
                1,
            ));
        };
        windows
            .iter()
            .find_map(|(candidate, values)| (candidate == expr).then_some(values))
            .and_then(|values| {
                ctx.frames
                    .last()
                    .and_then(|frame| values.get(frame.ordinal))
            })
            .cloned()
            .ok_or_else(|| {
                EngineError::new(
                    4108,
                    15,
                    1,
                    "Windowed functions can only appear in the SELECT or ORDER BY clauses.",
                    1,
                )
            })
    }

    fn lookup_column(
        &self,
        ctx: &Ctx<'_>,
        qualifier: Option<&str>,
        name: &str,
    ) -> Result<SqlValue, EngineError> {
        for frame in ctx.frames.iter().rev() {
            if let Some(index) = frame.relation.field_index(qualifier, name)? {
                if frame.row == NO_ROW {
                    return Ok(SqlValue::Null);
                }
                return Ok(frame.relation.rows[frame.row][index].clone());
            }
        }
        Err(column_not_found(&match qualifier {
            Some(qualifier) => format!("{qualifier}.{name}"),
            None => name.to_owned(),
        }))
    }

    fn lookup_type(
        &self,
        ctx: &Ctx<'_>,
        qualifier: Option<&str>,
        name: &str,
    ) -> Result<SqlType, EngineError> {
        for frame in ctx.frames.iter().rev() {
            if let Some(index) = frame.relation.field_index(qualifier, name)? {
                return Ok(frame.relation.fields[index].data_type);
            }
        }
        Err(column_not_found(name))
    }

    fn eval_global(&self, ctx: &Ctx<'_>, name: &str) -> Result<SqlValue, EngineError> {
        let upper = name.to_uppercase();
        Ok(match upper.as_str() {
            "VERSION" => SqlValue::String(crate::executor::version_string()),
            "SERVERNAME" => SqlValue::String("noelle".to_owned()),
            "TRANCOUNT" => SqlValue::Int(i32::try_from(ctx.session.transaction_count).unwrap_or(0)),
            "ROWCOUNT" => SqlValue::BigInt(i64::try_from(ctx.session.row_count).unwrap_or(0)),
            "IDENTITY" => SqlValue::Decimal(Decimal::from(ctx.session.last_identity)),
            "FETCH_STATUS" => SqlValue::Int(ctx.session.fetch_status),
            "DATEFIRST" => SqlValue::Int(7),
            "SPID" => SqlValue::Int(i32::try_from(ctx.session.id).unwrap_or(i32::MAX)),
            "LOCK_TIMEOUT" => SqlValue::Int(ctx.session.lock_timeout_ms()),
            "ERROR" => SqlValue::Int(0),
            _ => return Err(EngineError::unsupported(format!("global @@{name}"), 1)),
        })
    }

    fn eval_function(
        &self,
        ctx: &Ctx<'_>,
        name: &str,
        args: &[Expr],
    ) -> Result<SqlValue, EngineError> {
        // Dispatch scalar UDFs before entering the large built-in match so
        // deep recursive UDF calls (up to 32 levels) keep a small stack frame
        // even in unoptimized debug builds.
        if let Some(routine) = self.database.routine(name)
            && routine.kind == crate::catalog::RoutineKind::ScalarFunction
        {
            return self.call_scalar_function(ctx, routine, args);
        }
        self.eval_builtin_function(ctx, name, args)
    }

    #[inline(never)]
    fn eval_builtin_function(
        &self,
        ctx: &Ctx<'_>,
        name: &str,
        args: &[Expr],
    ) -> Result<SqlValue, EngineError> {
        let upper = name.to_uppercase();
        match upper.as_str() {
            "ISNULL" => {
                let first = self.eval(ctx, arg(args, 0)?)?;
                if first.is_null() {
                    self.eval(ctx, arg(args, 1)?)
                } else {
                    Ok(first)
                }
            }
            "COALESCE" => {
                let data_type = coalesce_type(self.argument_types(ctx, args)?);
                for expr in args {
                    let value = self.eval(ctx, expr)?;
                    if !value.is_null() {
                        return coerce(value, data_type);
                    }
                }
                Ok(SqlValue::Null)
            }
            "__IS_NULL" => {
                let value = self.eval(ctx, arg(args, 0)?)?;
                Ok(SqlValue::Bit(value.is_null()))
            }
            "GETDATE" | "SYSDATETIME" => Ok(SqlValue::DateTime(ctx.session.now)),
            "NEWID" => {
                if ctx.session.function_depth > 0 {
                    return Err(EngineError::invalid_function_operator("NEWID", 1));
                }
                Ok(SqlValue::Guid(Uuid::new_v4()))
            }
            "DB_NAME" => Ok(SqlValue::String(ctx.session.database.clone())),
            "DB_ID" => {
                let name = match args.first() {
                    Some(argument) => self.eval(ctx, argument)?.to_display_string(),
                    None => ctx.session.database.clone(),
                };
                Ok(SqlValue::Int(crate::catalog::metadata::database_id(&name)))
            }
            "SUSER_SNAME" | "SYSTEM_USER" => Ok(SqlValue::String(ctx.session.login.clone())),
            "USER_NAME" => Ok(SqlValue::String("dbo".to_owned())),
            "HOST_NAME" => Ok(SqlValue::String("noelle".to_owned())),
            "SCHEMA_NAME" => Ok(SqlValue::String("dbo".to_owned())),
            "DATEADD" => {
                let part = date_part_argument(arg(args, 0)?)
                    .ok_or_else(|| date_part_error(arg(args, 0).expect("checked argument")))?;
                let amount = self.eval(ctx, arg(args, 1)?)?;
                let value = self.eval(ctx, arg(args, 2)?)?;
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
                let start = self.eval(ctx, arg(args, 1)?)?;
                let end = self.eval(ctx, arg(args, 2)?)?;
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
                let value = self.eval(ctx, arg(args, 1)?)?;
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
            "ROUND" => {
                let value = self.eval(ctx, arg(args, 0)?)?;
                let places = int_of(&self.eval(ctx, arg(args, 1)?)?).unwrap_or(0);
                let truncate = args
                    .get(2)
                    .map(|argument| self.eval(ctx, argument))
                    .transpose()?
                    .and_then(|value| int_of(&value))
                    .unwrap_or(0)
                    != 0;
                round_value(value, places, truncate)
            }
            "EOMONTH" => {
                let value = self.eval(ctx, arg(args, 0)?)?;
                if value.is_null() {
                    return Ok(SqlValue::Null);
                }
                let timestamp = crate::datetime::timestamp(&value)
                    .ok_or_else(|| conversion_error(&value, SqlType::Date))?;
                let months = args
                    .get(1)
                    .map(|argument| self.eval(ctx, argument))
                    .transpose()?
                    .and_then(|value| int_of(&value))
                    .unwrap_or(0);
                Ok(crate::datetime::eomonth(timestamp, i64::from(months))
                    .map_or(SqlValue::Null, SqlValue::Date))
            }
            "DATENAME" => {
                let part = date_part_argument(arg(args, 0)?)
                    .ok_or_else(|| date_part_error(arg(args, 0).expect("checked argument")))?;
                let value = self.eval(ctx, arg(args, 1)?)?;
                if value.is_null() {
                    return Ok(SqlValue::Null);
                }
                let timestamp = crate::datetime::timestamp(&value)
                    .ok_or_else(|| conversion_error(&value, SqlType::DateTime))?;
                Ok(crate::datetime::datename(part, timestamp)
                    .map_or(SqlValue::Null, SqlValue::String))
            }
            "YEAR" | "MONTH" | "DAY" => {
                let value = self.eval(ctx, arg(args, 0)?)?;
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
                let code = self.eval(ctx, arg(args, 0)?)?;
                if code.is_null() {
                    return Ok(SqlValue::Null);
                }
                Ok(char_from_code(int_of(&code).unwrap_or(0))
                    .map_or(SqlValue::Null, SqlValue::String))
            }
            "ASCII" => {
                let value = self.eval(ctx, arg(args, 0)?)?;
                if value.is_null() {
                    return Ok(SqlValue::Null);
                }
                let first = value.to_display_string().chars().next();
                Ok(first.map_or(SqlValue::Null, |character| {
                    SqlValue::Int(i32::from(u8::try_from(u32::from(character)).unwrap_or(0)))
                }))
            }
            "REVERSE" => {
                let value = self.eval(ctx, arg(args, 0)?)?;
                if value.is_null() {
                    return Ok(SqlValue::Null);
                }
                Ok(SqlValue::String(
                    value.to_display_string().chars().rev().collect(),
                ))
            }
            "REPLICATE" => {
                let value = self.eval(ctx, arg(args, 0)?)?;
                let count = self.eval(ctx, arg(args, 1)?)?;
                if value.is_null() || count.is_null() {
                    return Ok(SqlValue::Null);
                }
                Ok(SqlValue::String(text_repeat(
                    &value.to_display_string(),
                    int_of(&count).unwrap_or(0),
                )))
            }
            "SPACE" => {
                let count = self.eval(ctx, arg(args, 0)?)?;
                if count.is_null() {
                    return Ok(SqlValue::Null);
                }
                Ok(SqlValue::String(text_repeat(
                    " ",
                    int_of(&count).unwrap_or(0),
                )))
            }
            "DATALENGTH" => {
                let argument = arg(args, 0)?;
                let value = self.eval(ctx, argument)?;
                // The IR does not keep a literal's `N` prefix; a bare `'abc'`
                // is varchar, which is how SQL Server types it.
                let unicode = !matches!(argument, Expr::Literal(_))
                    && matches!(
                        self.infer_type(ctx, argument),
                        Ok(SqlType::NVarChar { .. } | SqlType::NChar { .. })
                    );
                Ok(data_length(&value, unicode))
            }
            "ISNUMERIC" => {
                let value = self.eval(ctx, arg(args, 0)?)?;
                if value.is_null() {
                    return Ok(SqlValue::Null);
                }
                let text = value.to_display_string();
                let numeric = text.trim().parse::<f64>().is_ok();
                Ok(SqlValue::Bit(numeric))
            }
            "QUOTENAME" => {
                let value = self.eval(ctx, arg(args, 0)?)?;
                if value.is_null() {
                    return Ok(SqlValue::Null);
                }
                Ok(SqlValue::String(format!("[{}]", value.to_display_string())))
            }
            "REPLACE" => {
                let text = self.eval(ctx, arg(args, 0)?)?;
                let find = self.eval(ctx, arg(args, 1)?)?;
                let replacement = self.eval(ctx, arg(args, 2)?)?;
                if text.is_null() || find.is_null() || replacement.is_null() {
                    return Ok(SqlValue::Null);
                }
                let find_str = match &find {
                    SqlValue::String(s) => std::borrow::Cow::Borrowed(s.as_str()),
                    other => std::borrow::Cow::Owned(other.to_display_string()),
                };
                if find_str.is_empty() {
                    return Ok(match text {
                        SqlValue::String(s) => SqlValue::String(s),
                        other => SqlValue::String(other.to_display_string()),
                    });
                }
                let ascii_non_alpha =
                    find_str.is_ascii() && find_str.bytes().all(|b| !b.is_ascii_alphabetic());
                if ascii_non_alpha && let SqlValue::String(s) = text {
                    if !s.contains(find_str.as_ref()) {
                        return Ok(SqlValue::String(s));
                    }
                    let rep_str = match &replacement {
                        SqlValue::String(r) => std::borrow::Cow::Borrowed(r.as_str()),
                        other => std::borrow::Cow::Owned(other.to_display_string()),
                    };
                    return Ok(SqlValue::String(
                        s.replace(find_str.as_ref(), rep_str.as_ref()),
                    ));
                }
                let text_str = text.to_display_string();
                let rep_str = match &replacement {
                    SqlValue::String(r) => std::borrow::Cow::Borrowed(r.as_str()),
                    other => std::borrow::Cow::Owned(other.to_display_string()),
                };
                Ok(SqlValue::String(text_replace(
                    &text_str,
                    find_str.as_ref(),
                    rep_str.as_ref(),
                )))
            }
            "STUFF" => {
                let text = self.eval(ctx, arg(args, 0)?)?;
                let start = self.eval(ctx, arg(args, 1)?)?;
                let length = self.eval(ctx, arg(args, 2)?)?;
                let replacement = self.eval(ctx, arg(args, 3)?)?;
                if text.is_null() || start.is_null() || length.is_null() || replacement.is_null() {
                    return Ok(SqlValue::Null);
                }
                let start = int_of(&start).unwrap_or(0);
                let length = int_of(&length).unwrap_or(0);
                Ok(text_stuff(
                    &text.to_display_string(),
                    start,
                    length,
                    &replacement.to_display_string(),
                )
                .map_or(SqlValue::Null, SqlValue::String))
            }
            "CHARINDEX" => {
                let find = self.eval(ctx, arg(args, 0)?)?;
                let text = self.eval(ctx, arg(args, 1)?)?;
                let start = match args.get(2) {
                    Some(argument) => self.eval(ctx, argument)?,
                    None => SqlValue::Int(1),
                };
                if find.is_null() || text.is_null() || start.is_null() {
                    return Ok(SqlValue::Null);
                }
                let start = int_of(&start).unwrap_or(1);
                Ok(
                    text_charindex(&find.to_display_string(), &text.to_display_string(), start)
                        .map_or(SqlValue::Null, SqlValue::Int),
                )
            }
            "LEFT" | "RIGHT" => {
                let value = self.eval(ctx, arg(args, 0)?)?;
                let count = self.eval(ctx, arg(args, 1)?)?;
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
                let first = self.eval(ctx, arg(args, 0)?)?;
                let second = self.eval(ctx, arg(args, 1)?)?;
                if first.is_null() {
                    return Ok(SqlValue::Null);
                }
                match compare_values(&first, &second) {
                    Some(Ordering::Equal) => Ok(SqlValue::Null),
                    _ => Ok(first),
                }
            }
            "CONTEXT_INFO" => Ok(ctx.session.context_info.clone().unwrap_or(SqlValue::Null)),
            "OBJECT_NAME" => {
                let id = self.eval(ctx, arg(args, 0)?)?;
                if id.is_null() {
                    return Ok(SqlValue::Null);
                }
                let id = int_of(&id).unwrap_or(0);
                Ok(crate::catalog::metadata::object_name(self.database, id)
                    .map_or(SqlValue::Null, SqlValue::String))
            }
            "IDENT_CURRENT" => {
                let name = self.eval(ctx, arg(args, 0)?)?.to_display_string();
                let Some(table) = self.database.table(&name) else {
                    return Ok(SqlValue::Null);
                };
                let Some(index) = table.identity_column() else {
                    return Ok(SqlValue::Null);
                };
                Ok(table
                    .current_identity(index)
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
                    ctx.session
                        .trigger_updated_columns
                        .contains(&normalize(&column)),
                ))
            }
            "CONCAT_WS" => {
                let separator = self.eval(ctx, arg(args, 0)?)?.to_display_string();
                let mut text = String::new();
                let mut first = true;
                for argument in args.iter().skip(1) {
                    let value = self.eval(ctx, argument)?;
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
                let value = self.eval(ctx, arg(args, 0)?)?;
                let format = self.eval(ctx, arg(args, 1)?)?;
                let culture = args.get(2).map(|expr| self.eval(ctx, expr)).transpose()?;
                crate::format::format_value(&value, &format, culture.as_ref())
            }
            "CONCAT" => {
                // `CONCAT` treats a NULL argument as an empty string, unlike
                // `+` with `CONCAT_NULL_YIELDS_NULL` on.
                let mut text = String::new();
                for argument in args {
                    let value = self.eval(ctx, argument)?;
                    if !value.is_null() {
                        text.push_str(&value.to_display_string());
                    }
                }
                Ok(SqlValue::String(text))
            }
            "SERVERPROPERTY" => {
                let property = self.eval(ctx, arg(args, 0)?)?.to_display_string();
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
                let object = self.eval(ctx, arg(args, 0)?)?;
                let object = object.to_display_string();
                Ok(crate::catalog::metadata::object_id(self.database, &object)
                    .map_or(SqlValue::Null, SqlValue::Int))
            }
            "COL_LENGTH" => {
                let table = self.eval(ctx, arg(args, 0)?)?.to_display_string();
                let column = self.eval(ctx, arg(args, 1)?)?.to_display_string();
                Ok(
                    crate::catalog::metadata::column_length(self.database, &table, &column)
                        .map_or(SqlValue::Null, SqlValue::Int),
                )
            }
            "COLUMNPROPERTY" => {
                let object = int_of(&self.eval(ctx, arg(args, 0)?)?);
                let column = self.eval(ctx, arg(args, 1)?)?.to_display_string();
                let property = self.eval(ctx, arg(args, 2)?)?.to_display_string();
                Ok(object
                    .and_then(|object_id| {
                        crate::catalog::metadata::column_property(
                            self.database,
                            object_id,
                            &column,
                            &property,
                        )
                    })
                    .unwrap_or(SqlValue::Null))
            }
            "LEN" => {
                let value = self.eval(ctx, arg(args, 0)?)?;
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
            "SUBSTRING" => {
                let value = self.eval(ctx, arg(args, 0)?)?;
                if value.is_null() {
                    return Ok(SqlValue::Null);
                }
                let start = int_of(&self.eval(ctx, arg(args, 1)?)?).unwrap_or(0);
                let length = int_of(&self.eval(ctx, arg(args, 2)?)?).unwrap_or(0);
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
                // `start` is 1-based. A start before the first character
                // consumes part of the requested length, as SQL Server does:
                // SUBSTRING('abcd', 0, 2) is 'a'.
                let start = i64::from(start);
                let length = i64::from(length);
                let skip = usize::try_from(start - 1).unwrap_or(0).min(text.len());
                let clipped = (1 - start).max(0);
                let take = usize::try_from((length - clipped).max(0))
                    .unwrap_or(usize::MAX)
                    .min(text.len() - skip);
                Ok(SqlValue::String(
                    text.into_iter().skip(skip).take(take).collect(),
                ))
            }
            "LTRIM" | "RTRIM" | "TRIM" | "UPPER" | "LOWER" => {
                let value = self.eval(ctx, arg(args, 0)?)?;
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
                let value = self.eval(ctx, arg(args, 0)?)?;
                // `ABS` keeps the argument's exact-numeric type, which is what
                // `infer_type` reports; returning `Decimal` for an `int`
                // argument would desynchronise the declared column type.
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
            "ERROR_MESSAGE" => Ok(match &ctx.session.error_info {
                Some(error) => SqlValue::String(error.message.clone()),
                None => SqlValue::Null,
            }),
            "ERROR_NUMBER" => Ok(ctx
                .session
                .error_info
                .as_ref()
                .map_or(SqlValue::Null, |error| {
                    SqlValue::Int(i32::try_from(error.number).unwrap_or(i32::MAX))
                })),
            "ERROR_SEVERITY" => Ok(ctx
                .session
                .error_info
                .as_ref()
                .map_or(SqlValue::Null, |error| {
                    SqlValue::Int(i32::from(error.severity))
                })),
            "ERROR_STATE" => Ok(ctx
                .session
                .error_info
                .as_ref()
                .map_or(SqlValue::Null, |error| {
                    SqlValue::Int(i32::from(error.state))
                })),
            "SCOPE_IDENTITY" => Ok(SqlValue::Decimal(Decimal::from(ctx.session.last_identity))),
            "ERROR_PROCEDURE" => {
                Ok(ctx
                    .session
                    .error_info
                    .as_ref()
                    .map_or(SqlValue::Null, |error| {
                        // SQL Server reports the bare procedure name, without
                        // its schema.
                        if error.procedure.is_empty() {
                            SqlValue::Null
                        } else {
                            SqlValue::String(
                                crate::catalog::resolve_name(&error.procedure)
                                    .trim_matches(|ch| ch == '[' || ch == ']')
                                    .to_owned(),
                            )
                        }
                    }))
            }
            "SQUARE" => {
                let value = self.eval(ctx, arg(args, 0)?)?;
                if value.is_null() {
                    return Ok(SqlValue::Null);
                }
                let number = numeric_to_f64(&value)
                    .ok_or_else(|| conversion_error(&value, SqlType::Float))?;
                Ok(SqlValue::Float(number * number))
            }
            "FLOOR" | "CEILING" | "SIGN" => {
                let value = self.eval(ctx, arg(args, 0)?)?;
                rounding_function(&upper, value)
            }
            "POWER" => {
                let base = self.eval(ctx, arg(args, 0)?)?;
                let exponent = self.eval(ctx, arg(args, 1)?)?;
                if base.is_null() || exponent.is_null() {
                    return Ok(SqlValue::Null);
                }
                let result = float_argument(&base)?.powf(float_argument(&exponent)?);
                coerce(finite(result)?, base.data_type().unwrap_or(SqlType::Float))
            }
            "IIF" => {
                let condition = self.eval(ctx, arg(args, 0)?)?;
                let data_type = coalesce_type(self.argument_types(ctx, &args[1..])?);
                let chosen = if condition.as_sql_bool() == Some(true) {
                    arg(args, 1)?
                } else {
                    arg(args, 2)?
                };
                coerce(self.eval(ctx, chosen)?, data_type)
            }
            "PI" => Ok(SqlValue::Float(std::f64::consts::PI)),
            "EXP" | "LOG" | "LOG10" | "SIN" | "COS" | "TAN" | "COT" | "ASIN" | "ACOS" | "ATAN"
            | "ATN2" | "RADIANS" | "DEGREES" => {
                let mut values = Vec::with_capacity(args.len());
                for expr in args {
                    let value = self.eval(ctx, expr)?;
                    if value.is_null() {
                        return Ok(SqlValue::Null);
                    }
                    values.push(value);
                }
                float_function(&upper, &values)
            }
            "DATEFROMPARTS" | "DATETIMEFROMPARTS" => {
                let mut parts = Vec::with_capacity(args.len());
                for expr in args {
                    let value = self.eval(ctx, expr)?;
                    if value.is_null() {
                        return Ok(SqlValue::Null);
                    }
                    parts.push(
                        int_of(&value).ok_or_else(|| conversion_error(&value, SqlType::Int))?,
                    );
                }
                date_from_parts(&upper, &parts)
            }
            "ISDATE" => {
                let value = self.eval(ctx, arg(args, 0)?)?;
                Ok(SqlValue::Int(i32::from(
                    !value.is_null() && coerce(value, SqlType::DateTime).is_ok(),
                )))
            }
            "ISJSON" => {
                let value = self.eval(ctx, arg(args, 0)?)?;
                if value.is_null() {
                    return Ok(SqlValue::Null);
                }
                let text = value.to_display_string();
                let valid = serde_json::from_str::<serde_json::Value>(&text)
                    .is_ok_and(|v| v.is_object() || v.is_array());
                Ok(SqlValue::Int(i32::from(valid)))
            }
            "GETUTCDATE" | "SYSUTCDATETIME" => Ok(SqlValue::DateTime(ctx.session.now)),
            "SESSION_CONTEXT" => {
                let key = self.eval(ctx, arg(args, 0)?)?.to_display_string();
                Ok(ctx
                    .session
                    .session_context
                    .get(&key)
                    .cloned()
                    .unwrap_or(SqlValue::Null))
            }
            "SQRT" => {
                let value = self.eval(ctx, arg(args, 0)?)?;
                if value.is_null() {
                    return Ok(SqlValue::Null);
                }
                let number = numeric_to_f64(&value)
                    .ok_or_else(|| conversion_error(&value, SqlType::Float))?;
                Ok(SqlValue::Float(number.sqrt()))
            }
            "ERROR_LINE" => Ok(ctx
                .session
                .error_info
                .as_ref()
                .map_or(SqlValue::Null, |error| {
                    SqlValue::Int(i32::try_from(error.line).unwrap_or(i32::MAX))
                })),
            "XACT_STATE" => Ok(SqlValue::SmallInt(ctx.session.xact_state())),
            other => match self.database.routine(other) {
                Some(routine) if routine.kind == crate::catalog::RoutineKind::ScalarFunction => {
                    self.call_scalar_function(ctx, routine, args)
                }
                _ => Err(EngineError::unsupported(format!("function {other}()"), 1)),
            },
        }
    }

    /// Evaluates a scalar user-defined function (single- or multi-statement).
    fn call_scalar_function(
        &self,
        ctx: &Ctx<'_>,
        routine: &crate::catalog::Routine,
        args: &[Expr],
    ) -> Result<SqlValue, EngineError> {
        let mut evaluated = Vec::with_capacity(args.len());
        for argument in args {
            evaluated.push(self.eval(ctx, argument)?);
        }
        eval_scalar_function(ctx.session, self.database, routine, &evaluated)
    }

    fn execute_scalar_block(
        &self,
        session: &mut Session,
        statements: &[crate::ir::Statement],
    ) -> Result<ScalarFlow, EngineError> {
        for statement in statements {
            let flow = self.execute_scalar_statement(session, statement)?;
            if !matches!(flow, ScalarFlow::Normal) {
                return Ok(flow);
            }
        }
        Ok(ScalarFlow::Normal)
    }

    fn execute_scalar_statement(
        &self,
        session: &mut Session,
        statement: &crate::ir::Statement,
    ) -> Result<ScalarFlow, EngineError> {
        use crate::ir::Statement;
        if crate::activity::is_cancelled(session.id) {
            return Err(EngineError::cancelled());
        }
        match statement {
            Statement::NoOp => Ok(ScalarFlow::Normal),
            Statement::Block(statements) => self.execute_scalar_block(session, statements),
            Statement::Declare { declarations } => {
                for declaration in declarations {
                    let value = match &declaration.initial {
                        Some(expr) => self.eval(&Ctx::root(session), expr)?,
                        None => SqlValue::Null,
                    };
                    let name = normalize(&declaration.name);
                    session.declare_variable_type(&name, declaration.data_type);
                    session.set_variable(&name, value);
                }
                Ok(ScalarFlow::Normal)
            }
            Statement::SetVariable { name, value } => {
                let evaluated = self.eval(&Ctx::root(session), value)?;
                session.set_variable(name, evaluated);
                Ok(ScalarFlow::Normal)
            }
            Statement::SelectAssign(assign) => {
                let relation = self.execute_query(&Ctx::root(session), &assign.query)?;
                for row in &relation.rows {
                    for (target, value) in assign.targets.iter().zip(row.iter()) {
                        session.set_variable(target, value.clone());
                    }
                }
                session.row_count = u64::try_from(relation.rows.len()).unwrap_or(0);
                Ok(ScalarFlow::Normal)
            }
            Statement::If {
                condition,
                then_branch,
                else_branch,
            } => {
                let take_then = self
                    .eval(&Ctx::root(session), condition)?
                    .as_sql_bool()
                    .unwrap_or(false);
                let branch = if take_then { then_branch } else { else_branch };
                self.execute_scalar_block(session, branch)
            }
            Statement::While { condition, body } => {
                loop {
                    if crate::activity::is_cancelled(session.id) {
                        return Err(EngineError::cancelled());
                    }
                    let keep_going = self
                        .eval(&Ctx::root(session), condition)?
                        .as_sql_bool()
                        .unwrap_or(false);
                    if !keep_going {
                        break;
                    }
                    match self.execute_scalar_block(session, body)? {
                        ScalarFlow::Normal | ScalarFlow::Continue => {}
                        ScalarFlow::Break => break,
                        ScalarFlow::Return(value) => return Ok(ScalarFlow::Return(value)),
                    }
                }
                Ok(ScalarFlow::Normal)
            }
            Statement::Break => Ok(ScalarFlow::Break),
            Statement::Continue => Ok(ScalarFlow::Continue),
            Statement::Return(expr) => {
                let value = match expr {
                    Some(expr) => self.eval(&Ctx::root(session), expr)?,
                    None => SqlValue::Null,
                };
                Ok(ScalarFlow::Return(value))
            }
            Statement::Insert(_) => Err(EngineError::invalid_function_operator("INSERT", 1)),
            Statement::Update(_) => Err(EngineError::invalid_function_operator("UPDATE", 1)),
            Statement::Delete(_) => Err(EngineError::invalid_function_operator("DELETE", 1)),
            Statement::Truncate(_) => Err(EngineError::invalid_function_operator("TRUNCATE", 1)),
            Statement::DeclareTable(_) => {
                Err(EngineError::invalid_function_operator("DECLARE TABLE", 1))
            }
            Statement::Select(_) => Err(EngineError::invalid_function_operator("SELECT", 1)),
            Statement::Raiserror { .. } => {
                Err(EngineError::invalid_function_operator("RAISERROR", 1))
            }
            Statement::Print(_) => Err(EngineError::invalid_function_operator("PRINT", 1)),
            Statement::TryCatch { .. } => {
                Err(EngineError::invalid_function_operator("TRY/CATCH", 1))
            }
            Statement::BeginTransaction
            | Statement::CommitTransaction
            | Statement::RollbackTransaction
            | Statement::RollbackSavepoint(_)
            | Statement::SaveTransaction(_) => {
                Err(EngineError::invalid_function_operator("TRANSACTION", 1))
            }
            Statement::Exec(_) | Statement::ExecDynamic { .. } => {
                Err(EngineError::invalid_function_operator("EXEC", 1))
            }
            Statement::CreateTable(_)
            | Statement::DropTable { .. }
            | Statement::AlterTable(_)
            | Statement::CreateView(_)
            | Statement::CreateIndex(_)
            | Statement::DropIndex(_)
            | Statement::CreateProcedure(_)
            | Statement::AlterProcedure(_)
            | Statement::CreateFunction(_)
            | Statement::CreateTrigger(_)
            | Statement::AlterTrigger(_)
            | Statement::CreateSequence(_)
            | Statement::AlterSequence(_)
            | Statement::Drop(_) => Err(EngineError::invalid_function_operator("DDL", 1)),
            _ => Err(EngineError::invalid_function_operator("statement", 1)),
        }
    }

    fn eval_aggregate(
        &self,
        ctx: &Ctx<'_>,
        name: &str,
        args: &[Expr],
        distinct: bool,
        within_group: &[OrderByExpr],
    ) -> Result<SqlValue, EngineError> {
        let Some(frame) = ctx.frames.last() else {
            return Err(EngineError::new(
                147,
                15,
                1,
                "An aggregate may not appear in the WHERE clause unless it is in a subquery contained in a HAVING clause or a select list, and the column being aggregated is an outer reference.",
                1,
            ));
        };
        let Some(group) = frame.group else {
            return Err(EngineError::new(
                147,
                15,
                1,
                "An aggregate may not appear in the WHERE clause unless it is in a subquery contained in a HAVING clause or a select list, and the column being aggregated is an outer reference.",
                1,
            ));
        };
        if within_group.is_empty() {
            return self.eval_aggregate_rows(ctx, name, args, distinct, group);
        }
        // `WITHIN GROUP (ORDER BY …)` orders the rows the aggregate reads.
        let mut keyed = Vec::with_capacity(group.len());
        for &row in group {
            let row_ctx = ctx.with_last_row(row);
            let key = within_group
                .iter()
                .map(|order| self.eval(&row_ctx, &order.expr))
                .collect::<Result<Vec<_>, _>>()?;
            keyed.push((key, row));
        }
        keyed.sort_by(|(left, _), (right, _)| compare_keys(within_group, left, right));
        let ordered: Vec<usize> = keyed.into_iter().map(|(_, row)| row).collect();
        self.eval_aggregate_rows(ctx, name, args, distinct, &ordered)
    }

    /// Aggregate over explicit row numbers in the current (last) frame.
    fn eval_aggregate_rows(
        &self,
        ctx: &Ctx<'_>,
        name: &str,
        args: &[Expr],
        distinct: bool,
        rows: &[usize],
    ) -> Result<SqlValue, EngineError> {
        let upper = name.to_uppercase();
        let argument = args.first();
        let argument_type = match argument {
            Some(Expr::Star) | None => None,
            Some(expr) => Some(self.infer_type(ctx, expr)?),
        };
        match upper.as_str() {
            "COUNT" | "COUNT_BIG" => {
                let count = match argument {
                    None | Some(Expr::Star) => rows.len(),
                    Some(expr) => {
                        let mut seen = HashSet::new();
                        let mut count = 0_usize;
                        for &row in rows {
                            let row_ctx = ctx.with_last_row(row);
                            let value = self.eval(&row_ctx, expr)?;
                            if value.is_null() {
                                continue;
                            }
                            if !distinct || seen.insert(value_key(&value)) {
                                count += 1;
                            }
                        }
                        count
                    }
                };
                Ok(if upper == "COUNT_BIG" {
                    SqlValue::BigInt(i64::try_from(count).unwrap_or(i64::MAX))
                } else {
                    SqlValue::Int(i32::try_from(count).unwrap_or(i32::MAX))
                })
            }
            "SUM" | "AVG" => {
                let Some(expr) = argument else {
                    return Err(EngineError::new(
                        174,
                        15,
                        1,
                        "The function requires more arguments than were supplied.",
                        1,
                    ));
                };
                if matches!(expr, Expr::Star) {
                    return Err(EngineError::syntax_near("*", 1));
                }
                let data_type = argument_type.unwrap_or(SqlType::Int);
                let mut values = Vec::with_capacity(rows.len());
                let mut seen = HashSet::new();
                for &row in rows {
                    let row_ctx = ctx.with_last_row(row);
                    let value = self.eval(&row_ctx, expr)?;
                    if value.is_null() {
                        continue;
                    }
                    if !distinct || seen.insert(value_key(&value)) {
                        values.push(value);
                    }
                }
                if values.is_empty() {
                    return Ok(SqlValue::Null);
                }
                aggregate_sum_or_avg(&upper, data_type, &values)
            }
            "STRING_AGG" => {
                let Some(expr) = argument else {
                    return Err(EngineError::new(
                        174,
                        15,
                        1,
                        "The function requires more arguments than were supplied.",
                        1,
                    ));
                };
                let separator = match args.get(1) {
                    Some(separator) => self.eval(ctx, separator)?.to_display_string(),
                    None => String::new(),
                };
                let mut values = Vec::with_capacity(rows.len());
                let mut seen = HashSet::new();
                for &row in rows {
                    let row_ctx = ctx.with_last_row(row);
                    let value = self.eval(&row_ctx, expr)?;
                    if value.is_null() {
                        continue;
                    }
                    if !distinct || seen.insert(value_key(&value)) {
                        values.push(value.to_display_string());
                    }
                }
                if values.is_empty() {
                    return Ok(SqlValue::Null);
                }
                Ok(SqlValue::String(values.join(&separator)))
            }
            "MIN" | "MAX" => {
                let Some(expr) = argument else {
                    return Err(EngineError::new(
                        174,
                        15,
                        1,
                        "The function requires more arguments than were supplied.",
                        1,
                    ));
                };
                if matches!(expr, Expr::Star) {
                    return Err(EngineError::syntax_near("*", 1));
                }
                let mut best: Option<SqlValue> = None;
                for &row in rows {
                    let row_ctx = ctx.with_last_row(row);
                    let value = self.eval(&row_ctx, expr)?;
                    if value.is_null() {
                        continue;
                    }
                    best = Some(match best {
                        None => value,
                        Some(current) => {
                            let ordering = compare_values(&value, &current).unwrap_or_else(|| {
                                value.to_display_string().cmp(&current.to_display_string())
                            });
                            let take = if upper == "MIN" {
                                ordering == Ordering::Less
                            } else {
                                ordering == Ordering::Greater
                            };
                            if take { value } else { current }
                        }
                    });
                }
                Ok(best.unwrap_or(SqlValue::Null))
            }
            other => Err(EngineError::unsupported(format!("aggregate {other}()"), 1)),
        }
    }

    /// The precision and scale SQL Server types an exact numeric operand
    /// with. An integer literal has as many digits as it is written with.
    fn numeric_shape(&self, ctx: &Ctx<'_>, expr: &Expr) -> Option<Shape> {
        let literal = match expr {
            Expr::Unary {
                op: UnaryOp::Negate,
                expr,
            } => expr.as_ref(),
            other => other,
        };
        match literal {
            Expr::Literal(SqlValue::Int(number)) => {
                let digits = u32::try_from(number.unsigned_abs().to_string().len()).unwrap_or(10);
                return Some(Shape {
                    precision: digits,
                    scale: 0,
                });
            }
            Expr::Literal(SqlValue::BigInt(number)) => {
                let digits = u32::try_from(number.unsigned_abs().to_string().len()).unwrap_or(19);
                return Some(Shape {
                    precision: digits,
                    scale: 0,
                });
            }
            Expr::Literal(value @ SqlValue::Decimal(_)) => return value_shape(value),
            _ => {}
        }
        type_shape(self.infer_type(ctx, expr).ok()?)
    }

    fn infer_type(&self, ctx: &Ctx<'_>, expr: &Expr) -> Result<SqlType, EngineError> {
        Ok(match expr {
            Expr::Literal(value) => value.data_type().unwrap_or(SqlType::Int),
            Expr::Identity { .. } => SqlType::Int,
            Expr::Convert { data_type, .. } | Expr::TryCast { data_type, .. } => *data_type,
            Expr::Variable(name) => ctx
                .session
                .variable(name)
                .and_then(SqlValue::data_type)
                .unwrap_or(SqlType::Int),
            Expr::Global(name) => match name.to_uppercase().as_str() {
                "VERSION" | "SERVERNAME" => SqlType::NVarChar { length: 256 },
                "ROWCOUNT" => SqlType::BigInt,
                "IDENTITY" => SqlType::Decimal {
                    precision: 38,
                    scale: 0,
                },
                _ => SqlType::Int,
            },
            Expr::Identifier(name) => self.lookup_type(ctx, None, name)?,
            Expr::CompoundIdentifier(parts) => {
                let Some(name) = parts.last() else {
                    return Err(column_not_found(""));
                };
                let qualifier = parts[..parts.len() - 1].join(".");
                self.lookup_type(ctx, Some(&qualifier), name)?
            }
            Expr::Unary { op, expr } => match op {
                UnaryOp::Not => SqlType::Bit,
                UnaryOp::Negate => self.infer_type(ctx, expr)?,
            },
            Expr::Binary { op, left, right } => match op {
                BinaryOp::Equal
                | BinaryOp::NotEqual
                | BinaryOp::Less
                | BinaryOp::LessOrEqual
                | BinaryOp::Greater
                | BinaryOp::GreaterOrEqual
                | BinaryOp::And
                | BinaryOp::Or => SqlType::Bit,
                _ => {
                    let left_type = self.infer_type(ctx, left)?;
                    let right_type = self.infer_type(ctx, right)?;
                    match arithmetic_type(left_type, right_type) {
                        SqlType::Decimal { .. } => {
                            match self
                                .numeric_shape(ctx, left)
                                .zip(self.numeric_shape(ctx, right))
                            {
                                Some((left, right)) => {
                                    let shape = result_shape(*op, left, right);
                                    SqlType::Decimal {
                                        precision: u8::try_from(shape.precision).unwrap_or(38),
                                        scale: u8::try_from(shape.scale.min(28)).unwrap_or(6),
                                    }
                                }
                                None => arithmetic_type(left_type, right_type),
                            }
                        }
                        other => other,
                    }
                }
            },
            Expr::Function {
                name, args, over, ..
            } => match over {
                Some(_) if is_ranking(name) => SqlType::BigInt,
                Some(_)
                    if matches!(
                        name.to_uppercase().as_str(),
                        "LEAD" | "LAG" | "FIRST_VALUE" | "LAST_VALUE"
                    ) =>
                {
                    args.first()
                        .map(|arg| self.infer_type(ctx, arg))
                        .transpose()?
                        .unwrap_or(SqlType::Int)
                }
                Some(_) => aggregate_type(
                    name,
                    args.first().and_then(|arg| self.infer_type(ctx, arg).ok()),
                ),
                None if is_aggregate(name) => aggregate_type(
                    name,
                    args.first().and_then(|arg| match arg {
                        Expr::Star => None,
                        other => self.infer_type(ctx, other).ok(),
                    }),
                ),
                None => match name.to_uppercase().as_str() {
                    "ISNULL" => isnull_type(self.argument_types(ctx, args)?),
                    "COALESCE" => coalesce_type(self.argument_types(ctx, args)?),
                    "LEN" => SqlType::Int,
                    "CONCAT" | "CONCAT_WS" | "LEFT" | "RIGHT" | "REPLACE" | "STUFF" => {
                        SqlType::NVarChar { length: MAX_LENGTH }
                    }
                    "FORMAT" => SqlType::NVarChar { length: 4000 },
                    "CONTEXT_INFO" => SqlType::VarBinary { length: MAX_LENGTH },
                    "UPDATE" => SqlType::Bit,
                    "OBJECT_NAME" => SqlType::NVarChar { length: 128 },
                    "IDENT_CURRENT" => SqlType::Decimal {
                        precision: 38,
                        scale: 0,
                    },
                    "CHARINDEX" | "ASCII" | "DATALENGTH" | "ISNUMERIC" | "DATEDIFF"
                    | "DATEPART" | "YEAR" | "MONTH" | "DAY" => SqlType::Int,
                    "QUOTENAME" => SqlType::NVarChar { length: 258 },
                    "DATEADD" => SqlType::DateTime2 { scale: 3 },
                    "DATENAME" => SqlType::NVarChar { length: 30 },
                    "ERROR_PROCEDURE" => SqlType::NVarChar { length: 128 },
                    "SQUARE" => SqlType::Float,
                    "SCOPE_IDENTITY" => SqlType::Decimal {
                        precision: 38,
                        scale: 0,
                    },
                    "SQRT" | "PI" | "EXP" | "LOG" | "LOG10" | "SIN" | "COS" | "TAN" | "COT"
                    | "ASIN" | "ACOS" | "ATAN" | "ATN2" => SqlType::Float,
                    "FLOOR" | "CEILING" | "SIGN" | "POWER" | "RADIANS" | "DEGREES" => args
                        .first()
                        .map(|arg| self.infer_type(ctx, arg))
                        .transpose()?
                        .unwrap_or(SqlType::Float),
                    "DATEFROMPARTS" => SqlType::Date,
                    "DATETIMEFROMPARTS" | "GETUTCDATE" => SqlType::DateTime,
                    "SYSUTCDATETIME" => SqlType::DateTime2 { scale: 7 },
                    "ISDATE" | "ISJSON" => SqlType::Int,
                    "IIF" => coalesce_type(self.argument_types(ctx, args.get(1..).unwrap_or(&[]))?),
                    "SESSION_CONTEXT" => SqlType::NVarChar { length: 4000 },
                    "ROUND" => args
                        .first()
                        .map(|arg| self.infer_type(ctx, arg))
                        .transpose()?
                        .unwrap_or(SqlType::Decimal {
                            precision: 18,
                            scale: 0,
                        }),
                    "EOMONTH" => SqlType::Date,
                    "CHAR" | "NCHAR" | "REVERSE" | "REPLICATE" | "SPACE" => {
                        SqlType::NVarChar { length: MAX_LENGTH }
                    }
                    "GETDATE" | "SYSDATETIME" => SqlType::DateTime,
                    "NEWID" => SqlType::UniqueIdentifier,
                    "ABS" | "NULLIF" => args
                        .first()
                        .map(|arg| self.infer_type(ctx, arg))
                        .transpose()?
                        .unwrap_or(SqlType::Int),
                    "ERROR_NUMBER" | "ERROR_SEVERITY" | "ERROR_STATE" | "ERROR_LINE" | "DB_ID"
                    | "OBJECT_ID" | "COLUMNPROPERTY" => SqlType::Int,
                    "COL_LENGTH" | "XACT_STATE" => SqlType::SmallInt,
                    "ERROR_MESSAGE" => SqlType::NVarChar { length: 4000 },
                    "SCHEMA_NAME" | "DB_NAME" | "USER_NAME" | "SUSER_SNAME" | "HOST_NAME" => {
                        SqlType::NVarChar { length: 128 }
                    }
                    other => match self.database.routine(other) {
                        Some(routine) => routine
                            .returns
                            .unwrap_or(SqlType::NVarChar { length: MAX_LENGTH }),
                        None => SqlType::NVarChar { length: MAX_LENGTH },
                    },
                },
            },
            Expr::Cast { data_type, .. } => *data_type,
            Expr::GeographyPoint { .. } => SqlType::Geography,
            Expr::NextValueFor(name) => self
                .database
                .sequence(name)
                .map_or(SqlType::BigInt, |sequence| sequence.data_type),
            Expr::MethodCall { name, .. } => match name.to_uppercase().as_str() {
                "STDISTANCE" => SqlType::Float,
                other => return Err(EngineError::unsupported(format!("method {other}()"), 1)),
            },
            Expr::Collate { expr, .. } => self.infer_type(ctx, expr)?,
            Expr::XmlValue { data_type, .. } => *data_type,
            Expr::IsNull { .. }
            | Expr::Between { .. }
            | Expr::InList { .. }
            | Expr::InSubquery { .. }
            | Expr::Like { .. }
            | Expr::Exists { .. } => SqlType::Bit,
            Expr::Case {
                conditions,
                else_result,
                ..
            } => {
                // A NULL branch adopts the type of the other branches, so the
                // literal must not decide the result type on its own.
                let mut types = Vec::new();
                for (_, result) in conditions {
                    if !matches!(result, Expr::Literal(SqlValue::Null)) {
                        types.push(self.infer_type(ctx, result)?);
                    }
                }
                if let Some(result) = else_result
                    && !matches!(result.as_ref(), Expr::Literal(SqlValue::Null))
                {
                    types.push(self.infer_type(ctx, result)?);
                }
                coalesce_type(types)
            }
            // `FOR XML PATH` collapses its rows into one string, so a scalar
            // subquery carrying it is not an `int` like other scalar subqueries.
            Expr::Subquery(query) if query.for_xml.is_some() || query.for_json.is_some() => {
                SqlType::NVarChar { length: MAX_LENGTH }
            }
            Expr::Subquery(query) => self
                .execute_query(ctx, query)
                .ok()
                .and_then(|relation| relation.fields.first().map(|field| field.data_type))
                .unwrap_or(SqlType::NVarChar { length: MAX_LENGTH }),
            Expr::Star | Expr::QualifiedWildcard(_) => SqlType::Int,
        })
    }

    fn argument_types(&self, ctx: &Ctx<'_>, args: &[Expr]) -> Result<Vec<SqlType>, EngineError> {
        args.iter()
            .map(|argument| self.infer_type(ctx, argument))
            .collect()
    }
}

/// A projected select-list entry: either a column taken straight from the
/// source relation (`*`) or an expression evaluated per row.
#[derive(Debug, Clone)]
enum ProjectionItem<'q> {
    Field { index: usize, field: Field },
    // Keep nested queries at stable addresses for the statement's subquery cache.
    Expr { expr: &'q Expr, field: Field },
}

impl ProjectionItem<'_> {
    fn field(&self) -> &Field {
        match self {
            Self::Field { field, .. } | Self::Expr { field, .. } => field,
        }
    }
}

#[derive(Debug)]
struct ProjectedRow {
    values: Vec<SqlValue>,
    keys: Vec<SqlValue>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JoinKind {
    Inner,
    Left,
    Right,
    Full,
}

fn combined_fields(left: &Relation, right: &Relation) -> Vec<Field> {
    let mut fields = Vec::with_capacity(left.fields.len() + right.fields.len());
    fields.extend(left.fields.iter().cloned());
    fields.extend(right.fields.iter().cloned());
    fields
}

/// The joined rows: each left row extended by every right row it matched,
/// or by NULLs when it matched none and `keep_left` holds. A left row is moved
/// into its last match rather than copied; join results are wide, and copying
/// the accumulated left side for every row dominated the join's cost.
fn assemble_join(
    left_rows: Vec<Vec<SqlValue>>,
    right: &Relation,
    matches: Vec<Vec<usize>>,
    keep_left: bool,
) -> Vec<Vec<SqlValue>> {
    let right_width = right.fields.len();
    let mut rows = Vec::with_capacity(left_rows.len());
    for (mut left_row, found) in left_rows.into_iter().zip(matches) {
        let Some((&last, others)) = found.split_last() else {
            if keep_left {
                left_row.resize(left_row.len() + right_width, SqlValue::Null);
                rows.push(left_row);
            }
            continue;
        };
        for &right_index in others {
            rows.push(combined_row(&left_row, &right.rows[right_index]));
        }
        left_row.extend(right.rows[last].iter().cloned());
        rows.push(left_row);
    }
    rows
}

fn combined_row(left: &[SqlValue], right: &[SqlValue]) -> Vec<SqlValue> {
    let mut row = Vec::with_capacity(left.len() + right.len());
    row.extend(left.iter().cloned());
    row.extend(right.iter().cloned());
    row
}

fn null_row(width: usize) -> Vec<SqlValue> {
    vec![SqlValue::Null; width]
}

fn cross_join(left: Relation, right: Relation) -> Relation {
    cross_join_limited(left, right, None)
}

fn cross_join_limited(left: Relation, right: Relation, limit: Option<usize>) -> Relation {
    let fields = combined_fields(&left, &right);
    let total = left.rows.len().saturating_mul(right.rows.len());
    let cap = limit.map_or(total, |n| total.min(n));
    let mut rows = Vec::with_capacity(cap);
    'outer: for left_row in &left.rows {
        for right_row in &right.rows {
            if rows.len() >= cap {
                break 'outer;
            }
            rows.push(combined_row(left_row, right_row));
        }
    }
    Relation {
        names: NameIndex::default(),
        fields,
        rows,
    }
}

/// True when `expr` contains a window function whose output depends on rows
/// beyond the first `TOP (n)` rows (anything other than `ROW_NUMBER()` with an
/// empty `PARTITION BY` and a constant/empty `ORDER BY`).
fn has_global_window(expr: &Expr) -> bool {
    match expr {
        Expr::Function {
            name,
            args,
            over: Some(over),
            ..
        } => {
            let trivial_row_number = name.eq_ignore_ascii_case("row_number")
                && over.partition_by.is_empty()
                && over
                    .order_by
                    .iter()
                    .all(|o| is_constant_order_expr(&o.expr));
            !trivial_row_number || args.iter().any(has_global_window)
        }
        Expr::Function { args, .. } => args.iter().any(has_global_window),
        Expr::Unary { expr, .. }
        | Expr::Cast { expr, .. }
        | Expr::TryCast { expr, .. }
        | Expr::Convert { expr, .. }
        | Expr::Collate { expr, .. }
        | Expr::IsNull { expr, .. }
        | Expr::XmlValue { expr, .. } => has_global_window(expr),
        Expr::Binary { left, right, .. } => has_global_window(left) || has_global_window(right),
        Expr::Between {
            expr, low, high, ..
        } => has_global_window(expr) || has_global_window(low) || has_global_window(high),
        Expr::InList { expr, list, .. } => {
            has_global_window(expr) || list.iter().any(has_global_window)
        }
        Expr::InSubquery { expr, .. } => has_global_window(expr),
        Expr::GeographyPoint { lat, lon, srid } => {
            has_global_window(lat) || has_global_window(lon) || has_global_window(srid)
        }
        Expr::Like { expr, pattern, .. } => has_global_window(expr) || has_global_window(pattern),
        Expr::Case {
            operand,
            conditions,
            else_result,
        } => {
            operand.as_deref().is_some_and(has_global_window)
                || conditions
                    .iter()
                    .any(|(w, t)| has_global_window(w) || has_global_window(t))
                || else_result.as_deref().is_some_and(has_global_window)
        }
        Expr::MethodCall { receiver, args, .. } => {
            has_global_window(receiver) || args.iter().any(has_global_window)
        }
        _ => false,
    }
}

fn is_constant_order_expr(expr: &Expr) -> bool {
    match expr {
        Expr::Literal(_) => true,
        Expr::Subquery(query) => match &query.body {
            SetExpr::Select(select) => {
                query.with.is_empty()
                    && query.order_by.is_empty()
                    && query.offset.is_none()
                    && query.fetch.is_none()
                    && query.for_xml.is_none()
                    && query.for_json.is_none()
                    && select.top.is_none()
                    && select.into.is_none()
                    && select.from.is_empty()
                    && select.selection.is_none()
                    && select.group_by.is_empty()
                    && select.having.is_none()
                    && select.projection.len() == 1
                    && matches!(select.projection[0].expr, Expr::Literal(_))
            }
            _ => false,
        },
        _ => false,
    }
}

fn lookup_in_relation(
    relation: &Relation,
    row: usize,
    name: &str,
) -> Result<SqlValue, EngineError> {
    let matches: Vec<usize> = relation
        .fields
        .iter()
        .enumerate()
        .filter(|(_, field)| normalize(&field.name) == normalize(name))
        .map(|(index, _)| index)
        .collect();
    match matches.as_slice() {
        [] => Err(column_not_found(name)),
        [index] => Ok(relation.rows[row][*index].clone()),
        _ => Err(ambiguous_column(name)),
    }
}

fn combine_sets(
    op: SetOperator,
    all: bool,
    left: Relation,
    right: Relation,
) -> Result<Relation, EngineError> {
    if left.fields.len() != right.fields.len() {
        return Err(set_column_mismatch());
    }
    let fields = left.fields;
    let left_rows = left.rows;
    let right_rows = right.rows;
    let rows = match op {
        SetOperator::Union if all => {
            let mut rows = left_rows;
            rows.extend(right_rows);
            rows
        }
        SetOperator::Union => {
            let mut seen = HashSet::new();
            let mut rows = Vec::new();
            for row in left_rows.into_iter().chain(right_rows) {
                if seen.insert(row_key(&row)) {
                    rows.push(row);
                }
            }
            rows
        }
        SetOperator::Intersect => {
            let right_keys: HashSet<String> = right_rows.iter().map(|row| row_key(row)).collect();
            let mut seen = HashSet::new();
            left_rows
                .into_iter()
                .filter(|row| {
                    let key = row_key(row);
                    right_keys.contains(&key) && seen.insert(key)
                })
                .collect()
        }
        SetOperator::Except => {
            let right_keys: HashSet<String> = right_rows.iter().map(|row| row_key(row)).collect();
            let mut seen = HashSet::new();
            left_rows
                .into_iter()
                .filter(|row| {
                    let key = row_key(row);
                    !right_keys.contains(&key) && seen.insert(key)
                })
                .collect()
        }
    };
    Ok(Relation {
        names: NameIndex::default(),
        fields,
        rows,
    })
}

fn set_column_mismatch() -> EngineError {
    EngineError::new(
        205,
        16,
        1,
        "All queries combined using a UNION, INTERSECT or EXCEPT operator must have an equal number of expressions in their target lists.",
        1,
    )
}

fn column_not_found(name: &str) -> EngineError {
    EngineError::new(207, 16, 1, format!("Invalid column name '{name}'."), 1)
}

fn ambiguous_column(name: &str) -> EngineError {
    EngineError::new(209, 16, 1, format!("Ambiguous column name '{name}'."), 1)
}

fn is_aggregate(name: &str) -> bool {
    matches!(
        name.to_uppercase().as_str(),
        "SUM" | "COUNT" | "COUNT_BIG" | "MIN" | "MAX" | "AVG" | "STRING_AGG"
    )
}

fn is_ranking(name: &str) -> bool {
    matches!(
        name.to_uppercase().as_str(),
        "ROW_NUMBER" | "RANK" | "DENSE_RANK" | "NTILE"
    )
}

fn aggregate_type(name: &str, argument: Option<SqlType>) -> SqlType {
    if name.eq_ignore_ascii_case("STRING_AGG") {
        return SqlType::NVarChar { length: MAX_LENGTH };
    }
    let integer = |data_type: SqlType| {
        matches!(
            data_type,
            SqlType::TinyInt | SqlType::SmallInt | SqlType::Int
        )
    };
    match name.to_uppercase().as_str() {
        "COUNT" => SqlType::Int,
        "COUNT_BIG" => SqlType::BigInt,
        "SUM" => match argument {
            Some(data_type) if integer(data_type) => SqlType::Int,
            Some(SqlType::BigInt) => SqlType::BigInt,
            Some(SqlType::Decimal { scale, .. }) => SqlType::Decimal {
                precision: 38,
                scale,
            },
            Some(SqlType::Money | SqlType::SmallMoney) => SqlType::Money,
            Some(SqlType::Real) => SqlType::Real,
            Some(SqlType::Float) => SqlType::Float,
            Some(data_type) => data_type,
            None => SqlType::Int,
        },
        "AVG" => match argument {
            Some(data_type) if integer(data_type) => SqlType::Int,
            Some(SqlType::BigInt) => SqlType::BigInt,
            Some(SqlType::Decimal { scale, .. }) => SqlType::Decimal {
                precision: 38,
                scale: scale.max(6),
            },
            Some(SqlType::Money | SqlType::SmallMoney) => SqlType::Money,
            Some(SqlType::Real) => SqlType::Real,
            Some(SqlType::Float) => SqlType::Float,
            Some(data_type) => data_type,
            None => SqlType::Int,
        },
        _ => argument.unwrap_or(SqlType::Int),
    }
}

/// `ISNULL(check, replacement)` has the type of its first argument: the
/// replacement is converted to that type, never the other way round.
fn isnull_type(types: impl IntoIterator<Item = SqlType>) -> SqlType {
    types.into_iter().next().unwrap_or(SqlType::Int)
}

/// `COALESCE` returns the highest-precedence argument type (SQL Server data
/// type precedence). This is deliberately separate from [`isnull_type`]; see
/// the fidelity note in `AGENTS.md`.
fn coalesce_type(types: impl IntoIterator<Item = SqlType>) -> SqlType {
    types
        .into_iter()
        .max_by_key(|data_type| type_precedence(*data_type))
        .unwrap_or(SqlType::Int)
}

/// SQL Server data type precedence, highest wins, restricted to the types the
/// engine models. Only the relative order inside a family matters here.
fn type_precedence(data_type: SqlType) -> u8 {
    match data_type {
        SqlType::Xml => 100,
        SqlType::Geography => 99,
        SqlType::DateTime2 { .. } => 96,
        SqlType::DateTime => 95,
        SqlType::SmallDateTime => 94,
        SqlType::Date => 93,
        SqlType::Time { .. } => 92,
        SqlType::Float => 80,
        SqlType::Real => 79,
        SqlType::Decimal { .. } => 78,
        SqlType::Money => 77,
        SqlType::SmallMoney => 76,
        SqlType::BigInt => 75,
        SqlType::Int => 74,
        SqlType::SmallInt => 73,
        SqlType::TinyInt => 72,
        SqlType::Bit => 71,
        SqlType::UniqueIdentifier => 60,
        SqlType::NVarChar { .. } => 50,
        SqlType::NChar { .. } => 49,
        SqlType::VarChar { .. } => 48,
        SqlType::Char { .. } => 47,
        SqlType::VarBinary { .. } => 46,
        SqlType::Binary { .. } => 45,
    }
}

fn arithmetic_type(left: SqlType, right: SqlType) -> SqlType {
    // `+` with a character operand concatenates; the metadata must say string
    // or a client decodes the text with a numeric reader.
    let is_character = |data_type: SqlType| {
        matches!(
            data_type,
            SqlType::Char { .. }
                | SqlType::VarChar { .. }
                | SqlType::NChar { .. }
                | SqlType::NVarChar { .. }
        )
    };
    if is_character(left) || is_character(right) {
        let unicode = matches!(left, SqlType::NChar { .. } | SqlType::NVarChar { .. })
            || matches!(right, SqlType::NChar { .. } | SqlType::NVarChar { .. });
        return if unicode {
            SqlType::NVarChar { length: MAX_LENGTH }
        } else {
            SqlType::VarChar { length: MAX_LENGTH }
        };
    }
    // Arithmetic produces `Float` for a floating operand and `Decimal`
    // otherwise (see [`arithmetic`]), so the declared column type follows the
    // value the evaluator actually returns.
    if matches!(left, SqlType::Float | SqlType::Real)
        || matches!(right, SqlType::Float | SqlType::Real)
    {
        return SqlType::Float;
    }
    let integer_rank = |data_type: SqlType| match data_type {
        SqlType::TinyInt => Some(0),
        SqlType::SmallInt => Some(1),
        SqlType::Int | SqlType::Bit => Some(2),
        SqlType::BigInt => Some(3),
        _ => None,
    };
    if let (Some(left), Some(right)) = (integer_rank(left), integer_rank(right)) {
        return match left.max(right) {
            0 => SqlType::TinyInt,
            1 => SqlType::SmallInt,
            2 => SqlType::Int,
            _ => SqlType::BigInt,
        };
    }
    let scale = |data_type: SqlType| match data_type {
        SqlType::Decimal { scale, .. } => scale,
        _ => 0,
    };
    SqlType::Decimal {
        precision: 38,
        scale: scale(left).max(scale(right)),
    }
}

fn is_arithmetic(op: BinaryOp) -> bool {
    matches!(
        op,
        BinaryOp::Add
            | BinaryOp::Subtract
            | BinaryOp::Multiply
            | BinaryOp::Divide
            | BinaryOp::Modulo
    )
}

fn aggregate_sum_or_avg(
    name: &str,
    data_type: SqlType,
    values: &[SqlValue],
) -> Result<SqlValue, EngineError> {
    let average = name == "AVG";
    match data_type {
        SqlType::Real | SqlType::Float => {
            let mut total = 0.0_f64;
            for value in values {
                total += numeric_to_f64(value).ok_or_else(|| type_mismatch(value))?;
            }
            let result = if average {
                total / values.len() as f64
            } else {
                total
            };
            Ok(if data_type == SqlType::Real {
                SqlValue::Real(result as f32)
            } else {
                SqlValue::Float(result)
            })
        }
        SqlType::Money | SqlType::SmallMoney => {
            let mut total = 0_i64;
            for value in values {
                let money = match value {
                    SqlValue::Money(money) => money.0,
                    other => {
                        noelle_types::Money::from_decimal(
                            numeric_to_decimal(other).ok_or_else(|| type_mismatch(other))?,
                        )
                        .0
                    }
                };
                total = total.saturating_add(money);
            }
            if average {
                total /= i64::try_from(values.len()).unwrap_or(1);
            }
            Ok(SqlValue::Money(noelle_types::Money(total)))
        }
        SqlType::Decimal { scale, .. } => {
            let mut total = Decimal::ZERO;
            for value in values {
                total += numeric_to_decimal(value).ok_or_else(|| type_mismatch(value))?;
            }
            if average {
                total /= Decimal::from(values.len());
                total = total.round_dp(u32::from(scale.max(6)));
                total.rescale(u32::from(scale.max(6)));
            } else {
                total.rescale(u32::from(scale));
            }
            Ok(SqlValue::Decimal(total))
        }
        _ => {
            let mut total = 0_i64;
            for value in values {
                total = total
                    .saturating_add(numeric_to_i64(value).ok_or_else(|| type_mismatch(value))?);
            }
            if average {
                total /= i64::try_from(values.len()).unwrap_or(1);
            }
            Ok(if data_type == SqlType::BigInt {
                SqlValue::BigInt(total)
            } else {
                SqlValue::Int(i32::try_from(total).unwrap_or(if total < 0 {
                    i32::MIN
                } else {
                    i32::MAX
                }))
            })
        }
    }
}

fn contains_aggregate(expr: &Expr) -> bool {
    match expr {
        Expr::Identity { .. } | Expr::NextValueFor(_) => false,
        Expr::Cast { expr, .. } | Expr::TryCast { expr, .. } | Expr::Convert { expr, .. } => {
            contains_aggregate(expr)
        }
        Expr::Function {
            name, over, args, ..
        } => {
            if over.is_none() && is_aggregate(name) {
                return true;
            }
            args.iter().any(contains_aggregate)
        }
        Expr::Unary { expr, .. }
        | Expr::IsNull { expr, .. }
        | Expr::Collate { expr, .. }
        | Expr::XmlValue { expr, .. } => contains_aggregate(expr),
        Expr::GeographyPoint { lat, lon, srid } => {
            contains_aggregate(lat) || contains_aggregate(lon) || contains_aggregate(srid)
        }
        Expr::MethodCall { receiver, args, .. } => {
            contains_aggregate(receiver) || args.iter().any(contains_aggregate)
        }
        Expr::Binary { left, right, .. } => contains_aggregate(left) || contains_aggregate(right),
        Expr::Between { low, high, .. } => contains_aggregate(low) || contains_aggregate(high),
        Expr::InList { expr, list, .. } => {
            contains_aggregate(expr) || list.iter().any(contains_aggregate)
        }
        Expr::InSubquery { expr, .. } => contains_aggregate(expr),
        Expr::Like { expr, pattern, .. } => contains_aggregate(expr) || contains_aggregate(pattern),
        Expr::Case {
            operand,
            conditions,
            else_result,
        } => {
            operand.as_deref().is_some_and(contains_aggregate)
                || conditions.iter().any(|(condition, result)| {
                    contains_aggregate(condition) || contains_aggregate(result)
                })
                || else_result.as_deref().is_some_and(contains_aggregate)
        }
        Expr::Subquery(_) | Expr::Exists { .. } | Expr::Literal(_) => false,
        Expr::Variable(_)
        | Expr::Global(_)
        | Expr::Identifier(_)
        | Expr::CompoundIdentifier(_)
        | Expr::Star
        | Expr::QualifiedWildcard(_) => false,
    }
}

fn collect_window_exprs(expr: &Expr, out: &mut Vec<Expr>) {
    if let Expr::Function { over: Some(_), .. } = expr {
        if !out.contains(expr) {
            out.push(expr.clone());
        }
        return;
    }
    match expr {
        Expr::Unary { expr, .. }
        | Expr::IsNull { expr, .. }
        | Expr::Cast { expr, .. }
        | Expr::Convert { expr, .. }
        | Expr::TryCast { expr, .. }
        | Expr::Collate { expr, .. }
        | Expr::XmlValue { expr, .. } => collect_window_exprs(expr, out),
        Expr::Binary { left, right, .. } => {
            collect_window_exprs(left, out);
            collect_window_exprs(right, out);
        }
        Expr::Function { args, .. } => {
            for arg in args {
                collect_window_exprs(arg, out);
            }
        }
        Expr::GeographyPoint { lat, lon, srid } => {
            collect_window_exprs(lat, out);
            collect_window_exprs(lon, out);
            collect_window_exprs(srid, out);
        }
        Expr::MethodCall { receiver, args, .. } => {
            collect_window_exprs(receiver, out);
            for arg in args {
                collect_window_exprs(arg, out);
            }
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            collect_window_exprs(expr, out);
            collect_window_exprs(low, out);
            collect_window_exprs(high, out);
        }
        Expr::InList { expr, list, .. } => {
            collect_window_exprs(expr, out);
            for item in list {
                collect_window_exprs(item, out);
            }
        }
        Expr::InSubquery { expr, .. } => collect_window_exprs(expr, out),
        Expr::Like { expr, pattern, .. } => {
            collect_window_exprs(expr, out);
            collect_window_exprs(pattern, out);
        }
        Expr::Case {
            operand,
            conditions,
            else_result,
        } => {
            if let Some(operand) = operand {
                collect_window_exprs(operand, out);
            }
            for (condition, result) in conditions {
                collect_window_exprs(condition, out);
                collect_window_exprs(result, out);
            }
            if let Some(else_result) = else_result {
                collect_window_exprs(else_result, out);
            }
        }
        _ => {}
    }
}

/// True when a query body names a CTE in one of its `FROM` clauses, which is
/// how a recursive CTE refers to itself.
fn set_expr_references(body: &SetExpr, name: &str) -> bool {
    match body {
        SetExpr::Select(select) => {
            select
                .from
                .iter()
                .any(|table| table_references(table, name))
                || select
                    .projection
                    .iter()
                    .any(|item| expression_references(&item.expr, name))
                || select
                    .selection
                    .as_ref()
                    .is_some_and(|expr| expression_references(expr, name))
                || select
                    .having
                    .as_ref()
                    .is_some_and(|expr| expression_references(expr, name))
        }
        SetExpr::Query(query) => query_references(query, name),
        SetExpr::SetOperation { left, right, .. } => {
            set_expr_references(left, name) || set_expr_references(right, name)
        }
    }
}

fn query_references(query: &Query, name: &str) -> bool {
    query
        .with
        .iter()
        .any(|cte| normalize(&cte.name) != name && set_expr_references(&cte.query.body, name))
        || set_expr_references(&query.body, name)
}

fn table_references(table: &TableWithJoins, name: &str) -> bool {
    factor_references(&table.relation, name)
        || table
            .joins
            .iter()
            .any(|join| factor_references(&join.relation, name))
}

fn factor_references(factor: &TableFactor, name: &str) -> bool {
    match factor {
        TableFactor::Table { name: object, .. } => {
            let last = object
                .rsplit_once('.')
                .map_or(object.as_str(), |(_, last)| last);
            normalize(last) == name
        }
        TableFactor::Derived { query, .. } => query_references(query, name),
        TableFactor::NestedJoin { table, .. } => table_references(table, name),
        TableFactor::Pivot { source, .. } | TableFactor::Unpivot { source, .. } => {
            factor_references(source, name)
        }
        TableFactor::StringSplit {
            value, separator, ..
        } => expression_references(value, name) || expression_references(separator, name),
        TableFactor::OpenJson { json, .. } => expression_references(json, name),
        TableFactor::Values { rows, .. } => rows
            .iter()
            .flatten()
            .any(|expr| expression_references(expr, name)),
        TableFactor::DmExecSqlText { handle, .. } => expression_references(handle, name),
        TableFactor::XmlNodes { expr, .. } => expression_references(expr, name),
    }
}

/// Applies `PIVOT`: groups the source rows by every column the aggregate and
/// the pivot column do not use, then emits one column per pivot value.
fn pivot_relation(
    executor: &QueryExecutor<'_>,
    ctx: &Ctx<'_>,
    relation: &Relation,
    factor: &TableFactor,
) -> Result<Relation, EngineError> {
    let TableFactor::Pivot {
        function,
        argument,
        value_column,
        values,
        alias,
        ..
    } = factor
    else {
        return Err(EngineError::unsupported("a non-PIVOT table factor", 1));
    };
    let argument = argument.as_deref();
    let Some(value_index) = relation
        .fields
        .iter()
        .position(|field| normalize(&field.name) == normalize(value_column))
    else {
        return Err(column_not_found(value_column));
    };
    let mut used = Vec::new();
    if let Some(argument) = argument {
        collect_column_names(argument, &mut used);
    }
    let group_indices: Vec<usize> = relation
        .fields
        .iter()
        .enumerate()
        .filter(|(index, field)| {
            *index != value_index
                && !used
                    .iter()
                    .any(|name| normalize(name) == normalize(&field.name))
        })
        .map(|(index, _)| index)
        .collect();

    let mut order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, Vec<usize>> = HashMap::new();
    for (index, row) in relation.rows.iter().enumerate() {
        let key = row_key(
            &group_indices
                .iter()
                .map(|i| row[*i].clone())
                .collect::<Vec<_>>(),
        );
        let group = groups.entry(key.clone()).or_insert_with(|| {
            order.push(key);
            Vec::new()
        });
        group.push(index);
    }

    let mut fields: Vec<Field> = group_indices
        .iter()
        .map(|index| relation.fields[*index].clone())
        .collect();
    let cell_type = match function.to_uppercase().as_str() {
        "COUNT" | "COUNT_BIG" => SqlType::Int,
        "AVG" => SqlType::Decimal {
            precision: 38,
            scale: 6,
        },
        "SUM" => SqlType::Decimal {
            precision: 38,
            scale: 4,
        },
        _ => argument
            .and_then(|argument| executor.infer_type(ctx, argument).ok())
            .unwrap_or(SqlType::Int),
    };
    for (_, name) in values {
        fields.push(Field {
            name: name.clone(),
            qualifier: alias.clone(),
            data_type: cell_type,
        });
    }

    let mut rows = Vec::with_capacity(order.len());
    for key in order {
        let indices = &groups[&key];
        let mut row: Vec<SqlValue> = group_indices
            .iter()
            .map(|index| relation.rows[indices[0]][*index].clone())
            .collect();
        for (value, _) in values {
            let matching = indices.iter().copied().filter(|index| {
                compare_values(&relation.rows[*index][value_index], value) == Some(Ordering::Equal)
            });
            row.push(pivot_cell(
                executor, ctx, relation, function, argument, matching,
            )?);
        }
        rows.push(row);
    }
    Ok(Relation {
        names: NameIndex::default(),
        fields,
        rows,
    })
}

/// Computes the inclusive start index for a `RANGE` frame with a numeric
/// `<offset> PRECEDING` (`preceding = true`) or `<offset> FOLLOWING` bound.
fn range_start_index(
    range_keys: Option<&[SqlValue]>,
    position: usize,
    peer_start: usize,
    offset: Decimal,
    preceding: bool,
    asc: bool,
) -> usize {
    let Some(keys) = range_keys else {
        return peer_start;
    };
    let Some(current) = keys.get(position).and_then(numeric_to_decimal) else {
        return peer_start;
    };
    let threshold = if asc == preceding {
        current - offset
    } else {
        current + offset
    };
    for (idx, key) in keys.iter().enumerate() {
        let Some(val) = numeric_to_decimal(key) else {
            continue;
        };
        let in_bound = if asc {
            val >= threshold
        } else {
            val <= threshold
        };
        if in_bound {
            return idx;
        }
    }
    keys.len()
}

/// Computes the inclusive end index for a `RANGE` frame with a numeric
/// `<offset> PRECEDING` (`preceding = true`) or `<offset> FOLLOWING` bound.
fn range_end_index(
    range_keys: Option<&[SqlValue]>,
    position: usize,
    peer_end: usize,
    offset: Decimal,
    preceding: bool,
    asc: bool,
) -> Option<usize> {
    let keys = range_keys?;
    let Some(current) = keys.get(position).and_then(numeric_to_decimal) else {
        return Some(peer_end);
    };
    let threshold = if asc == preceding {
        current - offset
    } else {
        current + offset
    };
    let mut last_match = None;
    for (idx, key) in keys.iter().enumerate() {
        let Some(val) = numeric_to_decimal(key) else {
            continue;
        };
        let in_bound = if asc {
            val <= threshold
        } else {
            val >= threshold
        };
        if in_bound {
            last_match = Some(idx);
        }
    }
    last_match
}

/// Applies `UNPIVOT`: turns each listed source column into one output row with
/// `(value_column, name_column)`, skipping rows whose unpivoted value is `NULL`
/// unless `include_nulls` is set.
fn unpivot_relation(relation: &Relation, factor: &TableFactor) -> Result<Relation, EngineError> {
    let TableFactor::Unpivot {
        value_column,
        name_column,
        columns,
        include_nulls,
        alias,
        ..
    } = factor
    else {
        return Err(EngineError::unsupported("a non-UNPIVOT table factor", 1));
    };

    let mut unpivot_indices: Vec<(usize, &str)> = Vec::with_capacity(columns.len());
    let mut unpivot_set: HashSet<usize> = HashSet::with_capacity(columns.len());
    let mut value_type = None;
    for (col_name, label) in columns {
        let Some(index) = relation
            .fields
            .iter()
            .position(|field| normalize(&field.name) == normalize(col_name))
        else {
            return Err(column_not_found(col_name));
        };
        if !unpivot_set.insert(index) {
            // SQL Server's 8156: the same source column may not appear twice.
            return Err(EngineError::new(
                8156,
                16,
                1,
                format!(
                    "The column '{col_name}' was specified multiple times for '{}'.",
                    alias.as_deref().unwrap_or(name_column)
                ),
                1,
            ));
        }
        // Every column in the list feeds one output column, so SQL Server
        // requires them to share a type exactly; a wider type would silently
        // truncate or zero the narrower values on the wire.
        let field_type = relation.fields[index].data_type;
        match value_type {
            None => value_type = Some(field_type),
            Some(expected) if expected != field_type => {
                return Err(EngineError::new(
                    8167,
                    16,
                    1,
                    format!(
                        "The type of column '{col_name}' conflicts with the type of other \
                         columns specified in the UNPIVOT list."
                    ),
                    1,
                ));
            }
            Some(_) => {}
        }
        unpivot_indices.push((index, label.as_str()));
    }

    let kept_indices: Vec<usize> = (0..relation.fields.len())
        .filter(|index| !unpivot_set.contains(index))
        .collect();

    let value_type = value_type.unwrap_or(SqlType::NVarChar { length: MAX_LENGTH });

    let mut fields: Vec<Field> = kept_indices
        .iter()
        .map(|index| {
            let mut field = relation.fields[*index].clone();
            if alias.is_some() {
                field.qualifier.clone_from(alias);
            }
            field
        })
        .collect();
    fields.push(Field {
        name: value_column.clone(),
        qualifier: alias.clone(),
        data_type: value_type,
    });
    fields.push(Field {
        name: name_column.clone(),
        qualifier: alias.clone(),
        data_type: SqlType::NVarChar { length: 128 },
    });

    let mut rows = Vec::with_capacity(relation.rows.len() * unpivot_indices.len());
    for source_row in &relation.rows {
        for &(col_index, label) in &unpivot_indices {
            let value = &source_row[col_index];
            if value.is_null() && !*include_nulls {
                continue;
            }
            let mut row = Vec::with_capacity(fields.len());
            for &kept in &kept_indices {
                row.push(source_row[kept].clone());
            }
            row.push(value.clone());
            row.push(SqlValue::String(label.to_owned()));
            rows.push(row);
        }
    }

    Ok(Relation {
        names: NameIndex::default(),
        fields,
        rows,
    })
}

/// One `PIVOT` cell: the aggregate over the rows that match a pivot value.
fn pivot_cell(
    executor: &QueryExecutor<'_>,
    ctx: &Ctx<'_>,
    relation: &Relation,
    function: &str,
    argument: Option<&Expr>,
    indices: impl Iterator<Item = usize>,
) -> Result<SqlValue, EngineError> {
    let upper = function.to_uppercase();
    let mut values = Vec::new();
    let mut rows = 0_usize;
    for index in indices {
        rows += 1;
        let Some(argument) = argument else {
            continue;
        };
        let root = Ctx::root(ctx.session);
        let frame = Frame {
            relation,
            row: index,
            ordinal: index,
            group: None,
        };
        let row_ctx = root.with_frame(frame);
        values.push(executor.eval(&row_ctx, argument)?);
    }
    let present = || values.iter().filter(|value| !value.is_null()).count();
    Ok(match upper.as_str() {
        "COUNT" => match argument {
            Some(_) => SqlValue::Int(i32::try_from(present()).unwrap_or(i32::MAX)),
            None => SqlValue::Int(i32::try_from(rows).unwrap_or(i32::MAX)),
        },
        "COUNT_BIG" => match argument {
            Some(_) => SqlValue::BigInt(i64::try_from(present()).unwrap_or(i64::MAX)),
            None => SqlValue::BigInt(i64::try_from(rows).unwrap_or(i64::MAX)),
        },
        "SUM" | "AVG" => {
            let mut sum = Decimal::ZERO;
            let mut counted = 0_i64;
            for value in &values {
                if value.is_null() {
                    continue;
                }
                let Some(number) = numeric_to_decimal(value) else {
                    return Err(EngineError::unsupported(
                        "PIVOT over a non-numeric value",
                        1,
                    ));
                };
                sum += number;
                counted += 1;
            }
            if counted == 0 {
                SqlValue::Null
            } else if upper == "AVG" {
                SqlValue::Decimal((sum / Decimal::from(counted)).round_dp(6))
            } else {
                SqlValue::Decimal(sum)
            }
        }
        "MIN" | "MAX" => {
            let mut best: Option<SqlValue> = None;
            for value in &values {
                if value.is_null() {
                    continue;
                }
                let replace = match &best {
                    None => true,
                    Some(current) => {
                        let ordering = compare_values(value, current).unwrap_or(Ordering::Equal);
                        (upper == "MIN" && ordering == Ordering::Less)
                            || (upper == "MAX" && ordering == Ordering::Greater)
                    }
                };
                if replace {
                    best = Some(value.clone());
                }
            }
            best.unwrap_or(SqlValue::Null)
        }
        other => {
            return Err(EngineError::unsupported(
                format!("PIVOT aggregate {other}"),
                1,
            ));
        }
    })
}

fn collect_column_names(expr: &Expr, out: &mut Vec<String>) {
    match expr {
        Expr::Identity { .. } => {}
        Expr::Identifier(name) => out.push(name.clone()),
        Expr::CompoundIdentifier(parts) => {
            if let Some(last) = parts.last() {
                out.push(last.clone());
            }
        }
        Expr::Unary { expr, .. }
        | Expr::Cast { expr, .. }
        | Expr::TryCast { expr, .. }
        | Expr::Convert { expr, .. }
        | Expr::Collate { expr, .. }
        | Expr::XmlValue { expr, .. }
        | Expr::IsNull { expr, .. } => collect_column_names(expr, out),
        Expr::Binary { left, right, .. }
        | Expr::Like {
            expr: left,
            pattern: right,
            ..
        } => {
            collect_column_names(left, out);
            collect_column_names(right, out);
        }
        Expr::Function { args, .. } => {
            for arg in args {
                collect_column_names(arg, out);
            }
        }
        Expr::GeographyPoint { lat, lon, srid } => {
            collect_column_names(lat, out);
            collect_column_names(lon, out);
            collect_column_names(srid, out);
        }
        Expr::MethodCall { receiver, args, .. } => {
            collect_column_names(receiver, out);
            for arg in args {
                collect_column_names(arg, out);
            }
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            collect_column_names(expr, out);
            collect_column_names(low, out);
            collect_column_names(high, out);
        }
        Expr::InList { expr, list, .. } => {
            collect_column_names(expr, out);
            for item in list {
                collect_column_names(item, out);
            }
        }
        Expr::Case {
            operand,
            conditions,
            else_result,
        } => {
            if let Some(operand) = operand {
                collect_column_names(operand, out);
            }
            for (when, then) in conditions {
                collect_column_names(when, out);
                collect_column_names(then, out);
            }
            if let Some(result) = else_result {
                collect_column_names(result, out);
            }
        }
        Expr::InSubquery { expr, .. } => collect_column_names(expr, out),
        Expr::Literal(_)
        | Expr::Variable(_)
        | Expr::Global(_)
        | Expr::Star
        | Expr::QualifiedWildcard(_)
        | Expr::Subquery(_)
        | Expr::Exists { .. }
        | Expr::NextValueFor(_) => {}
    }
}

fn expression_references(expr: &Expr, name: &str) -> bool {
    match expr {
        Expr::Subquery(query) => query_references(query, name),
        Expr::Exists { subquery, .. } => query_references(subquery, name),
        Expr::Unary { expr, .. }
        | Expr::IsNull { expr, .. }
        | Expr::Cast { expr, .. }
        | Expr::Collate { expr, .. }
        | Expr::XmlValue { expr, .. } => expression_references(expr, name),
        Expr::GeographyPoint { lat, lon, srid } => {
            expression_references(lat, name)
                || expression_references(lon, name)
                || expression_references(srid, name)
        }
        Expr::MethodCall { receiver, args, .. } => {
            expression_references(receiver, name)
                || args
                    .iter()
                    .any(|argument| expression_references(argument, name))
        }
        Expr::Binary { left, right, .. } => {
            expression_references(left, name) || expression_references(right, name)
        }
        Expr::Function { args, .. } => args.iter().any(|arg| expression_references(arg, name)),
        Expr::Between {
            expr, low, high, ..
        } => {
            expression_references(expr, name)
                || expression_references(low, name)
                || expression_references(high, name)
        }
        Expr::InList { expr, list, .. } => {
            expression_references(expr, name)
                || list.iter().any(|item| expression_references(item, name))
        }
        Expr::InSubquery { expr, subquery, .. } => {
            expression_references(expr, name) || query_references(subquery, name)
        }
        Expr::Like { expr, pattern, .. } => {
            expression_references(expr, name) || expression_references(pattern, name)
        }
        Expr::Case {
            operand,
            conditions,
            else_result,
        } => {
            operand
                .as_deref()
                .is_some_and(|operand| expression_references(operand, name))
                || conditions.iter().any(|(condition, result)| {
                    expression_references(condition, name) || expression_references(result, name)
                })
                || else_result
                    .as_deref()
                    .is_some_and(|result| expression_references(result, name))
        }
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// FOR XML PATH
// ---------------------------------------------------------------------------

/// Serialises a query's rows the way `FOR XML PATH` does: each row becomes the
/// concatenation of its columns, wrapped in the path element when one is
/// given. A column aliased `text()` contributes its value without a tag,
/// which is the corpus's string-aggregation idiom.
fn json_value(value: &SqlValue) -> serde_json::Value {
    use serde_json::Value as Json;
    match value {
        SqlValue::Null => Json::Null,
        SqlValue::Bit(value) => Json::Bool(*value),
        SqlValue::TinyInt(value) => Json::from(*value),
        SqlValue::SmallInt(value) => Json::from(*value),
        SqlValue::Int(value) => Json::from(*value),
        SqlValue::BigInt(value) => Json::from(*value),
        SqlValue::Decimal(value) => {
            serde_json::Number::from_f64(value.to_string().parse::<f64>().unwrap_or(0.0))
                .map_or_else(|| Json::String(value.to_string()), Json::Number)
        }
        SqlValue::Money(value) => serde_json::Number::from_f64(
            value.to_decimal().to_string().parse::<f64>().unwrap_or(0.0),
        )
        .map_or_else(|| Json::String(value.to_string()), Json::Number),
        SqlValue::Real(value) => {
            serde_json::Number::from_f64(f64::from(*value)).map_or(Json::Null, Json::Number)
        }
        SqlValue::Float(value) => {
            serde_json::Number::from_f64(*value).map_or(Json::Null, Json::Number)
        }
        SqlValue::String(text) | SqlValue::Xml(text) => Json::String(text.clone()),
        SqlValue::Binary(bytes) => Json::String(
            bytes
                .iter()
                .map(|byte| format!("{byte:02X}"))
                .collect::<String>(),
        ),
        SqlValue::Date(value) => Json::String(value.format("%Y-%m-%d").to_string()),
        SqlValue::Time(value) => Json::String(value.format("%H:%M:%S%.f").to_string()),
        SqlValue::DateTime(value) => Json::String(value.format("%Y-%m-%dT%H:%M:%S%.f").to_string()),
        SqlValue::Guid(value) => Json::String(value.to_string()),
        SqlValue::Geography { .. } => Json::String(value.to_display_string()),
    }
}

/// `FOR JSON PATH`: one JSON document with one object per row.
fn json_relation(
    relation: Relation,
    options: &crate::ir::ForJson,
) -> Result<Relation, EngineError> {
    use serde_json::Value as Json;
    let mut objects = Vec::with_capacity(relation.rows.len());
    for row in &relation.rows {
        let mut object = serde_json::Map::new();
        for (field, value) in relation.fields.iter().zip(row) {
            if value.is_null() && !options.include_null_values {
                continue;
            }
            object.insert(field.name.clone(), json_value(value));
        }
        objects.push(Json::Object(object));
    }
    let document = if options.without_array_wrapper {
        objects.into_iter().next().unwrap_or(Json::Null)
    } else {
        Json::Array(objects)
    };
    let mut text = document.to_string();
    if let Some(root) = &options.root {
        let mut wrapped = serde_json::Map::new();
        wrapped.insert(root.clone(), document);
        text = Json::Object(wrapped).to_string();
    }
    Ok(Relation {
        names: NameIndex::default(),
        fields: vec![Field {
            name: String::new(),
            qualifier: None,
            data_type: SqlType::NVarChar { length: MAX_LENGTH },
        }],
        rows: vec![vec![SqlValue::String(text)]],
    })
}

fn for_xml_relation(relation: Relation, for_xml: &ForXml) -> Result<Relation, EngineError> {
    let mut output = String::new();
    for row in &relation.rows {
        let mut row_xml = String::new();
        for (field, value) in relation.fields.iter().zip(row) {
            if value.is_null() {
                continue;
            }
            let text = escape_xml(&for_xml_text(value));
            // A column with no name, `*` or `text()` is inlined as text: the
            // `STUFF((SELECT ',' + x … FOR XML PATH('')), 1, 1, '')` idiom.
            if field.name.is_empty()
                || field.name == "*"
                || field.name.eq_ignore_ascii_case("text()")
            {
                row_xml.push_str(&text);
            } else {
                row_xml.push('<');
                row_xml.push_str(&field.name);
                row_xml.push('>');
                row_xml.push_str(&text);
                row_xml.push_str("</");
                row_xml.push_str(&field.name);
                row_xml.push('>');
            }
        }
        if for_xml.path.is_empty() {
            output.push_str(&row_xml);
        } else {
            output.push('<');
            output.push_str(&for_xml.path);
            output.push('>');
            output.push_str(&row_xml);
            output.push_str("</");
            output.push_str(&for_xml.path);
            output.push('>');
        }
    }
    Ok(Relation {
        names: NameIndex::default(),
        fields: vec![Field {
            name: String::new(),
            qualifier: None,
            data_type: SqlType::NVarChar { length: MAX_LENGTH },
        }],
        rows: vec![vec![SqlValue::String(output)]],
    })
}

/// The text `FOR XML` puts in an element for one value. Binary is base64, as
/// SQL Server renders it (a JPEG in a `varbinary` column comes back as its
/// base64 padding, not hex).
fn for_xml_text(value: &SqlValue) -> String {
    match value {
        SqlValue::Binary(bytes) => base64_encode(bytes),
        other => other.to_display_string(),
    }
}

fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut encoded = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let first = chunk[0];
        let second = chunk.get(1).copied().unwrap_or(0);
        let third = chunk.get(2).copied().unwrap_or(0);
        encoded.push(ALPHABET[usize::from(first >> 2)] as char);
        encoded.push(ALPHABET[usize::from(((first & 0b11) << 4) | (second >> 4))] as char);
        if chunk.len() > 1 {
            encoded.push(ALPHABET[usize::from(((second & 0b1111) << 2) | (third >> 6))] as char);
        } else {
            encoded.push('=');
        }
        if chunk.len() > 2 {
            encoded.push(ALPHABET[usize::from(third & 0b11_1111)] as char);
        } else {
            encoded.push('=');
        }
    }
    encoded
}
fn escape_xml(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            other => escaped.push(other),
        }
    }
    escaped
}

// ---------------------------------------------------------------------------
// Ordering, collation and row identity
// ---------------------------------------------------------------------------

fn compare_keys(order_by: &[OrderByExpr], left: &[SqlValue], right: &[SqlValue]) -> Ordering {
    for (index, order) in order_by.iter().enumerate() {
        let asc = order.asc.unwrap_or(true);
        let ordering = sort_cmp(
            left.get(index).unwrap_or(&SqlValue::Null),
            right.get(index).unwrap_or(&SqlValue::Null),
            asc,
            order.nulls_first,
            collation_of(&order.expr).unwrap_or_default(),
        );
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    Ordering::Equal
}

/// A total order for sorting, including the collation's treatment of strings.
fn sort_cmp(
    left: &SqlValue,
    right: &SqlValue,
    asc: bool,
    nulls_first: Option<bool>,
    collation: Collation,
) -> Ordering {
    if left.is_null() || right.is_null() {
        if left.is_null() && right.is_null() {
            return Ordering::Equal;
        }
        let first = nulls_first.unwrap_or(asc);
        return if left.is_null() == first {
            Ordering::Less
        } else {
            Ordering::Greater
        };
    }
    let ordering = value_order(left, right, collation);
    if asc { ordering } else { ordering.reverse() }
}

fn value_order(left: &SqlValue, right: &SqlValue, collation: Collation) -> Ordering {
    if (is_numeric_value(left) || is_numeric_value(right))
        && let (Some(left), Some(right)) = (numeric_to_decimal(left), numeric_to_decimal(right))
    {
        return left.cmp(&right);
    }
    if let (SqlValue::String(left), SqlValue::String(right)) = (left, right) {
        return collation.key(left).cmp(&collation.key(right));
    }
    if let (SqlValue::Date(left), SqlValue::Date(right)) = (left, right) {
        return left.cmp(right);
    }
    if let (SqlValue::Time(left), SqlValue::Time(right)) = (left, right) {
        return left.cmp(right);
    }
    if let (SqlValue::DateTime(left), SqlValue::DateTime(right)) = (left, right) {
        return left.cmp(right);
    }
    if let (SqlValue::Guid(left), SqlValue::Guid(right)) = (left, right) {
        return left.cmp(right);
    }
    if let (SqlValue::Binary(left), SqlValue::Binary(right)) = (left, right) {
        return left.cmp(right);
    }
    type_rank(left)
        .cmp(&type_rank(right))
        .then_with(|| left.to_display_string().cmp(&right.to_display_string()))
}

fn is_numeric_value(value: &SqlValue) -> bool {
    matches!(
        value,
        SqlValue::Bit(_)
            | SqlValue::TinyInt(_)
            | SqlValue::SmallInt(_)
            | SqlValue::Int(_)
            | SqlValue::BigInt(_)
            | SqlValue::Decimal(_)
            | SqlValue::Money(_)
            | SqlValue::Real(_)
            | SqlValue::Float(_)
    )
}

fn type_rank(value: &SqlValue) -> u8 {
    match value {
        SqlValue::Null => 0,
        SqlValue::Bit(_)
        | SqlValue::TinyInt(_)
        | SqlValue::SmallInt(_)
        | SqlValue::Int(_)
        | SqlValue::BigInt(_)
        | SqlValue::Decimal(_)
        | SqlValue::Money(_)
        | SqlValue::Real(_)
        | SqlValue::Float(_) => 1,
        SqlValue::String(_) => 2,
        SqlValue::Date(_) => 3,
        SqlValue::Time(_) => 4,
        SqlValue::DateTime(_) => 5,
        SqlValue::Guid(_) => 6,
        SqlValue::Binary(_) => 7,
        SqlValue::Xml(_) => 8,
        SqlValue::Geography { .. } => 9,
    }
}

fn compare_values(left: &SqlValue, right: &SqlValue) -> Option<Ordering> {
    compare_values_with(left, right, Collation::DEFAULT)
}

fn compare_values_with(
    left: &SqlValue,
    right: &SqlValue,
    collation: Collation,
) -> Option<Ordering> {
    if left.is_null() || right.is_null() {
        return None;
    }
    if (is_numeric_value(left) || is_numeric_value(right))
        && let (Some(left), Some(right)) = (numeric_to_decimal(left), numeric_to_decimal(right))
    {
        return Some(left.cmp(&right));
    }
    match (left, right) {
        (SqlValue::String(left), SqlValue::String(right)) => {
            Some(collation.key(left).cmp(&collation.key(right)))
        }
        (SqlValue::Xml(left), SqlValue::Xml(right)) => {
            Some(collation.key(left).cmp(&collation.key(right)))
        }
        (SqlValue::String(left), SqlValue::Xml(right))
        | (SqlValue::Xml(left), SqlValue::String(right)) => {
            Some(collation.key(left).cmp(&collation.key(right)))
        }
        (SqlValue::Date(left), SqlValue::Date(right)) => Some(left.cmp(right)),
        (SqlValue::Time(left), SqlValue::Time(right)) => Some(left.cmp(right)),
        (SqlValue::DateTime(left), SqlValue::DateTime(right)) => Some(left.cmp(right)),
        (SqlValue::Date(left), SqlValue::DateTime(right)) => {
            Some(left.and_hms_opt(0, 0, 0)?.cmp(right))
        }
        (SqlValue::DateTime(left), SqlValue::Date(right)) => {
            Some(left.cmp(&right.and_hms_opt(0, 0, 0)?))
        }
        // A string compared with a date/time converts to the date/time type,
        // which is how `CAST(d AS DATE) = '2033-05-20'` is written.
        (SqlValue::Date(left), SqlValue::String(right))
        | (SqlValue::String(right), SqlValue::Date(left)) => {
            parse_date(right).map(|right| left.cmp(&right))
        }
        (SqlValue::DateTime(left), SqlValue::String(right))
        | (SqlValue::String(right), SqlValue::DateTime(left)) => {
            parse_datetime(right).map(|right| left.cmp(&right))
        }
        (SqlValue::Time(left), SqlValue::String(right))
        | (SqlValue::String(right), SqlValue::Time(left)) => {
            crate::datetime::parse_time(right).map(|right| left.cmp(&right))
        }
        (SqlValue::Guid(left), SqlValue::Guid(right)) => Some(left.cmp(right)),
        (SqlValue::Binary(left), SqlValue::Binary(right)) => Some(left.cmp(right)),
        _ => None,
    }
}

/// The collation an expression is compared under: an explicit `COLLATE`,
/// otherwise the server default.
fn collation_of(expr: &Expr) -> Option<Collation> {
    match expr {
        Expr::Collate { collation, .. } => Some(*collation),
        _ => None,
    }
}

/// A comparison takes the left operand's explicit collation, then the right's.
fn binary_collation(left: &Expr, right: &Expr) -> Collation {
    collation_of(left)
        .or_else(|| collation_of(right))
        .unwrap_or_default()
}

/// SQL Server's default collation compares strings case-insensitively,
/// ignores trailing spaces and keeps accents significant.
fn collation_key(text: &str) -> Vec<u8> {
    Collation::DEFAULT.key(text)
}

fn row_key(row: &[SqlValue]) -> String {
    let mut key = String::new();
    for value in row {
        key.push_str(&value_key(value));
        key.push('\u{1e}');
    }
    key
}

pub(crate) fn value_key(value: &SqlValue) -> String {
    match value {
        SqlValue::Null => "n".to_owned(),
        SqlValue::String(text) | SqlValue::Xml(text) => {
            let bytes = collation_key(text);
            let mut key = String::with_capacity(2 + bytes.len() * 2);
            key.push_str("sa");
            for byte in bytes {
                use std::fmt::Write as _;
                let _ = write!(key, "{byte:02x}");
            }
            key
        }
        SqlValue::Binary(bytes) => {
            let mut key = String::with_capacity(1 + bytes.len() * 2);
            key.push('b');
            for byte in bytes {
                use std::fmt::Write as _;
                let _ = write!(key, "{byte:02x}");
            }
            key
        }
        SqlValue::Date(date) => format!("d{date}"),
        SqlValue::Time(time) => format!("t{time}"),
        SqlValue::DateTime(datetime) => format!("m{datetime}"),
        SqlValue::Guid(guid) => format!("g{guid}"),
        SqlValue::Geography { lat, lon, srid } => {
            format!("y{srid}:{lat:.10}:{lon:.10}")
        }
        other => {
            if let Some(decimal) = numeric_to_decimal(other) {
                // A normalised decimal is unique by mantissa and scale.
                let decimal = decimal.normalize();
                format!("x{}e{}", decimal.mantissa(), decimal.scale())
            } else {
                format!("?{}", other.to_display_string())
            }
        }
    }
}

/// Which side of a join an expression provably reads from.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Left,
    Right,
    Neither,
    Unknown,
}

/// The equality keys of an `ON` clause that can drive a hash join: the first
/// expression of each pair reads only the left relation, the second only the
/// right. Residual conjuncts are left to the per-candidate check.
fn equi_join_keys(
    constraint: &JoinConstraint,
    left: &Relation,
    right: &Relation,
) -> Option<Vec<(Expr, Expr)>> {
    let JoinConstraint::On(condition) = constraint else {
        return None;
    };
    let mut conjuncts = Vec::new();
    collect_conjuncts(condition, &mut conjuncts);
    let mut keys = Vec::new();
    for conjunct in conjuncts {
        let Expr::Binary {
            op: BinaryOp::Equal,
            left: first,
            right: second,
        } = conjunct
        else {
            continue;
        };
        // A per-expression `COLLATE` changes equality but not the hash key, so
        // such a key stays on the nested-loop path.
        if contains_collate(first) || contains_collate(second) {
            continue;
        }
        match (
            join_side(first, left, right),
            join_side(second, left, right),
        ) {
            (Side::Left, Side::Right) => keys.push(((**first).clone(), (**second).clone())),
            (Side::Right, Side::Left) => keys.push(((**second).clone(), (**first).clone())),
            _ => {}
        }
    }
    if keys.is_empty() { None } else { Some(keys) }
}

/// Whether a column of `data_type` and `value` compare without a type
/// conversion that changes their normalised key: both numbers, both strings,
/// or both dates.
fn same_family(data_type: SqlType, value: &SqlValue) -> bool {
    let numeric_type = matches!(
        data_type,
        SqlType::TinyInt
            | SqlType::SmallInt
            | SqlType::Int
            | SqlType::BigInt
            | SqlType::Decimal { .. }
            | SqlType::Money
            | SqlType::Bit
    );
    let string_type = matches!(
        data_type,
        SqlType::Char { .. }
            | SqlType::VarChar { .. }
            | SqlType::NChar { .. }
            | SqlType::NVarChar { .. }
    );
    let date_type = matches!(
        data_type,
        SqlType::Date | SqlType::DateTime | SqlType::DateTime2 { .. } | SqlType::SmallDateTime
    );
    match value {
        SqlValue::Null => true,
        SqlValue::TinyInt(_)
        | SqlValue::SmallInt(_)
        | SqlValue::Int(_)
        | SqlValue::BigInt(_)
        | SqlValue::Decimal(_)
        | SqlValue::Money(_)
        | SqlValue::Bit(_) => numeric_type,
        SqlValue::String(_) => string_type,
        SqlValue::Date(_) | SqlValue::DateTime(_) => date_type,
        _ => false,
    }
}

/// The names a `FROM` item exposes: aliases, or table names without schema.
/// The 8 KB pages `rows` rows of `table` fill, which is what SQL Server's
/// logical reads count. Row width is the average stored size of a sample of
/// the table's rows: SQL Server pages hold the data, not the declared maxima.
fn pages_for(table: &crate::catalog::Table, rows: usize) -> usize {
    const SAMPLE: usize = 32;
    let sample = table.rows.iter().take(SAMPLE);
    let sampled = table.rows.len().min(SAMPLE);
    let total: usize = sample
        .map(|row| {
            row.iter()
                .zip(&table.columns)
                .map(|(value, column)| {
                    let unicode = matches!(
                        column.data_type,
                        SqlType::NVarChar { .. } | SqlType::NChar { .. }
                    );
                    match data_length(value, unicode) {
                        SqlValue::Int(bytes) => usize::try_from(bytes).unwrap_or(0),
                        _ => 0,
                    }
                })
                .sum::<usize>()
        })
        .sum();
    // Row header, null bitmap and offset array; an empty table counts as one
    // narrow row.
    let width = total
        .checked_div(sampled)
        .map_or(64, |average| 9 + table.columns.len() / 4 + average);
    let per_page = (8060 / width.max(1)).max(1);
    rows.div_ceil(per_page).max(1)
}

/// Whether `column` is the first key column of the primary key or of an
/// index on `table`.
fn leads_an_index(table: &crate::catalog::Table, column: usize) -> bool {
    let name = &table.columns[column].name;
    let leads = |columns: &[String]| {
        columns
            .first()
            .is_some_and(|first| first.eq_ignore_ascii_case(name))
    };
    table
        .primary_key
        .as_ref()
        .is_some_and(|key| leads(&key.columns))
        || table.indexes.iter().any(|index| leads(&index.columns))
        || table.uniques.iter().any(|unique| leads(&unique.columns))
}

/// Logical reads of a full scan of `table`.
fn scan_pages(table: &crate::catalog::Table) -> usize {
    let pages = pages_for(table, table.rows.len());
    tracing::trace!(table = %table.name, rows = table.rows.len(), pages, "scan");
    pages
}

fn collect_from_names(item: &TableWithJoins, out: &mut Vec<String>) {
    fn factor(factor: &TableFactor, out: &mut Vec<String>) {
        match factor {
            TableFactor::Table { name, alias, .. } => {
                out.push(alias.clone().unwrap_or_else(|| {
                    name.rsplit_once('.')
                        .map_or(name.as_str(), |(_, object)| object)
                        .to_owned()
                }))
            }
            TableFactor::NestedJoin { table, alias } => {
                if let Some(alias) = alias {
                    out.push(alias.clone());
                }
                collect_from_names(table, out);
            }
            TableFactor::Derived { alias, .. }
            | TableFactor::Pivot { alias, .. }
            | TableFactor::Unpivot { alias, .. }
            | TableFactor::OpenJson { alias, .. }
            | TableFactor::StringSplit { alias, .. }
            | TableFactor::Values { alias, .. }
            | TableFactor::DmExecSqlText { alias, .. }
            | TableFactor::XmlNodes { alias, .. } => {
                if let Some(alias) = alias {
                    out.push(alias.clone());
                }
            }
        }
    }
    factor(&item.relation, out);
    for join in &item.joins {
        factor(&join.relation, out);
    }
}

fn contains_subquery(expr: &Expr) -> bool {
    match expr {
        Expr::Subquery(_) | Expr::Exists { .. } | Expr::InSubquery { .. } => true,
        Expr::Unary { expr, .. }
        | Expr::IsNull { expr, .. }
        | Expr::Cast { expr, .. }
        | Expr::TryCast { expr, .. }
        | Expr::Convert { expr, .. }
        | Expr::Collate { expr, .. }
        | Expr::XmlValue { expr, .. } => contains_subquery(expr),
        Expr::Binary { left, right, .. }
        | Expr::Like {
            expr: left,
            pattern: right,
            ..
        } => contains_subquery(left) || contains_subquery(right),
        Expr::Function { args, .. } => args.iter().any(contains_subquery),
        Expr::MethodCall { receiver, args, .. } => {
            contains_subquery(receiver) || args.iter().any(contains_subquery)
        }
        Expr::GeographyPoint { lat, lon, srid } => {
            contains_subquery(lat) || contains_subquery(lon) || contains_subquery(srid)
        }
        Expr::Between {
            expr, low, high, ..
        } => contains_subquery(expr) || contains_subquery(low) || contains_subquery(high),
        Expr::InList { expr, list, .. } => {
            contains_subquery(expr) || list.iter().any(contains_subquery)
        }
        Expr::Case {
            operand,
            conditions,
            else_result,
        } => {
            operand.as_deref().is_some_and(contains_subquery)
                || conditions
                    .iter()
                    .any(|(w, t)| contains_subquery(w) || contains_subquery(t))
                || else_result.as_deref().is_some_and(contains_subquery)
        }
        _ => false,
    }
}

fn from_is_decorrelatable(item: &TableWithJoins) -> bool {
    fn factor_ok(factor: &TableFactor) -> bool {
        match factor {
            TableFactor::Table { .. } => true,
            TableFactor::NestedJoin { table, .. } => from_is_decorrelatable(table),
            _ => false,
        }
    }
    if !factor_ok(&item.relation) {
        return false;
    }
    item.joins.iter().all(|join| {
        !matches!(
            join.operator,
            JoinOperator::CrossApply | JoinOperator::OuterApply
        ) && factor_ok(&join.relation)
    })
}

/// Whether `expr` contains a column qualified by a name outside `names`, the
/// `FROM` of the subquery it appears in: a reference to an outer row.
fn references_outer(expr: &Expr, names: &[String]) -> bool {
    match expr {
        Expr::CompoundIdentifier(parts) if parts.len() >= 2 => {
            let owner = &parts[parts.len() - 2];
            !names.iter().any(|name| name.eq_ignore_ascii_case(owner))
        }
        Expr::Unary { expr, .. }
        | Expr::IsNull { expr, .. }
        | Expr::Cast { expr, .. }
        | Expr::TryCast { expr, .. }
        | Expr::Convert { expr, .. }
        | Expr::Collate { expr, .. }
        | Expr::XmlValue { expr, .. } => references_outer(expr, names),
        Expr::Binary { left, right, .. }
        | Expr::Like {
            expr: left,
            pattern: right,
            ..
        } => references_outer(left, names) || references_outer(right, names),
        Expr::Function { args, .. } => args.iter().any(|arg| references_outer(arg, names)),
        Expr::MethodCall { receiver, args, .. } => {
            references_outer(receiver, names) || args.iter().any(|arg| references_outer(arg, names))
        }
        Expr::GeographyPoint { lat, lon, srid } => {
            references_outer(lat, names)
                || references_outer(lon, names)
                || references_outer(srid, names)
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            references_outer(expr, names)
                || references_outer(low, names)
                || references_outer(high, names)
        }
        Expr::InList { expr, list, .. } => {
            references_outer(expr, names) || list.iter().any(|item| references_outer(item, names))
        }
        Expr::Case {
            operand,
            conditions,
            else_result,
        } => {
            operand
                .as_deref()
                .is_some_and(|e| references_outer(e, names))
                || conditions
                    .iter()
                    .any(|(w, t)| references_outer(w, names) || references_outer(t, names))
                || else_result
                    .as_deref()
                    .is_some_and(|e| references_outer(e, names))
        }
        Expr::Subquery(_) | Expr::Exists { .. } | Expr::InSubquery { .. } => true,
        _ => false,
    }
}

/// Whether `expr` may reference a column of the inner `FROM` (`names`).
fn references_inner(expr: &Expr, names: &[String]) -> bool {
    match expr {
        Expr::Identifier(_) | Expr::Star | Expr::QualifiedWildcard(_) => true,
        Expr::CompoundIdentifier(parts) if parts.len() >= 2 => {
            let owner = &parts[parts.len() - 2];
            names.iter().any(|name| name.eq_ignore_ascii_case(owner))
        }
        Expr::Unary { expr, .. }
        | Expr::IsNull { expr, .. }
        | Expr::Cast { expr, .. }
        | Expr::TryCast { expr, .. }
        | Expr::Convert { expr, .. }
        | Expr::Collate { expr, .. }
        | Expr::XmlValue { expr, .. } => references_inner(expr, names),
        Expr::Binary { left, right, .. }
        | Expr::Like {
            expr: left,
            pattern: right,
            ..
        } => references_inner(left, names) || references_inner(right, names),
        Expr::Function { args, .. } => args.iter().any(|arg| references_inner(arg, names)),
        Expr::MethodCall { receiver, args, .. } => {
            references_inner(receiver, names) || args.iter().any(|arg| references_inner(arg, names))
        }
        Expr::GeographyPoint { lat, lon, srid } => {
            references_inner(lat, names)
                || references_inner(lon, names)
                || references_inner(srid, names)
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            references_inner(expr, names)
                || references_inner(low, names)
                || references_inner(high, names)
        }
        Expr::InList { expr, list, .. } => {
            references_inner(expr, names) || list.iter().any(|item| references_inner(item, names))
        }
        Expr::Case {
            operand,
            conditions,
            else_result,
        } => {
            operand
                .as_deref()
                .is_some_and(|e| references_inner(e, names))
                || conditions
                    .iter()
                    .any(|(w, t)| references_inner(w, names) || references_inner(t, names))
                || else_result
                    .as_deref()
                    .is_some_and(|e| references_inner(e, names))
        }
        Expr::Subquery(_) | Expr::Exists { .. } | Expr::InSubquery { .. } => true,
        _ => false,
    }
}

/// A short name for a `FROM` item in the profile.
fn factor_label(factor: &TableFactor) -> String {
    match factor {
        TableFactor::Table { name, alias, .. } => match alias {
            Some(alias) => format!("{name} {alias}"),
            None => name.clone(),
        },
        TableFactor::Derived { alias, .. } => format!("derived {}", alias.as_deref().unwrap_or("")),
        TableFactor::NestedJoin { alias, .. } => {
            format!("nested {}", alias.as_deref().unwrap_or(""))
        }
        _ => "other".to_owned(),
    }
}

/// A short name for a subquery in the profile: its first `FROM` item.
fn query_label(query: &Query) -> String {
    match &query.body {
        SetExpr::Select(select) => select.from.first().map_or_else(
            || "(no from)".to_owned(),
            |item| factor_label(&item.relation),
        ),
        _ => "(set operation)".to_owned(),
    }
}

/// The conjunction of `conjuncts`, `None` when there are none.
fn and_all(conjuncts: &[&Expr]) -> Option<Expr> {
    conjuncts
        .iter()
        .map(|conjunct| (*conjunct).clone())
        .reduce(|left, right| Expr::Binary {
            op: BinaryOp::And,
            left: Box::new(left),
            right: Box::new(right),
        })
}

fn collect_conjuncts<'a>(expr: &'a Expr, out: &mut Vec<&'a Expr>) {
    match expr {
        Expr::Binary {
            op: BinaryOp::And,
            left,
            right,
        } => {
            collect_conjuncts(left, out);
            collect_conjuncts(right, out);
        }
        other => out.push(other),
    }
}

fn join_side(expr: &Expr, left: &Relation, right: &Relation) -> Side {
    match expr {
        Expr::Literal(_) | Expr::Variable(_) | Expr::Global(_) | Expr::Identity { .. } => {
            Side::Neither
        }
        Expr::Identifier(name) => {
            side_from_counts(count_named(left, name), count_named(right, name))
        }
        Expr::CompoundIdentifier(parts) => match parts.as_slice() {
            [.., qualifier, name] => side_from_counts(
                count_qualified(left, qualifier, name),
                count_qualified(right, qualifier, name),
            ),
            _ => Side::Unknown,
        },
        Expr::Star | Expr::QualifiedWildcard(_) => Side::Unknown,
        Expr::Unary { expr, .. }
        | Expr::Cast { expr, .. }
        | Expr::TryCast { expr, .. }
        | Expr::Convert { expr, .. }
        | Expr::Collate { expr, .. }
        | Expr::XmlValue { expr, .. } => join_side(expr, left, right),
        Expr::Binary {
            left: first,
            right: second,
            ..
        } => combine_sides(
            join_side(first, left, right),
            join_side(second, left, right),
        ),
        Expr::IsNull { expr, .. } => join_side(expr, left, right),
        Expr::Function { args, over, .. } => {
            if over.is_some() {
                Side::Unknown
            } else {
                combine_sides_all(args.iter().map(|arg| join_side(arg, left, right)))
            }
        }
        Expr::GeographyPoint { lat, lon, srid } => combine_sides_all(
            [lat, lon, srid]
                .into_iter()
                .map(|part| join_side(part, left, right)),
        ),
        Expr::MethodCall { receiver, args, .. } => combine_sides_all(
            std::iter::once(receiver.as_ref())
                .chain(args.iter())
                .map(|part| join_side(part, left, right)),
        ),
        Expr::Between {
            expr, low, high, ..
        } => combine_sides_all(
            [expr, low, high]
                .into_iter()
                .map(|part| join_side(part, left, right)),
        ),
        Expr::InList { expr, list, .. } => combine_sides_all(
            std::iter::once(expr.as_ref())
                .chain(list.iter())
                .map(|part| join_side(part, left, right)),
        ),
        Expr::Like { expr, pattern, .. } => combine_sides(
            join_side(expr, left, right),
            join_side(pattern, left, right),
        ),
        Expr::Case {
            operand,
            conditions,
            else_result,
        } => combine_sides_all(
            operand
                .iter()
                .map(|part| join_side(part, left, right))
                .chain(
                    conditions
                        .iter()
                        .flat_map(|(when, then)| [when, then])
                        .map(|part| join_side(part, left, right)),
                )
                .chain(else_result.iter().map(|part| join_side(part, left, right))),
        ),
        // Subqueries can read coroutine state this classification cannot see.
        Expr::InSubquery { .. }
        | Expr::Subquery(_)
        | Expr::Exists { .. }
        | Expr::NextValueFor(_) => Side::Unknown,
    }
}

/// Whether every column reference in `expr` resolves against these relations.
/// A subquery is treated as unresolvable so its conjunct stays in `WHERE`.
fn resolves_over(expr: &Expr, relations: &[&Relation]) -> bool {
    match expr {
        Expr::Literal(_)
        | Expr::Variable(_)
        | Expr::Global(_)
        | Expr::Identity { .. }
        | Expr::NextValueFor(_)
        | Expr::Star
        | Expr::QualifiedWildcard(_) => true,
        Expr::Identifier(name) => {
            let matches: usize = relations
                .iter()
                .map(|relation| count_named(relation, name))
                .sum();
            matches == 1
        }
        Expr::CompoundIdentifier(parts) => match parts.as_slice() {
            [.., qualifier, name] => {
                let matches: usize = relations
                    .iter()
                    .map(|relation| count_qualified(relation, qualifier, name))
                    .sum();
                matches == 1
            }
            _ => false,
        },
        Expr::Unary { expr, .. }
        | Expr::Cast { expr, .. }
        | Expr::TryCast { expr, .. }
        | Expr::Convert { expr, .. }
        | Expr::Collate { expr, .. }
        | Expr::XmlValue { expr, .. }
        | Expr::IsNull { expr, .. } => resolves_over(expr, relations),
        Expr::Binary { left, right, .. } => {
            resolves_over(left, relations) && resolves_over(right, relations)
        }
        Expr::Function { args, .. } => args.iter().all(|arg| resolves_over(arg, relations)),
        Expr::GeographyPoint { lat, lon, srid } => {
            resolves_over(lat, relations)
                && resolves_over(lon, relations)
                && resolves_over(srid, relations)
        }
        Expr::MethodCall { receiver, args, .. } => {
            resolves_over(receiver, relations)
                && args.iter().all(|arg| resolves_over(arg, relations))
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            resolves_over(expr, relations)
                && resolves_over(low, relations)
                && resolves_over(high, relations)
        }
        Expr::InList { expr, list, .. } => {
            resolves_over(expr, relations) && list.iter().all(|item| resolves_over(item, relations))
        }
        Expr::Like { expr, pattern, .. } => {
            resolves_over(expr, relations) && resolves_over(pattern, relations)
        }
        Expr::Case {
            operand,
            conditions,
            else_result,
        } => {
            operand
                .as_deref()
                .is_none_or(|operand| resolves_over(operand, relations))
                && conditions.iter().all(|(when, then)| {
                    resolves_over(when, relations) && resolves_over(then, relations)
                })
                && else_result
                    .as_deref()
                    .is_none_or(|result| resolves_over(result, relations))
        }
        // A subquery may correlate with an outer relation this walk cannot
        // see; leave it in WHERE.
        Expr::Subquery(_) | Expr::Exists { .. } | Expr::InSubquery { .. } => false,
    }
}

fn side_from_counts(left_matches: usize, right_matches: usize) -> Side {
    match (left_matches, right_matches) {
        (1, 0) => Side::Left,
        (0, 1) => Side::Right,
        _ => Side::Unknown,
    }
}

fn combine_sides(left: Side, right: Side) -> Side {
    match (left, right) {
        (Side::Unknown, _) | (_, Side::Unknown) => Side::Unknown,
        (Side::Neither, other) | (other, Side::Neither) => other,
        (Side::Left, Side::Left) => Side::Left,
        (Side::Right, Side::Right) => Side::Right,
        (Side::Left, Side::Right) | (Side::Right, Side::Left) => Side::Unknown,
    }
}

fn combine_sides_all(sides: impl IntoIterator<Item = Side>) -> Side {
    sides.into_iter().fold(Side::Neither, combine_sides)
}

fn count_named(relation: &Relation, name: &str) -> usize {
    relation
        .fields
        .iter()
        .filter(|field| identifiers_equal(&field.name, name))
        .count()
}

fn count_qualified(relation: &Relation, qualifier: &str, name: &str) -> usize {
    relation
        .fields
        .iter()
        .filter(|field| {
            identifiers_equal(&field.name, name)
                && field
                    .qualifier
                    .as_deref()
                    .is_some_and(|field| identifiers_equal(field, qualifier))
        })
        .count()
}

fn contains_collate(expr: &Expr) -> bool {
    match expr {
        Expr::Identity { .. } | Expr::NextValueFor(_) => false,
        Expr::Collate { .. } => true,
        Expr::Unary { expr, .. }
        | Expr::Cast { expr, .. }
        | Expr::TryCast { expr, .. }
        | Expr::Convert { expr, .. }
        | Expr::XmlValue { expr, .. }
        | Expr::IsNull { expr, .. } => contains_collate(expr),
        Expr::Binary { left, right, .. }
        | Expr::Like {
            expr: left,
            pattern: right,
            ..
        } => contains_collate(left) || contains_collate(right),
        Expr::Function { args, .. } => args.iter().any(contains_collate),
        Expr::GeographyPoint { lat, lon, srid } => {
            contains_collate(lat) || contains_collate(lon) || contains_collate(srid)
        }
        Expr::MethodCall { receiver, args, .. } => {
            contains_collate(receiver) || args.iter().any(contains_collate)
        }
        Expr::Between {
            expr, low, high, ..
        } => contains_collate(expr) || contains_collate(low) || contains_collate(high),
        Expr::InList { expr, list, .. } => {
            contains_collate(expr) || list.iter().any(contains_collate)
        }
        Expr::Case {
            operand,
            conditions,
            else_result,
        } => {
            operand.as_deref().is_some_and(contains_collate)
                || conditions
                    .iter()
                    .any(|(when, then)| contains_collate(when) || contains_collate(then))
                || else_result.as_deref().is_some_and(contains_collate)
        }
        Expr::InSubquery { expr, .. } => contains_collate(expr),
        Expr::Literal(_)
        | Expr::Variable(_)
        | Expr::Global(_)
        | Expr::Identifier(_)
        | Expr::CompoundIdentifier(_)
        | Expr::Star
        | Expr::QualifiedWildcard(_)
        | Expr::Subquery(_)
        | Expr::Exists { .. } => false,
    }
}

/// Canonical hash key for one join value. It has to agree with
/// [`compare_values`]: numbers compare across widths, and a `date` equals the
/// `datetime` at midnight, so both spellings must hash to one key.
fn join_key_value(value: &SqlValue) -> Option<String> {
    match value {
        SqlValue::Null => None,
        SqlValue::Date(date) => date
            .and_hms_opt(0, 0, 0)
            .map(|datetime| value_key(&SqlValue::DateTime(datetime))),
        other => Some(value_key(other)),
    }
}

// ---------------------------------------------------------------------------
// String helpers shared with the statement evaluator
// ---------------------------------------------------------------------------

/// Compares two characters the way the default collation does: case folds,
/// accents stay significant.
fn same_character(left: char, right: char) -> bool {
    left == right || left.to_lowercase().eq(right.to_lowercase())
}

/// `REPLACE(text, find, replacement)`, matching under the default collation.
pub(crate) fn text_replace(text: &str, find: &str, replacement: &str) -> String {
    if find.is_empty() {
        return text.to_owned();
    }
    if find.is_ascii() && find.bytes().all(|b| !b.is_ascii_alphabetic()) {
        return if text.contains(find) {
            text.replace(find, replacement)
        } else {
            text.to_owned()
        };
    }
    let text: Vec<char> = text.chars().collect();
    let find: Vec<char> = find.chars().collect();
    let mut result = String::with_capacity(text.len());
    let mut index = 0;
    while index < text.len() {
        let matches = index + find.len() <= text.len()
            && find
                .iter()
                .enumerate()
                .all(|(offset, character)| same_character(text[index + offset], *character));
        if matches {
            result.push_str(replacement);
            index += find.len();
        } else {
            result.push(text[index]);
            index += 1;
        }
    }
    result
}

/// `STUFF(text, start, length, replacement)`: `None` when `start` is outside
/// the string, which SQL Server reports as `NULL`.
pub(crate) fn text_stuff(text: &str, start: i32, length: i32, replacement: &str) -> Option<String> {
    let characters: Vec<char> = text.chars().collect();
    let start = usize::try_from(start).ok()?;
    if start == 0 || start > characters.len() {
        return None;
    }
    let begin = start - 1;
    let removed = usize::try_from(length.max(0)).unwrap_or(usize::MAX);
    let end = begin.saturating_add(removed).min(characters.len());
    let mut result: String = characters[..begin].iter().collect();
    result.push_str(replacement);
    result.extend(&characters[end..]);
    Some(result)
}

/// The date part a `DATEADD`/`DATEDIFF`/`DATEPART` argument spells. It is a
/// bare word (`day`, `dd`), not an expression.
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

/// `REPLICATE(text, count)` and `SPACE(count)`.
pub(crate) fn text_repeat(text: &str, count: i32) -> String {
    let count = usize::try_from(count.max(0)).unwrap_or(0);
    text.repeat(count)
}

/// `CHAR(code)`: the character with that code point; `None` when the code is
/// outside 0..=255, which SQL Server reports as `NULL`.
pub(crate) fn char_from_code(code: i32) -> Option<String> {
    u8::try_from(code)
        .ok()
        .map(|byte| (byte as char).to_string())
}

/// `CHARINDEX(find, text, start)`: 1-based character position, 0 when absent.
pub(crate) fn text_charindex(find: &str, text: &str, start: i32) -> Option<i32> {
    let find: Vec<char> = find.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let start = usize::try_from(start).ok()?;
    let begin = start.max(1) - 1;
    if begin >= text.len() {
        return Some(0);
    }
    if find.is_empty() {
        return Some(i32::try_from(begin + 1).unwrap_or(i32::MAX));
    }
    for index in begin..text.len() {
        if index + find.len() > text.len() {
            break;
        }
        if find
            .iter()
            .enumerate()
            .all(|(offset, character)| same_character(text[index + offset], *character))
        {
            return Some(i32::try_from(index + 1).unwrap_or(i32::MAX));
        }
    }
    Some(0)
}

/// A set operation's `ORDER BY` names its columns the way the first branch's
/// select list does, so `ORDER BY t.c` sorts by the column that branch
/// projects as `t.c`. Such items become positions; others stay as written.
fn set_order_by(body: &SetExpr, order_by: &[OrderByExpr]) -> Vec<OrderByExpr> {
    let mut first = body;
    let projection = loop {
        match first {
            SetExpr::Select(select) => break &select.projection,
            SetExpr::SetOperation { left, .. } => first = left,
            SetExpr::Query(query) => first = &query.body,
        }
    };
    let same = |left: &Expr, right: &Expr| match (left, right) {
        (Expr::CompoundIdentifier(left), Expr::CompoundIdentifier(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|(left, right)| left.eq_ignore_ascii_case(right))
        }
        _ => left == right,
    };
    order_by
        .iter()
        .map(|order| {
            let position = matches!(order.expr, Expr::CompoundIdentifier(_))
                .then(|| {
                    projection
                        .iter()
                        .position(|item| same(&item.expr, &order.expr))
                })
                .flatten();
            match position {
                Some(index) => OrderByExpr {
                    expr: Expr::Literal(SqlValue::Int(
                        i32::try_from(index + 1).unwrap_or(i32::MAX),
                    )),
                    ..order.clone()
                },
                None => order.clone(),
            }
        })
        .collect()
}

fn ordinal(expr: &Expr) -> Option<usize> {
    match expr {
        Expr::Literal(SqlValue::Int(value)) if *value > 0 => usize::try_from(*value).ok(),
        Expr::Literal(SqlValue::BigInt(value)) if *value > 0 => usize::try_from(*value).ok(),
        _ => None,
    }
}

fn simple_identifier(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::Identifier(name) => Some(name),
        _ => None,
    }
}

fn output_label(expr: &Expr) -> String {
    match expr {
        Expr::Identifier(name) => name.clone(),
        Expr::CompoundIdentifier(parts) => parts.last().cloned().unwrap_or_default(),
        // An unaliased expression has no column name in SQL Server, which a
        // caller reading `result[0][""]` relies on (e.g. `SELECT 0` in a
        // critique procedure).
        _ => String::new(),
    }
}

fn qualifier_equals(field: &str, reference: &str) -> bool {
    identifiers_equal(field, reference)
        || reference
            .rsplit_once('.')
            .is_some_and(|(_, last)| identifiers_equal(field, last))
}

/// `normalize(left) == normalize(right)` without allocating.
fn identifiers_equal(left: &str, right: &str) -> bool {
    let bracket = |character: char| character == '[' || character == ']';
    let left = left.trim_matches(bracket);
    let right = right.trim_matches(bracket);
    if left.is_ascii() && right.is_ascii() {
        left.eq_ignore_ascii_case(right)
    } else {
        left.to_lowercase() == right.to_lowercase()
    }
}

fn between_with(
    value: &SqlValue,
    low: &SqlValue,
    high: &SqlValue,
    collation: Collation,
) -> Option<bool> {
    let lower = if value.is_null() || low.is_null() {
        None
    } else {
        compare_values_with(value, low, collation).map(|ordering| ordering != Ordering::Less)
    };
    let upper = if value.is_null() || high.is_null() {
        None
    } else {
        compare_values_with(value, high, collation).map(|ordering| ordering != Ordering::Greater)
    };
    match (lower, upper) {
        (Some(false), _) | (_, Some(false)) => Some(false),
        (Some(true), Some(true)) => Some(true),
        _ => None,
    }
}

fn like_matches(text: &str, pattern: &str, collation: Collation) -> bool {
    // Literal prefixes need no wildcard state or memo table.
    if let Some(prefix) = pattern.strip_suffix('%')
        && !prefix.contains(['%', '_', '['])
    {
        let mut chars = text.chars();
        return prefix.chars().all(|expected| {
            chars
                .next()
                .is_some_and(|actual| collation.chars_equal(actual, expected))
        });
    }
    let text: Vec<char> = text.chars().collect();
    let pattern: Vec<char> = pattern.chars().collect();
    let mut memo = HashMap::new();
    like_from(&text, &pattern, 0, 0, &mut memo, collation)
}

fn like_from(
    text: &[char],
    pattern: &[char],
    text_index: usize,
    pattern_index: usize,
    memo: &mut HashMap<(usize, usize), bool>,
    collation: Collation,
) -> bool {
    if let Some(result) = memo.get(&(text_index, pattern_index)) {
        return *result;
    }
    let result = match pattern.get(pattern_index) {
        None => text_index == text.len(),
        Some('%') => {
            like_from(
                text,
                pattern,
                text_index,
                pattern_index + 1,
                memo,
                collation,
            ) || (text_index < text.len()
                && like_from(
                    text,
                    pattern,
                    text_index + 1,
                    pattern_index,
                    memo,
                    collation,
                ))
        }
        Some('_') => {
            text_index < text.len()
                && like_from(
                    text,
                    pattern,
                    text_index + 1,
                    pattern_index + 1,
                    memo,
                    collation,
                )
        }
        Some('[') => {
            let mut close = pattern_index + 1;
            while close < pattern.len() && pattern[close] != ']' {
                close += 1;
            }
            if close >= pattern.len() || text_index >= text.len() {
                return false;
            }
            let mut class = &pattern[pattern_index + 1..close];
            let negated = class.first() == Some(&'^');
            if negated {
                class = &class[1..];
            }
            let matched = if class.len() == 3 && class[1] == '-' {
                let lower = class[0].to_ascii_uppercase();
                let upper = class[2].to_ascii_uppercase();
                let value = text[text_index].to_ascii_uppercase();
                lower <= value && value <= upper
            } else {
                class
                    .iter()
                    .any(|expected| collation.chars_equal(text[text_index], *expected))
            };
            (matched != negated)
                && like_from(text, pattern, text_index + 1, close + 1, memo, collation)
        }
        Some(&expected) => {
            text_index < text.len()
                && collation.chars_equal(text[text_index], expected)
                && like_from(
                    text,
                    pattern,
                    text_index + 1,
                    pattern_index + 1,
                    memo,
                    collation,
                )
        }
    };
    memo.insert((text_index, pattern_index), result);
    result
}

// ---------------------------------------------------------------------------
// Scalar helpers shared with the statement executor
// ---------------------------------------------------------------------------

pub(crate) fn int_of(value: &SqlValue) -> Option<i32> {
    numeric_to_i64(value).and_then(|number| i32::try_from(number).ok())
}

pub(crate) fn coerce(value: SqlValue, target: SqlType) -> Result<SqlValue, EngineError> {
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
        SqlType::Decimal { precision, scale } => {
            let decimal =
                numeric_to_decimal(&value).ok_or_else(|| conversion_error(&value, target))?;
            let rounded = decimal.round_dp(u32::from(scale));
            // numeric(p, s) holds p digits, s of them after the point.
            let integer_digits = u32::from(precision.saturating_sub(scale));
            // Beyond 28 integer digits the limit is past what a Decimal can
            // hold, so no representable value can overflow it.
            if integer_digits < 29 {
                let limit = (0..integer_digits).fold(Decimal::ONE, |limit, _| limit * Decimal::TEN);
                if rounded.abs() >= limit {
                    return Err(numeric_overflow_error(&value, target));
                }
            }
            Ok(SqlValue::Decimal(rounded))
        }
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
                SqlValue::Int(days) => Ok(SqlValue::DateTime(
                    NaiveDate::from_ymd_opt(1900, 1, 1)
                        .and_then(|date| {
                            date.checked_add_days(chrono::Days::new(u64::try_from(days).ok()?))
                        })
                        .and_then(|date| date.and_hms_opt(0, 0, 0))
                        .ok_or_else(|| conversion_error(&SqlValue::Int(days), target))?,
                )),
                // An integer counts days from 1900-01-01, as SQL Server converts it.
                SqlValue::TinyInt(days) => Ok(SqlValue::DateTime(
                    NaiveDate::from_ymd_opt(1900, 1, 1)
                        .and_then(|date| date.checked_add_days(chrono::Days::new(u64::from(days))))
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
            let converted = converted.map(|value| match (value, target) {
                (SqlValue::DateTime(datetime), SqlType::DateTime) => {
                    SqlValue::DateTime(crate::datetime::round_datetime(datetime))
                }
                (SqlValue::DateTime(datetime), SqlType::SmallDateTime) => {
                    SqlValue::DateTime(crate::datetime::round_smalldatetime(datetime))
                }
                (other, _) => other,
            });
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
            // `char(n)` is space padded on the way in; clients read the padding
            // back, and procedures compare padded values. Excess trailing
            // spaces are trimmed, as SQL Server's assignment is.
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
        SqlType::Geography => match &value {
            SqlValue::Geography { .. } => Ok(value),
            other => Err(conversion_error(other, target)),
        },
        SqlType::Binary { .. } | SqlType::VarBinary { .. } => match value {
            SqlValue::Binary(bytes) => Ok(SqlValue::Binary(bytes)),
            // SQL Server renders an integer as its big-endian bytes in the
            // width of its type: `CAST(1 AS varbinary(128))` is 0x00000001.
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

fn eval_binary_with(
    op: BinaryOp,
    left: SqlValue,
    right: SqlValue,
    collation: Collation,
) -> Result<SqlValue, EngineError> {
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
        | BinaryOp::GreaterOrEqual => compare(op, &left, &right, collation),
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
        | BinaryOp::Modulo => arithmetic(op, left, right),
    }
}

fn is_stringy(value: &SqlValue) -> bool {
    matches!(
        value,
        SqlValue::String(_) | SqlValue::Xml(_) | SqlValue::Guid(_)
    )
}

fn compare(
    op: BinaryOp,
    left: &SqlValue,
    right: &SqlValue,
    collation: Collation,
) -> Result<SqlValue, EngineError> {
    if left.is_null() || right.is_null() {
        return Ok(SqlValue::Null);
    }
    validate_numeric_string_compare(left, right)?;
    let Some(ordering) = compare_values_with(left, right, collation) else {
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

/// SQL Server data type precedence promotes a string operand to the numeric
/// operand's type when comparing them. Comparing an integer column against a
/// fractional or non-numeric string (e.g. `'1.5'` or `'abc'`) fails with
/// Msg 8114 / Msg 245 rather than returning false.
pub(crate) fn validate_numeric_string_compare(
    left: &SqlValue,
    right: &SqlValue,
) -> Result<(), EngineError> {
    let (num, text) = match (left, right) {
        (SqlValue::String(s), other) | (other, SqlValue::String(s)) if is_numeric_value(other) => {
            (other, s.as_str())
        }
        _ => return Ok(()),
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    match num {
        SqlValue::BigInt(_) if trimmed.parse::<i64>().is_err() => {
            return Err(EngineError::new(
                8114,
                16,
                5,
                "Error converting data type nvarchar to bigint.",
                1,
            ));
        }
        SqlValue::Int(_) if trimmed.parse::<i32>().is_err() => {
            return Err(EngineError::new(
                245,
                16,
                1,
                format!(
                    "Conversion failed when converting the nvarchar value '{text}' to data type int."
                ),
                1,
            ));
        }
        SqlValue::SmallInt(_) if trimmed.parse::<i16>().is_err() => {
            return Err(EngineError::new(
                245,
                16,
                1,
                format!(
                    "Conversion failed when converting the nvarchar value '{text}' to data type smallint."
                ),
                1,
            ));
        }
        SqlValue::TinyInt(_) if trimmed.parse::<u8>().is_err() => {
            return Err(EngineError::new(
                245,
                16,
                1,
                format!(
                    "Conversion failed when converting the nvarchar value '{text}' to data type tinyint."
                ),
                1,
            ));
        }
        SqlValue::Decimal(_) | SqlValue::Money(_) | SqlValue::Float(_) | SqlValue::Real(_)
            if trimmed.parse::<Decimal>().is_err() && trimmed.parse::<f64>().is_err() =>
        {
            return Err(EngineError::new(
                8114,
                16,
                5,
                "Error converting data type nvarchar to numeric.",
                1,
            ));
        }
        _ => {}
    }
    Ok(())
}

/// Precision and scale of an exact numeric operand, which SQL Server's
/// arithmetic result types are computed from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Shape {
    precision: u32,
    scale: u32,
}

/// The shape of a value whose declared type is unknown: integers take their
/// type's precision, a decimal the digits it holds.
pub(crate) fn value_shape(value: &SqlValue) -> Option<Shape> {
    let shape = |precision, scale| Some(Shape { precision, scale });
    match value {
        SqlValue::Bit(_) => shape(1, 0),
        SqlValue::TinyInt(_) => shape(3, 0),
        SqlValue::SmallInt(_) => shape(5, 0),
        SqlValue::Int(_) => shape(10, 0),
        SqlValue::BigInt(_) => shape(19, 0),
        SqlValue::Money(_) => shape(19, 4),
        SqlValue::Decimal(decimal) => {
            let digits =
                u32::try_from(decimal.mantissa().unsigned_abs().to_string().len()).unwrap_or(38);
            shape(digits.max(decimal.scale()).max(1), decimal.scale())
        }
        _ => None,
    }
}

fn type_shape(data_type: SqlType) -> Option<Shape> {
    let shape = |precision, scale| Some(Shape { precision, scale });
    match data_type {
        SqlType::Bit => shape(1, 0),
        SqlType::TinyInt => shape(3, 0),
        SqlType::SmallInt => shape(5, 0),
        SqlType::Int => shape(10, 0),
        SqlType::BigInt => shape(19, 0),
        SqlType::Money => shape(19, 4),
        SqlType::Decimal { precision, scale } => shape(u32::from(precision), u32::from(scale)),
        _ => None,
    }
}

/// SQL Server's result precision and scale for `left op right`, including
/// the reduction that keeps the integral part when precision exceeds 38.
pub(crate) fn result_shape(op: BinaryOp, left: Shape, right: Shape) -> Shape {
    let (p1, s1, p2, s2) = (left.precision, left.scale, right.precision, right.scale);
    let (precision, scale) = match op {
        BinaryOp::Add | BinaryOp::Subtract => {
            let scale = s1.max(s2);
            ((p1 - s1).max(p2 - s2) + scale + 1, scale)
        }
        BinaryOp::Multiply => (p1 + p2 + 1, s1 + s2),
        BinaryOp::Divide => {
            let scale = 6.max(s1 + p2 + 1);
            (p1 - s1 + s2 + scale, scale)
        }
        _ => {
            let scale = s1.max(s2);
            ((p1 - s1).min(p2 - s2) + scale, scale)
        }
    };
    if precision <= 38 {
        return Shape { precision, scale };
    }
    let integral = precision - scale;
    let scale = if integral < 32 {
        scale.min(38 - integral)
    } else {
        scale.min(6)
    };
    Shape {
        precision: 38,
        scale,
    }
}

/// Rounds an exact result to its SQL Server scale. Division truncates, as
/// SQL Server's does (`2.0 / 3` is `0.666666`).
pub(crate) fn fit_decimal(value: SqlValue, op: BinaryOp, shape: Shape) -> SqlValue {
    let SqlValue::Decimal(decimal) = value else {
        return value;
    };
    let scale = shape.scale.min(28);
    let strategy = if op == BinaryOp::Divide {
        rust_decimal::RoundingStrategy::ToZero
    } else {
        rust_decimal::RoundingStrategy::MidpointAwayFromZero
    };
    let mut fitted = decimal.round_dp_with_strategy(scale, strategy);
    fitted.rescale(scale);
    SqlValue::Decimal(fitted)
}

/// An integer operand and the rank of its type: tinyint, smallint, int,
/// bigint. `bit` takes part as an int.
fn integer_operand(value: &SqlValue) -> Option<(i128, u8)> {
    match value {
        SqlValue::TinyInt(number) => Some((i128::from(*number), 0)),
        SqlValue::SmallInt(number) => Some((i128::from(*number), 1)),
        SqlValue::Int(number) => Some((i128::from(*number), 2)),
        SqlValue::Bit(flag) => Some((i128::from(*flag), 2)),
        SqlValue::BigInt(number) => Some((i128::from(*number), 3)),
        _ => None,
    }
}

/// Arithmetic on two values with the exact result: integers stay integers
/// (division truncates, overflow is Msg 8115), floats stay floats, and any
/// other exact numeric becomes an unrounded decimal for [`fit_decimal`].
pub(crate) fn arithmetic_exact(
    op: BinaryOp,
    left: SqlValue,
    right: SqlValue,
) -> Result<SqlValue, EngineError> {
    if left.is_null() || right.is_null() {
        return Ok(SqlValue::Null);
    }
    if matches!(left, SqlValue::Float(_) | SqlValue::Real(_))
        || matches!(right, SqlValue::Float(_) | SqlValue::Real(_))
    {
        let left = numeric_to_f64(&left).ok_or_else(|| type_mismatch(&left))?;
        let right = numeric_to_f64(&right).ok_or_else(|| type_mismatch(&right))?;
        return Ok(SqlValue::Float(match op {
            BinaryOp::Add => left + right,
            BinaryOp::Subtract => left - right,
            BinaryOp::Multiply => left * right,
            BinaryOp::Divide => {
                if right == 0.0 {
                    return Err(divide_by_zero());
                }
                left / right
            }
            BinaryOp::Modulo => left % right,
            _ => unreachable!("arithmetic only receives arithmetic operators"),
        }));
    }
    if let (Some((left, left_rank)), Some((right, right_rank))) =
        (integer_operand(&left), integer_operand(&right))
    {
        let result = match op {
            BinaryOp::Add => left + right,
            BinaryOp::Subtract => left - right,
            BinaryOp::Multiply => left * right,
            BinaryOp::Divide | BinaryOp::Modulo if right == 0 => return Err(divide_by_zero()),
            BinaryOp::Divide => left / right,
            BinaryOp::Modulo => left % right,
            _ => unreachable!("arithmetic only receives arithmetic operators"),
        };
        let overflow = |name: &str| {
            EngineError::new(
                8115,
                16,
                2,
                format!("Arithmetic overflow error converting expression to data type {name}."),
                1,
            )
        };
        return match left_rank.max(right_rank) {
            0 => u8::try_from(result)
                .map(SqlValue::TinyInt)
                .map_err(|_| overflow("tinyint")),
            1 => i16::try_from(result)
                .map(SqlValue::SmallInt)
                .map_err(|_| overflow("smallint")),
            2 => i32::try_from(result)
                .map(SqlValue::Int)
                .map_err(|_| overflow("int")),
            _ => i64::try_from(result)
                .map(SqlValue::BigInt)
                .map_err(|_| overflow("bigint")),
        };
    }

    let left = numeric_to_decimal(&left).ok_or_else(|| type_mismatch(&left))?;
    let right = numeric_to_decimal(&right).ok_or_else(|| type_mismatch(&right))?;
    let result = match op {
        BinaryOp::Add => left.checked_add(right),
        BinaryOp::Subtract => left.checked_sub(right),
        BinaryOp::Multiply => left.checked_mul(right),
        BinaryOp::Divide => {
            if right.is_zero() {
                return Err(divide_by_zero());
            }
            left.checked_div(right)
        }
        BinaryOp::Modulo => {
            if right.is_zero() {
                return Err(divide_by_zero());
            }
            left.checked_rem(right)
        }
        _ => unreachable!("arithmetic only receives arithmetic operators"),
    };
    result.map(SqlValue::Decimal).ok_or_else(|| {
        EngineError::new(
            8115,
            16,
            2,
            "Arithmetic overflow error converting expression to data type numeric.",
            1,
        )
    })
}

/// Arithmetic when only the values are known: the result scale comes from
/// the operands' value shapes.
pub(crate) fn arithmetic(
    op: BinaryOp,
    left: SqlValue,
    right: SqlValue,
) -> Result<SqlValue, EngineError> {
    let shapes = value_shape(&left).zip(value_shape(&right));
    let result = arithmetic_exact(op, left, right)?;
    Ok(match shapes {
        Some((left, right)) => fit_decimal(result, op, result_shape(op, left, right)),
        None => result,
    })
}

/// `FLOOR`, `CEILING` and `SIGN` keep their argument's type, as SQL Server's
/// do; a decimal result keeps its scale.
fn rounding_function(name: &str, value: SqlValue) -> Result<SqlValue, EngineError> {
    let pick = |number: f64| match name {
        "FLOOR" => number.floor(),
        "CEILING" => number.ceil(),
        _ => number.signum() * f64::from(u8::from(number != 0.0)),
    };
    Ok(match value {
        SqlValue::Null => SqlValue::Null,
        SqlValue::TinyInt(_) | SqlValue::SmallInt(_) | SqlValue::Int(_) | SqlValue::BigInt(_)
            if name != "SIGN" =>
        {
            value
        }
        SqlValue::TinyInt(number) => SqlValue::TinyInt(u8::from(number != 0)),
        SqlValue::SmallInt(number) => SqlValue::SmallInt(number.signum()),
        SqlValue::Int(number) => SqlValue::Int(number.signum()),
        SqlValue::BigInt(number) => SqlValue::BigInt(number.signum()),
        SqlValue::Decimal(number) => SqlValue::Decimal(match name {
            "FLOOR" => number.floor(),
            "CEILING" => number.ceil(),
            _ => {
                let mut sign =
                    Decimal::from(i32::from(number.is_sign_positive() && !number.is_zero()))
                        - Decimal::from(i32::from(number.is_sign_negative() && !number.is_zero()));
                sign.rescale(number.scale());
                sign
            }
        }),
        SqlValue::Real(number) => SqlValue::Real(pick(f64::from(number)) as f32),
        SqlValue::Float(number) => SqlValue::Float(pick(number)),
        other => SqlValue::Float(pick(float_argument(&other)?)),
    })
}

fn float_argument(value: &SqlValue) -> Result<f64, EngineError> {
    numeric_to_f64(value)
        .or_else(|| match value {
            SqlValue::String(text) => text.trim().parse().ok(),
            _ => None,
        })
        .ok_or_else(|| conversion_error(value, SqlType::Float))
}

/// Msg 3623 for a result outside the float domain, as SQL Server reports
/// `LOG(0)` or `ACOS(2)`.
fn finite(number: f64) -> Result<SqlValue, EngineError> {
    if number.is_finite() {
        Ok(SqlValue::Float(number))
    } else {
        Err(EngineError::new(
            3623,
            16,
            1,
            "An invalid floating point operation occurred.",
            1,
        ))
    }
}

/// The float-valued math functions. `RADIANS` and `DEGREES` keep an exact
/// numeric argument's type, so `RADIANS(180)` is the int `3`.
fn float_function(name: &str, values: &[SqlValue]) -> Result<SqlValue, EngineError> {
    let first = values
        .first()
        .ok_or_else(|| EngineError::syntax(format!("{name} requires an argument"), 1))?;
    let x = float_argument(first)?;
    let result = match name {
        "EXP" => x.exp(),
        "LOG" => match values.get(1) {
            Some(base) => x.ln() / float_argument(base)?.ln(),
            None => x.ln(),
        },
        "LOG10" => x.log10(),
        "SIN" => x.sin(),
        "COS" => x.cos(),
        "TAN" => x.tan(),
        "COT" => 1.0 / x.tan(),
        "ASIN" => x.asin(),
        "ACOS" => x.acos(),
        "ATAN" => x.atan(),
        "ATN2" => {
            let second = values
                .get(1)
                .ok_or_else(|| EngineError::syntax("ATN2 requires two arguments", 1))?;
            x.atan2(float_argument(second)?)
        }
        "RADIANS" => x.to_radians(),
        _ => x.to_degrees(),
    };
    let result = finite(result)?;
    if matches!(name, "RADIANS" | "DEGREES") {
        return coerce(result, first.data_type().unwrap_or(SqlType::Float));
    }
    Ok(result)
}

/// `DATEFROMPARTS(y, m, d)` and `DATETIMEFROMPARTS(y, m, d, h, mi, s, ms)`.
/// Out-of-range parts are SQL Server's Msg 289.
fn date_from_parts(name: &str, parts: &[i32]) -> Result<SqlValue, EngineError> {
    let invalid = |type_name: &str| {
        EngineError::new(
            289,
            16,
            1,
            format!(
                "Cannot construct data type {type_name}, some of the arguments have values which are not valid."
            ),
            1,
        )
    };
    let part = |index: usize| parts.get(index).copied().unwrap_or(0);
    if name == "DATEFROMPARTS" {
        let date = u32::try_from(part(1))
            .ok()
            .zip(u32::try_from(part(2)).ok())
            .and_then(|(month, day)| NaiveDate::from_ymd_opt(part(0), month, day))
            .ok_or_else(|| invalid("date"))?;
        return Ok(SqlValue::Date(date));
    }
    let to_u32 = |index: usize| u32::try_from(part(index)).ok();
    let date = to_u32(1)
        .zip(to_u32(2))
        .and_then(|(month, day)| NaiveDate::from_ymd_opt(part(0), month, day));
    let time = to_u32(3)
        .zip(to_u32(4))
        .zip(to_u32(5))
        .zip(to_u32(6))
        .and_then(|(((hour, minute), second), milli)| {
            NaiveTime::from_hms_milli_opt(hour, minute, second, milli)
        });
    let value = date
        .zip(time)
        .map(|(date, time)| date.and_time(time))
        .ok_or_else(|| invalid("datetime"))?;
    coerce(SqlValue::DateTime(value), SqlType::DateTime)
}

/// `DATALENGTH`: the bytes a value occupies. Unicode strings take two bytes
/// per character; non-Unicode ones one, in the CP1252 code page.
pub(crate) fn data_length(value: &SqlValue, unicode: bool) -> SqlValue {
    let bytes = match value {
        SqlValue::Null => return SqlValue::Null,
        SqlValue::Binary(bytes) => bytes.len(),
        SqlValue::String(text) | SqlValue::Xml(text) => {
            let characters = text.chars().count();
            if unicode { characters * 2 } else { characters }
        }
        SqlValue::Bit(_) | SqlValue::TinyInt(_) => 1,
        SqlValue::SmallInt(_) => 2,
        SqlValue::Int(_) | SqlValue::Real(_) => 4,
        SqlValue::BigInt(_) | SqlValue::Float(_) | SqlValue::Money(_) | SqlValue::DateTime(_) => 8,
        SqlValue::Date(_) => 3,
        SqlValue::Time(_) => 5,
        SqlValue::Guid(_) => 16,
        SqlValue::Decimal(decimal) => match decimal.mantissa().unsigned_abs().to_string().len() {
            0..=9 => 5,
            10..=19 => 9,
            20..=28 => 13,
            _ => 17,
        },
        SqlValue::Geography { .. } => 22,
    };
    SqlValue::Int(i32::try_from(bytes).unwrap_or(i32::MAX))
}

/// `ROUND(value, length [, function])`. A negative length rounds to tens,
/// hundreds, and so on; a non-zero `function` truncates. The result keeps the
/// argument's type, and a decimal its scale, as SQL Server's does.
pub(crate) fn round_value(
    value: SqlValue,
    places: i32,
    truncate: bool,
) -> Result<SqlValue, EngineError> {
    if value.is_null() {
        return Ok(SqlValue::Null);
    }
    let decimal =
        numeric_to_decimal(&value).ok_or_else(|| conversion_error(&value, SqlType::Float))?;
    let strategy = if truncate {
        rust_decimal::RoundingStrategy::ToZero
    } else {
        rust_decimal::RoundingStrategy::MidpointAwayFromZero
    };
    let rounded = if places >= 0 {
        decimal.round_dp_with_strategy(u32::try_from(places.min(28)).unwrap_or(28), strategy)
    } else {
        let factor = Decimal::from_i128_with_scale(10_i128.pow(places.unsigned_abs().min(28)), 0);
        (decimal / factor).round_dp_with_strategy(0, strategy) * factor
    };
    let overflow = |name: &str| {
        EngineError::new(
            8115,
            16,
            2,
            format!("Arithmetic overflow error converting expression to data type {name}."),
            1,
        )
    };
    let integer = || i64::try_from(rounded.trunc().mantissa()).ok();
    Ok(match value {
        SqlValue::TinyInt(_) => SqlValue::TinyInt(
            integer()
                .and_then(|n| u8::try_from(n).ok())
                .ok_or_else(|| overflow("tinyint"))?,
        ),
        SqlValue::SmallInt(_) => SqlValue::SmallInt(
            integer()
                .and_then(|n| i16::try_from(n).ok())
                .ok_or_else(|| overflow("smallint"))?,
        ),
        SqlValue::Int(_) => SqlValue::Int(
            integer()
                .and_then(|n| i32::try_from(n).ok())
                .ok_or_else(|| overflow("int"))?,
        ),
        SqlValue::BigInt(_) => SqlValue::BigInt(integer().ok_or_else(|| overflow("bigint"))?),
        SqlValue::Float(_) => SqlValue::Float(rounded.to_string().parse::<f64>().unwrap_or(0.0)),
        SqlValue::Real(_) => SqlValue::Real(rounded.to_string().parse::<f32>().unwrap_or(0.0)),
        SqlValue::Decimal(original) => {
            let mut kept = rounded;
            kept.rescale(original.scale());
            SqlValue::Decimal(kept)
        }
        _ => SqlValue::Decimal(rounded),
    })
}

fn divide_by_zero() -> EngineError {
    EngineError::new(8134, 16, 1, "Divide by zero error encountered.", 1)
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

/// Msg 8115: the value does not fit the precision of its `numeric`/`decimal`
/// target. SQL Server reports the source type in the message.
fn numeric_overflow_error(value: &SqlValue, target: SqlType) -> EngineError {
    let name = |data_type: SqlType| match data_type {
        // SQL Server names both `decimal` and `numeric` as "numeric" here,
        // without the precision.
        SqlType::Decimal { .. } => "numeric".to_owned(),
        other => other.display_name().to_owned(),
    };
    let source = value.data_type().map_or_else(|| "NULL".to_owned(), name);
    EngineError::new(
        8115,
        16,
        1,
        format!(
            "Arithmetic overflow error converting {source} to data type {}.",
            name(target)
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

/// The only SRID noelle models. `geography` at any other SRID is reported as
/// not implemented rather than silently treated as 4326.
pub(crate) const SUPPORTED_GEOGRAPHY_SRID: u32 = 4326;

/// `GEOGRAPHY::Point(lat, lon, srid)`: lat and lon in decimal degrees.
///
/// A `NULL` argument makes the whole expression `NULL`, as with any scalar
/// function. Coordinate ranges are not validated: the corpus only reads
/// distances, and SQL Server's range error is a CLR exception noelle does not
/// reproduce.
pub(crate) fn geography_point(
    lat: SqlValue,
    lon: SqlValue,
    srid: SqlValue,
) -> Result<SqlValue, EngineError> {
    if lat.is_null() || lon.is_null() || srid.is_null() {
        return Ok(SqlValue::Null);
    }
    let latitude = numeric_to_f64(&lat).ok_or_else(|| geography_mismatch(&lat))?;
    let longitude = numeric_to_f64(&lon).ok_or_else(|| geography_mismatch(&lon))?;
    let srid = int_of(&srid)
        .and_then(|srid| u32::try_from(srid).ok())
        .ok_or_else(|| geography_mismatch(&srid))?;
    if srid != SUPPORTED_GEOGRAPHY_SRID {
        return Err(EngineError::unsupported(
            format!("geography at SRID {srid}"),
            1,
        ));
    }
    Ok(SqlValue::geography_point(latitude, longitude, srid))
}

/// Evaluates a T-SQL instance method on an already evaluated receiver.
pub(crate) fn eval_method(
    receiver: SqlValue,
    name: &str,
    args: Vec<SqlValue>,
) -> Result<SqlValue, EngineError> {
    match name.to_uppercase().as_str() {
        "STDISTANCE" => {
            let other = match args.as_slice() {
                [other] => other,
                _ => {
                    return Err(EngineError::new(
                        174,
                        15,
                        1,
                        "The STDistance method requires 1 argument.",
                        1,
                    ));
                }
            };
            if receiver.is_null() || other.is_null() {
                return Ok(SqlValue::Null);
            }
            let (_, _, left_srid) = receiver
                .as_geography()
                .ok_or_else(|| geography_mismatch(&receiver))?;
            let (_, _, right_srid) = other
                .as_geography()
                .ok_or_else(|| geography_mismatch(other))?;
            if left_srid != right_srid {
                return Err(EngineError::unsupported(
                    format!("STDistance between SRID {left_srid} and SRID {right_srid}"),
                    1,
                ));
            }
            let distance = receiver
                .geography_distance(other)
                .ok_or_else(|| geography_mismatch(other))?;
            Ok(SqlValue::Float(distance))
        }
        other => Err(EngineError::unsupported(format!("method {other}()"), 1)),
    }
}

fn geography_mismatch(value: &SqlValue) -> EngineError {
    EngineError::new(
        245,
        16,
        1,
        format!(
            "Conversion failed when converting the value '{}' to geography.",
            value.to_display_string()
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

/// `CAST`/`CONVERT` to a bounded string truncates instead of raising 2628,
/// which is the difference between a cast and a column assignment.
/// Whether a string literal is read as year-month-day by the session's date
/// format. `SET LANGUAGE Brazilian` (day-first) rejects `yyyy-mm-dd`, which is
/// why the application guards it with `TRY_CAST`.
fn datetime_literal_matches_session(ctx: &Ctx<'_>, value: &SqlValue) -> bool {
    let SqlValue::String(text) = value else {
        return true;
    };
    let text = text.trim();
    if text.contains('T') || text.contains('t') {
        return true;
    }
    let day_first = match ctx.session.options.get("dateformat") {
        Some(SqlValue::String(format)) => {
            matches!(format.to_lowercase().as_str(), "dmy" | "dym")
        }
        _ => ctx.session.options.get("language").is_some_and(|language| {
            let language = language.to_display_string().to_lowercase();
            language.contains("brazil") || language.contains("portug")
        }),
    };
    if !day_first {
        return true;
    }
    // `2026-10-13 …`, `2026/10/13`, or `2026.10.13` under day-first is read as
    // year 2026, day 10, month 13: invalid, so TRY_CAST yields NULL.
    let bytes = text.as_bytes();
    let year_first = bytes.len() >= 10
        && bytes[..4].iter().all(u8::is_ascii_digit)
        && matches!(bytes[4], b'-' | b'/' | b'.')
        && bytes[5..7].iter().all(u8::is_ascii_digit)
        && matches!(bytes[7], b'-' | b'/' | b'.')
        && bytes[8..10].iter().all(u8::is_ascii_digit);
    !year_first
}

fn is_temporal(data_type: SqlType) -> bool {
    matches!(
        data_type,
        SqlType::Date
            | SqlType::Time { .. }
            | SqlType::DateTime
            | SqlType::SmallDateTime
            | SqlType::DateTime2 { .. }
    )
}

pub(crate) fn truncate_cast(value: SqlValue, target: SqlType) -> SqlValue {
    let limit = match target {
        SqlType::Char { length } | SqlType::VarChar { length } => usize::from(length),
        SqlType::NChar { length } | SqlType::NVarChar { length } => usize::from(length),
        _ => return value,
    };
    if limit == usize::from(MAX_LENGTH) {
        return value;
    }
    match value {
        SqlValue::String(text) if text.chars().count() > limit => {
            SqlValue::String(text.chars().take(limit).collect())
        }
        other => other,
    }
}

/// `CONVERT`: cast first, then render with the style when one is given.
pub(crate) fn convert(
    value: SqlValue,
    target: SqlType,
    style: Option<i32>,
) -> Result<SqlValue, EngineError> {
    if let Some(style) = style
        && is_character(target)
        && !value.is_null()
        && let Some(text) = crate::datetime::format_with_style(&value, style)
    {
        return Ok(truncate_cast(SqlValue::String(text), target));
    }
    let cast = coerce(value, target)?;
    Ok(truncate_cast(cast, target))
}

fn is_character(target: SqlType) -> bool {
    matches!(
        target,
        SqlType::Char { .. }
            | SqlType::VarChar { .. }
            | SqlType::NChar { .. }
            | SqlType::NVarChar { .. }
    )
}

fn parse_date(text: &str) -> Option<NaiveDate> {
    crate::datetime::parse_date(text)
}

fn parse_datetime(text: &str) -> Option<NaiveDateTime> {
    crate::datetime::parse_timestamp(text)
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

    #[test]
    fn tally_limits_the_intermediate_product_but_ordered_windows_need_all_rows() {
        let database = Database::new("demo");
        let executor = QueryExecutor::new(&database);
        let session = Session::new("demo", "sa");
        let ctx = Ctx::root(&session);
        for (order, expected) in [
            ("(SELECT NULL)", 5),
            ("b.column_id", 10_000),
            ("(SELECT 1 WHERE b.column_id = 1)", 10_000),
        ] {
            let sql = format!(
                "SELECT TOP (5) ROW_NUMBER() OVER (ORDER BY {order}) AS n
                 FROM sys.all_columns a CROSS JOIN sys.all_columns b"
            );
            let statements = crate::frontend::parse_batch(&sql).unwrap();
            let crate::ir::Statement::Select(query) = &statements[0] else {
                panic!("expected SELECT")
            };
            let select = query.select().unwrap();
            let limit = executor
                .cross_join_top_limit(&ctx, select, &query.order_by)
                .unwrap();
            let (source, _) = executor
                .execute_from_with_predicate(&ctx, &select.from, None, limit)
                .unwrap();
            assert_eq!(source.rows.len(), expected);
        }
    }

    #[test]
    fn collation_compares_case_insensitively() {
        assert_eq!(collation_key("zebra"), collation_key("ZEBRA"));
        assert_eq!(collation_key("fiancée"), collation_key("FIANCÉE"));
        assert!(collation_key("apple") < collation_key("Zebra"));
    }

    #[test]
    fn collation_uses_cp1252_code_points() {
        // `Ü` is 0xDC in CP1252, after `Z` (0x5A): a Unicode code-point sort
        // gives the same answer, but the byte mapping is what proves CP1252.
        assert_eq!(noelle_types::collation::cp1252_byte('Ü'), Some(0xDC));
        assert_eq!(noelle_types::collation::cp1252_byte('€'), Some(0x80));
        assert!(collation_key("zebra") < collation_key("Über"));
        assert_eq!(collation_key("trailing   "), collation_key("trailing"));
    }

    #[test]
    fn null_never_equals_null() {
        assert_eq!(compare_values(&SqlValue::Null, &SqlValue::Null), None);
        assert_eq!(
            between_with(
                &SqlValue::Null,
                &SqlValue::Int(1),
                &SqlValue::Int(2),
                Collation::DEFAULT
            ),
            None
        );
    }

    #[test]
    fn arithmetic_type_follows_the_documented_promotion() {
        // int + int is int; the wider integer type wins.
        assert_eq!(arithmetic_type(SqlType::Int, SqlType::Int), SqlType::Int);
        assert_eq!(
            arithmetic_type(SqlType::SmallInt, SqlType::BigInt),
            SqlType::BigInt
        );
        // A decimal operand keeps its scale and wins over int, on either side.
        assert_eq!(
            arithmetic_type(
                SqlType::Decimal {
                    precision: 10,
                    scale: 2
                },
                SqlType::Int
            ),
            SqlType::Decimal {
                precision: 38,
                scale: 2
            }
        );
        assert_eq!(
            arithmetic_type(
                SqlType::Int,
                SqlType::Decimal {
                    precision: 10,
                    scale: 2
                }
            ),
            SqlType::Decimal {
                precision: 38,
                scale: 2
            }
        );
        // A floating operand wins over both.
        assert_eq!(
            arithmetic_type(SqlType::Float, SqlType::Int),
            SqlType::Float
        );
        assert_eq!(
            arithmetic_type(SqlType::Int, SqlType::Float),
            SqlType::Float
        );
    }

    #[test]
    fn isnull_and_coalesce_have_different_type_rules() {
        let options = [
            SqlType::VarChar { length: 10 },
            SqlType::Int,
            SqlType::Decimal {
                precision: 10,
                scale: 2,
            },
            SqlType::BigInt,
        ];
        // COALESCE applies data type precedence: decimal beats int, bigint
        // beats int, and a numeric argument beats varchar.
        assert_eq!(
            coalesce_type(options),
            SqlType::Decimal {
                precision: 10,
                scale: 2
            }
        );
        assert_eq!(
            coalesce_type([SqlType::VarChar { length: 10 }, SqlType::Int]),
            SqlType::Int
        );
        assert_eq!(
            coalesce_type([SqlType::Int, SqlType::BigInt]),
            SqlType::BigInt
        );
        // ISNULL keeps its first argument's type instead, which is why
        // `ISNULL(@varchar, 0)` yields the text '0'.
        assert_eq!(isnull_type(options), SqlType::VarChar { length: 10 });
        assert_eq!(
            isnull_type([
                SqlType::Int,
                SqlType::Decimal {
                    precision: 10,
                    scale: 2
                }
            ]),
            SqlType::Int
        );
    }
}
