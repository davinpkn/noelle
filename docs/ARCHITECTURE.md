# Architecture

noelle is four crates with one direction of dependency. The split exists so
that the wire codec, the SQL semantics and the process wiring can be tested and
changed independently.

```text
                 ┌──────────────────────────────┐
                 │           noelle            │  binary
                 │  clap CLI, TcpListener,      │
                 │  session loop, TLS cert      │
                 └──────────────┬───────────────┘
                                │
              ┌─────────────────┴─────────────────┐
              │                                   │
   ┌──────────▼──────────┐             ┌──────────▼──────────┐
   │      noelle-tds    │             │    noelle-engine   │
   │ packets, prelogin,  │             │ frontend → IR →     │
   │ login7, tokens,     │             │ executor, catalog,  │
   │ types, RPC, TLS     │             │ errors              │
   └──────────┬──────────┘             └──────────┬──────────┘
              │                                   │
              └─────────────────┬─────────────────┘
                       ┌────────▼────────┐
                       │  noelle-types  │
                       │ SqlType, Value, │
                       │ Column, Result  │
                       └─────────────────┘
```

## Crate responsibilities

### `noelle-types`

The shared vocabulary. `SqlType` carries SQL Server's declared type, including
`varchar(max)`'s `0xFFFF` sentinel and decimal precision/scale. `SqlValue` is
the runtime value. `Column` and `ResultSet` are what the executor hands to the
token writer.

Deliberately absent: collation objects, storage pages, expression trees. Types
are values, not a catalog.

### `noelle-tds`

The wire, and only the wire. It knows how to:

- reassemble TDS messages from packets and split messages back into packets
  (`packet.rs`);
- negotiate `PRELOGIN` and wrap/unwrap the TLS handshake (`prelogin.rs`,
  `tls.rs`);
- decode `LOGIN7`, including the nibble-swap/XOR password transform
  (`login7.rs`);
- encode `COLMETADATA`, `ROW`, `DONE`, `ERROR`, `INFO`, `ENVCHANGE` and
  `LOGINACK` (`token.rs`);
- encode and decode the TDS type system (`types.rs`);
- parse RPC requests, chiefly `sp_executesql` (`rpc.rs`).

It does **not** know what a table is, and it must not panic on input. Every
read goes through a bounds-checked `Reader`; every write builds a token body in
a scratch buffer and appends it whole.

Two wire facts are encoded in the design because they are easy to get wrong:

1. `AllHeaders` (TDS 7.2+) prefixes SQL batches and RPCs. Its total length
   satisfies `total = 4 + header_len`; the header itself is 18 bytes for a
   transaction descriptor.
2. ERROR/INFO **messages** are `US_VARCHAR` (2-byte character count) while
   server and procedure names are `B_VARCHAR` (1-byte count).

### `noelle-engine`

The SQL surface:

```text
source ──frontend──▶ IR ──executor──▶ BatchOutcome
             │                          │
             ├─ procedural (GO, control flow, EXEC, procedures)
             └─ sqlparser adapter (SELECT, DML, DDL)
                                        │
                                        ├─ ResultSet (COLMETADATA + ROW)
                                        ├─ InfoMessage (INFO)
                                        └─ EngineError (ERROR + DONE_ERROR)
```

- The front end is split at the T-SQL boundary. `frontend::procedural`
  tokenizes batches, finds statements without semicolons and parses the
  procedural constructs; `frontend::sqlparser_adapter` is the only module that
  names `sqlparser` and lowers its AST into [`noelle_engine::ir`].
- The tokenizer is character-oriented, not line-oriented: the procedure corpus
  puts `END TRY BEGIN CATCH` on one line and strings across lines.
- The IR is noelle-owned. `sqlparser`'s enums are closed, so T-SQL `EXEC`
  named arguments, `TRY/CATCH` and query hints live in `ir`, not in the adapter.
- The executor is a tree walker over materialised relations
  ([ADR 0002](decisions/0002-materialised-results.md)). Its access paths keep
  the work proportional to the rows a statement touches; see
  [Access paths](#access-paths).
- `EngineError` carries `number`, `class`, `state`, `message` and `line`, so the
  session layer can emit the exact `ERROR` token without translation tables.

`Executor` has no async, no I/O and no knowledge of TDS. That is what makes the
SQL surface testable with plain `#[test]`.

### `noelle`

Process wiring:

- `cli.rs` — `serve` and `doctor`.
- `server.rs` — bind, TLS configuration, accept loop, self-signed certificate.
- `session.rs` — prelogin → TLS → login → request loop, and the conversion from
  `BatchOutcome` to tokens.

The session is generic over `AsyncRead + AsyncWrite + Unpin`, so the same code
runs over a `TcpStream`, a `TlsStream`, or a `tokio::io::duplex` in tests.

## Session lifecycle

```text
accept
  │
  ├─ read PRELOGIN ──▶ encrypt on? ──yes──▶ TLS accept over PreloginFramed
  │                        │                  │
  │                        no                 └─ set passthrough, read LOGIN7
  │                        └──────────────────────▶ read LOGIN7
  │
  ├─ LOGINACK + ENVCHANGE(database, packet size, collation) + FEATUREEXTACK + DONE
  │
  └─ loop
       ├─ SQLBatch  → strip AllHeaders → UTF-16LE → engine.execute
       ├─ RPC       → parse → sp_executesql → bind @params → engine.execute
       ├─ Attention → cancel the running request, DONE(ATTENTION)
       └─ else      → ERROR 51000 (unsupported packet family)
```

`sp_executesql` parameters are bound into the session's variable map using the
declared type carried on the wire. The statement text then sees `@p1` exactly as
if it had been declared.

Each request runs on a blocking worker thread while the session task keeps
reading the socket, so an ATTENTION or a disconnect cancels the request instead
of waiting for it. A request starts by clearing the cancel and kill flags an
earlier request may have left.

## Concurrency

One process serves every test worker, so sessions really run at once.

- **Catalog latch.** The catalog is an `RwLock` of copy-on-write objects
  (`Arc` per table). A statement reads under the read latch and writes under
  the write latch, briefly; it never waits for another session while holding
  either.
- **Locks.** Isolation is SQL Server's lock-based READ COMMITTED
  ([ADR 0003](decisions/0003-lock-based-read-committed.md)): row, table,
  application and schema locks in S/U/X modes, held for the statement or the
  transaction. A statement that meets another session's lock undoes itself,
  returns the internal lock-wait signal, waits with no latch held, and runs
  again. The waits-for graph picks deadlock victims (1205); `SET LOCK_TIMEOUT`
  bounds a wait (1222).
- **What a reader waits for.** Only rows it could actually read: rows that
  pass the statement's filters and, for a join probe, rows its keys reach.
  Waiting on more than SQL Server's plan touches turns into false blocking and
  timeouts in tests that hold a row open on purpose.
- **Undo.** A transaction restores what it touched from a first-write snapshot
  plus a per-row undo log; an autocommit statement on a table with triggers runs
  in an implicit transaction so a trigger's error can undo it.

## Access paths

The point of the project is a faster suite, so the executor avoids work that
grows with the product or the square of the data:

| Situation | Path |
| --- | --- |
| `WHERE col = value` on a base table, temp table or table variable | hash seek on that column, built once per statement |
| `JOIN … ON right.col = left.expr` | index probe: only right rows whose key a left row names |
| `WHERE` conjuncts over one `FROM` item | applied to that item before it is joined (comma joins, `CROSS JOIN`, and the first table of a join chain) |
| uncorrelated subquery | run once per statement |
| `EXISTS` correlated only by equalities | hash semi-join over the inner rows |
| key, unique-index and foreign-key checks | hash sets of keys per statement |
| scalar user function | runs in a session that carries no copy of the caller's data |

Logical reads (`sys.dm_exec_sessions.logical_reads`) are counted in 8 KB
pages as SQL Server's plan would read them, independently of the path noelle
actually took.

## Platforms

Pure Rust over `tokio` and `rustls` with `ring`; no native database, no
platform-specific code. CI builds and tests on x86_64 Linux. aarch64 Linux is a
target (ARM CI runners have no SQL Server image) and is tracked in the roadmap
until a build proves it.

## Invariants

1. **`#![forbid(unsafe_code)]` everywhere.** CI additionally runs
   `cargo geiger` and fails if a noelle crate reports an unsafe expression.
2. **Client bytes are untrusted.** All parsers are total over arbitrary input;
   `fuzz/` exercises packet framing, prelogin, login7 and the SQL parser.
3. **A token is written whole or not at all.** Each `TokenWriter` helper builds
   its payload first, then prefixes the length.
4. **Static and runtime types agree.** A `Column`'s `SqlType` is what
   `write_value` uses for the row. There is no second conversion table.
5. **Errors are values, not panics.** `EngineError` is returned; the session
   decides whether it becomes `ERROR` + `DONE_ERROR`.
6. **Wire and engine stay separable.** The engine does not depend on
   `noelle-tds`; the TDS crate depends only on `noelle-types`.

## Testing strategy

| Layer | Approach |
| --- | --- |
| Types | unit tests for display/scale; `proptest` for decimal/date/text round-trips |
| TDS codec | table tests per token; `proptest` for packet framing; `fuzz/tds_message` |
| Prelogin/Login7 | hand-built payloads; `fuzz/prelogin`, `fuzz/login7` |
| SQL | one test per statement/function/error number; `fuzz/sql_batch` |
| End to end | `tests/interop/run.js` drives the binary with real `tedious` 19 (TDS 7.4, TLS, `sp_executesql`) |

The end-to-end harness is intentionally outside `cargo test`: it is the only
test that proves the wire is consumable by the client the application actually
uses. It runs against a `noelle serve` on a free port.

## Adding a feature

1. Decide the layer: wire concern → `noelle-tds`; semantics → `noelle-engine`.
2. Add the smallest type or AST node that expresses it.
3. Write the failing test first: a token round-trip, an engine result, or an
   error number.
4. Implement, then extend `docs/COMPATIBILITY.md`.
5. If it is observable on the wire, extend `tests/interop/run.js` with one
   statement that exercises it.

## Deliberate non-goals

- A cost-based optimiser or a physical storage format. The access paths above
  are fixed rules, not a planner.
- TDS 8.0 strict, MARS, API cursors, bulk copy.
- A hardened security boundary. Authentication is "accept anything" by design;
  the server binds to localhost by default.
