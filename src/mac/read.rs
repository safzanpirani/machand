//! Reads the text in a window's image and finds the icons in it, for apps that name none of their controls.
//!
//! Vision does the reading, in a process of its own for each image. Before its first exact reading, and again now and then,
//! macOS gets ready for most of a minute. Nobody should wait for that: until it has ended, the rough way answers instead.

use super::cf::{CFTypeRef, Cf};
use super::find;
use super::screen::{self, CGPair, CGRect, Image};
use crate::boxes::{self, Found, Icon, Look};
use crate::reading::{Pixels, Seen, apart, at_same_place, can_be_an_icon, in_rows, mend};
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyClass, AnyObject, Bool};
use objc2::{Encode, Encoding, RefEncode, msg_send};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::ffi::c_void;
use std::io::{Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};
use winhand_proto::geometry::Rect;

/// How long anybody waits for a reading. It needs a third of a second, a large window half of one.
const PATIENCE: Duration = Duration::from_millis(2_500);
/// As long as macOS may take to get ready for exact readings.
const FIRST: Duration = Duration::from_secs(240);
/// Windows whose last reading is kept.
const KEPT: usize = 8;

/// `rough`: read in the quick way, which mixes up letters and digits. `icons`: what can be pressed and has no text.
#[derive(Debug, Clone)]
pub struct Reading {
    pub texts: Vec<Seen>,
    pub icons: Vec<Icon>,
    pub rough: bool,
}

struct Last {
    window: u32,
    size: (i32, i32),
    picture: u64,
    /// Of each line of pixels.
    lines: Vec<u64>,
    reading: Reading,
}

static LAST: Mutex<VecDeque<Last>> = Mutex::new(VecDeque::new());

#[derive(Clone, Copy, PartialEq)]
enum Exact {
    /// Nobody knows yet whether macOS is ready for it.
    Untried,
    /// A first reading is under way.
    GettingReady,
    Ready,
    /// It failed, and each try can keep a processor busy for a minute. The rough way answers until then.
    Later(Instant),
}
static EXACT: Mutex<Exact> = Mutex::new(Exact::Untried);
/// How often it failed in a row.
static FAILED: AtomicUsize = AtomicUsize::new(0);

fn set_exact(now: Exact) {
    *EXACT.lock().unwrap_or_else(PoisonError::into_inner) = now;
}

/// The text a window shows now, row by row. `until`: when nobody waits for it any more.
pub fn window(id: u32, rect: Rect, until: Instant) -> Result<Reading, String> {
    let image = Arc::new(screen::capture(id, true)?);
    let (picture, size) = (pixels(&image).fingerprint(Rect::new(0, 0, image.width as i32, image.height as i32)), (rect.width, rect.height));
    let before = {
        let mut last = LAST.lock().unwrap_or_else(PoisonError::into_inner);
        let known = last.iter().position(|l| l.window == id).and_then(|at| last.remove(at)).filter(|l| l.size == size);
        let exact_is_ready = *EXACT.lock().unwrap_or_else(PoisonError::into_inner) == Exact::Ready;
        if known.as_ref().is_some_and(|k| k.picture == picture && !(k.reading.rough && exact_is_ready)) {
            let reading = known.as_ref().expect("just seen").reading.clone();
            last.extend(known);
            return Ok(reading);
        }
        known
    };
    let scale = f64::from(image.width) / f64::from(rect.width.max(1));
    let (read, found) = std::thread::scope(|s| {
        let found = s.spawn(|| ask::<Found>(&image, &format!("boxes {scale}"), PATIENCE.min(until.saturating_duration_since(Instant::now()))));
        (read(&image, until), found.join().unwrap_or_else(|_| Err("the search for boxes failed".into())))
    });
    let (mut texts, rough) = match read {
        Ok(read) => read,
        Err(e) => {
            // The next reading still needs what this one would have been compared with.
            LAST.lock().unwrap_or_else(PoisonError::into_inner).extend(before);
            return Err(e);
        }
    };
    let print = |r: Rect| {
        let to = |v: i32| (f64::from(v) * scale) as i32;
        pixels(&image).fingerprint(Rect::new(to(r.x), to(r.y), to(r.width), to(r.height)))
    };
    for t in &mut texts {
        t.rect = in_points(t.rect, scale);
        // One image is not read exactly like the next, so a text whose part of the image stayed keeps what it said.
        let old = before.as_ref().filter(|b| b.reading.rough == rough)
            .and_then(|b| b.reading.texts.iter().find(|o| at_same_place(o.rect, t.rect)));
        match old {
            Some(old) if print(old.rect) == old.print => *t = old.clone(),
            old => {
                t.id = old.filter(|o| o.text == t.text).map_or_else(|| NEXT.fetch_add(1, Ordering::Relaxed), |o| o.id);
                t.print = print(t.rect);
            }
        }
    }
    // Without the icons the texts are still worth having. But then the same image is looked at again the next time.
    let picture = if found.is_ok() { picture } else { !picture };
    let icons = icons(pixels(&image), scale, &found.unwrap_or_default(), &mut texts, before.as_ref().map(|b| &b.reading));
    let reading = Reading { texts: in_rows(texts), icons, rough };
    let mut last = LAST.lock().unwrap_or_else(PoisonError::into_inner);
    let lines = (0..image.height as i32).map(|y| line(&image, y)).collect();
    last.push_back(Last { window: id, size, picture, lines, reading: reading.clone() });
    while last.len() > KEPT {
        last.pop_front();
    }
    Ok(reading)
}

fn line(image: &Image, y: i32) -> u64 {
    pixels(image).fingerprint(Rect::new(0, y, image.width as i32, 1))
}

/// Where a text or an icon of the last reading stands, if not one pixel beside it has changed since, from the left edge of
/// the window to the right one. Then it need not be read again, which takes up to a second. None: nobody knows.
pub fn unchanged(window: u32, rect: Rect, seen: i32) -> Option<Rect> {
    let find = |reading: &Reading| {
        let text = reading.texts.iter().find(|t| t.id == seen).map(|t| t.rect);
        text.or_else(|| reading.icons.iter().find(|i| i.id == seen).map(|i| i.rect))
    };
    let band = |(top, bottom): (i32, i32), lines: usize| {
        let to = |y: i32| ((f64::from(y) * lines as f64 / f64::from(rect.height.max(1))) as usize).min(lines);
        to(top)..to(bottom)
    };
    let (place, row, lines, height) = {
        let last = LAST.lock().unwrap_or_else(PoisonError::into_inner);
        let last = last.iter().find(|l| l.window == window && l.size == (rect.width, rect.height))?;
        let place = find(&last.reading)?;
        let row = boxes::row_of(place, &last.reading.texts);
        (place, row, last.lines[band(row, last.lines.len())].to_vec(), last.lines.len())
    };
    let image = screen::capture(window, true).ok()?;
    let now = band(row, height);
    let same = image.height as usize == height && !now.is_empty() && now.zip(lines).all(|(y, before)| line(&image, y as i32) == before);
    same.then_some(place)
}

fn in_points(r: Rect, scale: f64) -> Rect {
    let to = |v: i32| (f64::from(v) / scale).round() as i32;
    Rect::new(to(r.x), to(r.y), to(r.width).max(1), to(r.height).max(1))
}

/// What a window with this image would be listed with, in points. For tests with saved images: `machand read-image "list 2"`.
fn listing(width: u32, height: u32, rgba: Vec<u8>, scale: f64) -> Result<Value, String> {
    let image = Image { width, height, rgba };
    let found = find::boxes(pixels(&image), scale)?;
    let mut texts = recognize(width, height, image.rgba.clone(), true)?;
    for t in &mut texts {
        t.rect = in_points(t.rect, scale);
    }
    let icons = icons(pixels(&image), scale, &found, &mut texts, None);
    let icons: Vec<Value> = icons.iter().map(|i| json!({"name": i.name, "rect": i.rect})).collect();
    Ok(json!({"texts": texts, "icons": icons}))
}

/// One image does not give exactly the boxes of the next. So an earlier icon stays while its place looks as it did.
fn icons(image: Pixels, scale: f64, found: &[Found], texts: &mut Vec<Seen>, before: Option<&Reading>) -> Vec<Icon> {
    let (old_texts, old_icons) = before.map_or((&[][..], &[][..]), |b| (&b.texts, &b.icons));
    let look = |r: Rect| {
        let to = |v: i32| (f64::from(v) * scale) as i32;
        Look::of(image, Rect::new(to(r.x), to(r.y), to(r.width), to(r.height)))
    };
    let to = |v: f32| (f64::from(v) / scale) as f32;
    let old = old_icons.iter().filter(|i| look(i.rect).is_like(&i.look));
    // The surest come first, and nothing is as sure as what was there before.
    let boxes: Vec<Found> = old.clone().map(|i| i.rect)
        .map(|r| Found { left: r.x as f32, top: r.y as f32, right: (r.x + r.width) as f32, bottom: (r.y + r.height) as f32, score: 1.0 })
        .chain(found.iter().map(|f| Found { left: to(f.left), top: to(f.top), right: to(f.right), bottom: to(f.bottom), score: f.score }))
        .collect();
    let places: Vec<(Rect, Look)> = boxes::without_text(&boxes, texts).into_iter().map(|r| (r, look(r))).filter(|(_, l)| !l.is_plain()).collect();
    let names = boxes::names(&places.iter().map(|p| p.0).collect::<Vec<_>>(), texts);
    places.into_iter().zip(names).map(|((rect, look), name)| {
        // In a list that was scrolled the same icon is in each row. Then its name or its row is another one now.
        let same = old.clone().find(|o| o.rect == rect && o.name == name && boxes::row_stayed(rect, old_texts, texts));
        // The first look stays too, or an icon could turn into another one in small steps.
        let (id, look) = same.map_or_else(|| (NEXT.fetch_add(1, Ordering::Relaxed), look), |o| (o.id, o.look.clone()));
        Icon { name, rect, id, look }
    }).collect()
}

fn pixels(image: &Image) -> Pixels<'_> {
    Pixels { width: image.width, height: image.height, rgba: &image.rgba }
}
static NEXT: AtomicI32 = AtomicI32::new(1);

// ── the reading process ─────────────────────────────────────────────────────────────────────

fn read(image: &Arc<Image>, until: Instant) -> Result<(Vec<Seen>, bool), String> {
    let left = || PATIENCE.min(until.saturating_duration_since(Instant::now()));
    if let Some(texts) = exactly(image.clone(), left()) {
        return Ok((texts, false));
    }
    ask(image, "rough", left()).map(|texts| (texts, true))
}

/// Read in the exact way, unless macOS is still getting ready for it. It does that again now and then, and only a reading
/// that may run to its end gets it done. So nobody waits longer than `patience`, and the reading goes on without them.
fn exactly(image: Arc<Image>, patience: Duration) -> Option<Vec<Seen>> {
    let before = {
        let mut now = EXACT.lock().unwrap_or_else(PoisonError::into_inner);
        if matches!(*now, Exact::Later(when) if Instant::now() < when) || *now == Exact::GettingReady {
            return None;
        }
        std::mem::replace(&mut *now, Exact::GettingReady)
    };
    // While it was quick the last time, another reading need not hold back for this one.
    if before == Exact::Ready {
        set_exact(Exact::Ready);
    }
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let read = ask(&image, "exact", FIRST);
        // macOS gives up after half a minute, which can also mean that the Mac was busy. So soon again first, then less often.
        let now = if read.is_ok() {
            FAILED.store(0, Ordering::Relaxed);
            Exact::Ready
        } else {
            let times = FAILED.fetch_add(1, Ordering::Relaxed);
            Exact::Later(Instant::now() + Duration::from_secs([120, 480, 1_800][times.min(2)]))
        };
        // In this order: who gives up below looks once more for the answer.
        let _ = tx.send(read);
        set_exact(now);
    });
    match rx.recv_timeout(patience) {
        Ok(read) => read.ok(),
        Err(_) => {
            let mut now = EXACT.lock().unwrap_or_else(PoisonError::into_inner);
            match rx.try_recv() {
                Ok(read) => read.ok(),
                Err(_) => {
                    *now = Exact::GettingReady;
                    None
                }
            }
        }
    }
}

/// Have macOS get ready before anybody asks. Once it is, this takes a third of a second.
pub fn get_ready() {
    std::thread::spawn(|| exactly(Arc::new(sample()), Duration::ZERO));
}

/// A word in black on white. Without any text to read, only half of what reads it would be made ready.
fn sample() -> Image {
    const READY: [[u8; 7]; 5] = [
        [0x1e, 0x11, 0x11, 0x1e, 0x14, 0x12, 0x11],
        [0x1f, 0x10, 0x10, 0x1e, 0x10, 0x10, 0x1f],
        [0x0e, 0x11, 0x11, 0x1f, 0x11, 0x11, 0x11],
        [0x1e, 0x11, 0x11, 0x11, 0x11, 0x11, 0x1e],
        [0x11, 0x11, 0x0a, 0x04, 0x04, 0x04, 0x04],
    ];
    let (width, height, dot) = (1200u32, 900u32, 6u32);
    let mut rgba = vec![255; (width * height * 4) as usize];
    for (letter, rows) in READY.iter().enumerate() {
        for (y, row) in (0u32..).zip(rows).flat_map(|(y, row)| (0..dot).map(move |d| (100 + y * dot + d, row))) {
            for x in (0..5 * dot).filter(|x| row >> (4 - x / dot) & 1 == 1) {
                let at = ((y * width + 100 + letter as u32 * 6 * dot + x) * 4) as usize;
                rgba[at..at + 3].fill(0);
            }
        }
    }
    Image { width, height, rgba }
}

fn ask<T: DeserializeOwned>(image: &Image, how: &str, patience: Duration) -> Result<Vec<T>, String> {
    let me = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut child = Command::new(me)
        .args(["read-image", how])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("the text reader did not start: {e}"))?;
    let (mut to, mut from) = (child.stdin.take().expect("piped"), child.stdout.take().expect("piped"));
    let (tx, rx) = mpsc::channel();
    let answer = std::thread::scope(|s| {
        s.spawn(move || {
            let _ = to.write_all(&image.width.to_le_bytes())
                .and_then(|()| to.write_all(&image.height.to_le_bytes()))
                .and_then(|()| to.write_all(&image.rgba));
        });
        s.spawn(move || {
            let mut text = String::new();
            let _ = tx.send(from.read_to_string(&mut text).map(|_| text));
        });
        let answer = rx.recv_timeout(patience);
        // Its end also ends both threads.
        end(&mut child, answer.is_err());
        answer
    });
    let text = answer.map_err(|_| "reading the text took too long")?.map_err(|e| e.to_string())?;
    serde_json::from_str::<Result<Vec<T>, String>>(&text).map_err(|_| "the text reader ended early")?
}

fn end(child: &mut Child, now: bool) {
    if now {
        let _ = child.kill();
    }
    let _ = child.wait();
}

/// The reading process: an image from stdin, its texts or boxes in pixels to stdout.
pub fn serve(how: &str) {
    let mut bytes = Vec::new();
    let read = match std::io::stdin().read_to_end(&mut bytes) {
        Ok(_) if bytes.len() > 8 => {
            let side = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().expect("four bytes"));
            let (width, height) = (side(0), side(4));
            bytes.drain(..8);
            if bytes.len() == width as usize * height as usize * 4 {
                let (what, scale) = how.split_once(' ').unwrap_or((how, ""));
                let scale = scale.parse().unwrap_or(2.0);
                match what {
                    "boxes" => find::boxes(Pixels { width, height, rgba: &bytes }, scale).map(|found| json!(found)),
                    "list" => listing(width, height, bytes, scale),
                    _ => recognize(width, height, bytes, what == "exact").map(|texts| json!(texts)),
                }
            } else { Err("the image is not whole".into()) }
        }
        _ => Err("no image came".into()),
    };
    println!("{}", serde_json::to_string(&read).unwrap_or_default());
}

#[repr(C)]
#[derive(Clone, Copy)]
struct NSRange {
    location: usize,
    length: usize,
}
// SAFETY: the same layout as NSRange in Foundation.
unsafe impl Encode for NSRange {
    const ENCODING: Encoding = Encoding::Struct("_NSRange", &[usize::ENCODING, usize::ENCODING]);
}
#[repr(C)]
struct CGImage {
    _opaque: [u8; 0],
}
// SAFETY: only ever used behind a pointer.
unsafe impl RefEncode for CGImage {
    const ENCODING_REF: Encoding = Encoding::Pointer(&Encoding::Struct("CGImage", &[]));
}

#[link(name = "Vision", kind = "framework")]
unsafe extern "C" {}

fn recognize(width: u32, height: u32, mut rgba: Vec<u8>, exact: bool) -> Result<Vec<Seen>, String> {
    let image = screen::cg_image(width, height, &mut rgba)?;
    let shown = Pixels { width, height, rgba: &rgba };
    let (w, h) = (f64::from(width), f64::from(height));
    // Vision counts in parts of the image, from its lower left corner.
    let pixels = |r: CGRect| {
        let CGRect { origin: CGPair { a: x, b: y }, size: CGPair { a: width, b: height } } = r;
        Rect::new((x * w) as i32, ((1.0 - y - height) * h) as i32, (width * w).ceil() as i32, (height * h).ceil() as i32)
    };
    autoreleasepool(|_| unsafe {
        let new = |name| -> Result<Retained<AnyObject>, String> {
            let class = AnyClass::get(name).ok_or("this macOS reads no text")?;
            let raw: *mut AnyObject = msg_send![class, new];
            Retained::from_raw(raw).ok_or_else(|| "the text reader did not start".to_string())
        };
        let options = new(c"NSDictionary")?;
        let raw: *mut AnyObject = msg_send![AnyClass::get(c"VNImageRequestHandler").ok_or("this macOS reads no text")?, alloc];
        let raw: *mut AnyObject = msg_send![raw, initWithCGImage: image.raw().cast::<CGImage>().cast_mut(), options: &*options];
        let handler = Retained::from_raw(raw).ok_or("the text reader took no image")?;
        let ask = |revision: Option<usize>| -> Result<Retained<AnyObject>, String> {
            let request = new(c"VNRecognizeTextRequest")?;
            if let Some(revision) = revision {
                let known: Retained<AnyObject> = msg_send![request.class(), supportedRevisions];
                let known: Bool = msg_send![&*known, containsIndex: revision];
                if !known.as_bool() {
                    return Err(format!("this macOS has no revision {revision}"));
                }
                let _: () = msg_send![&*request, setRevision: revision];
            }
            let _: () = msg_send![&*request, setRecognitionLevel: if exact { 0isize } else { 1 }];
            // Controls hold codes and amounts as often as words.
            let _: () = msg_send![&*request, setUsesLanguageCorrection: Bool::NO];
            let requests: Retained<AnyObject> = msg_send![AnyClass::get(c"NSArray").ok_or("no arrays")?, arrayWithObject: &*request];
            let mut error: *mut AnyObject = std::ptr::null_mut();
            let done: Bool = msg_send![&*handler, performRequests: &*requests, error: &mut error];
            if done.as_bool() { Ok(request) } else { Err(screen::error_text(error)) }
        };
        // Exactly the same is read by revisions 2 and 3, but on macOS 27.4 with an M4 the newer one ends in an error after
        // half a minute, on every kind of processor.
        let request = if exact { ask(Some(2)).or_else(|_| ask(None))? } else { ask(None)? };
        let lines: Option<Retained<AnyObject>> = msg_send![&*request, results];
        let Some(lines) = lines else { return Ok(Vec::new()) };
        let mut found = Vec::new();
        let count: usize = msg_send![&*lines, count];
        for i in 0..count {
            let line: Retained<AnyObject> = msg_send![&*lines, objectAtIndex: i];
            let best: Retained<AnyObject> = msg_send![&*line, topCandidates: 1usize];
            let best: Option<Retained<AnyObject>> = msg_send![&*best, firstObject];
            let Some(best) = best else { continue };
            // 1, 0.5 or 0.3.
            let sure: f32 = msg_send![&*best, confidence];
            let text: Retained<AnyObject> = msg_send![&*best, string];
            let text = Cf::borrowed(Retained::as_ptr(&text).cast::<c_void>() as CFTypeRef).and_then(|s| s.as_string()).unwrap_or_default();
            let whole: CGRect = msg_send![&*line, boundingBox];
            let mut at = 0;
            let words: Vec<(String, Rect)> = text.split(' ').filter_map(|word| {
                let range = NSRange { location: at, length: word.encode_utf16().count() };
                at += range.length + 1;
                if word.is_empty() {
                    return None;
                }
                let none: *mut *mut AnyObject = std::ptr::null_mut();
                let part: Option<Retained<AnyObject>> = msg_send![&*best, boundingBoxForRange: range, error: none];
                let part: CGRect = msg_send![&*part?, boundingBox];
                Some((word.to_string(), pixels(part)))
            }).collect();
            found.extend(apart(shown, &words, &text, pixels(whole)).into_iter().map(|mut part| {
                mend(shown, &mut part);
                part.doubtful = sure < 0.4 && can_be_an_icon(&part.text);
                part
            }));
        }
        found.retain(|t| t.text.chars().any(char::is_alphanumeric));
        Ok(found)
    })
}
