//! Direct PNG pass-through and image-to-cell fitting.
//!
//! PNG files do not need decoding inside `tgk`: the terminal decodes them directly from disk
//! (`t=f,f=100`) or from an inline stream when file transfer is unavailable. `tgk` only inspects
//! the 24-byte PNG header to determine the image dimensions.

use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use tgk_core::{CellSize, GridSize, PixelSize};

pub(crate) const SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];

/// Maximum image dimension accepted by Kitty graphics terminals.
const MAX_SIDE: u32 = 10_000;

/// Metadata for a validated PNG file on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageFile {
    path: PathBuf,
    size: PixelSize,
    len: u64,
}

/// Error returned when opening or validating an [`ImageFile`].
#[derive(Debug)]
#[non_exhaustive]
pub enum ImageError {
    /// Failed to open, stat, or read the file.
    Io {
        /// Path that failed.
        path: PathBuf,
        /// Underlying I/O error.
        source: io::Error,
    },
    /// The file does not begin with a PNG signature (non-PNG formats require a decoder).
    NotPng {
        /// Path to the non-PNG file.
        path: PathBuf,
    },
    /// The PNG header is malformed or its dimensions are zero or exceed terminal limits.
    BadPng {
        /// Path to the invalid PNG file.
        path: PathBuf,
    },
}

impl fmt::Display for ImageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => write!(f, "failed to read {}: {source}", path.display()),
            Self::NotPng { path } => write!(f, "{} is not a PNG file", path.display()),
            Self::BadPng { path } => write!(
                f,
                "{} has an invalid PNG header or unsupported dimensions",
                path.display()
            ),
        }
    }
}

impl std::error::Error for ImageError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::NotPng { .. } | Self::BadPng { .. } => None,
        }
    }
}

impl ImageFile {
    /// Opens a PNG file at `path`, resolves its canonical path, and reads its dimensions from
    /// the IHDR header.
    ///
    /// # Errors
    ///
    /// Returns [`ImageError::Io`] on filesystem errors, [`ImageError::NotPng`] if the file is
    /// not a PNG, or [`ImageError::BadPng`] if the header is corrupted or out of bounds.
    pub fn open(path: &Path) -> Result<Self, ImageError> {
        let io = |source| ImageError::Io {
            path: path.to_owned(),
            source,
        };
        // Canonicalize so the terminal can locate the file regardless of its working directory.
        let canonical = path.canonicalize().map_err(io)?;
        let mut file = File::open(&canonical).map_err(io)?;
        let len = file.metadata().map_err(io)?.len();
        let mut header = [0; 24];
        let read = read_up_to(&mut file, &mut header).map_err(io)?;
        let size = parse_header(&header[..read]).map_err(|png| {
            if png {
                ImageError::BadPng {
                    path: path.to_owned(),
                }
            } else {
                ImageError::NotPng {
                    path: path.to_owned(),
                }
            }
        })?;
        Ok(Self {
            path: canonical,
            size,
            len,
        })
    }

    /// Canonical filesystem path of the PNG file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Image dimensions in pixels.
    #[must_use]
    pub fn size(&self) -> PixelSize {
        self.size
    }

    /// File size in bytes.
    #[must_use]
    pub fn len(&self) -> u64 {
        self.len
    }

    /// Returns `true` if the file is zero bytes long (always `false` for a valid PNG).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Reads the entire file into memory (used when falling back to inline transfer).
    ///
    /// # Errors
    ///
    /// Returns [`ImageError::Io`] if reading fails.
    pub fn read(&self) -> Result<Vec<u8>, ImageError> {
        std::fs::read(&self.path).map_err(|source| ImageError::Io {
            path: self.path.clone(),
            source,
        })
    }
}

fn read_up_to(reader: &mut impl Read, buffer: &mut [u8]) -> io::Result<usize> {
    let mut read = 0;
    while read < buffer.len() {
        match reader.read(&mut buffer[read..]) {
            Ok(0) => break,
            Ok(count) => read += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(read)
}

/// Parses dimensions from the PNG signature + IHDR chunk. Returns `Err(true)` if the file starts
/// with a PNG signature but has a bad header, or `Err(false)` if it is not a PNG.
fn parse_header(header: &[u8]) -> Result<PixelSize, bool> {
    if header.len() < 8 || header[..8] != SIGNATURE {
        return Err(false);
    }
    let field = |at: usize| {
        header
            .get(at..at + 4)
            .and_then(|bytes| bytes.try_into().ok())
            .map(u32::from_be_bytes)
    };
    // The first chunk must be a 13-byte IHDR.
    if field(8) != Some(13) || header.get(12..16) != Some(b"IHDR") {
        return Err(true);
    }
    match (field(16), field(20)) {
        (Some(width), Some(height))
            if (1..=MAX_SIDE).contains(&width) && (1..=MAX_SIDE).contains(&height) =>
        {
            Ok(PixelSize::new(width, height))
        }
        _ => Err(true),
    }
}

/// Scaling strategy when fitting an image into a terminal cell area.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum Fit {
    /// Display at 1:1 native pixel size, shrinking proportionally only if larger than the area.
    #[default]
    Shrink,
    /// Scale up or down proportionally to fill the area without cropping.
    Contain,
    /// Match the area's full width and compute height from the aspect ratio.
    Width,
    /// Match the area's full height and compute width from the aspect ratio.
    Height,
    /// Display at 1:1 native pixel size regardless of the target area.
    Natural,
}

/// Placement cell dimensions computed by [`fit`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Cells {
    /// Explicit Kitty placement width (`c=`), or `None` to let the terminal preserve aspect ratio.
    pub cols: Option<u16>,
    /// Explicit Kitty placement height (`r=`), or `None` to let the terminal preserve aspect ratio.
    pub rows: Option<u16>,
    /// Total terminal grid cells occupied by the image.
    ///
    /// Bounded by `area` for [`Fit::Shrink`] and [`Fit::Contain`]; may exceed `area` along the
    /// unconstrained axis for [`Fit::Width`], [`Fit::Height`], and [`Fit::Natural`].
    pub span: GridSize,
}

/// Computes the Kitty placement dimensions and grid span for displaying an `image` in `area`.
///
/// At most one of `cols` or `rows` is set so the terminal preserves the exact aspect ratio.
#[must_use]
pub fn fit(image: PixelSize, cell: CellSize, area: GridSize, fit: Fit) -> Cells {
    let (width, height) = (f64::from(image.width), f64::from(image.height));
    let (cell_width, cell_height) = (
        f64::from(cell.width_px.max(1)),
        f64::from(cell.height_px.max(1)),
    );
    let (area_width, area_height) = (
        f64::from(area.cols.max(1)) * cell_width,
        f64::from(area.rows.max(1)) * cell_height,
    );
    // An image scaled to the area's width or height may need more cells than a grid has.
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "clamped to the range of u16 first"
    )]
    let cells =
        |pixels: f64, cell: f64| (pixels / cell).ceil().clamp(1.0, f64::from(u16::MAX)) as u16;
    let natural = GridSize::new(cells(width, cell_width), cells(height, cell_height));
    let fits = width <= area_width && height <= area_height;
    let fit = match fit {
        Fit::Shrink if fits => Fit::Natural,
        Fit::Shrink | Fit::Contain => {
            if width / height >= area_width / area_height {
                Fit::Width
            } else {
                Fit::Height
            }
        }
        other => other,
    };
    match fit {
        Fit::Width => {
            let shown = area_width / width * height;
            Cells {
                cols: Some(area.cols.max(1)),
                rows: None,
                span: GridSize::new(area.cols.max(1), cells(shown, cell_height)),
            }
        }
        Fit::Height => {
            let shown = area_height / height * width;
            Cells {
                cols: None,
                rows: Some(area.rows.max(1)),
                span: GridSize::new(cells(shown, cell_width), area.rows.max(1)),
            }
        }
        _ => Cells {
            cols: None,
            rows: None,
            span: natural,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A PNG header for an image of `width` × `height` pixels.
    fn header(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = SIGNATURE.to_vec();
        bytes.extend_from_slice(&13_u32.to_be_bytes());
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&[8, 6, 0, 0, 0]);
        bytes
    }

    #[test]
    fn headers_give_the_size() {
        assert_eq!(
            parse_header(&header(640, 480)),
            Ok(PixelSize::new(640, 480))
        );
        assert_eq!(parse_header(b"GIF89a"), Err(false));
        assert_eq!(parse_header(&header(640, 480)[..20]), Err(true));
        assert_eq!(parse_header(&header(0, 480)), Err(true));
        assert_eq!(parse_header(&header(20_000, 10)), Err(true));
        let mut wrong_chunk = header(4, 4);
        wrong_chunk[12..16].copy_from_slice(b"IDAT");
        assert_eq!(parse_header(&wrong_chunk), Err(true));
    }

    #[test]
    fn files_open_by_canonical_path() {
        let directory = std::env::temp_dir().join(format!("tgk-image-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let png = directory.join("a.png");
        std::fs::write(&png, header(32, 16)).unwrap();
        let relative = directory.join(".").join("a.png");
        let image = ImageFile::open(&relative).unwrap();
        assert_eq!(image.size(), PixelSize::new(32, 16));
        assert_eq!(image.path(), png.canonicalize().unwrap());
        assert_eq!(image.len(), 29);
        assert!(!image.is_empty());
        assert_eq!(image.read().unwrap(), header(32, 16));
        let text = directory.join("a.txt");
        std::fs::write(&text, b"hello").unwrap();
        assert!(matches!(
            ImageFile::open(&text),
            Err(ImageError::NotPng { .. })
        ));
        let missing = ImageFile::open(&directory.join("missing.png")).unwrap_err();
        assert!(
            missing.to_string().starts_with("failed to read "),
            "{missing}"
        );
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn images_fit_the_area() {
        let cell = CellSize::new(10, 20);
        let area = GridSize::new(80, 24);
        // Small images keep their natural size by default.
        assert_eq!(
            fit(PixelSize::new(95, 41), cell, area, Fit::Shrink),
            Cells {
                cols: None,
                rows: None,
                span: GridSize::new(10, 3),
            }
        );
        // A wide image larger than the area is shrunk to its width.
        assert_eq!(
            fit(PixelSize::new(1600, 400), cell, area, Fit::Shrink),
            Cells {
                cols: Some(80),
                rows: None,
                span: GridSize::new(80, 10),
            }
        );
        // A tall one to its height.
        assert_eq!(
            fit(PixelSize::new(400, 960), cell, area, Fit::Shrink),
            Cells {
                cols: None,
                rows: Some(24),
                span: GridSize::new(20, 24),
            }
        );
        // Contain enlarges a small image to the area: this one, wider than the area's shape,
        // to its width.
        assert_eq!(
            fit(PixelSize::new(80, 40), cell, area, Fit::Contain),
            Cells {
                cols: Some(80),
                rows: None,
                span: GridSize::new(80, 20),
            }
        );
        assert_eq!(
            fit(PixelSize::new(40, 80), cell, area, Fit::Contain),
            Cells {
                cols: None,
                rows: Some(24),
                span: GridSize::new(24, 24),
            }
        );
        assert_eq!(
            fit(PixelSize::new(80, 40), cell, area, Fit::Width).cols,
            Some(80)
        );
        assert_eq!(
            fit(PixelSize::new(80, 40), cell, area, Fit::Height).rows,
            Some(24)
        );
        let natural = fit(PixelSize::new(4000, 4000), cell, area, Fit::Natural);
        assert_eq!(natural.span, GridSize::new(400, 200));
        assert_eq!((natural.cols, natural.rows), (None, None));
        // Scaled to the width, a sliver needs more rows than a grid can have.
        let sliver = fit(PixelSize::new(1, 10_000), cell, area, Fit::Width);
        assert_eq!(sliver.span, GridSize::new(80, u16::MAX));
    }
}
