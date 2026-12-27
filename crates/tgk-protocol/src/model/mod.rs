//! In-memory reference model of a terminal's graphics state for testing.
//!
//! [`Model`] parses a program's terminal output and tracks everything that determines the rendered
//! picture: stored images, placements, cursor position, Unicode placeholder cells, main and
//! alternate screens, and synchronized updates. It also generates terminal replies (graphics
//! replies according to `q`, plus `DA1`, `DSR`, and cursor position queries) and rasterizes the
//! visible screen via [`Model::rasterize`] using kitty's scaling and blending math.
//!
//! Alongside rendering, the model audits protocol hygiene and records any [`Violation`] of a
//! [`Rule`] — for example, a placement that moves the cursor, a command interleaved between
//! transmission chunks, or a reused shared-memory name.
//!
//! Shared-memory objects and files are supplied by [`Media`]. The default [`InMemory`] backend
//! keeps everything in memory so tests never touch the OS filesystem or shared memory.
//!
//! The model follows the Terminal Graphics Protocol spec (and kitty's implementation where the
//! spec is silent): uploads across all media, image numbers, direct and virtual placements with
//! Unicode placeholders, animation frames and edits (`a=f`), frame-to-frame copies (`a=c`),
//! deletions, cursor advancement, `CSI 2 J`, and alternate-screen cleanup. Features outside its
//! scope (animation playback, relative placements, storage quotas, scroll regions, wide characters,
//! and text glyph rendering) are flagged as [`Rule::Unsupported`] when invoked.
//!
//! ```
//! use tgk_protocol::kitty::{ImageId, Medium, Pixels, Placement, PlacementId, Transmit};
//! use tgk_protocol::model::{Area, Geometry, Model};
//!
//! let mut model = Model::new(Geometry { cols: 10, rows: 5, cell_width: 2, cell_height: 2 });
//! // A red image of 4×2 pixels, two cells, at row 2, column 3.
//! let red = [255, 0, 0, 255].repeat(4 * 2);
//! let mut out = b"\x1b[2;3H".to_vec();
//! let placement = Placement::new().id(PlacementId::ONE).keep_cursor();
//! Transmit::new(ImageId::new(1).unwrap(), Pixels::rgba(4, 2, Medium::Inline(&red)))
//!     .display(placement)
//!     .encode(&mut out);
//! model.feed(&out);
//!
//! assert_eq!(model.take_replies(), b"\x1b_Gi=1,p=1;OK\x1b\\");
//! assert!(model.violations().is_empty());
//! let canvas = model.rasterize(Area { col: 2, row: 1, cols: 2, rows: 1 });
//! assert_eq!(canvas.pixels(), red);
//! ```

mod command;
mod graphics;
mod media;
mod raster;
mod rules;
mod store;
#[cfg(test)]
mod tests;
mod text;
mod vt;

use std::collections::HashSet;

pub use self::media::{DecodedImage, InMemory, Media, MediaError};
pub use self::raster::{Canvas, Drawing};
pub use self::rules::{Rule, Violation};
pub use self::store::{Anchor, Image, Placement};

use self::graphics::Load;
use self::store::Store;
use self::text::{Grid, Pen};
use crate::parser::{Limits, Parser};

/// Generous parser limit so the model can still parse and report oversized graphics chunks.
const LIMITS: Limits = Limits {
    string: 64 << 20,
    ..Limits::DEFAULT
};

/// Grid and cell dimensions of the modeled terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Geometry {
    /// Grid width in columns.
    pub cols: u16,
    /// Grid height in rows.
    pub rows: u16,
    /// Cell width in pixels.
    pub cell_width: u32,
    /// Cell height in pixels.
    pub cell_height: u32,
}

/// A zero-based rectangular region of terminal cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Area {
    /// Leftmost column (zero-based).
    pub col: u16,
    /// Topmost row (zero-based).
    pub row: u16,
    /// Width in columns.
    pub cols: u16,
    /// Height in rows.
    pub rows: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Cursor {
    col: u16,
    row: u16,
    /// Set when the last character hit the right margin; the next printable char wraps first.
    pending_wrap: bool,
    pen: Pen,
}

#[derive(Debug, Clone)]
struct Screen {
    grid: Grid,
    store: Store,
}

impl Screen {
    fn new(geometry: Geometry) -> Self {
        Self {
            grid: Grid::new(geometry.cols, geometry.rows),
            store: Store::default(),
        }
    }
}

/// Reference model of a terminal's graphics state driven by raw output bytes (see [module docs](self)).
#[derive(Debug)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent facts about the output read so far"
)]
pub struct Model<M = InMemory> {
    geometry: Geometry,
    media: M,
    parser: Parser,
    main: Screen,
    alternate: Screen,
    cursor: Cursor,
    /// Cursor saved by `DECSC` (`ESC 7`).
    saved: Option<Cursor>,
    /// Main-screen cursor saved while on the alternate screen (`Some` when alternate screen is active).
    saved_alternate: Option<Cursor>,
    autowrap: bool,
    /// Frozen screen snapshot shown during a synchronized update (`CSI ? 2026 h`).
    snapshot: Option<Box<Screen>>,
    /// Active chunked upload in progress.
    load: Option<Load>,
    replies: Vec<u8>,
    violations: Vec<Violation>,
    /// Shared-memory object names seen so far (used to catch accidental reuse).
    shared_memory_names: HashSet<Vec<u8>>,
    commands: u64,
    /// Truncated control header of the current graphics command for violation messages.
    control: Vec<u8>,
    unparsable: u64,
    behind_tmux: bool,
    passing_through: bool,
    /// Whether the program has sent a `DA1` query to identify the terminal.
    identified: bool,
    /// Whether an existing image stays visible until a chunked replacement finishes.
    keeps_replaced: bool,
    /// Whether to behave like kitty 0.45 through 0.48.
    old_kitty: bool,
}

impl Model<InMemory> {
    /// Creates a model with `geometry` backed by an empty [`InMemory`] media store.
    ///
    /// Zero dimensions are clamped to `1`.
    #[must_use]
    pub fn new(geometry: Geometry) -> Self {
        Self::with_media(geometry, InMemory::new())
    }
}

impl<M: Media> Model<M> {
    /// Creates a model with `geometry` and a custom [`Media`] backend.
    ///
    /// Zero dimensions are clamped to `1`.
    #[must_use]
    pub fn with_media(geometry: Geometry, media: M) -> Self {
        let geometry = Geometry {
            cols: geometry.cols.max(1),
            rows: geometry.rows.max(1),
            cell_width: geometry.cell_width.max(1),
            cell_height: geometry.cell_height.max(1),
        };
        Self {
            geometry,
            media,
            parser: Parser::with_limits(LIMITS),
            main: Screen::new(geometry),
            alternate: Screen::new(geometry),
            cursor: Cursor::default(),
            saved: None,
            saved_alternate: None,
            autowrap: true,
            snapshot: None,
            load: None,
            replies: Vec::new(),
            violations: Vec::new(),
            shared_memory_names: HashSet::new(),
            commands: 0,
            control: Vec::new(),
            unparsable: 0,
            behind_tmux: false,
            passing_through: false,
            identified: false,
            keeps_replaced: false,
            old_kitty: false,
        }
    }

    /// Feeds program output bytes into the model (in chunks of any size).
    pub fn feed(&mut self, bytes: &[u8]) {
        let mut parser = std::mem::take(&mut self.parser);
        parser.advance(bytes, |token| self.token(token));
        let stats = parser.stats();
        self.parser = parser;
        let unparsable = stats.malformed + stats.oversized;
        if unparsable > self.unparsable {
            let sequences = unparsable - self.unparsable;
            self.unparsable = unparsable;
            self.violate_in("the byte stream", Rule::Unparsable { sequences });
        }
    }

    /// Returns the terminal grid and cell geometry.
    #[must_use]
    pub fn geometry(&self) -> Geometry {
        self.geometry
    }

    /// Returns an [`Area`] covering the entire terminal screen.
    #[must_use]
    pub fn screen_area(&self) -> Area {
        Area {
            col: 0,
            row: 0,
            cols: self.geometry.cols,
            rows: self.geometry.rows,
        }
    }

    /// Returns a shared reference to the backing [`Media`] store.
    #[must_use]
    pub fn media(&self) -> &M {
        &self.media
    }

    /// Returns a mutable reference to the backing [`Media`] store.
    pub fn media_mut(&mut self) -> &mut M {
        &mut self.media
    }

    /// Returns the zero-based cursor position as `(col, row)`.
    #[must_use]
    pub fn cursor(&self) -> (u16, u16) {
        (self.cursor.col, self.cursor.row)
    }

    /// Returns all images stored on the active screen, ordered by stacking precedence at equal `z`.
    #[must_use]
    pub fn images(&self) -> &[Image] {
        &self.screen().store.images
    }

    /// Looks up a stored image by `id` on the active screen.
    #[must_use]
    pub fn image(&self, id: u32) -> Option<&Image> {
        let store = &self.screen().store;
        store.find(id).map(|index| &store.images[index])
    }

    /// Returns the buffered terminal replies produced so far.
    #[must_use]
    pub fn replies(&self) -> &[u8] {
        &self.replies
    }

    /// Drains and returns all buffered terminal replies.
    pub fn take_replies(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.replies)
    }

    /// Returns all protocol hygiene violations recorded so far.
    #[must_use]
    pub fn violations(&self) -> &[Violation] {
        &self.violations
    }

    /// Returns `true` if a synchronized update (`CSI ? 2026 h`) is currently active.
    #[must_use]
    pub fn is_synchronized(&self) -> bool {
        self.snapshot.is_some()
    }

    /// Returns `true` if the alternate screen (`CSI ? 1049 h`) is currently active.
    #[must_use]
    pub fn is_alternate_screen(&self) -> bool {
        self.saved_alternate.is_some()
    }

    /// Returns `true` if a chunked image upload is currently waiting for more chunks.
    #[must_use]
    pub fn is_loading(&self) -> bool {
        self.load.is_some()
    }

    /// Rasterizes visible images over `area` (clipped to the screen) into an RGBA [`Canvas`].
    ///
    /// While a synchronized update is active, this renders the frozen snapshot captured when the
    /// update began.
    #[must_use]
    pub fn rasterize(&self, area: Area) -> Canvas {
        let geometry = self.geometry;
        let col = area.col.min(geometry.cols);
        let row = area.row.min(geometry.rows);
        let area = Area {
            col,
            row,
            cols: area.cols.min(geometry.cols - col),
            rows: area.rows.min(geometry.rows - row),
        };
        let screen = self.snapshot.as_deref().unwrap_or_else(|| self.screen());
        raster::rasterize(screen, geometry, area)
    }

    /// Simulates running behind tmux, where unwrapped graphics commands are dropped.
    ///
    /// Plain graphics commands are flagged as [`Rule::Unwrapped`], except queries (`a=q`), which
    /// tmux silently ignores, and commands sent before the first `DA1` query (before the program
    /// can know it is inside tmux).
    #[must_use]
    pub fn behind_tmux(mut self) -> Self {
        self.behind_tmux = true;
        self
    }

    /// Simulates a terminal (such as Ghostty 1.3) that keeps showing an existing image until a
    /// chunked replacement with the same ID finishes, suppressing [`Rule::ChunkedReplacement`].
    #[must_use]
    pub fn keeping_replaced_images(mut self) -> Self {
        self.keeps_replaced = true;
        self
    }

    /// Simulates kitty 0.45 through 0.48.
    ///
    /// Those versions ignore feature queries and mishandle frame edits (`a=f`). They target the
    /// frame in the last chunk's `r` key (appending a new frame if omitted) and overwrite pixels
    /// when `C=1`, ignoring `X=1`.
    #[must_use]
    pub fn like_old_kitty(mut self) -> Self {
        self.old_kitty = true;
        self
    }

    fn violate(&mut self, rule: Rule) {
        let control = String::from_utf8_lossy(&self.control);
        let context = format!("graphics command {} ({control})", self.commands);
        self.violate_in(context, rule);
    }

    fn violate_in(&mut self, context: impl Into<String>, rule: Rule) {
        self.violations.push(Violation {
            rule,
            context: context.into(),
        });
    }
}

fn usize_from(value: u32) -> usize {
    usize::try_from(value).unwrap_or(usize::MAX)
}
