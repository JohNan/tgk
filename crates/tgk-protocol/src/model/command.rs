//! Parser for Kitty graphics command control data (`key=value,...`).

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Letter(&'static [u8]),
    Unsigned,
    Signed,
}

/// Key types accepted by kitty's graphics parser; any other key causes the command to be dropped.
fn kind(key: u8) -> Option<Kind> {
    Some(match key {
        b'a' => Kind::Letter(b"Tacdfpqt"),
        b'd' => Kind::Letter(b"aAcCfFiInNpPqQrRxXyYzZ"),
        b't' => Kind::Letter(b"dfst"),
        b'o' => Kind::Letter(b"z"),
        b'e' => Kind::Letter(b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz"),
        b'z' | b'H' | b'V' => Kind::Signed,
        b'f' | b'm' | b'i' | b'I' | b'p' | b'q' | b'w' | b'h' | b'x' | b'y' | b'v' | b's'
        | b'S' | b'O' | b'c' | b'r' | b'X' | b'Y' | b'C' | b'U' | b'P' | b'Q' | b'N' => {
            Kind::Unsigned
        }
        _ => return None,
    })
}

const MAX_DIGITS: usize = 10;

/// Parsed control keys and values for a single Kitty graphics command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Command {
    values: [Option<i64>; 52],
}

fn index(key: u8) -> usize {
    match key {
        b'A'..=b'Z' => usize::from(key - b'A'),
        _ => 26 + usize::from(key.wrapping_sub(b'a') % 26),
    }
}

impl Command {
    /// Parses comma-separated `key=value` control pairs, returning a description of the first
    /// syntax or range error that would cause a terminal to drop the command.
    pub(super) fn parse(control: &[u8]) -> Result<Self, String> {
        let mut command = Self { values: [None; 52] };
        let mut rest = control;
        while let Some((&key, after_key)) = rest.split_first() {
            let kind = kind(key).ok_or_else(|| format!("unknown key {}", describe(key)))?;
            let Some((b'=', value)) = after_key.split_first() else {
                return Err(format!("missing '=' after key {}", char::from(key)));
            };
            let (parsed, after) = read_value(key, kind, value)?;
            command.values[index(key)] = Some(parsed);
            rest = match after.split_first() {
                None => after,
                Some((b',', next)) => next,
                Some((&other, _)) => {
                    return Err(format!(
                        "unexpected {} after value of {}",
                        describe(other),
                        char::from(key)
                    ));
                }
            };
        }
        Ok(command)
    }

    pub(super) fn has(&self, key: u8) -> bool {
        self.values[index(key)].is_some()
    }

    pub(super) fn only(&self, keys: &[u8]) -> bool {
        (0..self.values.len())
            .all(|slot| self.values[slot].is_none() || keys.iter().any(|&key| index(key) == slot))
    }

    pub(super) fn letter(&self, key: u8) -> Option<u8> {
        self.values[index(key)].and_then(|value| u8::try_from(value).ok())
    }

    pub(super) fn number(&self, key: u8) -> Option<u32> {
        self.values[index(key)].and_then(|value| u32::try_from(value).ok())
    }

    pub(super) fn get(&self, key: u8) -> u32 {
        self.number(key).unwrap_or(0)
    }

    pub(super) fn signed(&self, key: u8) -> i32 {
        self.values[index(key)]
            .and_then(|value| i32::try_from(value).ok())
            .unwrap_or(0)
    }

    pub(super) fn action(&self) -> u8 {
        self.letter(b'a').unwrap_or(b't')
    }

    pub(super) fn medium(&self) -> u8 {
        self.letter(b't').unwrap_or(b'd')
    }

    pub(super) fn id(&self) -> u32 {
        self.get(b'i')
    }

    pub(super) fn image_number(&self) -> u32 {
        self.get(b'I')
    }

    pub(super) fn placement(&self) -> u32 {
        self.get(b'p')
    }

    pub(super) fn more(&self) -> bool {
        self.get(b'm') == 1
    }

    pub(super) fn quiet(&self) -> u32 {
        self.get(b'q')
    }
}

fn read_value(key: u8, kind: Kind, bytes: &[u8]) -> Result<(i64, &[u8]), String> {
    let name = char::from(key);
    match kind {
        Kind::Letter(allowed) => match bytes.split_first() {
            Some((&letter, rest)) if allowed.contains(&letter) => Ok((i64::from(letter), rest)),
            Some((&other, _)) => Err(format!("invalid value {} for {name}", describe(other))),
            None => Err(format!("missing value for {name}")),
        },
        Kind::Unsigned => {
            let (value, rest) = read_digits(name, bytes)?;
            u32::try_from(value)
                .map(|_| (value, rest))
                .map_err(|_| format!("{name}={value} overflows 32 bits"))
        }
        Kind::Signed => {
            let (negative, digits) = match bytes.split_first() {
                Some((b'-', rest)) => (true, rest),
                _ => (false, bytes),
            };
            let (magnitude, rest) = read_digits(name, digits)?;
            let value = if negative { -magnitude } else { magnitude };
            i32::try_from(value)
                .map(|_| (value, rest))
                .map_err(|_| format!("{name}={value} overflows 32 bits"))
        }
    }
}

fn read_digits(name: char, bytes: &[u8]) -> Result<(i64, &[u8]), String> {
    let count = bytes
        .iter()
        .take(MAX_DIGITS)
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    if count == 0 {
        return Err(format!("expected a number for {name}"));
    }
    let (digits, rest) = bytes.split_at(count);
    let value = digits
        .iter()
        .fold(0_i64, |value, digit| value * 10 + i64::from(digit - b'0'));
    Ok((value, rest))
}

fn describe(byte: u8) -> String {
    if byte.is_ascii_graphic() {
        format!("{:?}", char::from(byte))
    } else {
        format!("0x{byte:02x}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(control: &str) -> Command {
        Command::parse(control.as_bytes()).unwrap()
    }

    #[test]
    fn reads_letters_numbers_and_signed_values() {
        let command = parse("a=T,i=31,f=24,t=s,s=1,v=2,S=6,z=-5,H=3,o=z,q=2,e=f");
        assert_eq!(command.action(), b'T');
        assert_eq!(command.id(), 31);
        assert_eq!(
            (command.get(b'f'), command.get(b's'), command.get(b'v')),
            (24, 1, 2)
        );
        assert_eq!(command.medium(), b's');
        assert_eq!(command.letter(b'o'), Some(b'z'));
        assert_eq!(command.letter(b'e'), Some(b'f'));
        assert_eq!(
            (
                command.signed(b'z'),
                command.signed(b'H'),
                command.signed(b'V')
            ),
            (-5, 3, 0)
        );
        assert_eq!(command.quiet(), 2);
        assert!(command.has(b'S') && !command.has(b'O'));
    }

    #[test]
    fn defaults() {
        let command = parse("");
        assert_eq!(
            (command.action(), command.medium(), command.quiet()),
            (b't', b'd', 0)
        );
        assert_eq!(
            (command.id(), command.placement(), command.more()),
            (0, 0, false)
        );
        assert!(command.only(b""));
    }

    #[test]
    fn numbers_reach_their_limits() {
        assert_eq!(parse("i=4294967295").id(), u32::MAX);
        assert_eq!(parse("i=0000000007").id(), 7);
        assert_eq!(parse("z=-2147483648").signed(b'z'), i32::MIN);
        assert_eq!(parse("z=2147483647").signed(b'z'), i32::MAX);
    }

    #[test]
    fn a_trailing_comma_is_accepted_and_later_keys_win() {
        let command = parse("i=1,i=2,");
        assert_eq!(command.id(), 2);
    }

    #[test]
    fn rejects_what_terminals_drop() {
        for control in [
            "a=x",
            "a=TT",
            "d=b",
            "t=x",
            "o=y",
            "e=1",
            "i=x",
            "i=-1",
            "i=",
            "i=4294967296",
            "i=12345678901",
            "z=2147483648",
            "z=-2147483649",
            "z=-",
            "s=+1",
            "1=2",
            "i",
            "a",
            "i=1,,v=2",
            "i=1;",
            "g=1",
            "A=1",
            "i=1 ",
            ",i=1",
            "i==1",
        ] {
            assert!(
                Command::parse(control.as_bytes()).is_err(),
                "{control} should be rejected"
            );
        }
    }

    #[test]
    fn explains_what_is_wrong() {
        let error = |control: &str| Command::parse(control.as_bytes()).unwrap_err();
        assert_eq!(error("g=1"), "unknown key 'g'");
        assert_eq!(error("i"), "missing '=' after key i");
        assert_eq!(error("a=x"), "invalid value 'x' for a");
        assert_eq!(error("i=x"), "expected a number for i");
        assert_eq!(error("i=4294967296"), "i=4294967296 overflows 32 bits");
        assert_eq!(error("i=1 "), "unexpected 0x20 after value of i");
        assert_eq!(error("i=1\x01"), "unexpected 0x01 after value of i");
    }

    #[test]
    fn only_accepts_subsets() {
        let command = parse("a=f,q=1,m=1");
        assert!(command.only(b"aqm"));
        assert!(command.only(b"aqmi"));
        assert!(!command.only(b"qm"));
    }
}
