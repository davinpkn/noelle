# Schema

noelle does not ship a production schema. The simulator is generic: it loads a
SQL script at startup and serves it.

```text
reference database ──(one-time export)──▶ schema.sql ──▶ catalog loader
```

Keep the real export **outside this repository**. Only a small synthetic
example is committed, so the project stays free of customer data, object names
and connection details.

## Loader contract

```bash
noelle serve --schema /path/to/schema.sql --database demo
```

The file is ordinary T-SQL:

1. `CREATE TABLE` with exact types, nullability, `IDENTITY` seeds and defaults.
2. Primary keys, unique constraints and foreign keys in dependency order.
3. Indexes that matter for uniqueness and lookups.
4. `CREATE VIEW … AS …` in dependency order.
5. `CREATE PROCEDURE` / `CREATE FUNCTION` with bodies.
6. No `USE` and no client-specific `GO` settings.

The loader will execute the file with the same engine that serves clients, so
every DDL construct it accepts is tested by the thing that depends on it. It
fails fast on the first unsupported construct, naming the object and line: a
partial catalog is worse than a clear error.

## Producing a schema file

Any SQL Server database can be exported once with a throwaway container:

```bash
docker run --rm -e ACCEPT_EULA=Y -e MSSQL_SA_PASSWORD=... -p 1433:1433 \
  -v "$PWD:/backup" mcr.microsoft.com/mssql/server:2022-latest

sqlcmd -S localhost -U sa -P ... -Q "
  RESTORE DATABASE demo FROM DISK='/backup/reference.bak'
  WITH REPLACE, MOVE 'demo' TO '/var/opt/mssql/data/demo.mdf',
                'demo_log' TO '/var/opt/mssql/data/demo_log.ldf';"

sqlcmd -S localhost -U sa -P ... -d demo -i scripts/export-schema.sql -o /tmp/schema.sql
```

`scripts/export-schema.sql` (to be written) queries `sys.tables`,
`sys.columns`, `sys.foreign_keys`, `sys.indexes` and `OBJECT_DEFINITION`, and
emits the six sections above. The export is reproducible: regenerate it when
the reference database changes and review the diff.

## Why not parse a backup directly?

A `.bak` is a proprietary page-level format with recovery, allocation and
compression details that are irrelevant to a test double. Exporting DDL once,
with a real server, is cheaper, auditable and reproducible.

## Example schema

`schema/example.sql` is a neutral, hand-written schema used by the committed
tests and the interop harness: a handful of tables with foreign keys, a view, a
scalar function and two procedures that exercise temp tables and DML. It is
deliberately small and has no relationship to any real deployment.

## Fixtures

Per-test data belongs in `tests/fixtures/*.sql`, applied by the test harness.
Keep fixtures small and explicit; they are part of the proof, not a copy of
production.
