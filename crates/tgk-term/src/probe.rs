//! Startup capability probe: sends a single query batch fenced by `DA1`.
//!
//! Graphics transport queries create real 1-pixel shared-memory and temporary file objects, which
//! also serve as a ground-truth locality test (only a terminal on the same machine can open them).
//! The terminal consumes the shared-memory object and temporary file on read, and the probe cleans
//! up anything left behind.
//!
//! Over a slow link, a `DA1` reply from a previous program can still be in flight and looks
//! identical to our own. To avoid stopping early, the `DA1` fence only counts once the terminal
//! has answered at least one other query from this probe.
//!
//! Terminals without in-place image updates tend to ignore those commands silently instead of
//! returning an error. The probe exercises each command on tiny undisplayed images and deletes
//! them in the same batch.
//!
//! Inside tmux, tmux answers the initial batch directly and drops unwrapped graphics commands. When
//! tmux is detected, the probe sends a second batch wrapped in tmux passthrough (`DCS tmux; ... ST`)
//! fenced by a wrapped `DA1` so replies from the outer terminal arrive in order. If passthrough is
//! disabled, the outer batch times out cleanly.

use std::collections::hash_map::RandomState;
use std::fs::{self, DirBuilder, OpenOptions};
use std::hash::BuildHasher;
use std::io::{self, Write as _};
use std::num::NonZeroU32;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rustix::fs::Mode;
use rustix::shm;
use tgk_core::{CellSize, ColorScheme, PixelSize, Rgba8};
use tgk_protocol::kitty::{
    Action, Compose, Delete, FeatureQuery, FrameEdit, ImageId, Medium, Pixels, Query, Quiet,
    TEMPORARY_FILE_MARKER, Transmit,
};
use tgk_protocol::reply::{
    CellPoints, ColorSlot, GraphicsReply, ModeState, Reply, TerminalVersion,
};
use tgk_protocol::sequence::{self, DecMode, Framing, KeyboardFlags};

use crate::capabilities::{
    Capabilities, Environment, Graphics, ImageUpdates, KeyboardSupport, PROBED_MODES, ProbeReport,
    Tmux, Transport,
};
use crate::event::TermEvent;
use crate::input::Decoder;
use crate::tty::{Tty, WindowSize};

const PIXEL: [u8; 3] = [0, 0, 0];

/// One black pixel as a PNG file with a one-color palette.
const PNG_PIXEL: [u8; 82] = [
    0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, // signature
    0x00, 0x00, 0x00, 0x0d, b'I', b'H', b'D', b'R', 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01,
    0x08, 0x03, 0x00, 0x00, 0x00, 0x28, 0xcb, 0x34, 0xbb, // 1×1, 8-bit, palette
    0x00, 0x00, 0x00, 0x03, b'P', b'L', b'T', b'E', 0x00, 0x00, 0x00, 0xa7, 0x7a, 0x3d, 0xda, 0x00,
    0x00, 0x00, 0x0a, b'I', b'D', b'A', b'T', 0x78, 0xda, 0x63, 0x60, 0x00, 0x00, 0x00, 0x02, 0x00,
    0x01, 0xe5, 0x27, 0xde, 0xfc, // filter 0, index 0
    0x00, 0x00, 0x00, 0x00, b'I', b'E', b'N', b'D', 0xae, 0x42, 0x60, 0x82,
];

const INLINE: u32 = 0;
const SHARED_MEMORY: u32 = 1;
const TEMP_FILE: u32 = 2;
const FILE: u32 = 3;
const DISPLAY_FEATURES: u32 = 4;
const FRAME_FEATURES: u32 = 5;
const PNG: u32 = 6;
const EDITS: u32 = 7;
const COPIES: u32 = 8;

/// Runs the startup capability probe and returns discovered [`Capabilities`] plus any unrelated
/// input events (such as keys typed while probing) to deliver once the input thread starts.
pub(crate) fn run(
    tty: &Tty,
    timeout: Duration,
    decoder: &mut Decoder,
) -> (Capabilities, Vec<TermEvent>) {
    let base = base_id();
    let objects = Objects::create();
    let environment = Environment::current();
    let mut batch = Vec::with_capacity(1024);
    write_queries(&mut batch, base, &objects);

    let started = Instant::now();
    let mut answers = Answers::to(base, environment.tmux);
    let mut pending = Vec::new();
    // Some terminals reply to DECXCPR with a plain CPR, which otherwise looks like legacy F3.
    decoder.await_cursor_reports(1);
    if write_all(tty, &batch).is_ok() {
        answers.read(tty, started + timeout, decoder, &mut pending);
        if answers.is_tmux() {
            // The initial graphics queries were swallowed by tmux, so the probe objects are still intact.
            let mut outer = Answers::to(base, false);
            batch.clear();
            write_outer_queries(&mut batch, base, &objects, answers.cell_size.is_none());
            if write_all(tty, &batch).is_ok() {
                // Give the outer terminal a fresh timeout; it may be much farther away than tmux.
                outer.read(tty, Instant::now() + timeout, decoder, &mut pending);
            }
            answers.outer = Some(Box::new(outer));
        }
    }
    decoder.forget_cursor_reports();
    let duration = started.elapsed();
    objects.remove();

    let capabilities = answers.into_capabilities(
        &objects,
        tty.window_size().ok(),
        environment,
        ProbeReport {
            tty: tty.source(),
            duration,
        },
    );
    (capabilities, pending)
}

/// Picks a randomized base image id with a non-zero high byte and headroom for the probe offsets.
fn base_id() -> NonZeroU32 {
    let random = RandomState::new().hash_one(std::process::id());
    let low = u32::try_from(random & 0xffff_fff0).unwrap_or(0);
    NonZeroU32::MIN.saturating_add((low | 0x0100_0000) - 1)
}

fn image_id(base: NonZeroU32, offset: u32) -> ImageId {
    ImageId::from_nonzero(base.saturating_add(offset))
}

fn write_queries(out: &mut Vec<u8>, base: NonZeroU32, objects: &Objects) {
    // Query current keyboard flags, push ALL to see what the terminal accepts, query again, then pop.
    sequence::query_keyboard_flags(out);
    sequence::push_keyboard_flags(out, KeyboardFlags::ALL);
    sequence::query_keyboard_flags(out);
    sequence::pop_keyboard_flags(out, 1);
    write_graphics_queries(out, base, objects, Framing::Direct);
    for (mode, _) in PROBED_MODES {
        sequence::query_mode(out, mode);
    }
    sequence::query_cell_pixels(out);
    sequence::query_text_area_pixels(out);
    // Sent ahead of XTVERSION: replies arrive in order, so even if the probe times out, knowing
    // the terminal is iTerm2 means its scale has arrived too.
    sequence::query_cell_points(out);
    sequence::query_foreground(out);
    sequence::query_background(out);
    sequence::query_version(out);
    sequence::query_color_scheme(out);
    sequence::query_cursor_position(out);
    sequence::query_device_attributes(out);
}

fn write_graphics_queries(
    out: &mut Vec<u8>,
    base: NonZeroU32,
    objects: &Objects,
    framing: Framing,
) {
    let query = |out: &mut Vec<u8>, offset, medium| {
        Query::new(image_id(base, offset), Pixels::rgb(1, 1, medium))
            .framing(framing)
            .encode(out);
    };
    query(out, INLINE, Medium::Inline(&PIXEL));
    if let Ok(name) = &objects.shared_memory {
        query(out, SHARED_MEMORY, Medium::SharedMemory { name, size: 3 });
    }
    if let Ok(files) = &objects.files {
        query(
            out,
            TEMP_FILE,
            Medium::TempFile {
                path: files.temp_file.as_os_str().as_bytes(),
                size: Some(3),
            },
        );
        query(
            out,
            FILE,
            Medium::File {
                path: files.file.as_os_str().as_bytes(),
                size: Some(3),
            },
        );
    }
    // Terminals without animation support answer only the first query.
    FeatureQuery::new(image_id(base, DISPLAY_FEATURES), Action::TransmitAndDisplay)
        .with(b'f', 100)
        .with(b'N', 1)
        .with(b'U', 1)
        .framing(framing)
        .encode(out);
    FeatureQuery::new(image_id(base, FRAME_FEATURES), Action::Frame)
        .with(b'r', 1)
        .with(b'X', 1)
        .framing(framing)
        .encode(out);
    write_update_queries(out, base, framing);
}

/// Tests PNG uploads and in-place image updates on undisplayed 1×2 images, then deletes them.
/// Setup and cleanup commands are silenced so only the tested commands produce replies.
fn write_update_queries(out: &mut Vec<u8>, base: NonZeroU32, framing: Framing) {
    let png = Pixels::png(Medium::Inline(&PNG_PIXEL));
    let pixel = Pixels::rgb(1, 1, Medium::Inline(&PIXEL));
    Query::new(image_id(base, PNG), png)
        .framing(framing)
        .encode(out);
    for offset in [EDITS, COPIES] {
        let pixels = Pixels::rgb(1, 2, Medium::Inline(&[0; 6]));
        Transmit::new(image_id(base, offset), pixels)
            .quiet(Quiet::Silent)
            .framing(framing)
            .encode(out);
    }
    for pixels in [pixel, png] {
        FrameEdit::root(image_id(base, EDITS), pixels, 0, 1)
            .framing(framing)
            .encode(out);
    }
    // Add a second frame copied from the first, then test copying a pixel between them.
    let (first, second) = (NonZeroU32::MIN, NonZeroU32::MIN.saturating_add(1));
    FrameEdit::new(image_id(base, COPIES), pixel)
        .base(first)
        .quiet(Quiet::Silent)
        .framing(framing)
        .encode(out);
    Compose::new(image_id(base, COPIES), first, second)
        .size(1, 1)
        .to(0, 1)
        .overwrite()
        .framing(framing)
        .encode(out);
    for offset in [EDITS, COPIES] {
        Delete::image(image_id(base, offset))
            .free()
            .quiet(Quiet::Silent)
            .framing(framing)
            .encode(out);
    }
}

/// Builds the tmux-passthrough batch for the outer terminal, fenced by a wrapped `DA1`.
fn write_outer_queries(out: &mut Vec<u8>, base: NonZeroU32, objects: &Objects, cell_size: bool) {
    write_graphics_queries(out, base, objects, Framing::Tmux);
    Framing::Tmux.write(out, sequence::query_version);
    if cell_size {
        Framing::Tmux.write(out, sequence::query_cell_pixels);
    }
    Framing::Tmux.write(out, sequence::query_device_attributes);
}

fn write_all(tty: &Tty, bytes: &[u8]) -> io::Result<()> {
    let mut file = fs::File::from(tty.duplicate()?);
    file.write_all(bytes)?;
    file.flush()
}

/// The objects the transport queries load.
#[derive(Debug)]
struct Objects {
    /// The shared-memory object's name, or why it could not be made.
    shared_memory: Result<String, String>,
    /// The files, or why they could not be made.
    files: Result<Files, String>,
}

#[derive(Debug)]
struct Files {
    /// A private directory whose path contains `tty-graphics-protocol`, as terminals require
    /// of temporary files they delete.
    directory: PathBuf,
    temp_file: PathBuf,
    file: PathBuf,
}

impl Objects {
    fn create() -> Self {
        let random = RandomState::new().hash_one(Instant::now());
        Self {
            shared_memory: create_shared_memory(random).map_err(|error| error.to_string()),
            files: create_files(random).map_err(|error| error.to_string()),
        }
    }

    /// Removes what the terminal did not.
    fn remove(&self) {
        if let Ok(name) = &self.shared_memory {
            // The terminal unlinks objects it reads; not finding it is the usual case.
            let _ = shm::unlink(name.as_str());
        }
        if let Ok(files) = &self.files {
            let _ = fs::remove_file(&files.temp_file);
            let _ = fs::remove_file(&files.file);
            let _ = fs::remove_dir(&files.directory);
        }
    }
}

/// Creates a 3-byte zero-filled shared-memory object (one black RGB pixel) with a unique name
/// within macOS's 31-byte `shm_open` limit.
fn create_shared_memory(random: u64) -> io::Result<String> {
    let name = format!(
        "/tgk{}{}",
        base36(u64::from(std::process::id())),
        base36(random)
    );
    let fd = shm::open(
        name.as_str(),
        shm::OFlags::CREATE | shm::OFlags::EXCL | shm::OFlags::RDWR,
        Mode::RUSR | Mode::WUSR,
    )?;
    if let Err(error) = rustix::fs::ftruncate(&fd, 3) {
        let _ = shm::unlink(name.as_str());
        return Err(error.into());
    }
    Ok(name)
}

fn create_files(random: u64) -> io::Result<Files> {
    let directory = std::env::temp_dir().join(format!(
        "tgk-{}-{}-{TEMPORARY_FILE_MARKER}",
        std::process::id(),
        base36(random)
    ));
    DirBuilder::new().mode(0o700).create(&directory)?;
    let files = Files {
        temp_file: directory.join("probe"),
        file: directory.join("probe-file"),
        directory,
    };
    let result = write_pixel(&files.temp_file).and_then(|()| write_pixel(&files.file));
    if let Err(error) = result {
        let _ = fs::remove_file(&files.temp_file);
        let _ = fs::remove_dir(&files.directory);
        return Err(error);
    }
    Ok(files)
}

fn write_pixel(path: &Path) -> io::Result<()> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?
        .write_all(&PIXEL)
}

/// `value` in base 36, lower case.
fn base36(mut value: u64) -> String {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut digits = Vec::new();
    loop {
        digits.push(DIGITS[usize::try_from(value % 36).unwrap_or(0)]);
        value /= 36;
        if value == 0 {
            break;
        }
    }
    digits.reverse();
    String::from_utf8(digits).unwrap_or_default()
}

/// The answers collected so far.
#[derive(Debug)]
struct Answers {
    /// First image ID allocated to this probe.
    base: NonZeroU32,
    /// Whether the environment indicates we are inside tmux.
    tmux: bool,
    graphics: Vec<GraphicsReply>,
    /// Whether we saw graphics replies from an earlier program.
    late_graphics: bool,
    modes: Vec<(DecMode, ModeState)>,
    /// The keyboard flags reported: those in effect, then those accepted.
    keyboard: Vec<KeyboardFlags>,
    cell_size: Option<CellSize>,
    text_area: Option<PixelSize>,
    cell_points: Option<CellPoints>,
    foreground: Option<Rgba8>,
    background: Option<Rgba8>,
    color_scheme: Option<ColorScheme>,
    version: Option<TerminalVersion>,
    /// DECXCPR was answered with the extended report.
    extended_cursor_reports: bool,
    attributes: Option<tgk_protocol::reply::DeviceAttributes>,
    /// `DA1` reply that arrived before any other probe reply (either a stale reply from an
    /// earlier program, or the only reply from a minimal terminal).
    early_attributes: Option<tgk_protocol::reply::DeviceAttributes>,
    /// The answers of the terminal outside tmux, when the terminal is tmux.
    outer: Option<Box<Answers>>,
}

impl Answers {
    fn to(base: NonZeroU32, tmux: bool) -> Self {
        Self {
            base,
            tmux,
            graphics: Vec::new(),
            late_graphics: false,
            modes: Vec::new(),
            keyboard: Vec::new(),
            cell_size: None,
            text_area: None,
            cell_points: None,
            foreground: None,
            background: None,
            color_scheme: None,
            version: None,
            extended_cursor_reports: false,
            attributes: None,
            early_attributes: None,
            outer: None,
        }
    }

    /// Returns `true` if `reply` belongs to one of this probe's own graphics commands.
    fn is_own(&self, reply: &GraphicsReply) -> bool {
        let ids = image_id(self.base, 0)..=image_id(self.base, COPIES);
        reply.image.is_some_and(|image| ids.contains(&image))
    }

    /// Whether the terminal that answered is tmux: it says so, or, when it does not name
    /// itself, the environment says so and no graphics query was answered.
    fn is_tmux(&self) -> bool {
        match &self.version {
            Some(version) => version.name.eq_ignore_ascii_case("tmux"),
            None => self.tmux && self.graphics.is_empty(),
        }
    }

    /// Returns `true` once the terminal has started answering this probe instead of an earlier
    /// program.
    ///
    /// Any probe reply counts except `DA1`, cursor reports, and status reports (which an earlier
    /// program may also have left in flight). If we saw late graphics replies from an earlier
    /// program, it may have been another probe, so we require a reply to one of our own graphics
    /// IDs before trusting `DA1`. Tmux is the exception: it drops our unwrapped graphics queries
    /// even when late replies arrive from the outer terminal, so other replies still count.
    fn has_begun(&self) -> bool {
        if self.late_graphics && !self.is_tmux() {
            return !self.graphics.is_empty();
        }
        !(self.graphics.is_empty() && self.modes.is_empty() && self.keyboard.is_empty())
            || self.cell_size.is_some()
            || self.text_area.is_some()
            || self.foreground.is_some()
            || self.background.is_some()
            || self.version.is_some()
    }

    /// Reads until the DA1 answer arrives or `deadline` passes, keeping everything that is
    /// not a reply in `pending`.
    fn read(
        &mut self,
        tty: &Tty,
        deadline: Instant,
        decoder: &mut Decoder,
        pending: &mut Vec<TermEvent>,
    ) {
        let mut buf = [0; 4096];
        while self.attributes.is_none() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let count = if remaining.is_zero() {
                None
            } else {
                match tty.read_timeout(&mut buf, remaining) {
                    Ok(count) => Some(count),
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => Some(0),
                    Err(_) => None,
                }
            };
            let Some(count) = count else {
                // No other replies arrived, so treat the early DA1 as this terminal's own.
                self.attributes = self.early_attributes.take();
                return;
            };
            decoder.feed(&buf[..count], |event| self.record(event, pending));
        }
    }

    fn record(&mut self, event: TermEvent, pending: &mut Vec<TermEvent>) {
        // Answers after DA1 are not the probe's.
        if self.attributes.is_some() {
            pending.push(event);
            return;
        }
        let reply = match event {
            TermEvent::Reply(reply) => reply,
            TermEvent::ColorScheme(scheme) => {
                self.color_scheme = Some(scheme);
                return;
            }
            other => {
                pending.push(other);
                return;
            }
        };
        match reply {
            Reply::Graphics(graphics) if self.is_own(&graphics) => self.graphics.push(graphics),
            Reply::Graphics(_) => self.late_graphics = true,
            Reply::DeviceAttributes(attributes) if self.has_begun() => {
                self.attributes = Some(attributes);
            }
            Reply::DeviceAttributes(attributes) => self.early_attributes = Some(attributes),
            Reply::Mode(report) => {
                if let Some(mode) = report.dec_mode() {
                    self.modes.push((mode, report.state));
                }
            }
            Reply::KeyboardFlags(flags) => self.keyboard.push(flags),
            Reply::CellPixels { width, height } if width > 0 && height > 0 => {
                self.cell_size = Some(CellSize::new(width, height));
            }
            Reply::TextAreaPixels { width, height } if width > 0 && height > 0 => {
                self.text_area = Some(PixelSize::new(width, height));
            }
            Reply::CellPoints(points) => self.cell_points = Some(points),
            Reply::Color(color) => {
                let [r, g, b] = color.color.to_rgb8();
                match color.slot {
                    ColorSlot::Foreground => self.foreground = Some(Rgba8::opaque(r, g, b)),
                    ColorSlot::Background => self.background = Some(Rgba8::opaque(r, g, b)),
                    _ => {}
                }
            }
            Reply::Version(version) => self.version = Some(version),
            // A key read as a plain report must not undo an extended one.
            Reply::CursorPosition { extended, .. } => self.extended_cursor_reports |= extended,
            // Other replies answer someone else's queries.
            other => pending.push(TermEvent::Reply(other)),
        }
    }

    fn into_capabilities(
        self,
        objects: &Objects,
        window: Option<WindowSize>,
        environment: Environment,
        probe: ProbeReport,
    ) -> Capabilities {
        // Inside tmux, the graphics are the outer terminal's, if it answered.
        let tmux = self.outer.as_deref().map(|outer| Tmux {
            passthrough: outer.attributes.is_some(),
            outer: outer.version.clone(),
        });
        let graphics_answers = self.outer.as_deref().unwrap_or(&self);
        let complete = graphics_answers.attributes.is_some();
        let answer = |offset: u32| {
            graphics_answers
                .graphics
                .iter()
                .find(|reply| reply.image == Some(image_id(self.base, offset)))
        };
        let transport = |offset: u32, not_tried: Option<&String>| {
            if let Some(reason) = not_tried {
                return Transport::NotTried(reason.clone());
            }
            match answer(offset) {
                Some(reply) => match &reply.outcome {
                    Ok(()) => Transport::Works,
                    Err(error) => Transport::Failed(error.to_string()),
                },
                None if complete => Transport::NoReply,
                None => Transport::Unknown,
            }
        };
        let accepted = |offset: u32| answer(offset).is_some_and(|reply| reply.outcome.is_ok());
        // We send two edits to the same image ID (raw RGB, then PNG) and match replies in order.
        let mut edits = graphics_answers
            .graphics
            .iter()
            .filter(|reply| reply.image == Some(image_id(self.base, EDITS)))
            .map(|reply| reply.outcome.is_ok());
        let updates = ImageUpdates {
            png: accepted(PNG),
            edits: edits.next().unwrap_or(false),
            png_edits: edits.next().unwrap_or(false),
            copies: accepted(COPIES),
        };
        let graphics = Graphics {
            inline: transport(INLINE, None),
            shared_memory: transport(SHARED_MEMORY, objects.shared_memory.as_ref().err()),
            temp_file: transport(TEMP_FILE, objects.files.as_ref().err()),
            file: transport(FILE, objects.files.as_ref().err()),
            updates,
            features: [DISPLAY_FEATURES, FRAME_FEATURES]
                .into_iter()
                .filter_map(|offset| answer(offset)?.feature.clone())
                .collect(),
        };
        let modes = PROBED_MODES
            .iter()
            .map(|(mode, _)| {
                let state = self
                    .modes
                    .iter()
                    .rfind(|(reported, _)| reported == mode)
                    .map(|(_, state)| *state);
                (*mode, state)
            })
            .collect();
        Capabilities {
            version: self.version,
            device_attributes: self.attributes,
            graphics,
            modes,
            // Take the last pair in case earlier replies belonged to a previous probe.
            keyboard: match self.keyboard[..] {
                [.., current, supported] => Some(KeyboardSupport { supported, current }),
                [current] => Some(KeyboardSupport {
                    supported: current,
                    current,
                }),
                [] => None,
            },
            extended_cursor_reports: self.extended_cursor_reports,
            window,
            cell_size: self
                .cell_size
                .or_else(|| self.outer.as_ref().and_then(|outer| outer.cell_size)),
            text_area: self.text_area,
            cell_points: self.cell_points,
            foreground: self.foreground,
            background: self.background,
            color_scheme: self.color_scheme,
            tmux,
            environment,
            probe,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Base image ID used by probe tests.
    const BASE: NonZeroU32 = NonZeroU32::new(0x0100_0000).unwrap();
    use crate::tty::TtySource;
    use tgk_core::GridSize;

    fn unanswered() -> Answers {
        Answers::to(BASE, false)
    }

    #[test]
    fn base_ids_leave_room_and_have_a_high_byte() {
        for _ in 0..100 {
            let base = base_id().get();
            assert!(base >> 24 != 0);
            assert!(base.checked_add(COPIES).is_some());
            assert_eq!(base & 0xf, 0);
        }
    }

    #[test]
    fn base_36() {
        assert_eq!(base36(0), "0");
        assert_eq!(base36(35), "z");
        assert_eq!(base36(36), "10");
        assert_eq!(base36(u64::MAX), "3w5e11264sgsf");
        // The longest shared-memory name fits macOS's limit of 31 bytes with a margin.
        let longest = format!("/tgk{}{}", base36(u64::from(u32::MAX)), base36(u64::MAX));
        assert!(longest.len() <= 30, "{longest}");
    }

    #[test]
    fn probe_objects_are_private_and_removed() {
        let objects = Objects::create();
        let files = objects
            .files
            .as_ref()
            .expect("files in the temporary directory");
        assert!(
            files
                .directory
                .to_string_lossy()
                .contains(TEMPORARY_FILE_MARKER)
        );
        let mode = |path: &Path| {
            use std::os::unix::fs::PermissionsExt;
            fs::metadata(path).unwrap().permissions().mode() & 0o777
        };
        assert_eq!(mode(&files.directory), 0o700);
        assert_eq!(mode(&files.temp_file), 0o600);
        assert_eq!(fs::read(&files.file).unwrap(), PIXEL);
        let name = objects
            .shared_memory
            .as_ref()
            .expect("a shared-memory object")
            .clone();
        assert!(name.len() <= 30);
        objects.remove();
        assert!(!files.directory.exists());
        assert!(shm::open(name.as_str(), shm::OFlags::RDONLY, Mode::empty()).is_err());
    }

    #[test]
    fn the_query_batch_is_well_formed() {
        let objects = Objects::create();
        let mut batch = Vec::new();
        write_queries(&mut batch, NonZeroU32::new(0x0100_0000).unwrap(), &objects);
        objects.remove();
        let mut tokens = 0;
        let mut parser = tgk_protocol::parser::Parser::new();
        parser.advance(&batch, |_| tokens += 1);
        // Keyboard flags (query, push, query, pop), six graphics queries, nine image-update
        // commands, seven modes, two sizes, iTerm2's cell size, two colors, version, color scheme,
        // cursor position, and DA1.
        assert_eq!(
            tokens,
            4 + 6 + 9 + PROBED_MODES.len() + 2 + 1 + 2 + 1 + 1 + 1 + 1
        );
        assert_eq!(parser.stats().malformed, 0);
        assert!(batch.ends_with(b"\x1b[?996n\x1b[?6n\x1b[c"));
    }

    #[test]
    fn the_batch_for_outside_tmux_is_wrapped_and_fenced() {
        let objects = Objects::create();
        for cell_size in [false, true] {
            let mut batch = Vec::new();
            write_outer_queries(&mut batch, BASE, &objects, cell_size);
            let mut wrapped = Vec::new();
            let mut parser = tgk_protocol::parser::Parser::new();
            parser.advance(&batch, |token| match token {
                tgk_protocol::parser::Token::Dcs(dcs) => {
                    wrapped.push(dcs.tmux_passthrough().expect("passthrough").to_vec());
                }
                other => panic!("{other:?}"),
            });
            // Six graphics queries, nine image-update commands, XTVERSION, optional cell size,
            // and DA1 last.
            assert_eq!(wrapped.len(), 6 + 9 + 1 + usize::from(cell_size) + 1);
            assert!(wrapped[0].starts_with(b"\x1b_Ga=q,"));
            assert_eq!(wrapped[15], b"\x1b[>q");
            assert_eq!(wrapped.last().unwrap(), b"\x1b[c");
            assert_eq!(
                wrapped.iter().any(|sequence| sequence == b"\x1b[16t"),
                cell_size
            );
        }
        objects.remove();
    }

    #[test]
    fn tmux_is_known_by_name_or_by_its_variable() {
        let named = |name: &str, variable| Answers {
            version: Some(TerminalVersion {
                name: name.into(),
                version: None,
            }),
            ..Answers::to(BASE, variable)
        };
        assert!(named("tmux", false).is_tmux());
        // A terminal started from a shell inside tmux inherits its variable.
        assert!(!named("kitty", true).is_tmux());
        assert!(Answers::to(BASE, true).is_tmux());
        assert!(!Answers::to(BASE, false).is_tmux());
        let mut answered = Answers::to(BASE, true);
        let mut feed = |id: u32| {
            let answer = format!("\x1b_Gi={id};OK\x1b\\");
            Decoder::new().feed(answer.as_bytes(), |event| {
                answered.record(event, &mut Vec::new());
            });
            answered.is_tmux()
        };
        assert!(
            feed(7),
            "late graphics reply from the outer terminal should not hide tmux"
        );
        assert!(
            !feed(BASE.get()),
            "a reply to our own graphics query means we are not talking to tmux"
        );
    }

    #[test]
    fn answers_through_tmux_are_the_outer_terminals() {
        let id = |offset| image_id(BASE, offset).get();
        let objects = Objects {
            shared_memory: Ok("/x".into()),
            files: Err("no temporary directory".into()),
        };
        let feed = |answers: &mut Answers, replies: &str| {
            let mut decoder = Decoder::new();
            decoder.feed(replies.as_bytes(), |event| {
                answers.record(event, &mut Vec::new());
            });
        };
        let report = || ProbeReport {
            tty: TtySource::StandardStream,
            duration: Duration::from_millis(9),
        };
        // tmux 3.8 as measured inside Ghostty: no keyboard flags, no graphics.
        let tmux = "\x1b[?2026;2$y\x1b[?1016;0$y\x1b[6;34;16t\x1b[4;986;1600t\
                    \x1b]11;rgb:2828/2c2c/3434\x1b\\\x1bP>|tmux 3.8\x1b\\\x1b[?997;2n\x1b[?1;2;4c";
        let mut answers = unanswered();
        feed(&mut answers, tmux);
        let mut outer = unanswered();
        feed(
            &mut outer,
            &format!(
                "\x1b_Gi={};OK\x1b\\\x1b_Gi={};OK\x1b\\\x1bP>|ghostty 1.4.0\x1b\\\x1b[?62;22;52c",
                id(INLINE),
                id(SHARED_MEMORY),
            ),
        );
        answers.outer = Some(Box::new(outer));
        let capabilities =
            answers.into_capabilities(&objects, None, Environment::default(), report());
        assert_eq!(
            capabilities.tmux,
            Some(Tmux {
                passthrough: true,
                outer: Some(TerminalVersion {
                    name: "ghostty".into(),
                    version: Some("1.4.0".into()),
                }),
            })
        );
        assert!(capabilities.is_complete());
        assert!(capabilities.graphics.inline.works() && capabilities.graphics.is_local());
        assert!(
            !capabilities.extended_cursor_reports,
            "tmux answers no DECXCPR"
        );
        assert_eq!(capabilities.framing(), Framing::Tmux);
        assert_eq!(
            capabilities
                .graphics_terminal()
                .map(ToString::to_string)
                .as_deref(),
            Some("ghostty 1.4.0")
        );
        assert_eq!(capabilities.cell_size, Some(CellSize::new(16, 34)));
        assert_eq!(
            capabilities.mode(DecMode::SYNCHRONIZED_OUTPUT),
            Some(ModeState::Reset)
        );

        // Without passthrough nothing comes back from outside.
        let mut answers = unanswered();
        feed(&mut answers, tmux);
        answers.outer = Some(Box::new(unanswered()));
        let capabilities =
            answers.into_capabilities(&objects, None, Environment::default(), report());
        assert_eq!(
            capabilities.tmux,
            Some(Tmux {
                passthrough: false,
                outer: None
            })
        );
        assert!(capabilities.is_complete(), "tmux itself answered");
        assert!(!capabilities.graphics.is_supported());
        assert_eq!(capabilities.framing(), Framing::Direct);
        assert_eq!(capabilities.graphics_terminal(), None);
    }

    #[test]
    fn updates_are_supported_if_each_is_acknowledged() {
        let updates = |replies: &[(u32, &str)]| {
            let mut answers = unanswered();
            let mut decoder = Decoder::new();
            for &(offset, reply) in replies {
                let id = image_id(BASE, offset).get();
                decoder.feed(format!("\x1b_Gi={id}{reply}\x1b\\").as_bytes(), |event| {
                    answers.record(event, &mut Vec::new());
                });
            }
            let objects = Objects {
                shared_memory: Err(String::new()),
                files: Err(String::new()),
            };
            let report = ProbeReport {
                tty: TtySource::StandardStream,
                duration: Duration::ZERO,
            };
            answers
                .into_capabilities(&objects, None, Environment::default(), report)
                .graphics
                .updates
        };
        let all = [
            (PNG, ";OK"),
            (EDITS, ",r=1;OK"),
            (EDITS, ",r=1;OK"),
            (COPIES, ";OK"),
        ];
        assert_eq!(updates(&all), ImageUpdates::ALL);
        // iTerm2 3.7.9 ignored image-update commands silently; 3.7.10 refuses them with an error.
        let only_png = ImageUpdates {
            png: true,
            ..ImageUpdates::default()
        };
        assert_eq!(updates(&all[..1]), only_png);
        let refused = [
            (PNG, ";OK"),
            (EDITS, ",r=1;EINVAL:Animation is not supported"),
            (EDITS, ",r=1;EINVAL:Animation is not supported"),
            (COPIES, ";EINVAL:Animation is not supported"),
        ];
        assert_eq!(updates(&refused), only_png);
        // Raw pixel edits supported, with PNG edits either refused or silently ignored.
        let raw_edits = ImageUpdates {
            edits: true,
            ..ImageUpdates::default()
        };
        let raw_only = [(EDITS, ",r=1;OK"), (EDITS, ",r=1;EINVAL:format")];
        assert_eq!(updates(&raw_only), raw_edits);
        assert_eq!(updates(&raw_only[..1]), raw_edits);
    }

    #[test]
    fn answers_become_capabilities() {
        let id = |offset| image_id(BASE, offset).get();
        let objects = Objects {
            shared_memory: Ok("/x".into()),
            files: Err("no temporary directory".into()),
        };
        let mut answers = unanswered();
        let mut pending = Vec::new();
        let mut decoder = Decoder::new();
        // kitty's answers, with a key typed during the probe and one after it.
        let replies = format!(
            "\x1b[?0u\x1b[?31u\x1b_Gi={};OK\x1b\\\x1b_Gi={};EBADF:Failed to read image file\x1b\\a\
             \x1b[?2026;2$y\x1b[6;34;16t\x1b[4;1904;3200t\x1b]11;rgb:1d1d/1f1f/2121\x1b\\\
             \x1bP>|kitty(0.51.1)\x1b\\\x1b[?997;1n\x1b_Gi={},e=f,r=1,X=1;OK\x1b\\\x1b[?5;1R\
             \x1b[?62;22c\x1b[A",
            id(INLINE),
            id(SHARED_MEMORY),
            id(FRAME_FEATURES),
        );
        decoder.feed(replies.as_bytes(), |event| {
            answers.record(event, &mut pending);
        });
        assert_eq!(pending.len(), 2);
        let window = WindowSize {
            grid: GridSize::new(200, 56),
            pixels: None,
        };
        let report = ProbeReport {
            tty: TtySource::StandardStream,
            duration: Duration::from_millis(4),
        };
        let capabilities =
            answers.into_capabilities(&objects, Some(window), Environment::default(), report);
        assert!(capabilities.is_complete());
        assert!(capabilities.graphics.inline.works());
        assert!(matches!(
            &capabilities.graphics.shared_memory,
            Transport::Failed(error) if error.starts_with("EBADF")
        ));
        assert!(matches!(
            capabilities.graphics.temp_file,
            Transport::NotTried(_)
        ));
        let [frames] = &capabilities.graphics.features[..] else {
            panic!("{:?}", capabilities.graphics.features);
        };
        assert!(frames.action == Action::Frame && frames.supports(b'X', "1"));
        assert_eq!(
            capabilities.mode(DecMode::SYNCHRONIZED_OUTPUT),
            Some(ModeState::Reset)
        );
        assert_eq!(capabilities.mode(DecMode::IN_BAND_RESIZE), None);
        assert_eq!(
            capabilities.keyboard,
            Some(KeyboardSupport {
                supported: KeyboardFlags::from_bits(31),
                current: KeyboardFlags::NONE,
            })
        );
        assert!(capabilities.extended_cursor_reports);
        assert_eq!(capabilities.cell_size, Some(CellSize::new(16, 34)));
        assert_eq!(capabilities.text_area, Some(PixelSize::new(3200, 1904)));
        assert_eq!(
            capabilities.background,
            Some(Rgba8::opaque(0x1d, 0x1f, 0x21))
        );
        assert_eq!(capabilities.color_scheme, Some(ColorScheme::Dark));
        assert_eq!(capabilities.window, Some(window));
        assert_eq!(
            capabilities
                .version
                .as_ref()
                .map(ToString::to_string)
                .as_deref(),
            Some("kitty 0.51.1")
        );
    }

    #[test]
    fn iterm2_answers_in_points() {
        // iTerm2 3.7.9 replies on a Retina display with 7×17-point cells.
        let mut answers = unanswered();
        let mut pending = Vec::new();
        let mut decoder = Decoder::new();
        decoder.feed(
            b"\x1b[6;17;7t\x1b]1337;ReportCellSize=17.0;7.0;2.0\x1b\\\
              \x1bP>|iTerm2 3.7.9\x1b\\\x1b[?64;1;2;4;6;17;18;21;22;52c",
            |event| answers.record(event, &mut pending),
        );
        assert!(pending.is_empty(), "{pending:?}");
        assert_eq!(answers.cell_size, Some(CellSize::new(7, 17)));
        assert_eq!(
            answers.cell_points,
            Some(CellPoints {
                width: 700,
                height: 1700,
                scale: 200,
            })
        );
    }

    #[test]
    fn a_plain_answer_to_decxcpr_is_no_key() {
        // A terminal that answers DECXCPR as CPR, with the cursor on the first row, where the
        // report reads like F3: the probe awaits it, and learns that the terminal has no
        // extended reports.
        let mut answers = unanswered();
        let mut pending = Vec::new();
        let mut decoder = Decoder::new();
        decoder.await_cursor_reports(1);
        decoder.feed(b"\x1b[6;34;16t\x1b[1;1R\x1b[?62;22c", |event| {
            answers.record(event, &mut pending);
        });
        assert!(pending.is_empty(), "{pending:?}");
        assert!(answers.attributes.is_some());
        assert!(!answers.extended_cursor_reports);
    }

    #[test]
    fn a_key_read_as_a_plain_report_leaves_the_extended_answer() {
        // Shift+F3 in the legacy encoding, pressed after the terminal answered DECXCPR, while
        // the probe still awaits a plain report.
        let mut answers = unanswered();
        let mut decoder = Decoder::new();
        decoder.await_cursor_reports(1);
        decoder.feed(b"\x1b[?5;1;1R\x1b[1;2R\x1b[?62;22c", |event| {
            answers.record(event, &mut Vec::new());
        });
        assert!(answers.extended_cursor_reports);
    }

    #[test]
    fn answers_to_an_earlier_program_do_not_end_the_probe() {
        let mut answers = unanswered();
        let mut decoder = Decoder::new();
        let mut feed = |answers: &mut Answers, replies: &[u8]| {
            decoder.feed(replies, |event| answers.record(event, &mut Vec::new()));
        };
        // Stale DA1 fences and a status reply left in flight by a previous program.
        feed(&mut answers, b"\x1b[?62;22;52c\x1b[?62;22;52c\x1b[0n");
        assert!(answers.attributes.is_none());
        feed(
            &mut answers,
            b"\x1b[?0u\x1b[?31u\x1bP>|ghostty 1.4.0\x1b\\\x1b[?62;22;52c",
        );
        assert!(answers.attributes.is_some() && answers.version.is_some());

        // Stale DA1 and graphics replies from an earlier program.
        let mut answers = unanswered();
        feed(
            &mut answers,
            b"\x1b[?62;22;52c\x1b_Gi=98;OK\x1b\\\x1b[?62;22;52c",
        );
        assert!(answers.attributes.is_none());
        // Remaining replies from an earlier probe that had already read its first keyboard reply.
        feed(
            &mut answers,
            b"\x1b[?31u\x1b_Gi=99;OK\x1b\\\x1b[?2026;1$y\x1bP>|ghostty 1.4.0\x1b\\\x1b[?62;22;52c",
        );
        assert!(answers.attributes.is_none());
        let own = format!("\x1b[?0u\x1b[?31u\x1b_Gi={BASE};OK\x1b\\\x1b[?2026;2$y\x1b[?62;22;52c");
        feed(&mut answers, own.as_bytes());
        assert!(answers.attributes.is_some());
        assert_eq!(answers.graphics.len(), 1);
        let objects = Objects {
            shared_memory: Err(String::new()),
            files: Err(String::new()),
        };
        let report = ProbeReport {
            tty: TtySource::StandardStream,
            duration: Duration::ZERO,
        };
        let environment = Environment::default();
        let capabilities = answers.into_capabilities(&objects, None, environment, report);
        let keyboard = capabilities.keyboard.expect("both reports");
        assert_eq!(keyboard.supported, KeyboardFlags::ALL);
        assert_eq!(keyboard.current.bits(), 0);
        assert_eq!(
            capabilities.mode(DecMode::SYNCHRONIZED_OUTPUT),
            Some(ModeState::Reset)
        );
    }

    #[test]
    fn inside_tmux_late_graphics_answers_hold_up_nothing() {
        // tmux forwards late graphics replies from the outer terminal while answering all
        // non-graphics queries itself.
        let rest = b"\x1b_Gi=98;OK\x1b\\\x1b[?2026;2$y\x1bP>|tmux 3.8\x1b\\\x1b[?1;2;4c";
        for (variable, unnamed) in [(true, false), (false, false), (true, true)] {
            let mut answers = Answers::to(BASE, variable);
            let mut replies = rest.to_vec();
            if unnamed {
                // Simulate older tmux versions that do not reply to XTVERSION.
                let name = b"\x1bP>|tmux 3.8\x1b\\";
                let at = replies.windows(name.len()).position(|part| part == name);
                replies.drain(at.unwrap()..at.unwrap() + name.len());
            }
            Decoder::new().feed(&replies, |event| answers.record(event, &mut Vec::new()));
            assert!(answers.attributes.is_some(), "{variable}, {unnamed}");
            assert!(answers.is_tmux());
        }
    }

    #[test]
    fn a_terminal_that_answers_only_da1_is_complete() {
        let (input, output) = crate::tty::pipe().unwrap();
        rustix::io::write(&output, b"\x1b[?6c").unwrap();
        let tty = Tty::from_fd(input);
        let mut answers = unanswered();
        let deadline = Instant::now() + Duration::from_millis(50);
        answers.read(&tty, deadline, &mut Decoder::new(), &mut Vec::new());
        assert!(answers.attributes.is_some());
        drop(output);
    }

    #[test]
    fn reading_stops_at_the_end_of_the_input() {
        let (input, output) = crate::tty::pipe().unwrap();
        drop(output);
        let tty = Tty::from_fd(input);
        let started = Instant::now();
        let mut pending = Vec::new();
        unanswered().read(
            &tty,
            Instant::now() + Duration::from_secs(10),
            &mut Decoder::new(),
            &mut pending,
        );
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(pending.is_empty());
    }

    #[test]
    fn a_silent_terminal_leaves_everything_unknown() {
        let objects = Objects {
            shared_memory: Ok("/x".into()),
            files: Ok(Files {
                directory: "/nonexistent".into(),
                temp_file: "/nonexistent/a".into(),
                file: "/nonexistent/b".into(),
            }),
        };
        let report = ProbeReport {
            tty: TtySource::DevTty,
            duration: Duration::from_millis(500),
        };
        let capabilities =
            unanswered().into_capabilities(&objects, None, Environment::default(), report);
        assert!(!capabilities.is_complete());
        for (_, transport) in capabilities.graphics.transports() {
            assert_eq!(*transport, Transport::Unknown);
        }
        assert!(capabilities.modes.iter().all(|(_, state)| state.is_none()));
        assert_eq!(capabilities.keyboard, None);
    }
}
