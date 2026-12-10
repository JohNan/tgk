//! Integration tests for `tg chart` (static, `--live`, and `--interactive`) on a scripted PTY.
//!
//! Tests require a Ladybird host and skip when none is available.

mod common;

use std::time::Duration;

use common::{RUNTIME_KEYS, host_found, quit};
use tgk_term::harness::Profile;

const TIMEOUT: Duration = Duration::from_secs(30);

fn line_chart() -> String {
    concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/data/line.json").to_owned()
}

/// Runs `tg chart` with `args` on the sample line chart in an 80×24 Ghostty PTY.
fn still(args: &[&str]) -> String {
    let chart = line_chart();
    let session = common::harness(Profile::ghostty())
        .size(80, 24)
        .spawn(
            env!("CARGO_BIN_EXE_tg"),
            &[&["chart"], args, &[chart.as_str()]].concat(),
        )
        .expect("tg starts");
    let outcome = session.wait(TIMEOUT).expect("tg ends");
    let output = String::from_utf8_lossy(&outcome.output).into_owned();
    assert!(outcome.status.success(), "{args:?}: {output:?}");
    output
}

/// Returns the header of the first Kitty image transmit command in `output`.
fn image_command(output: &str) -> &str {
    let start = output.find("\x1b_Ga=T").expect("an image command");
    let command = &output[start..];
    &command[..command.find(';').expect("its payload")]
}

#[test]
fn still_charts_take_the_cells_asked_for() {
    if !host_found() {
        return;
    }
    // 30 cols × 16 px = 480 px wide, 5 rows × 34 px = 170 px tall.
    let output = still(&["--cols", "30", "--rows", "5"]);
    let command = image_command(&output);
    assert!(command.contains(",s=480,v=170,"), "{command:?}");
}

#[test]
fn still_charts_are_laid_out_at_the_viewport_asked_for() {
    if !host_found() {
        return;
    }
    // 300×100 CSS px at Ghostty's 2× DPR (600×200) scaled down to fit 5 rows (170 px tall).
    let output = still(&["--viewport", "300x100", "--rows", "5"]);
    let command = image_command(&output);
    assert!(command.contains(",s=510,v=170,"), "{command:?}");
}

#[test]
fn still_charts_are_placed_through_placeholders_when_asked() {
    if !host_found() {
        return;
    }
    let output = still(&["--placeholder", "--rows", "5"]);
    let command = image_command(&output);
    assert!(command.contains(",U=1,"), "{command:?}");
    assert!(output.contains('\u{10EEEE}'), "{output:?}");
}

#[test]
fn live_charts_follow_their_updates_and_stay_in_the_scrollback() {
    if !host_found() {
        return;
    }
    // Pipe NDJSON updates: a merged option, an appendData call, an invalid line, then EOF.
    let script = format!(
        "{{ printf '%s\\n' '{{\"title\":{{\"text\":\"Live\"}}}}' \
         '{{\"appendData\":{{\"seriesIndex\":0,\"data\":[300]}}}}' 'not json'; sleep 0.3; }} \
         | '{tg}' chart --live --rows 8 '{chart}'; echo \"<status $?>\"",
        tg = env!("CARGO_BIN_EXE_tg"),
        chart = line_chart(),
    );
    let session = common::harness(Profile::ghostty())
        .size(80, 24)
        .spawn("/bin/sh", &["-c", &script])
        .expect("the shell starts");
    let outcome = session.wait(TIMEOUT).expect("tg ends");
    let output = String::from_utf8_lossy(&outcome.output);
    assert!(output.contains("<status 0>"), "{output:?}");
    // Space is reserved inline and the last rendered frame stays in scrollback (not deleted).
    assert!(output.contains("\r\n\n\n\n\n\n\n\n\x1b[?6n"), "{output:?}");
    let last = output.rfind("\x1b_Ga=T,").expect("a frame");
    let id = output[last..]
        .split([',', ';'])
        .find_map(|key| key.strip_prefix("i="))
        .expect("an image id");
    assert!(
        !output[last..].contains(&format!("a=d,d=I,i={id},")),
        "the last frame stays: {output:?}"
    );
    // Inline mode must not enter the alternate screen.
    assert!(!output.contains("\x1b[?1049h"), "inline: {output:?}");
}

#[test]
fn an_update_that_fails_is_logged_however_soon_it_comes() {
    if !host_found() {
        return;
    }
    let log = std::env::temp_dir().join(format!("tg-chart-failed-{}.log", std::process::id()));
    // Append to a nonexistent series index so ECharts rejects the update immediately.
    let script = format!(
        "printf '%s\\n' '{{\"appendData\":{{\"seriesIndex\":9,\"data\":[1]}}}}' \
         | '{tg}' --log '{log}' chart --live --rows 8 '{chart}'; echo \"<status $?>\"",
        tg = env!("CARGO_BIN_EXE_tg"),
        log = log.display(),
        chart = line_chart(),
    );
    let session = common::harness(Profile::ghostty())
        .size(80, 24)
        .spawn("/bin/sh", &["-c", &script])
        .expect("the shell starts");
    let outcome = session.wait(TIMEOUT).expect("tg ends");
    let output = String::from_utf8_lossy(&outcome.output);
    let logged = std::fs::read_to_string(&log).unwrap_or_default();
    let _ = std::fs::remove_file(&log);
    assert!(output.contains("<status 0>"), "{output:?}");
    assert!(logged.contains("update failed: "), "{logged:?}");
}

/// Runs `tg chart --live` on `chart` with shell command `input` piped into stdin, returning
/// `(pty_output, log_contents)`.
fn live(chart: &str, input: &str) -> (String, String) {
    let log = std::env::temp_dir().join(format!(
        "tg-chart-live-{}-{}.log",
        std::process::id(),
        std::thread::current()
            .name()
            .unwrap_or("test")
            .replace("::", "-")
    ));
    let script = format!(
        "{input} | '{tg}' --log '{log}' chart --live --rows 8 '{chart}'; echo \"<status $?>\"",
        tg = env!("CARGO_BIN_EXE_tg"),
        log = log.display(),
    );
    let session = common::harness(Profile::ghostty())
        .size(80, 24)
        .spawn("/bin/sh", &["-c", &script])
        .expect("the shell starts");
    let outcome = session.wait(TIMEOUT).expect("tg ends");
    let logged = std::fs::read_to_string(&log).unwrap_or_default();
    let _ = std::fs::remove_file(&log);
    (
        String::from_utf8_lossy(&outcome.output).into_owned(),
        logged,
    )
}

#[test]
fn a_chart_that_never_stops_moving_is_drawn_once_it_shows() {
    if !host_found() {
        return;
    }
    // An effectScatter chart animates continuously; throwing 1 s later should be logged as a
    // post-render chart error rather than aborting initial draw.
    let directory = std::env::temp_dir().join(format!("tg-chart-ripple-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let chart = directory.join("ripple.js");
    std::fs::write(
        &chart,
        "option = { xAxis: {}, yAxis: {}, series: [{ type: 'effectScatter', data: [[1, 2]] }] };\n\
         setTimeout(() => { throw new Error('later'); }, 1000);\n",
    )
    .unwrap();
    let (output, logged) = live(chart.to_str().unwrap(), "sleep 2");
    std::fs::remove_dir_all(&directory).unwrap();
    assert!(output.contains("<status 0>"), "{output:?}");
    assert!(logged.contains("chart error: "), "{logged:?}");
}

#[test]
fn updates_that_are_not_utf_8_are_logged_and_skipped() {
    if !host_found() {
        return;
    }
    let (output, logged) = live(
        &line_chart(),
        r#"printf '\377\n{"title":{"text":"Live"}}\n'"#,
    );
    assert!(output.contains("<status 0>"), "{output:?}");
    assert!(logged.contains("skipping non-UTF-8 update"), "{logged:?}");
}

#[test]
fn interactive_charts_take_the_screen_and_the_pointer() {
    if !host_found() {
        return;
    }
    let chart = line_chart();
    let session = common::harness(Profile::ghostty())
        .size(100, 30)
        .spawn(
            env!("CARGO_BIN_EXE_tg"),
            &["chart", "--interactive", &chart],
        )
        .expect("tg starts");
    assert!(session.wait_for(b"\x1b[?1049h", TIMEOUT));
    let status = format!(" line.json{RUNTIME_KEYS}");
    assert!(session.wait_for(status.as_bytes(), TIMEOUT));
    assert!(session.wait_for(b"\x1b_Ga=T,", TIMEOUT), "a frame");
    // Moving the pointer over the plot triggers the axis tooltip, producing a new frame.
    let before = session.output_len();
    session.send(b"\x1b[<35;800;400M").expect("moved");
    assert!(
        session.wait_for_after(before, b"\x1b_Ga=", TIMEOUT),
        "no new frame for the tooltip"
    );
    quit(session, TIMEOUT);
}
