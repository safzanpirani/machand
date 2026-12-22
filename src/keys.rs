//! Key names to virtual key codes (ANSI positions) and modifier flags.

pub const SHIFT: u64 = 0x0002_0000;
pub const CONTROL: u64 = 0x0004_0000;
pub const OPTION: u64 = 0x0008_0000;
pub const COMMAND: u64 = 0x0010_0000;

/// One chord: the modifier flags and the key code pressed with them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Chord {
    pub flags: u64,
    pub key: u16,
}

fn modifier(name: &str) -> Option<u64> {
    Some(match name {
        "shift" => SHIFT,
        "ctrl" | "control" => CONTROL,
        "alt" | "opt" | "option" => OPTION,
        "cmd" | "command" | "meta" | "super" | "win" => COMMAND,
        _ => return None,
    })
}

fn key_code(name: &str) -> Option<u16> {
    const LETTERS: [u16; 26] = [
        0, 11, 8, 2, 14, 3, 5, 4, 34, 38, 40, 37, 46, 45, 31, 35, 12, 15, 1, 17, 32, 9, 13, 7, 16,
        6,
    ];
    const DIGITS: [u16; 10] = [29, 18, 19, 20, 21, 23, 22, 26, 28, 25];
    const FUNCTION: [u16; 12] = [122, 120, 99, 118, 96, 97, 98, 100, 101, 109, 103, 111];
    if let [c] = name.as_bytes() {
        if c.is_ascii_lowercase() {
            return Some(LETTERS[usize::from(c - b'a')]);
        }
        if c.is_ascii_digit() {
            return Some(DIGITS[usize::from(c - b'0')]);
        }
    }
    if let Some(n) = name.strip_prefix('f').and_then(|n| n.parse::<usize>().ok()) {
        return FUNCTION.get(n.checked_sub(1)?).copied();
    }
    Some(match name {
        "return" | "enter" => 36,
        "tab" => 48,
        "space" | " " => 49,
        "backspace" | "delete" => 51,
        "esc" | "escape" => 53,
        "del" | "forwarddelete" => 117,
        "home" => 115,
        "end" => 119,
        "pageup" => 116,
        "pagedown" => 121,
        "left" => 123,
        "right" => 124,
        "down" => 125,
        "up" => 126,
        "-" | "minus" => 27,
        "=" | "equal" | "plus" => 24,
        "[" => 33,
        "]" => 30,
        ";" => 41,
        "'" => 39,
        "," | "comma" => 43,
        "." | "period" => 47,
        "/" | "slash" => 44,
        "\\" => 42,
        "`" => 50,
        _ => return None,
    })
}

/// Parse `["cmd", "s"]` (or `["cmd+s"]`): any number of modifiers and exactly one key.
pub fn chord(keys: &[String]) -> Result<Chord, String> {
    let mut flags = 0;
    let mut key = None;
    for part in keys.iter().flat_map(|k| {
        if k.chars().count() > 1 { k.split('+').collect::<Vec<_>>() } else { vec![k.as_str()] }
    }) {
        let name = if part == " " { part.to_string() } else { part.trim().to_lowercase() };
        if let Some(flag) = modifier(&name) {
            flags |= flag;
        } else {
            let code = key_code(&name).ok_or_else(|| format!("unknown key {part:?}"))?;
            if key.replace(code).is_some() {
                return Err("a chord takes one key besides the modifiers".into());
            }
        }
    }
    key.map(|key| Chord { flags, key }).ok_or_else(|| "a chord needs a key besides the modifiers".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(keys: &[&str]) -> Result<Chord, String> {
        chord(&keys.iter().map(|k| (*k).to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn chords_parse_in_both_spellings() {
        assert_eq!(parse(&["cmd", "shift", "s"]), Ok(Chord { flags: COMMAND | SHIFT, key: 1 }));
        assert_eq!(parse(&["ctrl+f5"]), Ok(Chord { flags: CONTROL, key: 96 }));
        assert_eq!(parse(&["Return"]), Ok(Chord { flags: 0, key: 36 }));
        assert!(parse(&["cmd"]).is_err());
        assert!(parse(&["a", "b"]).is_err());
        assert!(parse(&["hyper"]).is_err());
    }
}
