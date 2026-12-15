//! Scripted terminal emulator backing [`Harness`](super::Harness).

use std::fmt::Write as _;
use std::fs;
use std::io::Write as _;
use std::path::Path;

use rustix::fs::Mode;
use rustix::shm;
use tgk_core::{CellSize, ColorScheme, GridSize};
use tgk_protocol::base64;
use tgk_protocol::kitty::TEMPORARY_FILE_MARKER;
use tgk_protocol::parser::{Csi, Limits, Osc, Parser, Terminator, Token, decimal};
use tgk_protocol::sequence::{DecMode, KeyboardFlags};

use super::profile::{ErrorStyle, GraphicsProfile, Profile};

/// A terminal that answers queries.
#[derive(Debug)]
pub(super) struct Emulator {
    parser: Parser,
    terminal: Scripted,
}

/// Device pixels per point assumed for profiles that report in points (2× Retina).
const RETINA_SCALE: u32 = 2;

/// How large a sequence a scripted terminal reads: any graphics command a test sends in one
/// piece.
const LIMITS: Limits = Limits {
    params: 256,
    string: 16 * 1024 * 1024,
};

/// The terminal's state and answers: everything but reading the stream.
#[derive(Debug)]
struct Scripted {
    profile: Profile,
    grid: GridSize,
    /// DEC private modes currently set.
    set_modes: Vec<DecMode>,
    /// The kitty keyboard protocol's flag stack.
    keyboard: Vec<KeyboardFlags>,
    /// The cursor, zero-based column and row, as text, line feeds and cursor movement move it,
    /// for cursor position reports.
    cursor: (u16, u16),
    /// The terminal outside tmux, which gets what sequences wrapped for passthrough hold.
    outer: Option<Box<Emulator>>,
}

impl Emulator {
    pub(super) fn new(profile: Profile, grid: GridSize) -> Self {
        let outer = profile
            .passthrough
            .as_deref()
            .map(|outer| Box::new(Self::new(outer.clone(), grid)));
        Self {
            parser: Parser::with_limits(LIMITS),
            terminal: Scripted {
                profile,
                grid,
                set_modes: Vec::new(),
                keyboard: Vec::new(),
                cursor: (0, 0),
                outer,
            },
        }
    }

    /// Reads `bytes` the program wrote, appending the terminal's answers to `replies`.
    pub(super) fn output(&mut self, bytes: &[u8], replies: &mut Vec<u8>) {
        let terminal = &mut self.terminal;
        self.parser
            .advance(bytes, |token| terminal.token(&token, replies));
    }

    /// The size of a cell, as the profile has it.
    pub(super) fn cell_size(&self) -> Option<CellSize> {
        self.terminal.profile.cell_size
    }

    /// The window changed size: sends an in-band report if the program asked for them.
    pub(super) fn resized(&mut self, grid: GridSize, replies: &mut Vec<u8>) {
        self.terminal.grid = grid;
        self.terminal.clamp_cursor();
        if self.terminal.set_modes.contains(&DecMode::IN_BAND_RESIZE) {
            self.terminal.resize_report(replies);
        }
    }
}

impl Scripted {
    fn token(&mut self, token: &Token<'_>, replies: &mut Vec<u8>) {
        self.answer(token, replies);
        self.clamp_cursor();
    }

    fn answer(&mut self, token: &Token<'_>, replies: &mut Vec<u8>) {
        match token {
            // Text moves the cursor right, without wrapping: what tests write fits.
            Token::Char(_) => self.cursor.0 = self.cursor.0.saturating_add(1),
            Token::Control(b'\r') => self.cursor.0 = 0,
            Token::Control(b'\n') => {
                // At the bottom, the screen scrolls and the cursor stays.
                self.cursor.1 = self.cursor.1.saturating_add(1);
            }
            Token::Csi(csi) => self.csi(csi, replies),
            Token::Osc(osc) => self.osc(osc, replies),
            Token::Apc(body) => {
                if let (Some(graphics), Some(command)) =
                    (self.profile.graphics, body.strip_prefix(b"G"))
                {
                    graphics_command(graphics, command, replies);
                }
            }
            Token::Dcs(dcs) => {
                if let (Some(outer), Some(body)) = (&mut self.outer, dcs.tmux_passthrough()) {
                    outer.output(body, replies);
                }
            }
            _ => {}
        }
    }

    fn csi(&mut self, csi: &Csi<'_>, replies: &mut Vec<u8>) {
        let first = csi.params.value(0);
        let count = || u16::try_from(first.unwrap_or(1).max(1)).unwrap_or(u16::MAX);
        match (csi.private, csi.intermediates, csi.final_byte) {
            (None, [], b'H' | b'f') => {
                let at = |index| {
                    let value = csi.params.value(index).unwrap_or(1).max(1) - 1;
                    u16::try_from(value).unwrap_or(u16::MAX)
                };
                self.cursor = (at(1), at(0));
            }
            (None, [], b'A') => self.cursor.1 = self.cursor.1.saturating_sub(count()),
            (None, [], b'B') => self.cursor.1 = self.cursor.1.saturating_add(count()),
            (None, [], b'C') => self.cursor.0 = self.cursor.0.saturating_add(count()),
            (None, [], b'D') => self.cursor.0 = self.cursor.0.saturating_sub(count()),
            (None, [], b'c') if first.unwrap_or(0) == 0 => {
                let _ = write!(replies, "\x1b[{}c", self.profile.device_attributes);
            }
            (Some(b'>'), [], b'q') => {
                if let Some(version) = self.profile.version {
                    let _ = write!(replies, "\x1bP>|{version}\x1b\\");
                }
            }
            (None, [], b't') => self.window_report(first, replies),
            (Some(b'?'), [b'$'], b'p') => {
                if let Some(mode) = first.and_then(|mode| u16::try_from(mode).ok()) {
                    let mode = DecMode::new(mode);
                    // DECRPM: 0 for not recognized, 1 for set, 2 for reset.
                    let state = match (
                        self.profile.recognizes(mode),
                        self.set_modes.contains(&mode),
                    ) {
                        (false, _) => 0,
                        (true, true) => 1,
                        (true, false) => 2,
                    };
                    let _ = write!(replies, "\x1b[?{};{state}$y", mode.number());
                }
            }
            (Some(b'?'), [], b'h' | b'l') => {
                let modes = csi.params.iter().filter_map(|param| param.value());
                for mode in modes.filter_map(|mode| u16::try_from(mode).ok()) {
                    self.set_mode(DecMode::new(mode), csi.final_byte == b'h', replies);
                }
            }
            (Some(b'?'), [], b'n') => match first {
                Some(996) => {
                    if let Some(scheme) = self.profile.color_scheme {
                        // 1 for dark, 2 for light.
                        let code = if scheme == ColorScheme::Dark { 1 } else { 2 };
                        let _ = write!(replies, "\x1b[?997;{code}n");
                    }
                }
                Some(998) if self.profile.recognizes(DecMode::VISIBILITY_REPORTS) => {
                    replies.extend_from_slice(b"\x1b[?999;1n");
                }
                Some(6) if self.profile.extended_cursor_reports => {
                    let (col, row) = self.cursor;
                    let _ = write!(replies, "\x1b[?{};{}R", row + 1, col + 1);
                }
                _ => {}
            },
            (None, [], b'n') => match first {
                Some(5) => replies.extend_from_slice(b"\x1b[0n"),
                Some(6) => {
                    let (col, row) = self.cursor;
                    let _ = write!(replies, "\x1b[{};{}R", row + 1, col + 1);
                }
                _ => {}
            },
            (Some(b'?'), [], b'u') => {
                if self.profile.keyboard.is_some() {
                    let flags = self.keyboard.last().copied().unwrap_or_default();
                    let _ = write!(replies, "\x1b[?{}u", flags.bits());
                }
            }
            (Some(b'>'), [], b'u') => {
                if let Some(supported) = self.profile.keyboard {
                    let asked = KeyboardFlags::from_bits(first.unwrap_or(0));
                    let granted = asked.bits() & supported.bits();
                    self.keyboard
                        .push(KeyboardFlags::from_bits(u32::from(granted)));
                }
            }
            (Some(b'<'), [], b'u') => {
                let count = usize::try_from(first.unwrap_or(1).max(1)).unwrap_or(usize::MAX);
                self.keyboard
                    .truncate(self.keyboard.len().saturating_sub(count));
            }
            _ => {}
        }
    }

    /// Keeps the cursor on the grid, as text, line feeds and cursor movement do.
    fn clamp_cursor(&mut self) {
        let (col, row) = &mut self.cursor;
        *col = (*col).min(self.grid.cols.saturating_sub(1));
        *row = (*row).min(self.grid.rows.saturating_sub(1));
    }

    fn set_mode(&mut self, mode: DecMode, on: bool, replies: &mut Vec<u8>) {
        if !self.profile.recognizes(mode) {
            return;
        }
        self.set_modes.retain(|&set| set != mode);
        if on {
            self.set_modes.push(mode);
            // Ghostty and kitty report the size as soon as reports are turned on.
            if mode == DecMode::IN_BAND_RESIZE {
                self.resize_report(replies);
            }
        }
    }

    /// Cell size as reported by the terminal (in points when `reports_points` is set).
    fn reported_cell(&self) -> Option<CellSize> {
        let scale = if self.profile.reports_points {
            RETINA_SCALE
        } else {
            1
        };
        self.profile
            .cell_size
            .map(|cell| CellSize::new(cell.width_px / scale, cell.height_px / scale))
    }

    fn window_report(&self, which: Option<u32>, replies: &mut Vec<u8>) {
        let grid = self.grid;
        match (which, self.reported_cell()) {
            (Some(14), Some(cell)) => {
                let area = grid.to_pixels(cell);
                let _ = write!(replies, "\x1b[4;{};{}t", area.height, area.width);
            }
            (Some(16), Some(cell)) => {
                let _ = write!(replies, "\x1b[6;{};{}t", cell.height_px, cell.width_px);
            }
            (Some(18), _) => {
                let _ = write!(replies, "\x1b[8;{};{}t", grid.rows, grid.cols);
            }
            _ => {}
        }
    }

    fn resize_report(&self, replies: &mut Vec<u8>) {
        let cell = self.profile.cell_size.unwrap_or(CellSize::new(8, 16));
        let (grid, area) = (self.grid, self.grid.to_pixels(cell));
        let _ = write!(
            replies,
            "\x1b[48;{};{};{};{}t",
            grid.rows, grid.cols, area.height, area.width
        );
    }

    fn osc(&self, osc: &Osc<'_>, replies: &mut Vec<u8>) {
        if osc.data == b"1337;ReportCellSize"
            && self.profile.reports_points
            && let Some(cell) = self.reported_cell()
        {
            // iTerm2 format: height;width;scale (height and width in points).
            let _ = write!(
                replies,
                "\x1b]1337;ReportCellSize={}.0;{}.0;{RETINA_SCALE}.0\x1b\\",
                cell.height_px, cell.width_px
            );
            return;
        }
        let color = match osc.data {
            b"10;?" => self.profile.foreground.map(|color| (10, color)),
            b"11;?" => self.profile.background.map(|color| (11, color)),
            _ => None,
        };
        if let Some((slot, color)) = color {
            // Ghostty's form: 16 bits per channel, lower case, the query's terminator.
            let wide = |channel: u8| u32::from(channel) * 257;
            let _ = write!(
                replies,
                "\x1b]{slot};rgb:{:04x}/{:04x}/{:04x}",
                wide(color.r),
                wide(color.g),
                wide(color.b)
            );
            replies.extend_from_slice(match osc.terminator {
                Terminator::St => b"\x1b\\",
                Terminator::Bel => b"\x07",
            });
        }
    }
}

/// Answers a graphics command: queries load pixels from the named medium, transmissions read
/// their object or file, and other commands with an ID are acknowledged unless they use an
/// unsupported image update (which is either refused or silently ignored).
fn graphics_command(profile: GraphicsProfile, command: &[u8], replies: &mut Vec<u8>) {
    let (control, payload) = match command.iter().position(|&byte| byte == b';') {
        Some(at) => (&command[..at], &command[at + 1..]),
        None => (command, &[][..]),
    };
    let keys: Vec<(u8, &[u8])> = control
        .split(|&byte| byte == b',')
        .filter_map(|pair| match pair {
            [key, b'=', value @ ..] => Some((*key, value)),
            _ => None,
        })
        .collect();
    let get = |key: u8| {
        keys.iter()
            .find(|(k, _)| *k == key)
            .map(|(_, value)| *value)
    };
    let Some(id) = get(b'i').and_then(decimal).filter(|&id| id != 0) else {
        return;
    };
    let quiet = get(b'q').and_then(decimal).unwrap_or(0);
    let action = get(b'a')
        .and_then(|value| value.first().copied())
        .unwrap_or(b't');
    let png = get(b'f').and_then(decimal) == Some(100);
    let updates = |action: u8| match action {
        b'f' if png => profile.updates.png_edits,
        b'f' | b'a' => profile.updates.edits,
        b'c' => profile.updates.copies,
        _ => true,
    };
    if !updates(action) && !profile.feature_queries {
        return;
    }
    let outcome = match action {
        b'f' | b'c' if !updates(action) => Err(NO_ANIMATION),
        b'q' => match get(b'e') {
            Some(asked) if profile.feature_queries => {
                // Omit unsupported actions and their keys from the reply.
                let supported = asked.first().is_some_and(|&asked| updates(asked));
                let mut echoed = String::new();
                for (key, value) in keys.iter().filter(|_| supported) {
                    if !matches!(key, b'a' | b'i' | b'I' | b'q' | b'm') {
                        let _ = write!(
                            echoed,
                            ",{}={}",
                            char::from(*key),
                            String::from_utf8_lossy(value)
                        );
                    }
                }
                if quiet == 0 {
                    let _ = write!(replies, "\x1b_Gi={id}{echoed};OK\x1b\\");
                }
                return;
            }
            _ => load(profile, &get, payload),
        },
        b'd' => return,
        b't' | b'T' | b'f' => receive(profile, &get, payload),
        _ => Ok(()),
    };
    let message = match outcome {
        Ok(()) if quiet == 0 => "OK".to_owned(),
        Err((code, ghostty, kitty)) if quiet < 2 => match profile.errors {
            ErrorStyle::Ghostty => format!("{code}: {ghostty}"),
            ErrorStyle::Kitty => format!("{code}:{kitty}"),
        },
        _ => return,
    };
    let _ = write!(replies, "\x1b_Gi={id};{message}\x1b\\");
}

/// An error as (code, Ghostty's message, kitty's message).
type LoadError = (&'static str, &'static str, &'static str);

const NO_ANIMATION: LoadError = (
    "EINVAL",
    "animation not supported",
    "Animation is not supported",
);
const UNREADABLE: LoadError = ("EBADF", "invalid data", "Failed to read image file");
const NO_DIMENSIONS: LoadError = ("EINVAL", "dimensions required", "Missing dimensions");
const WRONG_SIZE: LoadError = ("EINVAL", "invalid data", "Insufficient image data");
const NOT_NAMED: LoadError = (
    "EINVAL",
    "temporary file not named correctly",
    "temporary file not named correctly",
);

/// Loads the pixels a query names, consuming the source as a terminal does.
fn load<'a>(
    profile: GraphicsProfile,
    get: &impl Fn(u8) -> Option<&'a [u8]>,
    payload: &[u8],
) -> Result<(), LoadError> {
    let number = |key: u8| get(key).and_then(decimal);
    let medium = get(b't')
        .and_then(|value| value.first().copied())
        .unwrap_or(b'd');
    let bytes_per_pixel: u64 = match number(b'f').unwrap_or(32) {
        0 | 32 => 4,
        24 => 3,
        100 if profile.updates.png && medium == b'd' => {
            let mut file = Vec::new();
            base64::decode(payload, &mut file).map_err(|_| WRONG_SIZE)?;
            return if file.starts_with(b"\x89PNG\r\n\x1a\n") {
                Ok(())
            } else {
                Err(WRONG_SIZE)
            };
        }
        _ => return Err(WRONG_SIZE),
    };
    let width = number(b's').unwrap_or(0);
    let height = number(b'v').unwrap_or(0);
    if width == 0 || height == 0 {
        return Err(NO_DIMENSIONS);
    }
    let expected = usize::try_from(u64::from(width) * u64::from(height) * bytes_per_pixel)
        .map_err(|_| WRONG_SIZE)?;
    // The pixels themselves, or the name of what holds them.
    let mut decoded = Vec::new();
    base64::decode(payload, &mut decoded).map_err(|_| WRONG_SIZE)?;
    let offset = number(b'O').map_or(0, usize_from);
    let size = number(b'S').filter(|&size| size != 0).map(usize_from);
    let length = match medium {
        b'd' => decoded.len(),
        // Without S, a shared-memory object is read only as far as the pixels need, since
        // macOS rounds objects up to whole pages; a file to its end.
        b's' => read_range(
            open_source(profile, medium, &decoded)?,
            offset,
            size.or(Some(expected)),
        )?,
        _ => read_range(open_source(profile, medium, &decoded)?, offset, size)?,
    };
    if length == expected {
        Ok(())
    } else {
        Err(WRONG_SIZE)
    }
}

/// Reads the object or file a transmission names, consuming it as a terminal does. Its size
/// goes unchecked: compressed and PNG data do not reveal the size of the pixels.
fn receive<'a>(
    profile: GraphicsProfile,
    get: &impl Fn(u8) -> Option<&'a [u8]>,
    payload: &[u8],
) -> Result<(), LoadError> {
    let medium = get(b't')
        .and_then(|value| value.first().copied())
        .unwrap_or(b'd');
    if medium == b'd' {
        return Ok(());
    }
    let mut name = Vec::new();
    base64::decode(payload, &mut name).map_err(|_| UNREADABLE)?;
    open_source(profile, medium, &name).map(drop)
}

/// Opens the object or file `name` in `medium`, if it reaches the terminal, consuming it as a
/// terminal does, and returns its size.
fn open_source(profile: GraphicsProfile, medium: u8, name: &[u8]) -> Result<usize, LoadError> {
    match medium {
        b's' if profile.transports.shared_memory => read_shared_memory(name),
        b't' if profile.transports.temp_file => read_file(name, true, profile.errors),
        b'f' if profile.transports.file => read_file(name, false, profile.errors),
        _ => Err(UNREADABLE),
    }
}

/// How many bytes reading `size` of them, or the rest, from `offset` of `available` gets.
fn read_range(available: usize, offset: usize, size: Option<usize>) -> Result<usize, LoadError> {
    let rest = available.checked_sub(offset).ok_or(UNREADABLE)?;
    match size {
        Some(size) if size <= rest => Ok(size),
        Some(_) => Err(UNREADABLE),
        None => Ok(rest),
    }
}

/// Opens, measures and unlinks a shared-memory object, returning its size.
fn read_shared_memory(name: &[u8]) -> Result<usize, LoadError> {
    let name = std::str::from_utf8(name).map_err(|_| UNREADABLE)?;
    let fd = shm::open(name, shm::OFlags::RDONLY, Mode::empty()).map_err(|_| UNREADABLE)?;
    // Terminals unlink what they open, whatever happens next.
    let _ = shm::unlink(name);
    usize::try_from(rustix::fs::fstat(&fd).map_err(|_| UNREADABLE)?.st_size).map_err(|_| UNREADABLE)
}

/// Reads a file and returns its size, deleting it if `temporary` is true and the path contains
/// `TEMPORARY_FILE_MARKER`. Matches real terminal behavior: Ghostty rejects unmarked temp files,
/// whereas kitty reads them without deleting.
fn read_file(path: &[u8], temporary: bool, errors: ErrorStyle) -> Result<usize, LoadError> {
    let path = Path::new(std::str::from_utf8(path).map_err(|_| UNREADABLE)?);
    let named = path.to_string_lossy().contains(TEMPORARY_FILE_MARKER);
    if temporary && !named && errors == ErrorStyle::Ghostty {
        return Err(NOT_NAMED);
    }
    let data = fs::read(path).map_err(|_| UNREADABLE)?;
    if temporary && named {
        let _ = fs::remove_file(path);
    }
    Ok(data.len())
}

fn usize_from(value: u32) -> usize {
    usize::try_from(value).unwrap_or(usize::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answers(profile: Profile, output: &[u8]) -> Vec<u8> {
        let mut emulator = Emulator::new(profile, GridSize::new(80, 24));
        let mut replies = Vec::new();
        emulator.output(output, &mut replies);
        replies
    }

    #[test]
    fn answers_as_the_profile_says() {
        let replies = answers(
            Profile::ghostty(),
            b"\x1b[c\x1b[>q\x1b[16t\x1b[14t\x1b[18t\x1b[?2026$p\x1b[?7$p\x1b]11;?\x07",
        );
        assert_eq!(
            String::from_utf8_lossy(&replies),
            "\x1b[?62;22;52c\x1bP>|ghostty 1.4.0\x1b\\\x1b[6;34;16t\x1b[4;816;1280t\
             \x1b[8;24;80t\x1b[?2026;2$y\x1b[?7;0$y\x1b]11;rgb:2828/2c2c/3434\x07"
        );
        assert_eq!(answers(Profile::no_graphics(), b"\x1b[>q\x1b[16t"), b"");
        // iTerm2 3.7 answers CSI 14/16 t in points, while resize reports stay in device pixels.
        let mut emulator = Emulator::new(Profile::iterm2(), GridSize::new(80, 24));
        let mut replies = Vec::new();
        emulator.output(
            b"\x1b[16t\x1b[14t\x1b]1337;ReportCellSize\x1b\\\x1b[?2048h",
            &mut replies,
        );
        assert_eq!(
            String::from_utf8_lossy(&replies),
            "\x1b[6;17;7t\x1b[4;408;560t\x1b]1337;ReportCellSize=17.0;7.0;2.0\x1b\\\
             \x1b[48;24;80;816;1120t"
        );
    }

    #[test]
    fn modes_and_resize_reports() {
        let mut emulator = Emulator::new(Profile::ghostty(), GridSize::new(80, 24));
        let mut replies = Vec::new();
        emulator.output(b"\x1b[?2026;2048h\x1b[?2026$p", &mut replies);
        assert_eq!(replies, b"\x1b[48;24;80;816;1280t\x1b[?2026;1$y");
        replies.clear();
        emulator.resized(GridSize::new(100, 30), &mut replies);
        assert_eq!(replies, b"\x1b[48;30;100;1020;1600t");
    }

    #[test]
    fn reports_where_the_cursor_is() {
        let mut emulator = Emulator::new(Profile::ghostty(), GridSize::new(80, 24));
        let mut replies = Vec::new();
        emulator.output(
            b"ab\r\n\ncd\x1b[?6n\x1b[5;10H\x1b[2A\x1b[3C\x1b[6n",
            &mut replies,
        );
        assert_eq!(replies, b"\x1b[?3;3R\x1b[3;13R");
        // Line feeds at the bottom scroll, and a smaller window keeps the cursor on it.
        replies.clear();
        emulator.output(&[b'\n'; 40], &mut Vec::new());
        emulator.output(b"\x1b[?6n", &mut replies);
        assert_eq!(replies, b"\x1b[?24;13R");
        replies.clear();
        emulator.resized(GridSize::new(10, 5), &mut Vec::new());
        emulator.output(b"\x1b[?6n", &mut replies);
        assert_eq!(replies, b"\x1b[?5;10R");
    }

    #[test]
    fn tmux_answers_itself_and_passes_wrapped_sequences_through() {
        let plain = b"\x1b[c\x1b[>q\x1b[?6n\x1b[6n\x1b_Ga=q,i=1,s=1,v=1;AAAA/w==\x1b\\";
        let wrapped = b"\x1bPtmux;\x1b\x1b_Ga=q,i=2,s=1,v=1;AAAA/w==\x1b\x1b\\\x1b\\\
                        \x1bPtmux;\x1b\x1b[>q\x1b\\\x1bPtmux;\x1b\x1b[c\x1b\\";
        // tmux answers DA1, XTVERSION and the plain cursor report, not DECXCPR, and swallows
        // graphics commands.
        let tmux_answers = "\x1b[?1;2;4c\x1bP>|tmux 3.8\x1b\\\x1b[1;1R";
        let text = |bytes: Vec<u8>| String::from_utf8(bytes).unwrap();
        assert_eq!(text(answers(Profile::tmux(), plain)), tmux_answers);
        assert_eq!(text(answers(Profile::tmux(), wrapped)), "");
        let passing = Profile::tmux().passing_through_to(Profile::ghostty());
        assert_eq!(text(answers(passing.clone(), plain)), tmux_answers);
        assert_eq!(
            text(answers(passing, wrapped)),
            "\x1b_Gi=2;OK\x1b\\\x1bP>|ghostty 1.4.0\x1b\\\x1b[?62;22;52c"
        );
    }

    #[test]
    fn keeps_a_keyboard_flag_stack() {
        let replies = answers(
            Profile::kitty(),
            b"\x1b[?u\x1b[>31u\x1b[>1u\x1b[?u\x1b[<u\x1b[?u\x1b[<4000000000u\x1b[?u",
        );
        assert_eq!(replies, b"\x1b[?0u\x1b[?1u\x1b[?31u\x1b[?0u");
        assert_eq!(answers(Profile::tmux(), b"\x1b[>31u\x1b[?u"), b"");
    }

    #[test]
    fn graphics_queries_check_their_data() {
        let ghostty = |query: &[u8]| String::from_utf8(answers(Profile::ghostty(), query)).unwrap();
        // One RGBA pixel, inline.
        assert_eq!(
            ghostty(b"\x1b_Ga=q,i=1,s=1,v=1;AAAA/w==\x1b\\"),
            "\x1b_Gi=1;OK\x1b\\"
        );
        assert_eq!(
            ghostty(b"\x1b_Ga=q,i=1,f=0,s=1,v=1;AAAA/w==\x1b\\"),
            "\x1b_Gi=1;OK\x1b\\"
        );
        assert_eq!(
            ghostty(b"\x1b_Ga=q,i=2,s=1,v=1;AAAA\x1b\\"),
            "\x1b_Gi=2;EINVAL: invalid data\x1b\\"
        );
        assert_eq!(
            ghostty(b"\x1b_Ga=q,i=3,e=f\x1b\\"),
            "\x1b_Gi=3;EINVAL: dimensions required\x1b\\"
        );
        // Quiet levels, deletions, and commands without an id.
        assert_eq!(ghostty(b"\x1b_Ga=q,i=4,q=2,s=1,v=1;AAAA\x1b\\"), "");
        assert_eq!(
            ghostty(b"\x1b_Ga=d,i=5\x1b\\\x1b_Ga=q,s=1,v=1;AAAA\x1b\\"),
            ""
        );
        let kitty = String::from_utf8(answers(Profile::kitty(), b"\x1b_Ga=q,i=6,e=f,r=1\x1b\\"));
        assert_eq!(kitty.unwrap(), "\x1b_Gi=6,e=f,r=1;OK\x1b\\");
        let remote = answers(
            Profile::ghostty().over_ssh(),
            b"\x1b_Ga=q,i=7,t=f,s=1,v=1;L2E=\x1b\\",
        );
        assert_eq!(remote, b"\x1b_Gi=7;EBADF: invalid data\x1b\\");
    }

    #[test]
    fn updates_a_terminal_lacks_are_ignored_or_refused() {
        let commands =
            b"\x1b_Ga=t,i=1,s=1,v=1;AAAA/w==\x1b\\\x1b_Ga=f,i=1,r=1,s=1,v=1;AAAA/w==\x1b\\\
                         \x1b_Ga=f,i=1,r=1,f=100;iVBORw0KGgo=\x1b\\\x1b_Ga=c,i=1,r=1,c=2\x1b\\\
                         \x1b_Ga=q,i=2,f=100;iVBORw0KGgo=\x1b\\";
        let text = |profile| String::from_utf8(answers(profile, commands)).unwrap();
        let ok = |id: u32| format!("\x1b_Gi={id};OK\x1b\\");
        assert_eq!(text(Profile::ghostty()), ok(1).repeat(4) + &ok(2));
        for profile in [Profile::cmux(), Profile::ghostty_1_3()] {
            assert_eq!(text(profile), ok(1) + &ok(2));
        }
        // iTerm2 returns an error for unsupported updates and only echoes supported actions in
        // feature query replies.
        let refusal = "\x1b_Gi=1;EINVAL:Animation is not supported\x1b\\".repeat(3);
        assert_eq!(text(Profile::iterm2()), ok(1) + &refusal + &ok(2));
        let features = b"\x1b_Ga=q,i=4,e=T,f=100\x1b\\\x1b_Ga=q,i=5,e=f,r=1\x1b\\";
        assert_eq!(
            String::from_utf8(answers(Profile::iterm2(), features)).unwrap(),
            "\x1b_Gi=4,e=T,f=100;OK\x1b\\\x1b_Gi=5;OK\x1b\\"
        );
        let corrupt = answers(Profile::ghostty(), b"\x1b_Ga=q,i=3,f=100;AAAA\x1b\\");
        assert_eq!(corrupt, b"\x1b_Gi=3;EINVAL: invalid data\x1b\\");
    }

    #[test]
    fn transmissions_read_what_they_name() {
        let directory = std::env::temp_dir().join(format!(
            "tgk-emulator-transmit-{}-{TEMPORARY_FILE_MARKER}",
            std::process::id()
        ));
        fs::create_dir_all(&directory).unwrap();
        let file = directory.join("file");
        fs::write(&file, [0; 4]).unwrap();
        let command = |control: &str, path: &Path| {
            let mut command = format!("\x1b_G{control};").into_bytes();
            base64::encode(path.to_str().unwrap().as_bytes(), &mut command);
            command.extend_from_slice(b"\x1b\\");
            command
        };
        // A file is read and left; a temporary file is read and deleted.
        let read = answers(Profile::ghostty(), &command("a=T,i=8,t=f,f=100", &file));
        assert_eq!(read, b"\x1b_Gi=8;OK\x1b\\");
        assert!(file.exists());
        let temporary = answers(Profile::ghostty(), &command("a=t,i=9,t=t,s=1,v=1", &file));
        assert_eq!(temporary, b"\x1b_Gi=9;OK\x1b\\");
        assert!(!file.exists(), "a named temporary file is deleted");
        // Missing, or on another machine, what is named cannot be read.
        let missing = answers(Profile::ghostty(), &command("a=f,i=10,r=1,t=f,q=1", &file));
        assert_eq!(missing, b"\x1b_Gi=10;EBADF: invalid data\x1b\\");
        fs::write(&file, [0; 4]).unwrap();
        let remote = answers(
            Profile::kitty().over_ssh(),
            &command("a=T,i=11,t=f,f=100,q=1", &file),
        );
        assert_eq!(remote, b"\x1b_Gi=11;EBADF:Failed to read image file\x1b\\");
        // Inline data and silent commands go unanswered as before.
        assert_eq!(
            answers(Profile::ghostty(), b"\x1b_Ga=T,i=12,q=1;AAAA\x1b\\"),
            b""
        );
        let silent = answers(
            Profile::ghostty().over_ssh(),
            &command("a=T,i=13,t=f,q=2", &file),
        );
        assert_eq!(silent, b"");
        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn ranges_of_objects_and_files() {
        assert_eq!(read_range(16, 0, None), Ok(16));
        assert_eq!(read_range(16, 4, None), Ok(12));
        assert_eq!(read_range(16, 4, Some(12)), Ok(12));
        assert_eq!(read_range(16, 4, Some(13)), Err(UNREADABLE));
        assert_eq!(read_range(16, 17, None), Err(UNREADABLE));
    }

    #[test]
    fn temporary_files_must_be_named_for_the_protocol_in_ghostty() {
        let directory = std::env::temp_dir().join(format!(
            "tgk-emulator-{}-{TEMPORARY_FILE_MARKER}",
            std::process::id()
        ));
        fs::create_dir_all(&directory).unwrap();
        let named = directory.join("named");
        fs::write(&named, [0; 4]).unwrap();
        let unnamed = std::env::temp_dir().join(format!("tgk-emulator-{}", std::process::id()));
        fs::write(&unnamed, [0; 4]).unwrap();
        let path = |path: &Path| path.to_str().unwrap().as_bytes().to_vec();
        assert_eq!(read_file(&path(&named), true, ErrorStyle::Ghostty), Ok(4));
        assert!(!named.exists(), "a named temporary file is deleted");
        assert_eq!(
            read_file(&path(&unnamed), true, ErrorStyle::Ghostty),
            Err(NOT_NAMED)
        );
        assert_eq!(read_file(&path(&unnamed), true, ErrorStyle::Kitty), Ok(4));
        assert!(unnamed.exists(), "kitty reads it and leaves it");
        fs::remove_file(&unnamed).unwrap();
        fs::remove_dir(&directory).unwrap();
    }
}
