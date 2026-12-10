//! Fuzzes the JSON parser and serializer: verifies arbitrary input never panics and serialized
//! output round-trips cleanly.

#![no_main]

use libfuzzer_sys::fuzz_target;
use tgk_core::json::Json;

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    let Ok(value) = Json::parse(text) else {
        return;
    };
    // Integral floats normalize to integers (and -0 to 0) on the first round-trip, so check
    // stability starting from the second serialization.
    let written = Json::parse(&value.to_string()).expect("serialized JSON should parse back");
    let text = written.to_string();
    assert_eq!(
        Json::parse(&text)
            .expect("serialized JSON should parse back")
            .to_string(),
        text
    );
    assert_eq!(Json::parse(&written.pretty()).as_ref(), Ok(&written));
});
