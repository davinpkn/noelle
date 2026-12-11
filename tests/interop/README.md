# Interop harness

`run.js` drives a running `noelle` with **real `tedious` 19**, the same TDS
client many TypeScript SQL Server stacks use. It is the only test that proves
the wire is consumable by a real client.

## Run

```bash
# terminal 1
cargo run -p noelle -- serve --port 1433

# terminal 2
cd tests/interop
npm install          # once
NOELLE_PORT=1433 node run.js
```

Run `npm install` once in this directory; the harness has no other fallback.

Environment variables: `NOELLE_HOST` (default `127.0.0.1`), `NOELLE_PORT`
(default `1433`), `NOELLE_DATABASE` (default `demo`), `NOELLE_USER`,
`NOELLE_PASSWORD`.

## What it covers

| Statement | Proves |
| --- | --- |
| `SELECT @@VERSION, 1 + 2, 'ola'` | prelogin, TLS, login, `COLMETADATA`, `NVarChar(max)` PLP, `DECIMALN`, `ROW`, `DONE` |
| `SELECT CAST(1.9 AS int), CAST(42 AS varchar(20))` | type narrowing and string conversion |
| `DECLARE @x int = 4; SET @x = @x * 2; SELECT @x` | multi-statement batch, variables, arithmetic |
| `SELECT 1 / 0` | `ERROR` token with Msg 8134 and `DONE_ERROR` |

Exit codes: `0` all statements ran, `2` connection error, `3` login failed.
SQL errors are printed but do not fail the run (the last one is expected).

## Adding coverage

Append a statement and assert on the printed `ROWS`/`SQL ERROR` line in a shell
check, or extend the script to exit non-zero when a specific expectation is not
met. Keep it small: this complements, not replaces, the engine tests.
