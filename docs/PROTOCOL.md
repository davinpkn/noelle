# TDS support

noelle implements **TDS 7.4** (`0x74000004`), the version `tedious@19`
negotiates by default and the one SQL Server 2022 answers. TDS 7.0–7.3 clients
are accepted and answered with a 7.4 `LOGINACK`.

## Handshake

```text
client                                   noelle
  │ PRELOGIN (type 18)                       │
  ├─────────────────────────────────────────▶│
  │                                          │ parse option table
  │◀──────────── PRELOGIN response ──────────┤ VERSION 16.0.1000.6, ENCRYPTION
  │                                          │
  │ TLS ClientHello, wrapped in PRELOGIN     │
  ├─────────────────────────────────────────▶│ rustls (TLS 1.2 only)
  │◀──────── TLS server flight, wrapped ─────┤ one TDS message per flight
  │ TLS Finished, wrapped in PRELOGIN        │
  ├─────────────────────────────────────────▶│
  │                                          │ switch to pass-through
  │ LOGIN7 (type 16), inside TLS             │
  ├─────────────────────────────────────────▶│
  │◀─ LOGINACK, ENVCHANGE×3, FEATUREEXTACK,  │
  │   DONE                                   │
  │                                          │
  │ SQLBatch / RPC / Attention               │
  ├─────────────────────────────────────────▶│
  │◀─ tokens                                │
```

### Why TLS 1.2

TDS 7.x wraps **only the handshake** in `PRELOGIN` packets. After the handshake,
TDS packets travel as ordinary TLS records. TLS 1.3 sends `NewSessionTicket`
after the handshake, which can land outside the framing window and desync the
connection. noelle pins TLS 1.2, as the C# reference implementation does.

### Why writes are coalesced

`tedious`'s handshake is lock-step: it sends one `PRELOGIN` message, then reads
**exactly one** response message, feeds those bytes to its TLS stack, and waits.
If rustls' server flight is emitted as several TDS messages, the client consumes
the first and blocks forever. `PreloginFramed` therefore buffers handshake bytes
and frames them on `flush` as a single message (multiple packets, `EOM` on the
last).

## Packet layer

| Element | Support |
| --- | --- |
| Packet header (type, status, length, SPID, packet id, window) | yes |
| Message reassembly by `EOM` | yes |
| Message splitting at the negotiated packet size (512–32767, default 4096) | yes |
| `PRELOGIN` (18) | yes |
| `LOGIN7` (16) | yes |
| `SQLBatch` (1) | yes (UTF-16LE, `AllHeaders` stripped) |
| `RPC` (3) | yes for `sp_executesql` |
| `Attention` (6) | acknowledged with `DONE(ATTENTION)`; no in-flight cancellation |
| `Reply` (4) | yes |
| `TransactionManager` (14) | rejected (tedious uses SQL text for transactions) |
| `BulkLoad` (7) | rejected |
| MARS / SMP | no |

`AllHeaders` (TDS 7.2+) prefixes both `SQLBatch` and `RPC`. For a transaction
descriptor the block is 22 bytes: `total = 22`, `header_len = 18`, type 2, an
8-byte descriptor, and the outstanding-request count.

## Login

Decoded from `LOGIN7`: TDS version, packet size, host/user/password/application/
server/interface/language/database names, client id, SSPI blob and the change-
password field. The password is de-obfuscated with XOR `0xA5` followed by a
nibble swap.

Policy: any user and password are accepted. Integrated authentication (`SSPI`)
is refused with 18456 because noelle does not implement it. This is a test
double bound to localhost by default, not an auth boundary.

## Tokens written by the server

| Token | Notes |
| --- | --- |
| `LOGINACK` (0xAD) | interface 1 (SQL), TDS 7.4, program `noelle`, version 16.0.1000 |
| `ENVCHANGE` (0xE3) | database (1), packet size (4), collation (7) |
| `FEATUREEXTACK` (0xAE) | terminator-only; no feature data is echoed |
| `COLMETADATA` (0x81) | user type 0, nullable flag, `TYPE_INFO`, column name |
| `ROW` (0xD1) | values in column order |
| `DONE` / `DONEPROC` / `DONEINPROC` (0xFD/0xFE/0xFF) | status, current command, row count |
| `ERROR` (0xAA) / `INFO` (0xAB) | number, state, class, message (`US_VARCHAR`), server, procedure, line |
| `RETURNSTATUS` (0x79) | sent for RPC responses |

Two layout traps are covered by tests:

- `ERROR`/`INFO` **messages** use `US_VARCHAR` (2-byte character count);
  server/procedure names use `B_VARCHAR` (1-byte count).
- `DONE` carries an 8-byte row count on TDS 7.2+.

## Type codec

| SQL type | TDS encoding |
| --- | --- |
| `tinyint/smallint/int/bigint` | `INTN` (nullable) or `INT1/2/4/8` (not null) |
| `bit` | `BITN` or `BIT` |
| `real/float` | `FLTN` or `FLT4/FLT8` |
| `money/smallmoney` | `MONEYN` or `MONEY/MONEY4` |
| `numeric/decimal` | `DECIMALN`, width 5/9/13/17 by precision, sign byte + little-endian magnitude |
| `char/varchar` | `BIGCHAR`/`BIGVARCHAR` + collation; `(max)` uses PLP |
| `nchar/nvarchar` | `NCHAR`/`NVARCHAR` + collation; `MAXLEN` in bytes, `(max)` = `0xFFFF` + PLP |
| `binary/varbinary` | `BIGBINARY`/`BIGVARBIN`; `(max)` uses PLP |
| `date/time/datetime2` | `DATEN`/`TIMEN`/`DATETIME2N`, scale-dependent lengths |
| `datetime/smalldatetime` | `DATETIMN` or `DATETIME/DATETIM4`, 1/300-second resolution |
| `uniqueidentifier` | `GUIDN`, mixed-endian 16 bytes |
| `xml` | `XML` + PLP UTF-16 |

Notes:

- Decimal sign byte is **1 = positive, 0 = negative**.
- `datetime` is rounded to the nearest 1/300 second on encode and decode;
  truncation would turn `…59.997` into `…59.996`.
- Non-`N` strings are encoded with the collation code page (CP1252 here), not
  UTF-8.
- Fixed-width `NOT NULL` columns omit the length prefix; nullable columns use
  the `*N` token and a 1-byte (or 2-byte for `BIG*`) length.

## RPC

`sp_executesql` is ProcID **10**. Parameters arrive as name (`B_VARCHAR`),
status byte, `TYPE_INFO`, value. `@statement` and `@params` are `nvarchar(max)`
and therefore PLP. `@params` is parsed for metadata; the declared types on the
wire are authoritative for binding.

Other ProcIDs (`sp_prepare`, `sp_execute`, cursor procedures) are reported as
unsupported (Msg 51000) rather than mis-executed.

## TDS 8.0 strict

A strict client sends a TLS `ClientHello` before any TDS packet. The first
byte on the socket is therefore `0x16` (a TLS handshake record) rather than a
TDS packet type. noelle peeks that byte, accepts TLS 1.2 with the ALPN token
`tds/8.0`, and then reads `PRELOGIN` and `LOGIN7` inside the TLS stream. There
is no second handshake. `trustServerCertificate` is a TDS 7.x option: a strict
client always validates the certificate on the socket, so a self-signed test
certificate must be trusted or validation disabled in the client.

## Not implemented

| Feature | Behaviour |
| --- | --- |
| MARS | prelogin answers MARS off |
| Integrated auth | 18456 |
| Bulk copy | Msg 51000 |
| Server cursors / `sp_cursor*` | Msg 51000 |
| `SET` options via TransactionManager | Msg 51000 |
| Cancellation | `ATTENTION` is acknowledged; the current statement is not interrupted |
