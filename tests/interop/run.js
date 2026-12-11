// Drives noelle with a real TDS client (tedious 19, TDS 7.4, encryption on,
// trustServerCertificate).
//
//   noelle serve --port 1433 &
//   NOELLE_PORT=1433 node tests/interop/run.js
//
// It prints one line per statement and exits non-zero on a connection failure.
// SQL errors are printed but do not fail the run: the point is to exercise the
// wire, not to assert SQL semantics.

const path = require("node:path");

function loadTedious() {
  const candidates = [
    "tedious",
    path.join(
      __dirname,
      "..",
      "..",
      "node_modules",
      "tedious",
    ),
  ];
  for (const candidate of candidates) {
    try {
      return require(candidate);
    } catch {
      // try the next candidate
    }
  }
  throw new Error(
    "tedious is not installed. Run `npm install` in tests/interop.",
  );
}

const tedious = loadTedious();
const port = Number(process.env.NOELLE_PORT || "1433");
const host = process.env.NOELLE_HOST || "127.0.0.1";
const database = process.env.NOELLE_DATABASE || "demo";

const config = {
  server: host,
  authentication: {
    type: "default",
    options: {
      userName: process.env.NOELLE_USER || "sa",
      password: process.env.NOELLE_PASSWORD || "not-used",
    },
  },
  options: {
    port,
    database,
    encrypt: true,
    trustServerCertificate: true,
    rowCollectionOnRequestCompletion: true,
    debug: process.env.NOELLE_DEBUG
      ? { packet: true, data: true, payload: true, token: true, log: true }
      : undefined,
  },
};

const statements = [
  "SELECT @@VERSION AS version, 1 + 2 AS total, 'ola' AS greeting",
  "SELECT CAST(1.9 AS int) AS truncated, CAST(42 AS varchar(20)) AS text",
  "DECLARE @x int = 4\nSET @x = @x * 2\nSELECT @x AS doubled",
  "SELECT 1 / 0",
];

const connection = new tedious.Connection(config);

connection.on("error", (error) => {
  console.error("CONNECTION ERROR:", error.message);
  process.exit(2);
});

let index = 0;
function runNext() {
  if (index >= statements.length) {
    connection.close();
    console.log("OK");
    process.exit(0);
  }
  const sql = statements[index++];
  const request = new tedious.Request(sql, (error, rowCount, rows) => {
    if (error) {
      console.log(`SQL ERROR ${error.number}: ${error.message}`);
    } else {
      console.log(`ROWS ${rowCount}: ${JSON.stringify(rows)}`);
    }
    runNext();
  });
  connection.execSqlBatch(request);
}

connection.on("connect", (error) => {
  if (error) {
    console.error("CONNECT FAILED:", error.message);
    process.exit(3);
  }
  require("node:fs").writeSync(1, `CONNECTED tds=${connection.tdsVersion}\n`);
  runNext();
});

connection.connect();
