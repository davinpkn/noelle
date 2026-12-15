"""Measure statement scaling using the release profile example."""

import argparse
import os
from pathlib import Path
import subprocess
import tempfile

SCHEMA = """
CREATE TABLE dest (id INT PRIMARY KEY, v INT);
CREATE TABLE src (id INT PRIMARY KEY, v INT);
INSERT INTO dest (id,v)
SELECT TOP ({rows}) ROW_NUMBER() OVER (ORDER BY (SELECT NULL)), 0
FROM sys.all_columns a CROSS JOIN sys.all_columns b;
INSERT INTO src SELECT id, id FROM dest;
"""
CASES = {
    "nextid": """DECLARE @i INT = 1, @id INT;
                 WHILE @i <= 100 BEGIN
                     SELECT @id = ISNULL(MAX(id), 0) + 1 FROM dest;
                     INSERT INTO dest VALUES (@id, @i);
                     SET @i = @i + 1;
                 END;""",
    "trigger": """DECLARE @i INT = 1;
                  WHILE @i <= {rows} BEGIN
                      INSERT INTO dest VALUES (-@i, @i);
                      SET @i = @i + 1;
                  END;""",
    "append": """BEGIN TRAN;
                 DECLARE @i INT = 1;
                 WHILE @i <= {rows} BEGIN
                     INSERT INTO dest VALUES (-@i, @i);
                     SET @i = @i + 1;
                 END;
                 COMMIT;""",
    "point": """CREATE TABLE #work (id INT PRIMARY KEY, v INT);
                INSERT INTO #work SELECT id, v FROM dest;
                DECLARE @id INT = 1;
                WHILE @id <= 100 BEGIN
                    UPDATE #work SET v = v + 1 WHERE id = @id;
                    SET @id = @id + 1;
                END""",
    "apply": """SELECT d.id, x.best FROM dest d OUTER APPLY
                (SELECT MAX(s.id) AS best FROM src s
                 WHERE s.v = d.v AND s.id = d.id) x""",
    "wide": """SELECT d.id, s.payload, t.payload FROM dest d
               JOIN src s ON d.id = s.id LEFT JOIN src t ON t.id = d.id""",
    "update": "UPDATE d SET v = s.v FROM dest d JOIN src s ON d.id = s.id;",
    "delete": "DELETE d FROM dest d JOIN src s ON d.id = s.id;",
    "pivot": """SELECT id, [A] FROM (SELECT id, 'A' AS tag, v FROM src) AS s
                PIVOT (SUM(v) FOR tag IN ([A])) AS p;""",
    "merge": """MERGE INTO dest AS d USING src AS s ON d.id = s.id
                WHEN MATCHED THEN UPDATE SET d.v = s.v;""",
}


def run(binary, case, rows, directory):
    schema = directory / "schema.sql"
    sql = directory / "batch.sql"
    setup = SCHEMA.format(rows=rows)
    if case == "trigger":
        setup += """
GO
CREATE TRIGGER audit_dest ON dest AFTER INSERT AS
BEGIN
    SET NOCOUNT ON;
    INSERT INTO src SELECT id, v FROM inserted;
END
GO
"""
    elif case == "apply":
        setup = setup.replace("SELECT id, id", "SELECT id, id % 4")
    elif case == "wide":
        setup = setup.replace("src (id INT PRIMARY KEY, v INT)",
                              "src (id INT PRIMARY KEY, v INT, payload VARCHAR(1024))")
        setup = setup.replace("SELECT id, id", "SELECT id, id, REPLICATE('a', 1024)")
    schema.write_text(setup)
    sql.write_text(CASES[case].format(rows=rows))
    result = subprocess.run(
        [binary, schema, sql], text=True, stdout=subprocess.PIPE, check=True
    )
    samples = result.stdout.splitlines()
    field = "result_rows" if case in ("apply", "wide", "pivot") else "affected"
    expected_count = {"point": rows + 100, "nextid": 100}.get(case, rows)
    expected = f"{field}={expected_count}"
    if len(samples) != 6 or any(expected not in line.split() for line in samples[:-1]):
        raise RuntimeError(f"unexpected {case} result: {result.stdout}")
    print(f"{case:8} {rows:6}  {samples[-1]}", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", default="target/release/examples/profile")
    parser.add_argument("--cases", nargs="+", choices=CASES, default=list(CASES))
    args = parser.parse_args()
    if "NOELLE_PROFILE" in os.environ:
        parser.error("unset NOELLE_PROFILE for wall-time measurements")
    with tempfile.TemporaryDirectory() as temp:
        for name in args.cases:
            for size in (1000, 2000, 4000):
                run(args.binary, name, size, Path(temp))
