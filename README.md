# noelle

noelle is a fast, ARM-ready, in-memory SQL Server-compatible database for tests,
written in Rust. It speaks TDS 7.4 over TCP, so your real client stack connects
unchanged.

The goal: **an in-memory, SQL Server-compatible database for integration
tests**. Point your test suite's connection string at noelle instead of a SQL
Server container and get a database that starts in milliseconds, keeps
everything in memory, and runs natively on both `x86_64` and `aarch64` (including
ARM CI runners and Apple Silicon where SQL Server has no native image). It is
similar in spirit to
[sql-server-simulator](https://github.com/RyanLamansky/sql-server-simulator),
but runs as a standalone TDS server over TCP so drivers like `tedious`, `mssql`,
TypeORM, and Kysely connect unchanged.

```text
TDS client ──TDS 7.4──▶ noelle ──▶ in-memory catalog + T-SQL engine
```

noelle loads a T-SQL schema script at startup (`--schema`) and executes stored
procedures, views, triggers, temp tables, and concurrent transactions in memory.

## Status

| Area | State |
| --- | --- |
| PRELOGIN / TLS 1.2 / LOGIN7, SQL batches, RPC (`sp_executesql`, procedures), ATTENTION | works with `tedious` (TDS 7.4) |
| TDS 8.0 strict (TLS before PRELOGIN, ALPN `tds/8.0`) | works with `tedious` in strict mode |
| Queries: joins, `APPLY`, subqueries, CTEs, window functions (`ROWS`/`RANGE` frames), `PIVOT`/`UNPIVOT`, `FOR XML`/`FOR JSON`, `OPENJSON` | works |
| `INSERT`/`UPDATE`/`DELETE`/`MERGE`/`TRUNCATE` with `OUTPUT`, identity, `CHECK`/`FOREIGN KEY` constraints (including `ON DELETE`/`ON UPDATE CASCADE`), and `AFTER`/`INSTEAD OF` triggers | works |
| Procedures, functions (single- and multi-statement), cursors, table variables, temp tables, sequences, `TRY/CATCH`, dynamic SQL | works |
| Transactions, savepoints, lock-based `READ COMMITTED` across sessions, `SNAPSHOT`/`READ_COMMITTED_SNAPSHOT`, deadlocks (1205), `LOCK_TIMEOUT` (1222) | works (row, table, and application locks with before-image rollback) |
| Loading a `.bak` backup directly | experimental for small, quiescent test databases; see [limits](docs/COMPATIBILITY.md#native-backups) |

See [`docs/COMPATIBILITY.md`](docs/COMPATIBILITY.md) for the precise matrix and
[`docs/ROADMAP.md`](docs/ROADMAP.md) for upcoming work.

## Quick start

### Docker (`linux/amd64` and `linux/arm64`)

```bash
docker run --rm -p 1433:1433 ghcr.io/davinpkn/noelle:latest \
  serve --host 0.0.0.0 --port 1433 --database demo
```

Mount a schema script to initialize tables, views, procedures, and triggers at startup:

```bash
docker run --rm -p 1433:1433 -v ./schema.sql:/schema.sql:ro \
  ghcr.io/davinpkn/noelle:latest \
  serve --host 0.0.0.0 --port 1433 --database demo --schema /schema.sql
```

For test harnesses that execute `/opt/mssql-tools18/bin/sqlcmd` (or shell utilities like `mkdir`/`cp`) inside the container, use the multi-arch `tools` variant (`debian:bookworm-slim` + `microsoft/go-sqlcmd`, with `/var/opt/mssql/data` and `/var/opt/mssql/backup` pre-created):

```bash
docker run --rm -p 1433:1433 ghcr.io/davinpkn/noelle:tools
```

### Nix

```bash
nix run github:davinpkn/noelle -- serve --port 1433 --database demo
```

### From source

```bash
nix develop          # optional devshell: rustc, clippy, nextest, deny, fuzz, mutants, …
just check           # fmt + clippy + tests + docs
cargo run -p noelle -- serve --port 1433 --database demo
```

Then point any TDS client at it:

```ts
const config = {
  server: "127.0.0.1",
  options: { port: 1433, database: "demo", encrypt: true, trustServerCertificate: true },
  authentication: { type: "default", options: { userName: "sa", password: "any" } },
};
```

`--database` chooses the database reported by `DB_NAME()` and by the login
`ENVCHANGE`. Any credentials are accepted; this is a test double, not a security
boundary.

Other commands:

```bash
cargo run -p noelle -- doctor     # print protocol/build self-check
just coverage                      # cargo llvm-cov
just fuzz                          # 60s per fuzz target (nightly)
just mutants                       # cargo mutants
```

## Repository layout

```text
crates/noelle-types   SqlType / SqlValue / ResultSet, decimal + temporal rules
crates/noelle-tds     TDS 7.4 codec: packets, prelogin, login7, tokens, RPC, TLS framing
crates/noelle-engine  lexer → parser → AST → executor, catalog, SQL errors
crates/noelle         binary: clap CLI, listener, sessions, TLS certificate
fuzz/                  libFuzzer targets for the codec and the parser
docs/                  architecture, protocol, compatibility, roadmap
schema/                loader contract and a small synthetic example
tests/interop/         harness that drives the server with real tedious
```

## Design constraints

- **No `unsafe`.** Every crate sets `#![forbid(unsafe_code)]`; CI runs
  `cargo geiger` and fails if a noelle crate reports an unsafe expression.
- **No panics on client input.** Malformed packets become `TdsError`; malformed
  SQL becomes an `ERROR` token with a real SQL Server message number.
- **Fidelity, then speed.** A result that differs from SQL Server is a bug
  whatever it saves; after that, speed is the point of the project. Work that
  grows with the square of the data (pairwise checks, per-row scans) is a bug
  too.
- **Portable.** Pure Rust plus `ring`, with no native database underneath,
  built and tested on `x86_64` Linux, `aarch64` Linux, and Apple Silicon.
- **The error number is the API.** Constraint, null, truncation, deadlock and
  user-raised errors carry the numbers clients switch on, not a generic failure.

## Trademarks

noelle is an independent project. It is not affiliated with, endorsed by or
sponsored by Microsoft. SQL Server and T-SQL are trademarks of Microsoft
Corporation; this project uses the names only to describe compatibility.

## License

Licensed under either of

- Apache License, Version 2.0 ([`LICENSE-APACHE`](LICENSE-APACHE))
- MIT license ([`LICENSE-MIT`](LICENSE-MIT))

at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in noelle by you, as defined in the Apache-2.0 license, shall be
dual licensed under the MIT license and the Apache License, Version 2.0,
without any additional terms or conditions.
