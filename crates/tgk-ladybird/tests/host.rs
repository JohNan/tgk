//! Integration tests for [`LadybirdRenderer`] and [`ImageDecoder`].
//!
//! Includes fake shell-script hosts (always run) and real `tgk-ladybird-host` tests. Real-host
//! tests take their host only from `TGK_LADYBIRD_HOST` and skip when it is unset or empty; they
//! never use an installed `tg`, which may bundle a different Ladybird revision.

mod common;

use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use tgk_core::json::Json;
use tgk_core::{
    Activity, AlphaMode, ColorScheme, ConsoleLevel, PixelFormat, PixelSize, Renderer,
    RendererError, RendererEvent, Rgba8, Viewport,
};
use tgk_ladybird::protocol::{self, FromHost, Version};
use tgk_ladybird::{
    Capture, CaptureError, CaptureOptions, ImageDecoder, LadybirdError, LadybirdRenderer, Origin,
    Wait,
};

use self::common::{expect, options, page, real_host, scratch, sink};

fn messages_file(directory: &Path, name: &str, messages: &[FromHost]) -> PathBuf {
    let mut bytes = Vec::new();
    for message in messages {
        message.encode(&mut bytes).expect("sample message encodes");
    }
    let path = directory.join(name);
    std::fs::write(&path, bytes).expect("failed to write messages file");
    path
}

/// Creates a fake host script that writes `messages` to the control socket, then runs `then`.
///
/// Uses `cp` in a separate process to write the executable file so concurrent test threads
/// spawning children cannot inherit our writable fd and trigger Linux's `ETXTBSY` ("Text file
/// busy").
fn fake_host(directory: &Path, messages: &[FromHost], then: &str) -> PathBuf {
    let greeting = messages_file(directory, "greeting.bin", messages);
    let text = directory.join("host.txt");
    std::fs::write(
        &text,
        format!("#!/bin/sh\ncat '{}' >&0\n{then}\n", greeting.display()),
    )
    .expect("failed to write fake host script");
    let script = directory.join("host");
    let copied = std::process::Command::new("cp")
        .arg(&text)
        .arg(&script)
        .status()
        .expect("cp failed to run");
    assert!(copied.success(), "cp failed to copy fake host script");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
        .expect("failed to chmod fake host script");
    script
}

fn hello(major: u16) -> FromHost {
    FromHost::Hello(protocol::Hello {
        version: Version {
            major,
            minor: protocol::VERSION.minor,
        },
        host_version: "0.0.0".to_owned(),
        ladybird_revision: "fake".to_owned(),
    })
}

#[test]
fn hosts_of_another_protocol_version_are_refused() {
    let directory = scratch("version");
    let host = fake_host(
        &directory,
        &[hello(protocol::VERSION.major + 1)],
        "cat >/dev/null",
    );
    let decoder = ImageDecoder::new(&options(&host)).unwrap();
    let error = decoder.decode(vec![1, 2, 3]).unwrap_err();
    assert!(
        matches!(error, LadybirdError::Version { ref found, .. } if found.major == protocol::VERSION.major + 1),
        "{error}"
    );
    assert!(error.to_string().contains("update this app"), "{error}");
}

#[test]
fn hosts_of_an_older_minor_version_are_refused() {
    let directory = scratch("minor");
    let older = FromHost::Hello(protocol::Hello {
        version: Version {
            major: protocol::VERSION.major,
            minor: protocol::VERSION.minor - 1,
        },
        host_version: "0.0.0".to_owned(),
        ladybird_revision: "fake".to_owned(),
    });
    let host = fake_host(&directory, &[older], "cat >/dev/null");
    let decoder = ImageDecoder::new(&options(&host)).unwrap();
    let error = decoder.decode(vec![1]).unwrap_err();
    assert!(matches!(error, LadybirdError::Version { .. }), "{error}");
    assert!(error.to_string().contains("update tg"), "{error}");
    assert!(matches!(
        options(&host).check(),
        Err(LadybirdError::Version { .. })
    ));
}

#[test]
fn checked_hosts_say_what_they_are() {
    let directory = scratch("check");
    let host = fake_host(
        &directory,
        &[hello(protocol::VERSION.major)],
        "cat >/dev/null",
    );
    let info = options(&host).check().expect("the host says hello");
    assert_eq!(info.location.path, host);
    assert_eq!(info.location.origin, Origin::Named);
    assert_eq!(info.protocol, protocol::VERSION);
    assert_eq!(info.host_version, "0.0.0");
    assert_eq!(info.ladybird_revision, "fake");
    // A host that exits without sending Hello should report NotStarted.
    let silent = fake_host(&scratch("check-silent"), &[], "exit 3");
    let error = options(&silent).check().expect_err("no hello");
    assert!(
        matches!(error, LadybirdError::NotStarted { .. }),
        "{error:?}"
    );
    assert!(error.is_unavailable());

    let Some(real) = real_host() else {
        return;
    };
    let info = options(&real).check().expect("the real host says hello");
    assert_eq!(info.protocol, protocol::VERSION);
    assert_eq!(info.host_version, env!("CARGO_PKG_VERSION"));
    let pinned = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../hosts/ladybird/LADYBIRD_REVISION"
    ))
    .expect("the pinned revision");
    assert_eq!(info.ladybird_revision, pinned.trim());
}

#[test]
fn a_host_that_stops_reading_is_stopped_in_time() {
    let directory = scratch("stuck");
    let host = fake_host(
        &directory,
        &[hello(protocol::VERSION.major)],
        "exec sleep 30",
    );
    let mut renderer = LadybirdRenderer::new(&options(&host)).expect("the host starts");
    // Write enough data to fill the socket buffer so the writer thread blocks on the peer.
    renderer
        .page()
        .load_html(&"x".repeat(16 << 20))
        .expect("queued for view");
    let (sink, _events) = sink();
    renderer
        .start(Viewport::new(PixelSize::new(10, 10)), sink)
        .expect("starts");
    let (done, stopped) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = renderer.stop();
        let _ = done.send(());
    });
    assert!(
        stopped.recv_timeout(Duration::from_secs(10)).is_ok(),
        "stopping waited for the host to read"
    );
}

#[test]
fn pictures_that_cannot_be_painted_are_answered_with_none() {
    let directory = scratch("snapshot");
    // Wait for `Init`, then reply with one empty screenshot and one referencing an unknown ring.
    let answers = messages_file(
        &directory,
        "answers.bin",
        &[
            FromHost::from(protocol::ScreenshotTaken {
                request: 1,
                picture: None,
            }),
            protocol::ScreenshotTaken {
                request: 2,
                picture: Some(protocol::Picture {
                    generation: 99,
                    slot: 0,
                    size: protocol::Size {
                        width: 1,
                        height: 1,
                    },
                    stride: 4,
                    alpha: protocol::Alpha::Straight,
                    device_pixel_ratio: 1.0,
                }),
            }
            .into(),
        ],
    );
    let host = fake_host(
        &directory,
        &[hello(protocol::VERSION.major)],
        &format!("head -c 1 >/dev/null; cat '{}' >&0", answers.display()),
    );
    let mut renderer = LadybirdRenderer::new(&options(&host)).expect("the host starts");
    // Queued before `start()` creates the view.
    let first = renderer.page().snapshot().expect("asked");
    let (sink, events) = sink();
    renderer
        .start(Viewport::new(PixelSize::new(10, 10)), sink)
        .expect("starts");
    let second = renderer.page().snapshot().expect("asked");
    assert_eq!((first, second), (1, 2));
    let mut answered = Vec::new();
    expect(&events, Duration::from_secs(10), |event| {
        if let RendererEvent::Snapshot { request, picture } = event {
            answered.push((request, picture.is_some()));
        }
        (answered.len() == 2).then_some(())
    });
    assert_eq!(answered, [(1, false), (2, false)]);
    renderer.stop().expect("stops");
}

#[test]
fn captures_run_their_script_once_the_page_has_loaded() {
    let directory = scratch("capture-script");
    let received = directory.join("received.bin");
    let host = fake_host(
        &directory,
        &[hello(protocol::VERSION.major)],
        &format!("cat > '{}'", received.display()),
    );
    let mut renderer = LadybirdRenderer::new(&options(&host)).expect("the host starts");
    let viewport = Viewport::new(PixelSize::new(10, 10));
    let (sink, _events) = sink();
    renderer.start(viewport, sink).expect("starts");
    let now = Instant::now();
    // A page with an inline bridge may fire `tgk.rendered()` before `load`; a capture script
    // still runs after `load` and resets readiness.
    let options = CaptureOptions::new(Wait::Rendered).script(Some("window.marker = 1".to_owned()));
    let mut capture = Capture::new(options, viewport, now);
    for event in [RendererEvent::Rendered, RendererEvent::Ready] {
        assert!(
            capture
                .handle(event, &mut renderer, now)
                .expect("waits")
                .is_none()
        );
    }
    // Clamp delays exceeding JS's max timer duration (`i32::MAX` ms).
    let options = CaptureOptions::new(Wait::Delay(Duration::from_secs(10_000_000)));
    let mut capture = Capture::new(options, viewport, now);
    let ready = capture.handle(RendererEvent::Ready, &mut renderer, now);
    assert!(ready.expect("settles").is_none());
    renderer.stop().expect("stops");
    let received = std::fs::read(&received).expect("what the host was sent");
    let received = String::from_utf8_lossy(&received);
    assert!(
        received.contains("window.marker = 1"),
        "the script was not run"
    );
    assert!(received.contains(r#""delay":2147483647"#), "{received:?}");
}

#[test]
fn hosts_that_exit_or_misbehave_fail_cleanly() {
    let directory = scratch("exit");
    let host = fake_host(&directory, &[hello(protocol::VERSION.major)], "exit 0");
    let decoder = ImageDecoder::new(&options(&host)).unwrap();
    assert!(matches!(
        decoder.decode(vec![1]),
        Err(LadybirdError::Exited { .. })
    ));

    // Wait for `start()` before sending an unknown ring generation so the error arrives on the
    // event sink rather than directly from `start()`.
    let directory = scratch("unknown-ring");
    let ring = messages_file(
        &directory,
        "ring.bin",
        &[FromHost::RingMapped(protocol::RingMapped { generation: 7 })],
    );
    let host = fake_host(
        &directory,
        &[hello(protocol::VERSION.major)],
        &format!(
            "head -c 1 >/dev/null\ncat '{}' >&0\ncat >/dev/null",
            ring.display()
        ),
    );
    let mut renderer = LadybirdRenderer::new(&options(&host)).unwrap();
    let (sink, events) = sink();
    renderer
        .start(Viewport::new(PixelSize::new(8, 8)), sink)
        .unwrap();
    let error = expect(&events, Duration::from_secs(5), |event| match event {
        RendererEvent::Error(RendererError::Failed(error)) => Some(error.to_string()),
        _ => None,
    });
    assert!(error.contains("unknown ring generation 7"), "{error}");
    expect(&events, Duration::from_secs(5), |event| {
        matches!(event, RendererEvent::Closed).then_some(())
    });
    renderer.stop().unwrap();
    renderer.stop().unwrap();
}

#[test]
fn missing_hosts_are_reported() {
    let error =
        ImageDecoder::new(&options(Path::new("/nonexistent/tgk-ladybird-host"))).unwrap_err();
    assert_eq!(
        error.to_string(),
        "there is no Ladybird host at /nonexistent/tgk-ladybird-host"
    );
}

fn pixel(frame: &tgk_core::FrameHandle, x: u32, y: u32) -> [u8; 4] {
    frame
        .view()
        .span(y, x, 1)
        .try_into()
        .expect("BGRA pixel is 4 bytes")
}

#[test]
fn pages_render_and_resize() {
    let Some(host) = real_host() else {
        return;
    };
    let directory = scratch("pages");
    let url = page(
        &directory,
        "<!doctype html><title>tgk test</title>\
         <style>html{background:#123456} @media (prefers-color-scheme: light){html{background:#654321}}</style>",
    );
    let mut renderer = LadybirdRenderer::new(&options(&host).hide_scrollbars(true)).unwrap();
    // Navigate before `start()` to verify queued page calls run once the view exists.
    renderer.page().navigate(&url).unwrap();
    let (sink, events) = sink();
    let viewport = Viewport::new(PixelSize::new(160, 100))
        .with_colors(ColorScheme::Dark, Rgba8::BLACK)
        .with_device_pixel_ratio(2.0);
    renderer.start(viewport, sink).unwrap();
    let mut title = None;
    let mut ready = false;
    let frame = expect(&events, Duration::from_secs(20), |event| match event {
        RendererEvent::Title(text) => {
            title = Some(text);
            None
        }
        RendererEvent::Ready => {
            ready = true;
            None
        }
        RendererEvent::Frame(frame)
            if ready && pixel(&frame, 80, 50) == [0x56, 0x34, 0x12, 0xff] =>
        {
            Some(frame)
        }
        _ => None,
    });
    assert_eq!(title.as_deref(), Some("tgk test"));
    assert_eq!(frame.size(), PixelSize::new(160, 100));
    let view = frame.view();
    assert_eq!(
        (view.format(), view.alpha()),
        (PixelFormat::Bgra8, AlphaMode::Premultiplied)
    );
    assert!(!frame.damage().is_empty());
    drop(frame);
    assert!(renderer.hello().is_some());

    // Grow past the current ring's slot size and switch to light mode.
    renderer
        .set_viewport(
            Viewport::new(PixelSize::new(320, 240))
                .with_colors(ColorScheme::Light, Rgba8::WHITE)
                .with_device_pixel_ratio(2.0),
        )
        .unwrap();
    let frame = expect(&events, Duration::from_secs(20), |event| match event {
        RendererEvent::Frame(frame)
            if frame.size() == PixelSize::new(320, 240)
                && pixel(&frame, 300, 200) == [0x21, 0x43, 0x65, 0xff] =>
        {
            Some(frame)
        }
        _ => None,
    });
    drop(frame);
    renderer.request_full_frame().unwrap();
    let frame = expect(&events, Duration::from_secs(20), |event| match event {
        RendererEvent::Frame(frame) => Some(frame),
        _ => None,
    });
    assert_eq!(
        frame.damage().area(),
        320 * 240,
        "a full frame is wholly damaged"
    );
    drop(frame);
    renderer.stop().unwrap();
    expect(&events, Duration::from_secs(5), |event| {
        matches!(event, RendererEvent::Closed).then_some(())
    });
}

fn frames_within(events: &Receiver<RendererEvent>, time: Duration) -> usize {
    let deadline = Instant::now() + time;
    let mut frames = 0;
    while let Ok(event) = events.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        frames += usize::from(matches!(event, RendererEvent::Frame(_)));
    }
    frames
}

#[test]
fn hidden_pages_stop_drawing() {
    let Some(host) = real_host() else {
        return;
    };
    let directory = scratch("hidden");
    let url = page(
        &directory,
        "<!doctype html><style>@keyframes spin { to { transform: rotate(1turn) } } \
         div { width: 50px; height: 50px; background: red; animation: spin 1s linear infinite }\
         </style><div></div>",
    );
    let mut renderer = LadybirdRenderer::new(&options(&host)).expect("the host starts");
    renderer.page().navigate(&url).expect("navigates");
    let (sink, events) = sink();
    renderer
        .start(Viewport::new(PixelSize::new(100, 100)), sink)
        .expect("starts");
    // Wait for the first frame before measuring animation cadence.
    expect(&events, Duration::from_secs(20), |event| {
        matches!(event, RendererEvent::Frame(_)).then_some(())
    });
    let shown = frames_within(&events, Duration::from_millis(800));
    assert!(shown > 5, "{shown} frames of an animation");
    renderer.set_activity(Activity::Hidden).expect("hidden");
    // Drain any frames already in flight before hiding took effect.
    frames_within(&events, Duration::from_millis(200));
    let hidden = frames_within(&events, Duration::from_millis(500));
    assert!(hidden <= 1, "{hidden} frames while hidden");
    renderer.set_activity(Activity::Visible).expect("shown");
    let shown = frames_within(&events, Duration::from_millis(500));
    assert!(shown > 5, "{shown} frames once shown again");
}

/// Starts a background HTTP server on localhost that serves `html` after sleeping `delay`.
fn slow_page(html: &'static str, delay: Duration) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a port is free");
    let url = format!(
        "http://{}/",
        listener.local_addr().expect("the port is bound")
    );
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
            let response = if request.starts_with(b"GET / ") {
                std::thread::sleep(delay);
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\
                     Connection: close\r\n\r\n{html}",
                    html.len()
                )
            } else {
                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_owned()
            };
            let _ = stream.write_all(response.as_bytes());
        }
    });
    url
}

#[test]
fn views_show_nothing_until_the_page_asked_for_comes() {
    let Some(host) = real_host() else {
        return;
    };
    // Ladybird's initial blank document must never flash before the requested page commits.
    let page = "<!doctype html><title>slow</title><style>html{background:#123456}</style>";
    let viewport = Viewport::new(PixelSize::new(160, 100))
        .with_colors(ColorScheme::Dark, Rgba8::BLACK)
        .with_device_pixel_ratio(2.0);
    let mut renderer = LadybirdRenderer::new(&options(&host).hide_scrollbars(true)).unwrap();
    renderer
        .page()
        .navigate(&slow_page(page, Duration::from_millis(500)))
        .unwrap();
    let (events_sink, events) = sink();
    renderer.start(viewport, events_sink).unwrap();
    let first = expect(&events, Duration::from_secs(20), |event| match event {
        RendererEvent::Frame(frame) => Some(frame),
        _ => None,
    });
    assert_eq!(pixel(&first, 80, 50), [0x56, 0x34, 0x12, 0xff]);
    drop(first);
    renderer.stop().unwrap();

    // If hidden before navigation commits, the view must stay hidden until shown again.
    let mut renderer = LadybirdRenderer::new(&options(&host).hide_scrollbars(true)).unwrap();
    renderer
        .page()
        .navigate(&slow_page(page, Duration::from_millis(200)))
        .unwrap();
    renderer.set_activity(Activity::Hidden).unwrap();
    let (events_sink, events) = sink();
    renderer.start(viewport, events_sink).unwrap();
    expect(&events, Duration::from_secs(20), |event| {
        assert!(
            !matches!(event, RendererEvent::Frame(_)),
            "a hidden view drew"
        );
        matches!(event, RendererEvent::Ready).then_some(())
    });
    assert_eq!(frames_within(&events, Duration::from_millis(500)), 0);
    renderer.set_activity(Activity::Visible).unwrap();
    let shown = expect(&events, Duration::from_secs(20), |event| match event {
        RendererEvent::Frame(frame) => Some(frame),
        _ => None,
    });
    assert_eq!(pixel(&shown, 80, 50), [0x56, 0x34, 0x12, 0xff]);
}

#[test]
fn urls_ladybird_cannot_load_are_reported() {
    let Some(host) = real_host() else {
        return;
    };
    let mut renderer = LadybirdRenderer::new(&options(&host)).expect("the host starts");
    renderer
        .page()
        .navigate("http://exa mple.com/")
        .expect("navigates");
    let (sink, events) = sink();
    renderer
        .start(Viewport::new(PixelSize::new(100, 100)), sink)
        .expect("starts");
    let text = expect(&events, Duration::from_secs(10), |event| match event {
        RendererEvent::Console(entry) if entry.level == ConsoleLevel::Error => Some(entry.text),
        _ => None,
    });
    assert_eq!(text, "cannot load http://exa mple.com/: invalid URL");
}

#[test]
fn pages_talk_through_the_bridge() {
    let Some(host) = real_host() else {
        return;
    };
    let directory = scratch("bridge");
    // Long non-BMP message to exercise multi-part chunking across the console bridge.
    let long = "é😀".repeat(5000);
    let url = page(
        &directory,
        &format!(
            "<!doctype html><script>{}</script><script>\
             console.warn('careful');\
             tgk.onmessage = (value) => tgk.postMessage({{echo: value}});\
             tgk.postMessage({{long: {long:?}}});\
             addEventListener('load', () => tgk.rendered());\
             setTimeout(() => {{ throw new Error('late'); }}, 0);\
             </script>",
            tgk_ladybird::BRIDGE
        ),
    );
    let mut renderer = LadybirdRenderer::new(&options(&host)).unwrap();
    let page = renderer.page();
    page.navigate(&url).unwrap();
    let (sink, events) = sink();
    renderer
        .start(Viewport::new(PixelSize::new(64, 64)), sink)
        .unwrap();
    let mut seen = (false, false, false);
    expect(&events, Duration::from_secs(20), |event| {
        match event {
            RendererEvent::Message(message) => {
                assert_eq!(
                    message.get("long").and_then(Json::as_str),
                    Some(long.as_str())
                );
                seen.0 = true;
            }
            RendererEvent::Console(entry) if entry.level == ConsoleLevel::Warning => {
                assert_eq!(entry.text, "careful");
                seen.1 = true;
            }
            RendererEvent::Console(entry) if entry.text.contains("late") => {
                assert_eq!(entry.level, ConsoleLevel::Error);
                seen.2 = true;
            }
            _ => {}
        }
        (seen == (true, true, true)).then_some(())
    });
    expect(&events, Duration::from_secs(20), |event| {
        matches!(event, RendererEvent::Rendered).then_some(())
    });
    page.post_message(&Json::object([("n", Json::from(7_u8))]))
        .unwrap();
    let echo = expect(&events, Duration::from_secs(20), |event| match event {
        RendererEvent::Message(message) => message.get("echo").cloned(),
        _ => None,
    });
    assert_eq!(echo.get("n").and_then(Json::as_u64), Some(7));
    let request = page.evaluate("[innerWidth, 6 * 7]").unwrap();
    let failing = page.evaluate("missing.property").unwrap();
    let mut replies = Vec::new();
    expect(&events, Duration::from_secs(20), |event| {
        if let RendererEvent::Reply { request, result } = event {
            replies.push((request, result));
        }
        (replies.len() == 2).then_some(())
    });
    replies.sort_by_key(|(request, _)| *request);
    assert_eq!(replies[0].0, request);
    // 64 device pixels at a ratio of 1.
    assert_eq!(
        replies[0].1,
        Ok(Json::Array(vec![Json::Int(64), Json::Int(42)]))
    );
    assert_eq!(replies[1].0, failing);
    let error = replies[1].1.as_ref().unwrap_err();
    assert!(error.contains("missing"), "{error}");
}

/// Builds a minimal 1×1 GIF with one frame per `(r, g, b, delay_centisecs)` entry.
fn gif(colors: &[(u8, u8, u8, u8)], loops: Option<u16>) -> Vec<u8> {
    let mut gif = b"GIF89a\x01\x00\x01\x00".to_vec();
    // A global color table of four entries, two bits per index.
    gif.extend_from_slice(&[0x81, 0, 0]);
    for index in 0..4 {
        let (red, green, blue, _) = colors.get(index).copied().unwrap_or_default();
        gif.extend_from_slice(&[red, green, blue]);
    }
    if let Some(loops) = loops {
        gif.extend_from_slice(b"\x21\xff\x0bNETSCAPE2.0\x03\x01");
        gif.extend_from_slice(&loops.to_le_bytes());
        gif.push(0);
    }
    for (index, &(_, _, _, delay)) in colors.iter().enumerate() {
        gif.extend_from_slice(&[0x21, 0xf9, 0x04, 0x00, delay, 0x00, 0x00, 0x00]);
        gif.extend_from_slice(&[0x2c, 0, 0, 0, 0, 1, 0, 1, 0, 0]);
        // Clear (4), the index, end (5), three bits each from the lowest.
        let bits: u16 = 4 | (u16::try_from(index).expect("few frames") << 3) | (5 << 6);
        gif.extend_from_slice(&[0x02, 0x02]);
        gif.extend_from_slice(&bits.to_le_bytes());
        gif.push(0);
    }
    gif.push(0x3b);
    gif
}

#[test]
fn images_decode_with_their_frames() {
    let Some(host) = real_host() else {
        return;
    };
    let decoder = ImageDecoder::new(&options(&host)).unwrap();
    let image = decoder.decode(gif(&[(0, 0, 0, 0)], None)).unwrap();
    assert_eq!(image.size(), PixelSize::new(1, 1));
    assert!(!image.is_animated());
    assert_eq!(image.frames()[0].buffer.view().row(0), [0, 0, 0, 0xff]);

    let animation = decoder
        .decode(gif(&[(0xff, 0, 0, 10), (0, 0, 0xff, 20)], Some(2)))
        .unwrap();
    assert!(animation.is_animated());
    assert!(animation.loops().is_some());
    let frames: Vec<([u8; 4], Duration)> = animation
        .frames()
        .iter()
        .map(|frame| {
            (
                frame.buffer.view().row(0).try_into().unwrap(),
                frame.duration,
            )
        })
        .collect();
    assert_eq!(
        frames,
        [
            ([0, 0, 0xff, 0xff], Duration::from_millis(100)),
            ([0xff, 0, 0, 0xff], Duration::from_millis(200)),
        ]
    );
    let forever = decoder
        .decode(gif(&[(1, 2, 3, 5), (4, 5, 6, 5)], Some(0)))
        .unwrap();
    assert_eq!(forever.loops(), None);

    let error = decoder.decode(b"not an image".to_vec()).unwrap_err();
    assert!(matches!(error, LadybirdError::Decode { .. }), "{error}");
    // The decoder keeps working after a failure.
    assert!(decoder.decode(gif(&[(9, 9, 9, 0)], None)).is_ok());
}

fn capture(
    host: &Path,
    url: &str,
    viewport: Viewport,
    options: CaptureOptions,
) -> Result<tgk_core::FrameHandle, CaptureError> {
    let mut renderer =
        LadybirdRenderer::new(&self::options(host).hide_scrollbars(true)).expect("the host starts");
    renderer.page().navigate(url).expect("navigates");
    let (sink, events) = sink();
    renderer.start(viewport, sink).expect("starts");
    Capture::new(options, viewport, Instant::now()).run(&mut renderer, &events)
}

#[test]
fn pages_are_captured_when_ready() {
    let Some(host) = real_host() else {
        return;
    };
    let directory = scratch("capture");
    let viewport = Viewport::new(PixelSize::new(120, 80));
    // Green only once a script has run a moment after loading, and an element appears.
    let url = page(
        &directory,
        "<!doctype html><style>html{background:#f00}</style><script>\
         addEventListener('load', () => setTimeout(() => {\
         document.documentElement.style.background = '#0f0';\
         document.body.append(Object.assign(document.createElement('p'), {id: 'late'}));\
         }, 300));</script>",
    );
    let picture = capture(
        &host,
        &url,
        viewport,
        CaptureOptions::new(Wait::Selector("#late".to_owned())),
    )
    .expect("captured");
    assert_eq!(pixel(&picture, 60, 40), [0, 0xff, 0, 0xff]);
    let picture = capture(
        &host,
        &url,
        viewport,
        CaptureOptions::new(Wait::Delay(Duration::from_millis(600))),
    )
    .expect("captured");
    assert_eq!(pixel(&picture, 60, 40), [0, 0xff, 0, 0xff]);

    // A page that says when it is rendered.
    let url = page(
        &directory,
        &format!(
            "<!doctype html><script>{}</script><script>addEventListener('load', () => \
             setTimeout(() => {{ document.documentElement.style.background = '#00f'; \
             tgk.rendered(); }}, 200));</script>",
            tgk_ladybird::BRIDGE
        ),
    );
    let picture =
        capture(&host, &url, viewport, CaptureOptions::new(Wait::Rendered)).expect("captured");
    assert_eq!(pixel(&picture, 60, 40), [0xff, 0, 0, 0xff]);

    // Errors the page reported explain a timeout.
    let url = page(
        &directory,
        "<!doctype html><script>setTimeout(() => { throw new Error('broken'); }, 0);</script>",
    );
    let error = capture(
        &host,
        &url,
        viewport,
        CaptureOptions::new(Wait::Selector("#never".to_owned())).timeout(Duration::from_secs(2)),
    )
    .unwrap_err();
    assert!(matches!(error, CaptureError::Timeout { .. }), "{error}");
    assert!(error.to_string().contains("broken"), "{error}");
}

#[test]
fn pages_that_do_not_load_are_no_pictures() {
    let Some(host) = real_host() else {
        return;
    };
    // Bind and immediately drop a listener to get a guaranteed refused port.
    let closed = {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a port is free");
        format!(
            "http://{}/",
            listener.local_addr().expect("the port is bound")
        )
    };
    let viewport = Viewport::new(PixelSize::new(120, 80));
    // Ladybird's built-in error page should always fail capture with `NotLoaded`.
    for wait in [Wait::Load, Wait::Idle, Wait::Selector("#never".to_owned())] {
        let options = CaptureOptions::new(wait).timeout(Duration::from_secs(10));
        let error = capture(&host, &closed, viewport, options).unwrap_err();
        assert!(matches!(error, CaptureError::NotLoaded(_)), "{error}");
        assert!(error.to_string().contains("127.0.0.1"), "{error}");
    }
}

#[test]
fn pages_are_captured_as_they_are_when_they_say_they_are_ready() {
    let Some(host) = real_host() else {
        return;
    };
    let directory = scratch("capture-late");
    // Paint green, then flip to red, immediately emit `rendered`, and block the main thread so
    // live frames lag behind. Snapshot capture must still see red.
    let url = page(
        &directory,
        &format!(
            "<!doctype html><style>html{{background:#0f0}}</style><script>{}</script><script>\
             addEventListener('load', async () => {{\
             await tgk._settle();\
             await new Promise((resolve) => setTimeout(resolve, 200));\
             document.documentElement.style.background = '#f00';\
             console.debug('\\u0001tgk', 'rendered', '0', '');\
             const until = performance.now() + 300;\
             while (performance.now() < until) {{}}\
             }});</script>",
            tgk_ladybird::BRIDGE
        ),
    );
    let viewport = Viewport::new(PixelSize::new(120, 80));
    for _ in 0..3 {
        let picture =
            capture(&host, &url, viewport, CaptureOptions::new(Wait::Rendered)).expect("captured");
        assert_eq!(pixel(&picture, 60, 40), [0, 0, 0xff, 0xff], "red");
    }
}

#[test]
fn whole_pages_and_transparent_backgrounds_are_captured() {
    let Some(host) = real_host() else {
        return;
    };
    let directory = scratch("whole");
    // A page 300 CSS pixels tall, blue at its foot, at two device pixels per CSS pixel.
    let url = page(
        &directory,
        "<!doctype html><style>html,body{margin:0;background:#fff}\
         div{height:300px;background:linear-gradient(#fff 290px,#00f 290px)}</style><div></div>",
    );
    let viewport = Viewport::new(PixelSize::new(100, 100)).with_device_pixel_ratio(2.0);
    let picture = capture(
        &host,
        &url,
        viewport,
        CaptureOptions::new(Wait::Load).full_page(true),
    )
    .expect("captured");
    assert_eq!(picture.size(), PixelSize::new(100, 600));
    assert_eq!(pixel(&picture, 50, 595), [0xff, 0, 0, 0xff]);
    // Viewport-only capture keeps the initial 100×100 size.
    let picture =
        capture(&host, &url, viewport, CaptureOptions::new(Wait::Load)).expect("captured");
    assert_eq!(picture.size(), PixelSize::new(100, 100));
    assert_eq!(pixel(&picture, 50, 95), [0xff, 0xff, 0xff, 0xff]);
    // At 80,000 device pixels tall, this page exceeds what Ladybird paints in one snapshot.
    let url = page(
        &directory,
        "<!doctype html><style>html,body{margin:0;background:#0f0}\
         div{height:40000px}</style><div></div>",
    );
    let picture =
        capture(&host, &url, viewport, CaptureOptions::new(Wait::Load)).expect("captured");
    assert_eq!(picture.size(), PixelSize::new(100, 100));
    assert_eq!(pixel(&picture, 50, 50), [0, 0xff, 0, 0xff]);

    // Half-transparent red box on a transparent background.
    let url = page(
        &directory,
        "<!doctype html><style>html,body{margin:0;background:transparent}\
         div{position:absolute;left:10px;top:10px;width:20px;height:20px;\
         background:rgba(255,0,0,0.5)}</style><div></div>",
    );
    let viewport = Viewport::new(PixelSize::new(40, 40));
    let picture = capture(
        &host,
        &url,
        viewport,
        CaptureOptions::new(Wait::Load).transparent(true),
    )
    .expect("captured");
    let view = picture.view();
    assert_eq!(
        (view.format(), view.alpha()),
        (PixelFormat::Rgba8, AlphaMode::Straight)
    );
    assert_eq!(view.span(2, 2, 1), [0, 0, 0, 0]);
    let [red, green, blue, alpha] = view.span(20, 20, 1).try_into().expect("a pixel");
    assert!(red > 250 && green < 5 && blue < 5, "{red} {green} {blue}");
    assert!(alpha.abs_diff(128) <= 2, "{alpha}");
}

#[test]
fn pages_are_ready_only_once_the_document_asked_for_loads() {
    let Some(host) = real_host() else {
        return;
    };
    // A ~1 MiB HTML payload takes long enough that the initial blank document's load finish can
    // race with `load_html`; `Ready` must only fire for the requested document.
    let document = format!(
        "<!doctype html><title>asked for</title><!--{}-->",
        "x".repeat(1 << 20)
    );
    let threads: Vec<_> = (0..3)
        .map(|_| {
            let host = host.clone();
            let document = document.clone();
            std::thread::spawn(move || {
                let mut renderer = LadybirdRenderer::new(&options(&host)).unwrap();
                renderer.page().load_html(&document).unwrap();
                let (sink, events) = sink();
                renderer
                    .start(Viewport::new(PixelSize::new(64, 64)), sink)
                    .unwrap();
                // Its title comes as it loads.
                let mut started = false;
                let ready_after_its_load =
                    expect(&events, Duration::from_secs(20), |event| match event {
                        RendererEvent::Title(title) if title == "asked for" => {
                            started = true;
                            None
                        }
                        RendererEvent::Ready => Some(started),
                        _ => None,
                    });
                assert!(ready_after_its_load, "ready before its load");
            })
        })
        .collect();
    for thread in threads {
        thread.join().expect("the page was ready after its load");
    }
}

#[test]
fn pages_too_tall_to_paint_whole_are_captured_from_the_view() {
    let Some(host) = real_host() else {
        return;
    };
    let directory = scratch("tall");
    // 80 000 device pixels tall, more than Ladybird paints in one picture.
    let viewport = Viewport::new(PixelSize::new(100, 100)).with_device_pixel_ratio(2.0);
    let opaque = page(
        &directory,
        "<!doctype html><style>html,body{margin:0;background:#0f0}\
         div{height:40000px}</style><div></div>",
    );
    for transparent in [false, true] {
        let picture = capture(
            &host,
            &opaque,
            viewport,
            CaptureOptions::new(Wait::Load).transparent(transparent),
        )
        .unwrap_or_else(|error| panic!("transparent {transparent}: {error}"));
        assert_eq!(picture.size(), PixelSize::new(100, 100));
        let view = picture.view();
        let [first, green, third, alpha] = view.span(50, 50, 1).try_into().expect("a pixel");
        assert_eq!(
            (first, green, third, alpha),
            (0, 0xff, 0, 0xff),
            "{transparent}"
        );
    }
    // A half-transparent red box on nothing.
    let translucent = page(
        &directory,
        "<!doctype html><style>html,body{margin:0;background:transparent}\
         p{margin:0;width:20px;height:20px;background:rgba(255,0,0,0.5)}\
         div{height:40000px}</style><p></p><div></div>",
    );
    let picture = capture(
        &host,
        &translucent,
        viewport,
        CaptureOptions::new(Wait::Load).transparent(true),
    )
    .expect("captured");
    let view = picture.view();
    assert_eq!(view.span(80, 80, 1), [0, 0, 0, 0]);
    let [red, green, blue, alpha] = view.span(20, 20, 1).try_into().expect("a pixel");
    assert!(red > 250 && green < 5 && blue < 5, "{red} {green} {blue}");
    assert!(alpha.abs_diff(128) <= 2, "{alpha}");
}

#[test]
fn scrolled_pages_are_captured_as_the_view_shows_them() {
    let Some(host) = real_host() else {
        return;
    };
    let directory = scratch("scrolled");
    // Red, then green further down, with a blue bar fixed at the top of the view.
    let url = page(
        &directory,
        "<!doctype html><style>html,body{margin:0}\
         #top{height:1000px;background:#f00}#rest{height:2000px;background:#0f0}\
         #bar{position:fixed;top:0;left:0;right:0;height:10px;background:#00f}</style>\
         <div id=top></div><div id=rest></div><div id=bar></div>",
    );
    let viewport = Viewport::new(PixelSize::new(100, 100)).with_device_pixel_ratio(2.0);
    let picture = capture(
        &host,
        &url,
        viewport,
        CaptureOptions::new(Wait::Load).script(Some("scrollTo(0, 2000);".to_owned())),
    )
    .expect("captured");
    assert_eq!(pixel(&picture, 50, 5), [0xff, 0, 0, 0xff], "blue");
    assert_eq!(pixel(&picture, 50, 50), [0, 0xff, 0, 0xff], "green");
}

#[test]
fn text_utf8_cannot_hold_does_not_end_the_session() {
    let Some(host) = real_host() else {
        return;
    };
    let directory = scratch("surrogates");
    // A title and a page message with lone surrogates, which UTF-8 cannot hold.
    let url = page(
        &directory,
        &format!(
            "<!doctype html><script>{}</script><script>\
             document.title = 'a\\uD800b';\
             tgk.postMessage({{text: 'c\\uDC00d'}});\
             </script>",
            tgk_ladybird::BRIDGE
        ),
    );
    let mut renderer = LadybirdRenderer::new(&options(&host)).unwrap();
    let page = renderer.page();
    page.navigate(&url).unwrap();
    let (sink, events) = sink();
    renderer
        .start(Viewport::new(PixelSize::new(64, 64)), sink)
        .unwrap();
    let mut seen = (None, None);
    expect(&events, Duration::from_secs(20), |event| {
        match event {
            RendererEvent::Title(title) if title.starts_with('a') => seen.0 = Some(title),
            RendererEvent::Message(message) => {
                seen.1 = message
                    .get("text")
                    .and_then(Json::as_str)
                    .map(str::to_owned);
            }
            RendererEvent::Error(error) => panic!("{error}"),
            _ => {}
        }
        (seen.0.is_some() && seen.1.is_some()).then_some(())
    });
    assert_eq!(seen.0.as_deref(), Some("a\u{fffd}b"));
    assert_eq!(seen.1.as_deref(), Some("c\u{fffd}d"));
    // The session goes on.
    let request = page.evaluate("6 * 7").unwrap();
    let reply = expect(&events, Duration::from_secs(20), |event| match event {
        RendererEvent::Reply {
            request: answered,
            result,
        } if answered == request => Some(result),
        _ => None,
    });
    assert_eq!(reply, Ok(Json::Int(42)));
}

/// Builds a GIF of `frames` 1×1 frames on a `width`×`height` canvas, with invalid LZW data from
/// `broken` onward if specified.
fn sized_gif(width: u16, height: u16, frames: usize, broken: Option<usize>) -> Vec<u8> {
    let mut gif = b"GIF89a".to_vec();
    gif.extend_from_slice(&width.to_le_bytes());
    gif.extend_from_slice(&height.to_le_bytes());
    // Global color table with 2 entries.
    gif.extend_from_slice(&[0x80, 0, 0, 0, 0, 0, 0xff, 0xff, 0xff]);
    gif.extend_from_slice(b"\x21\xff\x0bNETSCAPE2.0\x03\x01\x00\x00\x00");
    for index in 0..frames {
        gif.extend_from_slice(&[0x21, 0xf9, 0x04, 0x00, 0x01, 0x00, 0x00, 0x00]);
        gif.extend_from_slice(&[0x2c, 0, 0, 0, 0, 1, 0, 1, 0, 0]);
        if broken.is_some_and(|broken| index >= broken) {
            // Minimum LZW code size of 15 exceeds the GIF spec maximum.
            gif.extend_from_slice(&[0x0f, 0x01, 0xff, 0x00]);
        } else {
            // Clear (4), index 1, end (5), 3 bits each with min code size 2.
            let bits: u16 = 4 | (1 << 3) | (5 << 6);
            gif.extend_from_slice(&[0x02, 0x02]);
            gif.extend_from_slice(&bits.to_le_bytes());
            gif.push(0);
        }
    }
    gif.push(0x3b);
    gif
}

#[test]
fn animations_show_the_frames_that_decode() {
    let Some(host) = real_host() else {
        return;
    };
    let decoder = ImageDecoder::new(&options(&host)).unwrap();
    // Four frames with the last two corrupt: return the two valid frames immediately.
    let started = Instant::now();
    let image = decoder.decode(sized_gif(1, 1, 4, Some(2))).unwrap();
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(image.frames().len(), 2);
}

#[test]
fn animations_too_large_to_show_are_refused_before_they_decode() {
    let Some(host) = real_host() else {
        return;
    };
    let decoder = ImageDecoder::new(&options(&host)).unwrap();
    // 40 frames × 2048×2048 BGRA = 640 MiB, exceeding the 512 MiB limit.
    let error = decoder.decode(sized_gif(2048, 2048, 40, None)).unwrap_err();
    assert!(error.to_string().contains("size limit"), "{error}");
    assert!(decoder.decode(sized_gif(1, 1, 2, None)).is_ok());
}

#[test]
fn a_page_that_sends_without_end_while_tgk_does_not_read_loses_what_it_sends() {
    let Some(host) = real_host() else {
        return;
    };
    let directory = scratch("flood");
    // Floods 400 × 20 kB messages (~8 MB) in batches of 10, updating title along the way.
    let url = page(
        &directory,
        &format!(
            "<!doctype html><script>{}</script><script>\
             tgk.onmessage = () => {{\
               const text = 'x'.repeat(20000);\
               let sent = 0;\
               const batch = () => {{\
                 for (let i = 0; i < 10; ++i) tgk.postMessage({{n: sent++, text}});\
                 document.title = sent < 400 ? 'sent ' + sent : 'last';\
                 if (sent < 400) setTimeout(batch, 0);\
               }};\
               batch();\
             }};\
             addEventListener('load', () => tgk.postMessage('ready'));\
             </script>",
            tgk_ladybird::BRIDGE
        ),
    );
    let mut renderer = LadybirdRenderer::new(&options(&host)).unwrap();
    let page = renderer.page();
    page.navigate(&url).unwrap();
    // Small channel left unread while the page floods so the host channel hits backpressure.
    // An `evaluate` call sent during backpressure must still get its reply.
    let (sink, events) = tgk_core::EventSink::channel(4);
    renderer
        .start(Viewport::new(PixelSize::new(64, 64)), sink)
        .unwrap();
    expect_ready(&events);
    page.post_message(&Json::Null).unwrap();
    std::thread::sleep(Duration::from_secs(2));
    let asked = page.evaluate("6 * 7").unwrap();
    std::thread::sleep(Duration::from_secs(2));
    let mut dropped = false;
    let mut title = String::new();
    let mut received = Vec::new();
    let mut answer = None;
    expect(&events, Duration::from_secs(30), |event| {
        match event {
            RendererEvent::Reply { request, result } if request == asked => answer = Some(result),
            RendererEvent::Console(entry) if entry.text.starts_with("tgk fell behind") => {
                dropped = true;
            }
            RendererEvent::Console(entry) if entry.level != ConsoleLevel::Debug => {
                panic!("{}", entry.text);
            }
            RendererEvent::Title(text) => title = text,
            RendererEvent::Message(message) => {
                let text = message.get("text").and_then(Json::as_str).unwrap();
                assert_eq!(text.len(), 20_000);
                received.push(message.get("n").and_then(Json::as_u64).unwrap());
            }
            RendererEvent::Error(error) => panic!("{error}"),
            _ => {}
        }
        (dropped && title == "last" && answer.is_some()).then_some(())
    });
    assert_eq!(answer, Some(Ok(Json::Int(42))));
    // Messages were dropped under backpressure, delivered ones stayed intact and in order, and
    // the latest title was coalesced and preserved.
    assert!(
        !received.is_empty() && received.len() < 400,
        "{}",
        received.len()
    );
    assert!(received.is_sorted_by(|a, b| a < b));
    let request = page.evaluate("document.title").unwrap();
    let reply = expect(&events, Duration::from_secs(20), |event| match event {
        RendererEvent::Reply {
            request: answered,
            result,
        } if answered == request => Some(result),
        _ => None,
    });
    assert_eq!(reply, Ok(Json::from("last")));
}

#[test]
fn only_evaluations_are_owed_their_replies_while_tgk_does_not_read() {
    let Some(host) = real_host() else {
        return;
    };
    let directory = scratch("owed");
    // Floods 300 × 20 kB messages and injects an unsolicited fake `reply` message.
    let url = page(
        &directory,
        &format!(
            "<!doctype html><script>{}</script><script>\
             tgk.onmessage = (message) => {{\
               if (message !== 'go') return;\
               const text = 'x'.repeat(20000);\
               for (let n = 0; n < 300; ++n) tgk.postMessage({{n, text}});\
               console.debug('\\x01tgk', 'reply', '0', JSON.stringify({{request: 424242, value: 1}}));\
               document.title = 'last';\
             }};\
             addEventListener('load', () => tgk.postMessage('ready'));\
             </script>",
            tgk_ladybird::BRIDGE
        ),
    );
    let mut renderer = LadybirdRenderer::new(&options(&host)).unwrap();
    let page = renderer.page();
    page.navigate(&url).unwrap();
    let (sink, events) = tgk_core::EventSink::channel(4);
    renderer
        .start(Viewport::new(PixelSize::new(64, 64)), sink)
        .unwrap();
    expect_ready(&events);
    // `post_message` uses `RunScript`, which must not increment the owed-replies counter.
    for _ in 0..10 {
        page.post_message(&Json::from("hello")).unwrap();
    }
    page.post_message(&Json::from("go")).unwrap();
    std::thread::sleep(Duration::from_secs(2));
    let mut made_up = false;
    let mut dropped = false;
    let mut title = String::new();
    expect(&events, Duration::from_secs(30), |event| {
        match event {
            RendererEvent::Reply {
                request: 424_242, ..
            } => made_up = true,
            RendererEvent::Console(entry) if entry.text.starts_with("tgk fell behind") => {
                dropped = true;
            }
            RendererEvent::Title(text) => title = text,
            RendererEvent::Error(error) => panic!("{error}"),
            _ => {}
        }
        (dropped && title == "last").then_some(())
    });
    assert!(!made_up, "unsolicited reply bypassed backpressure");
}

/// Waits for the page's `"ready"` message so Ladybird's console forwarding is active.
fn expect_ready(events: &Receiver<RendererEvent>) {
    expect(events, Duration::from_secs(20), |event| match event {
        RendererEvent::Message(message) => (message.as_str() == Some("ready")).then_some(()),
        RendererEvent::Error(error) => panic!("{error}"),
        _ => None,
    });
}

#[test]
fn pages_that_log_much_keep_running() {
    let Some(host) = real_host() else {
        return;
    };
    let directory = scratch("logging");
    // Logs 4 MB of console output (which Ladybird also echoes) to ensure no stdout pipe deadlock.
    let url = page(
        &directory,
        &format!(
            "<!doctype html><script>{}</script><script>\
             tgk.onmessage = () => {{\
               const line = 'y'.repeat(1000);\
               for (let i = 0; i < 4000; ++i) console.log(line);\
               document.title = 'done';\
             }};\
             addEventListener('load', () => tgk.postMessage('ready'));\
             </script>",
            tgk_ladybird::BRIDGE
        ),
    );
    let mut renderer = LadybirdRenderer::new(&options(&host)).unwrap();
    let page = renderer.page();
    page.navigate(&url).unwrap();
    let (sink, events) = sink();
    renderer
        .start(Viewport::new(PixelSize::new(64, 64)), sink)
        .unwrap();
    expect_ready(&events);
    page.post_message(&Json::Null).unwrap();
    // Every line should either arrive or be accounted for in the dropped-console warning.
    let (mut done, mut logged, mut dropped) = (false, 0, 0);
    expect(&events, Duration::from_secs(30), |event| {
        match event {
            RendererEvent::Console(entry) if entry.text.starts_with("tgk fell behind") => {
                let count = entry
                    .text
                    .split_whitespace()
                    .find_map(|word| word.parse().ok());
                dropped += count.unwrap_or(0);
            }
            RendererEvent::Console(entry) => logged += usize::from(entry.text.len() == 1000),
            RendererEvent::Title(title) => done |= title == "done",
            RendererEvent::Error(error) => panic!("{error}"),
            _ => {}
        }
        (done && logged + dropped == 4000).then_some(())
    });
}
