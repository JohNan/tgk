//! Minimal PNG encoder (and test/feature-gated decoder).
//!
//! Used by `tg show --output`, `tg chart --output`, and `tg serve` file frames. Produces 8-bit
//! RGB (when opaque) or RGBA PNGs with unfiltered scanlines compressed via zlib.

use miniz_oxide::deflate::compress_to_vec_zlib;
use tgk_core::kernel::rgba_to_rgb;
use tgk_core::{FrameView, PixelSize};

use crate::image::SIGNATURE;
use crate::transport::FAST_COMPRESSION;

/// Zlib compression level used when encoding PNGs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Compression {
    /// Higher compression ratio (zlib level 6) for saved output files.
    #[default]
    Thorough,
    /// Faster compression (~3× faster, ~1.5× larger) for live streaming frames.
    Fast,
}

impl Compression {
    const fn level(self) -> u8 {
        match self {
            Self::Thorough => 6,
            Self::Fast => FAST_COMPRESSION,
        }
    }
}

/// Encodes `frame` as a PNG byte vector (RGB8 when fully opaque, RGBA8 otherwise).
///
/// ```
/// use tgk::{AlphaMode, FrameBuffer, PixelFormat, PixelSize};
///
/// let frame = FrameBuffer::new(PixelSize::new(2, 2), PixelFormat::Bgra8, AlphaMode::Straight);
/// let png = tgk::png::encode(frame.view());
/// assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
/// ```
#[must_use]
pub fn encode(frame: FrameView<'_>) -> Vec<u8> {
    let (rgba, opaque) = frame.to_straight_rgba();
    // Drop the alpha channel when opaque to shrink the PNG by ~25%.
    let pixels = if opaque {
        let mut rgb = vec![0; rgba.len() / 4 * 3];
        rgba_to_rgb(&rgba, &mut rgb);
        rgb
    } else {
        rgba
    };
    encode_packed(&pixels, frame.size(), !opaque, Compression::Thorough)
}

/// Encodes tightly packed 8-bit RGB (or straight-alpha RGBA when `alpha` is `true`) pixels as
/// a PNG using the requested [`Compression`] preset.
///
/// ```
/// use tgk::PixelSize;
/// use tgk::png::Compression;
///
/// let png = tgk::png::encode_packed(&[255, 0, 0], PixelSize::new(1, 1), false, Compression::Fast);
/// assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
/// ```
///
/// # Panics
///
/// Panics if `pixels.len()` does not match `size` and `alpha`.
#[must_use]
pub fn encode_packed(
    pixels: &[u8],
    size: PixelSize,
    alpha: bool,
    compression: Compression,
) -> Vec<u8> {
    let channels = if alpha { 4 } else { 3 };
    let row_len = size.width as usize * channels;
    assert_eq!(
        pixels.len(),
        row_len * size.height as usize,
        "expected {size} pixels ({channels} bytes each)"
    );
    let mut rows = Vec::with_capacity(size.height as usize * (1 + row_len));
    if row_len > 0 {
        for row in pixels.chunks_exact(row_len) {
            // PNG filter type 0 (None).
            rows.push(0);
            rows.extend_from_slice(row);
        }
    }
    let mut png = SIGNATURE.to_vec();
    let mut header = Vec::with_capacity(13);
    header.extend_from_slice(&size.width.to_be_bytes());
    header.extend_from_slice(&size.height.to_be_bytes());
    // 8-bit depth, color type 2 (RGB) or 6 (RGBA), deflate, standard filtering, non-interlaced.
    header.extend_from_slice(&[8, if alpha { 6 } else { 2 }, 0, 0, 0]);
    chunk(&mut png, *b"IHDR", &header);
    chunk(
        &mut png,
        *b"IDAT",
        &compress_to_vec_zlib(&rows, compression.level()),
    );
    chunk(&mut png, *b"IEND", &[]);
    png
}

/// Decodes a non-interlaced 8-bit RGB or RGBA PNG into a straight-alpha RGBA8 [`crate::FrameBuffer`].
///
/// Available in tests and behind the `png-decode` feature (for visual regression tests);
/// general-purpose image decoding is handled by Ladybird.
///
/// # Errors
///
/// Returns an error message if the input is not a supported or valid PNG.
#[cfg(any(test, feature = "png-decode"))]
pub fn decode(png: &[u8]) -> Result<tgk_core::FrameBuffer, String> {
    use miniz_oxide::inflate::decompress_to_vec_zlib;
    use tgk_core::{AlphaMode, FrameBuffer, PixelFormat, PixelSize};

    let mut rest = png.strip_prefix(&SIGNATURE[..]).ok_or("not a PNG file")?;
    let mut header = None;
    let mut data = Vec::new();
    while !rest.is_empty() {
        let field = |at: usize| -> Result<u32, String> {
            let bytes = rest.get(at..at + 4).ok_or("truncated PNG chunk")?;
            Ok(u32::from_be_bytes(
                bytes.try_into().map_err(|_| "truncated PNG chunk")?,
            ))
        };
        let len = field(0)? as usize;
        let body = rest.get(4..8 + len).ok_or("truncated PNG chunk")?;
        if field(8 + len)? != crc32(body) {
            return Err("invalid PNG chunk CRC".to_owned());
        }
        let (kind, body) = body.split_at(4);
        match kind {
            b"IHDR" if body.len() == 13 => header = Some(body.to_vec()),
            b"IDAT" => data.extend_from_slice(body),
            b"IEND" => break,
            _ => {}
        }
        rest = &rest[12 + len..];
    }
    let header = header.ok_or("missing IHDR chunk")?;
    let number = |at: usize| {
        u32::from_be_bytes([header[at], header[at + 1], header[at + 2], header[at + 3]])
    };
    let size = PixelSize::new(number(0), number(4));
    let channels = match header[8..13] {
        [8, 2, 0, 0, 0] => 3,
        [8, 6, 0, 0, 0] => 4,
        _ => {
            return Err(format!(
                "unsupported PNG format (expected 8-bit non-interlaced RGB/RGBA): {:?}",
                &header[8..]
            ));
        }
    };
    let rows = decompress_to_vec_zlib(&data).map_err(|error| format!("{error:?}"))?;
    let row_len = size.width as usize * channels;
    if rows.len() != size.height as usize * (row_len + 1) {
        return Err(format!(
            "decompressed data is {} bytes, which does not match {size}",
            rows.len()
        ));
    }
    let mut pixels = Vec::new();
    let mut previous = vec![0_u8; row_len];
    for filtered in rows.chunks_exact(row_len + 1) {
        let mut row = filtered[1..].to_vec();
        for at in 0..row_len {
            let left = if at >= channels {
                row[at - channels]
            } else {
                0
            };
            let up = previous[at];
            let up_left = if at >= channels {
                previous[at - channels]
            } else {
                0
            };
            let prediction = match filtered[0] {
                0 => 0,
                1 => left,
                2 => up,
                3 => u8::midpoint(left, up),
                4 => paeth(left, up, up_left),
                other => return Err(format!("unknown PNG filter type {other}")),
            };
            row[at] = row[at].wrapping_add(prediction);
        }
        for pixel in row.chunks_exact(channels) {
            pixels.extend_from_slice(&pixel[..3]);
            pixels.push(if channels == 4 { pixel[3] } else { u8::MAX });
        }
        previous = row;
    }
    FrameBuffer::from_pixels(pixels, size, PixelFormat::Rgba8, AlphaMode::Straight)
        .map_err(|error| error.to_string())
}

/// PNG Paeth filter predictor (filter type 4).
#[cfg(any(test, feature = "png-decode"))]
fn paeth(left: u8, up: u8, up_left: u8) -> u8 {
    let estimate = i16::from(left) + i16::from(up) - i16::from(up_left);
    let distance = |value: u8| (estimate - i16::from(value)).abs();
    if distance(left) <= distance(up) && distance(left) <= distance(up_left) {
        left
    } else if distance(up) <= distance(up_left) {
        up
    } else {
        up_left
    }
}

fn chunk(png: &mut Vec<u8>, kind: [u8; 4], data: &[u8]) {
    let len = u32::try_from(data.len()).expect("PNG chunk length fits in u32");
    png.extend_from_slice(&len.to_be_bytes());
    let start = png.len();
    png.extend_from_slice(&kind);
    png.extend_from_slice(data);
    let crc = crc32(&png[start..]);
    png.extend_from_slice(&crc.to_be_bytes());
}

/// Standard PNG CRC-32 (ISO 3309, reflected polynomial `0xedb8_8320`).
fn crc32(bytes: &[u8]) -> u32 {
    const TABLE: [u32; 256] = {
        let mut table = [0; 256];
        let mut index: u32 = 0;
        while index < 256 {
            let mut value = index;
            let mut bit = 0;
            while bit < 8 {
                value = if value & 1 == 1 {
                    0xedb8_8320 ^ (value >> 1)
                } else {
                    value >> 1
                };
                bit += 1;
            }
            table[index as usize] = value;
            index += 1;
        }
        table
    };
    !bytes.iter().fold(!0_u32, |crc, &byte| {
        TABLE[((crc ^ u32::from(byte)) & 0xff) as usize] ^ (crc >> 8)
    })
}

#[cfg(test)]
mod tests {
    use miniz_oxide::inflate::decompress_to_vec_zlib;
    use tgk_core::{AlphaMode, FrameBuffer, PixelFormat, PixelSize};

    use super::*;

    /// The chunks of `png`, checking each one's CRC.
    fn chunks(png: &[u8]) -> Vec<([u8; 4], Vec<u8>)> {
        assert_eq!(png[..8], SIGNATURE);
        let mut rest = &png[8..];
        let mut chunks = Vec::new();
        while !rest.is_empty() {
            let len = u32::from_be_bytes(rest[..4].try_into().unwrap()) as usize;
            let kind: [u8; 4] = rest[4..8].try_into().unwrap();
            let data = &rest[8..8 + len];
            let crc = u32::from_be_bytes(rest[8 + len..12 + len].try_into().unwrap());
            assert_eq!(crc, crc32(&rest[4..8 + len]), "{kind:?}");
            chunks.push((kind, data.to_vec()));
            rest = &rest[12 + len..];
        }
        chunks
    }

    #[test]
    fn crcs_match_the_standard() {
        // The check value of CRC-32/ISO-HDLC.
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn translucent_frames_are_rgba_and_opaque_ones_rgb() {
        let mut frame = FrameBuffer::new(
            PixelSize::new(2, 1),
            PixelFormat::Bgra8,
            AlphaMode::Premultiplied,
        );
        // Opaque blue, then red at half alpha, premultiplied.
        frame
            .pixels_mut()
            .copy_from_slice(&[255, 0, 0, 255, 0, 0, 128, 128]);
        let png = encode(frame.view());
        let translucent = chunks(&png);
        let kinds: Vec<&[u8; 4]> = translucent.iter().map(|(kind, _)| kind).collect();
        assert_eq!(kinds, [b"IHDR", b"IDAT", b"IEND"]);
        assert_eq!(translucent[0].1, [0, 0, 0, 2, 0, 0, 0, 1, 8, 6, 0, 0, 0]);
        let rows = decompress_to_vec_zlib(&translucent[1].1).unwrap();
        assert_eq!(rows, [0, 0, 0, 255, 255, 255, 0, 0, 128]);

        frame
            .pixels_mut()
            .copy_from_slice(&[255, 0, 0, 255, 0, 0, 255, 255]);
        let opaque = chunks(&encode(frame.view()));
        assert_eq!(opaque[0].1[9], 2, "RGB");
        let rows = decompress_to_vec_zlib(&opaque[1].1).unwrap();
        assert_eq!(rows, [0, 0, 0, 255, 255, 0, 0]);
    }

    #[test]
    fn pictures_read_back() {
        let mut frame = FrameBuffer::new(
            PixelSize::new(3, 2),
            PixelFormat::Rgba8,
            AlphaMode::Straight,
        );
        frame.pixels_mut().copy_from_slice(&[
            1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255, 10, 11, 12, 255, 13, 14, 15, 255, 16, 17, 18,
            255,
        ]);
        let opaque = decode(&encode(frame.view())).unwrap();
        assert_eq!(opaque.pixels(), frame.pixels());
        frame.pixels_mut()[3] = 128;
        let translucent = decode(&encode(frame.view())).unwrap();
        assert_eq!(translucent.pixels(), frame.pixels());
        assert!(decode(b"\x89PNG\r\n\x1a\n").is_err());
        let mut corrupt = encode(frame.view());
        corrupt[20] ^= 1;
        assert_eq!(decode(&corrupt).unwrap_err(), "invalid PNG chunk CRC");
    }

    #[test]
    fn every_filter_is_undone() {
        // Two RGB pixels a row, one row per filter after the first: each row filtered against
        // the one before, as a tool that shrinks the file chooses.
        let rows: [[u8; 6]; 5] = [
            [10, 20, 30, 40, 50, 60],
            [11, 22, 33, 44, 55, 66],
            [200, 100, 50, 25, 12, 6],
            [0, 255, 128, 64, 32, 16],
            [90, 80, 70, 60, 50, 40],
        ];
        let mut filtered = Vec::new();
        for (filter, row) in rows.iter().enumerate() {
            let previous = filter.checked_sub(1).map_or([0; 6], |above| rows[above]);
            filtered.push(u8::try_from(filter).unwrap());
            for at in 0..6 {
                let left = if at >= 3 { row[at - 3] } else { 0 };
                let up_left = if at >= 3 { previous[at - 3] } else { 0 };
                let prediction = match filter {
                    0 => 0,
                    1 => left,
                    2 => previous[at],
                    3 => u8::midpoint(left, previous[at]),
                    _ => paeth(left, previous[at], up_left),
                };
                filtered.push(row[at].wrapping_sub(prediction));
            }
        }
        let mut png = SIGNATURE.to_vec();
        chunk(&mut png, *b"IHDR", &[0, 0, 0, 2, 0, 0, 0, 5, 8, 2, 0, 0, 0]);
        chunk(&mut png, *b"IDAT", &compress_to_vec_zlib(&filtered, 6));
        chunk(&mut png, *b"IEND", &[]);
        let picture = decode(&png).unwrap();
        for (y, row) in rows.iter().enumerate() {
            let shown = picture.view().row(u32::try_from(y).unwrap()).to_vec();
            assert_eq!(
                shown,
                [row[0], row[1], row[2], 255, row[3], row[4], row[5], 255],
                "row {y}"
            );
        }
    }

    #[test]
    fn packed_pixels_read_back_however_hard_they_are_compressed() {
        let size = PixelSize::new(2, 1);
        for compression in [Compression::Fast, Compression::Thorough] {
            let rgb = encode_packed(&[1, 2, 3, 4, 5, 6], size, false, compression);
            assert_eq!(chunks(&rgb)[0].1[9], 2, "RGB");
            assert_eq!(decode(&rgb).unwrap().pixels(), [1, 2, 3, 255, 4, 5, 6, 255]);
            let rgba = encode_packed(&[1, 2, 3, 0, 4, 5, 6, 128], size, true, compression);
            assert_eq!(chunks(&rgba)[0].1[9], 6, "RGBA");
            assert_eq!(decode(&rgba).unwrap().pixels(), [1, 2, 3, 0, 4, 5, 6, 128]);
        }
    }

    #[test]
    #[should_panic(expected = "expected 2×1 pixels (3 bytes each)")]
    fn packed_pixels_must_fill_the_picture() {
        let _ = encode_packed(&[1, 2, 3], PixelSize::new(2, 1), false, Compression::Fast);
    }

    #[test]
    fn large_frames_compress() {
        let frame = FrameBuffer::new(
            PixelSize::new(640, 480),
            PixelFormat::Rgba8,
            AlphaMode::Straight,
        );
        let png = encode(frame.view());
        assert!(png.len() < 10_000, "{}", png.len());
        let parts = chunks(&png);
        let rows = decompress_to_vec_zlib(&parts[1].1).unwrap();
        assert_eq!(rows.len(), 480 * (1 + 640 * 4));
    }
}
