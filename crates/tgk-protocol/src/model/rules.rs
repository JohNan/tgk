//! Protocol hygiene rules checked by [`Model`](super::Model).

use std::fmt;

use crate::kitty::CHUNK_LEN;

/// A recorded protocol hygiene violation along with where it occurred.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Violation {
    /// The violated rule.
    pub rule: Rule,
    /// Where the violation occurred (for example, `graphics command 12 (a=T,i=5,p=1)`).
    pub context: String,
}

impl fmt::Display for Violation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.context, self.rule)
    }
}

/// Protocol hygiene rules audited by [`Model`](super::Model).
///
/// Each variant flags behavior that terminals reject, mishandle, or interpret inconsistently.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Rule {
    /// A malformed graphics command that terminals silently drop (bad keys, out-of-range values,
    /// invalid base64, or specifying both `i` and `I`).
    Malformed {
        /// Reason the command was rejected.
        reason: String,
    },
    /// Escape sequences dropped by the tokenizer as canceled, malformed, or oversized.
    Unparsable {
        /// Number of dropped sequences.
        sequences: u64,
    },
    /// Inline payload exceeded the 4096-byte chunk limit (kitty drops sequences over 256 KiB and
    /// prints the remainder as garbage text).
    Oversized {
        /// Actual payload length in bytes.
        len: usize,
    },
    /// Non-final chunk payload length was not a multiple of 4 base64 bytes, which corrupts
    /// decoding in terminals that decode each chunk independently.
    UnalignedChunk {
        /// Chunk payload length in bytes.
        len: usize,
    },
    /// Continuation chunk included unexpected keys or changed `q` from the initial chunk.
    ContinuationKeys,
    /// Another graphics command arrived between chunks of an in-progress upload.
    Interleaved,
    /// Continuation chunk arrived with no chunked upload in progress.
    OrphanChunk,
    /// Chunked upload overwrote an existing image id (kitty and Ghostty 1.4 delete the old image
    /// on the first chunk, leaving a blank gap until the last chunk arrives).
    ChunkedReplacement {
        /// Replaced image id.
        id: u32,
    },
    /// Command omitted both `i` and `I`, so it cannot be addressed later and receives no reply.
    MissingImageId,
    /// Command referenced an image id or number not stored in the terminal.
    UnknownImage {
        /// Key used (`i` for id, `I` for number).
        key: char,
        /// Referenced value.
        value: u32,
    },
    /// Direct placement omitted `C=1`, moving the cursor and potentially scrolling the screen.
    CursorMovement,
    /// Placement omitted `p`, or upload used `I`, causing objects to accumulate instead of replacing.
    PileUp,
    /// Reused a POSIX shared-memory name (could race with a terminal still reading an earlier command).
    SharedMemoryReused {
        /// Reused shared-memory name.
        name: String,
    },
    /// Shared-memory upload omitted `S=` (macOS rounds shared-memory objects up to page size).
    SharedMemoryWithoutSize,
    /// Displayed frame changed inside a synchronized update (kitty renders it immediately, before
    /// the synchronized update finishes).
    FrameEditInSynchronizedUpdate,
    /// RGBA or translucent PNG frame edit applied to an image originally uploaded as RGB (kitty
    /// drops alpha while Ghostty keeps it).
    RgbaEditOfRgbImage {
        /// Target image id.
        id: u32,
    },
    /// `CSI 2 J` freed images that had no placements (such as preloaded images).
    ClearedUnplacedImages {
        /// Number of unplaced images freed.
        count: usize,
    },
    /// A tmux passthrough DCS wrapper ended mid-sequence (tmux may interleave output between wrappers).
    SplitPassthrough,
    /// Graphics command sent directly to tmux without a passthrough wrapper after the program has
    /// already sent a `DA1` query (silently dropped by tmux).
    Unwrapped,
    /// Feature not implemented by the reference model.
    Unsupported {
        /// Description of the unmodeled feature.
        feature: &'static str,
    },
}

impl fmt::Display for Rule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Malformed { reason } => write!(f, "malformed graphics command ({reason})"),
            Self::Unparsable { sequences } => {
                write!(f, "{sequences} unparsable escape sequence(s)")
            }
            Self::Oversized { len } => {
                write!(
                    f,
                    "chunk payload is {len} bytes, exceeding the {CHUNK_LEN}-byte limit"
                )
            }
            Self::UnalignedChunk { len } => {
                write!(f, "non-final chunk is {len} bytes, not a multiple of 4")
            }
            Self::ContinuationKeys => {
                f.write_str("continuation chunk carries keys that belong on the first chunk")
            }
            Self::Interleaved => {
                f.write_str("command interleaved between chunks of an active upload")
            }
            Self::OrphanChunk => {
                f.write_str("continuation chunk with no chunked upload in progress")
            }
            Self::ChunkedReplacement { id } => write!(
                f,
                "chunked upload replaces image {id}, leaving it blank until the last chunk"
            ),
            Self::MissingImageId => f.write_str("command missing both image id and image number"),
            Self::UnknownImage { key, value } => write!(f, "no image found for {key}={value}"),
            Self::CursorMovement => f.write_str("placement without C=1 moves the cursor"),
            Self::PileUp => f.write_str(
                "placement without a placement id (or upload using image number) piles up objects",
            ),
            Self::SharedMemoryReused { name } => {
                write!(f, "shared-memory name {name:?} was already used")
            }
            Self::SharedMemoryWithoutSize => f.write_str("shared-memory upload missing S="),
            Self::FrameEditInSynchronizedUpdate => {
                f.write_str("displayed frame changed inside a synchronized update")
            }
            Self::RgbaEditOfRgbImage { id } => {
                write!(f, "RGBA frame edit applied to RGB image {id}")
            }
            Self::ClearedUnplacedImages { count } => {
                write!(f, "CSI 2 J freed {count} unplaced image(s)")
            }
            Self::SplitPassthrough => {
                f.write_str("tmux passthrough wrapper ends in the middle of an escape sequence")
            }
            Self::Unwrapped => {
                f.write_str("graphics command sent without tmux passthrough wrapper")
            }
            Self::Unsupported { feature } => write!(f, "model does not implement {feature}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn violations_read_as_sentences() {
        let violation = Violation {
            rule: Rule::CursorMovement,
            context: "graphics command 3 (a=p,i=1,p=1)".to_owned(),
        };
        assert_eq!(
            violation.to_string(),
            "graphics command 3 (a=p,i=1,p=1): placement without C=1 moves the cursor"
        );
        assert_eq!(
            Rule::UnknownImage { key: 'i', value: 7 }.to_string(),
            "no image found for i=7"
        );
    }
}
