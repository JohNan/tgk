//! Golden tests for graphics command builders and chunking invariants.

use std::fmt::Write as _;
use std::num::NonZeroU32;

use super::*;
use crate::base64;
use crate::parser::{Parser, Token};
use crate::sequence::Framing;
use crate::test_rng::Rng;

fn id(n: u32) -> ImageId {
    ImageId::new(n).unwrap()
}

fn pid(n: u32) -> PlacementId {
    PlacementId::new(n).unwrap()
}

fn nz(n: u32) -> NonZeroU32 {
    NonZeroU32::new(n).unwrap()
}

/// Runs `encode` and renders ESC as `⎋` for readable assertions.
fn golden(encode: impl FnOnce(&mut Vec<u8>)) -> String {
    let mut out = Vec::new();
    encode(&mut out);
    String::from_utf8(out).unwrap().replace('\x1b', "⎋")
}

const BLACK_RGB: &[u8] = &[0, 0, 0];

#[test]
fn ids_are_never_zero() {
    assert_eq!(ImageId::new(0), None);
    assert_eq!(PlacementId::new(0), None);
    assert_eq!(id(42).get(), 42);
    assert_eq!(ImageId::from_nonzero(NonZeroU32::MAX), id(u32::MAX));
    assert_eq!(PlacementId::ONE.get(), 1);
    assert_eq!(id(u32::MAX).to_string(), "4294967295");
    assert_eq!(pid(7).to_string(), "7");
}

#[test]
fn transmit_media_and_formats() {
    assert_eq!(
        golden(|out| Transmit::new(id(1), Pixels::rgba(1, 1, Medium::Inline(&[0; 4]))).encode(out)),
        "⎋_Ga=t,i=1,s=1,v=1;AAAAAA==⎋\\"
    );
    assert_eq!(
        golden(
            |out| Transmit::new(id(2), Pixels::rgb(1, 1, Medium::Inline(BLACK_RGB))).encode(out)
        ),
        "⎋_Ga=t,i=2,f=24,s=1,v=1;AAAA⎋\\"
    );
    let shm = Medium::SharedMemory {
        name: "/tgk-shm",
        size: 24,
    };
    assert_eq!(
        golden(|out| Transmit::new(id(3), Pixels::rgba(2, 3, shm)).encode(out)),
        "⎋_Ga=t,i=3,t=s,s=2,v=3,S=24;L3Rnay1zaG0=⎋\\"
    );
    let temp = Medium::TempFile {
        path: b"/tmp/tty-graphics-protocol/f",
        size: None,
    };
    assert_eq!(
        golden(|out| Transmit::new(id(4), Pixels::rgb(4, 4, temp)).encode(out)),
        "⎋_Ga=t,i=4,f=24,t=t,s=4,v=4;L3RtcC90dHktZ3JhcGhpY3MtcHJvdG9jb2wvZg==⎋\\"
    );
    let file = Medium::File {
        path: b"/tmp/x",
        size: Some(1234),
    };
    assert_eq!(
        golden(|out| Transmit::new(id(5), Pixels::png(file)).encode(out)),
        "⎋_Ga=t,i=5,f=100,t=f,S=1234;L3RtcC94⎋\\"
    );
    let whole_file = Medium::File {
        path: b"/a",
        size: None,
    };
    assert_eq!(
        golden(|out| Transmit::new(id(6), Pixels::png(whole_file)).encode(out)),
        "⎋_Ga=t,i=6,f=100,t=f;L2E=⎋\\"
    );
}

#[test]
fn transmit_options() {
    let pixels = Pixels::rgb(1, 1, Medium::Inline(BLACK_RGB));
    assert_eq!(
        golden(|out| Transmit::new(id(1), pixels.compressed()).encode(out)),
        "⎋_Ga=t,i=1,f=24,o=z,s=1,v=1;AAAA⎋\\"
    );
    assert_eq!(
        golden(|out| Transmit::new(id(1), pixels).transient().encode(out)),
        "⎋_Ga=t,i=1,f=24,s=1,v=1,N=1;AAAA⎋\\"
    );
    for (quiet, key) in [
        (Quiet::Normal, ""),
        (Quiet::ErrorsOnly, ",q=1"),
        (Quiet::Silent, ",q=2"),
    ] {
        assert_eq!(
            golden(|out| Transmit::new(id(1), pixels).quiet(quiet).encode(out)),
            format!("⎋_Ga=t,i=1,f=24,s=1,v=1{key};AAAA⎋\\")
        );
    }
}

#[test]
fn transmit_and_display_with_every_placement_key() {
    let pixels = Pixels::rgb(1, 1, Medium::Inline(BLACK_RGB));
    assert_eq!(
        golden(|out| Transmit::new(id(9), pixels)
            .display(Placement::new())
            .encode(out)),
        "⎋_Ga=T,i=9,f=24,s=1,v=1;AAAA⎋\\"
    );
    let placement = Placement::new()
        .id(pid(2))
        .source(1, 2, 3, 4)
        .cell_offset(5, 6)
        .cells(7, 8)
        .keep_cursor()
        .z_index(-9)
        .relative_to(id(10), Some(pid(11)), -12, 13);
    assert_eq!(
        golden(|out| Transmit::new(id(9), pixels)
            .display(placement)
            .transient()
            .quiet(Quiet::Silent)
            .encode(out)),
        "⎋_Ga=T,i=9,p=2,f=24,s=1,v=1,N=1,x=1,y=2,w=3,h=4,X=5,Y=6,c=7,r=8,C=1,z=-9,\
         P=10,Q=11,H=-12,V=13,q=2;AAAA⎋\\"
    );
    // Zero values match protocol defaults and are omitted.
    let defaults = Placement::new()
        .source(0, 0, 0, 0)
        .cell_offset(0, 0)
        .z_index(0)
        .relative_to(id(10), None, 0, 0);
    assert_eq!(
        golden(|out| Transmit::new(id(9), pixels).display(defaults).encode(out)),
        "⎋_Ga=T,i=9,f=24,s=1,v=1,P=10;AAAA⎋\\"
    );
    let virtual_placement = Placement::new().virtual_placement().cells(20, 5);
    assert_eq!(
        golden(|out| Transmit::new(id(9), pixels)
            .display(virtual_placement)
            .encode(out)),
        "⎋_Ga=T,i=9,f=24,s=1,v=1,c=20,r=5,U=1;AAAA⎋\\"
    );
}

#[test]
fn queries() {
    // Standard capability probe query from the Terminal Graphics Protocol spec.
    assert_eq!(
        golden(|out| Query::new(id(31), Pixels::rgb(1, 1, Medium::Inline(BLACK_RGB))).encode(out)),
        "⎋_Ga=q,i=31,f=24,s=1,v=1;AAAA⎋\\"
    );
    let shm = Medium::SharedMemory {
        name: "/a",
        size: 3,
    };
    assert_eq!(
        golden(|out| Query::new(id(32), Pixels::rgb(1, 1, shm))
            .quiet(Quiet::ErrorsOnly)
            .encode(out)),
        "⎋_Ga=q,i=32,f=24,t=s,s=1,v=1,S=3,q=1;L2E=⎋\\"
    );
    assert_eq!(
        golden(|out| FeatureQuery::new(id(31), Action::Frame)
            .with(b'r', 1)
            .with(b'X', 1)
            .encode(out)),
        "⎋_Ga=q,i=31,e=f,r=1,X=1⎋\\"
    );
    assert_eq!(
        golden(|out| FeatureQuery::new(id(33), Action::TransmitAndDisplay)
            .with(b'U', 1)
            .with(b'z', -5)
            .with(b'=', 1)
            .quiet(Quiet::ErrorsOnly)
            .encode(out)),
        "⎋_Ga=q,i=33,e=T,U=1,z=-5,q=1⎋\\"
    );
}

#[test]
fn actions_round_trip_through_their_codes() {
    for action in [
        Action::Transmit,
        Action::TransmitAndDisplay,
        Action::Query,
        Action::Put,
        Action::Delete,
        Action::Frame,
        Action::Animate,
        Action::Compose,
    ] {
        assert_eq!(Action::from_code(action.code()), Some(action));
    }
    assert_eq!(Action::from_code(b'x'), None);
}

#[test]
fn put() {
    let placement = Placement::new().id(PlacementId::ONE).keep_cursor();
    assert_eq!(
        golden(|out| Put::new(id(5), placement).encode(out)),
        "⎋_Ga=p,i=5,p=1,C=1⎋\\"
    );
    assert_eq!(
        golden(|out| Put::new(id(5), Placement::new().cells(3, 0))
            .quiet(Quiet::Silent)
            .encode(out)),
        "⎋_Ga=p,i=5,c=3,q=2⎋\\"
    );
}

#[test]
fn frame_edits() {
    let patch = Pixels::rgba(1, 1, Medium::Inline(&[0; 4]));
    assert_eq!(
        golden(|out| FrameEdit::root(id(8), patch, 30, 40).encode(out)),
        "⎋_Ga=f,i=8,s=1,v=1,x=30,y=40,r=1,X=1;AAAAAA==⎋\\"
    );
    assert_eq!(
        golden(|out| FrameEdit::root(id(8), patch, 0, 0)
            .quiet(Quiet::ErrorsOnly)
            .encode(out)),
        "⎋_Ga=f,i=8,s=1,v=1,r=1,X=1,q=1;AAAAAA==⎋\\"
    );
    let shm = Medium::SharedMemory {
        name: "/a",
        size: 4,
    };
    assert_eq!(
        golden(|out| FrameEdit::new(id(8), Pixels::rgba(1, 1, shm))
            .base(nz(2))
            .background(0xff00_00ff)
            .gap(-1)
            .transient()
            .encode(out)),
        "⎋_Ga=f,i=8,t=s,s=1,v=1,S=4,N=1,c=2,z=-1,Y=4278190335;L2E=⎋\\"
    );
    assert_eq!(
        golden(|out| FrameEdit::new(id(8), patch)
            .edit(nz(3))
            .gap(80)
            .at(1, 0)
            .encode(out)),
        "⎋_Ga=f,i=8,s=1,v=1,x=1,r=3,z=80;AAAAAA==⎋\\"
    );
}

#[test]
fn deletes() {
    for (delete, keys) in [
        (Delete::visible(), "d=a"),
        (Delete::visible().free(), "d=A"),
        (Delete::image(id(7)), "d=i,i=7"),
        (Delete::image(id(7)).free(), "d=I,i=7"),
        (Delete::placement(id(7), pid(2)).free(), "d=I,i=7,p=2"),
        (Delete::range(id(100), id(200)).free(), "d=R,x=100,y=200"),
        (Delete::at_cursor(), "d=c"),
        (Delete::cell(0, 0), "d=p,x=1,y=1"),
        (Delete::cell_at_z(4, 9, -3).free(), "d=Q,x=5,y=10,z=-3"),
        (Delete::cell_at_z(4, 9, 0), "d=q,x=5,y=10"),
        (Delete::column(79), "d=x,x=80"),
        (Delete::row(23).free(), "d=Y,y=24"),
        (Delete::z_index(-1).free(), "d=Z,z=-1"),
        (Delete::frames(id(7)).free(), "d=F,i=7"),
    ] {
        assert_eq!(
            golden(|out| delete.encode(out)),
            format!("⎋_Ga=d,{keys}⎋\\")
        );
    }
    assert_eq!(
        golden(|out| Delete::image(id(7)).free().quiet(Quiet::Silent).encode(out)),
        "⎋_Ga=d,d=I,i=7,q=2⎋\\"
    );
}

#[test]
fn animation_control() {
    assert_eq!(
        golden(|out| AnimationControl::new(id(3)).encode(out)),
        "⎋_Ga=a,i=3⎋\\"
    );
    for (state, code) in [
        (AnimationState::Stopped, 1),
        (AnimationState::Loading, 2),
        (AnimationState::Running, 3),
    ] {
        assert_eq!(
            golden(|out| AnimationControl::new(id(3)).state(state).encode(out)),
            format!("⎋_Ga=a,i=3,s={code}⎋\\")
        );
    }
    assert_eq!(
        golden(|out| AnimationControl::new(id(3))
            .state(AnimationState::Running)
            .loops(nz(1))
            .frame_gap(nz(2), 48)
            .current_frame(nz(4))
            .quiet(Quiet::Silent)
            .encode(out)),
        "⎋_Ga=a,i=3,s=3,v=1,r=2,c=4,z=48,q=2⎋\\"
    );
}

#[test]
fn compose() {
    assert_eq!(
        golden(|out| Compose::new(id(1), nz(7), nz(9)).encode(out)),
        "⎋_Ga=c,i=1,r=7,c=9⎋\\"
    );
    // Example from the Terminal Graphics Protocol spec.
    assert_eq!(
        golden(|out| Compose::new(id(1), nz(7), nz(9))
            .size(23, 27)
            .from(4, 8)
            .to(1, 3)
            .overwrite()
            .quiet(Quiet::ErrorsOnly)
            .encode(out)),
        "⎋_Ga=c,i=1,r=7,c=9,x=1,y=3,w=23,h=27,X=4,Y=8,C=1,q=1⎋\\"
    );
}

#[test]
fn chunking_starts_at_the_chunk_size() {
    let one_chunk = vec![0xa5; CHUNK_LEN / 4 * 3];
    let mut out = Vec::new();
    Transmit::new(id(1), Pixels::rgb(1024, 1, Medium::Inline(&one_chunk))).encode(&mut out);
    let commands = graphics_commands(&out);
    assert_eq!(commands.len(), 1);
    assert_eq!(commands[0].0, "a=t,i=1,f=24,s=1024,v=1");
    assert_eq!(commands[0].1.len(), CHUNK_LEN);

    let two_chunks = vec![0xa5; CHUNK_LEN / 4 * 3 + 1];
    out.clear();
    Transmit::new(id(1), Pixels::rgb(1, 3073, Medium::Inline(&two_chunks))).encode(&mut out);
    let commands = graphics_commands(&out);
    let keys: Vec<&str> = commands.iter().map(|(keys, _)| keys.as_str()).collect();
    assert_eq!(keys, ["a=t,i=1,f=24,s=1,v=3073,m=1", "m=0"]);
    assert_eq!(commands[1].1, "pQ==");
}

#[test]
fn continuation_chunks_repeat_quiet_and_the_frame_action() {
    let data = vec![1; 3 * CHUNK_LEN];
    let mut out = Vec::new();
    FrameEdit::root(id(2), Pixels::rgba(32, 96, Medium::Inline(&data)), 0, 0)
        .quiet(Quiet::Silent)
        .encode(&mut out);
    let keys: Vec<String> = graphics_commands(&out)
        .into_iter()
        .map(|(keys, _)| keys)
        .collect();
    assert_eq!(
        keys,
        [
            "a=f,i=2,s=32,v=96,r=1,X=1,q=2,m=1",
            "a=f,q=2,m=1",
            "a=f,q=2,m=1",
            "a=f,q=2,m=0"
        ]
    );
}

#[test]
fn other_media_are_never_chunked() {
    let long_path = vec![b'p'; 5000];
    let mut out = Vec::new();
    let file = Medium::File {
        path: &long_path,
        size: None,
    };
    Transmit::new(id(1), Pixels::png(file)).encode(&mut out);
    let commands = graphics_commands(&out);
    assert_eq!(commands.len(), 1);
    assert_eq!(commands[0].0, "a=t,i=1,f=100,t=f");
}

#[test]
fn random_chunked_transmissions_keep_the_invariants() {
    let mut rng = Rng::new(0x5eed_0401);
    for _ in 0..300 {
        let len = rng.index(20_000);
        let mut data = vec![0; len];
        rng.fill(&mut data);
        let quiet = [Quiet::Normal, Quiet::ErrorsOnly, Quiet::Silent][rng.index(3)];
        let mut out = b"text before".to_vec();
        let frame = rng.below(2) == 0;
        let pixels = Pixels::rgb(1, 1, Medium::Inline(&data));
        if frame {
            FrameEdit::root(id(5), pixels, 0, 0)
                .quiet(quiet)
                .encode(&mut out);
        } else {
            Transmit::new(id(5), pixels).quiet(quiet).encode(&mut out);
        }
        let commands = graphics_commands(&out);
        let mut decoded = Vec::new();
        let last = commands.len() - 1;
        for (index, (keys, payload)) in commands.iter().enumerate() {
            assert!(payload.len() <= CHUNK_LEN);
            if index < last {
                assert!(
                    payload.len().is_multiple_of(4),
                    "chunk {index} of {}",
                    commands.len()
                );
            }
            if index > 0 {
                let mut expected = String::new();
                if frame {
                    expected.push_str("a=f,");
                }
                if quiet != Quiet::Normal {
                    write!(expected, "q={},", quiet.code()).unwrap();
                }
                expected.push_str(if index < last { "m=1" } else { "m=0" });
                assert_eq!(keys, &expected);
            } else if commands.len() > 1 {
                assert!(keys.ends_with(",m=1"), "{keys}");
            } else {
                assert!(!keys.contains("m="), "{keys}");
            }
            base64::decode(payload.as_bytes(), &mut decoded).unwrap();
        }
        assert_eq!(decoded, data);
    }
}

/// Extracts all graphics commands from `bytes` as `(keys, payload)` pairs.
fn graphics_commands(bytes: &[u8]) -> Vec<(String, String)> {
    let mut commands = Vec::new();
    Parser::new().advance(bytes, |token| {
        if let Token::Apc(body) = token {
            let body = std::str::from_utf8(body).unwrap();
            let body = body.strip_prefix('G').expect("expected a graphics command");
            let (keys, payload) = body.split_once(';').unwrap_or((body, ""));
            commands.push((keys.to_owned(), payload.to_owned()));
        }
    });
    commands
}

type Encode = Box<dyn Fn(Framing, &mut Vec<u8>)>;

#[test]
fn every_command_can_be_framed_for_tmux() {
    let pixels = Pixels::rgb(1, 1, Medium::Inline(BLACK_RGB));
    let placement = Placement::new().id(PlacementId::ONE).virtual_placement();
    let commands: [(&str, Encode); 8] = [
        (
            "a=T,i=1,p=1,f=24,s=1,v=1,U=1;AAAA",
            Box::new(move |framing, out| {
                Transmit::new(id(1), pixels)
                    .display(placement)
                    .framing(framing)
                    .encode(out);
            }),
        ),
        (
            "a=q,i=2,f=24,s=1,v=1;AAAA",
            Box::new(move |framing, out| Query::new(id(2), pixels).framing(framing).encode(out)),
        ),
        (
            "a=q,i=3,e=f",
            Box::new(move |framing, out| {
                FeatureQuery::new(id(3), Action::Frame)
                    .framing(framing)
                    .encode(out);
            }),
        ),
        (
            "a=p,i=4,p=1,U=1",
            Box::new(move |framing, out| Put::new(id(4), placement).framing(framing).encode(out)),
        ),
        (
            "a=f,i=5,f=24,s=1,v=1,r=1,X=1;AAAA",
            Box::new(move |framing, out| {
                FrameEdit::root(id(5), pixels, 0, 0)
                    .framing(framing)
                    .encode(out);
            }),
        ),
        (
            "a=d,d=I,i=6,q=2",
            Box::new(move |framing, out| {
                Delete::image(id(6))
                    .free()
                    .quiet(Quiet::Silent)
                    .framing(framing)
                    .encode(out);
            }),
        ),
        (
            "a=a,i=7,s=3",
            Box::new(move |framing, out| {
                AnimationControl::new(id(7))
                    .state(AnimationState::Running)
                    .framing(framing)
                    .encode(out);
            }),
        ),
        (
            "a=c,i=8,r=1,c=2",
            Box::new(move |framing, out| {
                Compose::new(id(8), nz(1), nz(2))
                    .framing(framing)
                    .encode(out);
            }),
        ),
    ];
    for (body, encode) in commands {
        assert_eq!(
            golden(|out| encode(Framing::Direct, out)),
            format!("⎋_G{body}⎋\\")
        );
        assert_eq!(
            golden(|out| encode(Framing::Tmux, out)),
            format!("⎋Ptmux;⎋⎋_G{body}⎋⎋\\⎋\\")
        );
    }
}

#[test]
fn chunks_are_framed_for_tmux_each_on_its_own() {
    let mut rng = Rng::new(0x5eed_0702);
    for _ in 0..50 {
        let mut data = vec![0; rng.index(3 * CHUNK_LEN)];
        rng.fill(&mut data);
        let pixels = Pixels::rgba(1, 1, Medium::Inline(&data));
        let mut direct = Vec::new();
        FrameEdit::root(id(9), pixels, 0, 0)
            .quiet(Quiet::ErrorsOnly)
            .encode(&mut direct);
        let mut framed = Vec::new();
        FrameEdit::root(id(9), pixels, 0, 0)
            .quiet(Quiet::ErrorsOnly)
            .framing(Framing::Tmux)
            .encode(&mut framed);
        // Each chunk should be wrapped in its own tmux passthrough DCS sequence.
        let mut unwrapped = Vec::new();
        let mut wrappers = 0;
        Parser::new().advance(&framed, |token| match token {
            Token::Dcs(dcs) => {
                wrappers += 1;
                assert_eq!(dcs.final_byte, b't');
                unwrapped.extend_from_slice(dcs.data.strip_prefix(b"mux;").unwrap());
            }
            other => panic!("{other:?}"),
        });
        assert_eq!(unwrapped, direct);
        assert_eq!(wrappers, graphics_commands(&direct).len());
    }
}
