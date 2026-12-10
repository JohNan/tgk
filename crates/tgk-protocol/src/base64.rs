//! Standard padded base64 encoding and decoding (RFC 4648 §4) for Kitty graphics payloads.
//!
//! The encoder appends directly to a caller-owned buffer and is optimized for large chunked pixel
//! payloads. The decoder is strict and accepts only canonical padded base64.

use std::fmt;

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Lookup table mapping each 12-bit value to its two base64 characters (packed little-endian).
static PAIRS: [u16; 4096] = pairs();

const fn pairs() -> [u16; 4096] {
    let mut table = [0; 4096];
    let mut n = 0;
    while n < 4096 {
        let high = ALPHABET[n >> 6] as u16;
        let low = ALPHABET[n & 0x3f] as u16;
        table[n] = high | (low << 8);
        n += 1;
    }
    table
}

/// Lookup table mapping each ASCII byte to its 6-bit base64 value, or `INVALID`.
static VALUES: [u8; 256] = values();

const INVALID: u8 = 0xff;

const fn values() -> [u8; 256] {
    let mut table = [INVALID; 256];
    let mut value: u8 = 0;
    while value < 64 {
        table[ALPHABET[value as usize] as usize] = value;
        value += 1;
    }
    table
}

/// Returns the exact encoded length in bytes for `len` input bytes, including padding.
#[must_use]
pub const fn encoded_len(len: usize) -> usize {
    len.div_ceil(3) * 4
}

/// Appends the padded base64 encoding of `input` to `out`.
///
/// ```
/// let mut out = Vec::new();
/// tgk_protocol::base64::encode(b"tgk", &mut out);
/// assert_eq!(out, b"dGdr");
/// ```
pub fn encode(input: &[u8], out: &mut Vec<u8>) {
    let start = out.len();
    out.resize(start + encoded_len(input.len()), 0);
    encode_into(input, &mut out[start..]);
}

/// Encodes `input` into `out`, which must be exactly `encoded_len(input.len())` bytes long.
fn encode_into(input: &[u8], out: &mut [u8]) {
    debug_assert_eq!(out.len(), encoded_len(input.len()));
    // Encode 6 bytes into 8 characters at a time using 4 two-character table lookups.
    let (groups, rest) = input.as_chunks::<6>();
    let (head, tail) = out.split_at_mut(groups.len() * 8);
    for (group, block) in groups.iter().zip(head.as_chunks_mut::<8>().0) {
        let [b0, b1, b2, b3, b4, b5] = *group;
        let bits = u64::from_be_bytes([0, 0, b0, b1, b2, b3, b4, b5]);
        let [p0, p1] = pair(bits >> 36);
        let [p2, p3] = pair(bits >> 24);
        let [p4, p5] = pair(bits >> 12);
        let [p6, p7] = pair(bits);
        *block = [p0, p1, p2, p3, p4, p5, p6, p7];
    }
    let (triples, last) = rest.as_chunks::<3>();
    let mut quads = tail.as_chunks_mut::<4>().0.iter_mut();
    for (triple, quad) in triples.iter().zip(&mut quads) {
        let bits = u64::from_be_bytes([0, 0, 0, 0, 0, triple[0], triple[1], triple[2]]);
        let [q0, q1] = pair(bits >> 12);
        let [q2, q3] = pair(bits);
        *quad = [q0, q1, q2, q3];
    }
    match (quads.next(), last) {
        (Some(quad), &[b0]) => {
            let [q0, q1] = pair(u64::from(b0) << 4);
            *quad = [q0, q1, b'=', b'='];
        }
        (Some(quad), &[b0, b1]) => {
            let bits = (u64::from(b0) << 10) | (u64::from(b1) << 2);
            let [q0, q1] = pair(bits >> 6);
            *quad = [q0, q1, ALPHABET[usize::from(b1 & 0x0f) << 2], b'='];
        }
        _ => {}
    }
}

fn pair(bits: u64) -> [u8; 2] {
    PAIRS[(bits & 0xfff) as usize].to_le_bytes()
}

/// Error returned when decoding invalid base64 input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DecodeError {
    /// Input length is not a multiple of 4 bytes.
    Length(usize),
    /// Encountered a byte outside the standard base64 alphabet.
    Character {
        /// Zero-based byte offset of the invalid character.
        offset: usize,
        /// The unexpected byte.
        byte: u8,
    },
    /// Misplaced `=` padding or non-zero trailing bits before padding.
    Padding,
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Length(len) => write!(f, "base64 length {len} is not a multiple of 4"),
            Self::Character { offset, byte } => {
                write!(
                    f,
                    "invalid base64 character {:?} at offset {offset}",
                    char::from(*byte)
                )
            }
            Self::Padding => f.write_str("invalid base64 padding"),
        }
    }
}

impl std::error::Error for DecodeError {}

/// Decodes padded base64 from `input` and appends the resulting bytes to `out`.
///
/// The input must be canonical: its length must be a multiple of 4, using only the standard
/// alphabet, with `=` padding allowed only in the last one or two bytes and zeroed trailing bits.
/// If decoding fails, `out` is left unchanged.
///
/// ```
/// let mut out = Vec::new();
/// tgk_protocol::base64::decode(b"dGdr", &mut out)?;
/// assert_eq!(out, b"tgk");
/// # Ok::<(), tgk_protocol::base64::DecodeError>(())
/// ```
///
/// # Errors
///
/// Returns a [`DecodeError`] if the input has an invalid length, contains non-alphabet bytes,
/// or uses invalid padding.
pub fn decode(input: &[u8], out: &mut Vec<u8>) -> Result<(), DecodeError> {
    let start = out.len();
    let result = decode_into(input, out);
    if result.is_err() {
        out.truncate(start);
    }
    result
}

fn decode_into(input: &[u8], out: &mut Vec<u8>) -> Result<(), DecodeError> {
    let (quads, rest) = input.as_chunks::<4>();
    if !rest.is_empty() {
        return Err(DecodeError::Length(input.len()));
    }
    out.reserve(quads.len() * 3);
    let last = quads.len().saturating_sub(1);
    for (index, quad) in quads.iter().enumerate() {
        let offset = index * 4;
        let padding = match quad {
            [_, _, b'=', b'='] if index == last => 2,
            [_, _, _, b'='] if index == last => 1,
            _ => 0,
        };
        let mut bits = 0_u32;
        for (position, &byte) in quad[..4 - padding].iter().enumerate() {
            let value = VALUES[usize::from(byte)];
            if value == INVALID {
                return Err(if byte == b'=' {
                    DecodeError::Padding
                } else {
                    DecodeError::Character {
                        offset: offset + position,
                        byte,
                    }
                });
            }
            bits = (bits << 6) | u32::from(value);
        }
        let [_, b0, b1, b2] = (bits << (6 * padding)).to_be_bytes();
        match padding {
            0 => out.extend_from_slice(&[b0, b1, b2]),
            1 if b2 == 0 => out.extend_from_slice(&[b0, b1]),
            2 if b1 == 0 && b2 == 0 => out.push(b0),
            _ => return Err(DecodeError::Padding),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_rng::Rng;

    fn encoded(input: &[u8]) -> String {
        let mut out = Vec::new();
        encode(input, &mut out);
        String::from_utf8(out).unwrap()
    }

    fn decoded(input: &str) -> Result<Vec<u8>, DecodeError> {
        let mut out = Vec::new();
        decode(input.as_bytes(), &mut out).map(|()| out)
    }

    /// Test vectors from RFC 4648 §10.
    const RFC_4648: [(&str, &str); 7] = [
        ("", ""),
        ("f", "Zg=="),
        ("fo", "Zm8="),
        ("foo", "Zm9v"),
        ("foob", "Zm9vYg=="),
        ("fooba", "Zm9vYmE="),
        ("foobar", "Zm9vYmFy"),
    ];

    #[test]
    fn rfc_4648_vectors() {
        for (plain, base64) in RFC_4648 {
            assert_eq!(encoded(plain.as_bytes()), base64);
            assert_eq!(decoded(base64).unwrap(), plain.as_bytes());
            assert_eq!(encoded_len(plain.len()), base64.len());
        }
    }

    #[test]
    fn whole_alphabet() {
        let bytes: Vec<u8> = (0..48).map(|six_bits| six_bits * 4).collect();
        let mut bits = 0_u64;
        let mut count = 0;
        let mut text = String::new();
        for byte in &bytes {
            bits = (bits << 8) | u64::from(*byte);
            count += 8;
            while count >= 6 {
                count -= 6;
                text.push(char::from(ALPHABET[((bits >> count) & 0x3f) as usize]));
            }
        }
        assert_eq!(encoded(&bytes), text);
        let all: Vec<u8> = (0..=255).collect();
        assert_eq!(decoded(&encoded(&all)).unwrap(), all);
    }

    #[test]
    fn appends_to_existing_output() {
        let mut out = b"keys;".to_vec();
        encode(b"foobar", &mut out);
        assert_eq!(out, b"keys;Zm9vYmFy");
        decode(b"Zg==", &mut out).unwrap();
        assert_eq!(out, b"keys;Zm9vYmFyf");
    }

    #[test]
    fn random_round_trips_match_a_bitwise_reference() {
        let mut rng = Rng::new(0x5eed_0201);
        for _ in 0..2000 {
            let len = rng.index(200);
            let mut input = vec![0; len];
            rng.fill(&mut input);
            let text = encoded(&input);
            assert_eq!(text, reference_encode(&input));
            assert_eq!(decoded(&text).unwrap(), input);
        }
    }

    /// Straightforward reference encoder following RFC 4648 directly.
    fn reference_encode(input: &[u8]) -> String {
        let mut text = String::new();
        for group in input.chunks(3) {
            let mut bytes = [0; 3];
            bytes[..group.len()].copy_from_slice(group);
            let bits = u32::from_be_bytes([0, bytes[0], bytes[1], bytes[2]]);
            for position in 0..4 {
                if position <= group.len() {
                    let value = (bits >> (18 - 6 * position)) & 0x3f;
                    text.push(char::from(ALPHABET[value as usize]));
                } else {
                    text.push('=');
                }
            }
        }
        text
    }

    #[test]
    fn rejects_malformed_input() {
        assert_eq!(decoded("Zm9"), Err(DecodeError::Length(3)));
        assert_eq!(decoded("Zm9v Zg=="), Err(DecodeError::Length(9)));
        assert_eq!(
            decoded("Zm-v"),
            Err(DecodeError::Character {
                offset: 2,
                byte: b'-'
            })
        );
        // Padding only at the very end, at most two characters, with zero unused bits.
        assert_eq!(decoded("Zg==Zm9v"), Err(DecodeError::Padding));
        assert_eq!(decoded("Z==="), Err(DecodeError::Padding));
        assert_eq!(decoded("Zh=="), Err(DecodeError::Padding));
        assert_eq!(decoded("Zm9="), Err(DecodeError::Padding));
        assert_eq!(decoded("Zm=v"), Err(DecodeError::Padding));
    }

    #[test]
    fn errors_leave_the_output_unchanged() {
        let mut out = b"kept".to_vec();
        assert!(decode(b"Zm9vZm9v====", &mut out).is_err());
        assert_eq!(out, b"kept");
    }

    #[test]
    fn errors_are_readable() {
        assert_eq!(
            DecodeError::Character {
                offset: 7,
                byte: b'*'
            }
            .to_string(),
            "invalid base64 character '*' at offset 7"
        );
        assert_eq!(
            DecodeError::Length(5).to_string(),
            "base64 length 5 is not a multiple of 4"
        );
    }
}
