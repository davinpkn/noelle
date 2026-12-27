# Compatibility matrix

The target is the observable behaviour of a real application's integration
suite, not SQL Server conformance. When a feature is unsupported the engine
returns Msg **51000** with the feature name, so a test can tell a gap from a
wrong answer.

Status values: **now** (implemented and tested), **next** (critical path),
**target** (required by a typical procedure corpus), **later** (not needed for
the first suites), **no** (out of scope).

## Wire and session

| Feature | Status |
| --- | --- |
| TDS 7.4 prelogin, login, SQL batch, `sp_executesql` RPC | now |
| TLS 1.2 with PRELOGIN-wrapped handshake, self-signed certificate | now | `ENCRYPT_OFF` protects LOGIN7 only; `ENCRYPT_NOT_SUP` uses plaintext |
| `ENVCHANGE` database / packet size / collation | now |
| Any credentials accepted; integrated auth refused with 18456 | now |
| Attention acknowledgement | now |
| MARS | no |
| TDS 8.0 strict | now | TLS starts before PRELOGIN, with ALPN `tds/8.0`; the client must trust the server certificate (`trustServerCertificate` does not apply in strict mode) |
| Transaction-manager packets (`BEGIN`/`COMMIT`/`ROLLBACK` from a driver) | now |
| Bulk copy, server cursors | no |

## Statements

| Statement | Status | Notes |
| --- | --- | --- |
| `SELECT` expression list, aliases, arithmetic, comparison, `AND`/`OR`/`NOT`, `IS NULL`, `BETWEEN`, `IN (list)`, `LIKE`, `CASE`, scalar subqueries, `EXISTS` | now | |
| `expr [NOT] IN (SELECT …)`, `SELECT @var = expr [, …]` | now | assignment reports no result set and keeps the last row's value |
| `sys.tables`, `sys.columns`, `sys.index_columns`, `sys.all_objects`, `sys.all_columns`, `sys.types`, `sys.views`, `sys.schemas`, `sys.indexes`, `sys.identity_columns`, `sys.default_constraints`, `sys.foreign_keys`, `sys.foreign_key_columns`, `sys.sequences`, `sys.extended_properties`, `sys.dm_exec_requests`, `sys.dm_exec_sessions`, `sys.dm_exec_procedure_stats`, `sys.dm_exec_sql_text`, `sys.databases`, `sys.database_files`, `INFORMATION_SCHEMA.TABLES`, `INFORMATION_SCHEMA.COLUMNS` | now | generated from the catalog; limited column sets. `OBJECT_ID`/`OBJECT_NAME` use the same synthetic ids; the DMVs report live sessions, active `WAITFOR`s, lock waits, the running batch through `sql_handle` and completed procedure executions. `sys.all_columns` is a synthetic 100-row tally source so `sys.all_columns a CROSS JOIN sys.all_columns b` stays at the 10,000 rows a `TOP (10000)` generator asks for |
| `SET <option> ON/OFF`, `SET @var = expr`, `SET IDENTITY_INSERT <table> ON/OFF`, `SET CONTEXT_INFO`, `SET TRANSACTION ISOLATION LEVEL`, `SET LOCK_TIMEOUT` | now | `READ UNCOMMITTED` skips lock waits, `REPEATABLE READ`/`SERIALIZABLE` hold shared locks to the end of the transaction, `SNAPSHOT` (when `ALLOW_SNAPSHOT_ISOLATION` is `ON`; else Msg 3952) and `READ COMMITTED` with `READ_COMMITTED_SNAPSHOT ON` read consistent versioned snapshots without blocking on writers, and `SNAPSHOT` update/delete conflicts raise Msg 3960; a lock wait longer than `LOCK_TIMEOUT` is Msg 1222. `CONTEXT_INFO()` round-trips the value |
| `DECLARE @var <type> [= expr]` | now | comma-separated variables are parsed |
| `PRINT`, `RAISERROR` (severity ≤ 10 → `INFO`, else 50000) | now | consecutive top-level raises at severities 11–19 emit separate error tokens; argument substitution not implemented |
| `USE <db>` | now | validates against the catalog |
| `BEGIN/COMMIT/ROLLBACK/SAVE TRAN`, `@@TRANCOUNT`, `XACT_STATE()` | now | nested counter; lock-based READ COMMITTED (ADR 0003): writes hold exclusive row locks until the transaction ends, readers wait for uncommitted rows, crossed waits report 1205 to one victim. A rollback, or a rollback to a savepoint, restores only what the transaction changed. `XACT_STATE()` returns `1` (committable), `0` (none), or `-1` (doomed, e.g. trigger or `SET XACT_ABORT ON` error inside `TRY`); `COMMIT` on a doomed transaction reports Msg 3930 |
| `IF`/`WHILE`/`BEGIN…END`/`BREAK`/`CONTINUE`/`RETURN` | now | executed inside a batch and a procedure |
| `SELECT … FROM`, inner/left/right/full/cross joins, `CROSS`/`OUTER APPLY`, `TOP`, `DISTINCT`, `ORDER BY`, `GROUP BY`/`HAVING`, `UNION [ALL]`/`INTERSECT`/`EXCEPT` | now | SQL Server's delayed-`ON` nested join (`a LEFT JOIN b INNER JOIN c ON … ON …`) is parenthesized before parsing |
| `SELECT … INTO #t` | now | session-scoped temp table |
| `INSERT` (column list, `IDENTITY`, `DEFAULT`, `DEFAULT VALUES`, `OUTPUT`, `OUTPUT … INTO @table`), `INSERT … SELECT` (including a parenthesised query, `UNION`, and a `WITH … INSERT` CTE), `INSERT INTO @table … EXEC`, `UPDATE` (including `UPDATE … FROM … JOIN` and `UPDATE TOP (n)`), `DELETE` (including `DELETE TOP (n)` and `DELETE [alias] FROM <sources>`), `WITH … DELETE`, `TRUNCATE TABLE` | now | `INSERT … SELECT` materialises the query first; `UPDATE/DELETE … FROM` match the target row by primary key; `TOP` and the `FROM` sources are read by the front end because sqlparser only knows `TOP` in `SELECT` |
| `CREATE TABLE` / `CREATE VIEW` / `CREATE INDEX` / `CREATE PROCEDURE` / `CREATE FUNCTION` / `CREATE TRIGGER` | now | loaded from `--schema`; procedure bodies are executed by `EXEC`; `CREATE INDEX` accepts `INCLUDE` and works on temp tables |
| `ALTER TABLE … ADD PRIMARY KEY/UNIQUE/FOREIGN KEY/CHECK`, `ADD <column>`, `ADD CONSTRAINT <n> DEFAULT <v> FOR <col>`, `DROP CONSTRAINT`, `DROP COLUMN` | now | `WITH CHECK`/`NOCHECK` is accepted (`WITH CHECK` validates existing rows on `CHECK` constraints, `WITH NOCHECK` skips the scan), and `NOCHECK CONSTRAINT` disables enforcement until `CHECK CONSTRAINT` (`WITH CHECK CHECK` validates existing rows, `WITH NOCHECK CHECK` or bare `CHECK` enables it without a scan); a `NOT NULL` column without a default on a filled table reports 4901, and dropping a column a constraint depends on reports 5074 |
| `ON DELETE CASCADE`, `ON UPDATE CASCADE` | now | a foreign key declared or re-added with `ON DELETE CASCADE` removes child rows recursively; `ON UPDATE CASCADE` propagates parent key updates to child rows recursively, enforces child constraints and fires child `AFTER UPDATE` triggers |
| `CREATE [UNIQUE] CLUSTERED/NONCLUSTERED INDEX` | now | clustering is accepted and the index is stored like a plain index |
| `ALTER PROCEDURE` / `ALTER TRIGGER` / `DROP TABLE` / `DROP VIEW` / `DROP INDEX … ON <table>` / `DROP PROCEDURE` / `DROP FUNCTION` / `DROP TRIGGER` | now | `WITH ENCRYPTION`/`RECOMPILE`/`EXECUTE AS` on a procedure is accepted and ignored |
| `EXEC <proc> @a = value`, `EXEC @rc = <proc>`, `EXEC sp_getapplock`/`sp_releaseapplock` | now | named/positional arguments, defaults, `OUTPUT` parameters and return status; application locks are real locks with `Transaction` or `Session` owners, `@LockTimeout`, and SQL Server's return codes (0, 1, -1, -3, -999). Releasing a lock that is not held is Msg 1223 |
| `TRY/CATCH`, `RAISERROR`, `THROW [n, message, state]` and bare `THROW` rethrow | now | an explicit `THROW` is severity 16; a bare `THROW` re-raises the `CATCH` block's error |
| Cursors (`DECLARE`/`OPEN`/`FETCH`/`CLOSE`/`DEALLOCATE`, `@@FETCH_STATUS`) | now | `LOCAL`, `FORWARD_ONLY`, `STATIC`/`FAST_FORWARD`; `FETCH NEXT` only; a trailing `FOR UPDATE [OF …]`/`FOR READ ONLY` clause is accepted and ignored |
| Nested `sp_executesql`, `EXEC(@sql)` | now | named and positional bindings; `OUT`/`OUTPUT` copies back to caller variables when marked on both declaration and call |
| Temp tables (`#t`), including `SELECT … INTO` | now | session-scoped; temp-table writes are outside `ROLLBACK` |
| `ENABLE`/`DISABLE TRIGGER`, `INSTEAD OF` triggers (tables and views), `UPDATE(<column>)` inside an `UPDATE` trigger, `DBCC CHECKIDENT … RESEED` | now | a disabled trigger stays in the catalog but does not fire; an enabled `INSTEAD OF` trigger replaces the base DML mutation and exposes attempted rows in `inserted`/`deleted` |
| Table variables (`DECLARE @t TABLE (…)`) | now | batch-scoped: dropped at `GO` and session end; a repeated declaration reports 2714 and a reference out of scope 1087 |
| Table-valued parameters | now | `@p <type> READONLY` parameters accept a table variable; `DECLARE @t <type>` defers the column list to the first `INSERT INTO @t (columns) VALUES`, because the export carries no `CREATE TYPE` |
| `WITH` CTEs, including recursive | now | a recursive CTE needs a `UNION`/`UNION ALL` anchor and stops at `MAXRECURSION` 100; a column list names the anchor before the recursive member |
| `OPENJSON(json [, path]) [WITH (column type 'path', …)]` | now | arrays and objects; `key`, `value` and `type` without `WITH`, scalar/array/object paths with it |
| `STRING_SPLIT(value, separator)`, `(VALUES …) AS alias(columns)` | now | one row per piece or per tuple |
| Window functions (`ROW_NUMBER`, `RANK`, `DENSE_RANK`, `NTILE`, aggregate windows) | now | `PARTITION BY`, `ORDER BY`, and explicit `ROWS`/`RANGE` frames (`BETWEEN … AND …` and single-bound shorthand, including peer groups in `RANGE`) across aggregates and `FIRST_VALUE`/`LAST_VALUE` |
| `PIVOT` and `UNPIVOT` | now | `source PIVOT (agg FOR column IN (…)) [AS alias]`: the pivot column's values become columns, the other projected columns are the grouping key; `SUM`, `AVG`, `COUNT`, `COUNT_BIG`, `MIN` and `MAX`. `source UNPIVOT (value FOR name IN (…)) [AS alias]` turns listed columns into rows and skips `NULL` values |
| `FOR JSON PATH` | now | `INCLUDE_NULL_VALUES`, `WITHOUT_ARRAY_WRAPPER` and `ROOT`; `AUTO` serialises the same flat rows |
| `FOR XML PATH`, `.nodes('/path')` and `.value(path, type)` | now | `PATH('')` concatenates rows; `PATH` ignores `ELEMENTS`, as SQL Server does; `ROOT`, `TYPE`, `BINARY BASE64`, `RAW`, `AUTO` and `EXPLICIT` report 51000. `value()` accepts `.`, child names (`c[1]`, `name`), `text()` and `(path/text())[1]`; `.query('.')` is the node itself |
| `MERGE [TOP (n)] [INTO] <target> USING <source> ON <cond>` | now | `WHEN MATCHED` (`UPDATE`/`DELETE`), `WHEN NOT MATCHED [BY TARGET]` (`INSERT`), `WHEN NOT MATCHED BY SOURCE` (`UPDATE`/`DELETE`), `WITH` CTEs, `OUTPUT $action, inserted.*, deleted.* [INTO …]`, constraints, identity, triggers, rollback, and Msg 8672 when a target row is matched more than once for update/delete |
| `BACKUP DATABASE … TO DISK`, `RESTORE FILELISTONLY FROM DISK`, `RESTORE DATABASE … FROM DISK`, `DROP DATABASE`, `ALTER DATABASE … SET SINGLE_USER / ALLOW_SNAPSHOT_ISOLATION / READ_COMMITTED_SNAPSHOT` | now | `BACKUP` stores an in-memory catalog snapshot keyed by path; `RESTORE` clones an in-memory snapshot or loads a `.sql` script (or companion `.sql` when the `.bak` is absent) from disk (see [native backups](#native-backups)); `ALLOW_SNAPSHOT_ISOLATION` and `READ_COMMITTED_SNAPSHOT` toggle row-versioned snapshot reads |
| `EXEC sp_configure`, `RECONFIGURE` | now | accepted and ignored |
| `KILL <spid>` | now | ends the target session's `WAITFOR` and releases its transaction locks |
| `UPDATE STATISTICS` | now | accepted and ignored: there is no optimiser |
| `CREATE SEQUENCE` / `ALTER SEQUENCE` / `DROP SEQUENCE [IF EXISTS]`, `NEXT VALUE FOR` | now | integer types (`tinyint`, `smallint`, `int`, `bigint`), `START WITH`, `INCREMENT BY`, `MINVALUE`/`MAXVALUE`/`NO MINVALUE`/`NO MAXVALUE`, `CYCLE`/`NO CYCLE`, `RESTART [WITH n]`, `DEFAULT (NEXT VALUE FOR …)`, `sys.sequences`; non-cycling overflow reports Msg 11728 |
| Synonyms, full-text | no | absent from typical corpora |

### Schema-load gaps in a full external export

A full external schema (542 tables, 90 views, 474 routines, 132 triggers)
loads with two batches rejected, both parser errors in the export's own
helper objects:

| Construct | Batches | Behaviour |
| --- | --- | --- |
| `sp_helpindex2` (`Expected: (, found: )`) | 1 | The batch is skipped; the application does not call it. |
| `#sessions` (`unexpected character ':'`) | 1 | The batch is skipped; the application does not call it. |

`LoadSchemaLenient` records both in `SchemaReport::failures`, with the
object name and line, so a caller can see exactly which routines were skipped.

## Expressions and functions

| Area | Status |
| --- | --- |
| Literals (int, decimal, float, string, `N''`, binary, `NULL`) | now |
| `CAST` / `CONVERT` | now, including date styles 12 (`yymmdd`) and 112 (`yyyymmdd`) |
| `ISNULL`, `COALESCE`, `LEN`, `LTRIM`, `RTRIM`, `TRIM`, `UPPER`, `LOWER`, `ABS` | now | `ISNULL` keeps its first argument's type; `COALESCE` applies SQL Server type precedence; `TRIM`/`LTRIM`/`RTRIM` accept the plain one-argument form |
| `SQRT`, `SQUARE`, `ROUND`, `EOMONTH` | now | numeric results are `float`; `ROUND` follows SQL Server's across-family precision loss |
| `FLOOR`, `CEILING`, `SIGN`, `POWER`, `RADIANS`, `DEGREES` | now | keep the argument's type, as SQL Server does |
| `PI`, `EXP`, `LOG` (with an optional base), `LOG10`, `SIN`, `COS`, `TAN`, `COT`, `ASIN`, `ACOS`, `ATAN`, `ATN2` | now | `float`; a result outside the domain is Msg 3623 |
| `DATEFROMPARTS`, `DATETIMEFROMPARTS`, `ISDATE`, `GETUTCDATE`, `SYSUTCDATETIME` | now | invalid parts are Msg 289; the UTC functions equal `GETDATE()` because the server clock is UTC |
| `SESSION_CONTEXT`, `sp_set_session_context` | now | values are per session; `SESSION_CONTEXT` returns `nvarchar` instead of `sql_variant` |
| `STRING_AGG`, `CONCAT_WS`, `LEAD`, `LAG`, `FIRST_VALUE`, `LAST_VALUE` | now | `STRING_AGG` needs the two-argument form; `LEAD`/`LAG` take an offset and default, the value functions read the window frame |
| `IDENTITY(type, seed, increment)` in a `SELECT … INTO` projection | now | a per-result-row counter, as the corpus uses for leg ids |
| `GETDATE`, `SYSDATETIME`, `@@VERSION`, `@@SERVERNAME`, `@@TRANCOUNT`, `@@ROWCOUNT`, `@@DATEFIRST`, `@@IDENTITY`, `@@FETCH_STATUS` | now |
| `DB_NAME`, `SUSER_SNAME`, `USER_NAME`, `HOST_NAME`, `SCHEMA_NAME`, `OBJECT_ID`, `COLUMNPROPERTY`, `NEWID` | now | `COLUMNPROPERTY` answers `IsIdentity`, `AllowsNull`, `ColumnId`, `IsComputed`, `Precision` and `Scale`; an unknown object, column or property is `NULL` |
| Integer arithmetic returns `int` (SQL Server type precedence) | next — value is right, declared type is currently decimal |
| `DATEADD`, `DATEDIFF`, `DATEPART`, `DATENAME`, `YEAR`, `MONTH`, `DAY` | now | the date part is a bare word (`day`, `dd`); months clamp, differences count boundaries, weeks start on Sunday |
| `REPLACE`, `LEFT`, `RIGHT`, `CHARINDEX`, `STUFF`, `REVERSE`, `REPLICATE`, `SPACE`, `CHAR`, `NCHAR`, `ASCII`, `QUOTENAME`, `CONCAT`, `NULLIF`, `DATALENGTH` | now | REPLACE and CHARINDEX fold case under the default collation |
| `SUBSTRING(expr, start, length)` | now | accepts any expression, not only a column |
| `ROUND` (including truncation), `EOMONTH` | now | `ROUND` rounds half away from zero; `EOMONTH` returns a `date` |
| `STRING_AGG(expr, separator)` | now | `WITHIN GROUP (ORDER BY …)` orders the values; without it they join in scan order |
| `ISNUMERIC`, `ISDATE`, `FLOOR`, `CEILING`, `PI`, `LOG`, `COS` | next |
| `SUM`, `AVG`, `MIN`, `MAX`, `COUNT`, `COUNT_BIG` aggregates | now | decimal results keep the input scale (`AVG` uses scale 6); `DISTINCT` is accepted for `COUNT`, `COUNT_BIG`, `SUM` and `AVG` |
| `ERROR_MESSAGE`, `ERROR_NUMBER`, `ERROR_SEVERITY`, `ERROR_STATE`, `ERROR_LINE`, `ERROR_PROCEDURE`, `XACT_STATE` | now (`ERROR_*` inside `CATCH`; `XACT_STATE` everywhere) |
| Scalar user functions (`CREATE FUNCTION … RETURNS …`) | now — single- and multi-statement bodies (`DECLARE`, `SET`, `SELECT @v = …`, `IF`/`ELSE`, `WHILE`, `RETURN`, recursion/nesting up to 32 levels); side-effecting statements report Msg 443 |
| `FORMAT` | now | .NET-style date/time and numeric format strings (`N`, `F`, `C`, `P`, `D`, `X`/`x`, `G`, `E`, custom `0`/`#`/`,`/`.`, standard and custom date/time tokens) with culture support (`en-US`, `pt-BR`, `de-DE`, etc.); returns `nvarchar(4000)` or `NULL` |
| `SERVERPROPERTY('InstanceDefaultDataPath'/'InstanceDefaultBackupPath'/'ProductVersion'/'ProductLevel'/'Edition'/'EngineEdition')` | now | fixed values; the data path is `/var/opt/mssql/data/` |
| `TRY_CAST`, `IIF`, `OPENJSON` | now | see the statement table |

## Types

| Type | Status |
| --- | --- |
| `tinyint`, `smallint`, `int`, `bigint`, `bit` | now |
| `numeric`/`decimal`, `money`, `smallmoney` | now |
| `real`, `float` | now |
| `char`, `varchar`, `nchar`, `nvarchar` (incl. `max`) | now |
| `binary`, `varbinary` (incl. `max`) | now |
| `date`, `time`, `datetime`, `datetime2`, `smalldatetime` | now |
| `datetimeoffset` RPC input | bound as `datetime2` with local wall time; offset metadata is not retained |
| `uniqueidentifier`, `xml` | now — `xml` values support `nodes()`/`value()` navigation |
| `geography` | now — `Point(lat, lon, 4326)` only, `STDistance` on the 6371008.8 m sphere |
| `geometry` | target — planar, not modelled |
| `sql_variant`, `hierarchyid`, `text`/`ntext`/`image`, `rowversion` | later |

## Semantics that need deliberate work

| Topic | Status |
| --- | --- |
| Error numbers 2627, 2601, 547, 515, 8152, 2628, 1205, 3903, 50000 | now — 2627, 547, 515, 8152 and 3903 are raised by DML/transactions |
| `IDENTITY` / `@@IDENTITY` / `SCOPE_IDENTITY` | now — assignment skips explicit `IDENTITY_INSERT` values, `DBCC CHECKIDENT … RESEED` resets it, and the session’s last generated value is reported by both globals |
| Nested transactions, `@@TRANCOUNT`, rollback | now — copy-at-first-write snapshot; concurrent writers wait |
| `SET DATEFIRST` / `SET DATEFORMAT` / `SET LANGUAGE` | now — `SET LANGUAGE` resets the effective date format to the language default (Brazilian/Portuguese are day-first); year-first literals are read accordingly by `CAST`/`TRY_CAST` |
| Collation (CP1252 CI) for comparison, ordering and set deduplication | now — per-expression `COLLATE` selects `Latin1_General_CI_AI`, `Latin1_General_CI_AS`, `Latin1_General_CS_AS`, `SQL_Latin1_General_CP1_CI_AS` and the corpus's `SQL_Latin1_General_CP1251_CI_AS` alias; other names report 51000 |
| `NOLOCK` and other hints | now — locking hints (`NOLOCK`, `READUNCOMMITTED`, `UPDLOCK`, `HOLDLOCK`, `SERIALIZABLE`, `REPEATABLEREAD`, `TABLOCK`, `TABLOCKX`, `XLOCK`, `READPAST`) apply per table, in both `WITH (…)` and the legacy `(NOLOCK)` form; access-path and query hints are stripped. `READPAST` reads past a lock without skipping the locked row |
| `OPTION(RECOMPILE)`, `OPTION(MAXRECURSION n)` | now — parsed and ignored; recursion stays bounded at 100 |
| `WITH ENCRYPTION` | now — accepted and ignored; the body is stored as written |
| Triggers (`AFTER`/`FOR`, `INSTEAD OF`) | now — `AFTER` and `INSTEAD OF` fire once per statement with every affected row in `inserted`/`deleted`, in their own variable scope; `INSTEAD OF` replaces the base mutation on tables and views; nested triggers are on (the server default, 32 levels) and a running trigger does not fire itself again; `SET nested_triggers OFF` turns nesting off for the session; an autocommit statement and its triggers share one transaction (`@@TRANCOUNT` 1 inside); a trigger error other than `RAISERROR` rolls the transaction back, except inside `TRY` with an explicit transaction, which is doomed (`XACT_STATE() = -1`, `COMMIT` reports Msg 3930) for `CATCH` to roll back |
| `OUTPUT` parameters | now — returned as `RETURNVALUE` tokens on RPC |
| XML methods `nodes()` and `value()` | now — `expr.nodes('/path')` in `FROM`/`CROSS APPLY`, `expr.value('.', type)`; `query()` and `exist()` report 51000 |
| `GEOGRAPHY::Point` / `STDistance` | now — haversine metres, SRID 4326 is the only SRID accepted |
| `geography` wire form | now — text fallback: the column is advertised as `nvarchar(max)` and the value is `POINT(lon lat)`; the CLR UDT encoding is not sent |

## Acceptance runner

`noelle acceptance --profile <dir>` loads the profile's schema into a private
engine, executes every documented statement and compares its row count, column
names and scalar values. It exits `0` on a full match, `1` on a mismatch and
`64` when the profile directory is absent (printing the missing path). The
committed profile under `tests/acceptance/profile` is synthetic; a real profile
stays outside the repository.

## Datetime rules

- `datetime` / `smalldatetime` / `date` / `time` are **wall-clock** values, as
  the wire encodes them. noelle never applies a timezone.
- `datetime` has 1/300-second resolution. Conversions round to the nearest
  tick (so `23:59:59.999` becomes the next midnight) and the display rounds
  the fraction to milliseconds.
- Unknown `CONVERT` styles fall back to the default rendering.

## Character rules

- `char(n)` / `nchar(n)` values are space-padded on assignment and trimmed of
  excess trailing spaces, as SQL Server stores them; clients read the padding
  back.
- String comparison folds case and ignores trailing spaces under the default
  collation.

## Error message texts

Clients switch on the error number, and some match on the message text, so
noelle reproduces SQL Server's text for the errors it raises (`2627`, `547`,
`515`, `8152`, …). It copies only the messages of errors it actually raises,
never SQL Server's message catalogue as a whole.

## Server identity

`@@SERVERNAME`, `SERVERPROPERTY('ServerName')`, `HOST_NAME()` and the
`LOGINACK` program name report `noelle`. `@@VERSION` starts with
`noelle <version> (SQL Server 2022 compatible) - 16.0.1000.6 (X64)`: it keeps
the build number and the "SQL Server 2022" text that version parsers read, but
does not claim to be Microsoft's product. `SERVERPROPERTY('ProductVersion')`
and the TDS version stay `16.0.1000.6`.

## Known divergences from SQL Server 2022

1. Numeric results follow SQL Server's precision and scale rules for `+`, `-`,
   `*`, `/` and `%` (integer literals count their digits; division truncates;
   precision above 38 reduces the scale); a rust_decimal value cannot carry
   more than 28 fractional digits, so a scale above 28 is reported but the
   value stops at 28.
2. `SNAPSHOT` and `READ_COMMITTED_SNAPSHOT` reads clone the committed catalog,
   so a snapshot costs memory proportional to the database; `SNAPSHOT` starts
   its view at `BEGIN TRANSACTION` and `READ COMMITTED` with
   `READ_COMMITTED_SNAPSHOT ON` takes a statement-start view, both without
   blocking writers. A `SNAPSHOT` update or delete of a row changed after the
   snapshot started reports Msg 3960.
3. Constraint errors name the constraint, table and column; `CHECK`
   constraints evaluate on `INSERT`, `UPDATE`, and `ALTER TABLE … WITH CHECK`
   (SQL `NULL`/`UNKNOWN` passes; `FALSE` reports 547).
4. Locking follows ADR 0003: row locks are keyed by primary key (a table
   without one is locked whole), there are no intent locks, no escalation and
   no key-range locks beyond `HOLDLOCK`'s lock on the key its filter names. A
   statement that waits for a lock runs again from its start. Writes to temp
   tables are outside the transaction.
5. Strings compare case-insensitively by folding to CP1252 uppercase and
   ignoring trailing spaces; `COLLATE Latin1_General_CI_AI` (and the CP1251
   alias) additionally folds Latin-1 accents.
6. `ATTENTION` interrupts a `WAITFOR`, a lock wait, and a running batch: the
   engine checks the cancellation flag between statements and rows, so an
   arbitrary query stops soon after the acknowledgement.
7. Window functions support `PARTITION BY`, `ORDER BY`, and explicit `ROWS`/`RANGE`
   frames (`BETWEEN … AND …` and single-bound shorthand, including peer groups
   in `RANGE`); without an explicit frame, an `ORDER BY` defaults to
   `RANGE UNBOUNDED PRECEDING`. `RANGE` accepts only `UNBOUNDED` and
   `CURRENT ROW`; numeric `RANGE` offsets report Msg 4194, as SQL Server does.
   A window inside an `APPLY` resolves its correlated columns against the
   apply source.
8. The server clock (`GETDATE`, `SYSDATETIME`) is **UTC**, matching the
   wall-clock `datetime` values a JavaScript client sends. A real SQL Server
   returns its host's local time.
9. `SELECT` column metadata for computed expressions comes from the
   expression type; integer arithmetic is `int`/`bigint` and overflows with
   Msg 8115, as SQL Server's does.
10. Every cursor declared in a procedure or trigger is dropped when that call
   ends, `GLOBAL` ones included. `LOCAL` cursors are scoped to their batch,
   procedure or trigger, so a trigger may reuse its caller's cursor name.
11. Assignments to a declared variable or procedure parameter convert to its
   declared type (strings are cut to its length, `datetime` rounds); a value
   that cannot convert is kept as it is instead of raising the conversion
   error. Variables bound by `sp_executesql` keep their client types.
12. `@@ERROR` stays `0`; `TRY/CATCH` and `ERROR_*()` are the supported error
   surface.
13. `CONVERT` renders the common date styles (8/108, 20/120, 21/121, 23, 101,
    103, 110, 112, 126, …); an unknown style falls back to the default
    rendering. `CAST` to a bounded string truncates like SQL Server.
14. Equality joins with a provable equality on both sides take a hash path.
    Every candidate row is still checked against the whole `ON` predicate, so
    results and row order match the nested loop.
15. A unique filtered index reports 51000: the predicate is stored in
    `sys.indexes`, but uniqueness is not applied per row.
16. `WAITFOR DELAY|TIME` is parsed and returns immediately; a test double
    should not make a suite sleep. A routine that uses `WAITFOR` to wait for a
    lock therefore does not slow down, but it also does not wait.
17. `CONVERT` with a non-literal style (`CONVERT(varchar(10), x, @style)`)
    converts but ignores the style: only literal styles select a renderer.
18. A column-level `COLLATE` is accepted and ignored; comparisons use the
    database collation. `COLLATE DATABASE_DEFAULT` is exact because that is
    the engine's collation.
19. An enabled-but-untrusted `CHECK` is evaluated on every updated row, not
    only when a column it references changes. A table holding a row that
    violates a disabled-then-re-enabled check can therefore reject an update
    SQL Server accepts.
20. `MERGE` on a target with an `INSTEAD OF` trigger reports 51000; a
    `USING` source with its own `JOIN`, and an unparenthesised `CASE` in
    `SET`/`WHEN`, are parse gaps. `OUTPUT … INTO` a real table reports
    51000; a table variable is supported.
21. `SNAPSHOT` / `READ_COMMITTED_SNAPSHOT` coverage is deliberate but
    incomplete: an autocommit `UPDATE`/`DELETE` that waits for a lock
    restarts against current data instead of keeping a statement-start view
    (an explicit transaction does keep one), a row inserted after the snapshot
    can raise a false 3960, and a transaction mixing DDL with row changes can
    leave the committed schema stale until a later DDL-only commit.
    `ALTER DATABASE … SET ALLOW_SNAPSHOT_ISOLATION` toggles immediately
    instead of waiting for open transactions, and a keyless table is
    versioned as a whole.
22. Several defaults that use the same sequence in one row receive
    consecutive values instead of SQL Server's one value per row. Sequence
    values are non-transactional: a rollback does not rewind them.
23. A scalar UDF may not declare or use a table variable (Msg 443) even
    though SQL Server allows it. Its body is validated on first execution,
    not at `CREATE FUNCTION`.
24. `FORMAT` resolves a few cultures to a related one (`de-CH`→`de-DE`,
    `pt-PT`→`pt-BR`, `fr-CA`→`fr-FR`, `es-MX`→`es-ES`), leaves `/`
    and `:` unlocalised in custom date patterns, prints en-US negative
    currency as `-$1.00` rather than `($1.00)`, over-pads a `0#` pattern by
    one digit, returns `NULL` for `D`/`X` on a non-integral value, and
    renders finite floats outside rust_decimal's range in exponent form.
25. A window frame on `ROW_NUMBER`, `RANK`, `DENSE_RANK`, `NTILE`,
    `LEAD` or `LAG` is accepted and ignored, and a `ROWS`/`RANGE` frame
    without `ORDER BY` is accepted; SQL Server rejects both.
26. An `ON UPDATE`/`ON DELETE` cascade stops silently at depth 16, and a
    self-referencing foreign key updated in one statement can report 547 where
    SQL Server succeeds.
27. A `CASE` expression in a `CHECK` or default is stored verbatim and
    validated on first use, not at DDL time; a check whose expression names a
    missing column fails with 207 when a row is written.

## Native backups

Experimental support for single-family XPRESS-Huffman `MSSQLBAK` v2 full backups with one data file and one log file. The input and expanded data are each limited to 256 MiB. `RESTORE FILELISTONLY` compares the two file inventories. `RESTORE DATABASE` validates logical names in `MOVE`, ignores physical destinations and requires `REPLACE` for an existing database. An existing binary file takes precedence over a companion script.

Use only disposable, quiescent test databases. Supported structures include checksummed row-store pages, LOB chains (`TEXT_MIX_PAGE` / `TEXT_TREE_PAGE`), single-partition `dbo` tables across common scalar types, identities (`tinyint`/`smallint`/`int`/`bigint`/`numeric`), primary keys, unique constraints, secondary indexes (with `INCLUDE`), foreign keys, `DEFAULT` and `CHECK` constraints, views, stored procedures and scalar functions (including `WITH ENCRYPTION` definitions decoded using the boot page's `dbi_familyGUID`), and triggers (preserving disabled state). Unsupported layouts detected during staging return 51000. There is no transaction log replay or full media verification. Do not use this for recovery.
