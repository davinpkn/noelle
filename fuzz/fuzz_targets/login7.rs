#![no_main]

use libfuzzer_sys::fuzz_target;
use noelle_tds::login7::Login7;

fuzz_target!(|data: &[u8]| {
    if let Ok(login) = Login7::parse(data) {
        // Accessors must be total even for adversarial offsets.
        let _ = login.requested_database();
        let _ = login.options.integrated_security();
    }
});
