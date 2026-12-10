//! Integration tests for `tg show` and `tg clear` against scripted terminal profiles.

mod common;

use std::path::PathBuf;
use std::time::Duration;

use common::host_found;
use tgk_term::harness::{Outcome, Profile};

const TIMEOUT: Duration = Duration::from_secs(20);

fn tg(profile: Profile, args: &[&str]) -> (Outcome, String) {
    let session = common::harness(profile)
        .spawn(env!("CARGO_BIN_EXE_tg"), args)
        .expect("tg starts");
    let outcome = session.wait(TIMEOUT).expect("tg ends");
    let output = String::from_utf8_lossy(&outcome.output).into_owned();
    (outcome, output)
}

/// Slices `output` starting at the first Kitty image transmit command (skipping the probe).
fn from_image(output: &str) -> &str {
    let start = output.find("\x1b_Ga=T").expect("an image command");
    &output[start..]
}

/// Minimal PNG file with a valid IHDR header (all `tg show` inspects before sending by path).
struct Png(PathBuf);

impl Png {
    fn new(name: &str, width: u32, height: u32) -> Self {
        let directory = std::env::temp_dir().join(format!("tg-show-{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("a directory");
        let path = directory.join(name);
        let mut bytes = vec![0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];
        bytes.extend_from_slice(&13_u32.to_be_bytes());
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&[8, 6, 0, 0, 0]);
        std::fs::write(&path, bytes).expect("written");
        Self(path)
    }

    fn arg(&self) -> &str {
        self.0.to_str().expect("a UTF-8 path")
    }

    /// Canonical file path base64-encoded for the Kitty file transport.
    fn encoded(&self) -> String {
        let canonical = self.0.canonicalize().expect("canonical");
        let mut encoded = Vec::new();
        tgk::protocol::base64::encode(canonical.as_os_str().as_encoded_bytes(), &mut encoded);
        String::from_utf8(encoded).expect("base64 is ASCII")
    }
}

impl Drop for Png {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[test]
fn shows_a_png_by_path_at_its_natural_size() {
    shows_a_png_at_its_natural_size(Profile::ghostty(), "natural.png");
}

#[test]
fn a_terminal_without_decxcpr_is_asked_for_the_plain_cursor_report() {
    shows_a_png_at_its_natural_size(Profile::ghostty_1_3(), "plain.png");
}

#[test]
fn cmux_gets_pictures_placed_at_the_cursor() {
    // cmux renders images over cell backgrounds and uses plain CPR cursor queries.
    shows_a_png_at_its_natural_size(Profile::cmux(), "cmux.png");
}

/// Verifies `tg show` reserves space for a natural-size PNG, queries the cursor, sends the file
/// by path, and parks the cursor below the image.
fn shows_a_png_at_its_natural_size(profile: Profile, name: &str) {
    let query = if profile.extended_cursor_reports {
        "\x1b[?6n"
    } else {
        "\x1b[6n"
    };
    let png = Png::new(name, 64, 70);
    let (outcome, output) = tg(profile, &["show", png.arg()]);
    assert!(outcome.status.success(), "{output:?}");
    // With 16×34 px cells, a 64×70 PNG spans 4 columns and 3 rows.
    assert!(output.contains(&format!("\r\n\n\n{query}")), "{output:?}");
    assert!(output.contains("\x1b[1;1H\x1b_Ga=T,i="), "{output:?}");
    assert!(
        from_image(&output).contains(&format!(",p=1,f=100,t=f,C=1,q=1;{}\x1b\\", png.encoded())),
        "{output:?}"
    );
    assert!(
        from_image(&output).contains("\x1b[c\x1b[4;1H"),
        "fenced, then below: {output:?}"
    );
}

#[test]
fn rows_scale_the_image() {
    let png = Png::new("rows.png", 640, 340);
    let (outcome, output) = tg(Profile::kitty(), &["show", "--rows", "5", png.arg()]);
    assert!(outcome.status.success(), "{output:?}");
    // A wide image constrained to 5 rows is height-limited.
    assert!(
        from_image(&output).contains(",t=f,r=5,C=1,q=1;"),
        "{output:?}"
    );
}

#[test]
fn fitting_the_width_scales_the_image() {
    let png = Png::new("width.png", 64, 34);
    let (outcome, output) = tg(Profile::kitty(), &["show", "--fit", "width", png.arg()]);
    assert!(outcome.status.success(), "{output:?}");
    assert!(
        from_image(&output).contains(",t=f,c=80,C=1,q=1;"),
        "{output:?}"
    );
}

#[test]
fn a_remote_terminal_gets_the_file_inline() {
    let png = Png::new("remote.png", 8, 8);
    let (outcome, output) = tg(Profile::ghostty().over_ssh(), &["show", png.arg()]);
    assert!(outcome.status.success(), "{output:?}");
    let image = from_image(&output);
    assert!(
        image.contains(",p=1,f=100,C=1,q=1;iVBORw0KGgo"),
        "the file's bytes: {output:?}"
    );
    assert!(!image.contains(",t=f,"), "not its path: {output:?}");
}

#[test]
fn a_terminal_without_graphics_is_a_missing_capability() {
    let png = Png::new("none.png", 8, 8);
    let (outcome, output) = tg(Profile::no_graphics(), &["show", png.arg()]);
    assert_eq!(outcome.status.code(), Some(3), "{output:?}");
    assert!(
        output.contains("Error: terminal does not support the Kitty graphics protocol"),
        "{output:?}"
    );
}

#[test]
fn tmux_without_passthrough_says_how_to_turn_it_on() {
    let png = Png::new("tmux.png", 8, 8);
    let (outcome, output) = tg(Profile::tmux(), &["show", png.arg()]);
    assert_eq!(outcome.status.code(), Some(3), "{output:?}");
    assert!(
        output.contains(
            "Error: tmux is blocking graphics passthrough; enable it with \
             `tmux set -g allow-passthrough on`"
        ),
        "{output:?}"
    );
}

#[test]
fn clear_deletes_tgks_images() {
    let (outcome, output) = tg(Profile::ghostty(), &["clear"]);
    assert!(outcome.status.success(), "{output:?}");
    assert!(
        output.contains("\x1b_Ga=d,d=R,x=16777216,y=4294967295,q=2\x1b\\"),
        "{output:?}"
    );
}

#[test]
fn clear_all_deletes_every_image_on_the_screen() {
    let (outcome, output) = tg(Profile::ghostty(), &["clear", "--all"]);
    assert!(outcome.status.success(), "{output:?}");
    assert!(output.contains("\x1b_Ga=d,d=A,q=2\x1b\\"), "{output:?}");
}

#[test]
fn a_refused_image_is_an_error() {
    let png = Png::new("refused.png", 8, 8);
    // Over SSH the remote terminal cannot open local paths, so `--transport file` fails.
    let (outcome, output) = tg(
        Profile::ghostty().over_ssh(),
        &["--transport", "file", "show", png.arg()],
    );
    assert_eq!(outcome.status.code(), Some(1), "{output:?}");
    assert!(
        output.contains("Error: terminal rejected graphics command: EBADF: invalid data"),
        "{output:?}"
    );
}

#[test]
fn an_image_taller_than_the_screen_scrolls_up_to_the_cursor() {
    // 64×3400 px = 4×100 cells on a 24-row screen: place at row 1 and emit 77 newlines at row 24
    // to scroll the bottom of the image into view.
    let png = Png::new("tall.png", 64, 3400);
    let (outcome, output) = tg(Profile::ghostty(), &["show", "--fit", "none", png.arg()]);
    assert!(outcome.status.success(), "{output:?}");
    let image = from_image(&output);
    assert!(image.contains(",p=1,f=100,t=f,C=1,q=1;"), "{output:?}");
    let below = format!("\x1b[c\x1b[24;1H{}", "\n".repeat(77));
    assert!(image.contains(&below), "{output:?}");
    assert!(!image.contains(&format!("{below}\n")), "{output:?}");
}

#[test]
fn pages_are_rendered_at_the_cells_they_take() {
    if !host_found() {
        return;
    }
    let directory = std::env::temp_dir().join(format!("tg-show-page-{}", std::process::id()));
    std::fs::create_dir_all(&directory).expect("a directory");
    let page = directory.join("page.html");
    std::fs::write(&page, "<!doctype html><style>html{background:#123}</style>").expect("written");
    let (outcome, output) = tg(
        Profile::ghostty(),
        &[
            "show",
            "--rows",
            "3",
            "--cols",
            "10",
            page.to_str().expect("UTF-8"),
        ],
    );
    std::fs::remove_dir_all(&directory).expect("removed");
    assert!(outcome.status.success(), "{output:?}");
    // 10 cols × 16 px = 160 px, 3 rows × 34 px = 102 px, sent directly via shared memory.
    let image = from_image(&output);
    let command = &image[..image.find(';').expect("its payload")];
    assert!(command.contains(",s=160,v=102,"), "{command:?}");
    assert!(command.contains(",t=s,"), "{command:?}");
    assert!(!command.contains(",c="), "{command:?}");
}
