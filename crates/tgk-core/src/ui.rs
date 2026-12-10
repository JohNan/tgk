//! UI requests emitted by interactive content (cursors, dialogs, menus) and the [`Command`]
//! responses sent back to the renderer.
//!
//! Renderers emit these types via [`RendererEvent`](crate::RendererEvent); the engine displays
//! them in terminal chrome and replies through [`Renderer::command`](crate::Renderer::command).

use std::fmt;

use crate::geometry::PixelPoint;

/// Mouse cursor shape, matching standard CSS `cursor` values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
#[expect(
    missing_docs,
    reason = "variant names directly mirror CSS cursor values"
)]
pub enum PointerShape {
    #[default]
    Default,
    Help,
    Pointer,
    Progress,
    Wait,
    Cell,
    Crosshair,
    Text,
    VerticalText,
    Alias,
    Copy,
    Move,
    NoDrop,
    NotAllowed,
    Grab,
    Grabbing,
    NResize,
    EResize,
    SResize,
    WResize,
    NeResize,
    NwResize,
    SeResize,
    SwResize,
    EwResize,
    NsResize,
    NeswResize,
    NwseResize,
    ZoomIn,
    ZoomOut,
}

impl PointerShape {
    /// All supported pointer shapes.
    pub const ALL: [Self; 30] = [
        Self::Default,
        Self::Help,
        Self::Pointer,
        Self::Progress,
        Self::Wait,
        Self::Cell,
        Self::Crosshair,
        Self::Text,
        Self::VerticalText,
        Self::Alias,
        Self::Copy,
        Self::Move,
        Self::NoDrop,
        Self::NotAllowed,
        Self::Grab,
        Self::Grabbing,
        Self::NResize,
        Self::EResize,
        Self::SResize,
        Self::WResize,
        Self::NeResize,
        Self::NwResize,
        Self::SeResize,
        Self::SwResize,
        Self::EwResize,
        Self::NsResize,
        Self::NeswResize,
        Self::NwseResize,
        Self::ZoomIn,
        Self::ZoomOut,
    ];

    /// Returns the CSS cursor name (for example, `"not-allowed"`).
    #[must_use]
    pub const fn css_name(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Help => "help",
            Self::Pointer => "pointer",
            Self::Progress => "progress",
            Self::Wait => "wait",
            Self::Cell => "cell",
            Self::Crosshair => "crosshair",
            Self::Text => "text",
            Self::VerticalText => "vertical-text",
            Self::Alias => "alias",
            Self::Copy => "copy",
            Self::Move => "move",
            Self::NoDrop => "no-drop",
            Self::NotAllowed => "not-allowed",
            Self::Grab => "grab",
            Self::Grabbing => "grabbing",
            Self::NResize => "n-resize",
            Self::EResize => "e-resize",
            Self::SResize => "s-resize",
            Self::WResize => "w-resize",
            Self::NeResize => "ne-resize",
            Self::NwResize => "nw-resize",
            Self::SeResize => "se-resize",
            Self::SwResize => "sw-resize",
            Self::EwResize => "ew-resize",
            Self::NsResize => "ns-resize",
            Self::NeswResize => "nesw-resize",
            Self::NwseResize => "nwse-resize",
            Self::ZoomIn => "zoom-in",
            Self::ZoomOut => "zoom-out",
        }
    }
}

impl fmt::Display for PointerShape {
    /// Formats as the CSS cursor name.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.css_name())
    }
}

/// Modal dialog requested by content (such as `alert`, `confirm`, or `prompt`).
///
/// The renderer waits for a [`Command::CloseDialog`] response.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Dialog {
    /// Dialog type and expected user response.
    pub kind: DialogKind,
    /// Prompt or message shown to the user.
    pub message: String,
}

/// Kind of response expected by a [`Dialog`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum DialogKind {
    /// Informational message requiring acknowledgment.
    Alert,
    /// Yes/no confirmation dialog.
    Confirm,
    /// Single-line text input dialog.
    Prompt {
        /// Initial prefilled text.
        default: String,
    },
}

/// User's response to a [`Dialog`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum DialogAnswer {
    /// User accepted the dialog (with entered text for prompts, or empty string for alerts and
    /// confirmations).
    Accept(String),
    /// User cancelled or dismissed the dialog.
    Cancel,
}

/// Popup selection menu requested by content (such as an HTML `<select>` dropdown).
///
/// The renderer waits for a [`Command::CloseMenu`] response.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Menu {
    /// Top-left anchor point in viewport device pixels (typically below the triggering element).
    pub position: PixelPoint,
    /// Minimum menu width in device pixels (typically the triggering element's width).
    pub min_width: u32,
    /// Entries displayed in the menu.
    pub items: Vec<MenuItem>,
}

/// An entry in a [`Menu`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum MenuItem {
    /// A selectable option.
    Choice(Choice),
    /// A labeled group of options.
    Group {
        /// Group heading text.
        label: String,
        /// Options within this group.
        choices: Vec<Choice>,
    },
    /// Visual divider between menu entries.
    Separator,
}

/// A selectable option inside a [`Menu`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Choice {
    /// Renderer-assigned option ID passed back in [`Command::CloseMenu`].
    pub id: u32,
    /// Display text for this option.
    pub label: String,
    /// Whether this option is currently selected.
    pub selected: bool,
    /// Whether the user can select this option.
    pub enabled: bool,
}

impl Menu {
    /// Iterates over all choices in order, flattening groups and skipping separators.
    pub fn choices(&self) -> impl Iterator<Item = &Choice> {
        self.items.iter().flat_map(|item| match item {
            MenuItem::Choice(choice) => std::slice::from_ref(choice),
            MenuItem::Group { choices, .. } => choices.as_slice(),
            MenuItem::Separator => &[],
        })
    }
}

/// UI command sent from the engine back to a [`Renderer`](crate::Renderer).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Command {
    /// Completes an open [`Dialog`] with the user's answer.
    CloseDialog(DialogAnswer),
    /// Completes an open [`Menu`] with the selected choice ID, or `None` if dismissed.
    CloseMenu(Option<u32>),
    /// Requests the currently selected text, returned via
    /// [`RendererEvent::Selection`](crate::RendererEvent::Selection).
    ReportSelection,
}

impl Command {
    /// Short subject noun used in [`RendererError::Unsupported`](crate::RendererError::Unsupported)
    /// messages (`"dialogs"`, `"menus"`, or `"selections"`).
    #[must_use]
    pub fn subject(&self) -> &'static str {
        match self {
            Self::CloseDialog(_) => "dialogs",
            Self::CloseMenu(_) => "menus",
            Self::ReportSelection => "selections",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shapes_have_distinct_css_names() {
        let mut names: Vec<&str> = PointerShape::ALL
            .iter()
            .map(|shape| shape.css_name())
            .collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), PointerShape::ALL.len());
        assert_eq!(PointerShape::default(), PointerShape::Default);
        assert_eq!(PointerShape::NwseResize.to_string(), "nwse-resize");
    }

    #[test]
    fn menus_list_their_choices_in_order() {
        let choice = |id, label: &str| Choice {
            id,
            label: label.to_owned(),
            selected: id == 2,
            enabled: id != 3,
        };
        let menu = Menu {
            position: PixelPoint::new(10, 20),
            min_width: 120,
            items: vec![
                MenuItem::Choice(choice(1, "one")),
                MenuItem::Separator,
                MenuItem::Group {
                    label: "more".to_owned(),
                    choices: vec![choice(2, "two"), choice(3, "three")],
                },
            ],
        };
        let ids: Vec<u32> = menu.choices().map(|choice| choice.id).collect();
        assert_eq!(ids, [1, 2, 3]);
        assert_eq!(Command::CloseMenu(Some(2)).subject(), "menus");
        assert_eq!(Command::ReportSelection.subject(), "selections");
        assert_eq!(
            Command::CloseDialog(DialogAnswer::Cancel).subject(),
            "dialogs"
        );
    }
}
