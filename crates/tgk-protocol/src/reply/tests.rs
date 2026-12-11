//! Tests for real-world terminal replies (Ghostty 1.4, kitty 0.51, tmux, etc.) and malformed inputs.

use super::*;
use crate::parser::Parser;

fn reply(bytes: &[u8]) -> Option<Reply> {
    parsed(bytes, Reply::parse)
}

fn parsed(bytes: &[u8], parse: impl Fn(&Token<'_>) -> Option<Reply>) -> Option<Reply> {
    let mut replies = Vec::new();
    Parser::new().advance(bytes, |token| replies.push(parse(&token)));
    assert_eq!(replies.len(), 1, "expected a single token from {bytes:?}");
    replies.pop().flatten()
}

fn graphics(bytes: &[u8]) -> GraphicsReply {
    match reply(bytes) {
        Some(Reply::Graphics(graphics)) => graphics,
        other => panic!("{bytes:?}: {other:?}"),
    }
}

fn image(n: u32) -> Option<ImageId> {
    ImageId::new(n)
}

#[test]
fn graphics_ok() {
    let ok = graphics(b"\x1b_Gi=31;OK\x1b\\");
    assert_eq!(ok.image, image(31));
    assert!(ok.is_ok());
    assert_eq!(
        (ok.number, ok.placement, ok.frame, ok.feature),
        (None, None, None, None)
    );
}

#[test]
fn graphics_errors_in_both_spellings() {
    // Ghostty includes a space after the colon; kitty omits it.
    let ghostty = graphics(b"\x1b_Gi=31;EINVAL: dimensions required\x1b\\");
    let error = ghostty.outcome.unwrap_err();
    assert_eq!(
        (error.code.as_str(), error.message.as_str()),
        ("EINVAL", "dimensions required")
    );
    assert_eq!(error.to_string(), "EINVAL: dimensions required");

    let kitty = graphics(b"\x1b_Gi=7;EBADF:Failed to read image file\x1b\\");
    let error = kitty.outcome.unwrap_err();
    assert_eq!(
        (error.code.as_str(), error.message.as_str()),
        ("EBADF", "Failed to read image file")
    );

    let missing = graphics(b"\x1b_Gi=9;ENOENT: image not found\x1b\\");
    assert_eq!(missing.outcome.unwrap_err().code, "ENOENT");

    let odd = graphics(b"\x1b_Gi=3;something odd: really\x1b\\");
    let error = odd.outcome.unwrap_err();
    assert_eq!(
        (error.code.as_str(), error.message.as_str()),
        ("", "something odd: really")
    );
    assert_eq!(error.to_string(), "something odd: really");
}

#[test]
fn graphics_ids_placements_and_frames() {
    // Spec example for an image number reply.
    let numbered = graphics(b"\x1b_Gi=99,I=13;OK\x1b\\");
    assert_eq!(
        (numbered.image, numbered.number),
        (image(99), NonZeroU32::new(13))
    );
    let placed = graphics(b"\x1b_Gi=5,p=1;OK\x1b\\");
    assert_eq!(placed.placement, Some(PlacementId::ONE));
    let frame = graphics(b"\x1b_Gi=5,r=2;OK\x1b\\");
    assert_eq!(frame.frame, NonZeroU32::new(2));
    let only_number = graphics(b"\x1b_GI=4;OK\x1b\\");
    assert_eq!(
        (only_number.image, only_number.number),
        (None, NonZeroU32::new(4))
    );
}

#[test]
fn feature_replies() {
    // Spec examples for feature query replies.
    let frames = graphics(b"\x1b_Gi=31,e=f,r=1;OK\x1b\\");
    let feature = frames.feature.unwrap();
    assert_eq!(feature.action, Action::Frame);
    assert!(feature.supports(b'r', "1"));
    assert!(!feature.supports(b'X', "1"));
    assert_eq!(frames.frame, None, "r is an echoed key here");

    let placeholders = graphics(b"\x1b_Gi=31,e=T,C=1,U=1;OK\x1b\\");
    let feature = placeholders.feature.unwrap();
    assert_eq!(feature.action, Action::TransmitAndDisplay);
    assert!(feature.supports(b'U', "1") && feature.supports(b'C', "1"));

    let letters = graphics(b"\x1b_Gi=31,e=q,t=s,f=24;OK\x1b\\");
    assert!(letters.feature.unwrap().supports(b't', "s"));
}

#[test]
fn malformed_graphics_replies_are_rejected() {
    for bytes in [
        &b"\x1b_G;OK\x1b\\"[..],
        b"\x1b_Gi=0;OK\x1b\\",
        b"\x1b_Gi=x;OK\x1b\\",
        b"\x1b_Gi=4294967296;OK\x1b\\",
        b"\x1b_Gi=31\x1b\\",
        b"\x1b_Gi=31,p;OK\x1b\\",
        b"\x1b_Gi=31,e=w;OK\x1b\\",
        b"\x1b_Gi=31,e=fq;OK\x1b\\",
        b"\x1b_Gi=31,p=x;OK\x1b\\",
        b"\x1b_Xi=31;OK\x1b\\",
    ] {
        assert_eq!(reply(bytes), None, "{bytes:?}");
    }
}

#[test]
fn reply_text_is_cleaned_of_controls() {
    let error = graphics(b"\x1b_Gi=1;EINVAL:bad \xc2\x9b2J\x1b\\")
        .outcome
        .unwrap_err();
    assert_eq!(error.message, "bad \u{fffd}2J");
}

#[test]
fn device_attributes() {
    let Some(Reply::DeviceAttributes(attributes)) = reply(b"\x1b[?62;22;52c") else {
        panic!("not DA1");
    };
    assert_eq!(attributes.params(), [62, 22, 52]);
    assert!(attributes.has(52) && attributes.has(22));
    assert!(!attributes.has(62), "the level is not a feature");
    // kitty ends its reply with an empty parameter.
    for bytes in [&b"\x1b[?62;52;c"[..], b"\x1b[?62;;52c"] {
        let Some(Reply::DeviceAttributes(attributes)) = reply(bytes) else {
            panic!("{bytes:?} is not DA1");
        };
        assert_eq!(attributes.params(), [62, 52]);
    }
    let Some(Reply::DeviceAttributes(attributes)) = reply(b"\x1b[?62;c") else {
        panic!("kitty without clipboard access");
    };
    assert_eq!(attributes.params(), [62]);
    // Secondary attributes and malformed lists are not DA1.
    for bytes in [
        &b"\x1b[>1;10;0c"[..],
        b"\x1b[?c",
        b"\x1b[?;c",
        b"\x1b[?62;-2c",
    ] {
        assert_eq!(reply(bytes), None, "{bytes:?}");
    }
}

#[test]
fn mode_reports() {
    let mode = |bytes: &[u8]| match reply(bytes) {
        Some(Reply::Mode(mode)) => mode,
        other => panic!("{bytes:?}: {other:?}"),
    };
    let synchronized = mode(b"\x1b[?2026;2$y");
    assert_eq!((synchronized.mode, synchronized.private), (2026, true));
    assert_eq!(synchronized.state, ModeState::Reset);
    assert!(synchronized.state.is_recognized() && !synchronized.state.is_set());
    for (bytes, state) in [
        (&b"\x1b[?1016;0$y"[..], ModeState::NotRecognized),
        (b"\x1b[?2031;1$y", ModeState::Set),
        (b"\x1b[?2048;3$y", ModeState::PermanentlySet),
        (b"\x1b[?2033;4$y", ModeState::PermanentlyReset),
    ] {
        assert_eq!(mode(bytes).state, state, "{bytes:?}");
    }
    assert!(!ModeState::NotRecognized.is_recognized());
    assert!(ModeState::PermanentlySet.is_set());
    assert!(!mode(b"\x1b[4;2$y").private);
    assert_eq!(synchronized.dec_mode(), Some(DecMode::SYNCHRONIZED_OUTPUT));
    assert_eq!(mode(b"\x1b[4;2$y").dec_mode(), None);
    assert_eq!(mode(b"\x1b[?65536;2$y").dec_mode(), None);
    for bytes in [
        &b"\x1b[?2026;5$y"[..],
        b"\x1b[?2026$y",
        b"\x1b[>2026;1$y",
        b"\x1b[?2026;1y",
    ] {
        assert_eq!(reply(bytes), None, "{bytes:?}");
    }
}

#[test]
fn terminal_versions() {
    let version = |bytes: &[u8]| match reply(bytes) {
        Some(Reply::Version(version)) => version,
        other => panic!("{bytes:?}: {other:?}"),
    };
    let ghostty = version(b"\x1bP>|ghostty 1.4.0\x1b\\");
    assert_eq!(
        (ghostty.name.as_str(), ghostty.version.as_deref()),
        ("ghostty", Some("1.4.0"))
    );
    assert_eq!(ghostty.to_string(), "ghostty 1.4.0");
    let kitty = version(b"\x1bP>|kitty(0.51.1)\x1b\\");
    assert_eq!(
        (kitty.name.as_str(), kitty.version.as_deref()),
        ("kitty", Some("0.51.1"))
    );
    assert_eq!(kitty.to_string(), "kitty 0.51.1");
    for (bytes, name, number) in [
        (&b"\x1bP>|tmux 3.4\x1b\\"[..], "tmux", Some("3.4")),
        (
            b"\x1bP>|WezTerm 20240203-110809-5046fc22\x1b\\",
            "WezTerm",
            Some("20240203-110809-5046fc22"),
        ),
        (b"\x1bP>|XTerm(388)\x1b\\", "XTerm", Some("388")),
        (b"\x1bP>|foot(1.16.2)\x1b\\", "foot", Some("1.16.2")),
        (b"\x1bP>|mystery\x1b\\", "mystery", None),
        (b"\x1bP>|  spaced  \x1b\\", "spaced", None),
    ] {
        let parsed = version(bytes);
        assert_eq!(
            (parsed.name.as_str(), parsed.version.as_deref()),
            (name, number),
            "{bytes:?}"
        );
    }
    for bytes in [
        &b"\x1bP>|\x1b\\"[..],
        b"\x1bP>| \x1b\\",
        b"\x1bP|ghostty\x1b\\",
        b"\x1bP>1|x\x1b\\",
    ] {
        assert_eq!(reply(bytes), None, "{bytes:?}");
    }
}

#[test]
fn colors() {
    let color = |bytes: &[u8]| match reply(bytes) {
        Some(Reply::Color(color)) => color,
        other => panic!("{bytes:?}: {other:?}"),
    };
    // Ghostty sends 16-bit lowercase hex channels with the query's terminator.
    let background = color(b"\x1b]11;rgb:1d1d/1f1f/2121\x1b\\");
    assert_eq!(background.slot, ColorSlot::Background);
    assert_eq!(background.color.to_rgb8(), [0x1d, 0x1f, 0x21]);
    assert_eq!(
        background.color,
        Rgb16 {
            r: 0x1d1d,
            g: 0x1f1f,
            b: 0x2121
        }
    );
    let foreground = color(b"\x1b]10;rgb:C5C8/C6C8/C4C6\x07");
    assert_eq!(foreground.slot, ColorSlot::Foreground);
    assert_eq!(foreground.color.to_rgb8(), [0xc5, 0xc6, 0xc4]);
    // Shorter channels scale up: one, two and three digits.
    assert_eq!(color(b"\x1b]11;rgb:1d/1f/21\x1b\\").color, background.color);
    assert_eq!(
        color(b"\x1b]12;rgb:f/0/8\x1b\\").color.to_rgb8(),
        [0xff, 0x00, 0x88]
    );
    assert_eq!(
        color(b"\x1b]11;rgb:fff/000/800\x1b\\").color.to_rgb8(),
        [0xff, 0x00, 0x80]
    );
    assert_eq!(
        color(b"\x1b]11;rgba:ffff/0000/0000/8000\x1b\\")
            .color
            .to_rgb8(),
        [0xff, 0, 0]
    );
    let palette = color(b"\x1b]4;1;rgb:cdcd/0000/0000\x1b\\");
    assert_eq!(palette.slot, ColorSlot::Palette(1));
    for bytes in [
        &b"\x1b]11;?\x1b\\"[..],
        b"\x1b]11;rgb:1d1d/1f1f\x1b\\",
        b"\x1b]11;rgb:1d1d/1f1f/2121/0000\x1b\\",
        b"\x1b]11;rgb:12345/0/0\x1b\\",
        b"\x1b]11;rgb:xx/0/0\x1b\\",
        b"\x1b]11;rgb://\x1b\\",
        b"\x1b]11;#1d1f21\x1b\\",
        b"\x1b]4;256;rgb:0/0/0\x1b\\",
        b"\x1b]52;c;dGdr\x1b\\",
    ] {
        assert_eq!(reply(bytes), None, "{bytes:?}");
    }
}

#[test]
fn window_and_cell_sizes() {
    // Ghostty 1.4 in a 200×56 window of 16×34-pixel cells.
    assert_eq!(
        reply(b"\x1b[4;1904;3200t"),
        Some(Reply::TextAreaPixels {
            width: 3200,
            height: 1904
        })
    );
    assert_eq!(
        reply(b"\x1b[6;34;16t"),
        Some(Reply::CellPixels {
            width: 16,
            height: 34
        })
    );
    assert_eq!(
        reply(b"\x1b[8;56;200t"),
        Some(Reply::TextAreaCells {
            cols: 200,
            rows: 56
        })
    );
    assert_eq!(
        reply(b"\x1b[48;56;200;1904;3200t"),
        Some(Reply::Resize(ResizeReport {
            rows: 56,
            cols: 200,
            height_px: 1904,
            width_px: 3200
        }))
    );
    for bytes in [
        &b"\x1b[14t"[..],
        b"\x1b[6;34t",
        b"\x1b[48;56;200;1904t",
        b"\x1b[6;34;;t",
        b"\x1b[?6;34;16t",
    ] {
        assert_eq!(reply(bytes), None, "{bytes:?}");
    }
}

#[test]
fn iterm2_cell_points() {
    // iTerm2 3.7.9 on a Retina display with 7×17-point cells.
    let retina = CellPoints {
        width: 700,
        height: 1700,
        scale: 200,
    };
    assert_eq!(
        reply(b"\x1b]1337;ReportCellSize=17.0;7.0;2.0\x1b\\"),
        Some(Reply::CellPoints(retina))
    );
    assert_eq!(
        reply(b"\x1b]1337;ReportCellSize=17;7;2\x07"),
        Some(Reply::CellPoints(retina))
    );
    assert_eq!(
        reply(b"\x1b]1337;ReportCellSize=16.5;7.83;1\x1b\\"),
        Some(Reply::CellPoints(CellPoints {
            width: 783,
            height: 1650,
            scale: 100,
        }))
    );
    for bytes in [
        &b"\x1b]1337;ReportCellSize=17;7\x1b\\"[..],
        b"\x1b]1337;ReportCellSize=17;7;2;1\x1b\\",
        b"\x1b]1337;ReportCellSize=17;7;0\x1b\\",
        b"\x1b]1337;ReportCellSize=17.;7;2\x1b\\",
        b"\x1b]1337;ReportCellSize=17;.5;2\x1b\\",
        b"\x1b]1337;ReportCellSize=17;7.125;2\x1b\\",
        b"\x1b]1337;ReportCellSize=17;-7;2\x1b\\",
        b"\x1b]1337;ReportCellSize\x1b\\",
        b"\x1b]1337;SetUserVar=17;7;2\x1b\\",
    ] {
        assert_eq!(reply(bytes), None, "{bytes:?}");
    }
}

#[test]
fn keyboard_flags() {
    assert_eq!(
        reply(b"\x1b[?31u"),
        Some(Reply::KeyboardFlags(KeyboardFlags::ALL))
    );
    assert_eq!(
        reply(b"\x1b[?0u"),
        Some(Reply::KeyboardFlags(KeyboardFlags::NONE))
    );
    for bytes in [&b"\x1b[?u"[..], b"\x1b[>1u", b"\x1b[?1;2u", b"\x1b[97u"] {
        assert_eq!(reply(bytes), None, "{bytes:?}");
    }
}

#[test]
fn cursor_positions() {
    let at = Some(Reply::CursorPosition {
        row: 11,
        col: 39,
        extended: true,
    });
    // Ghostty adds a page number; kitty does not.
    assert_eq!(reply(b"\x1b[?12;40;1R"), at);
    assert_eq!(reply(b"\x1b[?12;40R"), at);
    // Without `?`, `CSI row ; col R` collides with legacy F3 and is ignored by `Reply::parse`.
    for bytes in [
        &b"\x1b[12;40R"[..],
        b"\x1b[?0;1R",
        b"\x1b[?12R",
        b"\x1b[?1;2;3;4R",
    ] {
        assert_eq!(reply(bytes), None, "{bytes:?}");
    }
}

#[test]
fn plain_cursor_positions() {
    let plain = |bytes: &[u8]| {
        parsed(bytes, |token| match token {
            Token::Csi(csi) => plain_cursor_position(csi),
            _ => None,
        })
    };
    // Plain CPR reply as sent by tmux and Ghostty < 1.4.
    assert_eq!(
        plain(b"\x1b[12;40R"),
        Some(Reply::CursorPosition {
            row: 11,
            col: 39,
            extended: false,
        })
    );
    // Legacy Shift+F3 produces the same bytes.
    assert_eq!(
        plain(b"\x1b[1;2R"),
        Some(Reply::CursorPosition {
            row: 0,
            col: 1,
            extended: false,
        })
    );
    for bytes in [
        &b"\x1b[?12;40R"[..],
        b"\x1b[12R",
        b"\x1b[R",
        b"\x1b[0;1R",
        b"\x1b[1;0R",
        b"\x1b[1;2;3R",
        b"\x1b[12;40n",
        b"\x1b[12;40 R",
    ] {
        assert_eq!(plain(bytes), None, "{bytes:?}");
    }
}

#[test]
fn schemes_visibility_and_status() {
    assert_eq!(
        reply(b"\x1b[?997;1n"),
        Some(Reply::ColorScheme(Scheme::Dark))
    );
    assert_eq!(
        reply(b"\x1b[?997;2n"),
        Some(Reply::ColorScheme(Scheme::Light))
    );
    assert_eq!(reply(b"\x1b[?999;1n"), Some(Reply::Visibility(true)));
    assert_eq!(reply(b"\x1b[?999;2n"), Some(Reply::Visibility(false)));
    assert_eq!(reply(b"\x1b[0n"), Some(Reply::OperatingStatus(true)));
    assert_eq!(reply(b"\x1b[3n"), Some(Reply::OperatingStatus(false)));
    for bytes in [
        &b"\x1b[?997;3n"[..],
        b"\x1b[?996n",
        b"\x1b[?998;1n",
        b"\x1b[5n",
        b"\x1b[n",
        b"\x1b[0;1n",
    ] {
        assert_eq!(reply(bytes), None, "{bytes:?}");
    }
}

#[test]
fn other_tokens_are_not_replies() {
    for bytes in [
        &b"a"[..],
        b"\r",
        b"\x1b[A",
        b"\x1b[97;5u",
        b"\x1bOP",
        b"\x1b7",
    ] {
        assert_eq!(reply(bytes), None, "{bytes:?}");
    }
}
