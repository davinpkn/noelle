#![no_main]

use libfuzzer_sys::fuzz_target;
use noelle_tds::prelogin::PreloginRequest;

fuzz_target!(|data: &[u8]| {
    let _ = PreloginRequest::parse(data);
});
