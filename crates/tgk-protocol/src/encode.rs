//! Helpers for writing escape sequences.

/// Appends the ASCII decimal representation of `value` to `out`.
pub(crate) fn push_decimal(out: &mut Vec<u8>, mut value: u64) {
    let mut digits = [0; 20];
    let mut start = digits.len();
    loop {
        start -= 1;
        digits[start] = b'0' + (value % 10).to_le_bytes()[0];
        value /= 10;
        if value == 0 {
            break;
        }
    }
    out.extend_from_slice(&digits[start..]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decimal_digits() {
        for (value, text) in [
            (0, "0"),
            (9, "9"),
            (10, "10"),
            (4_294_967_295, "4294967295"),
            (u64::MAX, "18446744073709551615"),
        ] {
            let mut out = b"=".to_vec();
            push_decimal(&mut out, value);
            assert_eq!(out, format!("={text}").as_bytes());
        }
    }
}
