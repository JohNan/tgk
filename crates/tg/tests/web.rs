//! Integration tests for `tg web` on a scripted PTY with a real Ladybird host.
//!
//! Verifies fullscreen layout below the toolbar, shortcut hints, address bar navigation, history
//! buttons, page dialogs, background color matching, and Ctrl+Q exit. Skips without a host.

mod common;

use std::path::PathBuf;
use std::time::Duration;

use common::{Inflating, host_found, quit};
use tgk_protocol::model::{Area, Geometry, Model};
use tgk_term::harness::Profile;

const TIMEOUT: Duration = Duration::from_secs(20);

/// Startup key-hint text for Ghostty (which reserves ⌘[, ⌘], and ⌘+/-/0 on macOS) paired with
/// the Kitty-encoded address-bar shortcut.
const KEYS: (&str, &[u8]) = if cfg!(target_os = "macos") {
    (
        "⌘L address · ⌘R reload · ⌃[ ⌃] history · ⌃= ⌃- ⌃0 zoom · ⌃Q quit",
        b"\x1b[108;9u",
    )
} else {
    (
        "Ctrl+L address · Ctrl+R reload · Alt+←/→ history · Ctrl+=/-/0 zoom · Ctrl+Q quit",
        b"\x1b[108;5u",
    )
};

fn page(name: &str, html: &str) -> PathBuf {
    let directory = std::env::temp_dir().join(format!("tg-web-{}", std::process::id()));
    std::fs::create_dir_all(&directory).expect("a directory");
    let path = directory.join(name);
    std::fs::write(&path, html).expect("written");
    path
}

/// Encodes an SGR-Pixels pointer move + left click at pixel coordinates `(x, y)`.
fn click(x: u32, y: u32) -> Vec<u8> {
    format!("\x1b[<35;{x};{y}M\x1b[<0;{x};{y}M\x1b[<0;{x};{y}m").into_bytes()
}

/// Encodes `text` followed by Enter using Kitty keyboard CSI u sequences.
fn typed(text: &str) -> Vec<u8> {
    let mut keys = Vec::new();
    for ch in text.chars() {
        keys.extend_from_slice(format!("\x1b[{}u", u32::from(ch)).as_bytes());
    }
    keys.extend_from_slice(b"\x1b[13u");
    keys
}

#[test]
fn browses_full_screen_below_the_toolbar() {
    if !host_found() {
        return;
    }
    let first = page(
        "first.html",
        "<!doctype html><title>Apple</title><body style='background:#204060'>",
    );
    let second = page("second.html", "<!doctype html><title>Banana</title>");
    let third = page(
        "third.html",
        "<!doctype html><title>Cherry</title>\
         <script>addEventListener('load', () => setTimeout(() => alert('Hello from the page'), 0));</script>",
    );
    let session = common::harness(Profile::ghostty())
        .size(100, 30)
        .spawn(
            env!("CARGO_BIN_EXE_tg"),
            &["web", first.to_str().expect("a UTF-8 path")],
        )
        .expect("tg starts");
    // Fullscreen with pixel mouse reporting; toolbar spans 1 row (1600×34 px) rendered below text.
    assert!(session.wait_for(b"\x1b[?1049h", TIMEOUT));
    assert!(session.wait_for(b"\x1b[?1016h", TIMEOUT));
    assert!(session.wait_for(b"s=1600,v=34,", TIMEOUT), "the toolbar");
    assert!(
        session.wait_for(b"z=-1073741825", TIMEOUT),
        "beneath the cells"
    );
    // Page content occupies the remaining 29 rows (1600×986 px).
    assert!(session.wait_for(b"s=1600,v=986,", TIMEOUT), "the page");
    let (hint, address_key) = KEYS;
    assert!(session.wait_for(hint.as_bytes(), TIMEOUT), "the keys");
    assert!(session.wait_for(b"Apple", TIMEOUT), "the title");
    // Clicking the address field selects the URL so typing replaces it; Enter navigates.
    session.send(&click(800, 17)).expect("clicked");
    let address = |page: &PathBuf| page.to_str().expect("a UTF-8 path").to_owned();
    session.send(&typed(&address(&second))).expect("typed");
    assert!(session.wait_for(b"Banana", TIMEOUT), "the second title");
    // Click back and forward toolbar buttons to navigate history.
    let start = session.output_len();
    session.send(&click(16, 17)).expect("back");
    assert!(session.wait_for_after(start, b"Apple", TIMEOUT), "back");
    let start = session.output_len();
    session.send(&click(48, 17)).expect("forward");
    assert!(session.wait_for_after(start, b"Banana", TIMEOUT), "forward");
    // Focus the address bar via keyboard shortcut, navigate to the third page, and dismiss its alert.
    let start = session.output_len();
    session.send(address_key).expect("the address key");
    session.send(&typed(&address(&third))).expect("typed");
    assert!(
        session.wait_for_after(start, b"Hello from the page", TIMEOUT),
        "the dialog"
    );
    session.send(b"\x1b[13u").expect("Enter");
    assert!(
        session.wait_for_after(start, b"Cherry", TIMEOUT),
        "the third title"
    );
    quit(session, TIMEOUT);
}

#[test]
fn the_toolbar_is_on_the_terminals_background_from_its_first_picture() {
    if !host_found() {
        return;
    }
    let first = page(
        "colors.html",
        "<!doctype html><title>Colors</title><body style='background:#f0e0a0'>",
    );
    // Use inline transport with color correction off so the reference model reads raw RGB pixels.
    let session = common::harness(Profile::ghostty())
        .size(100, 30)
        .spawn(
            env!("CARGO_BIN_EXE_tg"),
            &[
                "--transport",
                "inline",
                "--color-correction",
                "off",
                "web",
                first.to_str().expect("a UTF-8 path"),
            ],
        )
        .expect("tg starts");
    assert!(session.wait_for(b"Colors", TIMEOUT), "the title");
    // Focus the field and hover the back button to trigger toolbar repaints.
    session.send(&click(800, 17)).expect("clicked");
    session.send(b"\x1b[<35;16;17M").expect("moved");
    std::thread::sleep(Duration::from_millis(500));
    let output = session.output();
    quit(session, TIMEOUT);
    let geometry = Geometry {
        cols: 100,
        rows: 30,
        cell_width: 16,
        cell_height: 34,
    };
    let toolbar = Area {
        col: 0,
        row: 0,
        cols: 100,
        rows: 1,
    };
    // Reported Ghostty background color: check toolbar corners, gap after buttons, and right edge.
    let background = [0x28, 0x2c, 0x34, 0xff];
    let mut model = Model::with_media(geometry, Inflating);
    let mut fed = 0;
    let mut pictures = 0;
    for at in common::checkpoints(&output) {
        model.feed(&output[fed..at]);
        fed = at;
        let canvas = model.rasterize(toolbar);
        if canvas.pixel(0, 0)[3] == 0 {
            assert_eq!(pictures, 0, "the toolbar went at {at}");
            continue;
        }
        pictures += 1;
        for (x, y) in [(0, 0), (1599, 33), (6 * 16 + 1, 17), (1599, 17)] {
            assert_eq!(canvas.pixel(x, y), background, "at {x},{y}, at {at}");
        }
    }
    assert!(pictures > 2, "{pictures} pictures");
}
