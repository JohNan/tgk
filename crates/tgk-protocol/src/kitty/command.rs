//! Command builders and wire encoding for the Kitty graphics protocol.

use std::num::NonZeroU32;

use super::{CHUNK_LEN, Format, ImageId, Medium, PlacementId, Quiet};
use crate::base64;
use crate::encode::push_decimal;
use crate::sequence::Framing;

/// Pixel payload description shared across image transmission commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub struct Pixels<'a> {
    format: Format,
    /// Pixel dimensions; omitted for PNG since the header contains them.
    size: Option<(u32, u32)>,
    medium: Medium<'a>,
    compressed: bool,
}

impl<'a> Pixels<'a> {
    /// Creates a 32-bit RGBA pixel descriptor (4 bytes per pixel, straight alpha).
    pub const fn rgba(width: u32, height: u32, medium: Medium<'a>) -> Self {
        Self::raw(Format::Rgba, width, height, medium)
    }

    /// Creates a 24-bit RGB pixel descriptor (3 bytes per pixel).
    pub const fn rgb(width: u32, height: u32, medium: Medium<'a>) -> Self {
        Self::raw(Format::Rgb, width, height, medium)
    }

    /// Creates a PNG descriptor; the terminal reads dimensions from the PNG header.
    pub const fn png(medium: Medium<'a>) -> Self {
        Self {
            format: Format::Png,
            size: None,
            medium,
            compressed: false,
        }
    }

    const fn raw(format: Format, width: u32, height: u32, medium: Medium<'a>) -> Self {
        Self {
            format,
            size: Some((width, height)),
            medium,
            compressed: false,
        }
    }

    /// Marks the payload as zlib-compressed (`o=z`, RFC 1950); the caller performs compression.
    pub const fn compressed(mut self) -> Self {
        self.compressed = true;
        self
    }

    fn write_keys(&self, keys: &mut Command<'_>) {
        if self.format != Format::Rgba {
            keys.number(b'f', self.format.code());
        }
        match self.medium {
            Medium::Inline(_) => {}
            Medium::SharedMemory { .. } => keys.letter(b't', b's'),
            Medium::TempFile { .. } => keys.letter(b't', b't'),
            Medium::File { .. } => keys.letter(b't', b'f'),
        }
        if self.compressed {
            keys.letter(b'o', b'z');
        }
        if let Some((width, height)) = self.size {
            keys.number(b's', width);
            keys.number(b'v', height);
        }
        match self.medium {
            Medium::SharedMemory { size, .. } => keys.number(b'S', size),
            Medium::TempFile { size, .. } | Medium::File { size, .. } => {
                keys.optional(b'S', size);
            }
            Medium::Inline(_) => {}
        }
    }
}

impl Medium<'_> {
    fn payload(&self) -> &[u8] {
        match *self {
            Medium::Inline(data) => data,
            Medium::SharedMemory { name, .. } => name.as_bytes(),
            Medium::TempFile { path, .. } | Medium::File { path, .. } => path,
        }
    }
}

/// Placement options controlling where and how an image is displayed.
///
/// Used by [`Transmit::display`] (`a=T`) and [`Put`] (`a=p`). Unset fields use the protocol
/// defaults.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[must_use]
pub struct Placement {
    id: Option<PlacementId>,
    source: Option<(u32, u32, u32, u32)>,
    cell_offset: Option<(u32, u32)>,
    cells: Option<(u32, u32)>,
    keep_cursor: bool,
    is_virtual: bool,
    z_index: i32,
    parent: Option<(ImageId, Option<PlacementId>, i32, i32)>,
}

impl Placement {
    /// Creates a default placement at the current cursor position.
    pub const fn new() -> Self {
        Self {
            id: None,
            source: None,
            cell_offset: None,
            cells: None,
            keep_cursor: false,
            is_virtual: false,
            z_index: 0,
            parent: None,
        }
    }

    /// Assigns a placement id (`p`) so re-displaying with the same id replaces it in place.
    pub const fn id(mut self, id: PlacementId) -> Self {
        self.id = Some(id);
        self
    }

    /// Crops the image to the rectangle at `(x, y)` with size `width` × `height` pixels
    /// (`x`, `y`, `w`, `h`). A zero width or height extends to the image edge.
    pub const fn source(mut self, x: u32, y: u32, width: u32, height: u32) -> Self {
        self.source = Some((x, y, width, height));
        self
    }

    /// Offsets the image by `(x, y)` pixels from the top-left of its starting cell (`X`, `Y`).
    pub const fn cell_offset(mut self, x: u32, y: u32) -> Self {
        self.cell_offset = Some((x, y));
        self
    }

    /// Stretches the image to cover `cols` × `rows` terminal cells (`c`, `r`).
    pub const fn cells(mut self, cols: u32, rows: u32) -> Self {
        self.cells = Some((cols, rows));
        self
    }

    /// Keeps the cursor in place (`C=1`) instead of advancing it past the image.
    pub const fn keep_cursor(mut self) -> Self {
        self.keep_cursor = true;
        self
    }

    /// Marks this as a virtual placement (`U=1`), rendered wherever Unicode placeholder cells
    /// reference the image (see [`crate::placeholder`]).
    pub const fn virtual_placement(mut self) -> Self {
        self.is_virtual = true;
        self
    }

    /// Sets the stacking order (`z`); negative values render behind terminal text.
    pub const fn z_index(mut self, z: i32) -> Self {
        self.z_index = z;
        self
    }

    /// Positions this placement relative to another image's placement (`P`, `Q`), offset by
    /// `cols` and `rows` cells (`H`, `V`).
    pub const fn relative_to(
        mut self,
        image: ImageId,
        placement: Option<PlacementId>,
        cols: i32,
        rows: i32,
    ) -> Self {
        self.parent = Some((image, placement, cols, rows));
        self
    }

    fn write_keys(&self, keys: &mut Command<'_>) {
        if let Some((x, y, width, height)) = self.source {
            keys.nonzero(b'x', x);
            keys.nonzero(b'y', y);
            keys.nonzero(b'w', width);
            keys.nonzero(b'h', height);
        }
        if let Some((x, y)) = self.cell_offset {
            keys.nonzero(b'X', x);
            keys.nonzero(b'Y', y);
        }
        if let Some((cols, rows)) = self.cells {
            keys.nonzero(b'c', cols);
            keys.nonzero(b'r', rows);
        }
        keys.flag(b'C', self.keep_cursor);
        keys.flag(b'U', self.is_virtual);
        keys.signed(b'z', self.z_index);
        if let Some((image, placement, cols, rows)) = self.parent {
            keys.number(b'P', image.get());
            keys.optional(b'Q', placement.map(PlacementId::get));
            keys.signed(b'H', cols);
            keys.signed(b'V', rows);
        }
    }
}

/// Uploads an image (`a=t`), and optionally displays it immediately via [`Transmit::display`] (`a=T`).
///
/// Reusing an existing [`ImageId`] replaces the stored image and drops its placements. This is
/// atomic for single-sequence uploads, though chunked uploads may not be atomic in all terminals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub struct Transmit<'a> {
    id: ImageId,
    pixels: Pixels<'a>,
    placement: Option<Placement>,
    transient: bool,
    quiet: Quiet,
    framing: Framing,
}

impl<'a> Transmit<'a> {
    /// Creates a transmit command that stores `pixels` under `id`.
    pub const fn new(id: ImageId, pixels: Pixels<'a>) -> Self {
        Self {
            id,
            pixels,
            placement: None,
            transient: false,
            quiet: Quiet::Normal,
            framing: Framing::Direct,
        }
    }

    /// Displays the image immediately using `placement` (`a=T`).
    pub const fn display(mut self, placement: Placement) -> Self {
        self.placement = Some(placement);
        self
    }

    /// Hints that the image is short-lived (`N=1`), keeping it out of kitty's disk cache and
    /// prioritizing it for eviction.
    pub const fn transient(mut self) -> Self {
        self.transient = true;
        self
    }

    /// Sets the terminal response level (`q`).
    pub const fn quiet(mut self, quiet: Quiet) -> Self {
        self.quiet = quiet;
        self
    }

    /// Sets how the escape sequence is framed (for example, [`Framing::Tmux`] passthrough).
    pub const fn framing(mut self, framing: Framing) -> Self {
        self.framing = framing;
        self
    }

    /// Appends the encoded command to `out`.
    pub fn encode(&self, out: &mut Vec<u8>) {
        let action = if self.placement.is_some() { b'T' } else { b't' };
        let mut command = Command::start(out, action, self.framing);
        command.number(b'i', self.id.get());
        let placement_id = self.placement.and_then(|placement| placement.id);
        command.optional(b'p', placement_id.map(PlacementId::get));
        self.pixels.write_keys(&mut command);
        command.flag(b'N', self.transient);
        if let Some(placement) = &self.placement {
            placement.write_keys(&mut command);
        }
        command.finish_with(self.quiet, &self.pixels, |_| {});
    }
}

/// Probes whether the terminal can load pixels without storing them (`a=q`).
///
/// The backing resource is still consumed just like a real upload: shared-memory objects are
/// unlinked and temporary files are deleted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub struct Query<'a> {
    id: ImageId,
    pixels: Pixels<'a>,
    quiet: Quiet,
    framing: Framing,
}

impl<'a> Query<'a> {
    /// Creates a query command for `pixels` tagged with `id`.
    pub const fn new(id: ImageId, pixels: Pixels<'a>) -> Self {
        Self {
            id,
            pixels,
            quiet: Quiet::Normal,
            framing: Framing::Direct,
        }
    }

    /// Sets the terminal response level (`q`).
    pub const fn quiet(mut self, quiet: Quiet) -> Self {
        self.quiet = quiet;
        self
    }

    /// Sets how the escape sequence is framed (for example, [`Framing::Tmux`] passthrough).
    pub const fn framing(mut self, framing: Framing) -> Self {
        self.framing = framing;
        self
    }

    /// Appends the encoded command to `out`.
    pub fn encode(&self, out: &mut Vec<u8>) {
        let mut command = Command::start(out, b'q', self.framing);
        command.number(b'i', self.id.get());
        self.pixels.write_keys(&mut command);
        command.finish_with(self.quiet, &self.pixels, |_| {});
    }
}

/// Graphics protocol action (`a`), also referenced by feature queries (`e`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Action {
    /// `t`: upload an image.
    Transmit,
    /// `T`: upload and immediately display an image.
    TransmitAndDisplay,
    /// `q`: query graphics support.
    Query,
    /// `p`: display a stored image.
    Put,
    /// `d`: delete placements, images, or frames.
    Delete,
    /// `f`: upload animation frame data.
    Frame,
    /// `a`: control animation playback.
    Animate,
    /// `c`: compose rectangles between animation frames.
    Compose,
}

impl Action {
    /// Returns the single-byte wire code for the `a` key.
    #[must_use]
    pub const fn code(self) -> u8 {
        match self {
            Self::Transmit => b't',
            Self::TransmitAndDisplay => b'T',
            Self::Query => b'q',
            Self::Put => b'p',
            Self::Delete => b'd',
            Self::Frame => b'f',
            Self::Animate => b'a',
            Self::Compose => b'c',
        }
    }

    /// Parses an action from its wire byte, returning `None` if unrecognized.
    #[must_use]
    pub const fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            b't' => Self::Transmit,
            b'T' => Self::TransmitAndDisplay,
            b'q' => Self::Query,
            b'p' => Self::Put,
            b'd' => Self::Delete,
            b'f' => Self::Frame,
            b'a' => Self::Animate,
            b'c' => Self::Compose,
            _ => return None,
        })
    }
}

/// Queries which keys of an [`Action`] the terminal supports (`a=q,e=…`; kitty 0.50+).
///
/// Supporting terminals echo back `e` along with every supported key and its supplied value.
/// Older terminals reply as if given an empty query, or do not reply at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub struct FeatureQuery {
    id: ImageId,
    action: Action,
    keys: [(u8, i64); 8],
    key_count: usize,
    quiet: Quiet,
    framing: Framing,
}

impl FeatureQuery {
    /// Creates a feature query for `action`, tagged with `id`.
    pub const fn new(id: ImageId, action: Action) -> Self {
        Self {
            id,
            action,
            keys: [(0, 0); 8],
            key_count: 0,
            quiet: Quiet::Normal,
            framing: Framing::Direct,
        }
    }

    /// Adds a `key=value` pair to probe (for example, `b'X', 1` for overwriting frame edits).
    ///
    /// Non-ASCII-alphabetic keys and keys beyond the first 8 are ignored.
    pub const fn with(mut self, key: u8, value: i64) -> Self {
        if key.is_ascii_alphabetic() && self.key_count < self.keys.len() {
            self.keys[self.key_count] = (key, value);
            self.key_count += 1;
        }
        self
    }

    /// Sets the terminal response level (`q`).
    pub const fn quiet(mut self, quiet: Quiet) -> Self {
        self.quiet = quiet;
        self
    }

    /// Sets how the escape sequence is framed (for example, [`Framing::Tmux`] passthrough).
    pub const fn framing(mut self, framing: Framing) -> Self {
        self.framing = framing;
        self
    }

    /// Appends the encoded command to `out`.
    pub fn encode(&self, out: &mut Vec<u8>) {
        let mut command = Command::start(out, b'q', self.framing);
        command.number(b'i', self.id.get());
        command.letter(b'e', self.action.code());
        for &(key, value) in &self.keys[..self.key_count] {
            command.integer(key, value);
        }
        command.finish(self.quiet);
    }
}

/// Displays a previously uploaded image (`a=p`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub struct Put {
    id: ImageId,
    placement: Placement,
    quiet: Quiet,
    framing: Framing,
}

impl Put {
    /// Creates a command to display image `id` with `placement`.
    pub const fn new(id: ImageId, placement: Placement) -> Self {
        Self {
            id,
            placement,
            quiet: Quiet::Normal,
            framing: Framing::Direct,
        }
    }

    /// Sets the terminal response level (`q`).
    pub const fn quiet(mut self, quiet: Quiet) -> Self {
        self.quiet = quiet;
        self
    }

    /// Sets how the escape sequence is framed (for example, [`Framing::Tmux`] passthrough).
    pub const fn framing(mut self, framing: Framing) -> Self {
        self.framing = framing;
        self
    }

    /// Appends the encoded command to `out`.
    pub fn encode(&self, out: &mut Vec<u8>) {
        let mut command = Command::start(out, b'p', self.framing);
        command.number(b'i', self.id.get());
        command.optional(b'p', self.placement.id.map(PlacementId::get));
        self.placement.write_keys(&mut command);
        command.finish(self.quiet);
    }
}

/// Edits a rectangle of an existing frame in place or appends a new animation frame (`a=f`).
///
/// [`FrameEdit::root`] is used for live updates: it overwrites a region of the displayed image
/// atomically (even across chunks) while preserving existing placements.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub struct FrameEdit<'a> {
    id: ImageId,
    pixels: Pixels<'a>,
    origin: (u32, u32),
    edit: Option<NonZeroU32>,
    base: Option<NonZeroU32>,
    overwrite: bool,
    background: Option<u32>,
    gap: Option<i32>,
    transient: bool,
    old_kitty: bool,
    quiet: Quiet,
    framing: Framing,
}

impl<'a> FrameEdit<'a> {
    /// Appends a new animation frame to image `id`, initialized to transparent black.
    pub const fn new(id: ImageId, pixels: Pixels<'a>) -> Self {
        Self {
            id,
            pixels,
            origin: (0, 0),
            edit: None,
            base: None,
            overwrite: false,
            background: None,
            gap: None,
            transient: false,
            old_kitty: false,
            quiet: Quiet::Normal,
            framing: Framing::Direct,
        }
    }

    /// Overwrites pixels in the root frame (frame 1) at `(x, y)` (`a=f,r=1,X=1`).
    pub const fn root(id: ImageId, pixels: Pixels<'a>, x: u32, y: u32) -> Self {
        Self::new(id, pixels)
            .edit(NonZeroU32::MIN)
            .at(x, y)
            .overwrite()
    }

    /// Sets the top-left pixel offset `(x, y)` within the target frame (`x`, `y`).
    pub const fn at(mut self, x: u32, y: u32) -> Self {
        self.origin = (x, y);
        self
    }

    /// Edits an existing 1-based frame (`r`) in place instead of appending a new one.
    pub const fn edit(mut self, frame: NonZeroU32) -> Self {
        self.edit = Some(frame);
        self
    }

    /// Initializes a new frame by copying an existing 1-based frame (`c`) instead of transparent
    /// black.
    pub const fn base(mut self, frame: NonZeroU32) -> Self {
        self.base = Some(frame);
        self
    }

    /// Replaces destination pixels directly (`X=1`) instead of alpha-blending over them.
    pub const fn overwrite(mut self) -> Self {
        self.overwrite = true;
        self
    }

    /// Fills a new frame with `rgba` (`Y`, packed as `0xRRGGBBAA`) instead of transparent black.
    pub const fn background(mut self, rgba: u32) -> Self {
        self.background = Some(rgba);
        self
    }

    /// Sets the display duration for this frame in milliseconds (`z`).
    ///
    /// A negative value creates a gapless hidden frame useful as a compositing base.
    pub const fn gap(mut self, milliseconds: i32) -> Self {
        self.gap = Some(milliseconds);
        self
    }

    /// Hints that this frame data is short-lived (`N=1`).
    pub const fn transient(mut self) -> Self {
        self.transient = true;
        self
    }

    /// Adds keys that work around two bugs in kitty before 0.49.
    ///
    /// For multi-chunk edits, those versions read the target frame (`r`) from the last chunk and
    /// add a hidden frame if it is missing, so this repeats `r` on every chunk. Versions 0.45
    /// through 0.48 also ignore `X=1` and use `C=1` to overwrite pixels. The protocol has neither
    /// key in these places, so use this only for those versions.
    pub const fn for_old_kitty(mut self) -> Self {
        self.old_kitty = true;
        self
    }

    /// Sets the terminal response level (`q`).
    pub const fn quiet(mut self, quiet: Quiet) -> Self {
        self.quiet = quiet;
        self
    }

    /// Sets how the escape sequence is framed (for example, [`Framing::Tmux`] passthrough).
    pub const fn framing(mut self, framing: Framing) -> Self {
        self.framing = framing;
        self
    }

    /// Appends the encoded command to `out`.
    pub fn encode(&self, out: &mut Vec<u8>) {
        let mut command = Command::start(out, b'f', self.framing);
        command.number(b'i', self.id.get());
        self.pixels.write_keys(&mut command);
        command.flag(b'N', self.transient);
        command.nonzero(b'x', self.origin.0);
        command.nonzero(b'y', self.origin.1);
        command.optional(b'c', self.base.map(NonZeroU32::get));
        command.optional(b'r', self.edit.map(NonZeroU32::get));
        if let Some(gap) = self.gap {
            command.signed(b'z', gap);
        }
        command.flag(b'X', self.overwrite);
        command.flag(b'C', self.overwrite && self.old_kitty);
        command.optional(b'Y', self.background);
        command.finish_with(self.quiet, &self.pixels, |chunk| {
            chunk.letter(b'a', b'f');
            if self.old_kitty {
                chunk.optional(b'r', self.edit.map(NonZeroU32::get));
            }
        });
    }
}

/// Deletes placements, stored images, or animation frames (`a=d`).
///
/// By default only placements are removed; call [`Delete::free`] to also free image data when no
/// placements remain (the uppercase `d` variants). Note that any delete command aborts an
/// in-progress chunked upload, making a harmless delete a convenient way to reset partial state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub struct Delete {
    target: Target,
    free: bool,
    quiet: Quiet,
    framing: Framing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    Visible,
    Image(ImageId, Option<PlacementId>),
    Range(ImageId, ImageId),
    AtCursor,
    Cell(u32, u32, Option<i32>),
    Column(u32),
    Row(u32),
    ZIndex(i32),
    Frames(ImageId),
}

impl Delete {
    const fn of(target: Target) -> Self {
        Self {
            target,
            free: false,
            quiet: Quiet::Normal,
            framing: Framing::Direct,
        }
    }

    /// Deletes all visible placements on screen (`d=a`).
    pub const fn visible() -> Self {
        Self::of(Target::Visible)
    }

    /// Deletes all placements of image `id` (`d=i`).
    pub const fn image(id: ImageId) -> Self {
        Self::of(Target::Image(id, None))
    }

    /// Deletes a single placement of image `id` (`d=i` with `p`).
    pub const fn placement(id: ImageId, placement: PlacementId) -> Self {
        Self::of(Target::Image(id, Some(placement)))
    }

    /// Deletes images with ids in the inclusive range `first..=last` (`d=r`; kitty 0.33+).
    pub const fn range(first: ImageId, last: ImageId) -> Self {
        Self::of(Target::Range(first, last))
    }

    /// Deletes placements intersecting the cursor cell (`d=c`).
    pub const fn at_cursor() -> Self {
        Self::of(Target::AtCursor)
    }

    /// Deletes placements intersecting the zero-based cell `(col, row)` (`d=p`).
    pub const fn cell(col: u32, row: u32) -> Self {
        Self::of(Target::Cell(col, row, None))
    }

    /// Deletes placements with stacking order `z` intersecting zero-based cell `(col, row)` (`d=q`).
    pub const fn cell_at_z(col: u32, row: u32, z: i32) -> Self {
        Self::of(Target::Cell(col, row, Some(z)))
    }

    /// Deletes placements intersecting zero-based column `col` (`d=x`).
    pub const fn column(col: u32) -> Self {
        Self::of(Target::Column(col))
    }

    /// Deletes placements intersecting zero-based row `row` (`d=y`).
    pub const fn row(row: u32) -> Self {
        Self::of(Target::Row(row))
    }

    /// Deletes placements with stacking order `z` (`d=z`).
    pub const fn z_index(z: i32) -> Self {
        Self::of(Target::ZIndex(z))
    }

    /// Deletes animation frames of image `id`, keeping only the root frame (`d=f`).
    pub const fn frames(id: ImageId) -> Self {
        Self::of(Target::Frames(id))
    }

    /// Also frees stored image data for any image left without placements (uppercase `d`).
    pub const fn free(mut self) -> Self {
        self.free = true;
        self
    }

    /// Sets the terminal response level (`q`).
    ///
    /// Terminals normally do not reply to delete commands, but [`Quiet::Silent`] guarantees it.
    pub const fn quiet(mut self, quiet: Quiet) -> Self {
        self.quiet = quiet;
        self
    }

    /// Sets how the escape sequence is framed (for example, [`Framing::Tmux`] passthrough).
    pub const fn framing(mut self, framing: Framing) -> Self {
        self.framing = framing;
        self
    }

    /// Appends the encoded command to `out`.
    pub fn encode(&self, out: &mut Vec<u8>) {
        let mut command = Command::start(out, b'd', self.framing);
        let target = match self.target {
            Target::Visible => b'a',
            Target::Image(..) => b'i',
            Target::Range(..) => b'r',
            Target::AtCursor => b'c',
            Target::Cell(_, _, None) => b'p',
            Target::Cell(_, _, Some(_)) => b'q',
            Target::Column(_) => b'x',
            Target::Row(_) => b'y',
            Target::ZIndex(_) => b'z',
            Target::Frames(_) => b'f',
        };
        command.letter(
            b'd',
            if self.free {
                target.to_ascii_uppercase()
            } else {
                target
            },
        );
        match self.target {
            Target::Visible | Target::AtCursor => {}
            Target::Image(id, placement) => {
                command.number(b'i', id.get());
                command.optional(b'p', placement.map(PlacementId::get));
            }
            Target::Range(first, last) => {
                command.number(b'x', first.get());
                command.number(b'y', last.get());
            }
            Target::Cell(col, row, z) => {
                command.number(b'x', col.saturating_add(1));
                command.number(b'y', row.saturating_add(1));
                command.signed(b'z', z.unwrap_or(0));
            }
            Target::Column(col) => command.number(b'x', col.saturating_add(1)),
            Target::Row(row) => command.number(b'y', row.saturating_add(1)),
            Target::ZIndex(z) => command.signed(b'z', z),
            Target::Frames(id) => command.number(b'i', id.get()),
        }
        command.finish(self.quiet);
    }
}

/// Playback state for a terminal-driven animation (`s` in `a=a`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AnimationState {
    /// Paused on the current frame (`s=1`).
    Stopped,
    /// Playing, waiting at the last frame for additional frames (`s=2`).
    Loading,
    /// Playing continuously in a loop (`s=3`).
    Running,
}

/// Controls animation playback, current frame, or frame timing (`a=a`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub struct AnimationControl {
    id: ImageId,
    state: Option<AnimationState>,
    loops: Option<NonZeroU32>,
    frame: Option<NonZeroU32>,
    current: Option<NonZeroU32>,
    gap: Option<i32>,
    quiet: Quiet,
    framing: Framing,
}

impl AnimationControl {
    /// Creates an animation control command for image `id` with no changes configured yet.
    pub const fn new(id: ImageId) -> Self {
        Self {
            id,
            state: None,
            loops: None,
            frame: None,
            current: None,
            gap: None,
            quiet: Quiet::Normal,
            framing: Framing::Direct,
        }
    }

    /// Sets the animation playback state (`s`).
    pub const fn state(mut self, state: AnimationState) -> Self {
        self.state = Some(state);
        self
    }

    /// Sets the loop count (`v`): `1` loops forever, while `n > 1` plays `n - 1` times.
    pub const fn loops(mut self, loops: NonZeroU32) -> Self {
        self.loops = Some(loops);
        self
    }

    /// Jumps to 1-based frame `frame` (`c`).
    pub const fn current_frame(mut self, frame: NonZeroU32) -> Self {
        self.current = Some(frame);
        self
    }

    /// Sets the display duration after 1-based frame `frame` to `milliseconds` (`r`, `z`).
    pub const fn frame_gap(mut self, frame: NonZeroU32, milliseconds: i32) -> Self {
        self.frame = Some(frame);
        self.gap = Some(milliseconds);
        self
    }

    /// Sets the terminal response level (`q`).
    pub const fn quiet(mut self, quiet: Quiet) -> Self {
        self.quiet = quiet;
        self
    }

    /// Sets how the escape sequence is framed (for example, [`Framing::Tmux`] passthrough).
    pub const fn framing(mut self, framing: Framing) -> Self {
        self.framing = framing;
        self
    }

    /// Appends the encoded command to `out`.
    pub fn encode(&self, out: &mut Vec<u8>) {
        let mut command = Command::start(out, b'a', self.framing);
        command.number(b'i', self.id.get());
        if let Some(state) = self.state {
            let code = match state {
                AnimationState::Stopped => 1,
                AnimationState::Loading => 2,
                AnimationState::Running => 3,
            };
            command.number(b's', code);
        }
        command.optional(b'v', self.loops.map(NonZeroU32::get));
        command.optional(b'r', self.frame.map(NonZeroU32::get));
        command.optional(b'c', self.current.map(NonZeroU32::get));
        if let Some(gap) = self.gap {
            command.signed(b'z', gap);
        }
        command.finish(self.quiet);
    }
}

/// Copies a rectangle from one animation frame onto another (`a=c`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub struct Compose {
    id: ImageId,
    source: NonZeroU32,
    destination: NonZeroU32,
    size: Option<(u32, u32)>,
    source_origin: (u32, u32),
    destination_origin: (u32, u32),
    overwrite: bool,
    quiet: Quiet,
    framing: Framing,
}

impl Compose {
    /// Creates a compose command that blends all of 1-based frame `source` onto `destination`
    /// (`r`, `c`).
    pub const fn new(id: ImageId, source: NonZeroU32, destination: NonZeroU32) -> Self {
        Self {
            id,
            source,
            destination,
            size: None,
            source_origin: (0, 0),
            destination_origin: (0, 0),
            overwrite: false,
            quiet: Quiet::Normal,
            framing: Framing::Direct,
        }
    }

    /// Restricts the copy to a `width` × `height` pixel rectangle (`w`, `h`).
    pub const fn size(mut self, width: u32, height: u32) -> Self {
        self.size = Some((width, height));
        self
    }

    /// Sets the top-left source pixel offset `(x, y)` (`X`, `Y`).
    pub const fn from(mut self, x: u32, y: u32) -> Self {
        self.source_origin = (x, y);
        self
    }

    /// Sets the top-left destination pixel offset `(x, y)` (`x`, `y`).
    pub const fn to(mut self, x: u32, y: u32) -> Self {
        self.destination_origin = (x, y);
        self
    }

    /// Replaces destination pixels directly (`C=1`) instead of alpha-blending over them.
    pub const fn overwrite(mut self) -> Self {
        self.overwrite = true;
        self
    }

    /// Sets the terminal response level (`q`).
    pub const fn quiet(mut self, quiet: Quiet) -> Self {
        self.quiet = quiet;
        self
    }

    /// Sets how the escape sequence is framed (for example, [`Framing::Tmux`] passthrough).
    pub const fn framing(mut self, framing: Framing) -> Self {
        self.framing = framing;
        self
    }

    /// Appends the encoded command to `out`.
    pub fn encode(&self, out: &mut Vec<u8>) {
        let mut command = Command::start(out, b'c', self.framing);
        command.number(b'i', self.id.get());
        command.number(b'r', self.source.get());
        command.number(b'c', self.destination.get());
        command.nonzero(b'x', self.destination_origin.0);
        command.nonzero(b'y', self.destination_origin.1);
        if let Some((width, height)) = self.size {
            command.nonzero(b'w', width);
            command.nonzero(b'h', height);
        }
        command.nonzero(b'X', self.source_origin.0);
        command.nonzero(b'Y', self.source_origin.1);
        command.flag(b'C', self.overwrite);
        command.finish(self.quiet);
    }
}

/// Low-level writer for a Kitty graphics APC sequence (`ESC _ G key=value,...;payload ESC \`).
struct Command<'o> {
    out: &'o mut Vec<u8>,
    framing: Framing,
    first: bool,
}

/// Worst-case per-chunk non-payload overhead (unframed): `;`, `ESC \`, `ESC _ G` and
/// `a=f,r=2,q=2,m=1`.
const CHUNK_FRAMING: usize = 24;

/// Additional per-chunk overhead for tmux passthrough: `ESC P tmux;`, doubled escapes, and `ESC \`.
const TMUX_FRAMING: usize = 11;

impl<'o> Command<'o> {
    fn start(out: &'o mut Vec<u8>, action: u8, framing: Framing) -> Self {
        let mut command = Self {
            out,
            framing,
            first: true,
        };
        command.begin();
        command.letter(b'a', action);
        command
    }

    fn begin(&mut self) {
        self.framing.open(self.out);
        self.framing.escape(self.out);
        self.out.extend_from_slice(b"_G");
    }

    fn end(&mut self) {
        self.framing.escape(self.out);
        self.out.push(b'\\');
        self.framing.close(self.out);
    }

    fn finish(mut self, quiet: Quiet) {
        self.quiet(quiet);
        self.end();
    }

    /// Writes `q`, base64-encodes the payload (chunking large inline payloads into `CHUNK_LEN`
    /// sequences), and terminates the command. Non-inline paths/names are never chunked.
    ///
    /// `continue_with` writes any extra keys (beyond `q` and `m`) on continuation chunks.
    fn finish_with(mut self, quiet: Quiet, pixels: &Pixels<'_>, continue_with: impl Fn(&mut Self)) {
        self.quiet(quiet);
        let payload = pixels.medium.payload();
        let per_chunk = CHUNK_LEN / 4 * 3;
        if !matches!(pixels.medium, Medium::Inline(_)) || payload.len() <= per_chunk {
            if !payload.is_empty() {
                self.out.push(b';');
                base64::encode(payload, self.out);
            }
            self.end();
            return;
        }
        let chunks = payload.chunks(per_chunk);
        let mut remaining = chunks.len();
        let framing = match self.framing {
            Framing::Direct => CHUNK_FRAMING,
            Framing::Tmux => CHUNK_FRAMING + TMUX_FRAMING,
        };
        self.out
            .reserve(base64::encoded_len(payload.len()) + remaining * framing);
        for chunk in chunks {
            remaining -= 1;
            self.number(b'm', u32::from(remaining > 0));
            self.out.push(b';');
            base64::encode(chunk, self.out);
            self.end();
            if remaining > 0 {
                self.begin();
                self.first = true;
                continue_with(&mut self);
                self.quiet(quiet);
            }
        }
    }

    fn quiet(&mut self, quiet: Quiet) {
        if quiet != Quiet::Normal {
            self.number(b'q', quiet.code());
        }
    }

    fn key(&mut self, key: u8) {
        if !self.first {
            self.out.push(b',');
        }
        self.first = false;
        self.out.push(key);
        self.out.push(b'=');
    }

    fn letter(&mut self, key: u8, value: u8) {
        self.key(key);
        self.out.push(value);
    }

    fn number(&mut self, key: u8, value: u32) {
        self.key(key);
        push_decimal(self.out, u64::from(value));
    }

    fn integer(&mut self, key: u8, value: i64) {
        self.key(key);
        if value < 0 {
            self.out.push(b'-');
        }
        push_decimal(self.out, value.unsigned_abs());
    }

    fn signed(&mut self, key: u8, value: i32) {
        if value != 0 {
            self.integer(key, i64::from(value));
        }
    }

    fn nonzero(&mut self, key: u8, value: u32) {
        if value != 0 {
            self.number(key, value);
        }
    }

    fn optional(&mut self, key: u8, value: Option<u32>) {
        if let Some(value) = value {
            self.number(key, value);
        }
    }

    fn flag(&mut self, key: u8, on: bool) {
        if on {
            self.number(key, 1);
        }
    }
}
