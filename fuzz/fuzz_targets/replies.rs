//! Fuzzes the terminal reply tokenizer and reply parsers: verifies arbitrary bytes never panic
//! and chunked reads produce the exact same tokens and stats as a single read.

#![no_main]

use libfuzzer_sys::fuzz_target;
use tgk_protocol::parser::{Limits, Parser, Stats, Terminator, Token};
use tgk_protocol::reply::{GraphicsReply, Reply, TerminalVersion};

#[derive(Debug, PartialEq)]
enum Owned {
    Char(char),
    Control(u8),
    Ss3(u8),
    Esc(Vec<u8>, u8),
    Csi(Option<u8>, Vec<u8>, Vec<u8>, u8),
    Osc(Vec<u8>, Terminator),
    Dcs(Option<u8>, Vec<u8>, Vec<u8>, u8, Vec<u8>),
    Apc(Vec<u8>),
    Reply(Reply),
}

fn owned(token: &Token<'_>) -> Owned {
    match *token {
        Token::Char(c) => Owned::Char(c),
        Token::Control(byte) => Owned::Control(byte),
        Token::Ss3(byte) => Owned::Ss3(byte),
        Token::Esc(esc) => Owned::Esc(esc.intermediates.to_vec(), esc.final_byte),
        Token::Csi(csi) => Owned::Csi(
            csi.private,
            csi.params.as_bytes().to_vec(),
            csi.intermediates.to_vec(),
            csi.final_byte,
        ),
        Token::Osc(osc) => Owned::Osc(osc.data.to_vec(), osc.terminator),
        Token::Dcs(dcs) => Owned::Dcs(
            dcs.private,
            dcs.params.as_bytes().to_vec(),
            dcs.intermediates.to_vec(),
            dcs.final_byte,
            dcs.data.to_vec(),
        ),
        Token::Apc(body) => Owned::Apc(body.to_vec()),
        other => panic!("unexpected token: {other:?}"),
    }
}

fn tokenize<'a>(limits: Limits, pieces: impl Iterator<Item = &'a [u8]>) -> (Vec<Owned>, Stats) {
    let mut parser = Parser::with_limits(limits);
    let mut found = Vec::new();
    for piece in pieces {
        parser.advance(piece, |token| {
            found.push(owned(&token));
            if let Some(reply) = Reply::parse(&token) {
                found.push(Owned::Reply(reply));
            }
        });
    }
    parser.flush_escape(|token| found.push(owned(&token)));
    assert!(!parser.has_pending_escape());
    (found, parser.stats())
}

fuzz_target!(|data: &[u8]| {
    // Use the first byte to pick parser limits and chunk size; the rest is terminal input.
    let Some((&settings, input)) = data.split_first() else {
        return;
    };
    // Keep limits small so overflow/drop paths are easy for the fuzzer to hit.
    let limits = Limits {
        params: usize::from(settings & 0x0f) * 4,
        string: usize::from(settings >> 4) * 64,
    };
    let whole = tokenize(limits, std::iter::once(input));
    let size = usize::from(settings % 5) + 1;
    let split = tokenize(limits, input.chunks(size));
    assert_eq!(whole, split, "chunked reads tokenized differently");

    let _ = GraphicsReply::parse(input);
    let _ = TerminalVersion::parse(input);
});
