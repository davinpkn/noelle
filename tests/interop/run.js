// Drives noelle with a real TDS client (tedious 19): once with classic
// TDS 7.4 + PRELOGIN-negotiated TLS, once with TDS 8.0 strict (TLS starts
// before PRELOGIN, ALPN "tds/8.0").
//
//   noelle serve --port 1433 &
//   NOELLE_PORT=1433 node tests/interop/run.js
//
// It prints one line per statement and exits non-zero on a connection failure.
// SQL errors are printed but do not fail the run: the point is to exercise the
// wire, not to assert SQL semantics.

const path = require("node:path");

// TDS 8.0 strict always validates the server certificate from the socket, so
// a self-signed test certificate needs this. Classic 7.4 mode uses
// trustServerCertificate and does not depend on it.
process.env.NODE_TLS_REJECT_UNAUTHORIZED = "0";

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

const authentication = {
  type: "default",
  options: {
    userName: process.env.NOELLE_USER || "sa",
    password: process.env.NOELLE_PASSWORD || "not-used",
  },
};

const baseOptions = {
  port,
  database,
  trustServerCertificate: true,
  rowCollectionOnRequestCompletion: true,
  debug: process.env.NOELLE_DEBUG
    ? { packet: true, data: true, payload: true, token: true, log: true }
    : undefined,
};

const statements = [
  "SELECT @@VERSION AS version, 1 + 2 AS total, 'ola' AS greeting",
  "SELECT CAST(1.9 AS int) AS truncated, CAST(42 AS varchar(20)) AS text",
  "DECLARE @x int = 4\nSET @x = @x * 2\nSELECT @x AS doubled",
  "SELECT 1 / 0",
];

const modes = [
  { name: "tds7.4", encrypt: true },
  { name: "tds8.0-strict", encrypt: "strict" },
];

let modeIndex = 0;
let exitCode = 0;

function runMode() {
  if (modeIndex >= modes.length) {
    console.log(exitCode === 0 ? "OK" : "FAILED");
    process.exit(exitCode);
  }
  const mode = modes[modeIndex++];
  console.log(`--- ${mode.name} ---`);

  const connection = new tedious.Connection({
    server: host,
    authentication,
    options: { ...baseOptions, encrypt: mode.encrypt },
  });
  let index = 0;
  let movedOn = false;

  const nextMode = () => {
    if (movedOn) {
      return;
    }
    movedOn = true;
    connection.close();
    runMode();
  };

  connection.on("error", (error) => {
    console.error(`${mode.name} CONNECTION ERROR:`, error.message);
    exitCode = 2;
    nextMode();
  });

  connection.on("connect", (error) => {
    if (error) {
      console.error(`${mode.name} CONNECT FAILED:`, error.message);
      exitCode = 3;
      nextMode();
      return;
    }
    const alpn = connection.socket?.alpnProtocol ?? "-";
    console.log(
      `CONNECTED ${mode.name} tds=${connection.tdsVersion} alpn=${alpn}`,
    );
    runNext();
  });

  function runNext() {
    if (index >= statements.length) {
      nextMode();
      return;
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

  connection.connect();
}

runMode();
