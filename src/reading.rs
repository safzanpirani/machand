//! What was read from an image: single texts, row by row, and where an earlier one stands now.

use serde::{Deserialize, Serialize};
use winhand_proto::geometry::Rect;

/// A text and where it stands.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Seen {
    pub text: String,
    pub rect: Rect,
    /// Stays the same while the text stands where it is.
    #[serde(default, skip)]
    pub id: i32,
    /// Of its own part of the image.
    #[serde(default, skip)]
    pub print: u64,
}

impl Seen {
    pub fn new(text: impl Into<String>, rect: Rect) -> Self {
        Self { text: text.into(), rect, id: 0, print: 0 }
    }
}

/// Four bytes for each pixel, line by line.
#[derive(Clone, Copy)]
pub struct Pixels<'a> {
    pub width: u32,
    pub height: u32,
    pub rgba: &'a [u8],
}

impl Pixels<'_> {
    fn at(&self, x: i32, y: i32) -> [u8; 3] {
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

    fn inside(&self, r: Rect) -> Rect {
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

/// Where a text of an earlier reading stands now: at its old place, or alone at another.
pub fn find_again<'a>(texts: &'a [Seen], text: &str, rect: Rect) -> Option<&'a Seen> {
    let old = rect.center();
    let near = |t: &Seen| (t.rect.center().y - old.y).abs() <= 4 && (t.rect.x - rect.x).abs() <= 6;
    if let Some(there) = texts.iter().find(|t| near(t)) {
        // The same letters are not read the same way every time.
        return alike(&there.text, text).then_some(there);
    }
    let mut same = texts.iter().filter(|t| t.text == text);
    match (same.next(), same.next()) {
        (Some(only), None) => Some(only),
        _ => None,
    }
}

/// Whether two readings can be of the same text: most characters agree. Digits decide, for amounts and dates of two rows
/// differ in one of them.
fn alike(a: &str, b: &str) -> bool {
    let digits = |s: &str| s.chars().filter(char::is_ascii_digit).collect::<String>();
    let (a_chars, b_chars): (Vec<_>, Vec<_>) = (a.to_lowercase().chars().collect(), b.to_lowercase().chars().collect());
    let long = a_chars.len().max(b_chars.len());
    let same = a_chars.iter().zip(&b_chars).filter(|(x, y)| x == y).count()
        .max(a_chars.iter().rev().zip(b_chars.iter().rev()).filter(|(x, y)| x == y).count());
    a == b || digits(a) == digits(b) && long > 2 && same * 3 >= long * 2
}

/// Whether a text is part of the window's title, which is listed already.
pub fn is_of_title(text: &str, title: &str) -> bool {
    let bare = |s: &str| s.chars().filter(|c| c.is_alphanumeric()).collect::<String>();
    let text = bare(text);
    text.chars().count() > 2 && bare(title).contains(&text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seen(text: &str, x: i32, y: i32, width: i32) -> Seen {
        Seen::new(text, Rect::new(x, y, width, 12))
    }

    #[test]
    fn a_table_reads_row_by_row() {
        let read = in_rows(vec![seen("73.10", 300, 21, 30), seen("Old Canal", 80, 19, 60), seen("Date", 10, 0, 30), seen("09/11/26", 10, 20, 50), seen("Num", 80, 1, 30)]);
        assert_eq!(read.iter().map(|t| t.text.as_str()).collect::<Vec<_>>(), ["Date", "Num", "09/11/26", "Old Canal", "73.10"]);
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
        let words = [("GNC-514".to_string(), Rect::new(0, 0, 60, 20)), ("Orchard".into(), Rect::new(62, 0, 50, 20)), ("&".into(), Rect::new(113, 0, 12, 20))];
        let cut = |ink: &[std::ops::Range<u32>], line| {
            let rgba = drawn(130, ink, line);
            apart(Pixels { width: 130, height: 20, rgba: &rgba }, &words, "GNC-514 Orchard &", Rect::new(0, 0, 130, 20)).into_iter().map(|t| t.text).collect::<Vec<_>>()
        };
        // A wide gap after the number, a space after the name.
        assert_eq!(cut(&[0..52, 68..110, 116..125], None), ["GNC-514", "Orchard &"]);
        // Only spaces.
        assert_eq!(cut(&[0..58, 64..110, 116..125], None), ["GNC-514 Orchard &"]);
        // The line of a grid in a gap no wider than a space.
        assert_eq!(cut(&[0..58, 64..110, 116..125], Some(61)), ["GNC-514", "Orchard &"]);
    }

    #[test]
    fn a_text_is_pressed_only_where_it_still_stands() {
        let now = [seen("GNC-512", 10, 20, 50), seen("GNC-518", 10, 40, 50), seen("Finish", 200, 0, 40)];
        // Another row has come to that place.
        assert_eq!(find_again(&now, "GNC-514", Rect::new(10, 20, 50, 12)), None);
        // It moved, and there is only one.
        assert_eq!(find_again(&now, "GNC-518", Rect::new(10, 90, 50, 12)), Some(&now[1]));
        // Read a little differently.
        assert_eq!(find_again(&now, "Finisn", Rect::new(201, 1, 40, 12)), Some(&now[2]));
        // Two of them, and neither at the old place.
        assert_eq!(find_again(&[seen("Edit", 0, 0, 20), seen("Edit", 90, 0, 20)], "Edit", Rect::new(40, 0, 20, 12)), None);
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
            let mut seen = Seen::new("3,088.25", Rect::new(39, 0, 30, 20));
            mend(Pixels { width: 80, height: 20, rgba: &rgba }, &mut seen);
            (seen.text, seen.rect.x)
        };
        assert_eq!(with(None), ("3,088.25".into(), 39));
        assert_eq!(with(Some((30..37, 9..11))), ("-3,088.25".into(), 30));
        // The line under a field, a dot, and a letter of another text.
        assert_eq!(with(Some((30..37, 17..19))).0, "3,088.25");
        assert_eq!(with(Some((34..36, 9..11))).0, "3,088.25");
        assert_eq!(with(Some((30..37, 4..16))).0, "3,088.25");
    }

    #[test]
    fn letters_of_another_alphabet_become_the_ones_they_look_like() {
        let read = |text: &str| {
            let mut seen = Seen::new(text, Rect::new(0, 0, 10, 10));
            mend(Pixels { width: 0, height: 0, rgba: &[] }, &mut seen);
            seen.text
        };
        assert_eq!(read("Liabilities:\u{410}ccounts Pr"), "Liabilities:Accounts Pr");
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
