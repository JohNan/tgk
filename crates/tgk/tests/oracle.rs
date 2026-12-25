//! Differential oracle tests comparing `tgk-protocol`'s reference model against real Kitty.
//!
//! Each test captures the inline escape-sequence output of a `tgk` scenario (simulated as Kitty
//! over SSH so every image payload is self-contained in the stream) and replays it through both
//! the reference [`Model`] and a headless Kitty screen (`kitty_oracle.py`). At every frame
//! checkpoint, Kitty and the reference model must match on graphics replies, stored images, and
//! pixel-for-pixel composited output.
//!
//! Set `TGK_KITTY` to a `kitty` binary to enable these tests (or run `cargo xtask nightly
//! --oracle`); otherwise they print a skip message and pass.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use tgk::json::Json;
use tgk::term::harness::{Harness, Profile};
use tgk::{
    App, CellPos, CellRect, DisplayMode, Fit, FrameBuffer, FrameHandle, GridSize, Options,
    PixelFormat, PixelRect, PixelSize, SurfaceOptions, SyntheticRenderer, Workload,
};
use tgk_protocol::model::{Anchor, Area, Canvas, Drawing, Geometry, Model};

use self::common::{Inflating, assert_clean, checkpoints, run_until};

mod common;

/// Compact test grid so Kitty's base64 image dumps stay fast.
const COLS: u16 = 32;
const ROWS: u16 = 8;

/// Cell size matching `Profile::kitty()`.
const CELL_WIDTH: u32 = 18;
const CELL_HEIGHT: u32 = 36;

fn kitty() -> Option<PathBuf> {
    let kitty = std::env::var_os("TGK_KITTY").map(PathBuf::from);
    if kitty.is_none() {
        eprintln!("TGK_KITTY is not set; skipping Kitty oracle test");
    }
    kitty
}

/// Returns `true` if `kitty` is older than 0.50, the first version to answer feature queries.
fn is_old(kitty: &Path) -> bool {
    let check = "from kitty.constants import version; print(version < (0, 50))";
    let output = Command::new(kitty).args(["+runpy", check]).output();
    output.expect("kitty runs").stdout == b"True\n"
}

/// Runs `scenario` in a PTY simulating `profile` over SSH and returns the raw output byte stream.
fn stream_of(kitty: &Path, profile: Profile, scenario: fn()) -> Vec<u8> {
    let session = Harness::new(profile.over_ssh())
        .size(COLS, ROWS)
        .env("TGK_KITTY", kitty)
        .run(scenario)
        .expect("session starts");
    let outcome = session.wait(Duration::from_secs(30)).expect("child exits");
    assert!(
        outcome.status.success(),
        "{}",
        String::from_utf8_lossy(&outcome.output)
    );
    outcome.output
}

/// Replays `stream` in headless Kitty via `kitty_oracle.py` and returns one JSON snapshot per
/// checkpoint offset.
fn kitty_states(kitty: &Path, name: &str, stream: &[u8], checkpoints: &[usize]) -> Vec<Json> {
    let path = std::env::temp_dir().join(format!("tgk-oracle-{}-{name}", std::process::id()));
    std::fs::write(&path, stream).expect("the stream is saved");
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/kitty_oracle.py");
    let output = Command::new(kitty)
        .arg("+launch")
        .arg(script)
        .arg(&path)
        .args([COLS.to_string(), ROWS.to_string()])
        .args([CELL_WIDTH.to_string(), CELL_HEIGHT.to_string()])
        .args(checkpoints.iter().map(ToString::to_string))
        .output()
        .expect("kitty runs");
    std::fs::remove_file(&path).expect("the stream is removed");
    assert!(
        output.status.success(),
        "kitty failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let states: Vec<Json> = String::from_utf8(output.stdout)
        .expect("kitty writes UTF-8")
        .lines()
        .map(|line| Json::parse(line).expect("kitty writes JSON"))
        .collect();
    assert_eq!(
        states.len(),
        checkpoints.len(),
        "a state for each checkpoint"
    );
    states
}

/// An image stored in Kitty's graphics manager, converted to RGBA.
struct Held {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

/// Extracts Kitty graphics reply payloads (`G...`) from raw terminal output.
fn graphics_replies(bytes: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(bytes);
    text.split("\x1b_")
        .skip(1)
        .filter_map(|reply| reply.split("\x1b\\").next())
        .filter(|reply| reply.starts_with('G'))
        .map(str::to_owned)
        .collect()
}

/// Strips optional human-readable error text after `:` so only keys and error codes are compared.
fn code_of(reply: &str) -> &str {
    reply.split(':').next().unwrap_or(reply)
}

/// Snaps floating-point values within `1e-3` of an integer to absorb Kitty's f32 rounding.
fn snapped(value: f64) -> f64 {
    let whole = value.round();
    if (value - whole).abs() < 1e-3 {
        whole
    } else {
        value
    }
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "integer pixel coordinates within image bounds"
)]
fn pixel(value: f64) -> u32 {
    value as u32
}

/// Composites Kitty's reported draw layers onto a [`Canvas`] using the reference model's sampler
/// and blender so any pixel difference reflects a real protocol/layout disagreement.
fn draw_layers(
    layers: &[Json],
    images: &HashMap<u64, Held>,
    shown_by_text: impl Fn(u64) -> bool,
) -> Canvas {
    let mut canvas = Canvas::new(u32::from(COLS) * CELL_WIDTH, u32::from(ROWS) * CELL_HEIGHT);
    for layer in layers {
        let id = layer.get("image").and_then(Json::as_u64).expect("an image");
        let image = &images[&id];
        let raw = |key: &str| -> [f64; 4] {
            let values = layer.get(key).and_then(Json::as_array).expect(key);
            std::array::from_fn(|index| values[index].as_f64().expect("a number"))
        };
        let rect = |key: &str| raw(key).map(snapped);
        let (mut source, destination) = (rect("source"), rect("destination"));
        let whole = !shown_by_text(id) && source.iter().all(|value| value.fract() == 0.0);
        if !whole {
            source = raw("source");
        }
        let bounds = if whole {
            [
                pixel(source[0]),
                pixel(source[1]),
                pixel(source[2] - source[0]),
                pixel(source[3] - source[1]),
            ]
        } else {
            [0, 0, image.width, image.height]
        };
        canvas.draw(&Drawing {
            pixels: &image.rgba,
            width: image.width,
            bounds,
            source,
            destination,
        });
    }
    canvas
}

/// Summarizes pixel differences between two canvases, or returns `None` if identical.
fn difference(ours: &Canvas, theirs: &Canvas) -> Option<String> {
    let width = ours.width();
    let mut count = 0;
    let mut first = None;
    let (mut left, mut top, mut right, mut bottom) = (u32::MAX, u32::MAX, 0, 0);
    for (index, (a, b)) in ours
        .pixels()
        .as_chunks::<4>()
        .0
        .iter()
        .zip(theirs.pixels().as_chunks::<4>().0)
        .enumerate()
    {
        if a != b {
            count += 1;
            let index = u32::try_from(index).expect("a pixel of the canvas");
            let (x, y) = (index % width, index / width);
            first.get_or_insert((x, y, *a, *b));
            (left, top) = (left.min(x), top.min(y));
            (right, bottom) = (right.max(x + 1), bottom.max(y + 1));
        }
    }
    first.map(|(x, y, a, b)| {
        format!(
            "{count} pixels differ, within ({left}, {top})–({right}, {bottom}); the first, ({x}, \
             {y}), is {a:?} in the model and {b:?} in kitty"
        )
    })
}

/// Asserts that Kitty's graphics replies match the reference model's replies in key and status code.
fn compare_replies(replies: &[u8], state: &Json, at: &str) {
    let codes = |replies: Vec<String>| -> Vec<String> {
        replies
            .iter()
            .map(|reply| code_of(reply).to_owned())
            .collect()
    };
    let theirs: Vec<String> = state
        .get("replies")
        .and_then(Json::as_array)
        .expect("replies")
        .iter()
        .map(|reply| reply.as_str().expect("a reply").to_owned())
        .collect();
    assert_eq!(
        codes(graphics_replies(replies)),
        codes(theirs),
        "replies, {at}"
    );
}

/// Merges updated image data from Kitty's checkpoint snapshot into `images`.
fn update_images(images: &mut HashMap<u64, Held>, state: &Json) {
    let held = state
        .get("images")
        .and_then(Json::as_object)
        .expect("images");
    images.retain(|id, _| held.iter().any(|(key, _)| key == &id.to_string()));
    for (key, image) in held {
        let id: u64 = key.parse().expect("an image id");
        let Some(pixels) = image.get("pixels").and_then(Json::as_str) else {
            continue;
        };
        let mut data = Vec::new();
        tgk_protocol::base64::decode(pixels.as_bytes(), &mut data).expect("base64");
        let rgba = if image.get("channels").and_then(Json::as_u64) == Some(3) {
            data.as_chunks::<3>()
                .0
                .iter()
                .flat_map(|&[r, g, b]| [r, g, b, 255])
                .collect()
        } else {
            data
        };
        let size = |key: &str| {
            image
                .get(key)
                .and_then(Json::as_u64)
                .and_then(|value| u32::try_from(value).ok())
                .expect(key)
        };
        let (width, height) = (size("width"), size("height"));
        images.insert(
            id,
            Held {
                width,
                height,
                rgba,
            },
        );
    }
}

/// Asserts that Kitty and the reference model hold the exact same image IDs, dimensions, and pixels.
fn compare_images(model: &Model<Inflating>, images: &HashMap<u64, Held>, at: &str) {
    let mut ours: Vec<u64> = model
        .images()
        .iter()
        .filter_map(|image| image.id().map(u64::from))
        .collect();
    ours.sort_unstable();
    let mut theirs: Vec<u64> = images.keys().copied().collect();
    theirs.sort_unstable();
    assert_eq!(ours, theirs, "images held, {at}");
    for image in model.images() {
        let Some(id) = image.id() else {
            continue;
        };
        let held = &images[&u64::from(id)];
        assert_eq!(
            (image.width(), image.height()),
            (held.width, held.height),
            "the size of image {id}, {at}"
        );
        assert!(
            image.pixels() == held.rgba.as_slice(),
            "the pixels of image {id} differ, {at}"
        );
    }
}

/// Asserts that Kitty's rendered layers match the reference model's rasterized screen pixel for pixel.
fn compare_pictures(
    model: &Model<Inflating>,
    images: &HashMap<u64, Held>,
    layers: &[Json],
    at: &str,
) -> bool {
    let screen = Area {
        col: 0,
        row: 0,
        cols: COLS,
        rows: ROWS,
    };
    let shown_by_text = |id: u64| {
        u32::try_from(id)
            .ok()
            .and_then(|id| model.image(id))
            .is_some_and(|image| {
                image
                    .placements()
                    .iter()
                    .all(|placement| placement.anchor() == Anchor::Virtual)
            })
    };
    let expected = model.rasterize(screen);
    let actual = draw_layers(layers, images, shown_by_text);
    if let Some(difference) = difference(&expected, &actual) {
        let placements: Vec<String> = model
            .images()
            .iter()
            .map(|image| {
                format!(
                    "image {:?} {}×{}: {:?}",
                    image.id(),
                    image.width(),
                    image.height(),
                    image.placements()
                )
            })
            .collect();
        let layers: Vec<String> = layers.iter().map(Json::to_string).collect();
        panic!(
            "the pictures differ, {at}: {difference}\nthe model's: {placements:#?}\nkitty's \
             layers: {}",
            layers.join("\n")
        );
    }
    !layers.is_empty()
}

/// Runs `scenario` and verifies Kitty and the reference model agree at every frame checkpoint.
fn agree(name: &str, scenario: fn()) {
    let Some(kitty) = kitty() else {
        return;
    };
    let geometry = Geometry {
        cols: COLS,
        rows: ROWS,
        cell_width: CELL_WIDTH,
        cell_height: CELL_HEIGHT,
    };
    let mut profile = Profile::kitty();
    let mut model = Model::with_media(geometry, Inflating);
    if is_old(&kitty) {
        profile = Profile::kitty_0_45();
        model = model.like_old_kitty();
    }
    let stream = stream_of(&kitty, profile, scenario);
    let checkpoints = checkpoints(&stream);
    let states = kitty_states(&kitty, name, &stream, &checkpoints);
    let mut images: HashMap<u64, Held> = HashMap::new();
    let mut fed = 0;
    let mut drawn = 0;
    for (&offset, state) in checkpoints.iter().zip(&states) {
        model.feed(&stream[fed..offset]);
        fed = offset;
        let at = format!("{name}, after {offset} of {} bytes", stream.len());
        compare_replies(&model.take_replies(), state, &at);
        update_images(&mut images, state);
        compare_images(&model, &images, &at);
        let layers = state
            .get("layers")
            .and_then(Json::as_array)
            .expect("layers");
        drawn += usize::from(compare_pictures(&model, &images, layers, &at));
    }
    assert!(drawn > 0, "{name}: kitty drew nothing");
    assert_clean(&model, name);
}

/// Generates a high-frequency gradient frame so any sampling or offset mismatch is immediately visible.
fn gradient(size: PixelSize) -> FrameHandle {
    let mut buffer = FrameBuffer::new(size, PixelFormat::Bgra8, tgk::AlphaMode::Premultiplied);
    let width = size.width as usize;
    for (index, pixel) in buffer
        .pixels_mut()
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .enumerate()
    {
        let (x, y) = (index % width, index / width);
        let byte = |value: usize| u8::try_from(value % 256).expect("a byte");
        *pixel = [byte(x * 7 + y), byte(y * 5), byte(x * 3 + y * 2), 255];
    }
    buffer.damage_mut().set_rect(PixelRect::from_size(size));
    FrameHandle::owned(buffer)
}

fn run_for(app: &mut App, duration: Duration) {
    run_until(app, Instant::now() + duration);
}

fn synthetic(options: Options, mode: DisplayMode, workload: Workload, duration: Duration) {
    let mut app = App::open(options).expect("app opens");
    let (renderer, control) = SyntheticRenderer::new(workload);
    control.set_rate(Some(30.0));
    app.add_surface(mode, SurfaceOptions::default(), Some(Box::new(renderer)))
        .expect("surface added");
    run_for(&mut app, duration);
    app.close().expect("closed");
}

#[test]
fn pictures_at_their_size_and_shrunk_to_the_screen() {
    agree("pictures", || {
        let mut app = App::open(Options::default()).expect("app opens");
        app.show_frame(gradient(PixelSize::new(90, 50)).view(), Fit::Shrink, None)
            .expect("shown");
        // Wider than the screen, so `Fit::Shrink` scales it down to fit.
        app.show_frame(gradient(PixelSize::new(1000, 90)).view(), Fit::Shrink, None)
            .expect("shown");
        app.close().expect("closed");
    });
}

#[test]
fn full_motion_over_a_link_of_unknown_speed() {
    agree("motion", || {
        synthetic(
            Options::default(),
            DisplayMode::Fullscreen { chrome_rows: 1 },
            Workload::Motion,
            Duration::from_millis(700),
        );
    });
}

#[test]
fn moving_boxes_in_a_region() {
    agree("boxes", || {
        synthetic(
            Options::default(),
            DisplayMode::Region(CellRect::new(CellPos::new(2, 1), GridSize::new(20, 5))),
            Workload::Partial,
            Duration::from_millis(700),
        );
    });
}

#[test]
fn scrolling_text_through_placeholders_inline() {
    agree("inline-placeholders", || {
        synthetic(
            Options::default().placeholders(true),
            DisplayMode::Inline { cols: 24, rows: 5 },
            Workload::Text,
            Duration::from_millis(700),
        );
    });
}

#[test]
fn full_motion_through_placeholders_changing_size() {
    agree("fullscreen-placeholders", || {
        synthetic(
            Options::default().placeholders(true),
            DisplayMode::Fullscreen { chrome_rows: 1 },
            Workload::Motion,
            Duration::from_millis(700),
        );
    });
}
