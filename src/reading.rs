//! What was read from an image: single texts, row by row, and where an earlier one stands now.

use serde::{Deserialize, Serialize};
use winhand_proto::geometry::Rect;

/// A text and where it stands.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Seen {
    pub text: String,
    pub rect: Rect,
    /// Perhaps an icon that was taken for a letter or two.
    #[serde(default)]
    pub doubtful: bool,
    /// Stays the same while the text stands where it is.
    #[serde(default, skip)]
    pub id: i32,
    /// Of its own part of the image.
    #[serde(default, skip)]
    pub print: u64,
}

impl Seen {
    pub fn new(text: impl Into<String>, rect: Rect) -> Self {
        Self { text: text.into(), rect, doubtful: false, id: 0, print: 0 }
    }
}

/// Whether a text that the reader was not sure of can be an icon. Of a number or the label of a field, such as "X:", that
/// would be wrong more often than right.
pub fn can_be_an_icon(text: &str) -> bool {
    text.chars().filter(|c| c.is_alphanumeric()).count() <= 2 && !text.contains(|c: char| c.is_ascii_digit() || c == ':')
}

/// Four bytes for each pixel, line by line.
#[derive(Clone, Copy)]
pub struct Pixels<'a> {
    pub width: u32,
    pub height: u32,
    pub rgba: &'a [u8],
}

impl Pixels<'_> {
    pub fn at(&self, x: i32, y: i32) -> [u8; 3] {
        let at = (y as usize * self.width as usize + x as usize) * 4;
        [self.rgba[at], self.rgba[at + 1], self.rgba[at + 2]]
    }

    /// A number for a part of the image, the same as long as nothing in it changes.
    pub fn fingerprint(&self, part: Rect) -> u64 {
        let part = self.inside(part);
        let mut h = part.width as u64;
        for y in part.y..part.y + part.height {
            let line = y as usize * self.width as usize * 4;
            let (pixels, _) = self.rgba[line + part.x as usize * 4..line + (part.x + part.width) as usize * 4].as_chunks::<4>();
            for p in pixels {
                h = (h.rotate_left(5) ^ u64::from(u32::from_ne_bytes(*p))).wrapping_mul(0x517c_c1b7_2722_0a95);
            }
        }
        h
    }

    pub fn inside(&self, r: Rect) -> Rect {
        let (width, height) = (self.width as i32, self.height as i32);
        let (x, y) = (r.x.clamp(0, width), r.y.clamp(0, height));
        Rect::new(x, y, (r.x + r.width).clamp(x, width) - x, (r.y + r.height).clamp(y, height) - y)
    }

    /// The colour of a column of pixels that holds nothing, or a line from top to bottom.
    fn plain(&self, x: i32, top: i32, bottom: i32) -> Option<[u8; 3]> {
        let first = self.at(x, top);
        (top + 1..bottom).all(|y| near(self.at(x, y), first)).then_some(first)
    }
}

fn near(a: [u8; 3], b: [u8; 3]) -> bool {
    a.iter().zip(b).all(|(a, b)| a.abs_diff(b) <= 24)
}

/// Cells of a table come back as one line, and their words as boxes that touch. One text ends where the image has a gap
/// wider than a space, or a line between two cells.
pub fn apart(image: Pixels, words: &[(String, Rect)], text: &str, whole: Rect) -> Vec<Seen> {
    let whole = image.inside(whole);
    let (top, bottom) = (whole.y + whole.height / 8, whole.y + whole.height - whole.height / 8);
    let ends = |x: i32| {
        let (from, to) = ((x - whole.height).max(whole.x), (x + whole.height).min(whole.x + whole.width));
        // The boxes are not exact, so the gap may begin a little beside their border.
        let Some(middle) = (0..=whole.height / 3).flat_map(|d| [x - d, x + d]).find(|x| (from..to).contains(x) && image.plain(*x, top, bottom).is_some()) else {
            return false;
        };
        let paper = image.plain(middle, top, bottom);
        let (mut left, mut right, mut line) = (middle, middle, false);
        let mut same = |x: i32| match image.plain(x, top, bottom) {
            Some(colour) => {
                line |= !near(colour, paper.expect("the middle is plain"));
                true
            }
            None => false,
        };
        while left > from && same(left - 1) {
            left -= 1;
        }
        while right < to - 1 && same(right + 1) {
            right += 1;
        }
        line || (right - left + 1) * 5 >= whole.height * 3
    };
    let mut parts: Vec<Seen> = Vec::new();
    for (word, rect) in words {
        if let Some(last) = parts.last_mut() {
            let border = (last.rect.x + last.rect.width + rect.x) / 2;
            if !ends(border) {
                last.text = format!("{} {word}", last.text);
                last.rect.width = rect.x + rect.width - last.rect.x;
                continue;
            }
        }
        parts.push(Seen::new(word.as_str(), Rect::new(rect.x, whole.y, rect.width, whole.height)));
    }
    if parts.len() < 2 { vec![Seen::new(text.trim(), whole)] } else { parts }
}

/// What the reader of the system gets wrong in amounts and names: a minus before a number that it leaves out, and letters
/// of another alphabet that look the same.
pub fn mend(image: Pixels, seen: &mut Seen) {
    if seen.text.starts_with(|c: char| c.is_ascii_digit() || matches!(c, '$' | '€' | '£' | '₹'))
        && let Some(x) = minus_before(image, seen.rect)
    {
        seen.text.insert(0, '-');
        seen.rect.width += (seen.rect.x - x).max(0);
        seen.rect.x = seen.rect.x.min(x);
    }
    // An icon before a name is often read as a dot or a ring.
    if let Some(name) = seen.text.strip_prefix(['•', '○', '●', '◦', '·']).map(str::trim_start).filter(|n| !n.is_empty()) {
        seen.text = name.to_string();
    }
    const TWINS: [(&str, &str); 2] = [("АВЕКМНОРСТХаеорсухі", "ABEKMHOPCTXaeopcyxi"), ("ΑΒΕΖΗΙΚΜΝΟΡΤΥΧο", "ABEZHIKMNOPTYXo")];
    let words = seen.text.split(' ').map(|word| {
        if !word.chars().any(|c| c.is_ascii_alphabetic()) {
            return word.to_string();
        }
        word.chars().map(|c| TWINS.iter().find_map(|(from, to)| to.chars().nth(from.chars().position(|f| f == c)?)).unwrap_or(c)).collect()
    });
    seen.text = words.collect::<Vec<String>>().join(" ");
}

/// Where a minus begins that stands right before a text, or at the beginning of its box.
fn minus_before(image: Pixels, text: Rect) -> Option<i32> {
    let height = text.height;
    let around = image.inside(Rect::new(text.x - height, text.y, height * 2, height));
    // The box of a text may reach over the border of its field.
    let (top, bottom, end) = (around.y + around.height / 8, around.y + around.height - around.height / 8, around.x + around.width);
    if around.height < 8 || around.width < 4 {
        return None;
    }
    // From the first letter to the left: a gap, the stroke, a gap.
    let is_plain = |x: i32| image.plain(x, top, bottom).is_some();
    let strokes: Vec<(i32, i32)> = {
        let mut found = Vec::new();
        let mut x = around.x;
        while x < end {
            let from = x;
            while x < end && !is_plain(x) {
                x += 1;
            }
            if x > from {
                found.push((from, x));
            }
            x += 1;
        }
        found
    };
    strokes.into_iter().find_map(|(from, to)| {
        // Something is left of it that belongs to another text, or it is no stroke of a minus.
        if from == around.x || to >= end || to > text.x + height * 2 / 3 || !(height / 6..=height * 3 / 4).contains(&(to - from)) {
            return None;
        }
        let paper = image.at(from - 1, top);
        let inked = |y: i32| (from..to).filter(|x| !near(image.at(*x, y), paper)).count() as i32;
        let rows: Vec<i32> = (top..bottom).filter(|y| inked(*y) > 0).collect();
        let (first, last) = (*rows.first()?, *rows.last()?);
        let middle = (first + last) / 2 - around.y;
        // Thin, whole from end to end, and halfway up: no dot, no underscore, no letter.
        let thin = (last - first) < (height / 5).max(3);
        let whole = rows.iter().any(|y| inked(*y) * 4 >= (to - from) * 3);
        (thin && whole && (height * 3 / 10..=height * 7 / 10).contains(&middle)).then_some(from)
    })
}

/// Texts from top to bottom, and those that stand side by side from left to right.
pub fn in_rows(mut texts: Vec<Seen>) -> Vec<Seen> {
    texts.sort_by_key(|t| (t.rect.center().y, t.rect.x));
    let mut start = 0;
    for i in 1..=texts.len() {
        if i == texts.len() || !same_row(texts[start].rect, texts[i].rect) {
            texts[start..i].sort_by_key(|t| t.rect.x);
            start = i;
        }
    }
    texts
}

fn same_row(a: Rect, b: Rect) -> bool {
    (a.center().y - b.center().y).abs() * 2 <= a.height.min(b.height)
}

/// Whether two readings found their text at one place and of one length.
pub fn at_same_place(a: Rect, b: Rect) -> bool {
    (a.center().y - b.center().y).abs() <= 4 && (a.x - b.x).abs() <= 6 && (a.width - b.width).abs() <= 8
}

/// Where a text of an earlier reading stands now: at its old place, or at another if there is no doubt that it moved there.
/// `before`: all texts of that reading.
pub fn find_again<'a>(texts: &'a [Seen], before: &[Seen], text: &str, rect: Rect) -> Option<&'a Seen> {
    let old = rect.center();
    let near = |t: &Seen| (t.rect.center().y - old.y).abs() <= 4 && (t.rect.x - rect.x).abs() <= 6;
    if let Some(there) = texts.iter().find(|t| near(t)) {
        // A word such as "Delete" can be in every row of a list. When a row above goes, the next one stands in its place, and
        // only its neighbours tell. The same letters are not read the same way every time.
        let many = before.iter().filter(|t| t.text == text).count() > 1;
        let same_row = !many || beside(before, text, rect) == beside(texts, text, there.rect);
        return (alike(&there.text, text) && same_row).then_some(there);
    }
    // Of two that were there, the one that is left may be the other one. And after a list was scrolled, a date or an amount
    // that was in one row shows in another one, which its neighbours tell.
    only(before, text)?;
    let moved = only(texts, text)?;
    (beside(before, text, rect) == beside(texts, text, moved.rect)).then_some(moved)
}

fn only<'a>(texts: &'a [Seen], text: &str) -> Option<&'a Seen> {
    let mut same = texts.iter().filter(|t| t.text == text);
    same.next().filter(|_| same.next().is_none())
}

/// What stands in one row with a text.
fn beside<'a>(texts: &'a [Seen], text: &str, rect: Rect) -> Vec<&'a str> {
    let mut row: Vec<_> = texts.iter().filter(|t| t.text != text && same_row(t.rect, rect)).map(|t| t.text.as_str()).collect();
    row.sort_unstable();
    row
}

/// Whether two readings can be of the same text: they differ only in letters that look the same. One letter more is another
/// text, for "Connect" can become "Disconnect" where it stands, and one row of a list "Item B" where "Item A" was.
fn alike(a: &str, b: &str) -> bool {
    let shape = |s: &str| {
        let lower = s.to_lowercase().replace('…', "...");
        lower.chars().filter(|c| !c.is_whitespace()).map(|c| match c {
            'i' | 'j' | '|' => 'l',
            'h' => 'n',
            c => c,
        }).collect::<String>()
    };
    a == b || shape(a) == shape(b)
}

/// Whether a text is the window's title or a part of it, which is listed already. The same word further down is something
/// of its own, such as the account "Cash" in a window of an app with that word in its name.
pub fn is_of_title(seen: &Seen, title: &str) -> bool {
    const TITLE_BAR: i32 = 30;
    let bare = |s: &str| s.chars().filter(|c| c.is_alphanumeric()).collect::<String>();
    let text = bare(&seen.text);
    seen.rect.center().y < TITLE_BAR && text.chars().count() > 2 && bare(title).contains(&text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seen(text: &str, x: i32, y: i32, width: i32) -> Seen {
        Seen::new(text, Rect::new(x, y, width, 12))
    }

    #[test]
    fn a_word_that_is_in_every_row_is_not_pressed_in_the_row_that_moved_up() {
        let row = |name: &str, y: i32| [seen(name, 10, y, 60), seen("Delete", 300, y, 40)];
        let before = [row("Harbor", 20), row("Lantern", 50), row("Quarry", 80)].concat();
        let place = Rect::new(300, 50, 40, 12);
        assert!(find_again(&before, &before, "Delete", place).is_some());
        let after = [row("Lantern", 20), row("Quarry", 50)].concat();
        assert!(find_again(&after, &before, "Delete", place).is_none());
        // A text that is there once does not depend on its neighbours, such as a clock.
        let clock = |time: &str| [seen("Save", 10, 20, 40), seen(time, 300, 20, 40)];
        assert!(find_again(&clock("18:49"), &clock("18:48"), "Save", Rect::new(10, 20, 40, 12)).is_some());
    }

    #[test]
    fn a_letter_can_be_an_icon_and_a_number_or_a_label_cannot() {
        assert!(["ö", "ЛU", "a", "• V"].iter().all(|t| can_be_an_icon(t)));
        assert!(!["X:", "3", "60", "Disk", "O0"].iter().any(|t| can_be_an_icon(t)));
    }

    #[test]
    fn a_table_reads_row_by_row() {
        let read = in_rows(vec![seen("12.50", 300, 21, 30), seen("Paper mill", 80, 19, 60), seen("Date", 10, 0, 30), seen("04/01/26", 10, 20, 50), seen("Num", 80, 1, 30)]);
        assert_eq!(read.iter().map(|t| t.text.as_str()).collect::<Vec<_>>(), ["Date", "Num", "04/01/26", "Paper mill", "12.50"]);
    }

    /// Black bars of letters on white: `ink` are the columns that hold any, `line` one that is grey from top to bottom.
    fn drawn(width: u32, ink: &[std::ops::Range<u32>], line: Option<u32>) -> Vec<u8> {
        (0..20).flat_map(|y| (0..width).map(move |x| (x, y))).flat_map(|(x, y)| {
            let c = if line == Some(x) { 180 } else if ink.iter().any(|r| r.contains(&x)) && y % 3 == 0 { 0 } else { 255 };
            [c, c, c, 255]
        }).collect()
    }

    #[test]
    fn cells_that_come_as_one_line_are_taken_apart() {
        let words = [("INV-514".to_string(), Rect::new(0, 0, 60, 20)), ("Orchard".into(), Rect::new(62, 0, 50, 20)), ("&".into(), Rect::new(113, 0, 12, 20))];
        let cut = |ink: &[std::ops::Range<u32>], line| {
            let rgba = drawn(130, ink, line);
            apart(Pixels { width: 130, height: 20, rgba: &rgba }, &words, "INV-514 Orchard &", Rect::new(0, 0, 130, 20)).into_iter().map(|t| t.text).collect::<Vec<_>>()
        };
        // A wide gap after the number, a space after the name.
        assert_eq!(cut(&[0..52, 68..110, 116..125], None), ["INV-514", "Orchard &"]);
        // Only spaces.
        assert_eq!(cut(&[0..58, 64..110, 116..125], None), ["INV-514 Orchard &"]);
        // The line of a grid in a gap no wider than a space.
        assert_eq!(cut(&[0..58, 64..110, 116..125], Some(61)), ["INV-514", "Orchard &"]);
    }

    #[test]
    fn a_text_is_pressed_only_where_it_still_stands() {
        let now = [seen("INV-512", 10, 20, 50), seen("INV-518", 10, 40, 50), seen("Finish", 200, 0, 40)];
        let find = |before: &[Seen], text, rect| find_again(&now, before, text, rect);
        // Another row has come to that place.
        assert_eq!(find(&[], "INV-514", Rect::new(10, 20, 50, 12)), None);
        // It moved, and there is only one.
        assert_eq!(find(&[seen("INV-518", 10, 90, 50)], "INV-518", Rect::new(10, 90, 50, 12)), Some(&now[1]));
        // There were two, so this may be the other one.
        assert_eq!(find(&[seen("INV-518", 10, 90, 50), seen("INV-518", 10, 40, 50)], "INV-518", Rect::new(10, 90, 50, 12)), None);
        // Read a little differently.
        assert_eq!(find(&[], "Finisn", Rect::new(201, 1, 40, 12)), Some(&now[2]));
        // Two of them, and neither at the old place.
        let edit = seen("Edit", 40, 0, 20);
        assert_eq!(find_again(&[seen("Edit", 0, 0, 20), seen("Edit", 90, 0, 20)], std::slice::from_ref(&edit), "Edit", edit.rect), None);
    }

    #[test]
    fn a_date_of_one_row_is_not_that_of_the_row_that_was_scrolled_there() {
        let row = |number: &str, y| [seen("04/01/26", 10, y, 50), seen(number, 80, y, 50)];
        let before = row("INV-514", 90);
        let find = |now: &[Seen]| find_again(now, &before, "04/01/26", before[0].rect).is_some();
        assert!(find(&row("INV-514", 40)));
        assert!(!find(&row("INV-630", 40)));
    }

    #[test]
    fn a_button_that_changed_in_its_place_is_another_one() {
        for (was, is) in [("Connect", "Disconnect"), ("Lock", "Unlock"), ("Show details", "Hide details"), ("Edit", "Exit"), ("Item A", "Item B"), ("5.00", "-5.00")] {
            assert_eq!(find_again(&[seen(is, 10, 20, 60)], &[], was, Rect::new(10, 20, 60, 12)), None, "{was} {is}");
        }
        assert!(find_again(&[seen("Save as...", 10, 20, 60)], &[], "Save As…", Rect::new(10, 20, 60, 12)).is_some());
    }

    #[test]
    fn only_what_stands_in_the_title_bar_is_of_the_title() {
        let title = "Household - Accounts - CashBook";
        assert!(is_of_title(&seen("Accounts - CashBook", 100, 8, 200), title));
        assert!(!is_of_title(&seen("Cash", 20, 120, 40), title));
        assert!(!is_of_title(&seen("File", 20, 8, 40), title));
    }

    #[test]
    fn a_minus_that_was_not_read_is_put_back() {
        // White, 20 high. A digit is a block as high as the line, and the minus a stroke before it.
        let with = |stroke: Option<(std::ops::Range<u32>, std::ops::Range<u32>)>| {
            let rgba: Vec<u8> = (0..20).flat_map(|y| (0..80).map(move |x| (x, y))).flat_map(|(x, y)| {
                // Its box reaches over the lower border of the field.
                let ink = y == 19 || (40..50).contains(&x) && (3..17).contains(&y) || stroke.as_ref().is_some_and(|(xs, ys)| xs.contains(&x) && ys.contains(&y));
                let c = if ink { 0 } else { 255 };
                [c, c, c, 255]
            }).collect();
            let mut seen = Seen::new("2,140.75", Rect::new(39, 0, 30, 20));
            mend(Pixels { width: 80, height: 20, rgba: &rgba }, &mut seen);
            (seen.text, seen.rect.x)
        };
        assert_eq!(with(None), ("2,140.75".into(), 39));
        assert_eq!(with(Some((30..37, 9..11))), ("-2,140.75".into(), 30));
        // The line under a field, a dot, and a letter of another text.
        assert_eq!(with(Some((30..37, 17..19))).0, "2,140.75");
        assert_eq!(with(Some((34..36, 9..11))).0, "2,140.75");
        assert_eq!(with(Some((30..37, 4..16))).0, "2,140.75");
    }

    #[test]
    fn letters_of_another_alphabet_become_the_ones_they_look_like() {
        let read = |text: &str| {
            let mut seen = Seen::new(text, Rect::new(0, 0, 10, 10));
            mend(Pixels { width: 0, height: 0, rgba: &[] }, &mut seen);
            seen.text
        };
        assert_eq!(read("Liabilities:\u{410}ccounts Pr"), "Liabilities:Accounts Pr");
        assert_eq!(read("\u{2022} Enemy1"), "Enemy1");
        // A Russian word stays one.
        assert_eq!(read("Счёт A"), "Счёт A");
    }

    #[test]
    fn a_part_of_an_image_is_known_by_its_pixels() {
        let (a, b) = (drawn(40, &[0..4], None), drawn(40, &[0..4, 30..34], None));
        let print = |rgba: &[u8], x| Pixels { width: 40, height: 20, rgba }.fingerprint(Rect::new(x, 2, 12, 30));
        assert_eq!(print(&a, 0), print(&b, 0));
        assert_ne!(print(&a, 25), print(&b, 25));
    }
}
