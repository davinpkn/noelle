//! Startup acceptance tests for `noelle serve --schema` (C10, C13).
//!
//! C13 drives the failure path. C10 starts the real binary with the committed
//! example schema and asks `sys.tables` over the wire, so the claim covers the
//! `serve --schema` path rather than only `Engine::load_schema`.

use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use noelle_tds::login7::obfuscate_password;
use noelle_tds::packet::{
    DEFAULT_PACKET_SIZE, HEADER_LEN, PacketHeader, PacketType, Status, frame_message,
};
use noelle_tds::prelogin::{Encryption, PreloginRequest, TDS_VERSION_7_4};
use noelle_tds::token::{DoneStatus, token_id};
use noelle_tds::types::type_id;

fn example_schema() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../schema/example.sql")
}

#[test]
fn invalid_schema_exits_nonzero() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let schema = directory.path().join("invalid.sql");
    fs::write(
        &schema,
        "CREATE TABLE dbo.first_table (\n\
         \x20   id int NOT NULL\n\
         );\n\
         GO\n\
         CREATE TABLE dbo.bad_table (\n\
         \x20   id int NOT NULL,\n\
         \x20   doubled int GENERATED ALWAYS AS (id * 2) STORED\n\
         );\n\
         GO\n",
    )
    .expect("write invalid schema");

    let output = Command::new(env!("CARGO_BIN_EXE_noelle"))
        .args(["serve", "--host", "127.0.0.1", "--port", "0", "--schema"])
        .arg(&schema)
        .output()
        .expect("noelle runs");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "an invalid schema must exit non-zero; stderr was:\n{stderr}"
    );
    assert!(
        stderr.contains("bad_table"),
        "startup must name the failing object; stderr was:\n{stderr}"
    );
    assert!(
        stderr.contains("line 5"),
        "startup must name the schema line; stderr was:\n{stderr}"
    );
    assert!(
        stderr.contains("generated column"),
        "startup must name the unsupported construct; stderr was:\n{stderr}"
    );
}

/// The `serve --schema` happy path: start the real binary, log in, and query
/// `sys.tables` for the six tables `schema/example.sql` declares.
#[test]
fn serve_schema_answers_sys_tables() {
    let (server, port) = start_server(&example_schema());
    let reply = query(port, "SELECT COUNT(*) AS table_count FROM sys.tables");
    let (name, count, rows) = single_int_result(&reply);
    assert_eq!(name, "table_count");
    assert_eq!(
        count, 6,
        "schema/example.sql declares six CREATE TABLE statements"
    );
    assert_eq!(rows, 1, "COUNT(*) returns exactly one row");
    drop(server);
}

/// Kills the child even when an assertion panics.
struct Server {
    child: Child,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start_server(schema: &Path) -> (Server, u16) {
    // Bind and release a port: the server reports its port only through logs,
    // and a test-local port keeps parallel test processes independent.
    let port = {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("a free local port");
        listener.local_addr().expect("a bound address").port()
    };
    let child = Command::new(env!("CARGO_BIN_EXE_noelle"))
        .args(["serve", "--host", "127.0.0.1", "--port"])
        .arg(port.to_string())
        .args(["--log", "warn", "--schema"])
        .arg(schema)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the noelle binary starts");
    let mut server = Server { child };
    wait_for_listener(&mut server, port);
    (server, port)
}

fn wait_for_listener(server: &mut Server, port: u16) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return;
        }
        if let Some(status) = server.child.try_wait().expect("child status") {
            let mut stderr = String::new();
            if let Some(pipe) = server.child.stderr.as_mut() {
                let _ = pipe.read_to_string(&mut stderr);
            }
            panic!("noelle exited with {status} before listening on {port}: {stderr}");
        }
        assert!(
            Instant::now() < deadline,
            "noelle did not listen on port {port}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn positional_executesql_accepts_datetimeoffset_arguments() {
    use noelle_tds::types::{write_type_info, write_value};
    use noelle_types::{SqlType, SqlValue};

    let (_server, port) = start_server(&example_schema());
    let mut stream = login(port);
    let mut payload = vec![0xff, 0xff, 10, 0, 0, 0];
    for text in [
        "SELECT DATEPART(hour, @statement) AS h",
        "@statement datetimeoffset(7)",
    ] {
        payload.extend_from_slice(&[0, 0]);
        let ty = SqlType::NVarChar { length: 128 };
        write_type_info(&mut payload, ty, true);
        write_value(&mut payload, ty, true, &SqlValue::String(text.into()));
    }
    payload.push(10);
    payload.extend("@statement".encode_utf16().flat_map(u16::to_le_bytes));
    // 0001-01-02 00:00 UTC, offset -03:00, i.e. 21:00 local the day before.
    payload.extend_from_slice(&[0, 0x2b, 7, 10, 0, 0, 0, 0, 0, 1, 0, 0]);
    payload.extend_from_slice(&(-180_i16).to_le_bytes());
    send_message(&mut stream, PacketType::Rpc, &payload);
    let reply = read_message(&mut stream);
    let expected = query(
        port,
        "SELECT DATEPART(hour, CAST('20260101 21:00' AS datetime)) AS h",
    );
    assert_eq!(single_int_result(&expected).1, 21);
    assert!(reply.starts_with(&expected), "{reply:?}");
}

/// Logs in and returns the one result-set reply payload.
fn query(port: u16, sql: &str) -> Vec<u8> {
    let mut stream = login(port);
    let batch: Vec<u8> = sql.encode_utf16().flat_map(u16::to_le_bytes).collect();
    send_message(&mut stream, PacketType::SqlBatch, &batch);
    read_message(&mut stream)
}

///
/// The client asks for `ENCRYPT_NOT_SUP`: this proof is about schema loading,
/// not the TLS handshake (the interop harness drives the encrypted path).
fn login(port: u16) -> TcpStream {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("the server accepts a client");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("a read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(10)))
        .expect("a write timeout");

    // PRELOGIN options have the same table shape in both directions, so the
    // codec's response encoder builds a valid request.
    send_message(
        &mut stream,
        PacketType::Prelogin,
        &noelle_tds::prelogin::encode_response(Encryption::NotSupported),
    );
    let prelogin = read_message(&mut stream);
    let response = PreloginRequest::parse(&prelogin).expect("a valid PRELOGIN response");
    assert_eq!(response.encryption, Encryption::NotSupported);

    send_message(&mut stream, PacketType::Login7, &login_payload("demo"));
    let login = read_message(&mut stream);
    assert_eq!(
        login.first(),
        Some(&token_id::LOGINACK),
        "login must be acknowledged first"
    );

    stream
}

fn send_message(stream: &mut TcpStream, packet_type: PacketType, payload: &[u8]) {
    let framed = frame_message(packet_type, payload, DEFAULT_PACKET_SIZE, 0, 1);
    stream.write_all(&framed).expect("the request is written");
}

fn read_message(stream: &mut TcpStream) -> Vec<u8> {
    let mut payload = Vec::new();
    loop {
        let mut raw = [0_u8; HEADER_LEN];
        stream
            .read_exact(&mut raw)
            .expect("a complete packet header");
        let header = PacketHeader::parse(raw).expect("a valid packet header");
        let mut body = vec![0_u8; usize::from(header.length) - HEADER_LEN];
        stream
            .read_exact(&mut body)
            .expect("a complete packet body");
        payload.extend_from_slice(&body);
        if header.status.contains(Status::EOM) {
            return payload;
        }
    }
}

/// A minimal `LOGIN7` payload: fixed header, then the variable-length fields.
fn login_payload(database: &str) -> Vec<u8> {
    const FIXED_LEN: usize = 94;
    let mut payload = vec![0_u8; FIXED_LEN];
    payload[4..8].copy_from_slice(&TDS_VERSION_7_4.to_le_bytes());
    payload[8..12].copy_from_slice(&u32::from(DEFAULT_PACKET_SIZE).to_le_bytes());
    payload[24] = 0xE0; // byte order, char, float, use database
    payload[25] = 0x03; // language fatal, set language on

    let mut append = |offset_field: usize, text: &str| {
        let offset = payload.len();
        let units: Vec<u16> = text.encode_utf16().collect();
        for unit in &units {
            payload.extend_from_slice(&unit.to_le_bytes());
        }
        payload[offset_field..offset_field + 2]
            .copy_from_slice(&u16::try_from(offset).expect("offset fits").to_le_bytes());
        payload[offset_field + 2..offset_field + 4].copy_from_slice(
            &u16::try_from(units.len())
                .expect("length fits")
                .to_le_bytes(),
        );
    };
    append(36, "localhost");
    append(40, "sa");
    append(48, "noelle-test");
    append(52, "localhost");
    append(60, "noelle-test");
    append(68, database);

    let password = obfuscate_password(
        &"pw"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>(),
    );
    let password_offset = payload.len();
    payload.extend_from_slice(&password);
    payload[44..46].copy_from_slice(
        &u16::try_from(password_offset)
            .expect("offset fits")
            .to_le_bytes(),
    );
    payload[46..48].copy_from_slice(&2_u16.to_le_bytes());

    let total = u32::try_from(payload.len()).expect("the login fits in u32");
    payload[0..4].copy_from_slice(&total.to_le_bytes());
    payload
}

/// Decodes the single nullable-int result the C10 query returns and asserts
/// the token stream ends cleanly after its `DONE` token.
fn single_int_result(reply: &[u8]) -> (String, i32, u64) {
    assert_eq!(
        reply.first(),
        Some(&token_id::COLMETADATA),
        "the reply starts with COLMETADATA"
    );
    let mut cursor = 1;
    let columns = u16::from_le_bytes([reply[cursor], reply[cursor + 1]]);
    cursor += 2;
    assert_eq!(columns, 1, "one projected column");
    cursor += 4; // user type
    let flags = u16::from_le_bytes([reply[cursor], reply[cursor + 1]]);
    cursor += 2;
    let nullable = flags & 0x0001 != 0;
    let wire_type = reply[cursor];
    cursor += 1;
    match wire_type {
        type_id::INT4 => {}
        type_id::INTN => {
            assert_eq!(reply[cursor], 4, "int metadata length");
            cursor += 1;
        }
        other => panic!("expected an int column, found wire type 0x{other:02X}"),
    }
    let name_len = usize::from(reply[cursor]);
    cursor += 1;
    let units: Vec<u16> = reply[cursor..cursor + name_len * 2]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .collect();
    let name = String::from_utf16(&units).expect("a UTF-16 column name");
    cursor += name_len * 2;

    assert_eq!(reply[cursor], token_id::ROW, "one row follows the metadata");
    cursor += 1;
    if nullable {
        assert_eq!(reply[cursor], 4, "int value length");
        cursor += 1;
    }
    let value = i32::from_le_bytes(
        reply[cursor..cursor + 4]
            .try_into()
            .expect("four value bytes"),
    );
    cursor += 4;

    assert_eq!(reply[cursor], token_id::DONE, "the row is followed by DONE");
    let status = u16::from_le_bytes([reply[cursor + 1], reply[cursor + 2]]);
    assert!(
        !DoneStatus::from_bits_truncate(status).contains(DoneStatus::ERROR),
        "DONE must not report an error"
    );
    let rows = u64::from_le_bytes(
        reply[cursor + 5..cursor + 13]
            .try_into()
            .expect("eight row-count bytes"),
    );
    assert_eq!(cursor + 13, reply.len(), "no bytes follow DONE");
    (name, value, rows)
}
