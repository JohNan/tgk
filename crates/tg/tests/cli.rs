//! End-to-end CLI tests for `tg`: help, version, exit codes, and `TGK_*` environment variables.
//!
//! Most tests here run without opening a terminal (catching usage errors, missing sources, and
//! non-TTY stdout up front). Colorized help and error output are tested through a pseudo-terminal.

mod common;

use std::process::Output;
use std::time::Duration;

use common::host_found;
use tgk_term::harness::{Harness, Profile};

/// Subcommands listed by `tg --help` in order (excluding hidden `dev`).
const COMMANDS: [&str; 8] = [
    "show", "chart", "web", "demo", "doctor", "bench", "clear", "serve",
];

/// Runs `tg` in an isolated environment with `args`, extra `env`, and empty stdin.
fn tg(args: &[&str], env: &[(&str, &str)]) -> Output {
    tg_with_input(args, env, b"")
}

fn stdout(output: &Output) -> &str {
    std::str::from_utf8(&output.stdout).expect("stdout is UTF-8")
}

fn stderr(output: &Output) -> &str {
    std::str::from_utf8(&output.stderr).expect("stderr is UTF-8")
}

#[test]
fn help_lists_every_command() {
    for args in [&["--help"][..], &["-h"], &[]] {
        let output = tg(args, &[]);
        assert_eq!(output.status.code(), Some(0), "{args:?}");
        assert!(output.stderr.is_empty(), "{args:?}");
        // Piped output should have no ANSI color escapes.
        assert!(!stdout(&output).contains('\x1b'), "{args:?}");
        let listed: Vec<&str> = stdout(&output)
            .lines()
            .skip_while(|line| !line.starts_with("Available commands:"))
            .skip(1)
            .map_while(|line| line.split_whitespace().next())
            .collect();
        assert_eq!(listed, COMMANDS, "{args:?}");
    }
}

/// Runs `tg` inside a scripted Ghostty pseudo-terminal and returns its exit code and output.
fn on_terminal(args: &[&str], env: &[(&str, &str)]) -> (Option<i32>, String) {
    let harness = env.iter().fold(
        Harness::new(Profile::ghostty()),
        |harness, (name, value)| harness.env(name, value),
    );
    let session = harness
        .spawn(env!("CARGO_BIN_EXE_tg"), args)
        .expect("tg starts");
    let outcome = session.wait(Duration::from_secs(20)).expect("tg ends");
    let output = String::from_utf8_lossy(&outcome.output).replace("\r\n", "\n");
    (outcome.status.code(), output)
}

#[test]
fn help_is_in_color_on_a_terminal() {
    let (status, help) = on_terminal(&["--help"], &[]);
    assert_eq!(status, Some(0), "{help:?}");
    // bpaf bright theme: yellow headings, green commands/flags, blue metavars.
    for styled in [
        "\x1b[1m\x1b[33mUsage\x1b[39m\x1b[0m",
        "\x1b[1m\x1b[32m--transport\x1b[39m\x1b[0m=\x1b[1m\x1b[34mMODE\x1b[39m\x1b[0m",
        "\x1b[1m\x1b[32mshow\x1b[39m\x1b[0m",
    ] {
        assert!(help.contains(styled), "{styled:?} in {help:?}");
    }
}

#[test]
fn usage_errors_are_in_color_on_a_terminal() {
    let (status, error) = on_terminal(&["show", "--rows", "0", "photo.png"], &[]);
    assert_eq!(status, Some(2), "{error:?}");
    assert_eq!(
        error,
        "\x1b[1m\x1b[31mError: \x1b[39m\x1b[0mcouldn't parse \x1b[1m\x1b[31m0\x1b[39m\x1b[0m: \
         expected a whole number of rows from 1 to 65535\n"
    );
}

#[test]
fn no_color_keeps_help_plain_on_a_terminal() {
    let (status, help) = on_terminal(&["--help"], &[("NO_COLOR", "1")]);
    assert_eq!(status, Some(0), "{help:?}");
    assert!(!help.contains('\x1b'), "{help:?}");
    assert!(
        help.contains("\nUsage: tg [OPTIONS] COMMAND ...\n"),
        "{help:?}"
    );
}

#[test]
fn completion_scripts_name_tg() {
    for (shell, line) in [
        (
            "bash",
            "complete -o nosort -F _bpaf_dynamic_completion tg\n",
        ),
        ("zsh", "#compdef tg\n"),
        ("fish", "complete --no-files --command tg "),
        ("elvish", "set edit:completion:arg-completer[tg] = "),
    ] {
        let output = tg(&[&format!("--bpaf-complete-style-{shell}")], &[]);
        assert_eq!(output.status.code(), Some(0), "{shell}");
        assert!(
            stdout(&output).contains(line),
            "{shell}: {}",
            stdout(&output)
        );
    }
    // Verify dynamic completion lookup (zsh style).
    let output = tg(&["--bpaf-complete-rev=7", "--transport", "sh"], &[]);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(stdout(&output), "compadd -- 'shm'\n");
}

#[test]
fn version() {
    let output = tg(&["--version"], &[]);
    assert_eq!(output.status.code(), Some(0));
    assert!(stdout(&output).contains(env!("CARGO_PKG_VERSION")));
}

#[test]
fn licenses() {
    let help = tg(&["--help"], &[]);
    let options: Vec<&str> = stdout(&help)
        .lines()
        .skip_while(|line| !line.starts_with("Available options:"))
        .skip(1)
        .map_while(|line| line.split_whitespace().next())
        .collect();
    assert_eq!(options, ["--licenses", "--runtime", "-h,", "-V,"]);
    // Works both standalone and alongside global flags, like `--version`.
    for args in [&["--licenses"][..], &["--verbose", "--licenses"]] {
        let output = tg(args, &[]);
        assert_eq!(output.status.code(), Some(0), "{args:?}");
        assert!(output.stderr.is_empty(), "{args:?}");
        let text = stdout(&output);
        for license in ["MIT License", "Apache License"] {
            assert!(text.contains(license), "{args:?}: {license}");
        }
    }
}

#[test]
fn a_reader_that_stops_early_is_no_error() {
    let (reader, writer) = std::io::pipe().expect("a pipe");
    drop(reader);
    let output = common::tg_command()
        .arg("--licenses")
        .stdout(writer)
        .output()
        .expect("tg runs");
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(output.stderr.is_empty(), "{}", stderr(&output));
}

#[test]
fn runtime() {
    // Missing Ladybird host exits with status 4.
    let missing = [("TGK_LADYBIRD_HOST", common::NO_HOST)];
    let output = tg(&["--runtime"], &missing);
    assert_eq!(output.status.code(), Some(4), "{}", stderr(&output));
    assert_eq!(
        stderr(&output),
        "Error: there is no Ladybird host at /nonexistent/tgk-ladybird-host\n"
    );
    if !host_found() {
        return;
    }
    // With a valid host, prints the summary line followed by the host path.
    for args in [&["--runtime"][..], &["--verbose", "--runtime"]] {
        let output = tg(args, &[]);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{args:?}: {}",
            stderr(&output)
        );
        let text = stdout(&output);
        let lines: Vec<&str> = text.lines().collect();
        let described = format!(
            "host {} (TGK_LADYBIRD_HOST), Ladybird ",
            env!("CARGO_PKG_VERSION")
        );
        assert!(lines[0].starts_with(&described), "{args:?}: {text}");
        let host = common::host().expect("the host found");
        assert_eq!(lines[1..], [host.display().to_string()], "{args:?}: {text}");
    }
}

#[test]
fn live_and_interactive_charts_check_their_arguments() {
    for (args, error) in [
        (
            &["chart", "--live", "--output", "x.png", "line.json"][..],
            "--live can't be used with --output (writes to a PNG file instead of the terminal)",
        ),
        (
            &["chart", "--live", "-"],
            "--live reads updates from stdin, so pass the initial chart as a FILE",
        ),
        (
            &["chart", "--interactive", "--rows", "10", "line.json"],
            "--rows can't be used with --interactive (uses the full screen)",
        ),
        (
            &[
                "chart",
                "--interactive",
                "--viewport",
                "800x600",
                "line.json",
            ],
            "--viewport can't be used with --interactive (uses the full screen)",
        ),
        (
            &["chart", "--live", "--viewport", "800x600", "line.json"],
            "--viewport can't be used with --live (sizes the chart to its terminal area)",
        ),
    ] {
        let output = tg(args, &[]);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert_eq!(stderr(&output), format!("Error: {error}\n"), "{args:?}");
    }
}

#[test]
fn web_takes_addresses_and_draws_only_on_the_terminal() {
    let output = tg(&["web", "not an address"], &[]);
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        stderr(&output),
        "Error: invalid address \"not an address\"; pass a URL, file path, or hostname like \
         example.com\n"
    );
    // Piped stdout is rejected before starting Ladybird.
    let output = tg(&["web", "example.com"], &[]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).starts_with("Error: stdout is not a terminal"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn pictures_written_to_files_take_no_options_for_the_terminal() {
    for (args, option) in [
        (&["show", "--rows", "5"][..], "--rows"),
        (&["show", "--cols", "40"], "--cols"),
        (&["show", "--fit", "width"], "--fit"),
        (&["show", "--placeholder"], "--placeholder"),
        // When multiple conflicting flags are given, report the first in help order.
        (&["show", "--placeholder", "--rows", "5"], "--rows"),
        (&["chart", "--rows", "5"], "--rows"),
        (&["chart", "--cols", "40"], "--cols"),
        (&["chart", "--interactive"], "--interactive"),
        (&["chart", "--placeholder"], "--placeholder"),
        (&["web", "--no-toolbar"], "--no-toolbar"),
    ] {
        let args = [args, &["--output", "x.png", "page.html"]].concat();
        let output = tg(&args, &[]);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert_eq!(
            stderr(&output),
            format!(
                "Error: {option} can't be used with --output (writes to a PNG file instead of \
                 the terminal)\n"
            ),
            "{args:?}"
        );
    }
}

#[test]
fn sources_are_checked_before_the_terminal_is_opened() {
    let output = tg(&["show", "no-such-photo.png"], &[]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).starts_with("Error: failed to read no-such-photo.png: "),
        "{}",
        stderr(&output)
    );
    // Missing Ladybird host exits with status 4.
    let directory = std::env::temp_dir().join(format!("tg-cli-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let jpeg = directory.join("photo.jpg");
    std::fs::write(&jpeg, [0xff, 0xd8, 0xff, 0xe0]).unwrap();
    let out = directory.join("out.png");
    let missing = [("TGK_LADYBIRD_HOST", common::NO_HOST)];
    for args in [
        &[
            "show",
            "--output",
            out.to_str().unwrap(),
            jpeg.to_str().unwrap(),
        ][..],
        &[
            "show",
            "--output",
            out.to_str().unwrap(),
            "https://example.com",
        ],
        &["chart", "--output", out.to_str().unwrap(), "-"],
    ] {
        let output = tg_with_input(args, &missing, b"{\"series\": []}");
        assert_eq!(
            output.status.code(),
            Some(4),
            "{args:?}: {}",
            stderr(&output)
        );
        assert_eq!(
            stderr(&output),
            "Error: there is no Ladybird host at /nonexistent/tgk-ladybird-host\n",
            "{args:?}"
        );
    }
    // `--output` accepts only one source.
    let output = tg(&["show", "--output", "out.png", "a.html", "b.html"], &[]);
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        stderr(&output),
        "Error: --output only supports a single SOURCE\n"
    );
    std::fs::remove_dir_all(&directory).unwrap();
}

/// Runs `tg` in an isolated environment with `input` piped to stdin.
fn tg_with_input(args: &[&str], env: &[(&str, &str)], input: &[u8]) -> Output {
    use std::io::Write as _;
    use std::process::Stdio;

    let mut command = common::tg_command();
    if let Some(host) = common::host() {
        command.env("TGK_LADYBIRD_HOST", host);
    }
    let mut child = command
        .args(args)
        .envs(env.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("tg runs");
    // Ignore BrokenPipe when `tg` exits early (e.g. on a CLI error) before reading stdin.
    if let Err(error) = child.stdin.take().expect("its input").write_all(input) {
        assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe, "{error}");
    }
    child.wait_with_output().expect("tg ends")
}

fn png_size(path: &std::path::Path) -> (u32, u32) {
    let size = tgk::ImageFile::open(path).expect("a PNG file").size();
    (size.width, size.height)
}

fn png_picture(path: &std::path::Path) -> tgk::FrameBuffer {
    tgk::png::decode(&std::fs::read(path).expect("the PNG file")).expect("a PNG file tg wrote")
}

fn pixel(picture: &tgk::FrameBuffer, x: u32, y: u32) -> [u8; 3] {
    let [red, green, blue, _]: [u8; 4] = picture
        .view()
        .span(y, x, 1)
        .try_into()
        .expect("four bytes per pixel");
    [red, green, blue]
}

/// Fraction of non-white pixels in `picture`.
fn drawn(picture: &tgk::FrameBuffer) -> f64 {
    let pixels = picture.pixels().as_chunks::<4>().0;
    let drawn = pixels
        .iter()
        .filter(|&&[red, green, blue, _]| [red, green, blue] != [0xff; 3])
        .count();
    #[expect(clippy::cast_precision_loss, reason = "about a million pixels")]
    let share = drawn as f64 / pixels.len() as f64;
    share
}

#[test]
fn pages_charts_and_images_are_written_to_files() {
    if !host_found() {
        return;
    }
    let directory = std::env::temp_dir().join(format!("tg-cli-files-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let page = directory.join("page.html");
    std::fs::write(&page, "<!doctype html><p>Hello</p>").unwrap();
    let out = directory.join("page.png");
    let output = tg(
        &[
            "--scale",
            "2",
            "show",
            "--viewport",
            "200x100",
            "--output",
            out.to_str().unwrap(),
            page.to_str().unwrap(),
        ],
        &[],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(png_size(&out), (400, 200));

    let chart = directory.join("chart.png");
    let output = tg_with_input(
        &["chart", "--output", chart.to_str().unwrap(), "-"],
        &[],
        br#"{"xAxis": {"type": "category", "data": ["a", "b"]}, "yAxis": {}, "series": [{"type": "bar", "data": [1, 2]}]}"#,
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(png_size(&chart), (1280, 720));
    let small = directory.join("small.png");
    let output = tg_with_input(
        &[
            "chart",
            "--viewport",
            "400x300",
            "--output",
            small.to_str().unwrap(),
            "-",
        ],
        &[],
        br#"{"series": [{"type": "pie", "data": [1, 2]}]}"#,
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(png_size(&small), (400, 300));
    // Invalid JS and non-object/empty chart inputs should report clear errors.
    let output = tg_with_input(
        &["chart", "--output", chart.to_str().unwrap(), "-"],
        &[],
        b"option = {;",
    );
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).starts_with("Error: page error: SyntaxError"),
        "{}",
        stderr(&output)
    );
    for (input, error) in [
        (
            &b"[1, 2]"[..],
            "Error: ECharts option must be a JSON object\n",
        ),
        (b"", "Error: chart input is empty\n"),
    ] {
        let output = tg_with_input(
            &["chart", "--output", chart.to_str().unwrap(), "-"],
            &[],
            input,
        );
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(stderr(&output), error);
    }

    // Images are written at their natural size as PNG.
    let converted = directory.join("image.png");
    let output = tg(
        &[
            "show",
            "--output",
            converted.to_str().unwrap(),
            chart.to_str().unwrap(),
        ],
        &[],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(png_size(&converted), (1280, 720));
    std::fs::remove_dir_all(&directory).unwrap();
}

/// Spawns a local HTTP server that responds with `html` to every request; returns `host:port`.
fn serve(html: &'static str) -> String {
    use std::io::{Read as _, Write as _};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a port is free");
    let site = listener
        .local_addr()
        .expect("the port is bound")
        .to_string();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else {
                continue;
            };
            let mut request = Vec::new();
            let mut byte = [0];
            while !request.ends_with(b"\r\n\r\n") && stream.read(&mut byte).is_ok_and(|n| n == 1) {
                request.push(byte[0]);
            }
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n{html}",
                html.len()
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    site
}

#[test]
fn pages_are_written_to_files_by_their_sites_host_names() {
    if !host_found() {
        return;
    }
    // A red square, 50 CSS pixels each way, on blue.
    let site = serve(
        "<!doctype html><style>html { background: #3060c0 } body { margin: 0 } \
         div { width: 50px; height: 50px; background: #c03030 }</style><div></div>",
    );
    let page = format!("{site}/page");
    let directory = std::env::temp_dir().join(format!("tg-cli-site-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let out = directory.join("page.png");
    let (blue, red) = ([0x30, 0x60, 0xc0], [0xc0, 0x30, 0x30]);
    // Loopback hostnames default to HTTP. Both `tg show` and `tg web` render the same page,
    // and `tg web --zoom` scales it.
    for (args, square) in [
        (&["show", "--viewport", "200x100"][..], 50),
        (&["web", "--viewport", "200x100"], 50),
        (&["web", "--viewport", "200x100", "--zoom", "2"], 100),
    ] {
        let output = tg(
            &[args, &["--output", out.to_str().unwrap(), &page]].concat(),
            &[],
        );
        assert!(output.status.success(), "{args:?}: {}", stderr(&output));
        assert_eq!(png_size(&out), (200, 100), "{args:?}");
        let picture = png_picture(&out);
        assert_eq!(pixel(&picture, square - 5, 25), red, "{args:?}");
        assert_eq!(pixel(&picture, square + 5, 25), blue, "{args:?}");
    }
    // Unreachable servers should fail cleanly without writing an error page PNG.
    std::fs::remove_file(&out).unwrap();
    let closed = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a port is free");
        listener
            .local_addr()
            .expect("the port is bound")
            .to_string()
    };
    for command in ["show", "web"] {
        let output = tg(&[command, "--output", out.to_str().unwrap(), &closed], &[]);
        assert_eq!(output.status.code(), Some(1), "{command}");
        assert!(
            stderr(&output).starts_with("Error: the page did not load: "),
            "{command}: {}",
            stderr(&output)
        );
        assert!(!out.exists(), "{command}");
    }
    std::fs::remove_dir_all(&directory).unwrap();
}

#[test]
fn still_charts_with_effects_that_never_end_are_drawn() {
    if !host_found() {
        return;
    }
    let directory = std::env::temp_dir().join(format!("tg-cli-effects-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let chart = directory.join("chart.png");
    // Continuous effects (effectScatter ripples, lines trails) are frozen in still captures so
    // the screenshot finishes promptly instead of waiting for timeout.
    let started = std::time::Instant::now();
    let output = tg_with_input(
        &["chart", "--output", chart.to_str().unwrap(), "-"],
        &[],
        br#"{"xAxis": {}, "yAxis": {}, "series": [
            {"type": "effectScatter", "data": [[1, 2], [3, 4]]},
            {"type": "lines", "coordinateSystem": "cartesian2d", "effect": {"show": true},
             "data": [{"coords": [[1, 2], [3, 4]]}]}]}"#,
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        started.elapsed() < std::time::Duration::from_secs(20),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(png_size(&chart), (1280, 720));
    std::fs::remove_dir_all(&directory).unwrap();
}

#[test]
fn word_clouds_and_liquid_fills_are_drawn() {
    if !host_found() {
        return;
    }
    let directory = std::env::temp_dir().join(format!("tg-cli-custom-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let chart = directory.join("chart.png");
    let path = chart.to_str().unwrap();
    let light = ["chart", "--output", path, "-"];
    let dark = ["--theme", "dark", "chart", "--output", path, "-"];
    let liquid_fill =
        br#"{"series": {"type": "custom", "renderItem": "liquidFill", "data": [0.3]}}"#;
    // Bundled ECharts custom series work without naming a coordinate system, and liquidFill's
    // continuous wave animation is frozen in still captures.
    let started = std::time::Instant::now();
    let output = tg_with_input(&light, &[], liquid_fill);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "{:?}",
        started.elapsed()
    );
    // Center above the liquid line: default light glass color.
    assert_eq!(pixel(&png_picture(&chart), 640, 260), [0xe3, 0xf7, 0xff]);
    // In dark theme, the glass tint blends softly over the dark background.
    let output = tg_with_input(&dark, &[], liquid_fill);
    assert!(output.status.success(), "{}", stderr(&output));
    let picture = png_picture(&chart);
    let background = pixel(&picture, 0, 0);
    let glass = pixel(&picture, 640, 260);
    for ((glass, background), blue) in glass.into_iter().zip(background).zip([0xe3, 0xf7, 0xff]) {
        let faint = f64::from(background) + (f64::from(blue) - f64::from(background)) * 0.12;
        assert!(
            (f64::from(glass) - faint).abs() <= 2.0,
            "{glass} is not {faint} over {background}"
        );
    }
    // An explicit backgroundStyle color is preserved in dark theme and across subsequent updates.
    let output = tg_with_input(
        &dark,
        &[],
        b"myChart.setOption({ series: { type: 'custom', renderItem: 'liquidFill', data: [0.3],\n\
          itemPayload: { backgroundStyle: { color: '#ff0000' } } } });\n\
          option = { series: { type: 'custom', renderItem: 'liquidFill', data: [0.3] } };\n",
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(pixel(&png_picture(&chart), 640, 260), [0xff, 0, 0]);
    let output = tg_with_input(
        &light,
        &[],
        br#"{"series": {"type": "custom", "renderItem": "wordCloud", "data": [
            ["terminal", 60], ["graphics", 50], ["kit", 40], ["chart", 30], ["page", 25],
            ["frame", 20], ["pixel", 15], ["cell", 10], ["color", 8], ["image", 5]]}}"#,
    );
    assert!(output.status.success(), "{}", stderr(&output));
    // Words, on white.
    let drawn = drawn(&png_picture(&chart));
    assert!(drawn > 0.005, "{drawn}");
    std::fs::remove_dir_all(&directory).unwrap();
}

#[test]
fn drawing_needs_standard_output_to_be_the_terminal() {
    let directory = std::env::temp_dir().join(format!("tg-cli-output-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let png = directory.join("photo.png");
    let mut header = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
    header.extend_from_slice(&[0, 0, 0, 8, 0, 0, 0, 8, 8, 6, 0, 0, 0]);
    std::fs::write(&png, header).unwrap();
    // Piped stdout should fail immediately without probing the terminal.
    for args in [
        &["show", png.to_str().unwrap()][..],
        &["clear"],
        &["demo"],
        &["dev"],
        &["dev", "input"],
    ] {
        let output = tg(args, &[]);
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        assert_eq!(
            stderr(&output),
            "Error: stdout is not a terminal; run tg directly without redirecting output\n",
            "{args:?}"
        );
    }
    std::fs::remove_dir_all(&directory).unwrap();
}

#[test]
fn a_log_file_that_cannot_be_opened_is_an_error() {
    let output = tg(&["--log", "/no-such-directory/tg.log", "clear"], &[]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).starts_with("Error: couldn't open log file /no-such-directory/tg.log: "),
        "{}",
        stderr(&output)
    );
}

#[test]
fn the_dev_galleries_are_listed() {
    let output = tg(&["dev", "--list"], &[]);
    assert!(output.status.success());
    assert_eq!(
        stdout(&output),
        "motion   fullscreen motion with dynamic resolution (synthetic, map, dashboard)\n\
         input    interactive tester for keyboard, pointer, wheel, and paste events\n"
    );
}

#[test]
fn usage_errors_exit_with_status_2() {
    for args in [
        &["frobnicate"][..],
        &["--no-such-option", "doctor"],
        &["show"],
        &["show", "photo.png", "--rows", "0"],
        &["doctor", "unexpected"],
        &["demo", "unexpected"],
        &["dev", "motion", "unexpected"],
    ] {
        let output = tg(args, &[]);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        assert!(stderr(&output).starts_with("Error: "), "{args:?}");
    }
}

#[test]
fn invalid_environment_variables_are_usage_errors() {
    let output = tg(&["bench"], &[("TGK_TRANSPORT", "carrier-pigeon")]);
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        stderr(&output),
        "Error: invalid value `carrier-pigeon` for TGK_TRANSPORT: \
         expected auto, shm, file, or inline\n"
    );
}
