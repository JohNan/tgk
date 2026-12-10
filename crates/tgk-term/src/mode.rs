//! Reversible terminal modes managed on an undo stack.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use tgk_protocol::sequence::{self, DecMode, Framing, KeyboardFlags};

/// A terminal mode that [`Terminal`](crate::Terminal) can enable and automatically undo on exit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Mode {
    /// Alternate screen buffer (`CSI ? 1049 h`) for fullscreen apps.
    AlternateScreen,
    /// Hide the terminal cursor (`CSI ? 25 l`).
    HiddenCursor,
    /// Enable SGR mouse tracking (`CSI ? 1003 h`, `CSI ? 1006 h`), optionally with pixel
    /// coordinates (`CSI ? 1016 h`).
    Mouse {
        /// Report pointer coordinates in device pixels instead of cells.
        pixels: bool,
    },
    /// Enable terminal focus notifications (`CSI ? 1004 h`).
    FocusReports,
    /// Enable bracketed paste (`CSI ? 2004 h`).
    BracketedPaste,
    /// Enable in-band resize notifications (`CSI ? 2048 h`).
    InBandResize,
    /// Enable color-scheme change notifications (`CSI ? 2031 h`).
    ColorSchemeReports,
    /// Enable window visibility notifications (`CSI ? 2033 h`).
    VisibilityReports,
    /// Push Kitty keyboard protocol flags (`CSI > flags u`) and pop them on leave.
    ///
    /// Terminals maintain separate keyboard stacks for the main and alternate screens, so enter
    /// this after [`Mode::AlternateScreen`] when using both.
    Keyboard(KeyboardFlags),
    /// Tracks custom pointer shapes (`OSC 22`) so the default pointer is restored on leave.
    ///
    /// Entering writes nothing; leaving emits `OSC 22 ; ST` with the given [`Framing`].
    PointerShapes(Framing),
}

impl Mode {
    /// Standard keyboard enhancement preset: disambiguated keys, repeat/release events, all keys
    /// as escape codes, and associated text (flags 1, 2, 8, and 16).
    pub const KEYBOARD: Self = Self::Keyboard(
        KeyboardFlags::DISAMBIGUATE
            .union(KeyboardFlags::REPORT_EVENTS)
            .union(KeyboardFlags::REPORT_ALL_KEYS)
            .union(KeyboardFlags::REPORT_TEXT),
    );

    /// Appends the escape sequences that enable this mode.
    pub fn write_enter(&self, out: &mut Vec<u8>) {
        match *self {
            Self::AlternateScreen => sequence::set_mode(out, DecMode::ALTERNATE_SCREEN),
            Self::HiddenCursor => sequence::reset_mode(out, DecMode::CURSOR_VISIBLE),
            Self::Mouse { pixels } => {
                sequence::set_mode(out, DecMode::MOUSE_MOTION);
                sequence::set_mode(out, DecMode::MOUSE_SGR);
                if pixels {
                    sequence::set_mode(out, DecMode::MOUSE_SGR_PIXELS);
                }
            }
            Self::FocusReports => sequence::set_mode(out, DecMode::FOCUS_REPORTS),
            Self::BracketedPaste => sequence::set_mode(out, DecMode::BRACKETED_PASTE),
            Self::InBandResize => sequence::set_mode(out, DecMode::IN_BAND_RESIZE),
            Self::ColorSchemeReports => sequence::set_mode(out, DecMode::COLOR_SCHEME_REPORTS),
            Self::VisibilityReports => sequence::set_mode(out, DecMode::VISIBILITY_REPORTS),
            Self::Keyboard(flags) => sequence::push_keyboard_flags(out, flags),
            Self::PointerShapes(_) => {}
        }
    }

    /// Appends the escape sequences that undo this mode.
    pub fn write_leave(&self, out: &mut Vec<u8>) {
        match *self {
            Self::AlternateScreen => sequence::reset_mode(out, DecMode::ALTERNATE_SCREEN),
            Self::HiddenCursor => sequence::set_mode(out, DecMode::CURSOR_VISIBLE),
            Self::Mouse { pixels } => {
                // Reset 1016 before 1006: kitty falls back to legacy X10 when 1016 is disabled.
                if pixels {
                    sequence::reset_mode(out, DecMode::MOUSE_SGR_PIXELS);
                }
                sequence::reset_mode(out, DecMode::MOUSE_SGR);
                sequence::reset_mode(out, DecMode::MOUSE_MOTION);
            }
            Self::FocusReports => sequence::reset_mode(out, DecMode::FOCUS_REPORTS),
            Self::BracketedPaste => sequence::reset_mode(out, DecMode::BRACKETED_PASTE),
            Self::InBandResize => sequence::reset_mode(out, DecMode::IN_BAND_RESIZE),
            Self::ColorSchemeReports => sequence::reset_mode(out, DecMode::COLOR_SCHEME_REPORTS),
            Self::VisibilityReports => sequence::reset_mode(out, DecMode::VISIBILITY_REPORTS),
            Self::Keyboard(_) => sequence::pop_keyboard_flags(out, 1),
            Self::PointerShapes(framing) => framing.write(out, sequence::reset_pointer_shape),
        }
    }
}

/// Mode flags shared atomically between the session owner, input thread, and signal thread.
#[derive(Debug, Default)]
pub(crate) struct ActiveModes {
    /// True while SGR-Pixels mouse mode (1016) is active.
    pub(crate) pixel_mouse: AtomicBool,
    /// True while in-band resize mode (2048) is active (suppresses duplicate `SIGWINCH` events).
    pub(crate) in_band_resize: AtomicBool,
    /// Number of pending plain `CPR` (`CSI 6 n`) queries awaiting disambiguation in the decoder.
    pub(crate) cursor_reports: AtomicU32,
}

impl ActiveModes {
    pub(crate) fn set(&self, modes: &[Mode]) {
        let pixel_mouse = modes
            .iter()
            .any(|mode| matches!(mode, Mode::Mouse { pixels: true }));
        self.pixel_mouse.store(pixel_mouse, Ordering::SeqCst);
        let in_band_resize = modes.contains(&Mode::InBandResize);
        self.in_band_resize.store(in_band_resize, Ordering::SeqCst);
    }
}

pub(crate) fn write_undo(modes: &[Mode], out: &mut Vec<u8>) {
    for mode in modes.iter().rev() {
        mode.write_leave(out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(write: impl FnOnce(&mut Vec<u8>)) -> String {
        let mut out = Vec::new();
        write(&mut out);
        String::from_utf8(out).unwrap().replace('\x1b', "⎋")
    }

    #[test]
    fn every_mode_enters_and_leaves() {
        for (mode, enter, leave) in [
            (Mode::AlternateScreen, "⎋[?1049h", "⎋[?1049l"),
            (Mode::HiddenCursor, "⎋[?25l", "⎋[?25h"),
            (
                Mode::Mouse { pixels: false },
                "⎋[?1003h⎋[?1006h",
                "⎋[?1006l⎋[?1003l",
            ),
            (
                Mode::Mouse { pixels: true },
                "⎋[?1003h⎋[?1006h⎋[?1016h",
                "⎋[?1016l⎋[?1006l⎋[?1003l",
            ),
            (Mode::FocusReports, "⎋[?1004h", "⎋[?1004l"),
            (Mode::BracketedPaste, "⎋[?2004h", "⎋[?2004l"),
            (Mode::InBandResize, "⎋[?2048h", "⎋[?2048l"),
            (Mode::ColorSchemeReports, "⎋[?2031h", "⎋[?2031l"),
            (Mode::VisibilityReports, "⎋[?2033h", "⎋[?2033l"),
            (Mode::KEYBOARD, "⎋[>27u", "⎋[<u"),
            (Mode::PointerShapes(Framing::Direct), "", "⎋]22;⎋\\"),
            (
                Mode::PointerShapes(Framing::Tmux),
                "",
                "⎋Ptmux;⎋⎋]22;⎋⎋\\⎋\\",
            ),
        ] {
            assert_eq!(text(|out| mode.write_enter(out)), enter, "{mode:?}");
            assert_eq!(text(|out| mode.write_leave(out)), leave, "{mode:?}");
        }
    }

    #[test]
    fn undo_runs_in_reverse() {
        let modes = [Mode::AlternateScreen, Mode::HiddenCursor, Mode::KEYBOARD];
        assert_eq!(text(|out| write_undo(&modes, out)), "⎋[<u⎋[?25h⎋[?1049l");
        assert_eq!(text(|out| write_undo(&[], out)), "");
    }
}
