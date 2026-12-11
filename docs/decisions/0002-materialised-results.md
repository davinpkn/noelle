# ADR 0002 — Materialise result sets; tree-walking executor

- Status: accepted
- Date: 2026-10-23

## Context

The procedure corpus routinely does:

```sql
SELECT ... INTO #temp FROM ...;
UPDATE ... FROM #temp ...;
SELECT ... FROM #temp JOIN ...;
```

and only then produces its final result. It also relies on statement-level
state (`@@ROWCOUNT`, `@@TRANCOUNT`, `@@FETCH_STATUS`) and on errors that abort
a batch mid-way. A streaming volcano executor would complicate all of that for
a workload measured in test fixtures, not production volume.

## Decision

- The executor is a **tree walker over materialised data**. Each statement
  produces a complete `ResultSet` (or an error) before the next statement runs.
- Joins and aggregations materialise their inputs. There is no cost-based
  optimiser and no plan cache.
- The session layer materialises the whole `BatchOutcome` and then writes
  tokens.

## Consequences

- Correct handling of temp tables, `OUTPUT`, `@@ROWCOUNT` and error aborts is
  straightforward.
- Memory is proportional to the result, not the row; fixtures stay small by
  design.
- A pathological join can be quadratic. Acceptable for a test double; if a
  fixture ever needs more, add a hash-join operator, not a streaming rewrite.
- Cancellation (`ATTENTION`) is acknowledged at message boundaries, not
  mid-statement. Documented in `docs/PROTOCOL.md`.
