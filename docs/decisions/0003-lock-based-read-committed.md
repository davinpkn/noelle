# ADR 0003 — Lock-based READ COMMITTED isolation

- Status: accepted
- Date: 2026-10-28
- Supersedes: the earlier design where a transaction kept a first-write
  snapshot and rolled back per object, without reader isolation

## Context

The target database runs with `READ_COMMITTED_SNAPSHOT` off and snapshot
isolation off, so SQL Server's default level is lock-based: a writer holds
exclusive row locks until its transaction ends, a reader waits on them, and
`NOLOCK` skips the wait. An application suite that relies on that behaviour
(cancel-on-disconnect, idempotent upserts with `UPDLOCK, HOLDLOCK`,
`sp_getapplock` serialisation) cannot pass against a server where every
session sees every other session's uncommitted rows.

The engine keeps rows in memory and runs each statement under the catalog
latch (`RwLock<Catalog>`), so a statement cannot block halfway through without
stalling every other session.

## Decision

- A process-wide lock manager grants shared, update and exclusive locks on
  rows (keyed by primary-key values), tables and application-lock names, with
  statement, transaction or session duration.
- A statement only *tries* its locks while it holds the latch. On a conflict it
  fails with an internal lock-wait signal, which the existing statement
  atomicity already undoes. The executor then waits, with no latch held, and
  runs the statement again. `IF`/`WHILE` conditions retry on their own, so a
  compound statement is never repeated.
- Writers lock every row key they remove, change or add (the whole table when
  it has no primary key) and keep the old rows as before-images.
- READ COMMITTED readers take no locks; they wait for another session's
  exclusive row when that row, or its before-image, could pass the statement's
  single-table `WHERE` conjuncts. `NOLOCK`, `READUNCOMMITTED` and
  `READ UNCOMMITTED` skip the wait. `UPDLOCK`, `XLOCK`, `HOLDLOCK`,
  `SERIALIZABLE`/`REPEATABLE READ` and `TABLOCK[X]` take real locks.
  `HOLDLOCK` that finds no row locks the primary-key value its filter names
  (the table when it names none), standing in for a key-range lock.
- `ALTER TABLE`, `DROP TABLE` and `TRUNCATE` lock the table exclusively.
- Waits detect deadlocks (Msg 1205, the victim's transaction is rolled back),
  honour `SET LOCK_TIMEOUT` (Msg 1222) and `ATTENTION`, and are visible in
  `sys.dm_exec_requests` with `blocking_session_id` and an `LCK_M_*` wait type.
- Catalog objects are shared behind `Arc`, so a statement's before-image and a
  transaction's first-write snapshot copy pointers, not rows.

## Consequences

- A statement that waits is executed again from the start; side effects that
  happen before its first conflict inside the same statement (an
  `INSERT … EXEC` procedure body) run twice.
- There are no intent locks, no lock escalation and no key-range locks beyond
  the `HOLDLOCK` stand-in. A reader's filter is evaluated per table, so a
  predicate that spans tables does not narrow the wait.
- `READ_COMMITTED_SNAPSHOT` and `SNAPSHOT` isolation are not modelled:
  `SNAPSHOT` behaves like READ COMMITTED.
