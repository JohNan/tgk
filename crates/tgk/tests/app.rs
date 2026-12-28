//! End-to-end integration tests running [`App`] inside scripted pseudo-terminals.
//!
//! Each test spawns a child process on a PTY, exercises frame presentation, fences, input,
//! chrome, resizes, or signals, and verifies both the child's printed summary and the raw
//! escape-sequence output.

use std::io::Write as _;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustix::process::Signal;
use rustix::termios::LocalModes;
use tgk::term::harness::{Harness, Link, Outcome, Profile, Session, find};
use tgk::term::{Key, Modifiers};
use tgk::{
    Activity, AlphaMode, App, CellPos, CellRect, Choice, ColorCorrection, ColorScheme, Command,
    Dialog, DialogKind, DisplayMode, Event, EventSink, Exit, Fit, FrameBuffer, FrameHandle,
    GridSize, ImageFile, InputEvent, KeyChord, Menu, MenuItem, Options, PixelFormat, PixelPoint,
    PixelRect, PixelSize, PixelSource, PointerShape, Renderer, RendererError, RendererEvent, Rgba8,
    Shortcuts, Step, SurfaceOptions, TextStyle, Toolbar, Transport, Viewport,
};

use self::common::{Inflating, assert_clean, checkpoints, run_until};

mod common;

const TIMEOUT: Duration = Duration::from_secs(30);

/// Marker printed by child processes once initialized so the test harness knows when to send input.
const READY: &str = "<ready>";

fn finish(session: Session) -> (Outcome, String) {
    let outcome = session.wait(TIMEOUT).expect("the child ends");
    let output = String::from_utf8_lossy(&outcome.output).replace("\r\n", "\n");
    (outcome, output)
}

fn restored(outcome: &Outcome) -> bool {
    outcome
        .termios
        .local_modes
        .contains(LocalModes::ICANON | LocalModes::ECHO)
}

fn ready() {
    print!("{READY}");
    std::io::stdout().flush().expect("flushed");
}

/// Builds a fully damaged frame with 34-pixel-tall horizontal stripes (matching harness cell
/// height) where each row's blue channel is `row * 10`.
fn striped(size: PixelSize) -> FrameHandle {
    let mut buffer = FrameBuffer::new(size, PixelFormat::Bgra8, AlphaMode::Premultiplied);
    let width = size.width as usize;
    for (index, pixel) in buffer
        .pixels_mut()
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .enumerate()
    {
        let row = u8::try_from(index / width / 34).expect("a row");
        *pixel = [row * 10, 40, 20, 255];
    }
    buffer.damage_mut().set_rect(PixelRect::from_size(size));
    FrameHandle::owned(buffer)
}

/// Builds a fully damaged solid-color opaque frame.
fn solid(size: PixelSize, blue: u8) -> FrameHandle {
    let mut buffer = FrameBuffer::new(size, PixelFormat::Bgra8, AlphaMode::Premultiplied);
    for pixel in buffer.pixels_mut().as_chunks_mut::<4>().0 {
        *pixel = [blue, 40, 20, 255];
    }
    buffer.damage_mut().set_rect(PixelRect::from_size(size));
    FrameHandle::owned(buffer)
}

#[test]
fn fullscreen_surfaces_present_frames_and_the_terminal_is_restored() {
    let session = Harness::new(Profile::ghostty())
        .run(|| {
            let mut app = App::open(Options::default()).expect("the app opens");
            let (source, frames) = PixelSource::new();
            let surface = app
                .add_surface(
                    DisplayMode::Fullscreen { chrome_rows: 1 },
                    SurfaceOptions::default(),
                    Some(Box::new(source)),
                )
                .expect("a surface");
            let size = app.surface_size(surface).expect("its size");
            for blue in [10, 20, 30] {
                frames
                    .send(solid(size, blue))
                    .expect("the source takes frames");
                // Send one at a time so frames aren't coalesced.
                let deadline = Instant::now() + Duration::from_millis(100);
                assert!(run_until(&mut app, deadline).is_none());
            }
            assert!(app.flush(Duration::from_secs(5)).expect("flushed"));
            let metrics = app.metrics(surface).expect("metrics");
            let answered = metrics
                .records()
                .filter(|record| record.rtt.is_some())
                .count();
            let summary = format!(
                "<size {size}><received {}><sent {}><answered {answered}>",
                metrics.received(),
                metrics.sent()
            );
            app.close().expect("closed");
            print!("{summary}");
        })
        .expect("the session starts");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
    assert!(restored(&outcome));
    // 80×24 cells of 16×34 pixels, one row left for chrome.
    assert!(
        output.ends_with("<size 1280×782><received 3><sent 3><answered 3>"),
        "{output:?}"
    );
    let entered = output.find("\x1b[?1049h").expect("the alternate screen");
    let first = output.find("\x1b_Ga=T").expect("an image");
    assert!(entered < first);
    assert!(output[first..].contains(",t=s,"), "shared memory");
    assert!(output[first..].contains(",N=1,"), "transient hint");
    assert!(output[first..].contains("\x1b[c"), "fenced");
    assert!(
        output.contains("\x1b[?1049l"),
        "the alternate screen is left"
    );
}

#[test]
fn kitty_without_feature_queries_gets_no_transient_hint() {
    // kitty before 0.48 rejects commands with unknown keys like `N`.
    let session = Harness::new(Profile::kitty_0_45())
        .run(|| {
            let mut app = App::open(Options::default()).expect("the app opens");
            let surface = app
                .add_surface(
                    DisplayMode::Fullscreen { chrome_rows: 1 },
                    SurfaceOptions::default(),
                    None,
                )
                .expect("a surface");
            let size = app.surface_size(surface).expect("its size");
            app.present(surface, solid(size, 10)).expect("presented");
            assert!(app.flush(Duration::from_secs(5)).expect("flushed"));
            app.close().expect("closed");
        })
        .expect("the session starts");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
    let image = output.find("\x1b_Ga=T").expect("an image");
    assert!(!output[image..].contains(",N=1,"), "{output:?}");
}

#[test]
fn inline_surfaces_make_room_and_leave_the_cursor_below() {
    make_room_and_leave_the_cursor_below(Profile::kitty());
}

#[test]
fn in_cmux_inline_surfaces_make_room_and_leave_the_cursor_below() {
    make_room_and_leave_the_cursor_below(Profile::cmux());
}

fn make_room_and_leave_the_cursor_below(profile: Profile) {
    let query = cursor_query(&profile);
    let cell = profile.cell_size.expect("a cell size");
    let session = Harness::new(profile)
        .run(|| {
            let mut app = App::open(Options::default()).expect("the app opens");
            let surface = app
                .add_surface(
                    DisplayMode::Inline { cols: 10, rows: 3 },
                    SurfaceOptions::still(),
                    None,
                )
                .expect("a surface");
            let size = app.surface_size(surface).expect("its size");
            app.present(surface, solid(size, 99)).expect("presented");
            assert!(app.flush(Duration::from_secs(5)).expect("flushed"));
            app.remove_surface(surface).expect("removed");
            app.close().expect("closed");
            print!("<size {size}>");
        })
        .expect("the session starts");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
    assert!(restored(&outcome));
    // Newlines reserve rows below the cursor before querying cursor position.
    assert!(
        output.contains(&format!("\x1b\\\n\n\n{query}")),
        "{output:?}"
    );
    let size = format!("<size {}×{}>", cell.width_px * 10, cell.height_px * 3);
    assert!(output.ends_with(&size), "{output:?}");
    assert!(!output.contains("\x1b[?1049h"), "stays on main screen");
    assert!(
        output.contains("c=10,r=3,C=1"),
        "placed over its cells: {output:?}"
    );
    // Harness cursor starts on row 1, so a 3-row surface leaves the cursor on row 4.
    assert!(output.contains("\x1b[4;1H"), "{output:?}");
}

#[test]
fn a_quit_shortcut_ends_the_session() {
    let session = Harness::new(Profile::ghostty())
        .run(|| {
            let mut app = App::open(Options::default()).expect("the app opens");
            app.add_surface(
                DisplayMode::Fullscreen { chrome_rows: 0 },
                SurfaceOptions::default(),
                None,
            )
            .expect("a surface");
            ready();
            let mut keys = Vec::new();
            let exit = loop {
                match app.next(Some(Instant::now() + TIMEOUT)).expect("runs") {
                    Step::Exit(exit) => break exit,
                    Step::Event(Event::Key(key)) => keys.push(key.key),
                    _ => {}
                }
            };
            app.close().expect("closed");
            print!("<{exit:?}><keys {keys:?}>");
        })
        .expect("the session starts");
    assert!(session.wait_for(READY.as_bytes(), TIMEOUT));
    // `a`, then Ctrl+Q, in the kitty keyboard protocol the app asked for.
    session.send(b"\x1b[97u\x1b[113;5u").expect("typed");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
    assert!(output.ends_with("<Quit><keys [Char('a')]>"), "{output:?}");
    assert!(restored(&outcome));
}

#[test]
fn the_last_frames_are_flushed_after_a_quit() {
    let session = Harness::new(Profile::ghostty())
        .run(|| {
            let mut app = App::open(Options::default()).expect("the app opens");
            let surface = app
                .add_surface(
                    DisplayMode::Fullscreen { chrome_rows: 0 },
                    SurfaceOptions::default(),
                    None,
                )
                .expect("a surface");
            let size = app.surface_size(surface).expect("its size");
            ready();
            let exit = run_until(&mut app, Instant::now() + TIMEOUT);
            // Frames submitted after a quit signal still flush and get acknowledged.
            app.present(surface, solid(size, 3)).expect("presented");
            let flushed = app.flush(Duration::from_secs(5)).expect("flushed");
            let answered = app
                .metrics(surface)
                .expect("metrics")
                .records()
                .filter(|record| record.rtt.is_some())
                .count();
            app.close().expect("closed");
            print!("<{exit:?}><flushed {flushed}><answered {answered}>");
        })
        .expect("the session starts");
    assert!(session.wait_for(READY.as_bytes(), TIMEOUT));
    session.send(b"\x1b[113;5u").expect("typed");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
    assert!(
        output.ends_with("<Some(Quit)><flushed true><answered 1>"),
        "{output:?}"
    );
}

#[test]
fn a_termination_signal_ends_the_session() {
    let session = Harness::new(Profile::ghostty())
        .run(|| {
            let mut app = App::open(Options::default()).expect("the app opens");
            ready();
            let exit = run_until(&mut app, Instant::now() + TIMEOUT);
            app.close().expect("closed");
            print!("<{exit:?}>");
        })
        .expect("the session starts");
    assert!(session.wait_for(READY.as_bytes(), TIMEOUT));
    session.signal(Signal::TERM).expect("signaled");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
    assert!(output.ends_with("<Some(Signal(Terminate))>"), "{output:?}");
}

#[test]
fn waiting_for_the_terminal_ends_with_the_session() {
    let session = Harness::new(Profile::ghostty())
        .run(|| {
            // Minimal PNG header (only the IHDR dimensions are parsed).
            let directory = std::env::temp_dir().join(format!("tgk-app-{}", std::process::id()));
            std::fs::create_dir_all(&directory).expect("a directory");
            let path = directory.join("image.png");
            let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
            png.extend_from_slice(&[0, 0, 0, 8, 0, 0, 0, 8, 8, 6, 0, 0, 0]);
            std::fs::write(&path, png).expect("written");
            let image = ImageFile::open(&path).expect("a PNG file");
            let mut app = App::open(Options::default()).expect("the app opens");
            ready();
            let exit = run_until(&mut app, Instant::now() + TIMEOUT);
            // Once shutdown has begun, blocking terminal operations return Interrupted immediately.
            let shown = app.show_image(&image, Fit::Shrink, None);
            app.close().expect("closed");
            std::fs::remove_dir_all(&directory).expect("removed");
            print!("<{exit:?}><{shown:?}>");
        })
        .expect("the session starts");
    assert!(session.wait_for(READY.as_bytes(), TIMEOUT));
    session.signal(Signal::TERM).expect("signaled");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
    assert!(
        output.ends_with("<Some(Signal(Terminate))><Err(Interrupted(Signal(Terminate)))>"),
        "{output:?}"
    );
}

#[test]
fn the_hud_shows_in_the_chrome_row() {
    // Wide enough that the HUD line is not truncated.
    let session = Harness::new(Profile::ghostty())
        .size(120, 24)
        .run(|| {
            let mut app = App::open(Options::default()).expect("the app opens");
            let (source, frames) = PixelSource::new();
            let surface = app
                .add_surface(
                    DisplayMode::Fullscreen { chrome_rows: 1 },
                    SurfaceOptions::default(),
                    Some(Box::new(source)),
                )
                .expect("a surface");
            let size = app.surface_size(surface).expect("its size");
            frames.send(solid(size, 1)).expect("sent");
            ready();
            // F12 toggles the HUD on; it renders immediately and refreshes every 250 ms.
            run_until(&mut app, Instant::now() + Duration::from_millis(600));
            let shown = app.hud_shown();
            app.close().expect("closed");
            print!("<shown {shown}>");
        })
        .expect("the session starts");
    assert!(session.wait_for(READY.as_bytes(), TIMEOUT));
    session.send(b"\x1b[24~").expect("F12");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
    assert!(output.ends_with("<shown true>"), "{output:?}");
    // The bottom row of 24, in reverse video.
    assert!(output.contains("\x1b[24;1H\x1b[0;7m "), "{output:?}");
    assert!(output.contains(" fps | "), "{output:?}");
    assert!(output.contains("| shared memory |"), "{output:?}");
}

#[test]
fn the_status_row_shows_unless_the_hud_covers_it() {
    let session = Harness::new(Profile::ghostty())
        .run(|| {
            let mut app = App::open(Options::default()).expect("the app opens");
            // Status set before adding a surface appears once the surface reserves a chrome row.
            app.set_status("motion \u{b7} Ctrl-Q quits");
            app.add_surface(
                DisplayMode::Fullscreen { chrome_rows: 1 },
                SurfaceOptions::default(),
                None,
            )
            .expect("a surface");
            run_until(&mut app, Instant::now() + Duration::from_millis(50));
            app.set_hud(true);
            run_until(&mut app, Instant::now() + Duration::from_millis(100));
            app.set_hud(false);
            run_until(&mut app, Instant::now() + Duration::from_millis(50));
            app.close().expect("closed");
        })
        .expect("the session starts");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
    // The bottom row of 24, plain, in one synchronized update.
    let status = format!(
        "\x1b[?2026h\x1b[24;1H\x1b[0mmotion \u{b7} Ctrl-Q quits{}\x1b[0m\x1b[?2026l",
        " ".repeat(59)
    );
    let first = output.find(&status).expect("the status row");
    let hud = output.find("\x1b[24;1H\x1b[0;7m ").expect("the HUD");
    let last = output.rfind(&status).expect("the status row again");
    assert!(first < hud && hud < last, "{output:?}");
}

#[test]
fn the_text_layer_changes_with_the_frame_it_waits_for() {
    let session = Harness::new(Profile::ghostty())
        .run(|| {
            let mut app = App::open(Options::default()).expect("the app opens");
            let surface = app
                .add_surface(
                    DisplayMode::Fullscreen { chrome_rows: 0 },
                    SurfaceOptions::default(),
                    None,
                )
                .expect("a surface");
            let size = app.surface_size(surface).expect("its size");
            app.present(surface, solid(size, 10)).expect("presented");
            app.request_redraw(surface).expect("asked");
            assert!(run_until_redraw(&mut app, Instant::now() + TIMEOUT));
            // The first frame was just presented, so the second waits for the next pacing slot.
            // Text updated before `present` should wait and ship with that second frame.
            let style = TextStyle::new().fg(Rgba8::opaque(1, 2, 3)).bold().italic();
            assert_eq!(app.text().print(2, 1, "Hello", style), 5);
            app.present(surface, solid(size, 20)).expect("presented");
            run_until(&mut app, Instant::now() + Duration::from_millis(100));
            app.close().expect("closed");
        })
        .expect("the session starts");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
    let text = output
        .find("\x1b[2;3H\x1b[0;1;3;38;2;1;2;3mHello")
        .expect("the text");
    let begin = output[..text]
        .rfind("\x1b[?2026h")
        .expect("an update begins");
    let end = text + output[text..].find("\x1b[?2026l").expect("and ends");
    assert!(
        output[begin..end].contains("\x1b_Ga=T"),
        "the second frame is in the same synchronized update: {output:?}"
    );
    assert!(
        output[..begin].contains("\x1b_Ga=T"),
        "after the first frame: {output:?}"
    );
}

#[test]
fn redraws_come_once_each_frame_has_been_presented() {
    let session = Harness::new(Profile::ghostty())
        .run(|| {
            let mut app = App::open(Options::default()).expect("the app opens");
            let surface = app
                .add_surface(
                    DisplayMode::Fullscreen { chrome_rows: 0 },
                    SurfaceOptions::default(),
                    None,
                )
                .expect("a surface");
            let size = app.surface_size(surface).expect("its size");
            let mut sent = Vec::new();
            for blue in [10, 20, 30, 40] {
                app.request_redraw(surface).expect("asked");
                // Duplicate requests coalesce into a single redraw event.
                app.request_redraw(surface).expect("asked again");
                loop {
                    match app.next(Some(Instant::now() + TIMEOUT)).expect("runs") {
                        Step::Event(Event::Redraw(id)) if id == surface => break,
                        Step::Event(_) => {}
                        step => panic!("no redraw: {step:?}"),
                    }
                }
                sent.push(app.metrics(surface).expect("metrics").sent());
                app.present(surface, solid(size, blue)).expect("presented");
            }
            let extra = run_until_redraw(&mut app, Instant::now() + Duration::from_millis(100));
            app.close().expect("closed");
            print!("<sent {sent:?}><extra {extra}>");
        })
        .expect("the session starts");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
    assert!(
        output.ends_with("<sent [0, 1, 2, 3]><extra false>"),
        "{output:?}"
    );
}

#[test]
fn redraws_without_frames_come_at_the_frame_rate() {
    // macOS timer coalescing can delay wake-ups by over 100 ms, dropping redraws at faster rates.
    // Run at 5 fps (200 ms apart) and allow one redraw either way.
    let redraws = redraws_without_frames(5.0, Duration::from_secs(1));
    assert!((4..=6).contains(&redraws), "{redraws} redraws");
}

#[test]
fn redraws_without_frames_are_capped_at_the_highest_frame_rate() {
    let redraws = redraws_without_frames(1000.0, Duration::from_millis(100));
    assert!(redraws <= 110, "{redraws} redraws");
}

/// Counts the redraws a surface gets during `window` at `max_fps` when it keeps requesting
/// redraws without presenting frames.
fn redraws_without_frames(max_fps: f64, window: Duration) -> u32 {
    let session = Harness::new(Profile::ghostty())
        .run(|| {
            let mut app = App::open(Options::default().max_fps(max_fps)).expect("the app opens");
            let surface = app
                .add_surface(
                    DisplayMode::Fullscreen { chrome_rows: 0 },
                    SurfaceOptions::default(),
                    None,
                )
                .expect("a surface");
            let deadline = Instant::now() + window;
            let mut redraws = 0;
            app.request_redraw(surface).expect("asked");
            while run_until_redraw(&mut app, deadline) {
                redraws += 1;
                app.request_redraw(surface).expect("asked again");
            }
            app.close().expect("closed");
            print!("<redraws {redraws}>");
        })
        .expect("the session starts");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
    output
        .rsplit_once("<redraws ")
        .and_then(|(_, rest)| rest.strip_suffix('>'))
        .and_then(|count| count.parse().ok())
        .expect("a count")
}

#[test]
fn redraws_keep_their_cadence_after_a_late_one() {
    let session = Harness::new(Profile::ghostty())
        .run(|| {
            let mut app = App::open(Options::default().max_fps(2.0)).expect("the app opens");
            let surface = app
                .add_surface(
                    DisplayMode::Fullscreen { chrome_rows: 0 },
                    SurfaceOptions::default(),
                    None,
                )
                .expect("a surface");
            let deadline = Instant::now() + TIMEOUT;
            let redraw = |app: &mut App| {
                app.request_redraw(surface).expect("asked");
                assert!(run_until_redraw(app, deadline));
                Instant::now()
            };
            let first = redraw(&mut app);
            // Take the second redraw 250 ms after it is due.
            std::thread::sleep(Duration::from_millis(750));
            redraw(&mut app);
            let third = redraw(&mut app);
            app.close().expect("closed");
            let elapsed = third - first;
            assert!(elapsed < Duration::from_millis(1125), "{elapsed:?}");
        })
        .expect("the session starts");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
}

#[test]
fn surfaces_without_a_renderer_are_redrawn_at_their_new_size() {
    let session = Harness::new(Profile::ghostty())
        .run(|| {
            let mut app = App::open(Options::default()).expect("the app opens");
            let surface = app
                .add_surface(
                    DisplayMode::Fullscreen { chrome_rows: 0 },
                    SurfaceOptions::default(),
                    None,
                )
                .expect("a surface");
            let size = app.surface_size(surface).expect("its size");
            app.present(surface, solid(size, 1)).expect("presented");
            assert!(app.flush(Duration::from_secs(5)).expect("flushed"));
            ready();
            // No explicit request_redraw: resizing the surface should trigger one.
            assert!(run_until_redraw(&mut app, Instant::now() + TIMEOUT));
            let resized = app.surface_size(surface).expect("its size");
            app.text().print(0, 19, "hints", TextStyle::new());
            app.present(surface, solid(resized, 2)).expect("presented");
            assert!(app.flush(Duration::from_secs(5)).expect("flushed"));
            app.close().expect("closed");
            print!("<redrawn at {resized}>");
        })
        .expect("the session starts");
    assert!(session.wait_for(READY.as_bytes(), TIMEOUT));
    session.resize(60, 20).expect("resized");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
    // 60 columns of 16 pixels, 20 rows of 34.
    assert!(output.ends_with("<redrawn at 960×680>"), "{output:?}");
    // Resizing can shift or rewrap rows on the alternate screen, so every row is rewritten, not
    // just the one with text.
    let resized = &output[output.find(READY).expect("ready")..];
    for row in 1..=20 {
        assert!(
            resized.contains(&format!("\x1b[{row};1H")),
            "row {row}: {output:?}"
        );
    }
    assert!(resized.contains("hints"), "{output:?}");
}

#[test]
fn resizes_redraw_only_the_apps_own_surfaces() {
    let session = Harness::new(Profile::ghostty())
        .run(|| {
            let mut app = App::open(Options::default()).expect("the app opens");
            app.set_toolbar(Some(&Toolbar::default()))
                .expect("a toolbar");
            let surface = app
                .add_surface(
                    DisplayMode::Fullscreen { chrome_rows: 0 },
                    SurfaceOptions::default(),
                    None,
                )
                .expect("a surface");
            let size = app.surface_size(surface).expect("its size");
            app.present(surface, solid(size, 1)).expect("presented");
            assert!(app.flush(Duration::from_secs(5)).expect("flushed"));
            ready();
            // Resizing updates tgk's internal toolbar surface too, which shouldn't emit a redraw.
            let (mut ours, mut others) = (0, 0);
            let mut until = Instant::now() + TIMEOUT;
            loop {
                match app.next(Some(until)).expect("runs") {
                    Step::Event(Event::Redraw(id)) if id == surface => {
                        ours += 1;
                        until = until.min(Instant::now() + Duration::from_millis(200));
                    }
                    Step::Event(Event::Redraw(_)) => others += 1,
                    Step::Timeout | Step::Exit(_) => break,
                    _ => {}
                }
            }
            app.close().expect("closed");
            print!("<redraws {ours} {others}>");
        })
        .expect("the session starts");
    assert!(session.wait_for(READY.as_bytes(), TIMEOUT));
    session.resize(60, 20).expect("resized");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
    assert!(output.ends_with("<redraws 1 0>"), "{output:?}");
}

/// Runs `app` until `deadline` and returns whether an [`Event::Redraw`] arrived.
fn run_until_redraw(app: &mut App, deadline: Instant) -> bool {
    loop {
        match app.next(Some(deadline)).expect("runs") {
            Step::Event(Event::Redraw(_)) => return true,
            Step::Event(_) => {}
            _ => return false,
        }
    }
}

#[test]
fn surfaces_without_a_renderer_choose_their_pointer_shape() {
    choose_a_pointer_shape(Profile::ghostty(), "pointer");
}

#[test]
fn in_iterm2_pointer_shapes_take_x11_names() {
    choose_a_pointer_shape(Profile::iterm2(), "hand2");
}

/// Checks that setting a surface's pointer shape sends `name` for the given terminal `profile`.
fn choose_a_pointer_shape(profile: Profile, name: &str) {
    let session = Harness::new(profile)
        .run(|| {
            let mut app = App::open(Options::default()).expect("the app opens");
            let surface = app
                .add_surface(
                    DisplayMode::Fullscreen { chrome_rows: 0 },
                    SurfaceOptions::default().interactive(true),
                    None,
                )
                .expect("a surface");
            app.set_pointer_shape(surface, PointerShape::Pointer)
                .expect("a shape");
            ready();
            let mut moves = 0;
            let exit = loop {
                match app.next(Some(Instant::now() + TIMEOUT)).expect("runs") {
                    Step::Exit(exit) => break exit,
                    Step::Event(Event::Input(_, InputEvent::Pointer(_))) => moves += 1,
                    _ => {}
                }
            };
            app.close().expect("closed");
            print!("<{exit:?}><moves {moves}>");
        })
        .expect("the session starts");
    assert!(session.wait_for(READY.as_bytes(), TIMEOUT));
    session
        .send(b"\x1b[<35;100;100M\x1b[113;5u")
        .expect("moved, then quit");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
    assert!(output.ends_with("<Quit><moves 1>"), "{output:?}");
    assert!(
        output.contains(&format!("\x1b]22;{name}\x1b\\")),
        "{output:?}"
    );
}

/// Returns the CPU time consumed by this process.
fn cpu_time() -> Duration {
    let time = rustix::time::clock_gettime(rustix::time::ClockId::ProcessCPUTime);
    Duration::new(
        u64::try_from(time.tv_sec).expect("non-negative"),
        u32::try_from(time.tv_nsec).expect("under a second"),
    )
}

/// Stub renderer that records every [`Activity`] transition.
struct Activities(Arc<Mutex<Vec<Activity>>>);

impl Renderer for Activities {
    fn start(&mut self, _: Viewport, _: EventSink) -> Result<(), RendererError> {
        Ok(())
    }

    fn set_viewport(&mut self, _: Viewport) -> Result<(), RendererError> {
        Ok(())
    }

    fn input(&mut self, _: InputEvent) -> Result<(), RendererError> {
        Ok(())
    }

    fn set_activity(&mut self, activity: Activity) -> Result<(), RendererError> {
        self.0
            .lock()
            .expect("nobody panics holding it")
            .push(activity);
        Ok(())
    }

    fn request_full_frame(&mut self) -> Result<(), RendererError> {
        Ok(())
    }

    fn stop(&mut self) -> Result<(), RendererError> {
        Ok(())
    }
}

/// Runs the app until its surface's latest activity is `wanted`, or the test's timeout.
fn run_until_activity(app: &mut App, activities: &Mutex<Vec<Activity>>, wanted: Activity) {
    let deadline = Instant::now() + TIMEOUT;
    let latest = || {
        activities
            .lock()
            .expect("nobody panics holding it")
            .last()
            .copied()
    };
    while latest() != Some(wanted) && Instant::now() < deadline {
        assert!(run_until(app, Instant::now() + Duration::from_millis(10)).is_none());
    }
    assert_eq!(latest(), Some(wanted));
}

#[test]
fn a_hidden_window_waits_without_drawing_and_catches_up_when_shown() {
    let session = Harness::new(Profile::ghostty())
        .size(120, 24)
        .run(|| {
            let mut app = App::open(Options::default()).expect("the app opens");
            let activities = Arc::new(Mutex::new(Vec::new()));
            app.add_surface(
                DisplayMode::Fullscreen { chrome_rows: 1 },
                SurfaceOptions::default(),
                Some(Box::new(Activities(Arc::clone(&activities)))),
            )
            .expect("a surface");
            // Both the HUD refresh (250 ms) and notice expiry (4 s) elapse while hidden without
            // triggering redraws or spinning the loop.
            app.set_status("The status");
            app.notice("Hidden soon");
            app.set_hud(true);
            run_until(&mut app, Instant::now() + Duration::from_millis(50));
            ready();
            run_until_activity(&mut app, &activities, Activity::Hidden);
            let before = cpu_time();
            assert!(run_until(&mut app, Instant::now() + Duration::from_secs(5)).is_none());
            let used = cpu_time().saturating_sub(before);
            app.set_hud(false);
            print!("<hidden>");
            std::io::stdout().flush().expect("flushed");
            run_until_activity(&mut app, &activities, Activity::Focused);
            run_until(&mut app, Instant::now() + Duration::from_millis(100));
            app.close().expect("closed");
            print!("<cpu {}>", used.as_millis());
        })
        .expect("the session starts");
    assert!(session.wait_for(READY.as_bytes(), TIMEOUT));
    session.send(b"\x1b[?999;2n").expect("hidden");
    assert!(session.wait_for(b"<hidden>", TIMEOUT));
    let shown = session.output_len();
    session.send(b"\x1b[?999;1n").expect("shown");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
    let cpu: u128 = output
        .rsplit_once("<cpu ")
        .and_then(|(_, rest)| rest.strip_suffix('>'))
        .and_then(|ms| ms.parse().ok())
        .expect("the CPU time");
    assert!(cpu < 200, "{cpu} ms of CPU time in 5 s while hidden");
    // Once visible again, the status row redraws immediately without the expired notice.
    let after = String::from_utf8_lossy(&outcome.output[shown..]);
    assert!(after.contains("The status"), "{after:?}");
    assert!(!after.contains("Hidden soon"), "{after:?}");
}

#[test]
fn a_remote_terminal_gets_frames_inline() {
    let session = Harness::new(Profile::ghostty().over_ssh())
        .run(|| {
            let mut app = App::open(Options::default()).expect("the app opens");
            let transport = app.transport();
            let surface = app
                .add_surface(
                    DisplayMode::Region(CellRect::new(CellPos::new(2, 2), GridSize::new(4, 2))),
                    SurfaceOptions::default(),
                    None,
                )
                .expect("a surface");
            let size = app.surface_size(surface).expect("its size");
            app.present(surface, solid(size, 7)).expect("presented");
            assert!(app.flush(Duration::from_secs(5)).expect("flushed"));
            app.close().expect("closed");
            print!("<{transport}>");
        })
        .expect("the session starts");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
    assert!(
        output.ends_with(&format!("<{}>", Transport::Inline)),
        "{output:?}"
    );
    let image = output.find("\x1b_Ga=T").expect("an image");
    assert!(!output[image..].contains(",t=s,"), "{output:?}");
    // A region at column 2, row 2: its image is placed there and deleted at the end.
    assert!(output[..image].ends_with("\x1b[3;3H"), "{output:?}");
    assert!(output.contains("a=d,d=I,i="), "{output:?}");
}

/// Returns a solid frame with a small colored square in the top-left corner.
fn with_corner(size: PixelSize, red: u8) -> FrameHandle {
    let mut buffer = FrameBuffer::new(size, PixelFormat::Bgra8, AlphaMode::Premultiplied);
    let width = size.width as usize;
    let pixels = buffer.pixels_mut().as_chunks_mut::<4>().0;
    for (index, pixel) in pixels.iter_mut().enumerate() {
        let corner = index % width < 5 && index / width < 5;
        *pixel = [9, 40, if corner { red } else { 20 }, 255];
    }
    buffer.damage_mut().set_rect(PixelRect::from_size(size));
    FrameHandle::owned(buffer)
}

#[test]
fn changes_never_cover_another_surface() {
    // iTerm2 cannot edit images in place, so small updates are placed on top as overlay images.
    let session = Harness::new(Profile::iterm2().over_ssh())
        .run(|| {
            let mut app = App::open(Options::default()).expect("the app opens");
            let add = |app: &mut App, col, row, cols, rows, options| {
                let region = CellRect::new(CellPos::new(col, row), GridSize::new(cols, rows));
                app.add_surface(DisplayMode::Region(region), options, None)
                    .expect("a surface")
            };
            let show = |app: &mut App, surface, red| {
                let size = app.surface_size(surface).expect("its size");
                app.present(surface, with_corner(size, red))
                    .expect("presented");
                assert!(app.flush(Duration::from_secs(5)).expect("flushed"));
            };
            let mark = |name: &str| {
                print!("<{name}>");
                std::io::stdout().flush().expect("flushed");
            };
            let usual = SurfaceOptions::default();
            let chart = add(&mut app, 2, 2, 20, 8, usual);
            let _beside = add(&mut app, 30, 2, 10, 8, usual);
            show(&mut app, chart, 1);
            mark("alone");
            show(&mut app, chart, 2);
            mark("covered");
            let popup = add(&mut app, 10, 5, 20, 3, usual.z_index(1));
            show(&mut app, popup, 1);
            show(&mut app, chart, 3);
            show(&mut app, chart, 4);
            mark("uncovered");
            app.remove_surface(popup).expect("removed");
            show(&mut app, chart, 5);
            show(&mut app, chart, 6);
            mark("closing");
            app.close().expect("closed");
        })
        .expect("the session starts");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
    let pictures_over = |from: &str, to: &str| {
        let part = output.split(from).nth(1).expect("the marker");
        let part = part.split(to).next().expect("the marker");
        part.matches("\x1b_Ga=p,").count()
    };
    assert_eq!(pictures_over("<alone>", "<covered>"), 1, "{output:?}");
    assert_eq!(pictures_over("<covered>", "<uncovered>"), 0, "{output:?}");
    assert!(pictures_over("<uncovered>", "<closing>") > 0, "{output:?}");
}

#[test]
fn embedded_surfaces_leave_an_exact_picture_behind() {
    leave_an_exact_picture_behind(Profile::ghostty(), |model| model);
}

#[test]
fn in_old_kitty_embedded_surfaces_leave_an_exact_picture_behind() {
    leave_an_exact_picture_behind(Profile::kitty_0_45(), TerminalModel::like_old_kitty);
}

/// Verifies that closing an embedded surface over SSH leaves its exact picture under `profile`,
/// in a model configured with `traits`.
fn leave_an_exact_picture_behind(profile: Profile, traits: fn(TerminalModel) -> TerminalModel) {
    let cell = profile.cell_size.expect("a cell size");
    let session = Harness::new(profile.over_ssh())
        .size(40, 12)
        .run(|| {
            let options = Options::default().color_correction(ColorCorrection::Off);
            let mut app = App::open(options).expect("the app opens");
            let surface = app
                .add_surface(
                    DisplayMode::Embedded { cols: 30, rows: 8 },
                    SurfaceOptions::default(),
                    None,
                )
                .expect("a surface");
            let size = app.surface_size(surface).expect("its size");
            let text = app.placeholder_text(surface).expect("its text");
            print!("<picture>\x1b[1;1H{text}");
            std::io::stdout().flush().expect("flushed");
            // Noise has far more than 256 colors, and 20 ms is too short for normal refinement
            // before close. Closing must still leave the exact image behind.
            app.present(surface, noise(size)).expect("presented");
            run_until(&mut app, Instant::now() + Duration::from_millis(20));
            app.close().expect("closed");
        })
        .expect("the session starts");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
    let start = find(&outcome.output, b"<picture>").expect("the marker") + b"<picture>".len();
    let geometry = tgk_protocol::model::Geometry {
        cols: 40,
        rows: 12,
        cell_width: cell.width_px,
        cell_height: cell.height_px,
    };
    let mut model = traits(TerminalModel::with_media(geometry, Inflating));
    model.feed(&outcome.output[start..]);
    let canvas = model.rasterize(tgk_protocol::model::Area {
        col: 0,
        row: 0,
        cols: 30,
        rows: 8,
    });
    let expected = noise(PixelSize::new(canvas.width(), canvas.height()));
    let expected = expected.view().to_straight_rgba().0;
    assert!(canvas.pixels() == expected);
}

/// Returns an opaque frame of random colors.
fn noise(size: PixelSize) -> FrameHandle {
    let mut buffer = FrameBuffer::new(size, PixelFormat::Bgra8, AlphaMode::Premultiplied);
    let mut state = 0x2545_f491_u32;
    for pixel in buffer.pixels_mut().as_chunks_mut::<4>().0 {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        let [blue, green, red, _] = state.to_le_bytes();
        *pixel = [blue, green, red, 255];
    }
    buffer.damage_mut().set_rect(PixelRect::from_size(size));
    FrameHandle::owned(buffer)
}

#[test]
fn synthetic_motion_is_presented_and_traced() {
    let session = Harness::new(Profile::ghostty())
        .run(|| {
            // The child's own file: the closure runs in a process of its own.
            let trace =
                std::env::temp_dir().join(format!("tgk-app-trace-{}.json", std::process::id()));
            // Disable color conversion so frame pacing stays fast and identical across platforms
            // even in debug builds.
            let options = Options::default()
                .trace(Some(trace.clone()))
                .color_correction(ColorCorrection::Off);
            let mut app = App::open(options).expect("the app opens");
            let (renderer, control) = tgk::SyntheticRenderer::new(tgk::Workload::Partial);
            control.set_rate(Some(120.0));
            let surface = app
                .add_surface(
                    DisplayMode::Fullscreen { chrome_rows: 0 },
                    SurfaceOptions::default(),
                    Some(Box::new(renderer)),
                )
                .expect("a surface");
            run_until(&mut app, Instant::now() + Duration::from_millis(700));
            let metrics = app.metrics(surface).expect("metrics");
            let tiled = metrics
                .records()
                .filter(|record| record.strategy == tgk::Strategy::Tiled)
                .count();
            let summary = format!(
                "<drawn {}><sent {}><tiled {tiled}>",
                control.frames(),
                metrics.sent()
            );
            app.close().expect("closed");
            let text = std::fs::read_to_string(&trace).expect("the trace");
            std::fs::remove_file(&trace).expect("removed");
            let array = text.starts_with('[') && text.trim_end().ends_with(']');
            print!(
                "{summary}<array {array}><presented {}><ended {}>",
                text.matches(r#""name":"present""#).count(),
                text.matches(r#""ph":"e""#).count()
            );
        })
        .expect("the session starts");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
    let summary = &output[output.rfind("<drawn").expect("a summary")..];
    let number = |label: &str| -> u64 {
        let start = summary.find(label).expect(label) + label.len();
        summary[start..].split('>').next().unwrap().parse().unwrap()
    };
    // Rendered at 120 fps, capped at 60 fps on output, predominantly tiled.
    let sent = number("<sent ");
    assert!(number("<drawn ") > sent, "{summary}");
    assert!((10..=45).contains(&sent), "{summary}");
    assert!(number("<tiled ") >= sent / 2, "{summary}");
    // Trace output is a valid JSON array with one present span and completed flights.
    assert!(summary.contains("<array true>"), "{summary}");
    assert_eq!(number("<presented "), sent, "{summary}");
    assert!(number("<ended ") > 0, "{summary}");
}

#[test]
fn pictures_are_shrunk_to_their_cells_and_placed_at_their_own_size() {
    let session = Harness::new(Profile::ghostty())
        .run(|| {
            let mut app = App::open(Options::default()).expect("the app opens");
            // Wider than ten cells of 16 pixels: shrunk to 160 × 40.
            let frame = solid(PixelSize::new(400, 100), 9);
            app.show_frame(frame.view(), Fit::Shrink, Some(GridSize::new(10, 5)))
                .expect("shown");
            app.close().expect("closed");
        })
        .expect("the session starts");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
    assert!(restored(&outcome));
    let start = output.find("\x1b_Ga=T").expect("an image");
    let command = &output[start..start + output[start..].find("\x1b\\").expect("its end")];
    assert!(command.contains(",s=160,v=40,"), "{command:?}");
    assert!(command.contains(",t=s,"), "in shared memory: {command:?}");
    assert!(!command.contains(",c="), "at its own size: {command:?}");
    // 40 pixels take two rows of 34: the cursor ends on the third.
    assert!(output.contains("\x1b[3;1H"), "{output:?}");
}

#[test]
fn animations_are_played_by_the_terminal() {
    let session = Harness::new(Profile::ghostty().over_ssh())
        .run(|| {
            let mut app = App::open(Options::default()).expect("the app opens");
            let first = solid(PixelSize::new(20, 10), 1);
            let second = solid(PixelSize::new(20, 10), 2);
            let frames = [
                (first.view(), Duration::from_millis(100)),
                (second.view(), Duration::from_millis(250)),
            ];
            app.show_animation(&frames, std::num::NonZeroU32::new(2), Fit::Shrink, None)
                .expect("shown");
            app.close().expect("closed");
        })
        .expect("the session starts");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
    let root = output.find("\x1b_Ga=T").expect("the first frame");
    // Search after the root frame because startup capability probing also sends `a=f` commands.
    let after = |command: &str| output[root..].find(command).map(|at| root + at);
    let frame = after("\x1b_Ga=f").expect("the second frame");
    let gap = after("\x1b_Ga=a,i=").expect("the first frame's gap");
    assert!(root < frame && frame < gap, "{output:?}");
    // Over SSH, frames are sent inline as PNG to save bandwidth.
    let command = &output[root..root + output[root..].find(';').expect("its data")];
    assert!(
        command.contains(",f=100,") && !command.contains(",t="),
        "{command:?}"
    );
    assert!(output[frame..].contains(",z=250,"), "{output:?}");
    assert!(output[gap..].contains(",r=1,z=100"), "{output:?}");
    // Played twice, which the protocol counts as three loops, and started.
    assert!(output.contains(",s=3,v=3"), "{output:?}");
}

#[test]
fn where_the_terminal_plays_no_animations_the_first_frame_is_shown() {
    // iTerm2 rejects animation commands with an error; showing the first frame must still succeed.
    let session = Harness::new(Profile::iterm2().over_ssh())
        .run(|| {
            let mut app = App::open(Options::default()).expect("the app opens");
            let first = solid(PixelSize::new(20, 10), 1);
            let second = solid(PixelSize::new(20, 10), 2);
            let frames = [
                (first.view(), Duration::from_millis(100)),
                (second.view(), Duration::from_millis(250)),
            ];
            print!("<showing>");
            std::io::stdout().flush().expect("flushed");
            app.show_animation(&frames, None, Fit::Shrink, None)
                .expect("shown");
            app.close().expect("closed");
        })
        .expect("the session starts");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
    let shown = &output[output.find("<showing>").expect("the marker")..];
    assert_eq!(shown.matches("\x1b_Ga=T").count(), 1, "{shown:?}");
    assert!(
        !shown.contains("\x1b_Ga=f") && !shown.contains("\x1b_Ga=a"),
        "{shown:?}"
    );
}

#[test]
fn ghostty_on_macos_gets_colors_in_display_p3() {
    let session = Harness::new(Profile::ghostty())
        .run(|| {
            let app = App::open(Options::default()).expect("the app opens");
            print!("<{}>", app.color_correction());
            app.close().expect("closed");
        })
        .expect("the session starts");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
    let expected = if cfg!(target_os = "macos") {
        ColorCorrection::DisplayP3
    } else {
        ColorCorrection::Off
    };
    assert!(output.ends_with(&format!("<{expected}>")), "{output:?}");
}

#[test]
fn colors_are_converted_when_asked() {
    // Over SSH the remote platform is unknown, so Auto resolves to Off unless overridden.
    let session = Harness::new(Profile::ghostty().over_ssh())
        .run(|| {
            let options = Options::default().color_correction(ColorCorrection::DisplayP3);
            let mut app = App::open(options).expect("the app opens");
            let auto = ColorCorrection::Auto.resolve(app.capabilities());
            // Two pixels of pure sRGB red.
            let mut red = FrameBuffer::new(
                PixelSize::new(2, 1),
                PixelFormat::Bgra8,
                AlphaMode::Premultiplied,
            );
            red.pixels_mut()
                .copy_from_slice(&[0, 0, 255, 255, 0, 0, 255, 255]);
            app.show_frame(red.view(), Fit::Natural, None)
                .expect("shown");
            app.close().expect("closed");
            print!("<{auto}>");
        })
        .expect("the session starts");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
    assert!(output.ends_with("<off>"), "{output:?}");
    let picture = inline_png(&output);
    let red = [234, 51, 35, 255];
    assert_eq!(picture.pixels().as_chunks().0, [red; 2], "in Display P3");
}

/// Decodes the first image in `output`, asserting it was sent inline as PNG.
fn inline_png(output: &str) -> FrameBuffer {
    let start = output.find("\x1b_Ga=T").expect("a picture");
    let (command, rest) = output[start..].split_once(';').expect("its data");
    assert!(command.contains(",f=100,"), "{command:?}");
    let data = &rest[..rest.find("\x1b\\").expect("its end")];
    let mut bytes = Vec::new();
    tgk::protocol::base64::decode(data.as_bytes(), &mut bytes).expect("base64");
    tgk::png::decode(&bytes).expect("a PNG file")
}

/// Stub renderer that records every received input and viewport update as a log line.
struct Recorder {
    input: Arc<Mutex<Vec<String>>>,
}

impl Renderer for Recorder {
    fn start(&mut self, _: Viewport, _: EventSink) -> Result<(), RendererError> {
        Ok(())
    }

    fn set_viewport(&mut self, viewport: Viewport) -> Result<(), RendererError> {
        self.input
            .lock()
            .expect("nobody panics holding it")
            .push(format!("viewport {}", viewport.size));
        Ok(())
    }

    fn input(&mut self, event: InputEvent) -> Result<(), RendererError> {
        let line = match event {
            InputEvent::Pointer(pointer) => format!(
                "{:?} {},{} held {} clicks {}",
                pointer.kind,
                pointer.position.x,
                pointer.position.y,
                pointer.buttons.iter().count(),
                pointer.clicks
            ),
            InputEvent::Wheel(wheel) => format!(
                "wheel {},{} at {},{}",
                wheel.delta_x, wheel.delta_y, wheel.position.x, wheel.position.y
            ),
            InputEvent::Key(key) => format!("{:?} {:?}", key.kind, key.key),
            other => format!("{other:?}"),
        };
        self.input
            .lock()
            .expect("nobody panics holding it")
            .push(line);
        Ok(())
    }

    fn set_activity(&mut self, _: Activity) -> Result<(), RendererError> {
        Ok(())
    }

    fn request_full_frame(&mut self) -> Result<(), RendererError> {
        Ok(())
    }

    fn stop(&mut self) -> Result<(), RendererError> {
        Ok(())
    }
}

/// Runs a 20 × 10 interactive surface at cell (2, 1) using `profile`, sends `sent` once ready,
/// and returns the outcome, captured output, and lines logged by the surface and app. `sent` must
/// end with Ctrl+Q.
fn interact(profile: Profile, sent: &[u8]) -> (Outcome, String, Vec<String>) {
    let session = Harness::new(profile)
        .run(|| {
            let mut app = App::open(Options::default()).expect("the app opens");
            let input = Arc::new(Mutex::new(Vec::new()));
            let region = CellRect::new(CellPos::new(2, 1), GridSize::new(20, 10));
            let surface = app
                .add_surface(
                    DisplayMode::Region(region),
                    SurfaceOptions::default().interactive(true),
                    Some(Box::new(Recorder {
                        input: Arc::clone(&input),
                    })),
                )
                .expect("a surface");
            assert_eq!(app.focus(), Some(surface));
            ready();
            let mut application = Vec::new();
            let exit = loop {
                match app.next(Some(Instant::now() + TIMEOUT)).expect("runs") {
                    Step::Exit(exit) => break exit,
                    Step::Event(Event::Mouse(mouse)) => application.push(format!("{mouse:?}")),
                    Step::Event(Event::Key(key)) => application.push(format!("{:?}", key.key)),
                    _ => {}
                }
            };
            app.close().expect("closed");
            println!();
            for line in input.lock().expect("nobody panics holding it").iter() {
                println!("surface: {line}");
            }
            for line in &application {
                println!("application: {line}");
            }
            print!("<{exit:?}>");
        })
        .expect("the session starts");
    assert!(session.wait_for(READY.as_bytes(), TIMEOUT));
    session.send(sent).expect("sent");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
    assert!(output.ends_with("<Quit>"), "{output:?}");
    let lines = output
        .lines()
        .filter(|line| line.starts_with("surface: ") || line.starts_with("application: "))
        .map(str::to_owned)
        .collect();
    (outcome, output, lines)
}

#[test]
fn interactive_surfaces_take_the_pointer_keys_and_pastes_in_their_own_pixels() {
    // The surface starts at pixel (32, 34) and is 320 × 340. Input: move over it, drag off its
    // right edge, wheel, key press and release, paste, move outside, Ctrl+Q.
    let (outcome, output, lines) = interact(
        Profile::ghostty(),
        b"\x1b[<35;40;40M\x1b[<0;40;40M\x1b[<32;400;40M\x1b[<0;400;40m\x1b[<65;40;40M\
          \x1b[97u\x1b[97;1:3u\x1b[200~hi\x1b[201~\x1b[<35;5;5M\x1b[113;5u",
    );
    assert!(restored(&outcome));
    assert_eq!(
        lines,
        [
            "surface: Move 8,6 held 0 clicks 0",
            "surface: Press(Left) 8,6 held 1 clicks 1",
            "surface: Move 319,6 held 1 clicks 0",
            "surface: Release(Left) 319,6 held 0 clicks 1",
            "surface: Leave 319,6 held 0 clicks 0",
            "surface: wheel 0,34 at 8,6",
            "surface: Press Char('a')",
            "surface: Release Char('a')",
            "surface: Text(\"hi\")",
            "application: MouseEvent { kind: Move(None), modifiers: Modifiers(0), position: Pixel { x: 5, y: 5 } }",
        ],
        "{output:?}"
    );
    // Mouse reports in pixels, pastes, the keyboard protocol and focus reports on the main
    // screen, all undone.
    for (entered, left) in [
        (
            "\x1b[?1003h\x1b[?1006h\x1b[?1016h",
            "\x1b[?1016l\x1b[?1006l\x1b[?1003l",
        ),
        ("\x1b[?2004h", "\x1b[?2004l"),
        ("\x1b[>27u", "\x1b[<u"),
        ("\x1b[?1004h", "\x1b[?1004l"),
    ] {
        let at = output
            .find(entered)
            .unwrap_or_else(|| panic!("{entered:?} in {output:?}"));
        assert!(output[at..].contains(left), "{left:?}");
    }
}

#[test]
fn in_iterm2_the_pointer_is_in_device_pixels() {
    // Surface starts at pixel (28, 34) (14 × 34 cells). iTerm2 sends one-based points at 2×:
    // (21, 21) maps to pixel (40, 40) inside the surface, and (3, 3) to (4, 4) outside.
    let (_, output, lines) = interact(
        Profile::iterm2(),
        b"\x1b[<35;21;21M\x1b[<0;21;21M\x1b[<0;21;21m\x1b[<35;3;3M\x1b[113;5u",
    );
    assert_eq!(
        lines,
        [
            "surface: Move 12,6 held 0 clicks 0",
            "surface: Press(Left) 12,6 held 1 clicks 1",
            "surface: Release(Left) 12,6 held 0 clicks 1",
            "surface: Leave 12,6 held 0 clicks 0",
            "application: MouseEvent { kind: Move(None), modifiers: Modifiers(0), position: Pixel { x: 4, y: 4 } }",
        ],
        "{output:?}"
    );
}

#[test]
fn the_toolbar_takes_its_row_and_the_keyboard_while_its_field_is_edited() {
    let session = Harness::new(Profile::ghostty())
        .run(|| {
            let reload = KeyChord::new(Key::Char('r'), Modifiers::CTRL);
            let address = KeyChord::new(Key::Char('l'), Modifiers::CTRL);
            let shortcuts = Shortcuts::default()
                .with_application([reload])
                .with_address([address]);
            let mut app =
                App::open(Options::default().shortcuts(shortcuts)).expect("the app opens");
            let mut toolbar = Toolbar::default();
            toolbar.address = "https://example.com/".to_owned();
            toolbar.back = true;
            app.set_toolbar(Some(&toolbar)).expect("a toolbar");
            let input = Arc::new(Mutex::new(Vec::new()));
            let surface = app
                .add_surface(
                    DisplayMode::Fullscreen { chrome_rows: 0 },
                    SurfaceOptions::default().interactive(true),
                    Some(Box::new(Recorder {
                        input: Arc::clone(&input),
                    })),
                )
                .expect("a surface");
            let size = app.surface_size(surface).expect("its size");
            ready();
            let mut application = Vec::new();
            let exit = loop {
                match app.next(Some(Instant::now() + TIMEOUT)).expect("runs") {
                    Step::Exit(exit) => break exit,
                    Step::Event(Event::Toolbar(action)) => {
                        application.push(format!("{action:?}"));
                    }
                    Step::Event(Event::Key(key)) => application.push(format!("{:?}", key.key)),
                    Step::Event(Event::Mouse(mouse)) => application.push(format!("{mouse:?}")),
                    _ => {}
                }
            };
            app.close().expect("closed");
            println!();
            println!("size: {size}");
            for line in input.lock().unwrap().iter() {
                println!("surface: {line}");
            }
            for line in &application {
                println!("application: {line}");
            }
            print!("<{exit:?}>");
        })
        .expect("the session starts");
    assert!(session.wait_for(READY.as_bytes(), TIMEOUT));
    session
        .send(
            // Over the page, and on to the back button, which is clicked; a press in the field,
            // which takes the keyboard, dragged over "example.com"; a key typed, the
            // application's key, a paste and Enter; the address key, a key typed at once and
            // Enter; a click in the page; Ctrl+Q.
            b"\x1b[<35;40;100M\x1b[<35;16;17M\x1b[<0;16;17M\x1b[<0;16;17m\
              \x1b[<35;242;17M\x1b[<0;242;17M\x1b[<32;330;17M\x1b[<32;418;17M\x1b[<0;418;17m\
              \x1b[107u\x1b[114;5u\x1b[200~.org\x1b[201~\x1b[13u\
              \x1b[108;5u\x1b[120u\x1b[13u\
              \x1b[<35;40;100M\x1b[<0;40;100M\x1b[<0;40;100m\x1b[113;5u",
        )
        .expect("sent");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
    assert!(restored(&outcome));
    // The toolbar's picture on the top row, a row of 80 cells of 16 × 34 pixels, beneath the
    // cells; the page below it.
    assert!(output.contains("s=1280,v=34,"), "the toolbar");
    assert!(output.contains("z=-1073741825"), "beneath the cells");
    assert!(output.contains("size: 1280×782"), "{output:?}");
    // The text cursor over the field.
    assert!(output.contains("\x1b]22;text\x1b\\"), "the text cursor");
    let lines: Vec<&str> = output
        .lines()
        .filter(|line| line.starts_with("surface: ") || line.starts_with("application: "))
        .collect();
    assert_eq!(
        lines,
        [
            "surface: Move 40,66 held 0 clicks 0",
            // Off the page, onto the toolbar.
            "surface: Leave 40,66 held 0 clicks 0",
            // The field has the keyboard, and the page loses the focus until it lets it go,
            // twice.
            "surface: Focus(false)",
            "surface: Focus(true)",
            "surface: Focus(false)",
            "surface: Focus(true)",
            "surface: Move 40,66 held 0 clicks 0",
            "surface: Press(Left) 40,66 held 1 clicks 1",
            "surface: Release(Left) 40,66 held 0 clicks 1",
            "application: Back",
            "application: Char('r')",
            "application: Go(\"https://k.org/\")",
            "application: Go(\"x\")",
        ],
        "{output:?}"
    );
    assert!(output.ends_with("<Quit>"), "{output:?}");
}

#[test]
fn without_the_mouse_interactive_surfaces_take_keys_only() {
    let session = Harness::new(Profile::kitty())
        .run(|| {
            let mut app = App::open(Options::default().mouse(false)).expect("the app opens");
            let input = Arc::new(Mutex::new(Vec::new()));
            app.add_surface(
                DisplayMode::Fullscreen { chrome_rows: 1 },
                SurfaceOptions::default().interactive(true),
                Some(Box::new(Recorder {
                    input: Arc::clone(&input),
                })),
            )
            .expect("a surface");
            ready();
            let exit = run_until(&mut app, Instant::now() + TIMEOUT);
            app.close().expect("closed");
            println!();
            for line in input.lock().unwrap().iter() {
                println!("surface: {line}");
            }
            print!("<{exit:?}>");
        })
        .expect("the session starts");
    assert!(session.wait_for(READY.as_bytes(), TIMEOUT));
    session.send(b"\x1b[120u\x1b[113;5u").expect("typed");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
    assert!(!output.contains("\x1b[?1003h"), "no mouse reports");
    // kitty reports releases, so none is made up for the key typed.
    assert!(
        output.ends_with("\nsurface: Press Char('x')\n<Some(Quit)>"),
        "{output:?}"
    );
}

/// Stub renderer that requests a pointer shape, dialog, and popup menu, and responds to
/// selection queries according to `answers`.
struct Asker {
    sink: Option<EventSink>,
    answers: Answers,
    unanswered: usize,
    commands: Arc<Mutex<Vec<String>>>,
    picture: Option<fn(PixelSize) -> FrameHandle>,
}

impl Asker {
    fn tell(&self, event: RendererEvent) {
        if let Some(sink) = &self.sink {
            let _ = sink.send(event);
        }
    }
}

impl Renderer for Asker {
    fn start(&mut self, viewport: Viewport, sink: EventSink) -> Result<(), RendererError> {
        self.sink = Some(sink);
        if let Some(picture) = self.picture {
            self.tell(RendererEvent::Frame(picture(viewport.size)));
        }
        self.tell(RendererEvent::PointerShape(PointerShape::Pointer));
        self.tell(RendererEvent::Dialog(Dialog {
            kind: DialogKind::Confirm,
            message: "Leave this page?".to_owned(),
        }));
        Ok(())
    }

    fn set_viewport(&mut self, _: Viewport) -> Result<(), RendererError> {
        Ok(())
    }

    fn input(&mut self, input: InputEvent) -> Result<(), RendererError> {
        if let InputEvent::Wheel(_) = input {
            self.commands
                .lock()
                .expect("nobody panics holding it")
                .push("Wheel".to_owned());
        }
        Ok(())
    }

    fn set_activity(&mut self, _: Activity) -> Result<(), RendererError> {
        Ok(())
    }

    fn request_full_frame(&mut self) -> Result<(), RendererError> {
        Ok(())
    }

    fn command(&mut self, command: Command) -> Result<(), RendererError> {
        self.commands
            .lock()
            .expect("nobody panics holding it")
            .push(format!("{command:?}"));
        match command {
            Command::CloseDialog(_) => {
                let choice = |id, label: &str| {
                    MenuItem::Choice(Choice {
                        id,
                        label: label.to_owned(),
                        selected: id == 1,
                        enabled: true,
                    })
                };
                self.tell(RendererEvent::Menu(Menu {
                    position: PixelPoint::new(32, 68),
                    min_width: 160,
                    items: vec![choice(1, "Apple"), choice(2, "Banana")],
                }));
            }
            Command::ReportSelection => {
                self.unanswered += 1;
                let answers: &[&str] = match self.answers {
                    Answers::Now(text) => &[text],
                    Answers::Never => &[],
                    // The first request waits for the second: nothing was selected then.
                    Answers::Late(_) if self.unanswered < 2 => &[],
                    Answers::Late(text) => &["", text],
                };
                for answer in answers {
                    self.unanswered -= 1;
                    self.tell(RendererEvent::Selection((*answer).to_owned()));
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn stop(&mut self) -> Result<(), RendererError> {
        Ok(())
    }
}

/// Controls how [`Asker`] replies to [`Command::ReportSelection`].
#[derive(Debug, Clone, Copy)]
enum Answers {
    /// Reply immediately with this text.
    Now(&'static str),
    /// Never reply (triggers copy timeout).
    Never,
    /// Hold the first reply until a second request arrives, then return `""` followed by this text.
    Late(&'static str),
}

fn asking(answers: Answers) -> Session {
    asking_with(answers, SurfaceOptions::default().interactive(true))
}

fn asking_with(answers: Answers, options: SurfaceOptions) -> Session {
    asking_in(Profile::ghostty(), answers, options, None)
}

fn asking_in(
    profile: Profile,
    answers: Answers,
    options: SurfaceOptions,
    picture: Option<fn(PixelSize) -> FrameHandle>,
) -> Session {
    Harness::new(profile)
        .run(move || {
            let options_for_app = Options::default()
                .transport(picture.map(|_| Transport::Inline))
                .color_correction(ColorCorrection::Off);
            let mut app = App::open(options_for_app).expect("the app opens");
            let commands = Arc::new(Mutex::new(Vec::new()));
            app.add_surface(
                DisplayMode::Fullscreen { chrome_rows: 1 },
                options,
                Some(Box::new(Asker {
                    sink: None,
                    answers,
                    unanswered: 0,
                    commands: Arc::clone(&commands),
                    picture,
                })),
            )
            .expect("a surface");
            ready();
            let exit = run_until(&mut app, Instant::now() + TIMEOUT);
            app.close().expect("closed");
            println!();
            for command in commands.lock().expect("nobody panics holding it").iter() {
                println!("command: {command}");
            }
            print!("<{exit:?}>");
        })
        .expect("the session starts")
}

fn commands(output: &str) -> Vec<&str> {
    output
        .lines()
        .filter_map(|line| line.strip_prefix("command: "))
        .collect()
}

#[test]
fn the_chrome_answers_dialogs_and_menus_and_copies_the_selection() {
    let session = asking(Answers::Now("copied text"));
    assert!(session.wait_for(READY.as_bytes(), TIMEOUT));
    assert!(session.wait_for("Leave this page?".as_bytes(), TIMEOUT));
    // Enter answers the dialog.
    session.send(b"\x1b[13u").expect("sent");
    // The menu: down to Banana, and Enter.
    assert!(session.wait_for("Banana".as_bytes(), TIMEOUT));
    session.send(b"\x1b[B\x1b[13u").expect("sent");
    // The pointer over the surface, which takes it again; Ctrl+C copies what is selected; then
    // Ctrl+Q.
    session.send(b"\x1b[<35;100;100M\x1b[99;5u").expect("sent");
    assert!(session.wait_for("Copied 11 characters".as_bytes(), TIMEOUT));
    session.send(b"\x1b[113;5u").expect("sent");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
    assert_eq!(
        commands(&output),
        [
            "CloseDialog(Accept(\"\"))",
            "CloseMenu(Some(2))",
            "ReportSelection"
        ],
        "{output:?}"
    );
    assert!(output.ends_with("<Some(Quit)>"), "{output:?}");
    // The dialog's box, the content's pointer shape, the clipboard, and the shape restored.
    assert!(output.contains("╭"), "{output:?}");
    let shape = output
        .find("\x1b]22;pointer\x1b\\")
        .expect("the pointer shape");
    assert!(
        output.contains("\x1b]52;c;Y29waWVkIHRleHQ=\x1b\\"),
        "{output:?}"
    );
    assert!(output[shape..].contains("\x1b]22;\x1b\\"), "restored");
}

#[test]
fn copying_with_nothing_selected_quits() {
    let session = asking(Answers::Now(""));
    assert!(session.wait_for("Leave this page?".as_bytes(), TIMEOUT));
    // Escape cancels the dialog; the menu is chosen from with the pointer. It opens at cell
    // (2, 2), below its element, and Apple is on its first row inside the border: row 3, from
    // pixel 102 down.
    session.send(b"\x1b[27u").expect("sent");
    assert!(session.wait_for("Banana".as_bytes(), TIMEOUT));
    session.send(b"\x1b[<0;60;110M").expect("sent");
    session.send(b"\x1b[99;5u").expect("sent");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
    assert_eq!(
        commands(&output),
        [
            "CloseDialog(Cancel)",
            "CloseMenu(Some(1))",
            "ReportSelection"
        ],
        "{output:?}"
    );
    assert!(output.ends_with("<Some(Quit)>"), "{output:?}");
    assert!(!output.contains("\x1b]52;"), "nothing copied");
}

#[test]
fn a_copy_the_content_does_not_answer_is_given_up_and_the_session_goes_on() {
    let session = asking(Answers::Never);
    assert!(session.wait_for("Leave this page?".as_bytes(), TIMEOUT));
    session.send(b"\x1b[27u").expect("sent");
    assert!(session.wait_for("Banana".as_bytes(), TIMEOUT));
    session.send(b"\x1b[<0;60;110M").expect("sent");
    // Ctrl+C with an unresponsive renderer times out after 1s and displays a notice.
    session.send(b"\x1b[99;5u").expect("sent");
    assert!(session.wait_for(b"Not copied: timed out waiting for selection", TIMEOUT));
    session.send(b"\x1b[113;5u").expect("sent");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
    assert_eq!(
        commands(&output),
        [
            "CloseDialog(Cancel)",
            "CloseMenu(Some(1))",
            "ReportSelection"
        ],
        "{output:?}"
    );
    // Ended by Ctrl+Q, not by the copy.
    assert!(output.ends_with("<Some(Quit)>"), "{output:?}");
    assert!(!output.contains("\x1b]52;"), "nothing copied");
}

#[test]
fn dialogs_open_only_over_surfaces_the_chrome_covers() {
    // An explicit z-index of 0 places the surface above cell backgrounds, so dialogs are
    // dismissed instead of rendering hidden behind the image.
    let session = asking_with(
        Answers::Now(""),
        SurfaceOptions::default().interactive(true).z_index(0),
    );
    assert!(session.wait_for(READY.as_bytes(), TIMEOUT));
    // The menu that the answer brings is closed too, which the second command says.
    assert!(!session.wait_for(b"Banana", Duration::from_millis(500)));
    session.send(b"\x1b[113;5u").expect("sent");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
    assert_eq!(
        commands(&output),
        ["CloseDialog(Cancel)", "CloseMenu(None)"],
        "{output:?}"
    );
    assert!(!output.contains("Leave this page?"), "{output:?}");
}

#[test]
fn a_late_answer_to_a_copy_given_up_answers_nothing() {
    let session = asking(Answers::Late("copied text"));
    assert!(session.wait_for("Leave this page?".as_bytes(), TIMEOUT));
    session.send(b"\x1b[27u").expect("sent");
    assert!(session.wait_for("Banana".as_bytes(), TIMEOUT));
    session.send(b"\x1b[<0;60;110M").expect("sent");
    // First copy times out; when the second triggers both replies, the stale empty reply is
    // ignored and the second copy's text lands on the clipboard.
    session.send(b"\x1b[99;5u").expect("sent");
    assert!(session.wait_for(b"Not copied", TIMEOUT));
    session.send(b"\x1b[99;5u").expect("sent");
    assert!(
        session.wait_for(b"\x1b]52;c;Y29waWVkIHRleHQ=\x1b\\", TIMEOUT),
        "second copy text written to clipboard"
    );
    session.send(b"\x1b[113;5u").expect("sent");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
    assert!(output.ends_with("<Some(Quit)>"), "{output:?}");
}

#[test]
fn dialogs_and_menus_take_ctrl_c_and_every_mouse_report() {
    let session = asking(Answers::Now("copied text"));
    assert!(session.wait_for("Leave this page?".as_bytes(), TIMEOUT));
    // The wheel sideways, which the dialog has no use for, and Ctrl+C, which cancels it.
    session.send(b"\x1b[<66;100;100M\x1b[99;5u").expect("sent");
    assert!(session.wait_for("Banana".as_bytes(), TIMEOUT));
    // Ctrl+C closes the menu without a choice, and the session goes on until Ctrl+Q.
    session.send(b"\x1b[99;5u").expect("sent");
    session.send(b"\x1b[113;5u").expect("sent");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
    assert_eq!(
        commands(&output),
        ["CloseDialog(Cancel)", "CloseMenu(None)"],
        "{output:?}"
    );
    assert!(output.ends_with("<Some(Quit)>"), "{output:?}");
}

#[test]
fn inline_surfaces_follow_the_lines_a_resize_moves() {
    follow_the_lines_a_resize_moves(Profile::ghostty());
}

#[test]
fn without_decxcpr_inline_surfaces_follow_the_lines_a_resize_moves() {
    follow_the_lines_a_resize_moves(Profile::ghostty_1_3());
}

/// Checks that inline surfaces in a terminal of `profile` follow the lines a resize moves,
/// asking where the cursor went as the terminal answers.
fn follow_the_lines_a_resize_moves(profile: Profile) {
    let query = cursor_query(&profile);
    let session = Harness::new(profile)
        .run(|| {
            let mut app = App::open(Options::default()).expect("the app opens");
            let surface = app
                .add_surface(
                    DisplayMode::Inline { cols: 80, rows: 3 },
                    SurfaceOptions::default(),
                    None,
                )
                .expect("a surface");
            let size = app.surface_size(surface).expect("its size");
            app.present(surface, solid(size, 1)).expect("presented");
            assert!(app.flush(Duration::from_secs(5)).expect("flushed"));
            // The terminal reflows the lines above the surface on a resize, two more of them
            // now: the cursor, on the line below the surface (row 4), moves down with it.
            print!("\x1b[6;1H<moved>");
            std::io::stdout().flush().expect("flushed");
            ready();
            // Until the resize has been followed.
            let deadline = Instant::now() + TIMEOUT;
            while app.surface_size(surface) == Some(size) && Instant::now() < deadline {
                let _ = app.next(Some(Instant::now() + Duration::from_millis(20)));
            }
            // At once: the frame waits until the app knows where the surface went.
            let resized = app.surface_size(surface).expect("its size");
            app.present(surface, solid(resized, 2)).expect("presented");
            assert!(app.flush(Duration::from_secs(5)).expect("flushed"));
            app.close().expect("closed");
            print!("<resized {resized}>");
        })
        .expect("the session starts");
    assert!(session.wait_for(READY.as_bytes(), TIMEOUT));
    session.resize(60, 24).expect("resized");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
    // 60 columns of 16 pixels, 3 rows of 34.
    assert!(output.ends_with("<resized 960×102>"), "{output:?}");
    // The first frame at the row room was made at, the cursor left below it; after the move
    // and the resize, the cursor is asked for and the next frame goes two rows lower.
    let first = output.find("\x1b_Ga=T").expect("a frame");
    let row_of = |at: usize| {
        let cup = output[..at].rfind("\x1b[").expect("a cursor move");
        output[cup + 2..at]
            .split(';')
            .next()
            .and_then(|row| row.parse::<u32>().ok())
            .expect("a row")
    };
    let moved = output.find("<moved>").expect("moved");
    let asked = moved + output[moved..].find(query).expect("the cursor asked for");
    let second = asked + output[asked..].find("\x1b_Ga=T").expect("a second frame");
    assert_eq!(row_of(second), row_of(first) + 2, "{output:?}");
    // On the main screen, the shell's text around the surface is left untouched.
    assert!(!output[moved..].contains(&" ".repeat(16)), "{output:?}");
}

#[test]
fn renderers_waiting_for_the_app_are_stopped() {
    let session = Harness::new(Profile::ghostty())
        .run(|| {
            let mut app = App::open(Options::default()).expect("the app opens");
            let flooded = || {
                let (source, frames) = PixelSource::new();
                // Fill the event channel past capacity while the app isn't reading it.
                let flood = move || {
                    std::thread::spawn(move || {
                        while frames.send(solid(PixelSize::new(1, 1), 1)).is_ok() {}
                    });
                    std::thread::sleep(Duration::from_millis(500));
                };
                (Box::new(source), flood)
            };
            let (first, flood_first) = flooded();
            let (second, _) = flooded();
            let surface = app
                .add_surface(
                    DisplayMode::Fullscreen { chrome_rows: 0 },
                    SurfaceOptions::default(),
                    Some(first),
                )
                .expect("a surface");
            flood_first();
            app.replace_renderer(surface, second).expect("replaced");
            let (third, flood_third) = flooded();
            app.replace_renderer(surface, third).expect("replaced");
            flood_third();
            app.close().expect("closed");
            print!("<stopped>");
        })
        .expect("the session starts");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
    assert!(output.ends_with("<stopped>"), "{output:?}");
}

#[test]
fn a_resize_leaves_the_last_picture_of_a_removed_surface() {
    // Delay terminal replies so the resize arrives while the surface is being removed.
    let session = Harness::new(Profile::ghostty())
        .link(Link {
            bytes_per_second: 1 << 30,
            latency: Duration::from_millis(400),
        })
        .run(|| {
            let mut app = App::open(Options::default()).expect("the app opens");
            let surface = app
                .add_surface(
                    DisplayMode::Inline { cols: 80, rows: 3 },
                    SurfaceOptions::default(),
                    None,
                )
                .expect("a surface");
            let size = app.surface_size(surface).expect("its size");
            app.present(surface, solid(size, 1)).expect("presented");
            assert!(app.flush(TIMEOUT).expect("flushed"));
            app.present(surface, solid(size, 2)).expect("presented");
            ready();
            app.remove_surface(surface).expect("removed");
            app.close().expect("closed");
        })
        .expect("the session starts");
    assert!(session.wait_for(READY.as_bytes(), TIMEOUT));
    std::thread::sleep(Duration::from_millis(100));
    session.resize(60, 24).expect("resized");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
    let removing = &output[output.find(READY).expect("ready")..];
    assert!(
        removing.contains("\x1b[16t"),
        "the resize came in time: {output:?}"
    );
    assert!(removing.contains("\x1b_Ga=T"), "{output:?}");
    assert!(!removing.contains("\x1b_Ga=d"), "{output:?}");
}

#[test]
fn fullscreen_surfaces_follow_in_band_resizes() {
    let session = Harness::new(Profile::ghostty())
        .run(|| {
            let mut app = App::open(Options::default()).expect("the app opens");
            let input = Arc::new(Mutex::new(Vec::new()));
            let surface = app
                .add_surface(
                    DisplayMode::Fullscreen { chrome_rows: 1 },
                    SurfaceOptions::default().interactive(true),
                    Some(Box::new(Recorder {
                        input: Arc::clone(&input),
                    })),
                )
                .expect("a surface");
            ready();
            let mut resized = None;
            let exit = loop {
                match app.next(Some(Instant::now() + TIMEOUT)).expect("runs") {
                    Step::Exit(exit) => break exit,
                    Step::Event(Event::Resized(grid)) => resized = Some(grid),
                    Step::Timeout => break Exit::InputEnded,
                    _ => {}
                }
            };
            let size = app.surface_size(surface).expect("its size");
            app.close().expect("closed");
            println!();
            for line in input.lock().unwrap().iter() {
                println!("surface: {line}");
            }
            print!("<{exit:?}><grid {resized:?}><size {size}>");
        })
        .expect("the session starts");
    assert!(session.wait_for(READY.as_bytes(), TIMEOUT));
    // The terminal reports the new size in band, as the app asked on the alternate screen.
    session.resize(100, 30).expect("resized");
    assert!(session.wait_for(b"\x1b_Ga=d", TIMEOUT), "the old images go");
    session.send(b"\x1b[113;5u").expect("Ctrl+Q");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
    // 100 columns of 16 pixels, and 29 of the 30 rows, of 34.
    assert!(
        output.contains("surface: viewport 1600×986\n"),
        "{output:?}"
    );
    assert!(
        output.ends_with("<Quit><grid Some(GridSize { cols: 100, rows: 30 })><size 1600×986>"),
        "{output:?}"
    );
}

#[test]
fn in_iterm2_surfaces_are_sized_in_device_pixels() {
    // iTerm2 3.7 reports its 14×34 px cells as 7×17 pt in CSI 16 t.
    let session = Harness::new(Profile::iterm2())
        .run(|| {
            let mut app = App::open(Options::default()).expect("the app opens");
            let surface = app
                .add_surface(
                    DisplayMode::Fullscreen { chrome_rows: 1 },
                    SurfaceOptions::default(),
                    None,
                )
                .expect("a surface");
            let size = app.surface_size(surface).expect("its size");
            ready();
            let deadline = Instant::now() + TIMEOUT;
            while app.surface_size(surface) == Some(size) && Instant::now() < deadline {
                let _ = app.next(Some(Instant::now() + Duration::from_millis(20)));
            }
            let resized = app.surface_size(surface).expect("its size");
            let ratio = app.device_pixel_ratio();
            app.close().expect("closed");
            print!("<size {size}><resized {resized}><ratio {ratio}>");
        })
        .expect("the session starts");
    assert!(session.wait_for(READY.as_bytes(), TIMEOUT));
    session.resize(100, 30).expect("resized");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
    // 80×23 cells (1 chrome row) at 14×34 px, then 100×29 cells after resize.
    assert!(
        output.ends_with("<size 1120×782><resized 1400×986><ratio 2>"),
        "{output:?}"
    );
    // Resize reports already include pixel dimensions, so only the initial probe sends CSI 16 t.
    assert_eq!(output.matches("\x1b[16t").count(), 1, "{output:?}");
}

#[test]
fn applications_choose_the_color_scheme_of_content() {
    let session = Harness::new(Profile::ghostty())
        .run(|| {
            let size = PixelSize::new(100, 100);
            // Ghostty's profile has a dark background.
            let terminal = App::open(Options::default()).expect("the app opens");
            let followed = terminal.viewport(size).color_scheme;
            terminal.close().expect("closed");
            let options = Options::default().color_scheme(Some(ColorScheme::Light));
            let chosen = App::open(options).expect("the app opens");
            let light = chosen.viewport(size);
            chosen.close().expect("closed");
            print!(
                "<{followed:?} {:?} {}>",
                light.color_scheme, light.background
            );
        })
        .expect("the session starts");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
    // The background stays the terminal's, which content is drawn on.
    assert!(output.ends_with("<Dark Light #282c34>"), "{output:?}");
}

/// Expected cursor-position query sequence for `profile` (`DECXCPR` if supported, else `CPR`).
fn cursor_query(profile: &Profile) -> &'static str {
    if profile.extended_cursor_reports {
        "\x1b[?6n"
    } else {
        "\x1b[6n"
    }
}

/// Returns `true` if `output` queries the cursor position beyond the initial capability probe.
fn asks_where_the_cursor_is(output: &str) -> bool {
    output.matches("\x1b[?6n").count() > 1 || output.contains("\x1b[6n")
}

/// Returns a `tmux` 3.8 profile with passthrough enabled over Ghostty.
fn tmux() -> Profile {
    Profile::tmux().passing_through_to(Profile::ghostty())
}

/// Reference terminal model matching the harness's 80×24 grid of 16×34-pixel cells.
fn model() -> tgk_protocol::model::Model<Inflating> {
    let geometry = tgk_protocol::model::Geometry {
        cols: 80,
        rows: 24,
        cell_width: 16,
        cell_height: 34,
    };
    tgk_protocol::model::Model::with_media(geometry, Inflating)
}

fn model_of(output: &[u8]) -> tgk_protocol::model::Model<Inflating> {
    let mut model = model();
    model.feed(output);
    model
}

fn model_behind_tmux(output: &[u8]) -> tgk_protocol::model::Model<Inflating> {
    let mut model = model().behind_tmux();
    model.feed(output);
    model
}

fn remove(bytes: &[u8], marker: &[u8]) -> Vec<u8> {
    match find(bytes, marker) {
        Some(at) => [&bytes[..at], &bytes[at + marker.len()..]].concat(),
        None => bytes.to_vec(),
    }
}

/// Verifies every pixel in `canvas` equals opaque `rgb`, reporting the first mismatch if any.
fn all(canvas: &tgk_protocol::model::Canvas, rgb: [u8; 3]) -> Result<(), String> {
    let width = canvas.width() as usize;
    match canvas
        .pixels()
        .as_chunks::<4>()
        .0
        .iter()
        .position(|pixel| pixel[..3] != rgb || pixel[3] != 255)
    {
        None => Ok(()),
        Some(index) => Err(format!(
            "pixel ({}, {}) is {:?}",
            index % width,
            index / width,
            canvas.pixels()[index * 4..index * 4 + 4].to_vec()
        )),
    }
}

#[test]
fn inside_tmux_inline_surfaces_are_shown_through_placeholder_text() {
    let session = Harness::new(tmux())
        .run(|| {
            let options = Options::default()
                .transport(Some(Transport::Inline))
                .color_correction(ColorCorrection::Off);
            let mut app = App::open(options).expect("the app opens");
            let surface = app
                .add_surface(
                    DisplayMode::Inline { cols: 10, rows: 3 },
                    SurfaceOptions::still(),
                    None,
                )
                .expect("a surface");
            let size = app.surface_size(surface).expect("its size");
            app.present(surface, solid(size, 99)).expect("presented");
            assert!(app.flush(Duration::from_secs(5)).expect("flushed"));
            app.remove_surface(surface).expect("removed");
            app.close().expect("closed");
            print!("<size {size}>");
        })
        .expect("the session starts");
    let outcome = session.wait(TIMEOUT).expect("the child ends");
    let output = String::from_utf8_lossy(&outcome.output);
    assert!(outcome.status.success(), "{output}");
    assert!(output.ends_with("<size 160×102>"), "{output:?}");
    // No cursor report but the probe's: the text goes where the cursor is.
    assert!(!asks_where_the_cursor_is(&output), "{output:?}");
    // Graphics and their fences are wrapped for tmux, which the model checks too.
    let image = output
        .find("\x1bPtmux;\x1b\x1b_Ga=T,")
        .expect("a wrapped image");
    assert!(output[image..].contains(",U=1"), "a virtual placement");
    assert!(
        output[image..].contains("\x1bPtmux;\x1b\x1b[c\x1b\\"),
        "a wrapped fence"
    );
    assert!(output.contains('\u{10EEEE}'), "placeholder text");
    // The terminal outside tmux shows the picture where tmux draws the text: at the top, as
    // the scripted terminal's cursor started there.
    let model = model_behind_tmux(&outcome.output);
    assert_clean(&model, "the picture");
    let area = tgk_protocol::model::Area {
        col: 0,
        row: 0,
        cols: 10,
        rows: 3,
    };
    assert_eq!(
        all(&model.rasterize(area), [20, 40, 99]),
        Ok(()),
        "{:?}",
        model.violations()
    );
}

#[test]
fn in_cmux_fullscreen_surfaces_show_through_placeholder_text_beside_the_chromes_dialogs() {
    let options = SurfaceOptions::default().interactive(true);
    let session = asking_in(Profile::cmux(), Answers::Now("x"), options, Some(striped));
    assert!(session.wait_for(READY.as_bytes(), TIMEOUT));
    assert!(session.wait_for("Leave this page?".as_bytes(), TIMEOUT));
    // Enter answers the dialog; Escape closes the menu that follows; Ctrl+Q.
    session.send(b"\x1b[13u").expect("sent");
    assert!(session.wait_for("Banana".as_bytes(), TIMEOUT));
    session.send(b"\x1b[27u\x1b[113;5u").expect("sent");
    let outcome = session.wait(TIMEOUT).expect("the child ends");
    let output = String::from_utf8_lossy(&outcome.output);
    assert!(outcome.status.success(), "{output}");
    // cmux doesn't draw negative-z images below cell backgrounds, so fullscreen surfaces use
    // Unicode placeholders instead.
    for image in output.split("\x1b_Ga=T,").skip(1) {
        let keys = &image[..image.find(';').expect("keys")];
        assert!(keys.contains("U=1"), "expected virtual placement: {keys}");
    }
    // Slice the output up to the end of the synchronized update that last drew the dialog.
    let session = remove(&outcome.output, READY.as_bytes());
    let dialog = session
        .windows(b"Leave this page?".len())
        .rposition(|bytes| bytes == b"Leave this page?")
        .expect("the dialog");
    let drawn = dialog
        + find(&session[dialog..], b"\x1b[?2026l").expect("the update's end")
        + b"\x1b[?2026l".len();
    let model = model_of(&session[..drawn]);
    assert_clean(&model, "the picture");
    // Every cell shows its stripe color except the centered dialog rectangle, which is blank.
    let canvas = model.rasterize(tgk_protocol::model::Area {
        col: 0,
        row: 0,
        cols: 80,
        rows: 23,
    });
    let mut dialog_rows = 0;
    for row in 0..23_u32 {
        let blue = u8::try_from(row * 10).expect("a blue");
        let covered: Vec<u32> = (0..80)
            .filter(|&col| {
                // The middle of the cell.
                let pixel = canvas.pixel(col * 16 + 8, row * 34 + 17);
                if pixel[3] == 0 {
                    return true;
                }
                assert_eq!(pixel, [20, 40, blue, 255], "cell ({col}, {row})");
                false
            })
            .collect();
        if let (Some(&first), Some(&last)) = (covered.first(), covered.last()) {
            dialog_rows += 1;
            assert!(
                first > 0 && last < 79 && covered.len() == (last - first + 1) as usize,
                "row {row}: the picture is missing from {covered:?}"
            );
        }
    }
    assert!(dialog_rows > 0, "the dialog is over the picture");
}

#[test]
fn placeholder_text_shows_pictures_when_asked() {
    let session = Harness::new(Profile::ghostty())
        .run(|| {
            let options = Options::default()
                .placeholders(true)
                .transport(Some(Transport::Inline))
                .color_correction(ColorCorrection::Off);
            let mut app = App::open(options).expect("the app opens");
            let frame = solid(PixelSize::new(400, 100), 9);
            app.show_frame(frame.view(), Fit::Shrink, Some(GridSize::new(10, 5)))
                .expect("shown");
            app.close().expect("closed");
        })
        .expect("the session starts");
    let outcome = session.wait(TIMEOUT).expect("the child ends");
    let output = String::from_utf8_lossy(&outcome.output);
    assert!(outcome.status.success(), "{output}");
    // Not wrapped outside tmux; shrunk to ten cells of 16 pixels, and placed over the two rows
    // it covers.
    let start = output.find("\x1b_Ga=T").expect("an image");
    let command = &output[start..start + output[start..].find(';').expect("its data")];
    assert!(command.contains(",c=10,r=2,U=1"), "{command:?}");
    assert_eq!(inline_png(&output).size(), PixelSize::new(160, 40));
    assert!(!asks_where_the_cursor_is(&output), "{output:?}");
    let model = model_of(&outcome.output);
    // Fitted into 160×68 pixels, centered: rows 14 to 54 of the two cells' rows.
    let canvas = model.rasterize(tgk_protocol::model::Area {
        col: 0,
        row: 0,
        cols: 10,
        rows: 2,
    });
    let row = |y: usize| &canvas.pixels()[y * 160 * 4..(y + 1) * 160 * 4];
    assert!(
        row(34)
            .as_chunks::<4>()
            .0
            .iter()
            .all(|pixel| *pixel == [20, 40, 9, 255])
    );
    assert!(row(0).as_chunks::<4>().0.iter().all(|pixel| pixel[3] == 0));
}

#[test]
fn inside_tmux_closing_dialogs_and_menus_shows_the_picture_again() {
    let options = SurfaceOptions::default().interactive(true);
    let session = asking_in(
        tmux(),
        Answers::Now("x"),
        options,
        Some(|size| solid(size, 60)),
    );
    assert!(session.wait_for(READY.as_bytes(), TIMEOUT));
    assert!(session.wait_for("Leave this page?".as_bytes(), TIMEOUT));
    // tmux sends legacy keys: Enter answers the dialog; Down and Enter choose Banana.
    session.send(b"\r").expect("sent");
    assert!(session.wait_for("Banana".as_bytes(), TIMEOUT));
    session.send(b"\x1b[B\r").expect("sent");
    // The menu's cells, from column 2 of row 2, given back to the picture's placeholder text.
    assert!(session.wait_for(b"\x1b[3;3H\x1b[0m\x1b[38;2;", TIMEOUT));
    // Ctrl+Q.
    session.send(b"\x11").expect("sent");
    let outcome = session.wait(TIMEOUT).expect("the child ends");
    let output = String::from_utf8_lossy(&outcome.output);
    assert!(outcome.status.success(), "{output}");
    assert_eq!(
        commands(&output.replace("\r\n", "\n")),
        ["CloseDialog(Accept(\"\"))", "CloseMenu(Some(2))"],
        "{output:?}"
    );
    // Until the surface ends, the terminal outside tmux shows the picture over every cell of
    // the surface, those the dialog and the menu covered included. The child's own marker
    // goes to the terminal while tgk writes, anywhere in its output, even within a character.
    let session = remove(&outcome.output, READY.as_bytes());
    // The surface ends where its images are deleted: the picture changed size, and its
    // images their ids, along the way.
    let image = find(&session, b"\x1b\x1b_Ga=T,i=").expect("the picture");
    let ended = image + find(&session[image..], b"\x1b\x1b_Ga=d,d=I,i=").expect("the surface ends");
    let model = model_behind_tmux(&session[..ended]);
    assert_clean(&model, "the picture");
    let surface = tgk_protocol::model::Area {
        col: 0,
        row: 0,
        cols: 80,
        rows: 23,
    };
    assert_eq!(
        all(&model.rasterize(surface), [20, 40, 60]),
        Ok(()),
        "{:?}",
        model.violations()
    );
}

#[test]
fn pictures_shown_through_placeholder_text_stay_while_their_size_changes() {
    // Over SSH, dynamic resolution starts small and upgrades under the alternate image ID,
    // rewriting placeholders without ever blanking the surface.
    placeholder_text_stays(Profile::kitty().over_ssh(), true, |model| model, 2);
}

#[test]
fn in_cmux_over_ssh_fullscreen_surfaces_show_through_placeholder_text() {
    // Over SSH, cmux's environment variable isn't forwarded, and every frame is sent as a whole
    // image. Each frame replaces the previous one under a single image ID so the placeholder text
    // (which is as large as a small image) is written only once.
    let profile = Profile::cmux().over_ssh();
    let output = placeholder_text_stays(profile, false, TerminalModel::keeping_replaced_images, 1);
    assert_eq!(output.matches('\u{10eeee}').count(), 40 * 12);
}

type TerminalModel = tgk_protocol::model::Model<Inflating>;

/// Verifies that an animated fullscreen surface renders through placeholder text under `profile`
/// (whether explicitly `asked` for or chosen automatically), uses `ids` image IDs, and never
/// blanks in a model configured with `traits`. Returns the captured output.
fn placeholder_text_stays(
    profile: Profile,
    asked: bool,
    traits: fn(TerminalModel) -> TerminalModel,
    ids: usize,
) -> String {
    let session = Harness::new(profile)
        .size(40, 12)
        .run(move || {
            let options = Options::default()
                .placeholders(asked)
                .dynamic_resolution(tgk::DynamicResolution::On)
                .color_correction(ColorCorrection::Off);
            let mut app = App::open(options).expect("the app opens");
            let (renderer, control) = tgk::SyntheticRenderer::new(tgk::Workload::Motion);
            control.set_rate(Some(30.0));
            app.add_surface(
                DisplayMode::Fullscreen { chrome_rows: 0 },
                SurfaceOptions::default(),
                Some(Box::new(renderer)),
            )
            .expect("a surface");
            run_until(&mut app, Instant::now() + Duration::from_millis(1000));
            control.set_paused(true);
            assert!(app.flush(Duration::from_secs(5)).expect("flushed"));
            print!("<closing>");
            std::io::stdout().flush().expect("flushed");
            app.close().expect("closed");
        })
        .expect("the session starts");
    let (outcome, output) = finish(session);
    let tail = output.floor_char_boundary(output.len().saturating_sub(2000));
    assert!(outcome.status.success(), "{}", &output[tail..]);
    let stream = &outcome.output[..find(&outcome.output, b"<closing>").expect("the marker")];
    let mut used: Vec<&str> = output
        .split("\x1b_Ga=T,i=")
        .skip(1)
        .filter_map(|rest| rest.split(',').next())
        .collect();
    used.sort_unstable();
    used.dedup();
    assert_eq!(used.len(), ids, "{used:?}");
    let virtual_ones = output.matches(",U=1,").count();
    let placed = output.matches("\x1b_Ga=T,i=").count();
    assert!(virtual_ones >= placed, "{virtual_ones} of {placed}");
    // After every frame from the first, the terminal shows the picture: in its middle cell.
    let geometry = tgk_protocol::model::Geometry {
        cols: 40,
        rows: 12,
        cell_width: 16,
        cell_height: 34,
    };
    let middle = tgk_protocol::model::Area {
        col: 20,
        row: 6,
        cols: 1,
        rows: 1,
    };
    let mut model = traits(TerminalModel::with_media(geometry, Inflating));
    let first = find(stream, b"\x1b_Ga=T").expect("a picture");
    let mut fed = 0;
    let mut frames = 0;
    for at in checkpoints(stream).into_iter().filter(|&at| at > first) {
        model.feed(&stream[fed..at]);
        fed = at;
        frames += 1;
        let center = model.rasterize(middle).pixel(8, 17);
        assert_eq!(center[3], 255, "the picture after frame {frames}");
    }
    assert!(frames > 2, "{frames} frames");
    // No chunked upload replaced an image under its own ID unless the terminal keeps showing the
    // old image until the new one finishes.
    model.feed(&stream[fed..]);
    assert_clean(&model, "the picture");
    output
}

/// Delivery stats from running an animation over a slow link and letting it settle.
#[derive(Debug)]
struct OverSlowLink {
    /// Total frames sent during motion.
    moving: f64,
    /// Frames sent below full resolution during motion.
    scaled: f64,
    /// Frames whose terminal reply never arrived.
    lost: f64,
    /// Scale of the final frame after motion stops.
    last: f64,
}

/// Presents 45 frames at up to 30 fps on a fullscreen surface over a simulated 1 MB/s link with
/// 20 ms latency, then lets the surface settle and returns the recorded delivery stats.
///
/// Calls `draw(pixel_index, width, frame_number)` for each pixel.
fn over_a_slow_link(draw: fn(usize, usize, u32) -> u32) -> OverSlowLink {
    let link = tgk::term::harness::Link {
        bytes_per_second: 1_000_000,
        latency: Duration::from_millis(20),
    };
    let session = Harness::new(Profile::ghostty().over_ssh())
        .size(20, 8)
        .link(link)
        .run(move || {
            let options = Options::default().dynamic_resolution(tgk::DynamicResolution::On);
            let mut app = App::open(options).expect("the app opens");
            let surface = app
                .add_surface(
                    DisplayMode::Fullscreen { chrome_rows: 0 },
                    SurfaceOptions::default(),
                    None,
                )
                .expect("a surface");
            let size = app.surface_size(surface).expect("a surface");
            // Present a fixed number of frames rather than running for a fixed duration so slower
            // machines still produce enough frames.
            for number in 0..45 {
                let next = Instant::now() + Duration::from_millis(33);
                let mut frame = FrameBuffer::new(size, PixelFormat::Rgba8, AlphaMode::Straight);
                let pixels = frame.pixels_mut().as_chunks_mut::<4>().0.iter_mut();
                for (place, pixel) in pixels.enumerate() {
                    let color = draw(place, size.width as usize, number) | 0xff00_0000;
                    *pixel = color.to_le_bytes();
                }
                frame.damage_mut().set_rect(PixelRect::from_size(size));
                app.present(surface, FrameHandle::owned(frame))
                    .expect("presented");
                run_until(&mut app, next);
            }
            let stopped = Instant::now();
            run_until(&mut app, stopped + Duration::from_millis(1500));
            assert!(app.flush(Duration::from_secs(10)).expect("flushed"));
            let metrics = app.metrics(surface).expect("metrics");
            let records: Vec<_> = metrics.records().copied().collect();
            let moving: Vec<_> = records
                .iter()
                .filter(|record| record.sent_at < stopped)
                .collect();
            let scaled = moving.iter().filter(|record| record.scale < 1.0).count();
            let unanswered = records.iter().filter(|record| record.rtt.is_none()).count();
            let final_scale = records.last().expect("frames").scale;
            let summary = format!(
                "<moving {}><scaled {scaled}><lost {unanswered}><last {final_scale}>",
                moving.len(),
            );
            app.close().expect("closed");
            print!("{summary}");
        })
        .expect("the session starts");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
    let summary = &output[output.rfind("<moving").expect("a summary")..];
    let number = |label: &str| -> f64 {
        let start = summary.find(label).expect(label) + label.len();
        let value = summary[start..].split('>').next().expect("a value");
        value.parse().expect("a number")
    };
    OverSlowLink {
        moving: number("<moving "),
        scaled: number("<scaled "),
        lost: number("<lost "),
        last: number("<last "),
    }
}

/// Hashes `value` into a deterministic 24-bit RGB color.
fn random_color(value: usize) -> u32 {
    let mixed = (value as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    ((mixed ^ mixed >> 29).wrapping_mul(0xbf58_476d_1ce4_e5b9) >> 40) as u32
}

#[test]
fn over_a_slow_link_motion_scales_down_and_is_refined_when_it_stops() {
    // Every pixel changes each frame; at full resolution each frame takes over 100 ms to send.
    let run =
        over_a_slow_link(|place, _, number| random_color(place) ^ number.wrapping_mul(0x9e_3779));
    assert!(run.moving >= 10.0, "{run:?}");
    assert!(run.scaled >= run.moving / 2.0, "{run:?}");
    assert!(run.lost == 0.0, "{run:?}");
    assert!((run.last - 1.0).abs() < 1e-9, "{run:?}");
}

#[test]
fn over_a_slow_link_what_scrolls_stays_sharp() {
    // Scroll the same noise by 5 rows per frame so most pixels are already in the terminal.
    let run =
        over_a_slow_link(|place, width, number| random_color(place + width * 5 * number as usize));
    assert!(run.moving >= 10.0, "{run:?}");
    assert!(run.scaled <= 3.0, "{run:?}");
    assert!(run.lost == 0.0, "{run:?}");
    assert!((run.last - 1.0).abs() < 1e-9, "{run:?}");
}
