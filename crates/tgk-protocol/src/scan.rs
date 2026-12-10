//! Fast byte-slice scanning helpers.

/// Returns the index of the first byte in `bytes` matched by `matches`.
///
/// String bodies and graphics commands are mostly long runs of non-matching bytes, so we test
/// 32-byte blocks branchlessly (enabling auto-vectorization) and only scan individual bytes
/// inside the matching block.
pub(crate) fn find(bytes: &[u8], matches: impl Fn(u8) -> bool) -> Option<usize> {
    const BLOCK: usize = 32;
    let (blocks, _) = bytes.as_chunks::<BLOCK>();
    let start = blocks
        .iter()
        .position(|block| {
            block
                .iter()
                .fold(false, |found, &byte| found | matches(byte))
        })
        .map_or(blocks.len() * BLOCK, |index| index * BLOCK);
    bytes[start..]
        .iter()
        .position(|&byte| matches(byte))
        .map(|index| start + index)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_rng::Rng;

    #[test]
    fn finds_the_first_match_anywhere() {
        let is_escape = |byte| byte == 0x1b;
        assert_eq!(find(b"", is_escape), None);
        assert_eq!(find(&[b'a'; 100], is_escape), None);
        for len in [1, 31, 32, 33, 64, 100] {
            for at in 0..len {
                let mut bytes = vec![b'a'; len];
                bytes[at] = 0x1b;
                if at + 1 < len {
                    bytes[len - 1] = 0x1b;
                }
                assert_eq!(find(&bytes, is_escape), Some(at), "{len} bytes, at {at}");
            }
        }
    }

    #[test]
    fn agrees_with_a_plain_search() {
        let mut rng = Rng::new(5);
        for _ in 0..2000 {
            let mut bytes = vec![0; rng.index(200)];
            for byte in &mut bytes {
                // Mostly printable, with an occasional control.
                *byte = if rng.below(40) == 0 {
                    rng.byte() % 0x20
                } else {
                    b'A'
                };
            }
            let is_control = |byte| byte < 0x20;
            let expected = bytes.iter().position(|&byte| is_control(byte));
            assert_eq!(find(&bytes, is_control), expected, "{bytes:?}");
        }
    }
}
