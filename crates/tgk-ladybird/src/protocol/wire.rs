//! Binary wire encoding, bounds-checked decoding, and schema reflection types.
//!
//! Every protocol value implements [`Wire`]: little-endian encoding, bounds-checked decoding via
//! [`Reader`], and a static [`Type`] schema that `cargo xtask gen-host-protocol` uses to emit the
//! C++ host header.

use std::fmt;

/// Wire representation of a protocol value type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Type {
    /// Unsigned 8-bit integer.
    U8,
    /// Little-endian unsigned 16-bit integer.
    U16,
    /// Little-endian unsigned 32-bit integer.
    U32,
    /// Little-endian unsigned 64-bit integer.
    U64,
    /// Little-endian two's-complement signed 32-bit integer.
    I32,
    /// Little-endian IEEE 754 64-bit float.
    F64,
    /// Single byte: `0` for `false`, `1` for `true`.
    Bool,
    /// `u32` byte length followed by UTF-8 bytes.
    String,
    /// `u32` byte length followed by raw bytes.
    Bytes,
    /// `u32` item count followed by that many encoded items.
    List(&'static Type),
    /// Tag byte (`0` = absent, `1` = present) followed by the value when present.
    Optional(&'static Type),
    /// Struct fields encoded sequentially.
    Struct(&'static StructSchema),
    /// Single-byte enum discriminant.
    Enum(&'static EnumSchema),
}

/// Schema for a wire struct.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StructSchema {
    /// Struct name.
    pub name: &'static str,
    /// Doc comment lines attached to the struct.
    pub docs: &'static [&'static str],
    /// Fields in wire order.
    pub fields: &'static [FieldSchema],
}

/// Schema for a struct or message field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FieldSchema {
    /// Field name.
    pub name: &'static str,
    /// Doc comment lines attached to the field.
    pub docs: &'static [&'static str],
    /// Wire type of the field.
    pub ty: &'static Type,
}

/// Schema for a wire enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EnumSchema {
    /// Enum name.
    pub name: &'static str,
    /// Doc comment lines attached to the enum.
    pub docs: &'static [&'static str],
    /// Enum variants.
    pub variants: &'static [VariantSchema],
}

/// Schema for an enum variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VariantSchema {
    /// Variant name.
    pub name: &'static str,
    /// Doc comment lines attached to the variant.
    pub docs: &'static [&'static str],
    /// Wire discriminant byte.
    pub value: u8,
}

/// Schema for a single protocol message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MessageSchema {
    /// Wire type code.
    pub code: u16,
    /// Message name.
    pub name: &'static str,
    /// Doc comment lines attached to the message.
    pub docs: &'static [&'static str],
    /// Message fields in wire order.
    pub fields: &'static [FieldSchema],
}

/// Schema for all messages traveling in one direction (`ToHost` or `FromHost`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirectionSchema {
    /// Wrapper enum name.
    pub name: &'static str,
    /// Doc comment lines attached to the enum.
    pub docs: &'static [&'static str],
    /// Messages in this direction.
    pub messages: &'static [MessageSchema],
}

/// Errors returned while decoding a wire message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum DecodeError {
    /// Input ended before a value finished decoding.
    Truncated,
    /// Unread bytes remained after the last field of a message.
    TrailingBytes(usize),
    /// Unrecognized message type code.
    UnknownType(u16),
    /// Byte value does not match any variant of the named enum.
    InvalidEnum {
        /// Enum type name.
        name: &'static str,
        /// Invalid wire byte.
        value: u8,
    },
    /// Boolean byte was neither `0` nor `1`.
    InvalidBool(u8),
    /// Optional tag byte was neither `0` nor `1`.
    InvalidOptional(u8),
    /// String payload was not valid UTF-8.
    InvalidUtf8,
    /// Declared length or item count exceeds the remaining bytes in the message.
    TooLong(u32),
    /// Message header length was smaller than 2 or larger than [`MAX_MESSAGE_LEN`](crate::protocol::MAX_MESSAGE_LEN).
    BadLength(u32),
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => f.write_str("message ended mid-value"),
            Self::TrailingBytes(count) => {
                write!(f, "{count} trailing bytes after message")
            }
            Self::UnknownType(code) => write!(f, "unknown message type {code:#06x}"),
            Self::InvalidEnum { name, value } => write!(f, "invalid {name} discriminant {value}"),
            Self::InvalidBool(value) => write!(f, "invalid boolean byte {value}"),
            Self::InvalidOptional(value) => write!(f, "invalid optional tag {value}"),
            Self::InvalidUtf8 => f.write_str("string is not valid UTF-8"),
            Self::TooLong(len) => write!(f, "length {len} exceeds remaining message bytes"),
            Self::BadLength(len) => write!(f, "message length {len} is out of range"),
        }
    }
}

impl std::error::Error for DecodeError {}

/// Bounds-checked cursor for decoding a message payload.
#[derive(Debug)]
pub struct Reader<'a> {
    bytes: &'a [u8],
}

impl<'a> Reader<'a> {
    /// Creates a reader over `bytes`.
    #[must_use]
    pub fn new(bytes: &'a [u8]) -> Self {
        Self { bytes }
    }

    /// Number of unread bytes left in the slice.
    #[must_use]
    pub fn remaining(&self) -> usize {
        self.bytes.len()
    }

    /// Reads and consumes the next `len` bytes.
    ///
    /// # Errors
    ///
    /// Returns [`DecodeError::Truncated`] if fewer than `len` bytes remain.
    pub fn take(&mut self, len: usize) -> Result<&'a [u8], DecodeError> {
        if len > self.bytes.len() {
            return Err(DecodeError::Truncated);
        }
        let (taken, rest) = self.bytes.split_at(len);
        self.bytes = rest;
        Ok(taken)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], DecodeError> {
        let mut array = [0; N];
        array.copy_from_slice(self.take(N)?);
        Ok(array)
    }

    /// Reads a length or item count and validates it against the remaining bytes before any
    /// allocation happens.
    fn count(&mut self, min_len: usize) -> Result<usize, DecodeError> {
        let count = u32::decode(self)?;
        let len = usize::try_from(count).map_err(|_| DecodeError::TooLong(count))?;
        if len.saturating_mul(min_len.max(1)) > self.remaining() {
            return Err(DecodeError::TooLong(count));
        }
        Ok(len)
    }

    /// Verifies that no trailing bytes remain in the message.
    ///
    /// # Errors
    ///
    /// Returns [`DecodeError::TrailingBytes`] if any bytes are unread.
    pub fn finish(self) -> Result<(), DecodeError> {
        match self.bytes.len() {
            0 => Ok(()),
            left => Err(DecodeError::TrailingBytes(left)),
        }
    }
}

/// Trait implemented by types that can be encoded and decoded in protocol messages.
pub trait Wire: Sized {
    /// Static wire type descriptor used for C++ code generation.
    const TYPE: Type;
    /// Minimum encoded size in bytes, used to validate list counts before allocating.
    const MIN_LEN: usize;

    /// Appends the encoded representation of `self` to `out`.
    fn encode(&self, out: &mut Vec<u8>);

    /// Decodes a value from `reader`.
    ///
    /// # Errors
    ///
    /// Returns a [`DecodeError`] if the input bytes are malformed or truncated.
    fn decode(reader: &mut Reader<'_>) -> Result<Self, DecodeError>;
}

macro_rules! integers {
    ($($integer:ty => $type:ident),* $(,)?) => {
        $(
            impl Wire for $integer {
                const TYPE: Type = Type::$type;
                const MIN_LEN: usize = size_of::<$integer>();

                fn encode(&self, out: &mut Vec<u8>) {
                    out.extend_from_slice(&self.to_le_bytes());
                }

                fn decode(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
                    reader.array().map(<$integer>::from_le_bytes)
                }
            }
        )*
    };
}

integers!(u8 => U8, u16 => U16, u32 => U32, u64 => U64, i32 => I32, f64 => F64);

impl Wire for bool {
    const TYPE: Type = Type::Bool;
    const MIN_LEN: usize = 1;

    fn encode(&self, out: &mut Vec<u8>) {
        out.push(u8::from(*self));
    }

    fn decode(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        match u8::decode(reader)? {
            0 => Ok(false),
            1 => Ok(true),
            other => Err(DecodeError::InvalidBool(other)),
        }
    }
}

fn encode_len(len: usize, out: &mut Vec<u8>) {
    let len = u32::try_from(len).expect("length exceeds u32::MAX");
    len.encode(out);
}

impl Wire for String {
    const TYPE: Type = Type::String;
    const MIN_LEN: usize = 4;

    fn encode(&self, out: &mut Vec<u8>) {
        encode_len(self.len(), out);
        out.extend_from_slice(self.as_bytes());
    }

    fn decode(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        let len = reader.count(1)?;
        let bytes = reader.take(len)?;
        std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|_| DecodeError::InvalidUtf8)
    }
}

/// Raw byte blob encoded as [`Type::Bytes`] rather than `List(U8)`.
#[derive(Clone, Default, PartialEq, Eq, Hash)]
pub struct Bytes(pub Vec<u8>);

impl fmt::Debug for Bytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Bytes({} bytes)", self.0.len())
    }
}

impl Wire for Bytes {
    const TYPE: Type = Type::Bytes;
    const MIN_LEN: usize = 4;

    fn encode(&self, out: &mut Vec<u8>) {
        encode_len(self.0.len(), out);
        out.extend_from_slice(&self.0);
    }

    fn decode(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        let len = reader.count(1)?;
        reader.take(len).map(|bytes| Self(bytes.to_vec()))
    }
}

impl<T: Wire> Wire for Vec<T> {
    const TYPE: Type = Type::List(&T::TYPE);
    const MIN_LEN: usize = 4;

    fn encode(&self, out: &mut Vec<u8>) {
        encode_len(self.len(), out);
        for item in self {
            item.encode(out);
        }
    }

    fn decode(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        let len = reader.count(T::MIN_LEN)?;
        let mut items = Vec::with_capacity(len);
        for _ in 0..len {
            items.push(T::decode(reader)?);
        }
        Ok(items)
    }
}

impl<T: Wire> Wire for Option<T> {
    const TYPE: Type = Type::Optional(&T::TYPE);
    const MIN_LEN: usize = 1;

    fn encode(&self, out: &mut Vec<u8>) {
        match self {
            None => out.push(0),
            Some(value) => {
                out.push(1);
                value.encode(out);
            }
        }
    }

    fn decode(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        match u8::decode(reader)? {
            0 => Ok(None),
            1 => T::decode(reader).map(Some),
            other => Err(DecodeError::InvalidOptional(other)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encoded<T: Wire>(value: &T) -> Vec<u8> {
        let mut out = Vec::new();
        value.encode(&mut out);
        out
    }

    fn decoded<T: Wire>(bytes: &[u8]) -> Result<T, DecodeError> {
        let mut reader = Reader::new(bytes);
        let value = T::decode(&mut reader)?;
        reader.finish()?;
        Ok(value)
    }

    #[test]
    fn numbers_are_little_endian() {
        assert_eq!(encoded(&0x1234_u16), [0x34, 0x12]);
        assert_eq!(encoded(&0x0102_0304_u32), [4, 3, 2, 1]);
        assert_eq!(encoded(&-2_i32), [0xfe, 0xff, 0xff, 0xff]);
        assert_eq!(encoded(&1.0_f64), [0, 0, 0, 0, 0, 0, 0xf0, 0x3f]);
        assert_eq!(
            decoded::<u64>(&[1, 0, 0, 0, 0, 0, 0, 0x80]),
            Ok(0x8000_0000_0000_0001)
        );
        assert_eq!(decoded::<u32>(&[1, 2, 3]), Err(DecodeError::Truncated));
    }

    #[test]
    fn booleans_and_optionals_have_strict_tags() {
        assert_eq!(decoded::<bool>(&[1]), Ok(true));
        assert_eq!(decoded::<bool>(&[2]), Err(DecodeError::InvalidBool(2)));
        assert_eq!(encoded(&Some(7_u8)), [1, 7]);
        assert_eq!(encoded(&None::<u8>), [0]);
        assert_eq!(
            decoded::<Option<u8>>(&[2, 7]),
            Err(DecodeError::InvalidOptional(2))
        );
    }

    #[test]
    fn strings_and_bytes_carry_their_length() {
        assert_eq!(encoded(&"é".to_owned()), [2, 0, 0, 0, 0xc3, 0xa9]);
        assert_eq!(
            decoded::<String>(&[1, 0, 0, 0, 0xff]),
            Err(DecodeError::InvalidUtf8)
        );
        assert_eq!(
            decoded::<String>(&[5, 0, 0, 0, b'a']),
            Err(DecodeError::TooLong(5))
        );
        assert_eq!(decoded::<Bytes>(&[2, 0, 0, 0, 9, 8]), Ok(Bytes(vec![9, 8])));
        assert_eq!(format!("{:?}", Bytes(vec![0; 3])), "Bytes(3 bytes)");
    }

    #[test]
    fn lists_are_checked_before_anything_is_allocated() {
        assert_eq!(encoded(&vec![1_u16, 2]), [2, 0, 0, 0, 1, 0, 2, 0]);
        // Reject an absurd count immediately without trying to allocate for it.
        assert_eq!(
            decoded::<Vec<u64>>(&[0xff, 0xff, 0xff, 0xff, 0]),
            Err(DecodeError::TooLong(u32::MAX))
        );
        assert_eq!(
            decoded::<Vec<u16>>(&[2, 0, 0, 0, 1, 0, 2]),
            Err(DecodeError::TooLong(2))
        );
        assert_eq!(
            decoded::<Vec<u8>>(&[0, 0, 0, 0, 1]),
            Err(DecodeError::TrailingBytes(1))
        );
    }
}
