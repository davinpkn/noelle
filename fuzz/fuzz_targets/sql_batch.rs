#![no_main]

use libfuzzer_sys::fuzz_target;
use noelle_engine::{Engine, Session};

fuzz_target!(|data: &[u8]| {
    let Ok(sql) = std::str::from_utf8(data) else {
        return;
    };
    let engine = Engine::new();
    let mut session = Session::new("demo", "fuzz");
    // The engine must turn arbitrary text into either a result or a SQL
    // error, never a panic.
    let outcome = engine.execute(&mut session, sql);
    if let Some(error) = outcome.error {
        assert!(error.number > 0);
    }
});
