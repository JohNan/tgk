//! Fuzzes the Ladybird host wire protocol decoder: verifies decoding never panics and every
//! decoded message re-encodes identically.

#![no_main]

use libfuzzer_sys::fuzz_target;
use tgk_ladybird::protocol::{FromHost, HEADER_LEN, ToHost, parse_header};

fuzz_target!(|data: &[u8]| {
    let mut rest = data;
    while rest.len() >= HEADER_LEN {
        let header: [u8; HEADER_LEN] = rest[..HEADER_LEN].try_into().expect("header slice");
        let Ok((code, len)) = parse_header(header) else {
            return;
        };
        let Some(fields) = rest.get(HEADER_LEN..HEADER_LEN + len) else {
            return;
        };
        let frame = &rest[..HEADER_LEN + len];
        if let Ok(message) = FromHost::decode(code, fields) {
            let mut out = Vec::new();
            message.encode(&mut out).expect("decoded message encodes");
            assert_eq!(out, frame, "{message:?} did not round-trip");
        }
        if let Ok(message) = ToHost::decode(code, fields) {
            let mut out = Vec::new();
            message.encode(&mut out).expect("decoded message encodes");
            assert_eq!(out, frame, "{message:?} did not round-trip");
        }
        rest = &rest[HEADER_LEN + len..];
    }
});
