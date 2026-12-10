//! Ladybird enum constants carried directly on the wire (key codes, modifiers, mouse buttons, and
//! standard cursors).
//!
//! Translating on the Rust side (`crate::input`) lets the C++ host forward input and cursor
//! updates without extra mapping tables. Because these numeric values come from Ladybird's C++
//! enums, `cargo xtask gen-host-protocol` generates compile-time `static_assert` checks in
//! `LadybirdValues.h` so builds fail immediately if a newer Ladybird revision renumbers any of
//! them.

macro_rules! ladybird_values {
    (
        $(#[doc = $doc:literal])*
        $module:ident: $ty:ty = $cpp:literal {
            $($name:ident = $value:expr),* $(,)?
        }
    ) => {
        $(#[doc = $doc])*
        #[allow(non_upper_case_globals, reason = "matches Ladybird's C++ enumerator names")]
        pub mod $module {
            $(
                #[doc = concat!("`", $cpp, stringify!($name), "`.")]
                pub const $name: $ty = $value;
            )*

            /// All constants in this module paired with their C++ enumerator names.
            pub const ALL: &[(&str, u32)] = &[
                $((concat!($cpp, stringify!($name)), $value as u32),)*
            ];
        }
    };
}

ladybird_values! {
    /// Ladybird key codes (`Web::UIEvents::KeyCode` in `LibWebCommon/UIEvents/KeyCode.h`).
    key_code: u8 = "Web::UIEvents::KeyCode::" {
        Key_Invalid = 0x00,
        Key_Backspace = 0x08,
        Key_Tab = 0x09,
        Key_Return = 0x0D,
        Key_LeftShift = 0x10,
        Key_RightShift = 0xB0,
        Key_LeftControl = 0x11,
        Key_RightControl = 0xB1,
        Key_LeftAlt = 0x12,
        Key_RightAlt = 0xB2,
        Key_AltGr = 0xE1,
        Key_PauseBreak = 0x13,
        Key_CapsLock = 0x14,
        Key_Escape = 0x1B,
        Key_Space = 0x20,
        Key_PageUp = 0x21,
        Key_PageDown = 0x22,
        Key_End = 0x23,
        Key_Home = 0x24,
        Key_Left = 0x25,
        Key_Up = 0x26,
        Key_Right = 0x27,
        Key_Down = 0x28,
        Key_PrintScreen = 0x2A,
        Key_SysRq = 0x2C,
        Key_Delete = 0x2E,
        Key_0 = 0x30,
        Key_1 = 0x31,
        Key_2 = 0x32,
        Key_3 = 0x33,
        Key_4 = 0x34,
        Key_5 = 0x35,
        Key_6 = 0x36,
        Key_7 = 0x37,
        Key_8 = 0x38,
        Key_9 = 0x39,
        Key_A = 0x41,
        Key_B = 0x42,
        Key_C = 0x43,
        Key_D = 0x44,
        Key_E = 0x45,
        Key_F = 0x46,
        Key_G = 0x47,
        Key_H = 0x48,
        Key_I = 0x49,
        Key_J = 0x4A,
        Key_K = 0x4B,
        Key_L = 0x4C,
        Key_M = 0x4D,
        Key_N = 0x4E,
        Key_O = 0x4F,
        Key_P = 0x50,
        Key_Q = 0x51,
        Key_R = 0x52,
        Key_S = 0x53,
        Key_T = 0x54,
        Key_U = 0x55,
        Key_V = 0x56,
        Key_W = 0x57,
        Key_X = 0x58,
        Key_Y = 0x59,
        Key_Z = 0x5A,
        Key_RightParen = 0x60,
        Key_ExclamationPoint = 0x61,
        Key_AtSign = 0x62,
        Key_Hashtag = 0x63,
        Key_Dollar = 0x64,
        Key_Percent = 0x65,
        Key_Circumflex = 0x66,
        Key_Ampersand = 0x67,
        Key_Asterisk = 0x68,
        Key_LeftParen = 0x69,
        Key_Plus = 0x6A,
        Key_Minus = 0x6B,
        Key_Slash = 0x6C,
        Key_Comma = 0x6D,
        Key_Period = 0x6E,
        Key_Colon = 0x6F,
        Key_F1 = 0x70,
        Key_F2 = 0x71,
        Key_F3 = 0x72,
        Key_F4 = 0x73,
        Key_F5 = 0x74,
        Key_F6 = 0x75,
        Key_F7 = 0x76,
        Key_F8 = 0x77,
        Key_F9 = 0x78,
        Key_F10 = 0x79,
        Key_F11 = 0x7A,
        Key_F12 = 0x7B,
        Key_DoubleQuote = 0x7C,
        Key_Apostrophe = 0x7D,
        Key_Insert = 0x7E,
        Key_Semicolon = 0x7F,
        Key_LessThan = 0x80,
        Key_Equal = 0x81,
        Key_GreaterThan = 0x82,
        Key_QuestionMark = 0x83,
        Key_LeftBracket = 0x84,
        Key_RightBracket = 0x85,
        Key_Backslash = 0x86,
        Key_Underscore = 0x87,
        Key_LeftBrace = 0x88,
        Key_RightBrace = 0x89,
        Key_Pipe = 0x8A,
        Key_Tilde = 0x8B,
        Key_Backtick = 0x8C,
        Key_NumLock = 0x90,
        Key_ScrollLock = 0x91,
        Key_LeftSuper = 0x92,
        Key_RightSuper = 0xAC,
        Key_BrowserSearch = 0x93,
        Key_BrowserFavorites = 0x94,
        Key_BrowserHome = 0x95,
        Key_PreviousTrack = 0x96,
        Key_BrowserBack = 0x97,
        Key_BrowserForward = 0x98,
        Key_BrowserRefresh = 0x99,
        Key_BrowserStop = 0x9A,
        Key_VolumeDown = 0x9B,
        Key_VolumeUp = 0x9C,
        Key_Wake = 0x9D,
        Key_Sleep = 0x9E,
        Key_NextTrack = 0x9F,
        Key_MediaSelect = 0xA0,
        Key_Email = 0xA1,
        Key_MyComputer = 0xA2,
        Key_Power = 0xA3,
        Key_Stop = 0xA4,
        Key_LeftGUI = 0xA5,
        Key_Mute = 0xA6,
        Key_RightGUI = 0xA7,
        Key_Calculator = 0xA8,
        Key_Apps = 0xA9,
        Key_PlayPause = 0xAA,
        Key_Menu = 0xAB,
    }
}

ladybird_values! {
    /// Ladybird key modifier bitflags (`Web::UIEvents::KeyModifier`).
    key_modifier: u8 = "Web::UIEvents::KeyModifier::" {
        Mod_None = 0x00,
        Mod_Alt = 0x01,
        Mod_Ctrl = 0x02,
        Mod_Shift = 0x04,
        Mod_Super = 0x08,
        Mod_Keypad = 0x10,
    }
}

ladybird_values! {
    /// Ladybird mouse button bitflags (`Web::UIEvents::MouseButton`).
    mouse_button: u8 = "Web::UIEvents::MouseButton::" {
        None = 0,
        Primary = 1,
        Secondary = 2,
        Middle = 4,
        Backward = 8,
        Forward = 16,
    }
}

ladybird_values! {
    /// Ladybird standard cursor shapes (`Gfx::StandardCursor` in `LibGfx/Cursor.h`).
    standard_cursor: u8 = "Gfx::StandardCursor::" {
        None = 0,
        Hidden = 1,
        Arrow = 2,
        Crosshair = 3,
        IBeam = 4,
        ResizeHorizontal = 5,
        ResizeVertical = 6,
        ResizeDiagonalTLBR = 7,
        ResizeDiagonalBLTR = 8,
        ResizeColumn = 9,
        ResizeRow = 10,
        Hand = 11,
        Help = 12,
        OpenHand = 13,
        Drag = 14,
        DragCopy = 15,
        DragLink = 16,
        Move = 17,
        Wait = 18,
        Progress = 19,
        Disallowed = 20,
        Eyedropper = 21,
        ZoomIn = 22,
        ZoomOut = 23,
    }
}

/// Iterates over every Ladybird constant and its C++ enumerator name for codegen verification.
pub fn all() -> impl Iterator<Item = (&'static str, u32)> {
    [
        key_code::ALL,
        key_modifier::ALL,
        mouse_button::ALL,
        standard_cursor::ALL,
    ]
    .into_iter()
    .flatten()
    .copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_value_has_a_distinct_name_and_key_codes_are_distinct() {
        let mut names: Vec<&str> = all().map(|(name, _)| name).collect();
        let count = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), count);
        let mut codes: Vec<u32> = key_code::ALL.iter().map(|&(_, value)| value).collect();
        let count = codes.len();
        codes.sort_unstable();
        codes.dedup();
        assert_eq!(codes.len(), count, "key codes repeat");
        assert_eq!(key_code::ALL[0], ("Web::UIEvents::KeyCode::Key_Invalid", 0));
        assert_eq!(standard_cursor::ZoomOut, 23);
    }
}
