//! RPC return status and output parameters (C37, C38).
//!
//! The tests drive the same path `Client::execute_rpc` uses for a named
//! procedure — `execute_named_rpc` plus `encode_reply` — and inspect the TDS
//! token bytes, so an `OUTPUT` value and `RETURN 7` are proven at the wire
//! shape, not just in the engine value.

use noelle::session::{encode_reply, execute_named_rpc};
use noelle_engine::{Engine, Session};
use noelle_tds::rpc::RpcParameter;
use noelle_tds::token::token_id;
use noelle_tds::types::type_id;
use noelle_types::{SqlType, SqlValue};

#[test]
fn nonfatal_raises_emit_distinct_error_tokens_before_done() {
    let engine = Engine::new();
    let mut session = Session::new("master", "sa");
    let outcome = engine.execute_dynamic_batch(
        &mut session,
        "RAISERROR('first',16,1); RAISERROR('second',16,2);",
    );
    let reply = encode_reply(&outcome, true);
    let mut cursor = 0;
    for msg in ["first", "second"] {
        assert_eq!(reply[cursor], token_id::ERROR);
        let length = usize::from(u16::from_le_bytes([reply[cursor + 1], reply[cursor + 2]]));
        let payload = &reply[cursor + 3..cursor + 3 + length];
        let text: Vec<_> = msg.encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert!(payload.windows(text.len()).any(|bytes| bytes == text));
        cursor += 3 + length;
    }
    assert_eq!(reply[cursor], token_id::DONE);
}

fn return_status(reply: &[u8]) -> Option<i32> {
    let position = reply
        .iter()
        .rposition(|byte| *byte == token_id::RETURN_STATUS)?;
    let bytes: [u8; 4] = reply.get(position + 1..position + 5)?.try_into().ok()?;
    Some(i32::from_le_bytes(bytes))
}

#[test]
fn return_status_seven() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let created = engine.execute(
        &mut session,
        r"
CREATE PROCEDURE dbo.p_seven
AS
BEGIN
    RETURN 7
END
",
    );
    assert!(created.error.is_none(), "{:?}", created.error);

    let outcome = execute_named_rpc(&engine, &mut session, "dbo.p_seven", &[]);
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.return_status, Some(7));

    let reply = encode_reply(&outcome, true);
    assert_eq!(return_status(&reply), Some(7));
}

#[test]
fn output_parameter_is_returnvalue() {
    let engine = Engine::new();
    let mut session = Session::new("demo", "sa");
    let created = engine.execute(
        &mut session,
        r"
CREATE PROCEDURE dbo.p_output
    @out int OUTPUT
AS
BEGIN
    SET @out = 21 * 2
END
",
    );
    assert!(created.error.is_none(), "{:?}", created.error);

    let parameters = [RpcParameter {
        name: "out".to_owned(),
        status: 0x01,
        declared: SqlType::Int,
        value: SqlValue::Null,
    }];
    let outcome = execute_named_rpc(&engine, &mut session, "dbo.p_output", &parameters);
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(outcome.output_parameters.len(), 1);
    assert_eq!(outcome.output_parameters[0].value, SqlValue::Int(42));

    let reply = encode_reply(&outcome, true);
    let position = reply
        .iter()
        .position(|byte| *byte == token_id::RETURNVALUE)
        .expect("reply carries a RETURNVALUE token");
    let mut cursor = position + 1;
    assert_eq!(
        u16::from_le_bytes([reply[cursor], reply[cursor + 1]]),
        1,
        "parameter ordinal"
    );
    cursor += 2;
    let name_len = usize::from(reply[cursor]);
    assert_eq!(name_len, 3, "parameter name length");
    cursor += 1;
    let name: Vec<u16> = reply[cursor..cursor + name_len * 2]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .collect();
    assert_eq!(String::from_utf16(&name).unwrap(), "out");
    cursor += name_len * 2;
    assert_eq!(reply[cursor], 0x01, "OUTPUT status bit");
    cursor += 1;
    assert_eq!(&reply[cursor..cursor + 4], &[0, 0, 0, 0], "user type");
    cursor += 4;
    assert_eq!(
        u16::from_le_bytes([reply[cursor], reply[cursor + 1]]),
        1,
        "nullable flag"
    );
    cursor += 2;
    assert_eq!(reply[cursor], type_id::INTN, "int metadata");
    cursor += 1;
    assert_eq!(reply[cursor], 4, "int metadata length");
    cursor += 1;
    assert_eq!(reply[cursor], 4, "int value length");
    cursor += 1;
    let value = i32::from_le_bytes(
        reply[cursor..cursor + 4]
            .try_into()
            .expect("four value bytes"),
    );
    assert_eq!(value, 42, "the written value travels in the token");
    cursor += 4;
    assert_eq!(
        reply[cursor],
        token_id::RETURN_STATUS,
        "the value is the last field of RETURNVALUE"
    );
    assert_eq!(
        i32::from_le_bytes(reply[cursor + 1..cursor + 5].try_into().unwrap()),
        0,
        "the procedure returns status 0"
    );
    assert_eq!(
        cursor + 5,
        reply.len(),
        "no bytes may follow the RPC token stream"
    );
}
