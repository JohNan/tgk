//! Presenter unit tests verified against the reference terminal model.

use std::time::{Duration, Instant};

use tgk_core::{AlphaMode, CellPos, CellSize, FrameBuffer, FrameHandle, GridSize, PixelFormat};
use tgk_protocol::model::{Area, Geometry as ModelGeometry, InMemory, Media, MediaError, Model};
use tgk_protocol::parser::Parser;
use tgk_protocol::reply::Reply;

use super::*;
use crate::test_rng::Rng;
use crate::transport::memory::MemoryStore;

/// Shared memory and files kept in memory, and zlib, as a terminal on this machine has them.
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

impl Rig {
    /// A surface of 20×6 cells at column 2, row 1 of a 40×12 terminal, with 4×2-cell tiles.
    pub(crate) fn new(transport: Transport) -> Self {
        Self::with(
            transport,
            Geometry {
                origin: CellPos::new(2, 1),
                cells: GridSize::new(20, 6),
                cell: CELL,
            },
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
        self.now = now;
        self.batch.clear();
        let sent = self.presenter.present(&mut self.batch, self.now).unwrap();
        if let Some(sent) = &sent {
            tgk_protocol::sequence::query_device_attributes(&mut self.batch);
            // The model reads the batch at once: written as soon as it is sent.
            self.presenter.on_written(sent.seq, self.now);
        }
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
        self.model.feed(&self.batch);
        let replies = self.model.take_replies();
        let mut fences = 0;
        let mut errors = Vec::new();
        self.parser
            .advance(&replies, |token| match Reply::parse(&token) {
                Some(Reply::DeviceAttributes(_)) => fences += 1,
                Some(Reply::Graphics(reply)) => errors.push(reply),
                other => panic!("unexpected reply {other:?}"),
            });
        for reply in errors {
            self.errors.push(format!("{reply:?}"));
            self.presenter.on_error(&reply);
        }
        assert_eq!(fences, usize::from(fence.is_some()), "one fence per frame");
        if let Some(seq) = fence {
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

    /// Shows `frame`, as [`Rig::show`] does, and asserts that the model then shows it exactly,
    /// as [`Rig::assert_shows`] does.
    #[track_caller]
    pub(crate) fn show_exactly(&mut self, frame: FrameBuffer) -> Option<Sent> {
        let (expected, size) = (straight(&frame), frame.size());
        let sent = self.show(frame);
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
fn colors_are_converted_for_terminals_that_read_display_p3() {
    for transport in [Transport::SharedMemory, Transport::Inline] {
        let mut rig = Rig::with(
            transport,
            Geometry {
                origin: CellPos::new(2, 1),
                cells: GridSize::new(20, 6),
                cell: CELL,
            },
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
            rig.assert_shows_pixels(&expected, size);
            if red == 255 {
                if transport == Transport::Inline {
                    assert_eq!(rig.commands()[0].0, 'f', "a patch");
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

#[test]
fn inline_frames_are_compressed_rgb_then_patched() {
    let mut rig = Rig::new(Transport::Inline);
    let frame = rig.frame(pattern(1));
    rig.show(frame);
    rig.assert_shows(&rig.frame(pattern(1)));
    let first = rig.commands();
    assert_eq!(first.len(), 1);
    assert!(
        String::from_utf8_lossy(&rig.batch).contains("f=24"),
        "opaque frames go as RGB"
    );

    // A small change is a patch of the same image.
    let changed = |x: u32, y: u32| {
        if x < 3 && y < 3 {
            [1, 2, 3, 255]
        } else {
            pattern(1)(x, y)
        }
    };
    let sent = rig.show(rig.frame(changed)).unwrap();
    assert_eq!(rig.commands(), [('f', first[0].1)]);
    assert_eq!(
        sent.pixels,
        32 * 32,
        "one block, as large as a 32-pixel tile"
    );
    rig.assert_shows(&rig.frame(changed));

    // Translucency needs RGBA: a new image under the other id, and the old one deleted.
    let translucent = |x: u32, y: u32| {
        if x == 0 && y == 0 {
            [0, 0, 64, 128]
        } else {
            pattern(1)(x, y)
        }
    };
    rig.show(rig.frame(translucent));
    let commands = rig.commands();
    assert_eq!(commands.len(), 2);
    assert_eq!(commands[0].0, 'T');
    assert_ne!(commands[0].1, first[0].1);
    assert_eq!(commands[1], ('d', first[0].1));
    rig.assert_shows(&rig.frame(translucent));
}

#[test]
fn coalesced_frames_refine_the_damage_of_both() {
    let mut rig = Rig::new(Transport::Inline);
    let frame = rig.frame(pattern(1));
    rig.show(frame);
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
    rig.assert_shows(&rig.frame(both));
    assert_eq!(rig.commands().len(), 2, "two patches");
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

/// A terminal behind a link of `throughput` bytes a second with an overhead of `overhead`
/// per frame, on a virtual clock: each frame's fence is answered when its payload has crossed
/// the link, after the frames before it.
pub(crate) struct Link {
    throughput: f64,
    overhead: Duration,
    free_at: Instant,
    /// Frames in flight: their sequence numbers and when their fences are answered.
    fences: std::collections::VecDeque<(u64, Instant)>,
}

impl Link {
    pub(crate) fn new(throughput: f64, overhead: Duration, now: Instant) -> Self {
        Self {
            throughput,
            overhead,
            free_at: now,
            fences: std::collections::VecDeque::new(),
        }
    }

    #[expect(clippy::cast_precision_loss, reason = "test sizes")]
    fn send(&mut self, sent: &Sent, now: Instant) {
        let transfer = Duration::from_secs_f64(sent.payload as f64 / self.throughput);
        self.free_at = self.free_at.max(now) + transfer;
        self.fences
            .push_back((sent.seq, self.free_at + self.overhead));
    }
}

/// What a run on a [`Link`] did.
#[derive(Debug, Default)]
pub(crate) struct Run {
    /// Every frame sent: when, and at what scale.
    pub(crate) sent: Vec<(Duration, f64)>,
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
        while let Some(&(seq, at)) = link.fences.front() {
            if at > now {
                break;
            }
            link.fences.pop_front();
            rig.presenter.on_fence(seq, at);
        }
        if rig.presenter.next_present(now).is_some_and(|at| at <= now) {
            rig.batch.clear();
            if let Some(sent) = rig.presenter.present(&mut rig.batch, now).unwrap() {
                link.send(&sent, now);
                run.sent.push((now - start, sent.scale));
                rig.deliver(None);
            }
        }
        // On to the next event.
        let mut next = start + end;
        if now < start + motion {
            next = next.min(next_frame);
        }
        if let Some(&(_, at)) = link.fences.front() {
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
    let geometry = Geometry {
        origin: CellPos::new(2, 1),
        cells: GridSize::new(20, 6),
        cell: CELL,
    };
    Rig::with(
        transport,
        geometry,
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
    // A full frame of 160×96 RGB, 46 KB that does not compress, takes 46 ms on this link:
    // nearly three frame intervals.
    let mut rig = scaling(Transport::Inline);
    let mut link = Link::new(1e6, Duration::from_micros(300), rig.now);
    let motion = Duration::from_secs(2);
    let run = run_motion(&mut rig, &mut link, motion, Duration::from_millis(2600));

    let fps = run.fps(Duration::from_millis(500), motion);
    assert!(fps >= 55.0, "{fps} fps while scaled: {:?}", run.sent);
    // 0.5 is the largest scale whose frames fit: 11.5 KB take 11.8 ms of the 16.7.
    let settled: Vec<f64> = run
        .sent
        .iter()
        .filter(|(at, _)| (Duration::from_millis(500)..motion).contains(at))
        .map(|&(_, scale)| scale)
        .collect();
    assert!(
        settled.iter().all(|&scale| (scale - 0.5).abs() < 1e-9),
        "{settled:?}"
    );
    // The link not known at first, frames start at the lowest scale and probe up a rung a
    // frame to full resolution, then settle where they fit, and never move from there until
    // the refinement: the first change, four up, one down and one to the refinement.
    let probe: Vec<f64> = run.sent.iter().take(6).map(|&(_, scale)| scale).collect();
    assert_eq!(probe, [0.35, 0.5, 0.7, 0.85, 1.0, 0.5], "{:?}", run.sent);
    assert_eq!(rig.presenter.scale_changes(), 7, "{:?}", run.sent);

    // Motion stopped with the last frame, shown at about 2 s: a full-resolution frame follows
    // within 150 ms, and the picture is exact.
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
    assert_eq!(
        run.sent.last(),
        Some(refinement),
        "nothing after the refinement"
    );
    rig.assert_shows(&rig.frame(pattern(120)));
    // Scaling changes what is sent, never the surface's geometry, which input is mapped by.
    assert_eq!(rig.presenter.geometry().size(), PixelSize::new(160, 96));
}

#[test]
fn without_dynamic_resolution_the_frame_rate_drops_instead() {
    let mut rig = Rig::new(Transport::Inline);
    let mut link = Link::new(1e6, Duration::from_micros(300), rig.now);
    let motion = Duration::from_secs(1);
    let run = run_motion(&mut rig, &mut link, motion, Duration::from_millis(1300));
    assert!(
        run.sent
            .iter()
            .all(|&(_, scale)| (scale - 1.0).abs() < f64::EPSILON)
    );
    // Frames of 46 KB, compressed by about a third, cross this link at about 30 a second.
    let fps = run.fps(Duration::from_millis(200), motion);
    assert!((20.0..40.0).contains(&fps), "{fps}");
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
    let mut link = Link::new(1e6, Duration::from_micros(300), rig.now);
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

/// The zlib level an inline surface chooses, and the compression ratio it has seen, after
/// five frames drawn by `draw`, given each frame's number, crossed a link of `throughput`
/// bytes a second: enough for predictions.
fn compression_after<D>(throughput: f64, draw: impl Fn(u32) -> D) -> (u8, f64)
where
    D: Fn(u32, u32) -> [u8; 4],
{
    // At full resolution: downscaling would smooth the noise.
    let mut rig = Rig::new(Transport::Inline);
    assert_eq!(rig.presenter.compression_level(), FAST_COMPRESSION);
    let mut link = Link::new(throughput, Duration::from_micros(300), rig.now);
    for number in 0..5 {
        rig.presenter
            .submit(FrameHandle::owned(rig.frame(draw(number))));
        let now = rig.now + Duration::from_millis(400);
        rig.batch.clear();
        let sent = rig.presenter.present(&mut rig.batch, now).unwrap().unwrap();
        link.send(&sent, now);
        let (seq, at) = link.fences.pop_front().unwrap();
        rig.presenter.on_fence(seq, at);
        rig.deliver(None);
        rig.now = now;
    }
    (
        rig.presenter.compression_level(),
        rig.presenter.estimates().compression(),
    )
}

#[test]
fn inline_data_is_compressed_harder_over_a_slow_link() {
    // Flat pictures compress well: over a link of 100 kB/s, the slower level pays.
    let flat = |number: u32| {
        let shade = u8::try_from(number).unwrap() + 0x40;
        move |_, _| [shade, 0x50, 0x60, 0xff]
    };
    let (level, ratio) = compression_after(100e3, flat);
    assert!(ratio < 0.1, "{ratio}");
    assert_eq!(level, SMALL_COMPRESSION);
    // Over a fast link, or for data that does not compress, the fastest level stays.
    assert_eq!(compression_after(100e6, flat).0, FAST_COMPRESSION);
    let noise = |number: u32| {
        move |x: u32, y: u32| {
            // Seeded by the pixel's place and the frame's number.
            let seed = u64::from(number) << 40 | u64::from(y) << 20 | u64::from(x);
            let [b, g, r, ..] = Rng::new(seed).next_u64().to_le_bytes();
            [b, g, r, 0xff]
        }
    };
    let (level, ratio) = compression_after(100e3, noise);
    assert!(ratio > 0.9, "{ratio}");
    assert_eq!(level, FAST_COMPRESSION);
}
