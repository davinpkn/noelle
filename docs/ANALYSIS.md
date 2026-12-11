# Analysis: what a real T-SQL corpus demands

This document records the reconnaissance behind the project, with the specific
application and database removed. It describes the *class* of workload noelle
is built for, so the repository stays reusable and free of customer detail.

Inputs inspected for this analysis:

- a TypeScript service using `mssql@12` on `tedious@19`, TypeORM and Kysely;
- a production T-SQL corpus of several hundred procedures, views and triggers;
- the public C# reference implementation
  [`RyanLamansky/sql-server-simulator`](https://github.com/RyanLamansky/sql-server-simulator).

## 1. The wire contract

The client stack fixes the protocol expectations:

| Fact | Value | Consequence |
| --- | --- | --- |
| Negotiated TDS version | `0x74000004` (7.4) | Implement 7.4; answer older clients with a 7.4 `LOGINACK`. |
| Default encryption | `encrypt: true` in the connection string | TLS is mandatory. |
| Certificate validation | `trustServerCertificate: true` | A self-signed certificate is enough. |
| SQL Server target | 2022 (16.x) | Advertise `16.0.1000.x`. |
| Parameterised statements | RPC to `sp_executesql` (ProcID 10) | SQL-batch support alone is insufficient. |
| Parameterless statements | `SQLBatch` packet (type 1) | Both paths must work. |
| Datetime | stored as wall-clock values, not UTC | Never apply a timezone on decode. |

Two client behaviours are easy to miss and both are testable:

1. **`AllHeaders`.** TDS 7.2+ prefixes SQL batches and RPCs with a header block
   whose total length is `4 + header_len` (22 bytes for a transaction
   descriptor). Decoding the block as SQL text produces a leading control
   character and a syntax error.
2. **Lock-step TLS.** The client sends one `PRELOGIN` message, reads exactly one
   response message, feeds those bytes to its TLS stack, and waits. A server
   flight split across several TDS messages deadlocks the handshake.

## 2. Error numbers are part of the API

Services frequently map SQL Server errors to HTTP statuses. The numbers that
matter in practice:

| Number | Meaning | Typical mapping |
| --- | --- | --- |
| 2601, 2627 | unique index/constraint violation | 409 |
| 547 | foreign key / reference constraint | 409 |
| 515 | cannot insert NULL | 422 |
| 8152, 2628 | string/binary truncation | 422 |
| 50000 | `RAISERROR` from a procedure | 422 |
| 1205 | deadlock victim | 503 |
| 3903 | rollback without `BEGIN` | replaced by the underlying error |

`RAISERROR` text is often compared literally, so message formatting matters as
much as the number.

## 3. The T-SQL corpus

### Shape

Production T-SQL corpora are deployment bundles, not clean schemas:

- files are commonly Windows-1252, not UTF-8;
- most files repeat an idempotent-create shim before `ALTER PROCEDURE`;
- `GO` separators abound, and statements share lines (`END TRY BEGIN CATCH`);
- a line-oriented parser fails immediately.

A representative corpus of several hundred procedures contains roughly:

| Object | Order of magnitude |
| --- | --- |
| Procedures | hundreds |
| Views | dozens to ~100 |
| Triggers | dozens to ~150 |
| Scalar functions | a handful |
| Table types / TVPs | 0–2 |
| `MERGE` | often zero |

### Statement surface

The dominant statements are `SELECT`, `INSERT`, `UPDATE`, `DELETE`, `EXEC`,
`SET`, `DECLARE`, `IF`, `WHILE` and cursors. The expensive features are:

- **Temp tables** (`#t`): thousands of references; `SELECT … INTO #t`,
  `CREATE TABLE #t`, `DROP TABLE #t`, and `OBJECT_ID('tempdb..#t')` guards.
- **Table variables** (`DECLARE @t TABLE`), hundreds of uses.
- **`APPLY`** (`CROSS`/`OUTER`), frequently the main join shape.
- **CTEs**, including recursive.
- **Window functions** (`ROW_NUMBER` dominant, `RANK`/`DENSE_RANK`/`LAG` rarer).
- **Cursors**, usually `LOCAL FORWARD_ONLY FAST_FORWARD` with
  `@@FETCH_STATUS`.
- **Dynamic SQL**, mostly `sp_executesql @var`; the constant
  `sp_executesql N'CREATE PROCEDURE …'` shim is *not* dynamic SQL.
- **`TRY/CATCH` + `RAISERROR`**: rethrow is `RAISERROR(@msg, 16, 1)`, not
  `THROW`.
- **XML list splitting**: `CAST(@csv AS XML).nodes('/M')` +
  `.value('.', 'INT')` is a common way to parse a delimited parameter.
- **Spatial distance**: `GEOGRAPHY::Point(lat, lon, 4326).STDistance(...)` in a
  minority of procedures.
- **`FOR XML PATH('')`** for string aggregation.
- **`NOLOCK`** on a large fraction of reads, and `OPTION(RECOMPILE)` on some.

### Built-in functions

Expect `ISNULL`, `CONVERT`, `DATEADD`, `DATEDIFF`, `OBJECT_ID`, `REPLACE`,
`LEFT`, `CHARINDEX`, `RTRIM`, `SUBSTRING`, `CAST`, `GETDATE`, `ROW_NUMBER`,
`DATEPART`, `LEN`, `ISNUMERIC`, `STUFF`, `ROUND` and friends. Modern functions
(`TRY_CAST`, `FORMAT`, `IIF`, `STRING_SPLIT`, `STRING_AGG`, `OPENJSON`) are
often absent from older corpora — do not build them first.

`@@` globals that matter: `@@FETCH_STATUS`, `@@ROWCOUNT`, `@@DATEFIRST`,
`@@IDENTITY`, `@@TRANCOUNT`, `@@SERVERNAME`.

### Types

The common set is `int`/`bigint`, `numeric`, `money`, `bit`, `varchar`/`char`,
`nvarchar`, `datetime`/`date`/`time`, `varbinary`, `xml`, and a single
`uniqueidentifier` here and there. `datetime2`, `smalldatetime`, `smallint`,
`tinyint`, `text/ntext/image` and `sql_variant` are frequently absent.

### Semantic traps

1. **`ISNULL` is not `COALESCE`.** Its result type is the first argument's, so
   `ISNULL(@varchar, 0)` is `'0'` and `ISNULL(@datetime, '')` is `1900-01-01`.
   It dominates null handling in older code.
2. **`NULL` string concatenation** silently yields `NULL`; `LIKE '%' + @name +
   '%'` returns zero rows when the parameter is null.
3. **Per-expression `COLLATE`** is used to force case- or accent-insensitive
   comparison; collation cannot be a global setting.
4. **`WITH ENCRYPTION`** hides procedure bodies from `OBJECT_DEFINITION`.
5. **`SET DATEFIRST` / `SET DATEFORMAT`** change week bucketing and literal
   parsing; they are session state.
6. **`datetime` has 1/300-second resolution.** Rounding is observable through
   `CONVERT` styles and `DATEDIFF`.
7. **`IDENTITY`** is usually read through `@@IDENTITY`, not `SCOPE_IDENTITY()`.
8. **Nested transactions** are guarded by `@@TRANCOUNT`; `SET XACT_ABORT` is
   often absent. Savepoints are rare.
9. **Triggers read `inserted`/`deleted` as one-row sets.** Multi-row DML takes
   an arbitrary row; emulate that rather than "fixing" it.
10. **Procedures return bare `RETURN`**; results travel as `SELECT`s and
    `OUTPUT` parameters.

### Schema provenance

Older deployments often have **no DDL in source control**: the schema lives in
a database backup. A simulator therefore needs a catalog loader fed by an
exported SQL script, not a `.bak` parser. See `schema/README.md`.

## 4. The public reference implementation

`RyanLamansky/sql-server-simulator` (C#, MIT) proves the whole approach. It
ships an in-process ADO.NET provider and a real TDS server validated against
SqlClient, SSMS, SMO, DacFx, mssql-jdbc, ODBC, pyodbc and tedious.

Reusable ideas:

- **Protocol split:** packet transport (message reassembly, separate from the
  byte stream), token writer (never emit a partial token), type codec
  (encode/decode separated from column metadata), session split by message
  family.
- **TLS:** always on, self-signed certificate, TLS 1.2 pinned for TDS 7.x
  because a TLS 1.3 session ticket desynchronises the PRELOGIN framing.
- **Type encoding:** nullable columns use `INTN`/`BITN`/`DECIMALN`/…, `NOT NULL`
  fixed-width columns use `INT1/2/4/8`/`BIT`/`DATETIME` with no length prefix.
- **Parser:** hand-written tokenizer + recursive descent, precedence climbing,
  a single statement-boundary table.
- **Type invariant:** the static type of an expression must equal the runtime
  type it produces. This is the most valuable invariant to port.
- **Testing:** independent consumers as oracles (real drivers, SMO, EF Core)
  and differential testing against a real server.

What does not transfer: ADO.NET parity, physical 8 KB pages, TDS 8.0 strict,
MARS, API cursors, linked servers, CLR and full-text. The target is one client
stack and the procedures the application calls.

## 5. Conclusions that shape the design

1. **TLS is the first deliverable**, not a hardening step.
2. **RPC `sp_executesql` and text `EXEC` are both mandatory.**
3. **The parser must be statement-oriented**, not line-oriented.
4. **Result sets can be materialised**; procedures build temp tables before
   producing output.
5. **The catalog is the long pole.** Without a loader there is nothing to run.
6. **Fidelity target is the application's observable behaviour**, not SQL
   Server conformance. `NOLOCK` as a no-op and `OPTION(RECOMPILE)` ignored are
   correct choices.
7. **A reusable general SQL parser exists** (`sqlparser`), but T-SQL control
   flow, `EXEC` named arguments, hints and XML methods must be ours.
