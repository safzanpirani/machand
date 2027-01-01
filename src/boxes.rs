//! Where the boxes of controls are in an image: what the model is given, what its answer means, and how a box without any
//! text is called. The model is Aether v6 nano, trained further on windows of desktop
//! apps. It finds controls but does not say what they are.

use crate::reading::{Pixels, Seen, in_rows};
use serde::{Deserialize, Serialize};
use winhand_proto::geometry::Rect;

/// The model takes a square image.
pub const SIDE: usize = 640;
/// How sure it has to be. Lower finds a few controls more and many boxes around nothing.
const SURE: f32 = 0.3;
/// The side of a part of a window that is looked at by itself, in points. Small icons of a large window vanish when the
/// whole of it is scaled down.
const PART: f64 = 480.0;
const OVERLAP: f64 = 80.0;
const MOST_PARTS: usize = 24;
/// The longest side of an icon, in points.
const ICON: i32 = 64;
/// Things further apart do not belong to one group, in points.
const GAP: i32 = 150;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Found {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
    pub score: f32,
}

impl Found {
    fn area(&self) -> f32 {
        (self.right - self.left).max(0.0) * (self.bottom - self.top).max(0.0)
    }

    fn shared(&self, other: &Self) -> f32 {
        let width = self.right.min(other.right) - self.left.max(other.left);
        let height = self.bottom.min(other.bottom) - self.top.max(other.top);
        width.max(0.0) * height.max(0.0)
    }
}

/// The whole image, and its parts if it is a large one. `scale`: pixels per point.
pub fn parts(width: u32, height: u32, scale: f64) -> Vec<Rect> {
    let (width, height) = (width as i32, height as i32);
    let whole = Rect::new(0, 0, width, height);
    let mut side = PART * scale;
    loop {
        let starts = |length: i32| -> Vec<i32> {
            let rest = f64::from(length) - side;
            if rest <= 0.0 {
                return vec![0];
            }
            let steps = (rest / (side - OVERLAP * scale)).ceil();
            (0..=steps as i32).map(|i| (rest * f64::from(i) / steps) as i32).collect()
        };
        let (columns, rows) = (starts(width), starts(height));
        let count = columns.len() * rows.len();
        if count == 1 {
            return vec![whole];
        }
        if count <= MOST_PARTS {
            let size = side as i32;
            let part = |x: i32, y: i32| Rect::new(x, y, size.min(width - x), size.min(height - y));
            return std::iter::once(whole).chain(rows.iter().flat_map(|y| columns.iter().map(|x| part(*x, *y)))).collect();
        }
        side *= 1.25;
    }
}

/// How a part of the image lies in the square that the model sees.
struct Fit {
    scale: f32,
    left: usize,
    top: usize,
    width: usize,
    height: usize,
}

fn fit(part: Rect) -> Fit {
    let scale = SIDE as f32 / part.width.max(part.height).max(1) as f32;
    let side = |length: i32| ((length as f32 * scale).round() as usize).clamp(1, SIDE);
    let (width, height) = (side(part.width), side(part.height));
    Fit { scale, left: (SIDE - width) / 2, top: (SIDE - height) / 2, width, height }
}

/// What the model is given for a part of the image: red, green and blue one after the other, from 0 to 1.
pub fn given(image: Pixels, part: Rect) -> Vec<f32> {
    let fit = fit(part);
    let light = brightened(image, part);
    let (across, down) = (weights(part.width as usize, fit.width), weights(part.height as usize, fit.height));
    let mut out = vec![114.0 / 255.0; 3 * SIDE * SIDE];
    let mut narrow = vec![0f32; part.height as usize * fit.width];
    for channel in 0..3 {
        for y in 0..part.height as usize {
            let line = ((part.y as usize + y) * image.width as usize + part.x as usize) * 4 + channel;
            for (x, (first, shares)) in across.iter().enumerate() {
                let sum = shares.iter().enumerate().map(|(i, share)| light[usize::from(image.rgba[line + (first + i) * 4])] * share).sum();
                narrow[y * fit.width + x] = sum;
            }
        }
        for (y, (first, shares)) in down.iter().enumerate() {
            let to = (channel * SIDE + fit.top + y) * SIDE + fit.left;
            let row = &mut out[to..to + fit.width];
            row.fill(0.0);
            for (i, share) in shares.iter().enumerate() {
                let from = (first + i) * fit.width;
                row.iter_mut().zip(&narrow[from..from + fit.width]).for_each(|(sum, v)| *sum += v * share);
            }
        }
    }
    out
}

/// The model was trained on dark windows that were made brighter like this.
fn brightened(image: Pixels, part: Rect) -> [f32; 256] {
    let (mut sum, mut count) = (0f64, 0f64);
    for y in (part.y..part.y + part.height).step_by(8) {
        for x in (part.x..part.x + part.width).step_by(8) {
            let [r, g, b] = image.at(x, y).map(f64::from);
            sum += 0.299 * r + 0.587 * g + 0.114 * b;
            count += 1.0;
        }
    }
    let gamma = (0.6 + 0.4 * (sum / count.max(1.0) - 70.0) / 30.0).clamp(0.6, 1.0);
    std::array::from_fn(|v| ((v as f64 / 255.0).powf(gamma) * 255.0).round() as f32 / 255.0)
}

/// For each of `to` pixels, the first of `from` pixels that it is made of and the share of each.
fn weights(from: usize, to: usize) -> Vec<(usize, Vec<f32>)> {
    let step = from as f64 / to as f64;
    let reach = step.max(1.0);
    (0..to)
        .map(|i| {
            let middle = (i as f64 + 0.5) * step;
            let first = ((middle - reach + 0.5) as usize).min(from - 1);
            let last = ((middle + reach + 0.5) as usize).clamp(first + 1, from);
            let share = |at: usize| (1.0 - ((at as f64 + 0.5 - middle) / reach).abs()).max(0.0);
            let sum: f64 = (first..last).map(share).sum();
            (first, (first..last).map(|at| (share(at) / sum) as f32).collect())
        })
        .collect()
}

/// The boxes the model saw in a part, in pixels of the whole image. `boxes`: middle, width and height as shares of the square.
pub fn seen_in(part: Rect, image: (u32, u32), logits: &[f32], boxes: &[f32]) -> Vec<Found> {
    let fit = fit(part);
    let at = |share: f32, pad: usize| (share * SIDE as f32 - pad as f32) / fit.scale;
    let (width, height) = (part.width as f32, part.height as f32);
    let (x, y) = (part.x as f32, part.y as f32);
    let cut = |low: f32, high: f32, start: i32, length: i32, all: u32| low < 4.0 && start > 0 || high > length as f32 - 4.0 && start + length < all as i32;
    logits
        .iter()
        .zip(boxes.chunks_exact(4))
        .filter_map(|(logit, b)| {
            let score = 1.0 / (1.0 + (-logit).exp());
            let (left, right) = (at(b[0] - b[2] / 2.0, fit.left).max(0.0), at(b[0] + b[2] / 2.0, fit.left).min(width));
            let (top, bottom) = (at(b[1] - b[3] / 2.0, fit.top).max(0.0), at(b[1] + b[3] / 2.0, fit.top).min(height));
            // What the edge of a part cuts through is whole in the next one.
            let whole = !cut(left, right, part.x, part.width, image.0) && !cut(top, bottom, part.y, part.height, image.1);
            (score >= SURE && whole && right > left && bottom > top)
                .then_some(Found { left: left + x, top: top + y, right: right + x, bottom: bottom + y, score })
        })
        .collect()
}

/// Of boxes that are nearly the same, the one that is surest.
pub fn once(mut found: Vec<Found>) -> Vec<Found> {
    found.sort_by(|a, b| b.score.total_cmp(&a.score));
    let mut kept: Vec<Found> = Vec::new();
    for f in found {
        if !kept.iter().any(|k| k.shared(&f) * 2.0 > k.area() + f.area() - k.shared(&f)) {
            kept.push(f);
        }
    }
    kept
}

/// Something that can be pressed and has no text of its own.
#[derive(Debug, Clone, PartialEq)]
pub struct Icon {
    /// By what stands beside it, such as `icon 2 after "Filter"`.
    pub name: String,
    pub rect: Rect,
    /// Stays the same while the icon stands where it is and looks like it did.
    pub id: i32,
    pub look: Look,
}

/// The boxes that hold no text and are no larger than an icon or an empty field. `found` and `texts` in points. Of `texts`
/// those go that were an icon.
pub fn without_text(found: &[Found], texts: &mut Vec<Seen>) -> Vec<Rect> {
    let mut kept: Vec<Rect> = Vec::new();
    let mut fields: Vec<Rect> = Vec::new();
    // The surest come first.
    for f in found {
        let rect = Rect::new(f.left.round() as i32, f.top.round() as i32, (f.right - f.left).round() as i32, (f.bottom - f.top).round() as i32);
        let small = rect.width.max(rect.height) <= ICON;
        let is_field = !small && (14..=40).contains(&rect.height) && rect.width <= 600;
        if rect.width.min(rect.height) < 6 || !small && !is_field || texts.iter().any(|t| !(t.doubtful && small) && touches(rect, t.rect)) {
            continue;
        }
        let all = if small { &mut kept } else { &mut fields };
        if !all.iter().any(|k| holds(*k, rect.center()) || holds(rect, k.center())) {
            all.push(rect);
        }
    }
    // A field may have an arrow or a cross in it. What holds more is a bar.
    fields.retain(|f| kept.iter().filter(|k| holds(*f, k.center())).count() < 2);
    texts.retain(|t| !t.doubtful || !kept.iter().any(|k| touches(*k, t.rect) || holds(t.rect, k.center())));
    kept.extend(fields);
    kept
}

/// Whether a text is in a box, or most of the box is under the text. Boxes of texts are a little larger than the letters.
fn touches(rect: Rect, text: Rect) -> bool {
    let width = (rect.x + rect.width).min(text.x + text.width) - rect.x.max(text.x);
    let height = (rect.y + rect.height).min(text.y + text.height) - rect.y.max(text.y);
    width > 0 && height > 0 && (holds(rect, text.center()) || width * height * 4 > rect.width * rect.height)
}

fn holds(rect: Rect, at: winhand_proto::geometry::Point) -> bool {
    (rect.x..rect.x + rect.width).contains(&at.x) && (rect.y..rect.y + rect.height).contains(&at.y)
}

/// A name for each of these places. The listing is all an agent without a picture has to tell them apart.
pub fn names(places: &[Rect], texts: &[Seen]) -> Vec<String> {
    places.iter().map(|place| name(*place, places, texts)).collect()
}

/// Whether something stands in one row with a place.
fn beside(place: Rect, r: Rect) -> bool {
    (r.center().y - place.center().y).abs() * 2 <= r.height.max(place.height).min(ICON)
}

/// Whether the row of a place still holds the same texts, however far away they are. When the rows of a list moved up by
/// one, each of them has the same icon where the one before had it, and only the texts tell that it is another row.
pub fn row_stayed(place: Rect, before: &[Seen], now: &[Seen]) -> bool {
    let all_in = |some: &[Seen], others: &[Seen]| {
        some.iter().filter(|t| !t.doubtful && beside(place, t.rect)).all(|t| others.iter().any(|o| o.id == t.id))
    };
    all_in(before, now) && all_in(now, before)
}

/// From where to where the row of a place reaches, from top to bottom. A text beside a small icon is higher than the icon,
/// and "E" and "F" differ only at the bottom.
pub fn row_of(place: Rect, texts: &[Seen]) -> (i32, i32) {
    texts.iter().map(|t| t.rect).filter(|r| beside(place, *r))
        .fold((place.y, place.y + place.height), |(top, bottom), r| (top.min(r.y), bottom.max(r.y + r.height)))
}

fn name(place: Rect, places: &[Rect], texts: &[Seen]) -> String {
    let what = if place.width.max(place.height) <= ICON { "icon" } else { "empty box" };
    let row: Vec<(Rect, Option<&str>)> = places.iter().map(|p| (*p, None))
        .chain(texts.iter().filter(|t| !t.doubtful).map(|t| (t.rect, Some(t.text.as_str()))))
        .filter(|(r, _)| *r != place && beside(place, *r))
        .collect();
    // From here to one side: how many icons come before the first text, which one it is, and how far it is.
    let walk = |right: bool| {
        let (mut at, mut icons, mut far) = (place, 0, 0);
        loop {
            let gap = |r: Rect| if right { r.x - (at.x + at.width) } else { at.x - (r.x + r.width) };
            let beyond = |r: Rect| if right { r.center().x > at.center().x } else { r.center().x < at.center().x };
            let next = row.iter().filter(|(r, _)| *r != at && beyond(*r) && gap(*r) <= GAP).min_by_key(|(r, _)| gap(*r));
            let Some((rect, text)) = next else { return (icons, None, far) };
            far += gap(*rect).max(0);
            if text.is_some() {
                return (icons, *text, far);
            }
            icons += 1;
            at = *rect;
        }
    };
    let ((before, left, left_far), (after, right, right_far)) = (walk(false), walk(true));
    let short = |t: &str| if t.chars().count() > 30 { format!("{}…", t.chars().take(30).collect::<String>()) } else { t.to_string() };
    let counted = |n: usize| if n == 0 { what.to_string() } else { format!("{what} {}", n + 1) };
    match (left, right) {
        (Some(_), Some(text)) if (after, right_far) < (before, left_far) => format!("{} before \"{}\"", counted(after), short(text)),
        (Some(text), _) => format!("{} after \"{}\"", counted(before), short(text)),
        (None, Some(text)) => format!("{} before \"{}\"", counted(after), short(text)),
        (None, None) if before + after > 0 => format!("{what} {} of {} in a row", before + 1, before + after + 1),
        (None, None) => what.to_string(),
    }
}

/// How a part of the image looks, without its brightness and contrast: a window in the background is greyed out.
#[derive(Debug, Clone, PartialEq)]
pub struct Look(Vec<f32>);

const GRID: i32 = 12;

impl Look {
    /// `part` in pixels.
    pub fn of(image: Pixels, part: Rect) -> Self {
        let Rect { x, y, width, height } = image.inside(part);
        if width < 1 || height < 1 {
            return Self(Vec::new());
        }
        let mut cells = Vec::with_capacity((GRID * GRID) as usize);
        for row in 0..GRID {
            for column in 0..GRID {
                let (from_x, from_y) = (x + column * width / GRID, y + row * height / GRID);
                let to = (x + (column + 1) * width / GRID, y + (row + 1) * height / GRID);
                let (mut sum, mut count) = (0, 0);
                for y in from_y..to.1.max(from_y + 1) {
                    for x in from_x..to.0.max(from_x + 1) {
                        sum += image.at(x, y).iter().map(|v| i32::from(*v)).sum::<i32>();
                        count += 3;
                    }
                }
                cells.push(sum as f32 / count as f32);
            }
        }
        let middle = cells.iter().sum::<f32>() / cells.len() as f32;
        let spread = (cells.iter().map(|c| (c - middle).powi(2)).sum::<f32>() / cells.len() as f32).sqrt();
        // There is nothing in a plain place.
        if spread < 1.5 {
            return Self(Vec::new());
        }
        Self(cells.iter().map(|c| (c - middle) / spread).collect())
    }

    pub fn is_plain(&self) -> bool {
        self.0.is_empty()
    }

    /// No cell may differ much. On average two filled buttons are nearly the same, whatever is drawn on them.
    pub fn is_like(&self, other: &Self) -> bool {
        self.0.len() == other.0.len() && self.0.iter().zip(&other.0).all(|(a, b)| (a - b).abs() <= 0.5)
    }
}

/// Texts and icons as they stand in the window, row by row.
pub fn among(texts: Vec<Seen>, icons: &[Icon]) -> Vec<Seen> {
    in_rows(texts.into_iter().chain(icons.iter().map(|i| Seen { id: i.id, ..Seen::new(i.name.as_str(), i.rect) })).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(text: &str, x: i32, y: i32, width: i32) -> Seen {
        Seen::new(text, Rect::new(x, y, width, 12))
    }

    fn found(x: f32, y: f32, width: f32, height: f32, score: f32) -> Found {
        Found { left: x, top: y, right: x + width, bottom: y + height, score }
    }

    #[test]
    fn a_large_window_is_looked_at_in_parts_that_cover_it_and_overlap() {
        assert_eq!(parts(900, 700, 2.0).len(), 1);
        for (width, height, scale) in [(2048, 1644, 2.0), (1920, 1080, 1.0), (7680, 4320, 2.0), (4000, 200, 1.0)] {
            let all = parts(width, height, scale);
            assert!(all.len() > 2 && all.len() <= MOST_PARTS + 1, "{}", all.len());
            assert!(all.iter().all(|p| p.x >= 0 && p.y >= 0 && p.x + p.width <= width as i32 && p.y + p.height <= height as i32));
            for x in (0..width as i32).step_by(37) {
                for y in (0..height as i32).step_by(37) {
                    assert!(all[1..].iter().any(|p| holds(*p, winhand_proto::geometry::Point { x, y })), "{x},{y} of {width}x{height}");
                }
            }
        }
    }

    #[test]
    fn a_box_comes_back_to_where_it_was_in_the_image() {
        // A part of 960 by 480 at 100,200. In the square it is 640 by 320 with 160 above it.
        let part = Rect::new(100, 200, 960, 480);
        let boxes = [0.5, 0.5, 0.1, 0.1, 0.02, 0.5, 0.04, 0.04];
        let seen = seen_in(part, (3000, 3000), &[3.0, 3.0], &boxes);
        // The second one is cut by the edge of the part.
        assert_eq!(seen.len(), 1);
        let Found { left, top, right, bottom, .. } = seen[0];
        assert_eq!([left, top, right, bottom].map(f32::round), [532.0, 392.0, 628.0, 488.0]);
        // At the edge of the image nothing is cut.
        assert_eq!(seen_in(Rect::new(0, 0, 960, 480), (960, 480), &[3.0, 3.0], &boxes).len(), 2);
        assert!(seen_in(part, (3000, 3000), &[-3.0, -3.0], &boxes).is_empty());
    }

    #[test]
    fn the_model_is_given_the_whole_part_in_the_middle_of_a_grey_square() {
        let (width, height) = (200u32, 100u32);
        let rgba: Vec<u8> = (0..width * height).flat_map(|i| if i % width < 100 { [255, 0, 0, 255] } else { [255, 255, 255, 255] }).collect();
        let given = given(Pixels { width, height, rgba: &rgba }, Rect::new(0, 0, 200, 100));
        let at = |channel: usize, x: usize, y: usize| given[(channel * SIDE + y) * SIDE + x];
        let near = |a: f32, b: f32| (a - b).abs() < 0.01;
        assert!(near(at(0, 320, 10), 114.0 / 255.0) && near(at(0, 320, 630), 114.0 / 255.0));
        assert!(near(at(0, 100, 320), 1.0) && near(at(1, 100, 320), 0.0));
        assert!(near(at(1, 500, 170), 1.0) && near(at(2, 639, 479), 1.0));
    }

    #[test]
    fn of_two_boxes_around_one_thing_the_surer_one_stays() {
        let kept = once(vec![found(10.0, 10.0, 20.0, 20.0, 0.5), found(11.0, 11.0, 20.0, 20.0, 0.9), found(40.0, 10.0, 20.0, 20.0, 0.4)]);
        assert_eq!(kept.iter().map(|k| k.score).collect::<Vec<_>>(), [0.9, 0.4]);
    }

    #[test]
    fn only_small_boxes_without_a_text_are_icons() {
        // A letter on an icon goes, one without an icon stays.
        let doubtful = |t: &str, x| Seen { doubtful: true, ..text(t, x, 14, 12) };
        let mut texts = vec![text("Open", 100, 14, 40), doubtful("ö", 14), doubtful("v", 600)];
        let boxes = [
            found(10.0, 10.0, 20.0, 20.0, 0.9),
            // The same thing with its margin.
            found(4.0, 4.0, 34.0, 34.0, 0.8),
            // A button with a text, a canvas, and a field with an arrow.
            found(94.0, 8.0, 52.0, 24.0, 0.9),
            found(0.0, 60.0, 500.0, 300.0, 0.9),
            found(200.0, 8.0, 160.0, 24.0, 0.7),
            found(340.0, 12.0, 14.0, 14.0, 0.6),
        ];
        assert_eq!(without_text(&boxes, &mut texts), [Rect::new(10, 10, 20, 20), Rect::new(340, 12, 14, 14), Rect::new(200, 8, 160, 24)]);
        assert_eq!(texts.iter().map(|t| t.text.as_str()).collect::<Vec<_>>(), ["Open", "v"]);
    }

    #[test]
    fn an_icon_is_called_by_what_stands_beside_it() {
        let icon = |x: i32, y: i32| Rect::new(x, y, 20, 20);
        let texts = [text("Filter Nodes", 60, 14, 80), text("Remember me", 40, 104, 90), text("Far away", 900, 14, 60)];
        let places = [icon(150, 10), icon(180, 10), icon(10, 100), icon(10, 200), icon(40, 200), icon(300, 300), Rect::new(60, 50, 200, 24)];
        assert_eq!(names(&places, &texts), [
            "icon after \"Filter Nodes\"", "icon 2 after \"Filter Nodes\"", "icon before \"Remember me\"",
            "icon 1 of 2 in a row", "icon 2 of 2 in a row", "icon", "empty box",
        ]);
    }

    #[test]
    fn an_icon_looks_the_same_when_greyed_out_and_different_as_another_icon() {
        let draw = |ink: u8, paper: u8, inked: fn(i32, i32) -> bool| -> Vec<u8> {
            (0..24 * 24).flat_map(|i| { let v = if inked(i % 24, i / 24) { ink } else { paper }; [v, v, v, 255] }).collect()
        };
        let look = |rgba: &[u8]| Look::of(Pixels { width: 24, height: 24, rgba }, Rect::new(0, 0, 24, 24));
        let play = |x: i32, y: i32| (6..18).contains(&x) && (y - 12).abs() * 2 < 18 - x;
        let pause = |x: i32, y: i32| (5..19).contains(&y) && ((6..10).contains(&x) || (14..18).contains(&x));
        let (bright, grey, other) = (look(&draw(230, 30, play)), look(&draw(110, 50, play)), look(&draw(230, 30, pause)));
        assert!(bright.is_like(&grey));
        assert!(!bright.is_like(&other));
        let plain = look(&draw(30, 30, play));
        assert!(plain.is_plain() && !plain.is_like(&bright));
    }

    #[test]
    fn two_filled_buttons_with_different_signs_do_not_look_the_same() {
        // A white button on black, with a minus or a plus in the middle.
        let button = |ink: u8, paper: u8, plus: bool| {
            let rgba: Vec<u8> = (0..48 * 48).flat_map(|i| {
                let (x, y): (i32, i32) = (i % 48 - 24, i / 48 - 24);
                let sign = x.abs() < 10 && y.abs() < 2 || plus && y.abs() < 10 && x.abs() < 2;
                let v = if sign || x * x + y * y >= 22 * 22 { ink } else { paper };
                [v, v, v, 255]
            }).collect();
            Look::of(Pixels { width: 48, height: 48, rgba: &rgba }, Rect::new(0, 0, 48, 48))
        };
        assert!(button(20, 200, false).is_like(&button(60, 120, false)));
        assert!(!button(20, 200, false).is_like(&button(20, 200, true)));
    }

    #[test]
    fn an_icon_is_of_another_row_when_any_text_beside_it_is_another_one() {
        let seen = |id: i32, x: i32, y: i32| Seen { id, ..text("", x, y, 60) };
        let bin = Rect::new(800, 10, 20, 20);
        // A name far to the left and a word that is in every row.
        let before = [seen(1, 10, 14), seen(2, 720, 14), seen(3, 10, 44)];
        assert!(row_stayed(bin, &before, &before));
        // Another row may change.
        assert!(row_stayed(bin, &before, &[seen(1, 10, 14), seen(2, 720, 14), seen(4, 10, 44)]));
        assert!(!row_stayed(bin, &before, &[seen(5, 10, 14), seen(2, 720, 14)]));
        assert!(!row_stayed(bin, &before, &[seen(2, 720, 14)]));
        assert!(!row_stayed(bin, &before[1..], &before));
    }

    #[test]
    fn a_row_is_as_high_as_the_texts_beside_a_small_icon() {
        let texts = [Seen::new("Section E", Rect::new(40, 8, 90, 24)), text("Next row", 40, 44, 90)];
        assert_eq!(row_of(Rect::new(10, 15, 10, 10), &texts), (8, 32));
        assert_eq!(row_of(Rect::new(10, 80, 10, 10), &texts), (80, 90));
    }
}
