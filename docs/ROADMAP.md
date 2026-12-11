# Roadmap

Ordered by what unblocks real-world integration test suites. Each phase has an
exit criterion that is observable from a real TDS client.

The goal is an in-memory, SQL Server-compatible database that runs integration
test suites quickly, without a SQL Server container, on both `x86_64` and
`aarch64`.

## Done: wire, catalog, SQL surface (phases 0–5)

- TDS 7.4 over TLS, `SQLBatch`, `sp_executesql` and procedure RPCs, ATTENTION.
- Catalog loaded from a schema script; `sys.*` and `INFORMATION_SCHEMA` shims.
- DML with constraints and the error numbers clients map; triggers.
- Queries, CTEs, window functions, `PIVOT`, `FOR XML`/`FOR JSON`, `OPENJSON`.
- Procedures, functions, cursors, table variables, temp tables, `TRY/CATCH`,
  dynamic SQL.
- Transactions and lock-based `READ COMMITTED` across sessions, deadlocks and
  `LOCK_TIMEOUT`.

## Phase 6 — integration suite parity (current)

- Close remaining T-SQL and TDS gaps uncovered by real-world integration suites
  with stored procedures, triggers, and concurrent transactions.
- Every fix lands with a neutral regression test in noelle; application test
  suites are never weakened to accommodate noelle.

## Phase 7 — speed

- Profile hot statement shapes (`NOELLE_PROFILE=1`) on release builds.
- Eliminate quadratic work (pairwise checks, unnecessary full scans, redundant
  batch reparsing) while keeping results identical to SQL Server.

## Phase 8 — parallel test runners

- Support multiple test worker processes running concurrently against a single
  noelle instance without false lock contention.

## Phase 9 — ARM64 & packaging

- Build and test natively on `x86_64-unknown-linux-gnu`,
  `aarch64-unknown-linux-gnu`, and `aarch64-apple-darwin`.
- Ship prebuilt release binaries, a multi-arch container image (`linux/amd64`,
  `linux/arm64`), and a Nix package.

## Later

- Load a SQL Server `.bak` backup directly instead of a schema script exported
  from one.
- The remaining "no" rows in `docs/COMPATIBILITY.md` (synonyms, full-text
  search, `geometry`, `sql_variant`) as workloads require them.

## Cross-cutting

- Every new error path gets a real SQL Server message number and a test.
- Every new type encoding gets a round-trip property or table test.
- `cargo deny`, `audit`, `machete`, `geiger`, `mutants`, and `llvm-cov` stay
  green.
- Keep `docs/COMPATIBILITY.md` current; a feature that is not listed is not
  promised.
