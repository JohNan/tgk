//! Startup capability probe: sends a single query batch fenced by `DA1`.
//!
//! Graphics transport queries create real 1-pixel shared-memory and temporary file objects, which
//! also serve as a ground-truth locality test (only a terminal on the same machine can open them).
//! The terminal consumes the shared-memory object and temporary file on read, and the probe cleans
//! up anything left behind.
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
    Action, FeatureQuery, ImageId, Medium, Pixels, Query, TEMPORARY_FILE_MARKER,
};
use tgk_protocol::reply::{
    CellPoints, ColorSlot, GraphicsReply, ModeState, Reply, TerminalVersion,
};
use tgk_protocol::sequence::{self, DecMode, Framing, KeyboardFlags};

use crate::capabilities::{
    Capabilities, Environment, Graphics, KeyboardSupport, PROBED_MODES, ProbeReport, Tmux,
    Transport,
};
use crate::event::TermEvent;
use crate::input::Decoder;
use crate::tty::{Tty, WindowSize};

const PIXEL: [u8; 3] = [0, 0, 0];

const INLINE: u32 = 0;
const SHARED_MEMORY: u32 = 1;
const TEMP_FILE: u32 = 2;
const FILE: u32 = 3;
const FEATURES: u32 = 4;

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
    let deadline = started + timeout;
    let mut answers = Answers::default();
    let mut pending = Vec::new();
    // Some terminals reply to DECXCPR with a plain CPR, which otherwise looks like legacy F3.
    decoder.await_cursor_reports(1);
    if write_all(tty, &batch).is_ok() {
        answers.read(tty, deadline, decoder, &mut pending);
        if answers.is_tmux(&environment) {
            // The initial graphics queries were swallowed by tmux, so the probe objects are still intact.
            let mut outer = Answers::default();
            batch.clear();
            write_outer_queries(&mut batch, base, &objects, answers.cell_size.is_none());
            if write_all(tty, &batch).is_ok() {
                outer.read(tty, deadline, decoder, &mut pending);
            }
            answers.outer = Some(Box::new(outer));
        }
    }
    decoder.forget_cursor_reports();
    let duration = started.elapsed();
    objects.remove();

    let capabilities = answers.into_capabilities(
        base,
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

/// Picks a randomized base image id with a non-zero high byte and headroom for the 5 probe offsets.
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
    FeatureQuery::new(image_id(base, FEATURES), Action::Frame)
        .with(b'r', 1)
        .with(b'X', 1)
        .framing(framing)
        .encode(out);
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
#[derive(Debug, Default)]
struct Answers {
    graphics: Vec<GraphicsReply>,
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
    /// The answers of the terminal outside tmux, when the terminal is tmux.
    outer: Option<Box<Answers>>,
}

impl Answers {
    /// Whether the terminal that answered is tmux: it says so, or, when it does not name
    /// itself, the environment says so and no graphics query was answered.
    fn is_tmux(&self, environment: &Environment) -> bool {
        match &self.version {
            Some(version) => version.name.eq_ignore_ascii_case("tmux"),
            None => environment.tmux && self.graphics.is_empty(),
        }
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
            if remaining.is_zero() {
                return;
            }
            let count = match tty.read_timeout(&mut buf, remaining) {
                Ok(count) => count,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => 0,
                Err(_) => return,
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
            Reply::Graphics(graphics) => self.graphics.push(graphics),
            Reply::DeviceAttributes(attributes) => self.attributes = Some(attributes),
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
        base: NonZeroU32,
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
                .find(|reply| reply.image == Some(image_id(base, offset)))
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
        let graphics = Graphics {
            inline: transport(INLINE, None),
            shared_memory: transport(SHARED_MEMORY, objects.shared_memory.as_ref().err()),
            temp_file: transport(TEMP_FILE, objects.files.as_ref().err()),
            file: transport(FILE, objects.files.as_ref().err()),
            features: answer(FEATURES).and_then(|reply| reply.feature.clone()),
        };
        let modes = PROBED_MODES
            .iter()
            .map(|(mode, _)| {
                let state = self
                    .modes
                    .iter()
                    .find(|(reported, _)| reported == mode)
                    .map(|(_, state)| *state);
                (*mode, state)
            })
            .collect();
        Capabilities {
            version: self.version,
            device_attributes: self.attributes,
            graphics,
            modes,
            keyboard: match self.keyboard[..] {
                [current, supported, ..] => Some(KeyboardSupport { supported, current }),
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
    use crate::tty::TtySource;
    use tgk_core::GridSize;

    #[test]
    fn base_ids_leave_room_and_have_a_high_byte() {
        for _ in 0..100 {
            let base = base_id().get();
            assert!(base >> 24 != 0);
            assert!(base.checked_add(FEATURES).is_some());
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
        // Keyboard flags (query, push, query, pop), five graphics queries, seven modes, two
        // sizes, iTerm2's cell size, two colors, version, color scheme, cursor position and DA1.
        assert_eq!(
            tokens,
            4 + 5 + PROBED_MODES.len() + 2 + 1 + 2 + 1 + 1 + 1 + 1
        );
        assert_eq!(parser.stats().malformed, 0);
        assert!(batch.ends_with(b"\x1b[?996n\x1b[?6n\x1b[c"));
    }

    #[test]
    fn the_batch_for_outside_tmux_is_wrapped_and_fenced() {
        let objects = Objects::create();
        let base = NonZeroU32::new(0x0100_0000).unwrap();
        for cell_size in [false, true] {
            let mut batch = Vec::new();
            write_outer_queries(&mut batch, base, &objects, cell_size);
            let mut wrapped = Vec::new();
            let mut parser = tgk_protocol::parser::Parser::new();
            parser.advance(&batch, |token| match token {
                tgk_protocol::parser::Token::Dcs(dcs) => {
                    wrapped.push(dcs.tmux_passthrough().expect("passthrough").to_vec());
                }
                other => panic!("{other:?}"),
            });
            // Five graphics queries, XTVERSION, the cell size if asked, and DA1 last.
            assert_eq!(wrapped.len(), 5 + 1 + usize::from(cell_size) + 1);
            assert!(wrapped[0].starts_with(b"\x1b_Ga=q,"));
            assert_eq!(wrapped[5], b"\x1b[>q");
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
        let tmux = Environment::from_vars(|name| {
            (name == "TMUX").then(|| "/tmp/tmux-501/default,1,0".into())
        });
        let named = |name: &str| Answers {
            version: Some(TerminalVersion {
                name: name.into(),
                version: None,
            }),
            ..Answers::default()
        };
        assert!(named("tmux").is_tmux(&Environment::default()));
        // A terminal started from a shell inside tmux inherits its variable.
        assert!(!named("kitty").is_tmux(&tmux));
        assert!(Answers::default().is_tmux(&tmux));
        assert!(!Answers::default().is_tmux(&Environment::default()));
        let mut answered = Answers::default();
        let mut decoder = Decoder::new();
        decoder.feed(b"\x1b_Gi=7;OK\x1b\\", |event| {
            answered.record(event, &mut Vec::new());
        });
        assert!(!answered.is_tmux(&tmux), "a graphics answer is no tmux's");
    }

    #[test]
    fn answers_through_tmux_are_the_outer_terminals() {
        let base = NonZeroU32::new(0x0100_0000).unwrap();
        let id = |offset| image_id(base, offset).get();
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
        let mut answers = Answers::default();
        feed(&mut answers, tmux);
        let mut outer = Answers::default();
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
            answers.into_capabilities(base, &objects, None, Environment::default(), report());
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
        let mut answers = Answers::default();
        feed(&mut answers, tmux);
        answers.outer = Some(Box::default());
        let capabilities =
            answers.into_capabilities(base, &objects, None, Environment::default(), report());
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
    fn answers_become_capabilities() {
        let base = NonZeroU32::new(0x0100_0000).unwrap();
        let id = |offset| image_id(base, offset).get();
        let objects = Objects {
            shared_memory: Ok("/x".into()),
            files: Err("no temporary directory".into()),
        };
        let mut answers = Answers::default();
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
            id(FEATURES),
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
            answers.into_capabilities(base, &objects, Some(window), Environment::default(), report);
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
        assert!(
            capabilities
                .graphics
                .features
                .as_ref()
                .is_some_and(|features| features.supports(b'X', "1"))
        );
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
        let mut answers = Answers::default();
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
        let mut answers = Answers::default();
        let mut pending = Vec::new();
        let mut decoder = Decoder::new();
        decoder.await_cursor_reports(1);
        decoder.feed(b"\x1b[1;1R\x1b[?62;22c", |event| {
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
        let mut answers = Answers::default();
        let mut decoder = Decoder::new();
        decoder.await_cursor_reports(1);
        decoder.feed(b"\x1b[?5;1;1R\x1b[1;2R\x1b[?62;22c", |event| {
            answers.record(event, &mut Vec::new());
        });
        assert!(answers.extended_cursor_reports);
    }

    #[test]
    fn reading_stops_at_the_end_of_the_input() {
        let (input, output) = crate::tty::pipe().unwrap();
        drop(output);
        let tty = Tty::from_fd(input);
        let started = Instant::now();
        let mut pending = Vec::new();
        Answers::default().read(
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
        let base = NonZeroU32::new(0x0100_0000).unwrap();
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
        let capabilities = Answers::default().into_capabilities(
            base,
            &objects,
            None,
            Environment::default(),
            report,
        );
        assert!(!capabilities.is_complete());
        for (_, transport) in capabilities.graphics.transports() {
            assert_eq!(*transport, Transport::Unknown);
        }
        assert!(capabilities.modes.iter().all(|(_, state)| state.is_none()));
        assert_eq!(capabilities.keyboard, None);
    }
}
