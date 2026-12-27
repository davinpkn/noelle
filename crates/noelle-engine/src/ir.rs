//! noelle's own statement and expression tree.
//!
//! This is the only AST the executor sees. `frontend::sqlparser_adapter` lowers
//! `sqlparser` nodes into these types, and the T-SQL procedural constructs
//! (`IF`, `WHILE`, `TRY/CATCH`, `EXEC`, procedures) are built directly by
//! `frontend::procedural`. No `sqlparser` type appears here: its enums are
//! closed, so they cannot grow the T-SQL cases noelle needs.

use noelle_types::{Collation, SqlType, SqlValue};

/// One parsed statement.
#[derive(Debug, Clone, PartialEq)]
pub enum Statement {
    /// `SELECT …` with its query-level clauses.
    Select(Query),
    /// `SELECT @x = <expr> [, …] [FROM …]`: T-SQL assignment form. It produces
    /// no result set; the variables take the value of the last row.
    SelectAssign(SelectAssign),
    Insert(Insert),
    Update(Update),
    Delete(Delete),
    Merge(Box<Merge>),
    /// `TRUNCATE TABLE <table>`.
    Truncate(Truncate),
    /// `DROP TABLE [IF EXISTS] <table>`.
    DropTable {
        name: String,
        if_exists: bool,
    },
    CreateTable(CreateTable),
    CreateView(CreateView),
    CreateIndex(CreateIndex),
    DropIndex(DropIndex),
    CreateProcedure(Procedure),
    CreateFunction(Function),
    CreateTrigger(Trigger),
    CreateSequence(CreateSequence),
    AlterProcedure(Procedure),
    /// `ALTER TABLE <table> ADD <constraint>[, …]`.
    AlterTable(AlterTable),
    AlterTrigger(Trigger),
    AlterSequence(AlterSequence),
    Drop(Drop),
    /// `IF <condition> <statement> [ELSE <statement>]`.
    If {
        condition: Expr,
        then_branch: Vec<Statement>,
        else_branch: Vec<Statement>,
    },
    /// `WHILE <condition> <statement>`.
    While {
        condition: Expr,
        body: Vec<Statement>,
    },
    /// `BEGIN … END`.
    Block(Vec<Statement>),
    /// `BEGIN TRY … END TRY BEGIN CATCH … END CATCH`.
    TryCatch {
        try_block: Vec<Statement>,
        catch_block: Vec<Statement>,
    },
    Break,
    Continue,
    /// `WAITFOR DELAY '<delay>'`; `WAITFOR TIME` has no delay and returns
    /// immediately. The session loop waits with attention support; the
    /// executor's blocking sleep is the path used inside a procedure.
    WaitFor {
        delay: Option<std::time::Duration>,
    },

    /// `RETURN [<expr>]`.
    Return(Option<Expr>),
    Print(Expr),
    Raiserror {
        message: Expr,
        severity: Expr,
        state: Expr,
    },
    /// `THROW [<number>, <message>, <state>]`: a bare `THROW` rethrows the
    /// error a `CATCH` block caught.
    Throw(Option<(Expr, Expr, Expr)>),
    Declare {
        declarations: Vec<VariableDeclaration>,
    },
    /// `DECLARE @t TABLE (…)`: a table that lives in the session only.
    DeclareTable(TableVariable),
    /// `DECLARE <cursor> CURSOR [options] FOR <query>`.
    DeclareCursor {
        name: String,
        query: Box<Query>,
        /// `LOCAL`: scoped to the declaring batch, procedure or trigger.
        /// Without the option a cursor is `GLOBAL`, the database default.
        local: bool,
    },
    OpenCursor {
        name: String,
    },
    CloseCursor {
        name: String,
    },
    DeallocateCursor {
        name: String,
    },
    /// `FETCH NEXT FROM <cursor> [INTO @a, …]`.
    Fetch {
        cursor: String,
        into: Vec<String>,
    },
    Exec(ExecStatement),
    /// `EXEC (@sql)`: a batch assembled at run time.
    ExecDynamic {
        arguments: Vec<ExecArgument>,
    },
    /// `SET <option> ON|OFF`.
    SetOption {
        name: String,
        value: Expr,
    },
    /// `SET IDENTITY_INSERT <table> ON|OFF`: permits explicit values for the
    /// table's identity column.
    SetIdentityInsert {
        table: String,
        on: bool,
    },
    /// `DBCC CHECKIDENT (<table>[, RESEED[, <value>]])`.
    CheckIdent {
        table: String,
        /// `None` reports only; `Some(None)` resets to the declared seed;
        /// `Some(Some(value))` sets the current value.
        reseed: Option<Option<Expr>>,
    },
    /// `ALTER TABLE … [WITH CHECK|NOCHECK] CHECK|NOCHECK CONSTRAINT <name|ALL>`.
    SetConstraints {
        table: String,
        /// `None` is the `ALL` form.
        name: Option<String>,
        enabled: bool,
        /// `true` when `WITH CHECK` was explicitly requested to validate existing rows.
        with_check: bool,
    },
    /// `ENABLE|DISABLE TRIGGER <name|ALL> ON <table>`.
    SetTrigger {
        table: String,
        /// `None` for `ALL`.
        name: Option<String>,
        enable: bool,
    },
    /// `SET @variable = <expr>`.
    SetVariable {
        name: String,
        value: Expr,
    },
    Use(String),
    /// `BACKUP DATABASE <name> TO DISK = '<path>'`: the simulator keeps a
    /// catalog snapshot in memory instead of writing a file.
    BackupDatabase {
        database: String,
        path: String,
    },
    /// `RESTORE DATABASE <name> FROM DISK = '<path>'`: clones the snapshot a
    /// `BACKUP DATABASE` kept, reads native media, or loads a script.
    RestoreDatabase {
        database: String,
        path: String,
        replace: bool,
        moves: Vec<(String, String)>,
    },
    /// `RESTORE FILELISTONLY FROM DISK = '<path>'`: reports logical data and
    /// log file names for an in-memory backup or disk backup path.
    RestoreFileListOnly {
        path: String,
    },
    DropDatabase(String),
    /// `ALTER DATABASE <name> SET …`: toggles `ALLOW_SNAPSHOT_ISOLATION` and
    /// `READ_COMMITTED_SNAPSHOT`; other options (such as `SINGLE_USER`) are
    /// accepted and ignored.
    AlterDatabase {
        database: String,
        option: AlterDatabaseOption,
    },
    BeginTransaction,
    CommitTransaction,
    RollbackTransaction,
    /// `ROLLBACK TRANSACTION <savepoint>`: returns to the checkpoint and
    /// keeps the transaction open.
    RollbackSavepoint(String),
    /// `SAVE TRANSACTION <name>`: records a checkpoint.
    SaveTransaction(String),
    /// `KILL <spid>`: accepted and ignored; cancellation already happens
    /// through the ATTENTION packet.
    Kill(i32),
    /// `ALTER DATABASE SCOPED CONFIGURATION SET VERBOSE_TRUNCATION_WARNINGS`.
    /// Only this switch changes behaviour; other configuration is ignored.
    SetTruncationWarnings(bool),
    /// `ALTER DATABASE SCOPED CONFIGURATION …`: accepted and ignored. It only
    /// tunes diagnostics, which noelle fixes.
    NoOp,
    /// A `GO` boundary. It is not a statement; it tells the executor to reset
    /// batch-local state before the statements that follow.
    BatchSeparator,
}

/// Option toggled by `ALTER DATABASE <name> SET …`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlterDatabaseOption {
    AllowSnapshotIsolation(bool),
    ReadCommittedSnapshot(bool),
    Other,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VariableDeclaration {
    pub name: String,
    pub data_type: SqlType,
    pub initial: Option<Expr>,
}

/// `DECLARE @t TABLE (…)`.
///
/// The column list is the shape `CREATE TABLE` accepts, but the object lives
/// in the session and is dropped at the batch boundary, so no schema is kept.
#[derive(Debug, Clone, PartialEq)]
pub struct TableVariable {
    /// The name without the leading `@`.
    pub name: String,
    pub columns: Vec<ColumnDefinition>,
    pub constraints: Vec<TableConstraint>,
}

/// A procedure definition, including its already-parsed body.
#[derive(Debug, Clone, PartialEq)]
pub struct Procedure {
    pub schema: Option<String>,
    pub name: String,
    pub parameters: Vec<Parameter>,
    pub body: Vec<Statement>,
}

impl Procedure {
    /// `schema.name`, or just `name` for an unqualified procedure.
    #[must_use]
    pub fn qualified_name(&self) -> String {
        match &self.schema {
            Some(schema) => format!("{schema}.{}", self.name),
            None => self.name.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Parameter {
    /// Parameter name without the leading `@`.
    pub name: String,
    pub data_type: SqlType,
    pub output: bool,
    pub default: Option<Expr>,
    /// `@p <table type> READONLY`: the argument is a table, not a scalar.
    pub table: bool,
}

/// `EXEC [@rc =] proc [@p = value [OUTPUT], …]`.
#[derive(Debug, Clone, PartialEq)]
pub struct ExecStatement {
    pub procedure: String,
    /// Return variable without the leading `@`.
    pub return_variable: Option<String>,
    pub arguments: Vec<ExecArgument>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ExecArgument {
    /// Parameter name without the leading `@`, when the caller named it.
    pub name: Option<String>,
    pub value: ExecArgumentValue,
    pub output: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ExecArgumentValue {
    Expr(Expr),
    /// The `DEFAULT` keyword, meaning "use the declared default".
    Default,
}

/// A `SELECT` statement. `ORDER BY` lives on [`Query`] because SQL Server
/// evaluates it after the select list.
#[derive(Debug, Clone, PartialEq)]
pub struct Query {
    pub with: Vec<Cte>,
    pub body: SetExpr,
    pub order_by: Vec<OrderByExpr>,
    /// `OFFSET <n> ROWS`, applied after the ordering.
    pub offset: Option<Expr>,
    /// `FETCH NEXT <n> ROWS ONLY`, applied after the offset.
    pub fetch: Option<Fetch>,
    /// `FOR XML PATH(… )`, which collapses the rows into one string.
    pub for_xml: Option<ForXml>,
    /// `FOR JSON PATH|AUTO`, which produces one JSON document string.
    pub for_json: Option<ForJson>,
    /// T-SQL `OPTION (...)` hints. `RECOMPILE` is accepted and discarded, so
    /// this list is empty for wave 1.
    pub hints: Vec<String>,
}

/// The `FOR XML PATH` form noelle implements. The corpus uses it as a string
/// aggregator (`SELECT … FOR XML PATH('')`), so only the row serialisation is
/// modelled; `RAW`/`AUTO`/`EXPLICIT` stay unsupported.
#[derive(Debug, Clone, PartialEq)]
pub struct ForXml {
    /// The element that wraps each row; empty means "concatenate only".
    pub path: String,
}

/// `FOR JSON PATH` options noelle models. `PATH` and `AUTO` both serialise
/// the projected rows; AUTO's nesting rules are not implemented.
#[derive(Debug, Clone, PartialEq)]
pub struct ForJson {
    pub include_null_values: bool,
    pub without_array_wrapper: bool,
    pub root: Option<String>,
}

impl Query {
    /// The select block when the body is a single `SELECT` rather than a set
    /// operation, which is the common case.
    #[must_use]
    pub fn select(&self) -> Option<&Select> {
        match &self.body {
            SetExpr::Select(select) => Some(select),
            SetExpr::Query(query) => query.select(),
            SetExpr::SetOperation { .. } => None,
        }
    }
}

/// A T-SQL variable-assignment select. `query` carries the source rows and
/// one projected column per assignment, in `targets` order.
#[derive(Debug, Clone, PartialEq)]
pub struct SelectAssign {
    /// Variable names without the leading `@`.
    pub targets: Vec<String>,
    pub query: Query,
}

/// A query body: one select block or a set operation over two of them.
#[derive(Debug, Clone, PartialEq)]
pub enum SetExpr {
    Select(Box<Select>),
    /// A parenthesised query with its own `ORDER BY` and `WITH` clause.
    Query(Box<Query>),
    SetOperation {
        op: SetOperator,
        /// `ALL` keeps duplicates; the default removes them.
        all: bool,
        left: Box<SetExpr>,
        right: Box<SetExpr>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetOperator {
    Union,
    Intersect,
    Except,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Cte {
    pub name: String,
    pub columns: Vec<String>,
    pub query: Box<Query>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Select {
    pub distinct: bool,
    pub top: Option<Top>,
    pub projection: Vec<SelectItem>,
    pub from: Vec<TableWithJoins>,
    pub selection: Option<Expr>,
    pub group_by: Vec<Expr>,
    pub having: Option<Expr>,
    /// `SELECT … INTO <table>`.
    pub into: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Top {
    pub quantity: Expr,
    pub percent: bool,
    pub with_ties: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SelectItem {
    pub expr: Expr,
    pub alias: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Fetch {
    pub quantity: Option<Expr>,
    pub percent: bool,
    pub with_ties: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OrderByExpr {
    pub expr: Expr,
    /// `Some(true)` for `ASC`, `Some(false)` for `DESC`, `None` when omitted.
    pub asc: Option<bool>,
    pub nulls_first: Option<bool>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TableWithJoins {
    pub relation: TableFactor,
    pub joins: Vec<Join>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TableFactor {
    Table {
        name: String,
        alias: Option<String>,
        hints: Vec<String>,
    },
    Derived {
        query: Box<Query>,
        alias: Option<String>,
        /// `(SELECT …) AS alias(column, …)`: names the projected columns.
        columns: Vec<String>,
    },
    NestedJoin {
        table: Box<TableWithJoins>,
        alias: Option<String>,
    },
    /// `source PIVOT (aggregate FOR column IN (value, …)) [AS alias]`.
    ///
    /// The pivot column's values become output columns; the remaining source
    /// columns are the grouping key.
    Pivot {
        source: Box<TableFactor>,
        /// The aggregate function name, e.g. `SUM`.
        function: String,
        /// Its argument; `None` for `COUNT(*)`.
        argument: Option<Box<Expr>>,
        /// The column whose values name the new columns.
        value_column: String,
        /// The pivot values with the output column name for each.
        values: Vec<(SqlValue, String)>,
        alias: Option<String>,
    },
    /// `source UNPIVOT (value_col FOR name_col IN (col1, col2, …)) [AS alias]`.
    ///
    /// Turns each listed source column into a row with `(value_col, name_col)`,
    /// omitting rows where the unpivoted value is `NULL` unless `include_nulls`
    /// is set.
    Unpivot {
        source: Box<TableFactor>,
        value_column: String,
        name_column: String,
        /// `(source_column_name, output_label)` pairs.
        columns: Vec<(String, String)>,
        include_nulls: bool,
        alias: Option<String>,
    },
    /// `OPENJSON(json [, path]) [WITH (column type 'path', …)] [AS alias]`.
    OpenJson {
        json: Expr,
        path: Option<String>,
        columns: Vec<OpenJsonColumn>,
        alias: Option<String>,
    },
    /// `STRING_SPLIT(value, separator) [AS alias]`: one row per piece.
    StringSplit {
        value: Expr,
        separator: Expr,
        alias: Option<String>,
    },
    /// `(VALUES (…), …) [AS alias(column, …)]`: an inline table.
    Values {
        rows: Vec<Vec<Expr>>,
        alias: Option<String>,
        columns: Vec<String>,
    },
    /// `sys.dm_exec_sql_text(sql_handle) [AS alias]`: the batch text of an
    /// active request. Only the `text` column is meaningful here.
    DmExecSqlText { handle: Expr, alias: Option<String> },
    /// `expr.nodes('/path') [AS alias(column)]`: one row per matched element.
    /// The method lives in `FROM` because that is the only place SQL Server
    /// allows it to appear.
    XmlNodes {
        expr: Expr,
        path: String,
        alias: Option<String>,
        column: Option<String>,
    },
}

/// One column of an `OPENJSON … WITH` clause.
#[derive(Debug, Clone, PartialEq)]
pub struct OpenJsonColumn {
    pub name: String,
    pub path: Option<String>,
    pub data_type: SqlType,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Join {
    pub relation: TableFactor,
    pub operator: JoinOperator,
}

#[derive(Debug, Clone, PartialEq)]
pub enum JoinOperator {
    Inner(JoinConstraint),
    Left(JoinConstraint),
    Right(JoinConstraint),
    Full(JoinConstraint),
    Cross,
    CrossApply,
    OuterApply,
}

#[derive(Debug, Clone, PartialEq)]
pub enum JoinConstraint {
    On(Expr),
    Using(Vec<String>),
    None,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Insert {
    pub table: String,
    pub columns: Vec<String>,
    pub source: InsertSource,
    /// `OUTPUT` items, empty when the statement has no `OUTPUT` clause.
    pub output: Vec<SelectItem>,
    /// `OUTPUT … INTO @table`: the rows go to this table variable instead of
    /// being returned to the client.
    pub output_into: Option<String>,
}

/// `TRUNCATE TABLE <table>`.
#[derive(Debug, Clone, PartialEq)]
pub struct Truncate {
    pub table: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum InsertSource {
    Values(Vec<Vec<Expr>>),
    Query(Box<Query>),
    /// `INSERT … EXEC <procedure>`: the first result set the procedure
    /// produces supplies the rows.
    Exec(Box<ExecStatement>),
    /// `INSERT … EXEC (<dynamic SQL>)`: the batch's first result set supplies
    /// the rows.
    ExecDynamic(Vec<ExecArgument>),
    DefaultValues,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Update {
    pub table: String,
    pub assignments: Vec<Assignment>,
    pub selection: Option<Expr>,
    /// `OUTPUT` items, empty when the statement has no `OUTPUT` clause.
    pub output: Vec<SelectItem>,
    /// `UPDATE … FROM …`: the joined sources the predicate and assignments see.
    pub from: Vec<TableWithJoins>,
    /// `UPDATE TOP (n) …`: at most this many rows change.
    pub limit: Option<Expr>,
    /// `WITH … UPDATE`: the CTEs the target's sources may name.
    pub with: Vec<Cte>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Assignment {
    pub target: String,
    pub value: Expr,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Delete {
    pub table: String,
    pub selection: Option<Expr>,
    /// `OUTPUT` items, empty when the statement has no `OUTPUT` clause.
    pub output: Vec<SelectItem>,
    /// `DELETE TOP (n) …`: at most this many rows are removed.
    pub limit: Option<Expr>,
    /// `DELETE [alias] FROM <sources>`: the joined sources whose rows decide
    /// which target rows go. Empty for an ordinary `DELETE FROM <table>`.
    pub from: Vec<TableWithJoins>,
    /// The target's qualifier inside `from` (its alias, or its bare name).
    pub qualifier: Option<String>,
    /// `WITH … DELETE`: the CTEs the target's sources may name.
    pub with: Vec<Cte>,
}

/// `MERGE [TOP (n)] [INTO] <target> [[AS] t] USING <source> [[AS] s] ON <condition> ...`
#[derive(Debug, Clone, PartialEq)]
pub struct Merge {
    pub with: Vec<Cte>,
    pub limit: Option<Expr>,
    pub target: String,
    pub target_alias: Option<String>,
    pub source: TableWithJoins,
    pub on: Expr,
    pub clauses: Vec<MergeClause>,
    pub output: Vec<SelectItem>,
    pub output_into: Option<String>,
    pub output_into_columns: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MergeClause {
    pub kind: MergeClauseKind,
    pub predicate: Option<Expr>,
    pub action: MergeAction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeClauseKind {
    Matched,
    NotMatchedByTarget,
    NotMatchedBySource,
}

#[derive(Debug, Clone, PartialEq)]
pub enum MergeAction {
    Update(Vec<Assignment>),
    Delete,
    Insert {
        columns: Vec<String>,
        /// `None` for `DEFAULT VALUES`.
        values: Option<Vec<Expr>>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreateTable {
    pub name: String,
    pub temporary: bool,
    pub columns: Vec<ColumnDefinition>,
    pub constraints: Vec<TableConstraint>,
}

/// `CREATE [OR ALTER] TRIGGER <name> ON <table|view> {AFTER|FOR|INSTEAD OF}
/// {INSERT|UPDATE|DELETE} AS <body>`.
#[derive(Debug, Clone, PartialEq)]
pub struct Trigger {
    pub schema: Option<String>,
    pub name: String,
    /// The table the trigger is declared on, as written.
    pub table: String,
    pub timing: TriggerTiming,
    pub insert: bool,
    pub update: bool,
    pub delete: bool,
    pub body: Vec<Statement>,
}

impl Trigger {
    /// `schema.name`, or just `name` for an unqualified trigger.
    #[must_use]
    pub fn qualified_name(&self) -> String {
        match &self.schema {
            Some(schema) => format!("{schema}.{}", self.name),
            None => self.name.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerTiming {
    /// `AFTER` or its `FOR` synonym.
    After,
    /// `INSTEAD OF`: replaces the base DML mutation on a table or view.
    InsteadOf,
}

/// `ALTER TABLE <table> [WITH CHECK|NOCHECK] ADD|DROP …`.
#[derive(Debug, Clone, PartialEq)]
pub struct AlterTable {
    pub table: String,
    /// Columns added by `ALTER TABLE … ADD <column definition>`.
    pub columns: Vec<ColumnDefinition>,
    /// Columns modified by `ALTER TABLE … ALTER COLUMN <name> <type> [NULL|NOT NULL]`.
    pub alter_columns: Vec<AlterColumn>,
    pub constraints: Vec<TableConstraint>,
    /// `ALTER TABLE … ADD CONSTRAINT <name> DEFAULT <value> FOR <column>`.
    pub defaults: Vec<DefaultConstraint>,
    /// `ALTER TABLE … DROP CONSTRAINT|COLUMN`.
    pub drops: Vec<AlterTableDrop>,
    /// Whether newly added constraints should validate existing rows (`true` by
    /// default and for `WITH CHECK`; `false` for `WITH NOCHECK`).
    pub with_check: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlterColumn {
    pub name: String,
    pub data_type: SqlType,
    pub nullable: Option<bool>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DefaultConstraint {
    pub name: String,
    pub column: String,
    pub value: Expr,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AlterTableDrop {
    Constraint(String),
    Column { name: String, if_exists: bool },
}

/// `CREATE [OR ALTER] VIEW <name> [(columns)] AS <query>`.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateView {
    pub name: String,
    pub columns: Vec<String>,
    pub query: Query,
    /// `CREATE OR ALTER VIEW`, which replaces an existing definition.
    pub or_alter: bool,
}

/// `CREATE [UNIQUE] INDEX <name> ON <table> (columns) [INCLUDE (columns)]`.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateIndex {
    pub name: String,
    pub table: String,
    pub columns: Vec<String>,
    /// Covering columns. They are part of the index shape but not its key.
    pub include: Vec<String>,
    pub unique: bool,
    /// `CREATE INDEX … WHERE <predicate>`: a filtered index. The predicate is
    /// catalog metadata; the simulator stores every row in one table.
    pub filter: Option<Expr>,
}

/// `DROP INDEX <name> ON <table>`.
#[derive(Debug, Clone, PartialEq)]
pub struct DropIndex {
    pub name: String,
    pub table: String,
    pub if_exists: bool,
}

/// `DROP TABLE|VIEW|PROCEDURE|FUNCTION <name>`.
#[derive(Debug, Clone, PartialEq)]
pub struct Drop {
    pub object: DropObject,
    pub if_exists: bool,
    pub names: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropObject {
    Table,
    View,
    Procedure,
    Function,
    Trigger,
    Sequence,
}

/// `CREATE SEQUENCE [schema.]name [AS <int_type>] [START WITH n] …`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateSequence {
    pub name: String,
    pub data_type: Option<SqlType>,
    pub start_with: Option<i128>,
    pub increment_by: Option<i128>,
    /// `None`: omitted; `Some(None)`: `NO MINVALUE`; `Some(Some(n))`: `MINVALUE n`.
    pub min_value: Option<Option<i128>>,
    /// `None`: omitted; `Some(None)`: `NO MAXVALUE`; `Some(Some(n))`: `MAXVALUE n`.
    pub max_value: Option<Option<i128>>,
    pub cycle: Option<bool>,
    pub cache: Option<bool>,
}

/// `ALTER SEQUENCE [schema.]name [RESTART [WITH n]] [INCREMENT BY n] …`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlterSequence {
    pub name: String,
    /// `None`: no restart; `Some(None)`: `RESTART`; `Some(Some(n))`: `RESTART WITH n`.
    pub restart: Option<Option<i128>>,
    pub increment_by: Option<i128>,
    pub min_value: Option<Option<i128>>,
    pub max_value: Option<Option<i128>>,
    pub cycle: Option<bool>,
    pub cache: Option<bool>,
}

/// A scalar function definition, including its already-parsed body.
#[derive(Debug, Clone, PartialEq)]
pub struct Function {
    pub schema: Option<String>,
    pub name: String,
    pub parameters: Vec<Parameter>,
    pub returns: SqlType,
    pub body: Vec<Statement>,
}

impl Function {
    /// `schema.name`, or just `name` for an unqualified function.
    #[must_use]
    pub fn qualified_name(&self) -> String {
        match &self.schema {
            Some(schema) => format!("{schema}.{}", self.name),
            None => self.name.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ColumnDefinition {
    pub name: String,
    pub declared_numeric: bool,
    pub data_type: SqlType,
    /// `true` when the column was declared as `NUMERIC` rather than `DECIMAL`.
    pub is_numeric: bool,
    /// `None` when SQL Server would apply its default (nullable).
    pub nullable: Option<bool>,
    pub identity: Option<Identity>,
    pub default: Option<Expr>,
    /// The name given by `CONSTRAINT <name> DEFAULT …`.
    pub default_constraint: Option<String>,
    pub primary_key: bool,
    /// The name given by `CONSTRAINT <name> PRIMARY KEY`.
    pub primary_key_name: Option<String>,
    pub unique: bool,
    /// The name given by `CONSTRAINT <name> UNIQUE`.
    pub unique_name: Option<String>,
    pub references: Option<ForeignKeyReference>,
    /// Column-level `[CONSTRAINT <name>] CHECK (<expr>)` constraints.
    pub checks: Vec<(Option<String>, Expr)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Identity {
    pub seed: i64,
    pub increment: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TableConstraint {
    pub name: Option<String>,
    pub kind: TableConstraintKind,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TableConstraintKind {
    PrimaryKey { columns: Vec<String> },
    Unique { columns: Vec<String> },
    ForeignKey(ForeignKeyReference),
    Check(Expr),
}

#[derive(Debug, Clone, PartialEq)]
pub struct ForeignKeyReference {
    pub columns: Vec<String>,
    pub table: String,
    pub referenced_columns: Vec<String>,
    /// `ON DELETE CASCADE`: deleting the parent row deletes the child rows.
    pub on_delete_cascade: bool,
    /// `ON UPDATE CASCADE`: updating the parent key updates the child rows.
    pub on_update_cascade: bool,
}

/// A scalar expression.
#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Literal(SqlValue),
    /// `@name`, without the `@`.
    Variable(String),
    /// `@@name`, without the `@@`.
    Global(String),
    Identifier(String),
    CompoundIdentifier(Vec<String>),
    Star,
    /// `alias.*`
    QualifiedWildcard(String),
    Unary {
        op: UnaryOp,
        expr: Box<Expr>,
    },
    Binary {
        op: BinaryOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    Function {
        name: String,
        args: Vec<Expr>,
        /// `DISTINCT` inside an aggregate argument list.
        distinct: bool,
        over: Option<WindowSpec>,
        /// `STRING_AGG(…) WITHIN GROUP (ORDER BY …)`: the order the values
        /// are joined in.
        within_group: Vec<OrderByExpr>,
    },
    Cast {
        expr: Box<Expr>,
        data_type: SqlType,
    },
    /// `TRY_CAST(<expr> AS <type>)`: `NULL` when the conversion fails.
    TryCast {
        expr: Box<Expr>,
        data_type: SqlType,
    },
    /// `CONVERT(<type>, <expr>, <style>)`: a cast whose rendering follows the
    /// style number (108 is `hh:mm:ss`, 120 is `yyyy-mm-dd hh:mi:ss`, …).
    Convert {
        expr: Box<Expr>,
        data_type: SqlType,
        style: Option<i32>,
    },
    /// `IDENTITY(type, seed, increment)`: a per-result-row counter, used in a
    /// `SELECT … INTO` projection.
    Identity {
        seed: i64,
        increment: i64,
    },
    /// `GEOGRAPHY::Point(lat, lon, srid)`. The front end rewrites the
    /// constructor to a call before `sqlparser` sees it, because the cast form
    /// cannot carry a qualified column or a negative literal.
    GeographyPoint {
        lat: Box<Expr>,
        lon: Box<Expr>,
        srid: Box<Expr>,
    },
    /// `NEXT VALUE FOR [schema.]name`.
    NextValueFor(String),
    /// `receiver.method(args)`: the T-SQL instance-method form, used by
    /// `geography.STDistance(other)`.
    MethodCall {
        receiver: Box<Expr>,
        name: String,
        args: Vec<Expr>,
    },
    /// `expr COLLATE <name>`: the same value, compared under another collation.
    Collate {
        expr: Box<Expr>,
        collation: Collation,
    },
    /// `expr.value('.', '<type>')`: the text of an XML node coerced to `type`.
    XmlValue {
        expr: Box<Expr>,
        path: String,
        data_type: SqlType,
    },
    IsNull {
        expr: Box<Expr>,
        negated: bool,
    },
    Between {
        expr: Box<Expr>,
        negated: bool,
        low: Box<Expr>,
        high: Box<Expr>,
    },
    InList {
        expr: Box<Expr>,
        list: Vec<Expr>,
        negated: bool,
    },
    /// `expr [NOT] IN (SELECT …)`.
    InSubquery {
        expr: Box<Expr>,
        subquery: Box<Query>,
        negated: bool,
    },
    Like {
        expr: Box<Expr>,
        pattern: Box<Expr>,
        negated: bool,
    },
    Case {
        operand: Option<Box<Expr>>,
        conditions: Vec<(Expr, Expr)>,
        else_result: Option<Box<Expr>>,
    },
    Subquery(Box<Query>),
    Exists {
        subquery: Box<Query>,
        negated: bool,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct WindowSpec {
    pub partition_by: Vec<Expr>,
    pub order_by: Vec<OrderByExpr>,
    pub frame: Option<WindowFrame>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct WindowFrame {
    pub units: WindowFrameUnits,
    pub start_bound: WindowFrameBound,
    pub end_bound: WindowFrameBound,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowFrameUnits {
    Rows,
    Range,
}

#[derive(Debug, Clone, PartialEq)]
pub enum WindowFrameBound {
    UnboundedPreceding,
    Preceding(Box<Expr>),
    CurrentRow,
    Following(Box<Expr>),
    UnboundedFollowing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    Negate,
    Not,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryOp {
    Add,
    Subtract,
    Multiply,
    Divide,
    Modulo,
    Equal,
    NotEqual,
    Less,
    LessOrEqual,
    Greater,
    GreaterOrEqual,
    And,
    Or,
}

impl Expr {
    /// The column name SQL Server would synthesise for an unaliased
    /// expression in a result set.
    #[must_use]
    pub fn display_name(&self) -> String {
        match self {
            Self::Identifier(name) => name.clone(),
            Self::CompoundIdentifier(parts) => parts.join("."),
            Self::Variable(name) => format!("@{name}"),
            Self::Global(name) => format!("@@{name}"),
            Self::Star => "*".to_owned(),
            Self::QualifiedWildcard(name) => format!("{name}.*"),
            Self::Literal(value) => value.to_display_string(),
            Self::Identity { .. } => "IDENTITY".to_owned(),
            Self::Unary { op, expr } => match op {
                UnaryOp::Negate => format!("-{}", expr.display_name()),
                UnaryOp::Not => format!("NOT {}", expr.display_name()),
            },
            Self::Binary { left, op, right } => {
                format!(
                    "{} {} {}",
                    left.display_name(),
                    op.display_symbol(),
                    right.display_name()
                )
            }
            Self::Function { name, args, .. } => format!(
                "{name}({})",
                args.iter()
                    .map(Expr::display_name)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Self::Cast { expr, data_type } => {
                format!(
                    "CAST({} AS {})",
                    expr.display_name(),
                    data_type.display_name()
                )
            }
            Self::TryCast { expr, data_type } => {
                format!(
                    "TRY_CAST({} AS {})",
                    expr.display_name(),
                    data_type.display_name()
                )
            }
            Self::Convert {
                expr,
                data_type,
                style,
            } => match style {
                Some(style) => format!(
                    "CONVERT({}, {}, {style})",
                    data_type.display_name(),
                    expr.display_name()
                ),
                None => format!(
                    "CONVERT({}, {})",
                    data_type.display_name(),
                    expr.display_name()
                ),
            },
            Self::GeographyPoint { lat, lon, srid } => format!(
                "GEOGRAPHY::Point({}, {}, {})",
                lat.display_name(),
                lon.display_name(),
                srid.display_name()
            ),
            Self::NextValueFor(name) => format!("NEXT VALUE FOR {name}"),
            Self::MethodCall {
                receiver,
                name,
                args,
            } => format!(
                "{}.{name}({})",
                receiver.display_name(),
                args.iter()
                    .map(Expr::display_name)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Self::Collate { expr, .. } => format!("{} COLLATE", expr.display_name()),
            Self::XmlValue { expr, .. } => format!("{}.value(…)", expr.display_name()),
            Self::IsNull { expr, negated } => format!(
                "{} IS {}NULL",
                expr.display_name(),
                if *negated { "NOT " } else { "" }
            ),
            Self::Between { expr, .. } => format!("{} BETWEEN …", expr.display_name()),
            Self::InList { expr, .. } => format!("{} IN (…)", expr.display_name()),
            Self::InSubquery { expr, .. } => format!("{} IN (SELECT …)", expr.display_name()),
            Self::Like { expr, .. } => format!("{} LIKE …", expr.display_name()),
            Self::Case { .. } => "CASE".to_owned(),
            Self::Subquery(_) => "(SELECT …)".to_owned(),
            Self::Exists { .. } => "EXISTS (SELECT …)".to_owned(),
        }
    }
}

impl BinaryOp {
    #[must_use]
    pub const fn display_symbol(self) -> &'static str {
        match self {
            Self::Add => "+",
            Self::Subtract => "-",
            Self::Multiply => "*",
            Self::Divide => "/",
            Self::Modulo => "%",
            Self::Equal => "=",
            Self::NotEqual => "<>",
            Self::Less => "<",
            Self::LessOrEqual => "<=",
            Self::Greater => ">",
            Self::GreaterOrEqual => ">=",
            Self::And => "AND",
            Self::Or => "OR",
        }
    }
}
