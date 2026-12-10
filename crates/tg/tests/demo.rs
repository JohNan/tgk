//! Integration tests for `tg demo` and `tg dev` on a scripted pseudo-terminal.
//!
//! Covers the motion gallery, the chart walkthrough, the showcase, and the input tester, plus
//! reference-model rasterization checks. Tests requiring Ladybird skip when no host is present.

mod common;

use std::path::Path;
use std::time::{Duration, Instant};

use common::{Inflating, RUNTIME_KEYS, host_found, quit};
use tgk_protocol::model::{Area, Geometry, Model};
use tgk_term::harness::{Profile, Session};

const TIMEOUT: Duration = Duration::from_secs(20);

/// Sends a Kitty-encoded key press and release for Unicode codepoint `code`.
fn press(session: &Session, code: u32) {
    session
        .send(format!("\x1b[{code}u\x1b[{code};1:3u").as_bytes())
        .expect("typed");
}

#[test]
fn the_motion_demo_changes_workload_pauses_and_quits() {
    let session = common::harness(Profile::ghostty())
        .spawn(env!("CARGO_BIN_EXE_tg"), &["dev", "motion"])
        .expect("tg starts");
    assert!(session.wait_for(
        b" [1 motion] 2 boxes 3 text 4 map 5 charts | space pause",
        TIMEOUT
    ));
    assert!(session.wait_for(b"\x1b_Ga=T,", TIMEOUT), "a frame");
    // Press '2', then Space. The status row updates incrementally where cells change.
    press(&session, 50);
    assert!(session.wait_for(b"1 motion [2 boxes]", TIMEOUT));
    press(&session, 32);
    assert!(session.wait_for(b"resume | F12 HUD", TIMEOUT));
    quit(session, TIMEOUT);
}

#[test]
fn the_motion_demo_shows_the_map_and_the_dashboard() {
    if !host_found() {
        return;
    }
    let session = common::harness(Profile::ghostty())
        .size(100, 30)
        .spawn(env!("CARGO_BIN_EXE_tg"), &["dev", "motion"])
        .expect("tg starts");
    assert!(session.wait_for(b"\x1b_Ga=T,", TIMEOUT), "a frame");
    // '4' switches to the map; frames appear once the status row reflects the switch.
    press(&session, 52);
    assert!(session.wait_for(b"[4 map]", TIMEOUT));
    let shown = session.output_len();
    assert!(
        session.wait_for_after(shown, b"\x1b_Ga=T,", TIMEOUT),
        "the map"
    );
    // Dragging the map pauses auto-panning and notifies the host. Early frames may arrive before
    // the page finishes initializing auto-pan, so retry the drag until the status bar switches.
    let deadline = Instant::now() + TIMEOUT;
    let stopped = loop {
        session
            .send(b"\x1b[<0;800;400M\x1b[<32;700;350M\x1b[<0;600;300m")
            .expect("dragged");
        if session.wait_for_after(shown, b"resume | F12 HUD", Duration::from_millis(500)) {
            break true;
        }
        if Instant::now() >= deadline {
            break false;
        }
    };
    assert!(stopped, "stopped");
    // '5' switches to the dashboard on the same host; '1' switches back to synthetic motion.
    press(&session, 53);
    assert!(session.wait_for(b"[5 charts]", TIMEOUT));
    let shown = session.output_len();
    assert!(
        session.wait_for_after(shown, b"\x1b_Ga=T,", TIMEOUT),
        "the dashboard"
    );
    press(&session, 49);
    assert!(session.wait_for(b"[1 motion]", TIMEOUT));
    let shown = session.output_len();
    assert!(
        session.wait_for_after(shown, b"\x1b_Ga=T,", TIMEOUT),
        "synthetic motion"
    );
    quit(session, TIMEOUT);
}

/// Sends a Kitty-encoded arrow key press and release (`'C'` = →, `'D'` = ←).
fn arrow(session: &Session, direction: char) {
    session
        .send(format!("\x1b[1;1:1{direction}\x1b[1;1:3{direction}").as_bytes())
        .expect("typed");
}

/// Parses `(current, total)` 1-based chart indices logged by the walkthrough.
fn charts_shown(log: &Path) -> Vec<(u64, u64)> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            line.split_once("walkthrough showing chart ")?
                .1
                .split_once(" of ")
        })
        .map(|(chart, charts)| {
            let number = |text: &str| text.trim().parse().expect("a number");
            (number(chart), number(charts))
        })
        .collect()
}

/// Waits until the walkthrough stops logging chart transitions and returns the final `(current, total)`.
fn settled(log: &Path) -> (u64, u64) {
    let deadline = Instant::now() + TIMEOUT;
    let mut said = charts_shown(log);
    loop {
        std::thread::sleep(Duration::from_millis(600));
        let now = charts_shown(log);
        if now == said || Instant::now() >= deadline {
            return *now.last().expect("a chart");
        }
        said = now;
    }
}

/// Waits until the latest logged chart matches `chart`, or returns `false` on timeout.
fn chart_shown(log: &Path, chart: u64, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if charts_shown(log)
            .last()
            .is_some_and(|&(shown, _)| shown == chart)
        {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn the_walk_through_charts_has_every_row_and_goes_where_its_keys_say() {
    if !host_found() {
        return;
    }
    let log = std::env::temp_dir().join(format!("tg-demo-charts-{}.log", std::process::id()));
    let _ = std::fs::remove_file(&log);
    let session = common::harness(Profile::ghostty())
        .size(100, 30)
        .spawn(
            env!("CARGO_BIN_EXE_tg"),
            &["--log", &log.to_string_lossy(), "-v", "demo"],
        )
        .expect("tg starts");
    // The chart walkthrough uses every row with no chrome bar.
    assert!(
        session.wait_for(b",c=100,r=30,", TIMEOUT),
        "a frame over every row"
    );
    assert!(chart_shown(&log, 1, TIMEOUT), "{:?}", charts_shown(&log));
    // Space pauses auto-advance; ← steps back and → steps forward again.
    press(&session, 32);
    let (chart, charts) = settled(&log);
    arrow(&session, 'D');
    let before = if chart == 1 { charts } else { chart - 1 };
    assert!(
        chart_shown(&log, before, TIMEOUT),
        "{:?}",
        charts_shown(&log)
    );
    arrow(&session, 'C');
    assert!(
        chart_shown(&log, chart, TIMEOUT),
        "{:?}",
        charts_shown(&log)
    );
    let output = session.output();
    quit(session, TIMEOUT);
    let _ = std::fs::remove_file(&log);
    // Fullscreen walkthrough should not draw a status bar.
    assert!(
        !String::from_utf8_lossy(&output).contains(" HUD"),
        "{:?}",
        String::from_utf8_lossy(&output)
    );
}

/// Fraction of default Ladybird page background pixels (white or dark gray) at each frame
/// checkpoint in `output` over `area`.
fn ladybird_colors_in_pictures(output: &[u8], geometry: Geometry, area: Area) -> Vec<f64> {
    let mut model = Model::with_media(geometry, Inflating);
    let mut fed = 0;
    common::checkpoints(output)
        .into_iter()
        .filter_map(|at| {
            model.feed(&output[fed..at]);
            fed = at;
            if model.images().is_empty() {
                return None;
            }
            let canvas = model.rasterize(area);
            let pixels = canvas.pixels().as_chunks::<4>().0;
            let ladybirds = pixels
                .iter()
                .filter(|&&[red, green, blue, _]| {
                    (red > 0xf0 && green > 0xf0 && blue > 0xf0)
                        || [red, green, blue] == [28, 28, 30]
                })
                .count();
            #[expect(clippy::cast_precision_loss, reason = "a few hundred thousand pixels")]
            let share = ladybirds as f64 / pixels.len() as f64;
            Some(share)
        })
        .collect()
}

#[test]
fn the_walk_through_charts_is_on_the_terminals_background() {
    if !host_found() {
        return;
    }
    // Use inline transport so the reference model can decode frames directly from PTY output.
    let session = common::harness(Profile::ghostty())
        .size(100, 30)
        .spawn(env!("CARGO_BIN_EXE_tg"), &["--transport", "inline", "demo"])
        .expect("tg starts");
    assert!(session.wait_for(b"\x1b_Ga=T,", TIMEOUT), "a frame");
    std::thread::sleep(Duration::from_millis(500));
    // Step backward to the last chart (fade transition), back to the first (fade), then forward
    // to the second (morph transition).
    for direction in ['D', 'C', 'C'] {
        let shown = session.output_len();
        arrow(&session, direction);
        assert!(
            session.wait_for_after(shown, b"\x1b_Ga=", TIMEOUT),
            "the chart after {direction}"
        );
        std::thread::sleep(Duration::from_millis(700));
    }
    let output = session.output();
    quit(session, TIMEOUT);
    // Sample a middle band: charts render on the dark terminal background, whereas an unstyled
    // Ladybird flash would fill the band with white or dark gray.
    let geometry = Geometry {
        cols: 100,
        rows: 30,
        cell_width: 16,
        cell_height: 34,
    };
    let band = Area {
        col: 0,
        row: 12,
        cols: 100,
        rows: 4,
    };
    let shares = ladybird_colors_in_pictures(&output, geometry, band);
    assert!(shares.len() > 10, "{} pictures", shares.len());
    let most = shares.iter().copied().fold(0.0, f64::max);
    assert!(
        most < 0.05,
        "a picture {:.0} % in Ladybird's colors",
        most * 100.0
    );
}

#[test]
fn without_ladybird_the_walk_through_charts_fails() {
    let session = common::harness(Profile::ghostty())
        .env("TGK_LADYBIRD_HOST", common::NO_HOST)
        .size(100, 30)
        .spawn(env!("CARGO_BIN_EXE_tg"), &["demo"])
        .expect("tg starts");
    let outcome = session.wait(TIMEOUT).expect("tg ends");
    let output = String::from_utf8_lossy(&outcome.output);
    // Exit status 4 indicates a missing/unusable Ladybird host.
    assert_eq!(outcome.status.code(), Some(4), "{output:?}");
    assert!(
        output.contains(&format!(
            "Error: there is no Ladybird host at {}",
            common::NO_HOST
        )),
        "{output:?}"
    );
    assert!(!output.contains("\x1b_Ga="), "{output:?}");
}

#[test]
fn the_showcase_goes_through_every_exhibit() {
    if !host_found() {
        return;
    }
    let session = common::harness(Profile::ghostty())
        .size(100, 30)
        .spawn(env!("CARGO_BIN_EXE_tg"), &["dev"])
        .expect("tg starts");
    let status = format!(" 1/6 Synthetic full motion | ← → exhibits{RUNTIME_KEYS}");
    assert!(session.wait_for(status.as_bytes(), TIMEOUT));
    assert!(session.wait_for(b"\x1b_Ga=T,", TIMEOUT), "a frame");
    // Wrap backward from the first exhibit to the last (input tester, rendered by Ladybird),
    // then step back through the remaining exhibits to scrolling text (synthetic renderer).
    // Status cells update incrementally, so stepping one by one ensures each title is drawn.
    let shown = session.output_len();
    arrow(&session, 'D');
    assert!(session.wait_for_after(shown, b"Input ", TIMEOUT));
    let shown = session.output_len();
    assert!(
        session.wait_for_after(shown, b"\x1b_Ga=", TIMEOUT),
        "the input tester"
    );
    // Status row diffs skip unchanged cells — "Streaming" and "Pannable" both have 'a' at index 4,
    // so check the changed tail ("ble map") for "Pannable map".
    for title in ["Streaming dashboard", "ble map", "Scrolling text"] {
        let shown = session.output_len();
        arrow(&session, 'D');
        assert!(
            session.wait_for_after(shown, title.as_bytes(), TIMEOUT),
            "{title}"
        );
    }
    let shown = session.output_len();
    assert!(
        session.wait_for_after(shown, b"\x1b_Ga=", TIMEOUT),
        "the scrolling text"
    );
    quit(session, TIMEOUT);
}

#[test]
fn without_ladybird_the_showcase_shows_what_needs_none() {
    let session = common::harness(Profile::ghostty())
        .env("TGK_LADYBIRD_HOST", common::NO_HOST)
        .size(100, 30)
        .spawn(env!("CARGO_BIN_EXE_tg"), &["dev"])
        .expect("tg starts");
    assert!(session.wait_for(
        " 1/6 Synthetic full motion | ← → exhibits".as_bytes(),
        TIMEOUT
    ));
    assert!(session.wait_for(b"\x1b_Ga=T,", TIMEOUT), "a frame");
    // Advance to the second exhibit, then wrap back past the first to the input tester: without
    // Ladybird, the showcase shows a warning and skips Ladybird-only exhibits afterward.
    let shown = session.output_len();
    arrow(&session, 'C');
    assert!(session.wait_for_after(shown, b"Moving boxes |", TIMEOUT));
    let shown = session.output_len();
    arrow(&session, 'D');
    arrow(&session, 'D');
    assert!(session.wait_for_after(shown, b"Input tester requires Ladybird: ", TIMEOUT));
    let shown = session.output_len();
    arrow(&session, 'D');
    assert!(session.wait_for_after(shown, b"Scrolling text", TIMEOUT));
    quit(session, TIMEOUT);
}

#[test]
fn the_input_tester_takes_keys_and_its_dialogs_are_answered() {
    if !host_found() {
        return;
    }
    let session = common::harness(Profile::ghostty())
        .size(100, 30)
        .spawn(env!("CARGO_BIN_EXE_tg"), &["dev", "input"])
        .expect("tg starts");
    let status = format!(" Input tester{RUNTIME_KEYS}");
    assert!(session.wait_for(status.as_bytes(), TIMEOUT));
    assert!(session.wait_for(b"\x1b_Ga=T,", TIMEOUT), "a frame");
    // Tab past the input, textarea, and select controls to the Alert button, trigger it with
    // Enter, verify the chrome dialog appears, then dismiss it with Enter.
    for _ in 0..4 {
        press(&session, 9);
    }
    press(&session, 13);
    assert!(
        session.wait_for(b"An alert from the page", TIMEOUT),
        "the alert"
    );
    let shown = session.output_len();
    press(&session, 13);
    assert!(
        session.wait_for_after(shown, b"\x1b_Ga=T,", TIMEOUT),
        "the page again"
    );
    quit(session, TIMEOUT);
}
