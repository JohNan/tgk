//! Execution of Kitty graphics commands inside [`Model`].

use std::sync::Arc;

use super::command::Command;
use super::media::{Media, MediaError};
use super::raster::blend_over;
use super::rules::Rule;
use super::store::{Anchor, Image, Placement};
use super::{Model, usize_from};
use crate::base64;
use crate::encode::push_decimal;
use crate::kitty::{CHUNK_LEN, TEMPORARY_FILE_MARKER};

const MAX_DIMENSION: u32 = 10_000;
const MAX_DATA: usize = 400_000_000;

type Failure = (&'static str, &'static str);

const NOT_FOUND: Failure = ("ENOENT", "image not found");
const UNREADABLE: Failure = ("EBADF", "failed to read the image data");
const NOT_INFLATED: Failure = ("EINVAL", "failed to inflate");
const BAD_PNG: Failure = ("EBADPNG", "failed to decode the PNG data");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Purpose {
    Transmit,
    Query,
    Edit,
}

/// Active chunked upload state accumulated across chunks.
#[derive(Debug, Clone)]
pub(super) struct Load {
    command: Command,
    purpose: Purpose,
    data: Vec<u8>,
    /// Effective `q` level (from the first chunk unless overridden by a later chunk).
    quiet: u32,
    /// Effective image id (explicit or assigned for an image number).
    id: u32,
    /// Original stacking index when replacing an existing image.
    slot: Option<usize>,
    /// 1-based frame to edit (`r`), or `0` to add one.
    frame: u32,
}

#[derive(Debug, Clone, Copy, Default)]
struct ReplyKeys {
    id: u32,
    number: u32,
    placement: u32,
    frame: u32,
}

impl ReplyKeys {
    fn of(command: &Command) -> Self {
        Self {
            id: command.id(),
            number: command.image_number(),
            placement: command.placement(),
            frame: 0,
        }
    }
}

struct Pixels {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
    rgb: bool,
}

impl<M: Media> Model<M> {
    /// Handles an unwrapped graphics APC written directly to tmux (silently dropped by tmux).
    pub(super) fn discarded_by_tmux(&mut self, body: &[u8]) {
        let Some(body) = body.strip_prefix(b"G") else {
            return;
        };
        let control = body.split(|&byte| byte == b';').next().unwrap_or_default();
        let query = Command::parse(control).is_ok_and(|command| command.letter(b'a') == Some(b'q'));
        if !query && self.identified {
            self.control.clear();
            self.control
                .extend_from_slice(&control[..control.len().min(80)]);
            self.violate_in(
                format!(
                    "graphics command written to tmux ({})",
                    String::from_utf8_lossy(&self.control)
                ),
                Rule::Unwrapped,
            );
        }
    }

    pub(super) fn apc(&mut self, body: &[u8]) {
        let Some(body) = body.strip_prefix(b"G") else {
            return;
        };
        self.commands += 1;
        let (control, payload) = match body.iter().position(|&byte| byte == b';') {
            Some(split) => (&body[..split], &body[split + 1..]),
            None => (body, &body[body.len()..]),
        };
        self.control.clear();
        self.control
            .extend_from_slice(&control[..control.len().min(80)]);
        let command = match Command::parse(control) {
            Ok(command) => command,
            Err(reason) => return self.violate(Rule::Malformed { reason }),
        };
        if payload.len() > CHUNK_LEN {
            self.violate(Rule::Oversized { len: payload.len() });
        }
        let chunked = command.medium() == b'd' && command.more();
        if chunked && payload.len() % 4 != 0 {
            // Terminals decode each chunk independently, so a split base64 quad is invalid.
            return self.violate(Rule::UnalignedChunk { len: payload.len() });
        }
        if self.load.is_some() {
            return self.during_load(command, payload);
        }
        if continues(&command) {
            return self.violate(Rule::OrphanChunk);
        }
        if let Some(data) = self.decode(payload) {
            self.execute(command, data);
        }
    }

    fn decode(&mut self, payload: &[u8]) -> Option<Vec<u8>> {
        let mut data = Vec::new();
        match base64::decode(payload, &mut data) {
            Ok(()) => Some(data),
            Err(error) => {
                let reason = format!("{error} in payload");
                self.violate(Rule::Malformed { reason });
                None
            }
        }
    }

    fn execute(&mut self, command: Command, data: Vec<u8>) {
        if command.id() != 0 && command.image_number() != 0 {
            self.violate(Rule::Malformed {
                reason: "both image id and image number specified".to_owned(),
            });
            let failure = ("EINVAL", "image id and number are mutually exclusive");
            return self.reply(ReplyKeys::of(&command), command.quiet(), Err(failure));
        }
        match command.action() {
            b't' | b'T' => self.begin(command, Purpose::Transmit, data),
            b'q' if command.has(b'e') => self.feature_query(&command),
            b'q' => self.begin(command, Purpose::Query, data),
            b'f' => self.begin(command, Purpose::Edit, data),
            b'p' => self.put(&command),
            b'd' => self.delete(&command),
            b'c' => self.compose(&command),
            _ => self.violate(Rule::Unsupported {
                feature: "animation control (a=a)",
            }),
        }
    }

    fn during_load(&mut self, command: Command, payload: &[u8]) {
        let Some(load) = self.load.as_mut() else {
            return;
        };
        if continues(&command) {
            let wrong_action = command.has(b'a') && load.purpose != Purpose::Edit;
            let names_frame = command.has(b'r') && !self.old_kitty;
            if wrong_action || names_frame || command.quiet() != load.command.quiet() {
                self.violate(Rule::ContinuationKeys);
            }
            return self.extend_load(&command, payload);
        }
        self.violate(Rule::Interleaved);
        let inline = command.medium() == b'd';
        match command.action() {
            // Feature queries don't load data and leave the active chunked upload intact.
            b'q' if command.has(b'e') => self.feature_query(&command),
            // Real terminals treat interleaved inline payloads as continuations of the active upload.
            b't' | b'T' | b'q' | b'f' if inline => self.extend_load(&command, payload),
            // Deletions and non-inline uploads abort the active chunked upload.
            action => {
                if matches!(action, b't' | b'T' | b'q' | b'f' | b'd') {
                    self.load = None;
                }
                if let Some(data) = self.decode(payload) {
                    self.execute(command, data);
                }
            }
        }
    }

    fn extend_load(&mut self, command: &Command, payload: &[u8]) {
        let Some(load) = self.load.as_mut() else {
            return;
        };
        if let Err(error) = base64::decode(payload, &mut load.data) {
            let reason = format!("{error} in payload");
            return self.violate(Rule::Malformed { reason });
        }
        if command.quiet() != 0 {
            load.quiet = command.quiet();
        }
        if self.old_kitty {
            load.frame = command.get(b'r');
        }
        if !command.more()
            && let Some(load) = self.load.take()
        {
            self.complete(load);
        }
    }

    fn begin(&mut self, command: Command, purpose: Purpose, data: Vec<u8>) {
        let (id, number) = (command.id(), command.image_number());
        let chunked = command.medium() == b'd' && command.more();
        if id == 0 && number == 0 {
            self.violate(Rule::MissingImageId);
        }
        let mut assigned = id;
        let mut slot = None;
        match purpose {
            Purpose::Transmit => {
                if number != 0 {
                    self.violate(Rule::PileUp);
                    assigned = self.screen().store.free_id();
                } else if let Some(index) = self.screen().store.find(id)
                    && !self.keeps_replaced
                {
                    // Reusing an image id immediately deletes the previous image and its placements.
                    if chunked {
                        self.violate(Rule::ChunkedReplacement { id });
                    }
                    self.screen_mut().store.images.remove(index);
                    slot = Some(index);
                }
            }
            Purpose::Query => {
                if id == 0 {
                    // Terminals only reply to queries carrying an explicit image id.
                    if number != 0 {
                        self.violate(Rule::MissingImageId);
                    }
                    return;
                }
            }
            Purpose::Edit => {
                if id == 0 && number == 0 {
                    return;
                }
                let Some(index) = self.screen().store.lookup(id, number) else {
                    self.unknown_image(id, number);
                    let keys = ReplyKeys::of(&command);
                    return self.reply(keys, command.quiet(), Err(NOT_FOUND));
                };
                if self.snapshot.is_some() && command.get(b'r') == 1 {
                    self.violate(Rule::FrameEditInSynchronizedUpdate);
                }
                let image = &self.screen().store.images[index];
                let (rgb, image_id) = (image.rgb, image.id);
                // PNG edits are checked for translucent pixels once decoded.
                if rgb && !matches!(command.get(b'f'), 24 | 100) {
                    self.violate(Rule::RgbaEditOfRgbImage { id: image_id });
                }
                assigned = image_id;
            }
        }
        let mut load = Load {
            quiet: command.quiet(),
            frame: command.get(b'r'),
            command,
            purpose,
            data,
            id: assigned,
            slot,
        };
        if chunked {
            if load.command.letter(b'o').is_none()
                && let Some(size) = raw_size(&load.command)
            {
                let size = size.min(MAX_DATA);
                load.data.reserve(size.saturating_sub(load.data.len()));
            }
            self.load = Some(load);
        } else {
            self.complete(load);
        }
    }

    fn complete(&mut self, load: Load) {
        let Load {
            command,
            purpose,
            data,
            quiet,
            id,
            slot,
            frame,
        } = load;
        let mut keys = ReplyKeys::of(&command);
        keys.id = id;
        let pixels = self.pixels(&command, purpose, data);
        match purpose {
            Purpose::Query => {
                let keys = ReplyKeys {
                    id,
                    ..ReplyKeys::default()
                };
                self.reply(keys, quiet, pixels.map(|_| ()));
            }
            Purpose::Transmit => {
                let pixels = match pixels {
                    Ok(pixels) => pixels,
                    Err(failure) => return self.reply(keys, quiet, Err(failure)),
                };
                let image = Image {
                    id,
                    number: command.image_number(),
                    width: pixels.width,
                    height: pixels.height,
                    rgba: Arc::new(pixels.rgba),
                    frames: Vec::new(),
                    rgb: pixels.rgb,
                    transient: command.get(b'N') & 1 == 1,
                    version: 1,
                    placements: Vec::new(),
                };
                let store = &mut self.screen_mut().store;
                // Remove any previous image kept visible until this replacement finished.
                let replaced = store.find(id).inspect(|&index| {
                    store.images.remove(index);
                });
                let slot = slot.or(replaced).unwrap_or(usize::MAX);
                let index = slot.min(store.images.len());
                store.images.insert(index, image);
                self.reply(keys, quiet, Ok(()));
                let placed = command.action() == b'T' && self.place(&command, index);
                if !placed && id == 0 {
                    // Nothing could ever show an image without an id or a number.
                    self.screen_mut().store.images.remove(index);
                }
            }
            Purpose::Edit => {
                let frames = self.image(id).map_or(0, Image::frame_count);
                // Omitting `r=` or naming a nonexistent frame appends a new frame.
                let frame = match usize_from(frame) {
                    number if (1..=frames).contains(&number) => number,
                    _ => frames + 1,
                };
                keys.frame = u32::try_from(frame).unwrap_or(u32::MAX);
                let result = pixels.and_then(|pixels| self.edit(&command, id, frame, &pixels));
                self.reply(keys, quiet, result);
            }
        }
    }

    /// Reads, inflates and decodes the pixel data of a command.
    fn pixels(
        &mut self,
        command: &Command,
        purpose: Purpose,
        data: Vec<u8>,
    ) -> Result<Pixels, Failure> {
        let format = format(command).ok_or(("EINVAL", "unsupported format"))?;
        let compressed = command.letter(b'o') == Some(b'z');
        let (width, height) = (command.get(b's'), command.get(b'v'));
        let raw_size = raw_size(command);
        let bytes = match command.medium() {
            b'd' => data,
            medium => {
                let whole = self.read_medium(command, medium, &data)?;
                // Without `S=`, terminals trim raw shared-memory reads to the expected pixel byte
                // count (macOS page-aligns shm objects), while regular files are read to EOF.
                let default_len = (medium == b's' && !compressed)
                    .then_some(raw_size)
                    .flatten();
                slice(whole, command, default_len)?
            }
        };
        let bytes = if compressed {
            self.inflate(&bytes, raw_size.unwrap_or(MAX_DATA))?
        } else {
            bytes
        };
        if format == 100 {
            return self.decode_png(&bytes);
        }
        if width == 0 || height == 0 {
            return Err(("EINVAL", "dimensions required"));
        }
        if width > MAX_DIMENSION || height > MAX_DIMENSION {
            return Err(("EINVAL", "dimensions too large"));
        }
        let expected = raw_size.ok_or(("EINVAL", "dimensions too large"))?;
        let mut bytes = bytes;
        match purpose {
            Purpose::Edit if bytes.len() < expected => {
                return Err(("ENODATA", "insufficient image data"));
            }
            Purpose::Edit => bytes.truncate(expected),
            Purpose::Transmit | Purpose::Query if bytes.len() != expected => {
                return Err(("EINVAL", "image data does not match its dimensions"));
            }
            Purpose::Transmit | Purpose::Query => {}
        }
        let rgba = if format == 24 {
            bytes
                .as_chunks::<3>()
                .0
                .iter()
                .flat_map(|&[red, green, blue]| [red, green, blue, 255])
                .collect()
        } else {
            bytes
        };
        Ok(Pixels {
            width,
            height,
            rgba,
            rgb: format == 24,
        })
    }

    fn read_medium(
        &mut self,
        command: &Command,
        medium: u8,
        name: &[u8],
    ) -> Result<Vec<u8>, Failure> {
        match medium {
            b's' => {
                if !command.has(b'S') {
                    self.violate(Rule::SharedMemoryWithoutSize);
                }
                if !self.shared_memory_names.insert(name.to_vec()) {
                    let name = String::from_utf8_lossy(name).into_owned();
                    self.violate(Rule::SharedMemoryReused { name });
                }
                self.media.take_shared_memory(name).map_err(|_| UNREADABLE)
            }
            b't' => {
                let marker = TEMPORARY_FILE_MARKER.as_bytes();
                if !name.windows(marker.len()).any(|window| window == marker) {
                    return Err(("EINVAL", "temporary file not named correctly"));
                }
                self.media.take_file(name).map_err(|_| UNREADABLE)
            }
            _ => self.media.read_file(name).map_err(|_| UNREADABLE),
        }
    }

    fn inflate(&mut self, data: &[u8], limit: usize) -> Result<Vec<u8>, Failure> {
        match self.media.inflate(data, limit) {
            Ok(inflated) => Ok(inflated),
            Err(MediaError::Unsupported) => {
                self.violate(Rule::Unsupported {
                    feature: "zlib compression with media that cannot inflate",
                });
                Err(NOT_INFLATED)
            }
            Err(_) => Err(NOT_INFLATED),
        }
    }

    fn decode_png(&mut self, data: &[u8]) -> Result<Pixels, Failure> {
        let decoded = match self.media.decode_png(data) {
            Ok(decoded) => decoded,
            Err(MediaError::Unsupported) => {
                self.violate(Rule::Unsupported {
                    feature: "PNG data with media that cannot decode it",
                });
                return Err(BAD_PNG);
            }
            Err(_) => return Err(BAD_PNG),
        };
        let size = u64::from(decoded.width) * u64::from(decoded.height) * 4;
        if decoded.width == 0
            || decoded.height == 0
            || decoded.width > MAX_DIMENSION
            || decoded.height > MAX_DIMENSION
            || u64::try_from(decoded.rgba.len()).ok() != Some(size)
        {
            return Err(BAD_PNG);
        }
        Ok(Pixels {
            width: decoded.width,
            height: decoded.height,
            rgba: decoded.rgba,
            rgb: false,
        })
    }

    /// Writes `patch` onto 1-based frame `number` of image `id`, adding the frame if it is new.
    fn edit(
        &mut self,
        command: &Command,
        id: u32,
        number: usize,
        patch: &Pixels,
    ) -> Result<(), Failure> {
        let translucent = patch
            .rgba
            .iter()
            .skip(3)
            .step_by(4)
            .any(|&alpha| alpha != 255);
        if translucent && command.get(b'f') == 100 && self.image(id).is_some_and(Image::is_rgb) {
            self.violate(Rule::RgbaEditOfRgbImage { id });
        }
        let overwrite = if self.old_kitty { b'C' } else { b'X' };
        let store = &mut self.screen_mut().store;
        let image = store
            .find(id)
            .map(|index| &mut store.images[index])
            .ok_or(NOT_FOUND)?;
        if patch.width > image.width || patch.height > image.height {
            return Err(("EINVAL", "frame larger than the image"));
        }
        if number > image.frame_count() {
            // Initialize new frames as a copy of base frame `c`, or fill them with color `Y`.
            let base = match usize_from(command.get(b'c')) {
                0 => {
                    let pixels = usize_from(image.width) * usize_from(image.height);
                    command.get(b'Y').to_be_bytes().repeat(pixels)
                }
                base => image
                    .frame(base)
                    .ok_or(("EINVAL", "no such base frame"))?
                    .to_vec(),
            };
            image.frames.push(Arc::new(base));
        }
        // RGB patches are opaque so they replace directly; RGBA patches blend unless `X=1`.
        let replace = command.get(overwrite) == 1 || patch.rgb;
        let (x, y) = (command.get(b'x'), command.get(b'y'));
        let (image_width, image_height) = (image.width, image.height);
        let rgba = image.frame_mut(number).ok_or(NOT_FOUND)?;
        if x < image_width && y < image_height {
            // Clip any part of the patch that extends past the image edges.
            let columns = usize_from((image_width - x).min(patch.width)) * 4;
            let rows = patch.rgba.chunks_exact(usize_from(patch.width) * 4);
            let rows = rows.map(|row| &row[..columns]);
            let rows = rows.take(usize_from(image_height - y));
            write_rows(rgba, image_width, (x, y), rows, replace);
        }
        image.version += u64::from(number == 1);
        Ok(())
    }

    /// Copies a rectangle from one frame onto another in the same image (`a=c`).
    fn compose(&mut self, command: &Command) {
        let (id, number) = (command.id(), command.image_number());
        if id == 0 && number == 0 {
            return self.violate(Rule::MissingImageId);
        }
        let keys = ReplyKeys {
            id,
            number,
            ..ReplyKeys::default()
        };
        let Some(index) = self.screen().store.lookup(id, number) else {
            self.unknown_image(id, number);
            return self.reply(keys, command.quiet(), Err(NOT_FOUND));
        };
        if self.snapshot.is_some() && command.get(b'c') == 1 {
            self.violate(Rule::FrameEditInSynchronizedUpdate);
        }
        let image = &mut self.screen_mut().store.images[index];
        let result = copy_between_frames(image, command);
        self.reply(keys, command.quiet(), result);
    }

    fn put(&mut self, command: &Command) {
        let (id, number) = (command.id(), command.image_number());
        if id == 0 && number == 0 {
            return self.violate(Rule::MissingImageId);
        }
        if command.placement() == 0 {
            self.violate(Rule::PileUp);
        }
        let Some(index) = self.screen().store.lookup(id, number) else {
            self.unknown_image(id, number);
            let keys = ReplyKeys::of(command);
            return self.reply(keys, command.quiet(), Err(NOT_FOUND));
        };
        if self.place(command, index) {
            let mut keys = ReplyKeys::of(command);
            keys.id = self.screen().store.images[index].id;
            self.reply(keys, command.quiet(), Ok(()));
        }
    }

    /// Creates or replaces a direct or virtual placement and advances the cursor unless `C=1`.
    fn place(&mut self, command: &Command, index: usize) -> bool {
        if command.has(b'P') || command.has(b'Q') {
            self.violate(Rule::Unsupported {
                feature: "relative placements (P, Q)",
            });
            return false;
        }
        let is_virtual = command.get(b'U') == 1;
        let (cell_width, cell_height) = (self.geometry.cell_width, self.geometry.cell_height);
        let image = &self.screen().store.images[index];
        let (width, height) = (image.width, image.height);
        let (x, y) = (command.get(b'x'), command.get(b'y'));
        let source_width = nonzero_or(command.get(b'w'), width).min(width - x.min(width));
        let source_height = nonzero_or(command.get(b'h'), height).min(height - y.min(height));
        let offset = [
            command.get(b'X').min(cell_width - 1),
            command.get(b'Y').min(cell_height - 1),
        ];
        let requested = [command.get(b'c'), command.get(b'r')];
        let extent = if is_virtual {
            [
                nonzero_or(requested[0], width.div_ceil(cell_width)),
                nonzero_or(requested[1], height.div_ceil(cell_height)),
            ]
        } else {
            covered_cells(
                [source_width, source_height],
                offset,
                requested,
                [cell_width, cell_height],
            )
        };
        let anchor = if is_virtual {
            Anchor::Virtual
        } else {
            Anchor::Cell {
                col: self.cursor.col,
                row: i32::from(self.cursor.row),
            }
        };
        let placement_id = if image.id == 0 {
            0
        } else {
            command.placement()
        };
        let store = &mut self.screen_mut().store;
        let order = store.order();
        let new = Placement {
            id: placement_id,
            anchor,
            source: [x, y, source_width, source_height],
            offset,
            requested,
            extent,
            z: command.signed(b'z'),
            order,
        };
        let placements = &mut store.images[index].placements;
        match placements
            .iter_mut()
            .find(|placement| placement.id == placement_id && placement_id != 0)
        {
            Some(existing) => {
                *existing = Placement {
                    order: existing.order,
                    ..new
                };
            }
            None => placements.push(new),
        }
        if !is_virtual && command.get(b'C') != 1 {
            self.violate(Rule::CursorMovement);
            self.move_past(extent);
        }
        true
    }

    /// Advances the cursor past a placement covering `extent` cells, wrapping and scrolling like kitty.
    fn move_past(&mut self, extent: [u32; 2]) {
        let [cols, rows] = extent.map(u64::from);
        let mut col = u64::from(self.cursor.col) + cols;
        let mut row = u64::from(self.cursor.row) + rows.saturating_sub(1);
        if col >= u64::from(self.geometry.cols) {
            col = 0;
            row += 1;
        }
        let bottom = u64::from(self.geometry.rows - 1);
        if row > bottom {
            let lines = u16::try_from(row - bottom).unwrap_or(u16::MAX);
            self.scroll_up(lines);
            row = bottom;
        }
        self.cursor.col = u16::try_from(col).unwrap_or(0);
        self.cursor.row = u16::try_from(row).unwrap_or(0);
        self.cursor.pending_wrap = false;
    }

    fn delete(&mut self, command: &Command) {
        let action = command.letter(b'd').unwrap_or(b'a');
        let free = action.is_ascii_uppercase();
        let (id, number, placement) = (command.id(), command.image_number(), command.placement());
        let (x, y, z) = (command.get(b'x'), command.get(b'y'), command.signed(b'z'));
        let cursor = (
            u32::from(self.cursor.col) + 1,
            u32::from(self.cursor.row) + 1,
        );
        match action.to_ascii_lowercase() {
            b'i' | b'n' => {
                // By id, or by number: the newest image with it.
                let (id, number) = if action.eq_ignore_ascii_case(&b'i') {
                    (id, 0)
                } else {
                    (0, number)
                };
                if id == 0 && number == 0 {
                    return self.violate(Rule::MissingImageId);
                }
                let Some(index) = self.screen().store.lookup(id, number) else {
                    return self.unknown_image(id, number);
                };
                let store = &mut self.screen_mut().store;
                let target = store.images[index].id;
                if placement == 0 && store.images[index].placements.is_empty() {
                    if free {
                        store.images.remove(index);
                    }
                    return;
                }
                store.remove_placements(free, |id, existing| {
                    id == target && (placement == 0 || existing.id == placement)
                });
            }
            b'r' => {
                let in_range = |id: u32| id != 0 && x <= id && id <= y;
                let store = &mut self.screen_mut().store;
                if free && placement == 0 {
                    store
                        .images
                        .retain(|image| !(in_range(image.id) && image.placements.is_empty()));
                }
                store.remove_placements(free, |id, _| in_range(id));
            }
            b'a' => self.remove_direct(free, |placement| {
                let Anchor::Cell { row, .. } = placement.anchor else {
                    return false;
                };
                i64::from(row) + i64::from(placement.extent[1]) > 0
            }),
            b'c' => self.remove_direct(free, |placement| {
                covers(placement, Some(cursor.0), Some(cursor.1))
            }),
            b'p' => self.remove_direct(free, |placement| covers(placement, Some(x), Some(y))),
            b'q' => self.remove_direct(free, |placement| {
                placement.z == z && covers(placement, Some(x), Some(y))
            }),
            b'x' => self.remove_direct(free, |placement| covers(placement, Some(x), None)),
            b'y' => self.remove_direct(free, |placement| covers(placement, None, Some(y))),
            b'z' => self.remove_direct(free, |placement| placement.z == z),
            _ => self.violate(Rule::Unsupported {
                feature: "deleting animation frames (d=f, d=F)",
            }),
        }
    }

    /// Removes matching direct placements; virtual placements are only removed by id/range.
    fn remove_direct(&mut self, free: bool, remove: impl Fn(&Placement) -> bool) {
        self.screen_mut()
            .store
            .remove_placements(free, |_, placement| {
                placement.anchor != Anchor::Virtual && remove(placement)
            });
    }

    fn unknown_image(&mut self, id: u32, number: u32) {
        let (key, value) = if id != 0 { ('i', id) } else { ('I', number) };
        self.violate(Rule::UnknownImage { key, value });
    }

    /// Replies to a feature query (`a=q,e=…`), echoing every supported non-default key in kitty's order.
    fn feature_query(&mut self, command: &Command) {
        let (id, quiet) = (command.id(), command.quiet());
        if self.old_kitty || id == 0 || quiet >= 1 {
            return;
        }
        self.replies.extend_from_slice(b"\x1b_Gi=");
        push_decimal(&mut self.replies, u64::from(id));
        if let Some((action, keys)) = command
            .letter(b'e')
            .and_then(|action| Some((action, supported_keys(action)?)))
        {
            self.replies.extend_from_slice(&[b',', b'e', b'=', action]);
            for (key, echo) in keys {
                let number = |keep: fn(u32) -> bool| {
                    command
                        .number(key)
                        .filter(|&value| keep(value))
                        .map(|value| value.to_string())
                };
                let text = match echo {
                    Echo::Letter => command
                        .letter(key)
                        .map(|letter| char::from(letter).to_string()),
                    Echo::Number => number(|value| value != 0),
                    Echo::Signed => Some(command.signed(key))
                        .filter(|&value| value != 0)
                        .map(|value| value.to_string()),
                    Echo::One => number(|value| value == 1),
                    Echo::Format => number(|format| matches!(format, 24 | 32 | 100)),
                    Echo::Dimension => number(|value| value != 0 && value <= MAX_DIMENSION),
                    Echo::State => number(|state| (1..=3).contains(&state)),
                };
                if let Some(text) = text {
                    self.replies.extend_from_slice(&[b',', key, b'=']);
                    self.replies.extend_from_slice(text.as_bytes());
                }
            }
        }
        self.replies.extend_from_slice(b";OK\x1b\\");
    }

    fn reply(&mut self, keys: ReplyKeys, quiet: u32, outcome: Result<(), Failure>) {
        if keys.id == 0 && keys.number == 0 {
            return;
        }
        if quiet >= 2 || (quiet == 1 && outcome.is_ok()) {
            return;
        }
        let pairs = [
            (b'i', keys.id),
            (b'I', keys.number),
            (b'p', keys.placement),
            (b'r', keys.frame),
        ];
        self.replies.extend_from_slice(b"\x1b_G");
        for (index, (key, value)) in pairs
            .into_iter()
            .filter(|&(_, value)| value != 0)
            .enumerate()
        {
            if index > 0 {
                self.replies.push(b',');
            }
            self.replies.extend_from_slice(&[key, b'=']);
            push_decimal(&mut self.replies, u64::from(value));
        }
        self.replies.push(b';');
        match outcome {
            Ok(()) => self.replies.extend_from_slice(b"OK"),
            Err((code, message)) => {
                self.replies.extend_from_slice(code.as_bytes());
                self.replies.push(b':');
                self.replies.extend_from_slice(message.as_bytes());
            }
        }
        self.replies.extend_from_slice(b"\x1b\\");
    }
}

/// Copies a `w`×`h` rectangle from `(X, Y)` in frame `r` to `(x, y)` in frame `c`.
fn copy_between_frames(image: &mut Image, command: &Command) -> Result<(), Failure> {
    let (from, to) = (usize_from(command.get(b'r')), usize_from(command.get(b'c')));
    if to == 0 || to > image.frame_count() {
        return Err(("ENOENT", "no such destination frame"));
    }
    let source = image
        .frame(from)
        .ok_or(("ENOENT", "no such source frame"))?;
    let width = nonzero_or(command.get(b'w'), image.width);
    let height = nonzero_or(command.get(b'h'), image.height);
    let (source_x, source_y) = (command.get(b'X'), command.get(b'Y'));
    let (x, y) = (command.get(b'x'), command.get(b'y'));
    let outside = |start: u32, length: u32, limit: u32| start.saturating_add(length) > limit;
    if outside(x, width, image.width) || outside(y, height, image.height) {
        return Err(("EINVAL", "destination rectangle out of bounds"));
    }
    if outside(source_x, width, image.width) || outside(source_y, height, image.height) {
        return Err(("EINVAL", "source rectangle out of bounds"));
    }
    if from == to && source_x.abs_diff(x) < width && source_y.abs_diff(y) < height {
        return Err(("EINVAL", "source and destination rectangles overlap"));
    }
    let row_len = usize_from(image.width) * 4;
    let len = usize_from(width) * 4;
    let start = |x: u32, y: u32| usize_from(y) * row_len + usize_from(x) * 4;
    let mut copied = Vec::with_capacity(len * usize_from(height));
    for row in 0..height {
        copied.extend_from_slice(&source[start(source_x, source_y + row)..][..len]);
    }
    let replace = command.get(b'C') == 1;
    let image_width = image.width;
    let target = image.frame_mut(to).ok_or(NOT_FOUND)?;
    let rows = copied.chunks_exact(len.max(1));
    write_rows(target, image_width, (x, y), rows, replace);
    image.version += u64::from(to == 1);
    Ok(())
}

/// Writes `rows` of RGBA pixels into `frame` (stride `width` pixels) starting at `(x, y)`,
/// either overwriting existing pixels or alpha-blending over them. Callers must ensure the rows
/// fit within `frame`.
fn write_rows<'a>(
    frame: &mut [u8],
    width: u32,
    (x, y): (u32, u32),
    rows: impl Iterator<Item = &'a [u8]>,
    replace: bool,
) {
    let lines = frame.chunks_exact_mut(usize_from(width) * 4);
    for (line, row) in lines.skip(usize_from(y)).zip(rows) {
        let line = &mut line[usize_from(x) * 4..][..row.len()];
        if replace {
            line.copy_from_slice(row);
        } else {
            let pixels = line.as_chunks_mut::<4>().0.iter_mut();
            for (target, source) in pixels.zip(row.as_chunks::<4>().0) {
                blend_over(target, *source);
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum Echo {
    Letter,
    Number,
    Signed,
    One,
    Format,
    Dimension,
    State,
}

/// Keys echoed by kitty in feature queries for `action`, in wire order.
fn supported_keys(action: u8) -> Option<Vec<(u8, Echo)>> {
    use Echo::{Dimension, Format, Letter, Number, One, Signed, State};
    let placing = [
        (b'p', Number),
        (b'x', Number),
        (b'y', Number),
        (b'w', Number),
        (b'h', Number),
        (b'X', Number),
        (b'Y', Number),
        (b'c', Number),
        (b'r', Number),
        (b'C', One),
        (b'U', One),
        (b'z', Signed),
        (b'P', Number),
        (b'Q', Number),
        (b'H', Signed),
        (b'V', Signed),
    ];
    let keys = match action {
        b't' | b'T' | b'q' | b'f' => {
            let mut keys = vec![
                (b't', Letter),
                (b'o', Letter),
                (b'f', Format),
                (b's', Dimension),
                (b'v', Dimension),
                (b'S', Number),
                (b'O', Number),
                (b'N', One),
            ];
            if action == b'f' {
                keys.extend([
                    (b'x', Number),
                    (b'y', Number),
                    (b'c', Number),
                    (b'r', Number),
                    (b'z', Signed),
                    (b'X', One),
                    (b'Y', Number),
                ]);
            }
            if action == b'T' {
                keys.extend(placing);
            }
            keys
        }
        b'p' => placing.to_vec(),
        b'd' => vec![
            (b'd', Letter),
            (b'p', Number),
            (b'x', Number),
            (b'y', Number),
            (b'z', Signed),
        ],
        b'a' => vec![
            (b's', State),
            (b'v', Number),
            (b'r', Number),
            (b'c', Number),
            (b'z', Signed),
        ],
        b'c' => vec![
            (b'r', Number),
            (b'c', Number),
            (b'x', Number),
            (b'y', Number),
            (b'w', Number),
            (b'h', Number),
            (b'X', Number),
            (b'Y', Number),
            (b'C', One),
        ],
        _ => return None,
    };
    Some(keys)
}

fn continues(command: &Command) -> bool {
    command.only(b"amqr") && command.letter(b'a').is_none_or(|action| action == b'f')
}

/// Slices a shared-memory or file buffer according to `O` (offset) and `S` (size).
fn slice(
    mut whole: Vec<u8>,
    command: &Command,
    default_len: Option<usize>,
) -> Result<Vec<u8>, Failure> {
    let start = usize_from(command.get(b'O'));
    let available = whole.len().checked_sub(start).ok_or(UNREADABLE)?;
    let len = match command.get(b'S') {
        0 => default_len.unwrap_or(available),
        size => usize_from(size),
    };
    if len > available {
        return Err(UNREADABLE);
    }
    whole.truncate(start + len);
    whole.drain(..start);
    Ok(whole)
}

fn format(command: &Command) -> Option<u32> {
    match command.get(b'f') {
        0 | 32 => Some(32),
        format @ (24 | 100) => Some(format),
        _ => None,
    }
}

fn raw_size(command: &Command) -> Option<usize> {
    let bytes_per_pixel = format(command).filter(|&format| format != 100)? / 8;
    let size =
        u64::from(command.get(b's')) * u64::from(command.get(b'v')) * u64::from(bytes_per_pixel);
    usize::try_from(size).ok()
}

/// Computes the cell extent `[cols, rows]` covered by a placement, matching kitty's aspect-ratio logic.
fn covered_cells(
    source: [u32; 2],
    offset: [u32; 2],
    requested: [u32; 2],
    cell: [u32; 2],
) -> [u32; 2] {
    let [source_width, source_height] = source.map(f64::from);
    let [offset_x, offset_y] = offset;
    let [cols, rows] = requested;
    let [cell_width, cell_height] = cell;
    let derived_cols = if cols != 0 {
        cols
    } else if rows == 0 {
        source[0].saturating_add(offset_x).div_ceil(cell_width)
    } else if source_height == 0.0 {
        0
    } else {
        let height = f64::from(cell_height) * f64::from(rows) + f64::from(offset_y);
        ceil_to_u32(height * source_width / source_height / f64::from(cell_width))
    };
    let derived_rows = if rows != 0 {
        rows
    } else if cols == 0 {
        source[1].saturating_add(offset_y).div_ceil(cell_height)
    } else if source_width == 0.0 {
        0
    } else {
        let width = f64::from(cell_width) * f64::from(cols) + f64::from(offset_x);
        ceil_to_u32(width * source_height / source_width / f64::from(cell_height))
    };
    [derived_cols, derived_rows]
}

fn covers(placement: &Placement, x: Option<u32>, y: Option<u32>) -> bool {
    let Anchor::Cell { col, row } = placement.anchor else {
        return false;
    };
    let [cols, rows] = placement.extent;
    let within = |start: i64, len: u32, at: u32| {
        let at = i64::from(at) - 1;
        start <= at && at < start + i64::from(len)
    };
    x.is_none_or(|x| within(i64::from(col), cols, x))
        && y.is_none_or(|y| within(i64::from(row), rows, y))
}

fn nonzero_or(value: u32, default: u32) -> u32 {
    if value == 0 { default } else { value }
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "value is clamped to 0..=u32::MAX first"
)]
fn ceil_to_u32(value: f64) -> u32 {
    value.ceil().clamp(0.0, f64::from(u32::MAX)) as u32
}
