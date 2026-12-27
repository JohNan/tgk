//! Integration tests for `tg doctor` across scripted terminal profiles.

mod common;

use std::time::Duration;

use tgk_protocol::parser::{Parser, Token};
use tgk_term::harness::{Harness, Profile};

const TIMEOUT: Duration = Duration::from_secs(20);

/// Runs `program` on `harness` and returns the report printed after the terminal session closes.
fn report(harness: Harness, program: &str, args: &[&str]) -> String {
    let session = harness.spawn(program, args).expect("tg starts");
    let outcome = session.wait(TIMEOUT).expect("tg ends");
    let output = String::from_utf8_lossy(&outcome.output).replace("\r\n", "\n");
    assert!(outcome.status.success(), "{}: {output}", outcome.status);
    // The terminal session ends with a DSR drain (`CSI 5 n`, wrapped in DCS passthrough under
    // tmux); everything after it is the printed report.
    let (session, report) = output.rsplit_once("\x1b[5n").expect("the session closed");
    let report = report.strip_prefix("\x1b\\").unwrap_or(report);
    assert!(session.contains("\x1b[c"), "the probe ran: {session:?}");
    report.to_owned()
}

/// Runs `tg` in a scripted terminal with `profile` and returns the raw output including colors.
fn as_written(profile: Profile, args: &[&str]) -> String {
    report(common::harness(profile), env!("CARGO_BIN_EXE_tg"), args)
}

/// Runs `tg` in a scripted terminal with `profile` and returns plain text with colors stripped.
fn tg(profile: Profile, args: &[&str]) -> String {
    plain(&as_written(profile, args))
}

/// Strips SGR color escapes (`CSI … m`) from `text`, panicking on any other escape sequence.
fn plain(text: &str) -> String {
    let mut plain = String::new();
    Parser::new().advance(text.as_bytes(), |token| match token {
        Token::Char(c) => plain.push(c),
        Token::Control(byte) => plain.push(char::from(byte)),
        Token::Csi(csi) if csi.final_byte == b'm' => {}
        other => panic!("{other:?} in {text:?}"),
    });
    plain
}

/// Formats `text` in bold ANSI color matching bpaf's bright theme.
fn bold(color: u8, text: &str) -> String {
    format!("\x1b[1m\x1b[{color}m{text}\x1b[39m\x1b[0m")
}

// ANSI color codes for labels (yellow), OK/commands (green), and errors (red).
const YELLOW: u8 = 33;
const GREEN: u8 = 32;
const RED: u8 = 31;

/// Removes the variable `Probe` timing line so reports can be compared deterministically.
fn without_timing(report: &str) -> String {
    let mut kept = String::new();
    for line in report.lines().filter(|line| !line.starts_with("Probe ")) {
        kept.push_str(line);
        kept.push('\n');
    }
    kept
}

/// Points `TGK_LADYBIRD_HOST` at [`common::NO_HOST`] so reports don't depend on the local machine.
fn no_host(harness: Harness) -> Harness {
    harness.env("TGK_LADYBIRD_HOST", common::NO_HOST)
}

fn without_host(profile: Profile, args: &[&str]) -> String {
    report(
        no_host(common::harness(profile)),
        env!("CARGO_BIN_EXE_tg"),
        args,
    )
}

#[test]
fn reports_ghostty() {
    let report = plain(&without_host(Profile::ghostty(), &["doctor"]));
    let version = env!("CARGO_PKG_VERSION");
    let correction = if cfg!(target_os = "macos") {
        "Display P3 (auto-enabled for Ghostty on macOS)"
    } else {
        "none (sRGB)"
    };
    assert_eq!(
        without_timing(&report),
        format!(
            "\
tg {version}

Terminal          ghostty 1.4.0
Graphics          Terminal Graphics Protocol
  shared memory   works
  temporary file  works
  file            works
  inline          works
  image updates   PNG ✓, partial edits ✓, PNG edits ✓, copies ✓
  feature queries not supported
Modes             pixel mouse (1016) ✓, synchronized output (2026) ✓, in-band resize (2048) ✓
                  color-scheme reports (2031) ✓, visibility reports (2033) ✓, focus reports (1004) ✓
                  bracketed paste (2004) ✓
Keyboard          Kitty keyboard protocol (all flags: 31; currently 0)
Size              80×24 cells, cell 16×34 px, text area 1280×816 px
Pixel ratio       2 (estimated from cell height)
Colors            foreground #ffffff, background #282c34 (dark), reported scheme light
Session           TERM=xterm-ghostty, TERM_PROGRAM=ghostty 1.4.0, local
Ladybird          there is no Ladybird host at /nonexistent/tgk-ladybird-host; needed for web pages, charts, and non-PNG images
Color correction  {correction}
"
        )
    );
    assert!(report.contains("Probe             "), "{report}");
    assert!(report.contains(" ms via standard stream\n"), "{report}");
}

#[test]
fn reports_iterm2_cells_from_the_window_size() {
    // iTerm2 3.7 reports cells in points, while its window size is in device pixels.
    let report = plain(&without_host(Profile::iterm2(), &["doctor"]));
    for line in [
        "Terminal          iTerm2 3.7.10\n",
        "Size              80×24 cells, cell 14×34 px (from window size; terminal reported 7×17 \
         px), text area 560×408 px\n",
        "Pixel ratio       2 (estimated from cell height)\n",
    ] {
        assert!(report.contains(line), "{line:?} in {report}");
    }
}

#[test]
fn reports_in_color_on_a_terminal() {
    let report = without_host(Profile::ghostty(), &["doctor"]);
    // Labels in yellow, working checks in green, missing host in red.
    let version = env!("CARGO_PKG_VERSION");
    let start = format!(
        "tg {version}\n\n{}          ghostty 1.4.0\n",
        bold(YELLOW, "Terminal")
    );
    assert!(report.starts_with(&start), "{report:?}");
    for line in [
        format!(
            "\n  {}   {}\n",
            bold(YELLOW, "shared memory"),
            bold(GREEN, "works")
        ),
        format!(
            "\n{}             pixel mouse (1016) {}, ",
            bold(YELLOW, "Modes"),
            bold(GREEN, "✓")
        ),
        format!(
            "\n{}          {}; needed for web pages, charts, and non-PNG images\n",
            bold(YELLOW, "Ladybird"),
            bold(
                RED,
                "there is no Ladybird host at /nonexistent/tgk-ladybird-host"
            )
        ),
    ] {
        assert!(report.contains(&line), "{line:?} not in {report:?}");
    }
}

#[test]
fn no_color_keeps_the_report_plain() {
    let harness = no_host(common::harness(Profile::ghostty())).env("NO_COLOR", "1");
    let report = report(harness, env!("CARGO_BIN_EXE_tg"), &["doctor"]);
    assert!(!report.contains('\x1b'), "{report:?}");
    assert!(
        report.contains("\nTerminal          ghostty 1.4.0\n"),
        "{report:?}"
    );
}

/// Runs `tg doctor` piped to `cat` inside a PTY to test non-TTY color handling.
fn piped(harness: Harness) -> String {
    let tg = env!("CARGO_BIN_EXE_tg");
    let args = ["-c", "\"$0\" \"$@\" | cat", tg, "doctor"];
    report(no_host(harness), "/bin/sh", &args)
}

#[test]
fn the_report_is_plain_through_a_pipe() {
    let report = piped(common::harness(Profile::ghostty()));
    assert!(!report.contains('\x1b'), "{report:?}");
    assert!(
        report.contains("\nTerminal          ghostty 1.4.0\n"),
        "{report:?}"
    );
}

#[test]
fn force_color_colors_the_report_through_a_pipe() {
    let report = piped(common::harness(Profile::ghostty()).env("FORCE_COLOR", "1"));
    assert!(
        report.contains(&format!(
            "\n{}          ghostty 1.4.0\n",
            bold(YELLOW, "Terminal")
        )),
        "{report:?}"
    );
}

#[test]
fn reports_kitty_as_json() {
    let report = without_host(Profile::kitty(), &["doctor", "--json"]);
    // JSON output must never include ANSI color escapes.
    assert!(!report.contains('\x1b'), "{report:?}");
    assert!(
        report.starts_with("{\n  \"tg\": {") && report.ends_with("\n}\n"),
        "{report}"
    );
    let compact: String = report.split_whitespace().collect();
    for part in [
        r#""identity":{"name":"kitty","version":"0.51.1"}"#,
        r#""feature_queries":[{"action":"T","keys":{"f":"100","N":"1","U":"1"}},{"action":"f","keys":{"r":"1","X":"1"}}]"#,
        r#""keyboard":{"supported_flags":31,"current_flags":0}"#,
        r#""ladybird":{"available":false,"reason":"thereisnoLadybirdhostat/nonexistent/tgk-ladybird-host"}"#,
        r#""color_correction":{"asked":"auto","in_effect":"off"}"#,
    ] {
        assert!(compact.contains(part), "{part} not in {report}");
    }
}

#[test]
fn reports_a_terminal_without_graphics() {
    let report = tg(Profile::no_graphics(), &["doctor"]);
    for line in [
        "Terminal          unknown (no XTVERSION reply)\n",
        "Graphics          Terminal Graphics Protocol not supported\n",
        "Keyboard          legacy encoding only\n",
        "Size              80×24 cells, cell size unknown\n",
        "Pixel ratio       1 (cell size unknown)\n",
    ] {
        assert!(report.contains(line), "{line:?} not in {report}");
    }
}

#[test]
fn reports_tmux_without_passthrough_and_how_to_turn_it_on() {
    let written = as_written(Profile::tmux(), &["doctor"]);
    let advice = format!(
        "\n{}          {}\n                  enable it with `{}` (and add it to ~/.tmux.conf)\n",
        bold(YELLOW, "Graphics"),
        bold(RED, "blocked by tmux (allow-passthrough is off)"),
        bold(GREEN, "tmux set -g allow-passthrough on")
    );
    assert!(written.contains(&advice), "{written:?}");
    let report = plain(&written);
    for line in [
        "Terminal          tmux 3.8\n",
        "Graphics          blocked by tmux (allow-passthrough is off)\n",
        "                  enable it with `tmux set -g allow-passthrough on` (and add it to ~/.tmux.conf)\n",
        "Session           TERM=tmux-256color, TERM_PROGRAM=tmux 3.8, tmux, behind tmux \
         (passthrough off)\n",
        "Color correction  none (sRGB)\n",
    ] {
        assert!(report.contains(line), "{line:?} not in {report}");
    }
}

#[test]
fn reports_the_terminal_outside_tmux() {
    let report = tg(
        Profile::tmux().passing_through_to(Profile::ghostty()),
        &["doctor"],
    );
    let correction = if cfg!(target_os = "macos") {
        "Color correction  Display P3 (auto-enabled for Ghostty on macOS)"
    } else {
        "Color correction  none (sRGB)"
    };
    for line in [
        "Terminal          tmux 3.8, in ghostty 1.4.0\n",
        "Graphics          Terminal Graphics Protocol (via tmux)\n",
        "  shared memory   works\n",
        "Session           TERM=tmux-256color, TERM_PROGRAM=tmux 3.8, tmux, local\n",
        correction,
    ] {
        assert!(report.contains(line), "{line:?} not in {report}");
    }
}

#[test]
fn reports_cmux_by_name() {
    // cmux identifies itself as the underlying Ghostty build.
    let report = tg(Profile::cmux(), &["doctor"]);
    for line in [
        "Terminal          cmux (ghostty 1.3.2-HEAD-+cb1ef70)\n",
        "Session           TERM=xterm-256color, TERM_PROGRAM=ghostty 1.3.2-HEAD-+cb1ef70, \
         cmux, local\n",
    ] {
        assert!(report.contains(line), "{line:?} not in {report}");
    }
}

#[test]
fn reports_cmux_as_json() {
    let json = tg(Profile::cmux(), &["doctor", "--json"]);
    let compact: String = json.split_whitespace().collect();
    for part in [
        r#""identity":{"name":"ghostty","version":"1.3.2-HEAD-+cb1ef70"}"#,
        r#""ghostty_app":"cmux""#,
        r#""extended_cursor_reports":false"#,
        r#""cmux":true"#,
    ] {
        assert!(compact.contains(part), "{part} not in {json}");
    }
}

#[test]
fn reports_herdr_by_name_and_converts_no_colors_in_its_window() {
    // Herdr embeds libghostty-vt (so it reports as Ghostty), but renders images in sRGB.
    let mut herdr = Profile::ghostty();
    herdr.environment.push(("HC_TERMINAL_ID", "t7"));
    let report = tg(herdr, &["doctor"]);
    for line in [
        "Terminal          Herdr (ghostty 1.4.0)\n",
        ", Herdr, local\n",
        "Color correction  none (sRGB)\n",
    ] {
        assert!(report.contains(line), "{line:?} not in {report}");
    }
}

#[test]
fn reports_the_terminal_outside_tmux_as_json() {
    let json = tg(
        Profile::tmux().passing_through_to(Profile::ghostty()),
        &["doctor", "--json"],
    );
    let compact: String = json.split_whitespace().collect();
    assert!(
        compact.contains(
            r#""tmux":{"passthrough":true,"outer":{"name":"ghostty","version":"1.4.0"}}"#
        ),
        "{json}"
    );
}

#[test]
fn reports_ghostty_over_ssh() {
    let report = tg(Profile::ghostty().over_ssh(), &["doctor"]);
    for line in [
        "  shared memory   failed (EBADF: invalid data)\n",
        "  inline          works\n",
        "Session           TERM=xterm-ghostty, remote (SSH)\n",
        // Remote OS is unknown, so color correction stays off.
        "Color correction  none (sRGB)\n",
    ] {
        assert!(report.contains(line), "{line:?} not in {report}");
    }
}

#[test]
fn reports_the_color_correction_asked_for() {
    let report = tg(
        Profile::ghostty().over_ssh(),
        &["--color-correction", "p3", "doctor"],
    );
    assert!(
        report.contains("Color correction  Display P3 (forced)\n"),
        "{report}"
    );
}

#[test]
fn reports_the_ladybird_host() {
    if !common::host_found() {
        return;
    }
    let report = tg(Profile::kitty(), &["doctor"]);
    let line = report
        .lines()
        .find(|line| line.starts_with("Ladybird "))
        .expect("a Ladybird line");
    let revision = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../hosts/ladybird/LADYBIRD_REVISION"
    ))
    .expect("the pinned revision");
    let expected = format!(
        "Ladybird          host {} (TGK_LADYBIRD_HOST), Ladybird {}, protocol {}, started in ",
        env!("CARGO_PKG_VERSION"),
        &revision.trim()[..12],
        tgk::ladybird::protocol::VERSION
    );
    assert!(line.starts_with(&expected), "{line:?}");
}
