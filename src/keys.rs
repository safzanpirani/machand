//! Key names to virtual key codes (ANSI positions) and modifier flags, and how text is typed.

use std::collections::HashMap;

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
        "pageup" | "pgup" | "prior" => 116,
        "pagedown" | "pgdn" | "pgdown" | "next" => 121,
        "left" | "arrowleft" | "leftarrow" => 123,
        "right" | "arrowright" | "rightarrow" => 124,
        "down" | "arrowdown" | "downarrow" => 125,
        "up" | "arrowup" | "uparrow" => 126,
        "-" | "minus" => 27,
        "=" | "equal" | "+" | "plus" => 24,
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

/// The key that types a character together with Shift, on the ANSI positions as above.
fn shifted(name: &str) -> Option<&'static str> {
    Some(match name {
        "!" => "1",
        "@" => "2",
        "#" => "3",
        "$" => "4",
        "%" => "5",
        "^" => "6",
        "&" => "7",
        "*" | "asterisk" => "8",
        "(" => "9",
        ")" => "0",
        "_" | "underscore" => "-",
        "{" => "[",
        "}" => "]",
        ":" | "colon" => ";",
        "\"" => "'",
        "<" => ",",
        ">" => ".",
        "?" | "question" => "/",
        "|" => "\\",
        "~" => "`",
        _ => return None,
    })
}

/// Parse `["cmd", "s"]` (or `["cmd+s"]`): any number of modifiers and exactly one key.
pub fn chord(keys: &[String]) -> Result<Chord, String> {
    let mut flags = 0;
    let mut key = None;
    let mut plus = false;
    for part in keys.iter().flat_map(|k| {
        if k.chars().count() > 1 { k.split('+').collect::<Vec<_>>() } else { vec![k.as_str()] }
    }) {
        let name = if part == " " { part.to_string() } else { part.trim().to_lowercase() };
        if let Some(flag) = modifier(&name) {
            flags |= flag;
        } else {
            plus |= matches!(name.as_str(), "+" | "plus");
            let base = shifted(&name);
            if base.is_some() {
                flags |= SHIFT;
            }
            // Agents also write the names of other systems: Page_Down, Forward-Delete, arrow_left.
            let code = key_code(base.unwrap_or(&name))
                .or_else(|| key_code(&name.replace(['_', '-', ' '], "")))
                .ok_or_else(|| format!("unknown key {part:?}"))?;
            if key.replace(code).is_some() {
                return Err("a chord takes one key besides the modifiers".into());
            }
        }
    }
    // Apps call the shortcut Command and "=" by the name Command-Plus. Any other plus needs its Shift.
    if plus && flags & COMMAND == 0 {
        flags |= SHIFT;
    }
    key.map(|key| Chord { flags, key }).ok_or_else(|| "a chord needs a key besides the modifiers".into())
}

/// How text reaches the control that has the keyboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Typing {
    /// Up to 20 UTF-16 units in one event: fast, for text fields.
    Chunks,
    /// One key event per character, for apps that listen for keys themselves.
    Keys,
}

/// Whether a control with this role shows the text that is typed into it.
pub fn is_text_field(role: &str) -> bool {
    matches!(role, "AXTextField" | "AXTextArea" | "AXComboBox")
}

/// Anything but a text field may hear only the first character of an event, so it gets one key
/// per character.
pub fn typing(role: &str, has_text_range: bool) -> Typing {
    if is_text_field(role) && has_text_range { Typing::Chunks } else { Typing::Keys }
}

/// Where the text after a Tab may go. An editor, a terminal or a grid can keep the keyboard, but the rest of a form must
/// not go into the same single-line field, into a new sheet, or onto a button.
pub fn tab_target(role: &str, same_field: bool, from: Option<u32>, to: Option<u32>) -> bool {
    let field = is_text_field(role) || matches!(role, "AXPopUpButton" | "AXIncrementor" | "AXDateField" | "AXDateTimeArea");
    if same_field {
        return role == "AXTextArea" || !field;
    }
    field && from.is_some() && from == to
}

/// What a field holds after `text` has taken the place of `picked`, a start and a length in UTF-16 units. Without that, or
/// when it does not fit the old text, `text` goes to the end.
pub fn put_in(old: &str, text: &str, picked: Option<(usize, usize)>) -> String {
    // A stale range can even split a surrogate pair. Never replace half a character with U+FFFD.
    fn split(s: &str, mut units: usize) -> Option<(&str, &str)> {
        for (i, c) in s.char_indices() {
            if units == 0 {
                return Some(s.split_at(i));
            }
            units = units.checked_sub(c.len_utf16())?;
        }
        (units == 0).then_some((s, ""))
    }
    let parts = picked.and_then(|(start, length)| {
        let (left, tail) = split(old, start)?;
        Some((left, split(tail, length)?.1))
    });
    let (left, right) = parts.unwrap_or((old, ""));
    format!("{left}{text}{right}")
}

/// How many characters a field took when it took only the beginning of `text`: a page may allow no more. White space
/// does not count, because fields change it. None when all of it arrived, or when the field made something else of it.
pub fn cut_off(old: &str, now: &str, text: &str) -> Option<usize> {
    let bare = |s: &str| s.chars().filter(|c| !c.is_whitespace()).collect::<String>();
    let (old, now, text) = (bare(old), bare(now), bare(text));
    // It was selected and has been replaced, also when the new text begins with the old one twice.
    if now == text {
        return None;
    }
    let came = now.strip_prefix(&old)?;
    (!came.is_empty() && came.len() < text.len() && text.starts_with(came)).then(|| came.chars().count())
}

/// Whether a box shows `value` in its own way: in other capitals, or a number with its unit, as "14 pt" for 14.
pub fn shows(now: &str, value: &str) -> bool {
    let (now, value) = (now.trim().to_lowercase(), value.trim().to_lowercase());
    let number = value.ends_with(|c: char| c.is_ascii_digit()) && value.parse::<f64>().is_ok();
    now == value || number && now.strip_prefix(&value).is_some_and(|unit| !unit.contains(|c: char| c.is_ascii_digit()))
}

/// Which of a menu's titles is meant. The dots may be left out, unless they are all that tells two commands apart:
/// "Empty Trash" and "Empty Trash…".
pub fn titled(titles: &[String], want: &str) -> Option<usize> {
    let plain = |s: &str| s.trim().to_lowercase().replace("...", "…");
    let bare = |s: &str| plain(s).trim_end_matches(['…', '.']).to_string();
    let (as_plain, as_bare) = (plain(want), bare(want));
    titles.iter().position(|t| t == want)
        .or_else(|| titles.iter().position(|t| plain(t) == as_plain))
        .or_else(|| titles.iter().position(|t| bare(t) == as_bare))
}

/// One key event: a character with the key that types it, or Return or Tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stroke {
    pub key: u16,
    pub flags: u64,
    pub text: Option<char>,
}

/// One key event per character of `text`. A character the layout has goes with its key and
/// modifiers, any other with key 0 and the character alone. With `soft_breaks` a new line is
/// Shift+Return.
pub fn strokes(text: &str, soft_breaks: bool, layout: impl Fn(char) -> Option<Chord>) -> Vec<Stroke> {
    const RETURN: u16 = 36;
    const TAB: u16 = 48;
    text.replace("\r\n", "\n")
        .chars()
        .map(|c| match c {
            '\n' => Stroke { key: RETURN, flags: if soft_breaks { SHIFT } else { 0 }, text: None },
            '\t' => Stroke { key: TAB, flags: 0, text: None },
            c => {
                let Chord { flags, key } = layout(c).unwrap_or(Chord { flags: 0, key: 0 });
                Stroke { key, flags, text: Some(c) }
            }
        })
        .collect()
}

/// A keyboard layout as the key that types each character. Where several keys type one
/// character, the one with the fewest modifiers wins, then the first.
pub fn layout_table(keys: impl IntoIterator<Item = (Chord, char)>) -> HashMap<char, Chord> {
    let mut table: HashMap<char, Chord> = HashMap::new();
    for (chord, c) in keys {
        if c.is_control() || table.get(&c).is_some_and(|have| have.flags.count_ones() <= chord.flags.count_ones()) {
            continue;
        }
        table.insert(c, chord);
    }
    table
}

/// The letters that name an option in a closed list: up to its first space, because a space opens the list.
pub fn first_word(option: &str) -> &str {
    option.split_whitespace().next().unwrap_or("")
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
        assert_eq!(parse(&["cmd+Page_Down"]), Ok(Chord { flags: COMMAND, key: 121 }));
        assert_eq!(parse(&["Prior"]), Ok(Chord { flags: 0, key: 116 }));
        assert_eq!(parse(&["asterisk"]), Ok(Chord { flags: SHIFT, key: 28 }));
        assert_eq!(parse(&["?"]), Ok(Chord { flags: SHIFT, key: 44 }));
        assert_eq!(parse(&["-"]), Ok(Chord { flags: 0, key: 27 }));
        assert_eq!(parse(&["Return"]), Ok(Chord { flags: 0, key: 36 }));
        assert!(parse(&["cmd"]).is_err());
        assert!(parse(&["a", "b"]).is_err());
        assert!(parse(&["hyper"]).is_err());
    }

    #[test]
    fn a_plus_is_command_plus_or_a_shifted_key() {
        assert_eq!(parse(&["cmd", "+"]), Ok(Chord { flags: COMMAND, key: 24 }));
        assert_eq!(parse(&["plus", "cmd"]), Ok(Chord { flags: COMMAND, key: 24 }));
        assert_eq!(parse(&["+"]), Ok(Chord { flags: SHIFT, key: 24 }));
        assert_eq!(parse(&["="]), Ok(Chord { flags: 0, key: 24 }));
    }

    #[test]
    fn a_menu_title_is_taken_as_named_before_its_dots_are_ignored() {
        let menu = ["", "Empty Trash…", "Empty Trash", "Find…", "find", "Save As…"].map(String::from);
        let at = |want| titled(&menu, want);
        assert_eq!(at("Empty Trash"), Some(2));
        assert_eq!(at("empty trash"), Some(2));
        assert_eq!(at("Empty Trash…"), Some(1));
        assert_eq!(at("empty trash..."), Some(1));
        assert_eq!(at("Find"), Some(4));
        assert_eq!(at("Save as"), Some(5));
        assert_eq!(at("Print"), None);
    }

    #[test]
    fn tab_never_continues_a_form_in_the_old_field_or_a_new_sheet() {
        let window = Some(7);
        assert!(tab_target("AXTextField", false, window, window));
        assert!(tab_target("AXTextArea", true, window, window));
        assert!(tab_target("AXLayoutArea", true, window, window));
        assert!(!tab_target("AXTextField", true, window, window));
        assert!(!tab_target("AXTextField", false, window, Some(8)));
        assert!(!tab_target("AXTextField", false, None, None));
        assert!(!tab_target("AXButton", false, window, window));
    }

    #[test]
    fn text_replaces_what_is_selected_and_else_goes_to_the_end() {
        assert_eq!(put_in("example.com/old", "new.org", Some((0, 15))), "new.org");
        assert_eq!(put_in("one two three", "2", Some((4, 3))), "one 2 three");
        assert_eq!(put_in("a🙂b", "c", Some((1, 2))), "acb");
        assert_eq!(put_in("old", "new", None), "oldnew");
        // A range that belongs to another text.
        assert_eq!(put_in("old", "new", Some((2, 9))), "oldnew");
        assert_eq!(put_in("old", "new", Some((usize::MAX, 1))), "oldnew");
        assert_eq!(put_in("a🙂b", "c", Some((1, 1))), "a🙂bc");
        assert_eq!(put_in("a🙂b", "c", Some((2, 1))), "a🙂bc");
    }

    #[test]
    fn text_that_a_field_cut_off_is_not_all_typed() {
        assert_eq!(cut_off("", "Hello wo", "Hello world"), Some(7));
        assert_eq!(cut_off("Dear A,\n", "Dear A,\nthan", "thanks"), Some(4));
        // All of it, also with more after it or other white space.
        assert_eq!(cut_off("old", "old new", " new"), None);
        assert_eq!(cut_off("$ ", "$ ls\na b", "ls\n"), None);
        assert_eq!(cut_off("", "a\u{a0}b", "a b"), None);
        // The editor made something else of it, the text went elsewhere than to the end, or nothing came.
        assert_eq!(cut_off("", "so 🙂", "so :)"), None);
        assert_eq!(cut_off("old", "newold", "new"), None);
        assert_eq!(cut_off("old", "old", "new"), None);
        // "1" was selected and became "11".
        assert_eq!(cut_off("1", "11", "11"), None);
    }

    #[test]
    fn a_box_may_write_a_value_its_own_way_but_not_another_value() {
        for (now, value) in [("14 pt", "14"), ("100%", "100"), ("Helvetica", "helvetica"), ("14", " 14 ")] {
            assert!(shows(now, value), "{now:?} for {value:?}");
        }
        for (now, value) in [("140 pt", "14"), ("14.5 pt", "14"), ("Helvetica Neue", "Helvetica"), ("", "14"), ("14 pt", "")] {
            assert!(!shows(now, value), "{now:?} for {value:?}");
        }
    }

    #[test]
    fn only_a_text_field_takes_text_in_chunks() {
        assert_eq!(typing("AXTextField", true), Typing::Chunks);
        assert_eq!(typing("AXTextField", false), Typing::Keys);
        assert_eq!(typing("AXGroup", true), Typing::Keys);
    }

    #[test]
    fn each_character_gets_its_own_key() {
        let us = layout_table([
            (Chord { flags: 0, key: 18 }, '1'),
            (Chord { flags: SHIFT, key: 24 }, '+'),
            (Chord { flags: 0, key: 24 }, '='),
            (Chord { flags: SHIFT, key: 0 }, 'A'),
        ]);
        let keys = strokes("1+A€\r\n\t=", false, |c| us.get(&c).copied());
        let stroke = |key, flags, text| Stroke { key, flags, text };
        assert_eq!(keys, [
            stroke(18, 0, Some('1')),
            stroke(24, SHIFT, Some('+')),
            stroke(0, SHIFT, Some('A')),
            stroke(0, 0, Some('€')),
            stroke(36, 0, None),
            stroke(48, 0, None),
            stroke(24, 0, Some('=')),
        ]);
        assert_eq!(strokes("\n", true, |_| None), [stroke(36, SHIFT, None)]);
    }

    #[test]
    fn a_layout_prefers_the_key_with_fewest_modifiers() {
        let table = layout_table([
            (Chord { flags: OPTION | SHIFT, key: 7 }, 'x'),
            (Chord { flags: 0, key: 7 }, 'x'),
            (Chord { flags: 0, key: 9 }, 'x'),
            (Chord { flags: 0, key: 36 }, '\r'),
        ]);
        assert_eq!(table.get(&'x'), Some(&Chord { flags: 0, key: 7 }));
        assert!(!table.contains_key(&'\r'));
    }
}
