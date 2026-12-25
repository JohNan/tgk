//! Presenter unit tests verified against the reference terminal model.

use std::time::{Duration, Instant};

use tgk_core::{AlphaMode, CellPos, CellSize, FrameBuffer, FrameHandle, GridSize, PixelFormat};
use tgk_protocol::model::{
    Area, DecodedImage, Geometry as ModelGeometry, InMemory, Media, MediaError, Model,
};
use tgk_protocol::parser::Parser;
use tgk_protocol::reply::Reply;

use super::*;
use crate::test_rng::Rng;
use crate::transport::memory::MemoryStore;

/// In-memory shared memory, files, zlib, and PNG decoding, simulating a local terminal.
#[derive(Debug, Default)]
pub(crate) struct TestMedia(pub(crate) InMemory);

impl Media for TestMedia {
    fn take_shared_memory(&mut self, name: &[u8]) -> Result<Vec<u8>, MediaError> {
        self.0.take_shared_memory(name)
    }

    fn read_file(&mut self, path: &[u8]) -> Result<Vec<u8>, MediaError> {
        self.0.read_file(path)
    }

    fn take_file(&mut self, path: &[u8]) -> Result<Vec<u8>, MediaError> {
        self.0.take_file(path)
    }

    fn inflate(&mut self, data: &[u8], limit: usize) -> Result<Vec<u8>, MediaError> {
        miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(data, limit)
            .map_err(|_| MediaError::Corrupt)
    }

    fn decode_png(&mut self, data: &[u8]) -> Result<DecodedImage, MediaError> {
        let picture = crate::png::decode(data).map_err(|_| MediaError::Corrupt)?;
        Ok(DecodedImage {
            width: picture.size().width,
            height: picture.size().height,
            rgba: picture.pixels().to_vec(),
        })
    }
}

/// A presenter wired to the model as an application would wire it to a terminal.
pub(crate) struct Rig {
    pub(crate) model: Model<TestMedia>,
    pub(crate) store: MemoryStore,
    pub(crate) presenter: Presenter,
    parser: Parser,
    /// The last batch written.
    pub(crate) batch: Vec<u8>,
    pub(crate) now: Instant,
    /// Error replies for the surface's images.
    pub(crate) errors: Vec<String>,
}

/// 8×16-pixel cells, as in a small terminal.
pub(crate) const CELL: CellSize = CellSize::new(8, 16);

/// Default test surface: 20×6 cells at column 2, row 1 (160×96 pixels).
pub(crate) const SURFACE: Geometry = Geometry {
    origin: CellPos::new(2, 1),
    cells: GridSize::new(20, 6),
    cell: CELL,
};

impl Rig {
    /// A surface of 20×6 cells at column 2, row 1 of a 40×12 terminal, with 4×2-cell tiles.
    pub(crate) fn new(transport: Transport) -> Self {
        Self::with(
            transport,
            SURFACE,
            Config {
                transport,
                tile_size: 32,
                ..Config::default()
            },
        )
    }

    pub(crate) fn with(transport: Transport, geometry: Geometry, config: Config) -> Self {
        let store = MemoryStore::default();
        let stager = Stager::new(transport, Box::new(store.clone()));
        let presenter = Presenter::new(
            geometry,
            Config {
                transport,
                ..config
            },
            stager,
            &mut IdAllocator::starting_at(0x0700_0000),
        );
        // A 40×12 terminal, or one large enough for the surface and a cell around it.
        let model = Model::with_media(
            ModelGeometry {
                cols: (geometry.origin.col + geometry.cells.cols + 1).max(40),
                rows: (geometry.origin.row + geometry.cells.rows + 1).max(12),
                cell_width: geometry.cell.width_px,
                cell_height: geometry.cell.height_px,
            },
            TestMedia::default(),
        );
        let model = if config.old_kitty {
            model.like_old_kitty()
        } else {
            model
        };
        Self {
            model,
            store,
            presenter,
            parser: Parser::new(),
            batch: Vec::new(),
            now: Instant::now(),
            errors: Vec::new(),
        }
    }

    /// A frame of the surface's size, premultiplied BGRA from `paint(x, y)`, damaged entirely.
    pub(crate) fn frame(&self, paint: impl Fn(u32, u32) -> [u8; 4]) -> FrameBuffer {
        let size = self.presenter.geometry().size();
        let mut frame = FrameBuffer::new(size, PixelFormat::Bgra8, AlphaMode::Premultiplied);
        for y in 0..size.height {
            for (x, pixel) in frame
                .row_mut(y)
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .enumerate()
            {
                pixel.copy_from_slice(&paint(u32::try_from(x).unwrap(), y));
            }
        }
        frame.damage_mut().set_rect(PixelRect::from_size(size));
        frame
    }

    /// Submits `frame`, presents, and lets the model execute the batch and answer the fence.
    pub(crate) fn show(&mut self, frame: FrameBuffer) -> Option<Sent> {
        self.presenter.submit(FrameHandle::owned(frame));
        self.present()
    }

    /// Presents what is due 16 ms on, and lets the model execute the batch and answer the
    /// fence.
    pub(crate) fn present(&mut self) -> Option<Sent> {
        self.present_at(self.now + Duration::from_millis(16))
    }

    /// Presents what is due at `now`, and lets the model execute the batch and answer the
    /// fence.
    pub(crate) fn present_at(&mut self, now: Instant) -> Option<Sent> {
        self.present_slowly(now, Duration::ZERO)
    }

    /// Simulates 10 seconds of prior encoding so the pause clock starts behind real time.
    fn has_been_busy(&mut self) {
        let busy = Duration::from_secs(10);
        self.now += busy;
        self.presenter.on_busy(busy);
    }

    /// Like [`Rig::present_at`], simulating frame encoding that takes `encoding`.
    fn present_slowly(&mut self, now: Instant, encoding: Duration) -> Option<Sent> {
        self.now = now;
        self.batch.clear();
        let sent = self.presenter.present(&mut self.batch, self.now).unwrap();
        self.now += encoding;
        if let Some(sent) = &sent {
            tgk_protocol::sequence::query_device_attributes(&mut self.batch);
            self.presenter.on_submitted(sent.seq, self.now);
            // The model reads the batch at once: written as soon as it is sent.
            self.presenter.on_written(sent.seq, self.now);
        }
        self.presenter.on_busy(encoding);
        self.deliver(sent.map(|sent| sent.seq));
        sent
    }

    /// Hands the staged objects to the model, feeds it the batch, and reports its answers.
    pub(crate) fn deliver(&mut self, fence: Option<u64>) {
        {
            let mut objects = self.store.objects.lock().unwrap();
            for (name, data) in objects.shared_memory.drain() {
                self.model.media_mut().0.create_shared_memory(name, data);
            }
            for (path, data) in objects.files.drain() {
                use std::os::unix::ffi::OsStrExt;
                self.model
                    .media_mut()
                    .0
                    .create_file(path.as_os_str().as_bytes(), data);
            }
        }
        if self.presenter.transport() == Transport::Inline {
            // Never use `q=1` (errors only) over a link: in Herdr, it stalls fence replies.
            let text = String::from_utf8_lossy(&self.batch);
            let asks = |keys: &str| keys.split(',').any(|key| key == "q=1");
            let controls = text.split("\x1b_G").skip(1);
            let mut controls = controls.filter_map(|command| command.split(';').next());
            assert!(!controls.any(asks), "{text}");
        }
        self.model.feed(&self.batch);
        let replies = self.model.take_replies();
        let mut fences = 0;
        let mut errors = Vec::new();
        self.parser
            .advance(&replies, |token| match Reply::parse(&token) {
                Some(Reply::DeviceAttributes(_)) => fences += 1,
                Some(Reply::Graphics(reply)) if reply.is_ok() => {}
                Some(Reply::Graphics(reply)) => errors.push(reply),
                other => panic!("unexpected reply {other:?}"),
            });
        for reply in errors {
            self.errors.push(format!("{reply:?}"));
            self.presenter.on_error(&reply);
        }
        // Over a link, a frame can open with a leading DA1 query before its trailing fence.
        let opening = usize::from(self.batch.starts_with(b"\x1b[c"));
        assert_eq!(
            fences,
            opening + usize::from(fence.is_some()),
            "one fence per frame"
        );
        if let Some(seq) = fence {
            if opening > 0 {
                self.presenter.on_reached(seq, self.now);
            }
            self.presenter.on_fence(seq, self.now);
        }
        assert_eq!(
            self.model.media().0.shared_memory_count(),
            0,
            "the terminal read every object"
        );
    }

    /// The surface's area on the model's screen.
    pub(crate) fn area(&self) -> Area {
        let geometry = self.presenter.geometry();
        Area {
            col: geometry.origin.col,
            row: geometry.origin.row,
            cols: geometry.cells.cols,
            rows: geometry.cells.rows,
        }
    }

    /// Advances time and presents pending work (such as color refinement) until the surface is
    /// idle.
    pub(crate) fn settle(&mut self) {
        for _ in 0..1000 {
            if !self.presenter.has_work() {
                return;
            }
            self.present_at(self.now + REFINE_AFTER);
        }
        panic!("presenter never became idle after 1000 refinement steps");
    }

    /// Shows `frame` via [`Rig::show`], waits for the surface to settle, and asserts that the
    /// model matches it exactly via [`Rig::assert_shows`]. Preserves `self.batch` from the initial
    /// frame.
    #[track_caller]
    pub(crate) fn show_exactly(&mut self, frame: FrameBuffer) -> Option<Sent> {
        let (expected, size) = (straight(&frame), frame.size());
        let sent = self.show(frame);
        let batch = std::mem::take(&mut self.batch);
        self.settle();
        self.batch = batch;
        self.assert_shows_pixels(&expected, size);
        sent
    }

    /// Asserts that the model shows `frame` exactly, and that nothing broke a rule.
    #[track_caller]
    pub(crate) fn assert_shows(&self, frame: &FrameBuffer) {
        self.assert_shows_pixels(&straight(frame), frame.size());
    }

    /// Asserts that the model shows `expected`, straight RGBA of `size`, exactly, and that
    /// nothing broke a rule.
    #[track_caller]
    pub(crate) fn assert_shows_pixels(&self, expected: &[u8], size: PixelSize) {
        assert!(
            self.model.violations().is_empty(),
            "{:#?}",
            self.model.violations()
        );
        assert!(self.errors.is_empty(), "{:?}", self.errors);
        let canvas = self.model.rasterize(self.area());
        assert_eq!((canvas.width(), canvas.height()), (size.width, size.height));
        if canvas.pixels() != expected {
            let first = canvas
                .pixels()
                .chunks(4)
                .zip(expected.chunks(4))
                .position(|(shown, expected)| shown != expected)
                .unwrap();
            let width = size.width as usize;
            panic!(
                "pixel ({}, {}) shows {:?}, expected {:?}",
                first % width,
                first / width,
                &canvas.pixels()[first * 4..first * 4 + 4],
                &expected[first * 4..first * 4 + 4]
            );
        }
    }

    /// The graphics commands of the last batch, by action and id.
    pub(crate) fn commands(&self) -> Vec<(char, u32)> {
        let mut commands = Vec::new();
        Parser::new().advance(&self.batch, |token| {
            if let tgk_protocol::parser::Token::Apc(body) = token {
                let keys = body.strip_prefix(b"G").unwrap();
                let control = keys.split(|&byte| byte == b';').next().unwrap();
                let mut action = 't';
                let mut id = 0;
                let mut first_chunk = true;
                for pair in control.split(|&byte| byte == b',') {
                    match pair {
                        [b'a', b'=', value] => action = char::from(*value),
                        [b'i', b'=', digits @ ..] => {
                            id = tgk_protocol::parser::decimal(digits).unwrap();
                        }
                        [b'm', b'=', b'1'] if id == 0 => first_chunk = false,
                        _ => {}
                    }
                }
                // Continuation chunks carry no id.
                if id != 0 && first_chunk {
                    commands.push((action, id));
                }
            }
        });
        commands
    }
}

/// `frame`'s pixels as straight RGBA.
fn straight(frame: &FrameBuffer) -> Vec<u8> {
    let mut rgba = vec![0; frame.pixels().len()];
    tgk_core::kernel::to_straight_rgba(frame.pixels(), frame.format(), frame.alpha(), &mut rgba);
    rgba
}

/// An opaque picture that differs at every pixel from its neighbors.
pub(crate) fn pattern(seed: u32) -> impl Fn(u32, u32) -> [u8; 4] {
    move |x, y| {
        let value = x.wrapping_mul(7) ^ y.wrapping_mul(13) ^ seed;
        let [b, g, r, _] = value.wrapping_mul(2_654_435_761).to_le_bytes();
        [b, g, r, 255]
    }
}

/// Generates an opaque image of random colors that needs refinement after 256-color encoding.
fn noise(seed: u32) -> impl Fn(u32, u32) -> [u8; 4] {
    move |x, y| {
        let place = u64::from(seed) << 40 | u64::from(y) << 20 | u64::from(x);
        let [b, g, r, ..] = Rng::new(place).next_u64().to_le_bytes();
        [b, g, r, 255]
    }
}

#[test]
fn single_images_are_replaced_whole_through_shared_memory() {
    let mut rig = Rig::new(Transport::SharedMemory);
    let first = rig.frame(pattern(1));
    let sent = rig.show(first).expect("a first frame is sent");
    assert_eq!(sent.strategy, Strategy::Single);
    assert_eq!(sent.pixels, 160 * 96);
    rig.assert_shows(&rig.frame(pattern(1)));
    assert_eq!(
        rig.presenter.in_flight(),
        0,
        "the fence returned the credit"
    );
    let id = rig.commands()[0];
    assert_eq!(id.0, 'T');

    let second = rig.frame(pattern(2));
    rig.show(second);
    rig.assert_shows(&rig.frame(pattern(2)));
    assert_eq!(rig.commands(), [id], "the same id, replaced");
}

#[test]
fn terminals_without_edits_get_whole_images_that_never_blank() {
    let mut rig = Rig::with(
        Transport::Inline,
        SURFACE,
        Config {
            updates: ImageUpdates::default(),
            ..Config::default()
        },
    );
    rig.show_exactly(rig.frame(pattern(1)));
    let mut shown = rig.commands()[0].1;
    for seed in 2..5 {
        // Modify just one corner, which would be sent as a partial edit if supported.
        let frame = rig.frame(move |x, y| {
            if x < 8 && y < 8 {
                [u8::try_from(seed).unwrap(), 0, 0, 255]
            } else {
                pattern(1)(x, y)
            }
        });
        rig.show_exactly(frame);
        // The replacement arrives in full under a new ID before the old image is deleted.
        let commands = rig.commands();
        let [('T', new), ('d', old)] = commands[..] else {
            panic!("{commands:?}");
        };
        assert_ne!(new, old);
        assert_eq!(old, shown);
        shown = new;
        assert_eq!(rig.model.images().len(), 1);
    }
}

#[test]
fn colors_are_converted_for_terminals_that_read_display_p3() {
    for transport in [Transport::SharedMemory, Transport::Inline] {
        let mut rig = Rig::with(
            transport,
            SURFACE,
            Config {
                tile_size: 32,
                color_correction: ColorCorrection::DisplayP3,
                ..Config::default()
            },
        );
        let converted = |frame: &FrameBuffer| {
            let mut rgba = straight(frame);
            tgk_core::kernel::DisplayP3::get().convert_rgba(&mut rgba);
            rgba
        };
        let first = rig.frame(pattern(1));
        let expected = converted(&first);
        let size = first.size();
        rig.show(first);
        rig.settle();
        rig.assert_shows_pixels(&expected, size);
        // Small changes, which go as tiles or patches, are converted too.
        let changed = |red: u8| {
            move |x: u32, y: u32| {
                if x < 10 && y < 10 {
                    [0, 0, red, 255]
                } else {
                    pattern(1)(x, y)
                }
            }
        };
        for red in [100, 200, 255] {
            let frame = rig.frame(changed(red));
            let expected = converted(&frame);
            let sent = rig.show(frame).expect("the change is sent");
            let commands = rig.commands();
            rig.settle();
            rig.assert_shows_pixels(&expected, size);
            if red == 255 {
                if transport == Transport::Inline {
                    assert_eq!(commands[0].0, 'f', "a patch");
                } else {
                    assert_eq!(sent.strategy, Strategy::Tiled);
                }
                assert_eq!(expected[..4], [234, 51, 35, 255], "sRGB red in Display P3");
            }
        }
    }
}

#[test]
fn single_images_work_through_temporary_files() {
    let mut rig = Rig::new(Transport::TempFile);
    for seed in 1..=3 {
        let frame = rig.frame(pattern(seed));
        rig.show(frame);
        rig.assert_shows(&rig.frame(pattern(seed)));
    }
    let objects = rig.store.objects.lock().unwrap();
    assert!(objects.files.is_empty(), "the terminal deleted every file");
}

#[test]
fn unchanged_frames_send_nothing() {
    let mut rig = Rig::new(Transport::SharedMemory);
    let frame = rig.frame(pattern(1));
    rig.show(frame);
    let again = rig.frame(pattern(1));
    assert_eq!(rig.show(again), None);
    assert_eq!(rig.batch, b"");
    assert!(!rig.presenter.has_work());
}

#[test]
fn small_changes_move_to_tiles_and_send_only_dirty_tiles() {
    let mut rig = Rig::new(Transport::SharedMemory);
    let base = pattern(5);
    let frame = rig.frame(&base);
    rig.show(frame);
    // A change in one corner of tile 6 (the second row, second column).
    let changed = |seed: u8| {
        move |x: u32, y: u32| {
            if (34..36).contains(&x) && (40..42).contains(&y) {
                [seed, 0, 0, 255]
            } else {
                pattern(5)(x, y)
            }
        }
    };
    // The first small change still replaces the single image; the second switches to tiles.
    let sent = rig.show(rig.frame(changed(1))).unwrap();
    assert_eq!(sent.strategy, Strategy::Single);
    let sent = rig.show(rig.frame(changed(2))).unwrap();
    assert_eq!(sent.strategy, Strategy::Tiled);
    assert_eq!(sent.pixels, 160 * 96, "every tile, once");
    rig.assert_shows(&rig.frame(changed(2)));
    let sent = rig.show(rig.frame(changed(3))).unwrap();
    assert_eq!(sent.strategy, Strategy::Tiled);
    assert_eq!(sent.pixels, 32 * 32, "one tile");
    assert_eq!(rig.commands().len(), 1);
    assert!(rig.batch.starts_with(b"\x1b[?2026h"), "{:?}", rig.batch);
    rig.assert_shows(&rig.frame(changed(3)));

    // A large change goes back to a single image, and deletes the tiles.
    let sent = rig.show(rig.frame(pattern(6))).unwrap();
    assert_eq!(sent.strategy, Strategy::Single);
    let commands = rig.commands();
    assert_eq!(commands[0].0, 'T');
    assert_eq!(
        commands.iter().filter(|(action, _)| *action == 'd').count(),
        15
    );
    rig.assert_shows(&rig.frame(pattern(6)));
}

/// Builds an [`ImageUpdates`] describing whether a terminal supports PNG, partial edits, PNG
/// edits, and copies.
pub(crate) fn updates([png, edits, png_edits, copies]: [bool; 4]) -> ImageUpdates {
    let mut updates = ImageUpdates::default();
    (updates.png, updates.edits) = (png, edits);
    (updates.png_edits, updates.copies) = (png_edits, copies);
    updates
}

/// Creates a [`Rig`] on [`SURFACE`] over an inline link for a terminal supporting `updates`.
fn over_a_link(updates: ImageUpdates) -> Rig {
    Rig::with(
        Transport::Inline,
        SURFACE,
        Config {
            tile_size: 32,
            updates,
            ..Config::default()
        },
    )
}

/// Returns [`pattern`] 1 with its top-left 3×3 pixels replaced by `color` (premultiplied BGRA).
fn with_corner(color: [u8; 4]) -> impl Fn(u32, u32) -> [u8; 4] {
    move |x, y| {
        if x < 3 && y < 3 {
            color
        } else {
            pattern(1)(x, y)
        }
    }
}

#[test]
fn inline_frames_are_png_then_patched() {
    let mut rig = over_a_link(ImageUpdates::ALL);
    rig.show_exactly(rig.frame(pattern(1)));
    let first = rig.commands();
    assert_eq!(first.len(), 1);
    let png = |rig: &Rig| String::from_utf8_lossy(&rig.batch).contains("f=100");
    assert!(png(&rig));

    // Small changes patch the existing image in place, even when introducing translucency.
    for color in [[1, 2, 3, 255], [0, 0, 64, 128]] {
        let sent = rig.show_exactly(rig.frame(with_corner(color))).unwrap();
        assert_eq!(rig.commands(), [('f', first[0].1)]);
        assert!(png(&rig));
        assert_eq!(sent.pixels, 3 * 3, "no more than what changed");
    }
}

#[test]
fn terminals_that_take_no_png_edits_get_compressed_pixels() {
    let mut rig = over_a_link(updates([true, true, false, true]));
    rig.show(rig.frame(pattern(1)));
    rig.assert_shows(&rig.frame(pattern(1)));
    assert!(!rig.presenter.has_work(), "exact at once");
    let first = rig.commands();
    assert_eq!(first.len(), 1);
    let text = |rig: &Rig| String::from_utf8_lossy(&rig.batch).into_owned();
    // RGBA (f=32) is the protocol default, so raw RGBA commands omit `f=`.
    let raw = |rig: &Rig| !text(rig).contains("f=");
    assert!(raw(&rig) && text(&rig).contains("o=z"));
    for color in [[1, 2, 3, 255], [0, 0, 64, 128]] {
        rig.show_exactly(rig.frame(with_corner(color)));
        assert_eq!(rig.commands(), [('f', first[0].1)]);
        assert!(raw(&rig));
    }
}

#[test]
fn small_changes_go_over_images_that_cannot_be_edited() {
    let mut rig = Rig::with(
        Transport::Inline,
        SURFACE,
        Config {
            tile_size: 32,
            z_index: -50,
            overlays: true,
            updates: updates([true, false, false, false]),
            ..Config::default()
        },
    );
    rig.show_exactly(rig.frame(pattern(1)));
    let [('T', image)] = rig.commands()[..] else {
        panic!("{:?}", rig.commands());
    };
    // The changed cell is placed as an overlay image. The next edit replaces it under a fresh ID
    // so the previous overlay stays visible until the new upload finishes.
    let sent = rig
        .show_exactly(rig.frame(with_corner([1, 2, 3, 255])))
        .unwrap();
    assert_eq!(sent.pixels, 8 * 16);
    let [('t', first), ('p', placed)] = rig.commands()[..] else {
        panic!("{:?}", rig.commands());
    };
    assert_eq!(first, placed);
    // The surface asked for z-index -50; the base image sits lower so overlays can stack above it
    // without exceeding -50.
    let text = String::from_utf8_lossy(&rig.batch);
    assert!(
        text.contains(&format!("z={}", -50 - i32::from(MOST_OVERLAYS) + 1)),
        "{text}"
    );
    rig.show_exactly(rig.frame(with_corner([4, 5, 6, 255])));
    let commands = rig.commands();
    let second = commands[0].1;
    assert_ne!(second, first);
    let expected = [('t', second), ('p', second), ('d', first)];
    assert_eq!(commands, expected);
    assert_eq!(rig.model.images().len(), 2);

    // A full-frame change uploads a new base image and deletes both the old base and the overlay.
    rig.show_exactly(rig.frame(pattern(2)));
    let commands = rig.commands();
    assert_eq!(commands[0].0, 'T');
    let mut gone: Vec<u32> = commands[1..].iter().map(|&(_, id)| id).collect();
    gone.sort_unstable();
    let mut expected = [image, second];
    expected.sort_unstable();
    assert_eq!(gone, expected);

    // Consolidating at shutdown flattens the base image and overlays into a single image.
    let corner = |x: u32, y: u32| {
        if x > 150 && y > 90 {
            [1, 2, 3, 255]
        } else {
            pattern(2)(x, y)
        }
    };
    rig.show_exactly(rig.frame(corner));
    assert_eq!(rig.model.images().len(), 2);
    rig.batch.clear();
    let now = rig.now;
    let sent = rig.presenter.consolidate(&mut rig.batch, now).unwrap();
    assert!(sent.is_some());
    rig.deliver(None);
    assert_eq!(rig.model.images().len(), 1);
    rig.assert_shows(&rig.frame(corner));
}

#[test]
fn a_lost_image_is_noticed_within_a_second() {
    // In-place patches are sent quietly, and overlay images succeed even if the base image was
    // evicted. The presenter only learns the base image is gone when a periodic liveness check
    // runs.
    for updates in [ImageUpdates::ALL, updates([true, false, false, false])] {
        let config = Config {
            tile_size: 32,
            updates,
            overlays: true,
            ..Config::default()
        };
        let mut rig = Rig::with(Transport::Inline, SURFACE, config);
        rig.show_exactly(rig.frame(pattern(1)));
        rig.model.feed(b"\x1b_Ga=d,d=A,q=2\x1b\\");
        let start = rig.now;
        let mut red = 0;
        while rig.errors.is_empty() {
            assert!(rig.now - start < Duration::from_millis(1100));
            red += 1;
            rig.presenter
                .submit(FrameHandle::owned(rig.frame(with_corner([1, 2, red, 255]))));
            rig.present_at(rig.now + Duration::from_millis(50));
        }
        rig.errors.clear();
        rig.settle();
        assert_eq!(rig.model.images().len(), 1, "sent again");
        let canvas = rig.model.rasterize(rig.area());
        let expected = straight(&rig.frame(with_corner([1, 2, red, 255])));
        assert!(canvas.pixels() == expected);
    }
}

#[test]
fn pictures_are_sent_again_only_if_their_place_changes() {
    let show = |z_index: i32| {
        let config = Config {
            tile_size: 32,
            z_index,
            overlays: true,
            updates: updates([true, false, false, false]),
            ..Config::default()
        };
        let mut rig = Rig::with(Transport::Inline, SURFACE, config);
        rig.show_exactly(rig.frame(pattern(1)));
        rig
    };
    // Above text (z >= 0), the base image doesn't need to shift z-index to make room for overlays,
    // so toggling `allow_overlays` (e.g., when a menu opens) triggers no redraw.
    let mut rig = show(0);
    for allowed in [false, true, true] {
        rig.presenter.allow_overlays(allowed);
        assert!(!rig.presenter.has_work());
    }
    // Existing overlays must still be flattened into the base image once overlays are disallowed.
    rig.show_exactly(rig.frame(with_corner([1, 2, 3, 255])));
    assert_eq!(rig.model.images().len(), 2);
    rig.presenter.allow_overlays(false);
    rig.settle();
    assert_eq!(rig.model.images().len(), 1);
    rig.assert_shows(&rig.frame(with_corner([1, 2, 3, 255])));
    // Below text (z < 0), toggling overlays shifts the base image's z-index, which requires
    // replacing it.
    let mut rig = show(-50);
    for _ in 0..2 {
        rig.presenter.allow_overlays(false);
        assert!(rig.presenter.has_work());
        rig.settle();
        let text = String::from_utf8_lossy(&rig.batch);
        assert!(text.contains(",z=-50"), "{text}");
        rig.presenter.allow_overlays(true);
        rig.settle();
    }
}

#[test]
fn surfaces_do_not_end_with_changes_to_an_image_that_is_gone() {
    let mut rig = over_a_link(ImageUpdates::ALL);
    rig.show_exactly(rig.frame(pattern(1)));
    rig.now += Duration::from_secs(5);
    rig.model.feed(b"\x1b_Ga=d,d=A,q=2\x1b\\");
    // The presenter doesn't know the image was cleared yet, and the surface closes on the next
    // frame.
    rig.presenter
        .submit(FrameHandle::owned(rig.frame(with_corner([1, 2, 3, 255]))));
    rig.batch.clear();
    let sent = rig.presenter.consolidate(&mut rig.batch, rig.now).unwrap();
    assert!(sent.is_some());
    rig.deliver(None);
    let canvas = rig.model.rasterize(rig.area());
    assert!(canvas.pixels() == straight(&rig.frame(with_corner([1, 2, 3, 255]))));
}

#[test]
fn the_last_frame_of_a_surface_is_exact_without_a_gap() {
    // Fixed placeholder text keeps referencing the same image ID, so replacing it with a fresh
    // whole image (`a=T`) would leave a gap while uploading.
    let config = Config {
        anchoring: Anchoring::FixedText,
        ..Config::default()
    };
    let mut rig = Rig::with(Transport::Inline, SURFACE, config);
    print_placeholders(&mut rig);
    rig.show(rig.frame(noise(1)));
    // Close the surface while a new frame is queued and the previous frame's colors aren't
    // refined yet.
    let last = |x, y| noise(if x < 60 && y < 40 { 2 } else { 1 })(x, y);
    rig.presenter.submit(FrameHandle::owned(rig.frame(last)));
    rig.batch.clear();
    let sent = rig.presenter.consolidate(&mut rig.batch, rig.now).unwrap();
    assert!(sent.is_some());
    rig.deliver(None);
    assert!(rig.commands().iter().all(|&(action, _)| action != 'T'));
    rig.assert_shows(&rig.frame(last));
    let again = rig.presenter.consolidate(&mut rig.batch, rig.now).unwrap();
    assert_eq!(again, None);
}

#[test]
fn lost_pictures_are_redrawn_at_once() {
    // This terminal only supports whole-image uploads, so color refinement waits for a long pause.
    let mut rig = over_a_link(updates([true, false, false, false]));
    rig.show(rig.frame(noise(1)));
    rig.presenter.estimates = Estimates::measured(20e3);
    let due = rig.presenter.next_present(rig.now).unwrap();
    assert!(
        due > rig.now + Duration::from_secs(1),
        "{:?}",
        due - rig.now
    );
    for lose in [
        |rig: &mut Rig| rig.presenter.forget_images(),
        |rig: &mut Rig| rig.presenter.images_gone(),
        |rig: &mut Rig| {
            rig.batch.clear();
            let origin = CellPos::new(5, 3);
            rig.presenter.move_to(origin, &mut rig.batch);
            rig.deliver(None);
        },
    ] {
        lose(&mut rig);
        let frame = Duration::from_millis(17);
        assert!(rig.presenter.next_present(rig.now) <= Some(rig.now + frame));
        rig.present_at(rig.now + frame)
            .expect("the picture is sent again");
        assert!(rig.presenter.next_present(rig.now) > Some(rig.now));
    }
}

#[test]
fn several_patches_appear_at_once() {
    let mut rig = over_a_link(ImageUpdates::ALL);
    rig.show_exactly(rig.frame(pattern(1)));
    let id = rig.commands()[0].1;
    let corners = |seed: u8| {
        move |x: u32, y: u32| {
            if !(8..152).contains(&x) && !(8..88).contains(&y) {
                [seed, 9, 9, 255]
            } else {
                pattern(1)(x, y)
            }
        }
    };
    // Patches are staged on a hidden second frame and copied onto the displayed frame all at once.
    rig.show_exactly(rig.frame(corners(1)));
    let commands = rig.commands();
    let update = [('f', id); 5].into_iter().chain([('c', id)]);
    assert_eq!(commands, update.collect::<Vec<_>>(), "a new frame first");
    // Once the hidden frame exists, copy the displayed frame into it first instead of recreating
    // it.
    rig.show_exactly(rig.frame(corners(2)));
    let commands = rig.commands();
    let update = [('c', id)].into_iter().chain([('f', id); 4]);
    assert_eq!(commands, update.chain([('c', id)]).collect::<Vec<_>>());

    // Without frame-copy support, patches are applied directly to the displayed frame one by one.
    let mut rig = over_a_link(updates([true, true, true, false]));
    rig.show_exactly(rig.frame(pattern(1)));
    rig.show_exactly(rig.frame(corners(1)));
    assert_eq!(rig.commands(), [('f', id); 4]);
}

#[test]
fn coalesced_frames_refine_the_damage_of_both() {
    let mut rig = over_a_link(updates([true, true, true, false]));
    rig.show_exactly(rig.frame(pattern(1)));
    // Two frames, each damaging and changing a different corner; only the second is sent.
    let corner = |left: bool| {
        move |x: u32, y: u32| {
            let inside = if left { x < 8 } else { x >= 152 } && y < 8;
            if inside {
                [9, 9, 9, 255]
            } else {
                pattern(1)(x, y)
            }
        }
    };
    let mut first = rig.frame(corner(true));
    first.damage_mut().set_rect(PixelRect::new(0, 0, 8, 8));
    rig.presenter.submit(FrameHandle::owned(first));
    let both = |x: u32, y: u32| {
        if !(8..152).contains(&x) && y < 8 {
            [9, 9, 9, 255]
        } else {
            pattern(1)(x, y)
        }
    };
    let mut second = rig.frame(both);
    second.damage_mut().set_rect(PixelRect::new(152, 0, 8, 8));
    rig.presenter.submit(FrameHandle::owned(second));
    rig.present();
    assert_eq!(rig.commands().len(), 2, "two patches");
    rig.settle();
    rig.assert_shows(&rig.frame(both));
}

#[test]
fn errors_lead_to_a_full_redraw() {
    let mut rig = Rig::new(Transport::SharedMemory);
    let frame = rig.frame(pattern(1));
    rig.show(frame);
    // The terminal loses the picture and says so.
    rig.model.feed(b"\x1b_Ga=d,d=A,q=2\x1b\\");
    let reply = GraphicsReply {
        image: Some(ImageId::new(0x0700_0000).unwrap()),
        number: None,
        placement: None,
        frame: None,
        feature: None,
        outcome: Err(tgk_protocol::reply::GraphicsError {
            code: "ENOENT".into(),
            message: "gone".into(),
        }),
    };
    rig.presenter.on_error(&reply);
    assert!(
        rig.presenter.has_work(),
        "a redraw is due without a new frame"
    );
    let sent = rig.present().unwrap();
    assert_eq!(sent.pixels, 160 * 96);
    rig.assert_shows(&rig.frame(pattern(1)));
    assert!(!rig.presenter.has_work());
}

#[test]
fn transport_failures_send_nothing_and_redraw_next_time() {
    let mut rig = Rig::new(Transport::SharedMemory);
    let frame = rig.frame(pattern(1));
    rig.show(frame);
    // An object of the next name exists already, as if another process had taken it.
    let next = rig.presenter.stager.mark();
    let name = rig.presenter.stager.name(next).as_str().to_owned();
    rig.store
        .objects
        .lock()
        .unwrap()
        .shared_memory
        .insert(name, Vec::new());
    rig.presenter
        .submit(FrameHandle::owned(rig.frame(pattern(2))));
    let mut batch = Vec::new();
    let error = rig.presenter.present(&mut batch, rig.now).unwrap_err();
    assert_eq!(batch, b"", "nothing of a failed frame goes out");
    assert!(error.to_string().contains("shared memory"), "{error}");
    rig.store.objects.lock().unwrap().shared_memory.clear();
    assert!(rig.presenter.has_work());
    rig.present();
    rig.assert_shows(&rig.frame(pattern(2)));
}

#[test]
fn surfaces_of_one_tile_stay_single() {
    let geometry = Geometry {
        origin: CellPos::new(0, 0),
        cells: GridSize::new(4, 2),
        cell: CELL,
    };
    let mut rig = Rig::with(Transport::SharedMemory, geometry, Config::default());
    for seed in 1..4 {
        let sent = rig.show(rig.frame(pattern(seed))).unwrap();
        assert_eq!(sent.strategy, Strategy::Single);
        rig.assert_shows(&rig.frame(pattern(seed)));
    }
}

#[test]
fn credits_bound_the_frames_in_flight() {
    let mut rig = Rig::new(Transport::SharedMemory);
    rig.presenter
        .submit(FrameHandle::owned(rig.frame(pattern(1))));
    assert!(rig.presenter.has_credit());
    let mut batch = Vec::new();
    let sent = rig.presenter.present(&mut batch, rig.now).unwrap().unwrap();
    assert!(
        !rig.presenter.has_credit(),
        "one frame in flight by default"
    );
    let (seq, sent_at, bytes) = rig.presenter.oldest_in_flight().unwrap();
    assert_eq!((seq, sent_at, bytes), (sent.seq, rig.now, batch.len()));
    rig.batch = batch;
    rig.deliver(None);
    rig.presenter.on_fence(sent.seq, rig.now);
    assert!(rig.presenter.has_credit());
    assert_eq!(rig.presenter.oldest_in_flight(), None);
}

#[test]
fn surfaces_own_their_images_and_delete_them() {
    let mut rig = Rig::new(Transport::SharedMemory);
    assert_eq!(rig.presenter.transport(), Transport::SharedMemory);
    rig.show(rig.frame(pattern(1)));
    let (_, id) = rig.commands()[0];
    assert!(rig.presenter.owns(ImageId::new(id).unwrap()));
    assert!(!rig.presenter.owns(ImageId::new(id + 1000).unwrap()));
    rig.batch.clear();
    rig.presenter.delete_images(&mut rig.batch);
    rig.deliver(None);
    assert_eq!(rig.model.images(), []);
    assert!(
        rig.model.violations().is_empty(),
        "{:?}",
        rig.model.violations()
    );

    // After the images are gone, the next frame creates them afresh.
    rig.presenter.images_gone();
    let sent = rig.present().unwrap();
    assert_eq!(sent.strategy, Strategy::Single);
    rig.assert_shows(&rig.frame(pattern(1)));
}

#[test]
fn finishing_releases_what_is_in_flight() {
    let mut rig = Rig::new(Transport::SharedMemory);
    rig.presenter
        .submit(FrameHandle::owned(rig.frame(pattern(1))));
    let mut batch = Vec::new();
    rig.presenter.present(&mut batch, rig.now).unwrap();
    // The terminal never reads the object: the presenter removes it.
    assert_eq!(rig.store.objects.lock().unwrap().shared_memory.len(), 1);
    rig.presenter
        .submit(FrameHandle::owned(rig.frame(pattern(2))));
    rig.presenter.abandon_in_flight();
    assert!(rig.store.objects.lock().unwrap().shared_memory.is_empty());
    assert!(rig.presenter.has_credit());
    rig.presenter.finish();
    assert!(!rig.presenter.has_work(), "the pending frame went too");
}

#[test]
fn updates_come_no_faster_than_the_display_refreshes() {
    let mut rig = Rig::new(Transport::SharedMemory);
    let start = rig.now;
    assert_eq!(rig.presenter.next_present(start), None, "nothing to do");
    rig.presenter
        .submit(FrameHandle::owned(rig.frame(pattern(1))));
    assert_eq!(
        rig.presenter.next_present(start),
        Some(start),
        "the first frame goes at once"
    );
    let sent_at = start + Duration::from_millis(16);
    rig.present();
    rig.presenter
        .submit(FrameHandle::owned(rig.frame(pattern(2))));
    // 60 updates a second at most: the next one waits for the interval.
    let soon = sent_at + Duration::from_millis(1);
    let next = rig.presenter.next_present(soon).unwrap();
    assert_eq!(next - sent_at, Duration::from_secs_f64(1.0 / 60.0));
    let late = sent_at + Duration::from_millis(40);
    assert_eq!(rig.presenter.next_present(late), Some(late));
}

#[test]
fn waking_a_little_late_keeps_the_cadence() {
    let mut rig = Rig::new(Transport::SharedMemory);
    let interval = Duration::from_secs_f64(1.0 / 60.0);
    // The first frame starts the cadence. Each later one goes out 2 ms after it may: the
    // slots stay an interval apart, so the frames keep up with a renderer drawing 60 a second.
    let first = rig.now;
    rig.presenter
        .submit(FrameHandle::owned(rig.frame(pattern(1))));
    rig.present_at(first).unwrap();
    for index in 1..10 {
        rig.presenter
            .submit(FrameHandle::owned(rig.frame(pattern(index + 1))));
        let slot = first + interval * index;
        assert_eq!(rig.presenter.next_present(first), Some(slot), "{index}");
        rig.present_at(slot + Duration::from_millis(2)).unwrap();
    }
    // A frame long after its slot starts the cadence again.
    rig.presenter
        .submit(FrameHandle::owned(rig.frame(pattern(20))));
    let resumed = first + interval * 30;
    rig.present_at(resumed).unwrap();
    rig.presenter
        .submit(FrameHandle::owned(rig.frame(pattern(21))));
    assert_eq!(
        rig.presenter.next_present(resumed),
        Some(resumed + interval)
    );
}

#[test]
fn long_round_trips_earn_a_second_credit() {
    let mut rig = Rig::new(Transport::SharedMemory);
    assert_eq!(rig.presenter.credits(), 1);
    for seed in 1..=4 {
        rig.presenter
            .submit(FrameHandle::owned(rig.frame(pattern(seed))));
        let mut batch = Vec::new();
        let sent = rig.presenter.present(&mut batch, rig.now).unwrap().unwrap();
        rig.batch = batch;
        rig.deliver(None);
        // The answer takes 12 ms, more than half of a 60 Hz frame.
        rig.now += Duration::from_millis(12);
        rig.presenter.on_fence(sent.seq, rig.now);
    }
    assert_eq!(rig.presenter.credits(), 2);
    let round_trip = rig.presenter.estimates().round_trip().unwrap();
    assert_eq!(round_trip, Duration::from_millis(12));
    let throughput = rig.presenter.estimates().throughput().unwrap();
    assert!(throughput > 1e6, "{throughput}");
    // Two frames may now be in flight.
    let mut batch = Vec::new();
    rig.presenter
        .submit(FrameHandle::owned(rig.frame(pattern(5))));
    rig.presenter.present(&mut batch, rig.now).unwrap().unwrap();
    assert!(rig.presenter.has_credit());
    rig.presenter
        .submit(FrameHandle::owned(rig.frame(pattern(6))));
    rig.presenter.present(&mut batch, rig.now).unwrap().unwrap();
    assert!(!rig.presenter.has_credit());
}

#[test]
fn lost_fences_return_their_credit_and_redraw() {
    let mut rig = Rig::new(Transport::SharedMemory);
    rig.presenter
        .submit(FrameHandle::owned(rig.frame(pattern(1))));
    let mut batch = Vec::new();
    let sent = rig.presenter.present(&mut batch, rig.now).unwrap().unwrap();
    // Still being written, as over a slow link: it cannot be overdue.
    assert_eq!(rig.presenter.fence_deadline(), None);
    rig.presenter.on_deadline(rig.now + Duration::from_secs(60));
    assert_eq!(rig.presenter.in_flight(), 1, "not overdue while written");
    let written = rig.now + Duration::from_secs(5);
    rig.presenter.on_written(sent.seq, written);
    let deadline = rig.presenter.fence_deadline().unwrap();
    assert_eq!(deadline - written, Duration::from_secs(2));
    rig.presenter
        .on_deadline(deadline.checked_sub(Duration::from_millis(1)).unwrap());
    assert_eq!(rig.presenter.in_flight(), 1, "not overdue yet");
    rig.presenter.on_deadline(deadline);
    assert_eq!(rig.presenter.in_flight(), 0);
    assert!(
        rig.presenter.has_credit() && rig.presenter.has_work(),
        "a redraw is due"
    );
    assert_eq!(rig.presenter.fence_deadline(), None);
    // The redraw goes out, and the lost frame's late answer is matched with it, not the redraw.
    let mut redraw = Vec::new();
    let again = rig
        .presenter
        .present(&mut redraw, deadline)
        .unwrap()
        .unwrap();
    let late = deadline + Duration::from_secs(1);
    rig.presenter.on_fence(sent.seq, late);
    assert_eq!(rig.presenter.in_flight(), 1);
    assert_eq!(
        rig.presenter.estimates().round_trip(),
        Some(late - rig.now),
        "a late answer teaches how slow the terminal is"
    );
    rig.presenter
        .on_fence(again.seq, deadline + Duration::from_secs(1));
    assert_eq!(rig.presenter.in_flight(), 0);
}

/// Simulated terminal link running at `throughput` bytes/s with per-frame `overhead` on a virtual
/// clock. Each frame's fence reply arrives once its bytes cross the link (after earlier frames)
/// plus the round-trip latency.
pub(crate) struct Link {
    throughput: f64,
    overhead: Duration,
    /// Round-trip latency of an idle link.
    latency: Duration,
    /// When set, adds up to 10 ms of random delay to each reply.
    jitter: Option<Rng>,
    free_at: Instant,
    answers: std::collections::VecDeque<Answer>,
}

/// Transfer block size on a [`Link`], modeling SSH packet encryption granularity.
const BLOCK: usize = 4096;

/// A terminal reply in flight across a [`Link`].
#[derive(Debug, Clone, Copy)]
struct Answer {
    seq: u64,
    at: Instant,
    /// True if this replies to a frame's opening query rather than its trailing fence.
    opening: bool,
}

impl Link {
    pub(crate) fn new(throughput: f64, overhead: Duration, now: Instant) -> Self {
        Self {
            throughput,
            overhead,
            latency: Duration::ZERO,
            jitter: None,
            free_at: now,
            answers: std::collections::VecDeque::new(),
        }
    }

    /// Sets the link's round-trip `latency`.
    fn away(mut self, latency: Duration) -> Self {
        self.latency = latency;
        self
    }

    /// Enqueues a frame on the link at `now` and returns how long it waited behind earlier frames.
    #[expect(clippy::cast_precision_loss, reason = "test sizes")]
    fn send(&mut self, sent: &Sent, now: Instant) -> Duration {
        let reached = self.free_at.max(now);
        let throughput = self.throughput;
        let takes = |bytes: usize| Duration::from_secs_f64(bytes as f64 / throughput);
        if sent.opened {
            // The terminal cannot read a frame until its first block arrives.
            let at = reached + takes(sent.bytes.min(BLOCK)) + self.latency;
            self.push(sent.seq, at, true);
        }
        let len = if sent.opened {
            sent.bytes
        } else {
            sent.payload
        };
        self.free_at = reached + takes(len);
        let at = self.free_at + self.overhead + self.latency;
        self.push(sent.seq, at, false);
        reached - now
    }

    /// Schedules a reply for `at` (plus jitter if enabled), preserving arrival order.
    fn push(&mut self, seq: u64, at: Instant, opening: bool) {
        let late = self.jitter.as_mut().map_or(0, |rng| rng.below(10_000));
        let at = at + Duration::from_micros(u64::from(late));
        let last = self.answers.back().map_or(at, |last| last.at);
        let at = at.max(last);
        self.answers.push_back(Answer { seq, at, opening });
    }

    /// Returns the arrival time of the next pending reply.
    fn next_answer(&self) -> Option<Instant> {
        self.answers.front().map(|answer| answer.at)
    }

    /// Delivers all replies due by `now` to `presenter`.
    fn answer(&mut self, presenter: &mut Presenter, now: Instant) {
        while let Some(answer) = self.answers.pop_front_if(|answer| answer.at <= now) {
            if answer.opening {
                presenter.on_reached(answer.seq, answer.at);
            } else {
                presenter.on_fence(answer.seq, answer.at);
            }
        }
    }
}

/// What a run on a [`Link`] did.
#[derive(Debug, Default)]
pub(crate) struct Run {
    /// Every frame sent: when, and at what scale.
    pub(crate) sent: Vec<(Duration, f64)>,
    /// How long each frame waited for the link.
    waits: Vec<Duration>,
    /// The seed of the last frame's [`pattern`].
    pub(crate) last_seed: u32,
}

impl Run {
    /// Frames per second sent between `from` and `to`, after the start.
    #[expect(clippy::cast_precision_loss, reason = "test counts")]
    fn fps(&self, from: Duration, to: Duration) -> f64 {
        let frames = self
            .sent
            .iter()
            .filter(|(at, _)| (from..to).contains(at))
            .count();
        frames as f64 / to.checked_sub(from).unwrap().as_secs_f64()
    }
}

/// Runs full motion at 60 frames a second for `motion`, then stillness until `end`, through
/// `link`, executing every batch in the model.
pub(crate) fn run_motion(rig: &mut Rig, link: &mut Link, motion: Duration, end: Duration) -> Run {
    let start = rig.now;
    let interval = Duration::from_secs_f64(1.0 / 60.0);
    let mut next_frame = start;
    let mut seed = 0;
    let mut run = Run::default();
    let mut now = start;
    while now < start + end {
        if now < start + motion && now >= next_frame {
            seed += 1;
            rig.presenter
                .submit(FrameHandle::owned(rig.frame(pattern(seed))));
            next_frame += interval;
        }
        link.answer(&mut rig.presenter, now);
        if rig.presenter.next_present(now).is_some_and(|at| at <= now) {
            rig.batch.clear();
            if let Some(sent) = rig.presenter.present(&mut rig.batch, now).unwrap() {
                run.waits.push(link.send(&sent, now));
                run.sent.push((now - start, sent.scale));
                rig.presenter.on_written(sent.seq, now);
                rig.deliver(None);
            }
        }
        // On to the next event.
        let mut next = start + end;
        if now < start + motion {
            next = next.min(next_frame);
        }
        if let Some(at) = link.next_answer() {
            next = next.min(at);
        }
        if let Some(at) = rig.presenter.next_present(now) {
            next = next.min(at.max(now + Duration::from_micros(1)));
        }
        now = next.max(now + Duration::from_micros(1));
    }
    rig.now = now;
    run.last_seed = seed;
    run
}

pub(crate) fn scaling(transport: Transport) -> Rig {
    Rig::with(
        transport,
        SURFACE,
        Config {
            scale: ScaleConfig {
                enabled: true,
                ..ScaleConfig::default()
            },
            ..Config::default()
        },
    )
}

#[test]
fn dynamic_resolution_keeps_full_motion_smooth_and_refines_when_it_stops() {
    // An incompressible 160×96 frame is 17 KB in 256 colors (22 KB in base64), taking 88 ms on
    // this link (~11 fps).
    let mut rig = scaling(Transport::Inline);
    let mut link = Link::new(250e3, Duration::from_micros(300), rig.now);
    let motion = Duration::from_secs(2);
    let run = run_motion(&mut rig, &mut link, motion, Duration::from_millis(3500));

    let fps = run.fps(Duration::from_millis(500), motion);
    assert!(fps >= 24.0, "{fps} fps while scaled: {:?}", run.sent);
    // Initial frames start at full resolution, revealing the link is too slow. Scaling to half
    // resolution holds the frame rate until motion stops and refinement runs.
    let scales = |from: Duration, to: Duration| {
        let frames = run.sent.iter().filter(|(at, _)| (from..to).contains(at));
        frames.map(|&(_, scale)| scale).collect::<Vec<_>>()
    };
    let first = scales(Duration::ZERO, Duration::from_millis(1));
    assert_eq!(first, [1.0], "{:?}", run.sent);
    let settled = scales(Duration::from_millis(300), motion);
    assert!(
        settled.iter().all(|&scale| (scale - 0.5).abs() < 1e-9),
        "{settled:?}"
    );
    assert_eq!(rig.presenter.scale_changes(), 2, "{:?}", run.sent);

    // Motion stops around 2 s: a full-resolution frame follows within 150 ms, then exact colors.
    let last_motion = run
        .sent
        .iter()
        .filter(|(_, scale)| *scale < 1.0)
        .map(|&(at, _)| at)
        .max()
        .unwrap();
    let refinement = run
        .sent
        .iter()
        .find(|(at, scale)| *at > last_motion && (*scale - 1.0).abs() < f64::EPSILON)
        .expect("a refinement frame");
    let delay = refinement.0.checked_sub(last_motion).unwrap();
    assert!(
        delay <= Duration::from_millis(150),
        "refined {delay:?} after the last frame"
    );
    assert!(!rig.presenter.has_work(), "nothing after the refinement");
    rig.assert_shows(&rig.frame(pattern(120)));
    // Scaling changes what is sent, never the surface's geometry, which input is mapped by.
    assert_eq!(rig.presenter.geometry().size(), PixelSize::new(160, 96));
}

/// Delivery details for a frame sent by [`run_frames`].
#[derive(Debug, Clone, Copy)]
struct Crossing {
    /// Index of the latest submitted frame when this batch was sent.
    number: u32,
    bytes: usize,
    scale: f64,
    /// How long this frame waited for the link.
    wait: Duration,
}

/// Submits frames for `numbers` using `paint(number, x, y)` every 16 ms, sending due batches
/// across `link` and applying them to the model.
fn run_frames(
    rig: &mut Rig,
    link: &mut Link,
    numbers: Range<u32>,
    paint: impl Fn(u32, u32, u32) -> [u8; 4],
) -> Vec<Crossing> {
    let mut crossings = Vec::new();
    for number in numbers {
        let until = rig.now + Duration::from_millis(16);
        let frame = rig.frame(|x, y| paint(number, x, y));
        rig.presenter.submit(FrameHandle::owned(frame));
        while rig.now < until {
            link.answer(&mut rig.presenter, rig.now);
            let due = rig.presenter.next_present(rig.now);
            if due.is_some_and(|due| due <= rig.now) {
                rig.batch.clear();
                if let Some(sent) = rig.presenter.present(&mut rig.batch, rig.now).unwrap() {
                    crossings.push(Crossing {
                        number,
                        bytes: sent.bytes,
                        scale: sent.scale,
                        wait: link.send(&sent, rig.now),
                    });
                    rig.presenter.on_written(sent.seq, rig.now);
                    rig.deliver(None);
                }
            }
            rig.now += Duration::from_millis(1);
        }
    }
    crossings
}

/// Per-frame overhead used by the simulated link tests below.
const OVERHEAD: Duration = Duration::from_micros(300);

/// Generates frame `number` with animated [`noise`] in the top-left `width` × `height` rectangle
/// and static noise everywhere else.
fn small_video(width: u32, height: u32) -> impl Fn(u32, u32, u32) -> [u8; 4] {
    move |number, x, y| {
        let plays = x < width && y < height;
        noise(if plays { 2 + number } else { 1 })(x, y)
    }
}

#[test]
fn small_changes_do_not_make_a_slow_link_look_fast() {
    // 1 Mbit/s link (125 KB/s), where a full frame takes over 100 ms.
    let mut rig = scaling(Transport::Inline);
    let mut link = Link::new(125e3, OVERHEAD, rig.now).away(Duration::from_millis(40));
    // Simulate a blinking cursor for about three seconds.
    let blinks = run_frames(&mut rig, &mut link, 0..200, |number, x, y| {
        if x < 4 && y < 8 {
            [u8::try_from(number).unwrap(), 0, 0, 255]
        } else {
            pattern(1)(x, y)
        }
    });
    assert!(blinks.len() > 150, "{}", blinks.len());
    let throughput = rig.presenter.estimates().throughput().unwrap();
    assert!((90e3..160e3).contains(&throughput), "{throughput}");
    // Then animate the entire surface.
    let moves = run_frames(&mut rig, &mut link, 200..300, |number, x, y| {
        pattern(number)(x, y)
    });
    let worst = moves.iter().map(|crossing| crossing.wait).max().unwrap();
    assert!(worst < Duration::from_millis(100), "{worst:?}");
}

#[test]
fn small_frames_show_that_a_link_has_become_slow() {
    let mut rig = scaling(Transport::Inline);
    let mut link = Link::new(500e3, OVERHEAD, rig.now).away(Duration::from_millis(40));
    let fast = run_frames(&mut rig, &mut link, 0..120, small_video(80, 56));
    assert!(fast[1..].iter().all(|sent| sent.bytes < 8192), "{fast:?}");
    assert!(fast.iter().all(|sent| sent.scale > 0.9), "{fast:?}");
    link.throughput = 60e3;
    let slow = run_frames(&mut rig, &mut link, 120..240, small_video(80, 56));
    // At 60 KB/s, full-res frames initially queue at ~120 ms each. Within about a second, the
    // presenter scales them down so they arrive on time.
    let later = &slow[slow.partition_point(|sent| sent.number < 190)..];
    assert!(later.iter().all(|sent| sent.scale < 0.9), "{later:?}");
    let worst = later.iter().map(|sent| sent.wait).max().unwrap();
    assert!(worst < Duration::from_millis(60), "{worst:?}");
    let throughput = rig.presenter.estimates().throughput().unwrap();
    assert!((50e3..75e3).contains(&throughput), "{throughput}");
}

#[test]
fn jitter_does_not_make_a_fast_link_look_slow() {
    // Start on a slow link, then speed up to 10 MB/s while replies still have up to 10 ms of
    // jitter.
    let mut rig = scaling(Transport::Inline);
    let mut link = Link::new(300e3, OVERHEAD, rig.now).away(Duration::from_millis(30));
    link.jitter = Some(Rng::new(0x717e));
    // Blink a cursor every frame while a small video plays at half the frame rate.
    let paint = |number: u32, x: u32, y: u32| {
        if x > 150 && y > 80 {
            [u8::try_from(number).unwrap(), 0, 0, 255]
        } else {
            small_video(40, 40)(number / 2, x, y)
        }
    };
    run_frames(&mut rig, &mut link, 0..20, paint);
    link.throughput = 10e6;
    let sent = run_frames(&mut rig, &mut link, 20..240, paint);
    // A few frames piggyback refinement patches for the rest of the surface.
    let large = sent.iter().filter(|sent| sent.bytes >= 8192).count();
    assert!(large < 10, "{large} large frames");
    // Once throughput is measured, frames are only skipped for the 60 fps cap.
    let later = sent.iter().filter(|sent| sent.number >= 60).count();
    assert!(later >= 170, "{later} of 180");
    let throughput = rig.presenter.estimates().throughput().unwrap();
    assert!(throughput > 600e3, "{throughput}");
}

#[test]
fn motion_is_fluid_again_soon_after_a_link_recovers() {
    let mut rig = scaling(Transport::Inline);
    let overhead = Duration::from_micros(300);
    let mut link = Link::new(100e3, overhead, rig.now).away(Duration::from_millis(80));
    let second = Duration::from_secs(1);
    run_motion(&mut rig, &mut link, second * 3, second * 3);
    let latency = rig.presenter.estimates().latency().unwrap();
    assert!(latency.abs_diff(Duration::from_millis(80)) < Duration::from_millis(10));
    link.throughput = 5e6;
    let run = run_motion(&mut rig, &mut link, second * 2, second * 2);
    let fps = run.fps(second, second * 2);
    assert!(fps > 55.0, "{fps} fps: {:?}", run.sent);
    let later = run.sent.iter().filter(|(at, _)| *at > second);
    let blurred = later.filter(|(_, scale)| *scale < 1.0).count();
    assert_eq!(blurred, 0, "{:?}", run.sent);
}

#[test]
fn distance_costs_neither_resolution_nor_frame_rate() {
    // High-bandwidth, high-latency link (4 MB/s, 150 ms RTT): full frames take 6 ms to transmit
    // and 150 ms for a reply.
    let mut rig = scaling(Transport::Inline);
    let overhead = Duration::from_micros(300);
    let mut link = Link::new(4e6, overhead, rig.now).away(Duration::from_millis(150));
    let motion = Duration::from_secs(2);
    let run = run_motion(&mut rig, &mut link, motion, motion);
    let blurred = run.sent.iter().filter(|(_, scale)| *scale < 1.0).count();
    assert_eq!(blurred, 0, "{:?}", run.sent);
    let fps = run.fps(Duration::from_millis(500), motion);
    assert!(fps >= 59.0, "{fps} fps: {:?}", run.sent);
    assert!(rig.presenter.credits() >= 10, "{}", rig.presenter.credits());
}

#[test]
fn frames_do_not_queue_up_on_a_slow_link() {
    // Without dynamic resolution, each frame takes ~40 ms to cross the link. Frames produced
    // while the link is busy should be skipped rather than queued up and delivered stale.
    let mut rig = Rig::new(Transport::Inline);
    let overhead = Duration::from_micros(300);
    let mut link = Link::new(500e3, overhead, rig.now).away(Duration::from_millis(200));
    let motion = Duration::from_secs(3);
    let run = run_motion(&mut rig, &mut link, motion, motion);
    let worst = run.waits.iter().skip(2).max().unwrap();
    assert!(*worst <= LEAD + Duration::from_millis(2), "{:?}", run.waits);
    // The link should still stay saturated despite the 200 ms round trip.
    let fps = run.fps(Duration::from_secs(1), motion);
    assert!(fps >= 24.0, "{fps} fps: {:?}", run.sent);
}

#[test]
fn slow_encoding_does_not_count_as_a_pause() {
    for transport in [Transport::Inline, Transport::SharedMemory] {
        let mut rig = scaling(transport);
        rig.has_been_busy();
        let mut link = Link::new(250e3, OVERHEAD, rig.now);
        let second = Duration::from_secs(1);
        run_motion(&mut rig, &mut link, second, second);
        while let Some(at) = link.next_answer() {
            rig.now = rig.now.max(at);
            link.answer(&mut rig.presenter, rig.now);
        }
        rig.presenter
            .submit(FrameHandle::owned(rig.frame(pattern(200))));
        let due = rig
            .presenter
            .next_present(rig.now)
            .expect("pending frame is due");
        let sent = rig.present_slowly(due, REFINE_AFTER * 2).unwrap();
        assert!(
            sent.scale < 1.0,
            "{transport:?}: motion is still downscaled"
        );
        let sharpened = |rig: &Rig| {
            let due = rig
                .presenter
                .next_present(rig.now)
                .expect("refinement is scheduled");
            due.duration_since(rig.now)
        };
        let left = sharpened(&rig);
        let most = REFINE_AFTER * 3 / 4..=REFINE_AFTER;
        assert!(most.contains(&left), "{transport:?}: {left:?}");
        // Encoding time for another surface barely counts as a pause either.
        let busy = |rig: &mut Rig| {
            rig.now += REFINE_AFTER * 2;
            rig.presenter.on_busy(REFINE_AFTER * 2);
        };
        busy(&mut rig);
        let left = sharpened(&rig);
        assert!(left > REFINE_AFTER / 2, "{transport:?}: {left:?}");
        // Even if other surfaces keep encoding, an idle surface still sharpens eventually.
        for _ in 0..5 {
            busy(&mut rig);
        }
        assert_eq!(sharpened(&rig), Duration::ZERO, "{transport:?}");
    }
}

#[test]
fn motion_is_detected_despite_slow_encoding() {
    let mut rig = scaling(Transport::Inline);
    let scales = [1, 2].map(|seed| {
        rig.presenter.estimates = Estimates::measured(100e3);
        let frame = rig.frame(noise(seed));
        rig.presenter.submit(FrameHandle::owned(frame));
        let due = rig.now + Duration::from_millis(16);
        let sent = rig.present_slowly(due, Duration::from_millis(700));
        sent.expect("frame was sent").scale
    });
    assert!(
        (scales[0] - 1.0).abs() < f64::EPSILON,
        "first frame stays sharp in case it is a one-off"
    );
    assert!(scales[1] < 1.0, "second frame should downscale: {scales:?}");
}

#[test]
fn slow_encoding_does_not_make_parts_look_still() {
    let mut rig = over_a_link(ImageUpdates::ALL);
    rig.has_been_busy();
    let frame = rig.frame(noise(1));
    rig.presenter.submit(FrameHandle::owned(frame));
    rig.present_slowly(rig.now, REFINE_AFTER * 2).unwrap();
    // Simulate another slow encode on a different surface.
    rig.now += REFINE_AFTER * 2;
    rig.presenter.on_busy(REFINE_AFTER * 2);
    // Almost all of that elapsed time was spent encoding, so the rest of the surface should not
    // refine yet.
    let sent = rig.show(rig.frame(animated_corner(0))).unwrap();
    assert_eq!(
        sent.pixels,
        32 * 32,
        "only the changed corner should be sent"
    );
    let rests = rig.now;
    assert_eq!(
        rig.presenter.next_present(rests),
        Some(rests + REFINE_AFTER)
    );
    rig.settle();
    assert!(
        rig.now - rests < Duration::from_secs(1),
        "{:?}",
        rig.now - rests
    );
    rig.assert_shows(&rig.frame(animated_corner(0)));
}

#[test]
fn frames_do_not_queue_up_while_writer_is_stalled() {
    let mut rig = Rig::new(Transport::Inline);
    let mut link = Link::new(4e6, OVERHEAD, rig.now).away(Duration::from_millis(150));
    let second = Duration::from_secs(1);
    run_motion(&mut rig, &mut link, second, second * 2);
    assert_eq!(rig.presenter.in_flight(), 0);
    assert!(rig.presenter.credits() >= 10, "{}", rig.presenter.credits());
    // Simulate a stalled terminal: stop reporting frames as written from here on.
    let mut sent = Vec::new();
    for seed in 200..220 {
        rig.now += Duration::from_millis(16);
        rig.presenter
            .submit(FrameHandle::owned(rig.frame(pattern(seed))));
        if rig.presenter.next_present(rig.now) == Some(rig.now) {
            rig.batch.clear();
            let frame = rig.presenter.present(&mut rig.batch, rig.now).unwrap();
            sent.push(frame.expect("a frame is due").seq);
            rig.deliver(None);
        }
    }
    assert_eq!(
        sent.len(),
        2,
        "expected one frame being written and one queued behind it"
    );
    assert_eq!(rig.presenter.next_present(rig.now), None);
    // Once the first frame finishes writing, the next frame sent shows the newest picture,
    // skipping all intermediate ones.
    rig.presenter.on_written(sent[0], rig.now);
    assert!(rig.presenter.next_present(rig.now).is_some());
    rig.present().unwrap();
    rig.assert_shows(&rig.frame(pattern(219)));
}

#[test]
fn a_stalled_link_is_waited_out() {
    let mut rig = Rig::new(Transport::Inline);
    let sent = rig.show(rig.frame(pattern(1))).unwrap();
    assert!(sent.opened);
    rig.presenter
        .submit(FrameHandle::owned(rig.frame(pattern(2))));
    let sent = {
        rig.batch.clear();
        let now = rig.now + Duration::from_millis(16);
        let sent = rig.presenter.present(&mut rig.batch, now).unwrap().unwrap();
        rig.presenter.on_written(sent.seq, now);
        rig.now = now;
        sent
    };
    // Five seconds without a reply (e.g., a laptop switching networks) shouldn't trigger a redraw
    // on a reliable link.
    rig.presenter.on_deadline(rig.now + Duration::from_secs(5));
    assert_eq!(rig.presenter.in_flight(), 1);
    assert!(!rig.presenter.has_work());
    rig.presenter.on_deadline(rig.now + Duration::from_secs(11));
    assert_eq!(rig.presenter.in_flight(), 0);
    assert!(rig.presenter.has_work(), "a redraw is due");
    rig.presenter
        .on_fence(sent.seq, rig.now + Duration::from_secs(12));
}

#[test]
fn without_dynamic_resolution_the_frame_rate_drops_instead() {
    let mut rig = Rig::new(Transport::Inline);
    let mut link = Link::new(500e3, Duration::from_micros(300), rig.now);
    let motion = Duration::from_secs(1);
    let run = run_motion(&mut rig, &mut link, motion, Duration::from_millis(1300));
    assert!(
        run.sent
            .iter()
            .all(|&(_, scale)| (scale - 1.0).abs() < f64::EPSILON)
    );
    // 22 KB frames cross a 500 KB/s link at about 23 fps.
    let fps = run.fps(Duration::from_millis(200), motion);
    assert!((20.0..30.0).contains(&fps), "{fps}");
    assert_eq!(rig.presenter.scale_changes(), 0);
    assert!((rig.presenter.scale() - 1.0).abs() < f64::EPSILON);
}

#[test]
fn scaled_frames_replace_one_image_over_the_same_cells() {
    // Through shared memory, as with a terminal that cannot draw full frames fast enough.
    let mut rig = scaling(Transport::SharedMemory);
    let mut link = Link::new(2e6, Duration::from_micros(300), rig.now);
    let run = run_motion(
        &mut rig,
        &mut link,
        Duration::from_millis(600),
        Duration::from_millis(600),
    );
    let (_, scale) = *run.sent.last().unwrap();
    assert!(scale < 1.0, "{:?}", run.sent);
    let images = rig.model.images();
    assert_eq!(images.len(), 1);
    let image = &images[0];
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "test sizes"
    )]
    let expected = (
        (160.0 * scale).round() as u32,
        (96.0 * scale).round() as u32,
    );
    assert_eq!((image.width(), image.height()), expected);
    // Placed over the surface's 20×6 cells, which the terminal scales it up to.
    let canvas = rig.model.rasterize(rig.area());
    assert_eq!((canvas.width(), canvas.height()), (160, 96));
    assert!(
        canvas.pixels().chunks(4).all(|pixel| pixel[3] == 255),
        "covered"
    );
}

#[test]
fn scaled_frames_behind_placeholder_text_that_stays_keep_its_image_id() {
    // Through shared memory each frame replaces the image whole, so the text that names it
    // shows every resolution.
    let mut rig = Rig::with(
        Transport::SharedMemory,
        Geometry {
            origin: CellPos::new(0, 0),
            cells: GridSize::new(20, 6),
            cell: CELL,
        },
        Config {
            scale: ScaleConfig {
                enabled: true,
                ..ScaleConfig::default()
            },
            anchoring: Anchoring::FixedText,
            ..Config::default()
        },
    );
    let id = rig.presenter.image_id();
    let mut link = Link::new(2e6, Duration::from_micros(300), rig.now);
    let run = run_motion(
        &mut rig,
        &mut link,
        Duration::from_millis(600),
        Duration::from_millis(600),
    );
    assert!(
        run.sent.iter().any(|&(_, scale)| scale < 1.0),
        "{:?}",
        run.sent
    );
    assert_eq!(rig.presenter.image_id(), id);
    let images = rig.model.images();
    assert_eq!(images.len(), 1);
    assert_eq!(images[0].id(), Some(id.get()));
}

/// Writes placeholder text for `rig`'s surface into the model, as [`Anchoring::FixedText`]
/// expects the caller to do.
fn print_placeholders(rig: &mut Rig) {
    let Geometry { origin, cells, .. } = rig.presenter.geometry();
    let id = rig.presenter.image_id();
    let writer = tgk_protocol::placeholder::Writer::new(id, cells.cols, cells.rows).unwrap();
    let mut text = Vec::new();
    for row in 0..cells.rows {
        sequence::cursor_to(&mut text, origin.col, origin.row + row);
        writer.write_row(row, &mut text);
    }
    rig.model.feed(&text);
}

#[test]
fn text_that_names_one_image_shows_motion_at_a_lower_resolution_too() {
    let config = Config {
        anchoring: Anchoring::FixedText,
        scale: ScaleConfig {
            enabled: true,
            ..ScaleConfig::default()
        },
        ..Config::default()
    };
    let scales = |config: Config| {
        let mut rig = Rig::with(Transport::Inline, SURFACE, config);
        print_placeholders(&mut rig);
        let mut link = Link::new(250e3, Duration::from_micros(300), rig.now);
        let motion = Duration::from_secs(1);
        let run = run_motion(&mut rig, &mut link, motion, motion * 2);
        // No upload replaced an in-use image ID with a new whole image, which would leave a gap.
        rig.assert_shows(&rig.frame(pattern(run.last_seed)));
        assert_eq!(rig.model.images().len(), 1);
        run.sent.iter().any(|&(_, scale)| scale < 1.0)
    };
    assert!(scales(config), "in patches");
    // Without partial edits, fixed placeholder text can't downscale via patches, so frames stay
    // at full resolution.
    let without_edits = Config {
        updates: updates([true, false, false, false]),
        ..config
    };
    let mut rig = Rig::with(Transport::Inline, SURFACE, without_edits);
    rig.show(rig.frame(pattern(1)));
    rig.presenter.estimates = Estimates::measured(10e3);
    for seed in 2..6 {
        let sent = rig.show(rig.frame(pattern(seed))).unwrap();
        assert!((sent.scale - 1.0).abs() < f64::EPSILON);
    }
}

#[test]
fn embedded_surfaces_update_the_image_behind_placeholder_text() {
    let geometry = Geometry {
        origin: CellPos::new(0, 0),
        cells: GridSize::new(20, 6),
        cell: CELL,
    };
    let mut rig = Rig::with(
        Transport::SharedMemory,
        geometry,
        Config {
            tile_size: 32,
            anchoring: Anchoring::FixedText,
            acknowledged: false,
            ..Config::default()
        },
    );
    // Nobody answers fences here: frames go without them.
    let show = |rig: &mut Rig, seed: u32| {
        rig.presenter
            .submit(FrameHandle::owned(rig.frame(pattern(seed))));
        rig.batch.clear();
        let sent = rig.presenter.present(&mut rig.batch, rig.now).unwrap();
        rig.deliver(None);
        sent.unwrap()
    };
    let sent = show(&mut rig, 1);
    let text = String::from_utf8_lossy(&rig.batch).into_owned();
    assert!(text.contains("U=1") && text.contains("q=2"), "{text:?}");
    assert!(text.starts_with("\x1b_G"), "no cursor movement: {text:?}");
    assert_eq!(rig.presenter.in_flight(), 0, "no frame holds a credit");
    // Another program prints the placeholder text at row 3, column 5.
    let (_, id) = rig.commands()[0];
    let writer = tgk_protocol::placeholder::Writer::new(ImageId::new(id).unwrap(), 20, 6).unwrap();
    let mut placeholders = Vec::new();
    for row in 0..6 {
        tgk_protocol::sequence::cursor_to(&mut placeholders, 5, 3 + row);
        writer.write_row(row, &mut placeholders);
    }
    rig.model.feed(&placeholders);
    let area = Area {
        col: 5,
        row: 3,
        cols: 20,
        rows: 6,
    };
    let shows = |rig: &Rig, seed: u32| {
        let canvas = rig.model.rasterize(area);
        let frame = rig.frame(pattern(seed));
        let mut expected = vec![0; frame.pixels().len()];
        tgk_core::kernel::premultiplied_bgra_to_rgba(frame.pixels(), &mut expected);
        canvas.pixels() == expected
    };
    assert!(shows(&rig, 1));
    // Updates keep the id, so the text shows the new picture without being printed again.
    // The next frame waits for the byte budget: 61 KB at 20 MB/s, about 3 ms.
    rig.presenter
        .submit(FrameHandle::owned(rig.frame(pattern(2))));
    let next = rig.presenter.next_present(rig.now).unwrap();
    assert!(
        next >= rig.now + Duration::from_millis(3),
        "{:?}",
        next - rig.now
    );
    show(&mut rig, 2);
    assert_eq!(rig.commands()[0].1, id);
    assert!(shows(&rig, 2));
    assert!(
        rig.model.violations().is_empty(),
        "{:?}",
        rig.model.violations()
    );
    // Without fences, objects are released once the terminal has had time to read them.
    assert!(rig.presenter.fence_deadline().is_some());
    rig.presenter.on_deadline(rig.now + Duration::from_secs(3));
    assert_eq!(rig.presenter.fence_deadline(), None);
    assert!(sent.seq > 0);
}

#[test]
fn resizing_starts_afresh_at_the_new_size() {
    let mut rig = Rig::new(Transport::SharedMemory);
    rig.show(rig.frame(pattern(1)));
    let geometry = Geometry {
        origin: CellPos::new(4, 2),
        cells: GridSize::new(10, 4),
        cell: CELL,
    };
    rig.batch.clear();
    rig.presenter.resize(
        geometry,
        &mut IdAllocator::starting_at(0x0800_0000),
        &mut rig.batch,
    );
    rig.deliver(None);
    assert_eq!(rig.model.images(), [], "the old images are deleted");
    assert!(
        !rig.presenter.has_work(),
        "nothing to show until a frame of the new size"
    );
    let sent = rig.show(rig.frame(pattern(2))).unwrap();
    assert_eq!(sent.pixels, 80 * 64);
    rig.assert_shows(&rig.frame(pattern(2)));
}

#[test]
fn consolidation_sends_a_frame_still_waiting() {
    let mut rig = Rig::new(Transport::SharedMemory);
    rig.show(rig.frame(pattern(1)));
    // One exact image is shown; the next frame waits, as for a credit, when the surface ends.
    rig.presenter
        .submit(FrameHandle::owned(rig.frame(pattern(2))));
    rig.batch.clear();
    let sent = rig
        .presenter
        .consolidate(&mut rig.batch, rig.now)
        .unwrap()
        .expect("the waiting frame is sent");
    rig.deliver(None);
    rig.presenter.on_fence(sent.seq, rig.now);
    rig.assert_shows(&rig.frame(pattern(2)));
}

#[test]
fn scaled_frames_after_a_loss_are_sent_whole() {
    // Inline, a scaled picture of the same size is edited in place while the image stays.
    let mut rig = scaling(Transport::Inline);
    let mut link = Link::new(250e3, Duration::from_micros(300), rig.now);
    let motion = Duration::from_secs(1);
    let run = run_motion(&mut rig, &mut link, motion, motion);
    assert!(run.sent.last().unwrap().1 < 1.0, "{:?}", run.sent);
    // The terminal refused a command: its image may be gone, so the next one is sent whole.
    rig.presenter.forget_images();
    rig.presenter
        .submit(FrameHandle::owned(rig.frame(pattern(1000))));
    rig.batch.clear();
    let now = rig.now + Duration::from_millis(16);
    let sent = rig.presenter.present(&mut rig.batch, now).unwrap().unwrap();
    assert!(sent.scale < 1.0, "{sent:?}");
    assert_eq!(rig.commands()[0].0, 'T', "re-created, not edited");
}

#[test]
fn consolidation_leaves_one_full_resolution_image() {
    let mut rig = Rig::new(Transport::SharedMemory);
    rig.show(rig.frame(pattern(1)));
    // Small changes move the surface to tiles.
    let corner = |seed: u8| {
        move |x: u32, y: u32| {
            if x < 4 && y < 4 {
                [seed, 0, 0, 255]
            } else {
                pattern(1)(x, y)
            }
        }
    };
    rig.show(rig.frame(corner(1)));
    rig.show(rig.frame(corner(2)));
    assert!(rig.model.images().len() > 1, "tiled");
    rig.batch.clear();
    let sent = rig
        .presenter
        .consolidate(&mut rig.batch, rig.now)
        .unwrap()
        .expect("a single image replaces the tiles");
    assert_eq!(sent.strategy, Strategy::Single);
    rig.deliver(None);
    rig.presenter.on_fence(sent.seq, rig.now);
    assert_eq!(rig.model.images().len(), 1);
    rig.assert_shows(&rig.frame(corner(2)));
    // Once it is one exact image, there is nothing to do.
    let mut batch = Vec::new();
    assert_eq!(
        rig.presenter.consolidate(&mut batch, rig.now).unwrap(),
        None
    );
    assert_eq!(batch, b"");
}

/// Returns [`noise`] 1 with its top-left 32×32 pixels animated using `frame`.
fn animated_corner(frame: u32) -> impl Fn(u32, u32) -> [u8; 4] {
    move |x, y| noise(if x < 32 && y < 32 { 2 + frame } else { 1 })(x, y)
}

#[test]
fn still_parts_are_refined_while_others_move() {
    let mut rig = over_a_link(ImageUpdates::ALL);
    rig.show(rig.frame(noise(1)));
    let changed = 32 * 32;
    let sent: Vec<u64> = (0..40)
        .map(|frame| {
            let shown = rig.show(rig.frame(animated_corner(frame)));
            shown.expect("the corner changed").pixels
        })
        .collect();
    // For the first 120 ms, send only the changed corner before starting background refinement.
    assert!(
        sent[..7].iter().all(|&pixels| pixels == changed),
        "{sent:?}"
    );
    let refined: u64 = sent.iter().map(|pixels| pixels - changed).sum();
    assert_eq!(refined, 160 * 96 - changed, "all the rest, once: {sent:?}");
    rig.settle();
    rig.assert_shows(&rig.frame(animated_corner(39)));
}

#[test]
fn refinement_waits_for_a_pause_where_the_link_has_no_room() {
    let mut rig = over_a_link(ImageUpdates::ALL);
    rig.show(rig.frame(noise(1)));
    let interval = Duration::from_millis(40);
    for frame in 0..10 {
        // Updating just the corner keeps this 100 KB/s link busy enough to defer refinement.
        rig.presenter.estimates = Estimates::measured(100e3);
        let shown = rig.frame(animated_corner(frame));
        rig.presenter.submit(FrameHandle::owned(shown));
        let sent = rig.present_at(rig.now + interval).unwrap();
        assert_eq!(sent.pixels, 32 * 32, "only the change");
        // No refinement is scheduled between frames; it waits until animation pauses.
        let due = rig.presenter.next_present(rig.now);
        assert_eq!(due, Some(rig.now + REFINE_AFTER));
    }
    rig.settle();
    rig.assert_shows(&rig.frame(animated_corner(9)));
}

#[test]
fn sharp_pictures_that_take_long_come_in_slices() {
    let mut rig = scaling(Transport::Inline);
    // At 20 KB/s, a whole full-resolution frame takes over a second, so the picture is sharpened
    // one block at a time.
    let slow = || Estimates::measured(20e3);
    for seed in 0..4 {
        rig.presenter.estimates = slow();
        rig.show(rig.frame(noise(seed)));
    }
    let shown = &rig.model.images()[0];
    assert!(shown.width() < 160, "motion comes at a lower resolution");
    // Once motion stops, no slice is larger than one block of exact-color noise (12 KB of RGB
    // pixels, or 16 KB in base64).
    let mut sent = Vec::new();
    while let Some(due) = rig.presenter.next_present(rig.now) {
        rig.presenter.estimates = slow();
        sent.push(rig.present_at(due).expect("something is due"));
        assert!(sent.len() < 100, "no end to it");
        // Full resolution is restored before exact-color refinement begins.
        assert_eq!(rig.model.images()[0].width(), 160);
    }
    let most = sent.iter().map(|sent| sent.bytes).max().unwrap();
    assert!(most < 17_000, "{most} bytes at once");
    let blurred = sent.iter().filter(|sent| sent.scale < 1.0).count();
    assert_eq!(blurred, 1, "only the first: {sent:?}");
    assert!(sent.len() > 5, "{} slices", sent.len());
    rig.assert_shows(&rig.frame(noise(3)));
    // On a faster link (200 KB/s), the full-resolution picture arrives in a single batch.
    for seed in 4..8 {
        rig.presenter.estimates = slow();
        rig.show(rig.frame(noise(seed)));
    }
    rig.presenter.estimates = Estimates::measured(200e3);
    let sent = rig.present_at(rig.now + REFINE_AFTER).unwrap();
    assert!((sent.scale - 1.0).abs() < f64::EPSILON && sent.bytes > 15_000);
}

/// Video region for [`with_video`], intentionally unaligned to cells or blocks.
const VIDEO: PixelRect = PixelRect::new(37, 13, 110, 70);

/// [`VIDEO`] expanded to align with 2×2 pixel blocks.
const VIDEO_SQUARES: PixelRect = PixelRect::new(36, 12, 112, 72);

/// Returns [`pattern`] 1 with frame `number` of a grainy synthetic video inside [`VIDEO`].
fn with_video(number: u32) -> impl Fn(u32, u32) -> [u8; 4] {
    move |x, y| {
        if !VIDEO.contains(tgk_core::PixelPoint::new(x, y)) {
            return pattern(1)(x, y);
        }
        let grain = noise(number)(x, y);
        let wave = |at: u32| u8::try_from((at % 320).abs_diff(160)).unwrap();
        let shapes = [wave(x + 9 * number), wave(y * 2 + 5 * number), wave(x + y)];
        let [blue, green, red] = [0, 1, 2].map(|index| shapes[index] + 40 + grain[index] % 24);
        [blue, green, red, 255]
    }
}

#[test]
fn only_what_moves_loses_resolution_on_a_slow_link() {
    let mut rig = scaling(Transport::Inline);
    rig.show_exactly(rig.frame(with_video(0)));
    // Each video frame takes about 90 ms at 100 KB/s, exceeding the 45 ms frame interval.
    let still = Duration::from_millis(45);
    let mut blurred = 0;
    for number in 1..30 {
        rig.presenter.estimates = Estimates::measured(100e3);
        let frame = rig.frame(with_video(number));
        rig.presenter.submit(FrameHandle::owned(frame));
        let sent = rig.present_at(rig.now + still).unwrap();
        let changed = if sent.scale < 1.0 {
            blurred += 1;
            VIDEO_SQUARES
        } else {
            VIDEO
        };
        assert_eq!(sent.pixels, changed.area());
        // Every pixel outside the moving video region must remain exact.
        let canvas = rig.model.rasterize(rig.area());
        let frame = rig.frame(with_video(number));
        let expected = straight(&frame);
        for (index, shown) in canvas.pixels().chunks(4).enumerate() {
            let at = u32::try_from(index).unwrap();
            let point = tgk_core::PixelPoint::new(at % 160, at / 160);
            if !VIDEO_SQUARES.contains(point) {
                assert_eq!(shown, &expected[index * 4..][..4], "{point:?}");
            }
        }
    }
    assert!(blurred > 20, "{blurred} of 29 frames");
    // Once motion stops, the video returns to full resolution first, then exact colors.
    let sharpened = rig.present_at(rig.now + REFINE_AFTER).unwrap();
    assert!((sharpened.scale - 1.0).abs() < f64::EPSILON);
    rig.settle();
    rig.assert_shows(&rig.frame(with_video(29)));
}
