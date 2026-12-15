//! Minimal PNG encoder (and test/feature-gated decoder).
//!
//! Used by `tg show --output`, `tg chart --output`, and `tg serve` frames. Produces 8-bit
//! paletted PNGs when an image has at most 256 colors, and RGB (when opaque) or RGBA otherwise.

use tgk_core::{FrameView, PixelSize};

use crate::encode::{Colors, Effort, Encoder, Fidelity, Source, write_data, write_header};

/// Size-versus-speed presets for PNG encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Compression {
    /// Higher compression ratio for saved output files.
    #[default]
    Thorough,
    /// Faster compression (2–3× faster, a few percent larger) for live streaming frames.
    Fast,
    /// Like [`Fast`](Self::Fast), but reduces opaque images with more than 256 colors to a
    /// 256-color palette. Uses roughly a third of the bytes, and the difference is hard to see
    /// unless you look closely at photos.
    Reduced,
}

/// Encodes `frame` as a PNG byte vector.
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
    encode_rgba(&rgba, frame.size(), opaque, Compression::Thorough)
}

/// Encodes tightly packed 8-bit straight-alpha RGBA pixels as a PNG using the requested
/// [`Compression`] preset. Set `opaque` to `true` when every pixel is opaque.
///
/// ```
/// use tgk::PixelSize;
/// use tgk::png::Compression;
///
/// let png = tgk::png::encode_rgba(&[255, 0, 0, 255], PixelSize::new(1, 1), true, Compression::Fast);
/// assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
/// ```
///
/// # Panics
///
/// Panics if `rgba.len()` does not match `size`.
#[must_use]
pub fn encode_rgba(
    rgba: &[u8],
    size: PixelSize,
    opaque: bool,
    compression: Compression,
) -> Vec<u8> {
    assert_eq!(
        rgba.len() as u64,
        size.area() * 4,
        "expected {size} pixels (4 bytes each)"
    );
    let source = Source {
        pixels: rgba,
        stride: size.width as usize * 4,
        size,
        opaque,
        enlarged: None,
    };
    let (fidelity, effort) = match compression {
        Compression::Thorough => (Fidelity::Exact, Effort::Thorough),
        Compression::Fast => (Fidelity::Exact, Effort::Balanced),
        Compression::Reduced => (Fidelity::Near, Effort::Balanced),
    };
    let mut png = Vec::new();
    if size.is_empty() {
        // Emit a structurally valid empty PNG even though viewers reject 0-sized images.
        write_header(&mut png, size, Colors::Rgb);
        write_data(&mut png, std::iter::empty());
    } else {
        Encoder::new().encode(source, fidelity, effort, &mut png);
    }
    png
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
    if alpha {
        return encode_rgba(pixels, size, false, compression);
    }
    assert_eq!(
        pixels.len() as u64,
        size.area() * 3,
        "expected {size} pixels (3 bytes each)"
    );
    let rgb = pixels.as_chunks::<3>().0.iter();
    let rgba: Vec<u8> = rgb.flat_map(|&[r, g, b]| [r, g, b, u8::MAX]).collect();
    encode_rgba(&rgba, size, true, compression)
}

/// Decodes a non-interlaced 8-bit RGB, RGBA, or palette PNG into a straight-alpha RGBA8
/// [`crate::FrameBuffer`].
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

    use crate::encode::crc32;
    use crate::image::SIGNATURE;

    let mut rest = png.strip_prefix(&SIGNATURE[..]).ok_or("not a PNG file")?;
    let mut header = None;
    let mut data = Vec::new();
    let mut palette: Vec<[u8; 4]> = Vec::new();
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
            b"PLTE" => {
                let colors = body.as_chunks::<3>().0.iter();
                palette = colors.map(|&[r, g, b]| [r, g, b, u8::MAX]).collect();
            }
            b"tRNS" => {
                for (color, &alpha) in palette.iter_mut().zip(body) {
                    color[3] = alpha;
                }
            }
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
        [8, 3, 0, 0, 0] => 1,
        [8, 6, 0, 0, 0] => 4,
        _ => {
            return Err(format!(
                "unsupported PNG format (expected 8-bit non-interlaced RGB/RGBA/palette): {:?}",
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
        let row = unfilter(filtered, &previous, channels)?;
        for pixel in row.chunks_exact(channels) {
            pixels.extend_from_slice(&match *pixel {
                [r, g, b, a] => [r, g, b, a],
                [r, g, b] => [r, g, b, u8::MAX],
                [index, ..] => *palette
                    .get(usize::from(index))
                    .ok_or("palette index out of range")?,
                [] => return Err("empty pixel".to_owned()),
            });
        }
        previous = row;
    }
    FrameBuffer::from_pixels(pixels, size, PixelFormat::Rgba8, AlphaMode::Straight)
        .map_err(|error| error.to_string())
}

/// Reverses the PNG scanline filter named by `filtered[0]`, using `above` as the prior row.
#[cfg(any(test, feature = "png-decode"))]
fn unfilter(filtered: &[u8], above: &[u8], channels: usize) -> Result<Vec<u8>, String> {
    let mut row = filtered[1..].to_vec();
    for at in 0..row.len() {
        let before = at.checked_sub(channels);
        let (left, up_left) = before.map_or((0, 0), |before| (row[before], above[before]));
        let up = above[at];
        let prediction = match filtered[0] {
            0 => 0,
            1 => left,
            2 => up,
            3 => u8::midpoint(left, up),
            4 => crate::encode::paeth(left, up, up_left),
            other => return Err(format!("unknown PNG filter type {other}")),
        };
        row[at] = row[at].wrapping_add(prediction);
    }
    Ok(row)
}

#[cfg(test)]
mod tests {
    use miniz_oxide::deflate::compress_to_vec_zlib;
    use miniz_oxide::inflate::decompress_to_vec_zlib;
    use tgk_core::{AlphaMode, FrameBuffer, PixelFormat, PixelSize};

    use super::*;
    use crate::encode::{chunk, crc32, paeth};
    use crate::image::SIGNATURE;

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
        chunk(
            &mut png,
            *b"IHDR",
            [&[0, 0, 0, 2, 0, 0, 0, 5, 8, 2, 0, 0, 0][..]],
        );
        chunk(
            &mut png,
            *b"IDAT",
            [&compress_to_vec_zlib(&filtered, 6)[..]],
        );
        chunk(&mut png, *b"IEND", []);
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
    fn palettes_read_back() {
        let png = |indices: &[u8]| {
            let mut png = SIGNATURE.to_vec();
            chunk(
                &mut png,
                *b"IHDR",
                [&[0, 0, 0, 2, 0, 0, 0, 1, 8, 3, 0, 0, 0][..]],
            );
            chunk(&mut png, *b"PLTE", [&[1, 2, 3, 4, 5, 6][..]]);
            // Alpha values for the first entries; omitted entries default to opaque.
            chunk(&mut png, *b"tRNS", [&[128][..]]);
            let rows = [&[0], indices].concat();
            chunk(&mut png, *b"IDAT", [&compress_to_vec_zlib(&rows, 6)[..]]);
            chunk(&mut png, *b"IEND", []);
            png
        };
        let picture = decode(&png(&[1, 0])).unwrap();
        assert_eq!(picture.pixels(), [4, 5, 6, 255, 1, 2, 3, 128]);
        assert_eq!(
            decode(&png(&[1, 2])).unwrap_err(),
            "palette index out of range"
        );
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
        let data = parts.iter().find(|(kind, _)| kind == b"IDAT");
        let rows = decompress_to_vec_zlib(&data.unwrap().1).unwrap();
        assert_eq!(rows.len(), 480 * (1 + 640), "a palette index per pixel");
    }
}
