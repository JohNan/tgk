//! Fuzzes the terminal input decoder: verifies arbitrary input never panics, chunked reads
//! decode identically to a single read, and flushing clears pending escapes.

#![no_main]

use libfuzzer_sys::fuzz_target;
use tgk_core::ColorScheme;
use tgk_protocol::reply::Reply;
use tgk_term::input::Decoder;
use tgk_term::{KeyEvent, MouseEvent, TermEvent, WindowSize};

#[derive(Debug, PartialEq)]
enum Decoded {
    Key(KeyEvent),
    Mouse(MouseEvent),
    Paste(String),
    Focus(bool),
    Visible(bool),
    Resize(WindowSize),
    ColorScheme(ColorScheme),
    Reply(Reply),
}

fn decoded(event: TermEvent) -> Decoded {
    match event {
        TermEvent::Key(key) => Decoded::Key(key),
        TermEvent::Mouse(mouse) => Decoded::Mouse(mouse),
        TermEvent::Paste(text) => Decoded::Paste(text),
        TermEvent::Focus(focused) => Decoded::Focus(focused),
        TermEvent::Visible(visible) => Decoded::Visible(visible),
        TermEvent::Resize(size) => Decoded::Resize(size),
        TermEvent::ColorScheme(scheme) => Decoded::ColorScheme(scheme),
        TermEvent::Reply(reply) => Decoded::Reply(reply),
        other => panic!("unexpected decoder event: {other:?}"),
    }
}

fuzz_target!(|data: &[u8]| {
    // Use the first byte to configure decoder options and chunk size; the rest is terminal input.
    let Some((&settings, input)) = data.split_first() else {
        return;
    };
    let decoder = || {
        // Keep paste limits small so truncation paths are easy for the fuzzer to hit.
        let mut decoder = Decoder::with_paste_limit(usize::from(settings & 0x0f) * 16);
        decoder.set_pixel_mouse(settings & 0x10 != 0);
        decoder
    };

    let mut whole = decoder();
    let mut expected = Vec::new();
    whole.feed(input, |event| expected.push(decoded(event)));

    let mut pieces = decoder();
    let mut events = Vec::new();
    let mut size = usize::from(settings >> 5) + 1;
    let mut rest = input;
    while !rest.is_empty() {
        let (piece, tail) = rest.split_at(size.min(rest.len()));
        pieces.feed(piece, |event| events.push(decoded(event)));
        rest = tail;
        size = size % 7 + 1;
    }
    whole.flush_escape(|event| expected.push(decoded(event)));
    pieces.flush_escape(|event| events.push(decoded(event)));
    assert!(!whole.has_pending_escape());
    assert_eq!(expected, events, "chunked reads decoded differently");
    assert_eq!(whole.stats(), pieces.stats());
});
