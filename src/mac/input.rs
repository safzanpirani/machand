//! Mouse and key events posted to one app, so the person's pointer and front window stay put.

use super::ax::CGPoint;
use super::cf::{CFTypeRef, Cf};
use crate::keys::{self, Chord, Typing};
use objc2::rc::autoreleasepool;
use objc2::runtime::{AnyClass, AnyObject, Sel};
use objc2::sel;
use std::collections::HashMap;
use std::ffi::{c_char, c_void};
use std::sync::{OnceLock, mpsc};
use std::time::{Duration, Instant};
use winhand_proto::protocol::MouseButton;

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventCreateMouseEvent(source: CFTypeRef, kind: u32, at: CGPoint, button: u32) -> CFTypeRef;
    fn CGEventCreateKeyboardEvent(source: CFTypeRef, key: u16, down: bool) -> CFTypeRef;
    fn CGEventCreateScrollWheelEvent2(source: CFTypeRef, units: u32, n: u32, dy: i32, dx: i32, dz: i32) -> CFTypeRef;
    fn CGEventSetIntegerValueField(event: CFTypeRef, field: u32, value: i64);
    fn CGEventSetType(event: CFTypeRef, kind: u32);
    fn CGEventSetFlags(event: CFTypeRef, flags: u64);
    fn CGEventSetLocation(event: CFTypeRef, at: CGPoint);
    fn CGEventKeyboardSetUnicodeString(event: CFTypeRef, len: usize, text: *const u16);
    fn CGEventPostToPid(pid: i32, event: CFTypeRef);
    fn CGEventPost(tap: u32, event: CFTypeRef);
    fn CGEventCreate(source: CFTypeRef) -> CFTypeRef;
    fn CGEventGetLocation(event: CFTypeRef) -> CGPoint;
    fn CGEventSourceSecondsSinceLastEventType(state: i32, kind: u32) -> f64;
}

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    fn TISCopyCurrentKeyboardLayoutInputSource() -> CFTypeRef;
    fn TISGetInputSourceProperty(source: CFTypeRef, key: CFTypeRef) -> CFTypeRef;
    fn LMGetKbdType() -> u8;
    fn IsSecureEventInputEnabled() -> u8;
    fn UCKeyTranslate(
        layout: *const c_void,
        key: u16,
        action: u16,
        modifiers: u32,
        keyboard: u32,
        options: u32,
        dead: *mut u32,
        max: usize,
        len: *mut usize,
        out: *mut u16,
    ) -> i32;
    fn CFDataGetBytePtr(data: CFTypeRef) -> *const u8;
    static kTISPropertyUnicodeKeyLayoutData: CFTypeRef;
}

unsafe extern "C" {
    static _dispatch_main_q: c_void;
    fn dispatch_async_f(queue: *const c_void, context: *mut c_void, work: extern "C" fn(*mut c_void));
    fn dlopen(path: *const c_char, mode: i32) -> *mut c_void;
    fn dlsym(handle: *mut c_void, name: *const c_char) -> *mut c_void;
}

type SetField = unsafe extern "C" fn(CFTypeRef, u32, i64);
type SetWindowLocation = unsafe extern "C" fn(CFTypeRef, CGPoint);
type PostToPid = unsafe extern "C" fn(i32, CFTypeRef);
type SetAuthentication = unsafe extern "C" fn(CFTypeRef, *mut AnyObject);
type MainConnection = unsafe extern "C" fn() -> u32;
type WindowOwner = unsafe extern "C" fn(u32, u32, *mut u32) -> i32;
type ConnectionProcess = unsafe extern "C" fn(u32, *mut [u32; 2]) -> i32;
type TakeKeyboard = unsafe extern "C" fn(u32, u32, *mut i32) -> i32;
type GiveKeyboard = unsafe extern "C" fn(i32) -> i32;
type SetFront = unsafe extern "C" fn(*const [u32; 2], u32, u32) -> i32;
type PostRecord = unsafe extern "C" fn(*const [u32; 2], *const u8) -> i32;

/// Private window-server calls: how an event names its window, how a web-based app comes to accept
/// it, and how a window gets the keyboard inside its own app. What they do was learned from
/// Cua Driver (MIT) and agent-desktop (Apache-2.0).
struct Sky {
    set_field: Option<SetField>,
    set_window_location: Option<SetWindowLocation>,
    post: Option<PostToPid>,
    authenticate: Option<SetAuthentication>,
    connection: Option<MainConnection>,
    window_owner: Option<WindowOwner>,
    connection_process: Option<ConnectionProcess>,
    post_record: Option<PostRecord>,
    take_keyboard: Option<TakeKeyboard>,
    give_keyboard: Option<GiveKeyboard>,
    set_front: Option<SetFront>,
}

fn sky() -> &'static Sky {
    static SKY: OnceLock<Sky> = OnceLock::new();
    SKY.get_or_init(|| unsafe {
        let lib = dlopen(c"/System/Library/PrivateFrameworks/SkyLight.framework/SkyLight".as_ptr(), 1);
        // SAFETY (all of them): the types are the signatures of these calls.
        macro_rules! call {
            ($name:literal, $kind:ty) => {{
                let found = if lib.is_null() { lib } else { dlsym(lib, $name.as_ptr()) };
                (!found.is_null()).then(|| std::mem::transmute::<*mut c_void, $kind>(found))
            }};
        }
        Sky {
            set_field: call!(c"SLEventSetIntegerValueField", SetField),
            set_window_location: call!(c"CGEventSetWindowLocation", SetWindowLocation),
            post: call!(c"SLEventPostToPid", PostToPid),
            authenticate: call!(c"SLEventSetAuthenticationMessage", SetAuthentication),
            connection: call!(c"CGSMainConnectionID", MainConnection),
            window_owner: call!(c"SLSGetWindowOwner", WindowOwner),
            connection_process: call!(c"SLSGetConnectionPSN", ConnectionProcess),
            post_record: call!(c"SLPSPostEventRecordTo", PostRecord),
            take_keyboard: call!(c"SLPSStealKeyFocusReturningID", TakeKeyboard),
            give_keyboard: call!(c"SLPSReleaseKeyFocusWithID", GiveKeyboard),
            set_front: call!(c"_SLPSSetFrontProcessWithOptions", SetFront),
        }
    })
}

/// Without these two an event cannot name the window it is for.
fn window_calls() -> Result<(SetField, SetWindowLocation), String> {
    sky()
        .set_field
        .zip(sky().set_window_location)
        .ok_or_else(|| "this macOS version offers no way to send input to one window".into())
}

/// Hand an event to one app. The window server's own route also reaches web-based and iPad apps,
/// which ignore events from the public one.
fn post(pid: i32, event: &Cf) {
    match sky().post {
        Some(post) => unsafe { post(pid, event.raw()) },
        None => unsafe { CGEventPostToPid(pid, event.raw()) },
    }
}

/// Web-based apps accept a key event in the background only with this message attached.
fn authenticate(pid: i32, event: &Cf) {
    let Some(set) = sky().authenticate else { return };
    let Some(class) = AnyClass::get(c"SLSEventAuthenticationMessage") else { return };
    let make = sel!(messageWithEventRecord:pid:version:);
    if class.class_method(make).is_none() {
        return;
    }
    autoreleasepool(|_| unsafe {
        // The event keeps a pointer to its record after its 16-byte header and a 32-bit field.
        let record: *mut c_void = event.raw().cast::<u8>().add(24).cast::<*mut c_void>().read();
        if record.is_null() {
            return;
        }
        let send: unsafe extern "C" fn(*const AnyClass, Sel, *mut c_void, i32, u32) -> *mut AnyObject =
            std::mem::transmute(objc2::ffi::objc_msgSend as *const c_void);
        let message = send(class, make, record, pid, 0);
        if !message.is_null() {
            set(event.raw(), message);
        }
    });
}

/// The record that tells an app that it became active (1) or inactive (2) with a window.
fn activity(window: u32, state: u8) -> [u8; 0xF8] {
    let mut r = [0u8; 0xF8];
    r[0x04] = 0xF8;
    r[0x08] = 13;
    r[0x3C..0x40].copy_from_slice(&window.to_le_bytes());
    r[0x8A] = state;
    r
}

/// Bring the app of a window to the front, and of its windows this one. AppKit's call for it waits up to a second for the
/// app in front to agree.
pub fn to_front(window: u32) -> bool {
    /// As when the person asked for it.
    const BY_USER: u32 = 0x200;
    let sky = sky();
    let (Some(connection), Some(owner), Some(process), Some(set)) =
        (sky.connection, sky.window_owner, sky.connection_process, sky.set_front)
    else {
        return false;
    };
    let mut id = 0;
    let mut serial = [0u32; 2];
    let in_front = unsafe {
        owner(connection(), window, &raw mut id) == 0 && process(id, &raw mut serial) == 0 && set(&raw const serial, window, BY_USER) == 0
    };
    // The app is active now, but no window of it has the keyboard yet.
    in_front && make_key(window, None)
}

/// Take back what `make_key` told an app in the background: it no longer believes that it is active.
pub fn resign_key(window: u32) -> bool {
    let sky = sky();
    let (Some(connection), Some(owner), Some(process), Some(send)) =
        (sky.connection, sky.window_owner, sky.connection_process, sky.post_record)
    else {
        return false;
    };
    let mut id = 0;
    let mut serial = [0u32; 2];
    let sent = unsafe {
        owner(connection(), window, &raw mut id) == 0
            && process(id, &raw mut serial) == 0
            && send(&raw const serial, activity(window, 2).as_ptr()) == 0
    };
    pause(40);
    sent
}

/// Give a window the keyboard inside its own app. The app the person is using stays in front.
/// The caller checks whether the app took it.
pub fn make_key(window: u32, before: Option<u32>) -> bool {
    let sky = sky();
    let (Some(connection), Some(owner), Some(process), Some(send)) =
        (sky.connection, sky.window_owner, sky.connection_process, sky.post_record)
    else {
        return false;
    };
    let mut id = 0;
    let mut serial = [0u32; 2];
    unsafe {
        if owner(connection(), window, &raw mut id) != 0 || process(id, &raw mut serial) != 0 {
            return false;
        }
    }
    let record = |kind: u8, window: u32| {
        let mut r = [0u8; 0xF8];
        r[0x04] = 0xF8;
        r[0x08] = kind;
        r[0x3C..0x40].copy_from_slice(&window.to_le_bytes());
        r
    };
    let post = |r: &[u8; 0xF8]| unsafe { send(&raw const serial, r.as_ptr()) } == 0;
    if let Some(before) = before.filter(|b| *b != window) {
        post(&activity(before, 2));
        pause(40);
    }
    let mut sent = post(&activity(window, 1));
    pause(40);
    // A press and release that only make the window key.
    for kind in [1, 2] {
        let mut press = record(kind, window);
        press[0x3A] = 0x10;
        press[0x20..0x30].fill(0xFF);
        sent &= post(&press);
    }
    sent
}

pub fn can_give_back() -> bool {
    let sky = sky();
    sky.connection.is_some() && sky.take_keyboard.is_some() && sky.give_keyboard.is_some()
}

/// End the newest taking of the keyboard by a menu or a drag of some app. Takings are numbered through the whole session,
/// and only the taker learns its number. So this takes the keyboard itself and gives it back, which ends the one of a drag
/// (seen on macOS 27.2: the person's app holds it again at once), and then ends the numbers before its own for a menu.
pub fn give_back_keyboard() {
    let sky = sky();
    let (Some(connection), Some(take), Some(give)) = (sky.connection, sky.take_keyboard, sky.give_keyboard) else { return };
    let mut own = 0;
    unsafe {
        // The option is the one AppKit uses for a menu.
        if take(connection(), 0xC80, &raw mut own) != 0 || own == 0 {
            return;
        }
        give(own);
        // Another app may have taken it in between.
        let _ = (1..=4).any(|back| own != back && give(own.wrapping_sub(back)) == 0);
    }
}

/// Where an event goes.
#[derive(Clone, Copy)]
pub struct Spot {
    pub pid: i32,
    pub window: u32,
    /// The point on the screen, and the same point from the window's top-left corner.
    pub screen: CGPoint,
    pub inside: CGPoint,
}

impl Spot {
    fn address(&self, event: &Cf, (set, at): (SetField, SetWindowLocation)) {
        let window = i64::from(self.window);
        unsafe {
            // A new event carries the modifiers the person holds down right now, for example a Shift that would extend
            // a selection.
            CGEventSetFlags(event.raw(), 0);
            at(event.raw(), self.inside);
            // Target process, the event's window, and the window under the pointer (seen, handling).
            for (field, value) in [(40, i64::from(self.pid)), (51, window), (91, window), (92, window)] {
                set(event.raw(), field, value);
            }
        }
    }
}

fn pause(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

/// Send one mouse event to a window. `subtype` 3 marks a click that is aimed at a window.
fn mouse(spot: &Spot, (kind, button): (u32, u32), clicks: i64, subtype: i64) -> Result<(), String> {
    let calls = window_calls()?;
    let event = unsafe { Cf::owned(CGEventCreateMouseEvent(std::ptr::null(), kind, spot.screen, button)) }
        .ok_or("could not create a mouse event")?;
    unsafe {
        CGEventSetIntegerValueField(event.raw(), 1, clicks);
        calls.0(event.raw(), 7, subtype);
    }
    spot.address(&event, calls);
    post(spot.pid, &event);
    Ok(())
}

/// Click a point of a window without moving the pointer or raising the window.
/// Tell an app that the pointer came into a window. GTK gives a click to the window that the pointer entered last, as long as
/// that lies below the point too, whichever window the click names: for a dialog that is the window behind it.
pub fn enter(spot: &Spot) {
    /// NX_MOUSEENTERED, for which CoreGraphics has no name.
    const ENTERED: u32 = 8;
    let Ok(calls) = window_calls() else { return };
    let Some(event) = (unsafe { Cf::owned(CGEventCreateMouseEvent(std::ptr::null(), 5, spot.screen, 0)) }) else { return };
    unsafe { CGEventSetType(event.raw(), ENTERED) };
    spot.address(&event, calls);
    post(spot.pid, &event);
    pause(20);
}

pub fn click(spot: Spot, button: MouseButton, count: u8) -> Result<(), String> {
    let (down, up, number) = match button {
        MouseButton::Left => (1, 2, 0),
        MouseButton::Right => (3, 4, 1),
        MouseButton::Middle => (25, 26, 2),
    };
    mouse(&spot, (5, number), 0, 3)?;
    pause(15);
    for n in 1..=i64::from(count.clamp(1, 3)) {
        mouse(&spot, (down, number), n, 3)?;
        pause(20);
        mouse(&spot, (up, number), n, 3)?;
        pause(20);
    }
    Ok(())
}

/// Move the real pointer to a point of the screen, on a short way as a hand does.
pub fn point_at(to: CGPoint) -> Result<(), String> {
    const STEPS: u32 = 12;
    let from = unsafe { Cf::owned(CGEventCreate(std::ptr::null())) }.map_or(to, |now| unsafe { CGEventGetLocation(now.raw()) });
    for n in 1..=STEPS {
        let part = f64::from(n) / f64::from(STEPS);
        let at = CGPoint { x: from.x + (to.x - from.x) * part, y: from.y + (to.y - from.y) * part };
        let event = unsafe { Cf::owned(CGEventCreateMouseEvent(std::ptr::null(), 5, at, 0)) }.ok_or("could not create a mouse event")?;
        unsafe { CGEventPost(0, event.raw()) };
        pause(8);
    }
    Ok(())
}

/// What became of a drag.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dropped {
    /// The app followed the button itself, as sliders and drawings do.
    Plain,
    /// The app gave the item to the system, which dropped it at the end point.
    Item,
    /// The system still holds the item: it follows the real pointer and was not dropped.
    Held,
}

/// Drag from one point of a window to another without moving the pointer. `held` tells whether the system carries an item.
/// Up to macOS 26 such a session, started by events that only one window hears, ends by itself after a few hundred
/// milliseconds, and the item drops where the last event was. On macOS 27 it ends when the button goes up. So the drag
/// goes to its end at once when a session starts, stays there for a moment and then lets go.
pub fn drag(from: Spot, to: Spot, held: impl Fn() -> bool) -> Result<Dropped, String> {
    mouse(&from, (5, 0), 0, 0)?;
    pause(15);
    mouse(&from, (1, 0), 1, 0)?;
    let mut at = from;
    let way = drag_along(from, to, &held, &mut at);
    // The button goes up in any case, after an error where the drag got to.
    let up = mouse(&at, (2, 0), 1, 0);
    let carried = way.and_then(|carried| up.map(|()| carried))?;
    pause(60);
    // A session that shows only now began with the last move, and had no time to drop anything.
    if !carried {
        return Ok(if held() { Dropped::Held } else { Dropped::Plain });
    }
    let until = Instant::now() + Duration::from_millis(1_200);
    while held() {
        if Instant::now() >= until {
            return Ok(Dropped::Held);
        }
        pause(16);
    }
    Ok(Dropped::Item)
}

/// The way of a drag while the button is down, and whether the system took over an item. `at` is where the drag got to.
fn drag_along(from: Spot, to: Spot, held: &impl Fn() -> bool, at: &mut Spot) -> Result<bool, String> {
    const STEPS: u32 = 24;
    let mut go = |spot: Spot| {
        mouse(&spot, (6, 0), 1, 0)?;
        *at = spot;
        Ok::<(), String>(())
    };
    // Lists take a moment to get ready for a drag.
    pause(40);
    for n in 1..=STEPS {
        go(between(from, to, f64::from(n) / f64::from(STEPS)))?;
        for _ in 0..4 {
            pause(4);
            if held() {
                // Time for the list to see where the item is.
                for _ in 0..20 {
                    go(to)?;
                    pause(16);
                    if !held() {
                        break;
                    }
                }
                return Ok(true);
            }
        }
    }
    // Give the app one turn with the last place before the button goes up.
    go(to)?;
    pause(50);
    Ok(false)
}

/// The spot at a part of the way between two others in the same window.
fn between(from: Spot, to: Spot, part: f64) -> Spot {
    let point = |a: CGPoint, b: CGPoint| CGPoint { x: a.x + (b.x - a.x) * part, y: a.y + (b.y - a.y) * part };
    Spot { screen: point(from.screen, to.screen), inside: point(from.inside, to.inside), ..from }
}

/// Scroll by lines at a point: positive `dy` goes up, positive `dx` goes left.
pub fn scroll(spot: Spot, dx: i32, dy: i32) -> Result<(), String> {
    let calls = window_calls()?;
    let event = unsafe { Cf::owned(CGEventCreateScrollWheelEvent2(std::ptr::null(), 1, 2, dy, dx, 0)) }
        .ok_or("could not create a scroll event")?;
    unsafe { CGEventSetLocation(event.raw(), spot.screen) };
    spot.address(&event, calls);
    post(spot.pid, &event);
    Ok(())
}

fn key(pid: i32, code: u16, flags: u64, text: Option<&[u16]>) -> Result<(), String> {
    for down in [true, false] {
        let event = unsafe { Cf::owned(CGEventCreateKeyboardEvent(std::ptr::null(), code, down)) }
            .ok_or("could not create a key event")?;
        unsafe {
            CGEventSetFlags(event.raw(), flags);
            if let Some(text) = text {
                CGEventKeyboardSetUnicodeString(event.raw(), text.len(), text.as_ptr());
            }
        }
        authenticate(pid, &event);
        post(pid, &event);
        pause(4);
    }
    Ok(())
}

pub fn press_keys(pid: i32, chord: Chord) -> Result<(), String> {
    key(pid, chord.key, chord.flags, None)
}

/// Run `work` on the main thread, where the app loop runs. None if that thread is busy too long.
fn on_main<T: Send + 'static>(work: fn() -> T) -> Option<T> {
    type Job<T> = (fn() -> T, mpsc::Sender<T>);
    extern "C" fn run<T>(job: *mut c_void) {
        // SAFETY: `job` is the box leaked below, and the queue runs it once.
        let (work, done) = *unsafe { Box::from_raw(job.cast::<Job<T>>()) };
        let _ = done.send(work());
    }
    let (done, result) = mpsc::channel();
    let job: Box<Job<T>> = Box::new((work, done));
    unsafe { dispatch_async_f(&raw const _dispatch_main_q, Box::into_raw(job).cast(), run::<T>) };
    result.recv_timeout(Duration::from_secs(1)).ok()
}

/// The person's keyboard layout: the key and modifiers that type each character.
fn layout() -> HashMap<char, Chord> {
    // Input sources may only be read on the main thread.
    on_main(|| unsafe {
        let Some(source) = Cf::owned(TISCopyCurrentKeyboardLayoutInputSource()) else {
            return HashMap::new();
        };
        let data = TISGetInputSourceProperty(source.raw(), kTISPropertyUnicodeKeyLayoutData);
        if data.is_null() {
            return HashMap::new();
        }
        let (layout, keyboard) = (CFDataGetBytePtr(data).cast::<c_void>(), u32::from(LMGetKbdType()));
        let mut found = Vec::new();
        for flags in [0, keys::SHIFT, keys::OPTION, keys::SHIFT | keys::OPTION] {
            // The modifier bits of a layout are the event modifiers shifted right by 8.
            let modifiers = u32::from(flags & keys::SHIFT != 0) << 1 | u32::from(flags & keys::OPTION != 0) << 3;
            // The typing keys of ANSI, ISO and JIS keyboards, without the keypad.
            for key in (0..=50).chain([93, 94]) {
                let (mut dead, mut len, mut out) = (0u32, 0usize, [0u16; 4]);
                let status = UCKeyTranslate(layout, key, 0, modifiers, keyboard, 0, &raw mut dead, out.len(), &raw mut len, out.as_mut_ptr());
                // A dead key types nothing by itself.
                if status != 0 || dead != 0 || len == 0 || len > out.len() {
                    continue;
                }
                let mut chars = char::decode_utf16(out[..len].iter().copied());
                if let (Some(Ok(c)), None) = (chars.next(), chars.next()) {
                    found.push((Chord { flags, key }, c));
                }
            }
        }
        keys::layout_table(found)
    })
    .unwrap_or_default()
}

/// Type text into whatever holds the keyboard inside the app. With `soft_breaks` a new line is
/// Shift+Return, because Return alone sends the message in most web editors.
pub fn type_text(pid: impl Fn() -> Result<i32, String>, text: &str, soft_breaks: bool, typing: Typing) -> Result<(), String> {
    const RETURN: u16 = 36;
    const TAB: u16 = 48;
    if typing == Typing::Keys {
        let layout = layout();
        for stroke in keys::strokes(text, soft_breaks, |c| layout.get(&c).copied()) {
            let mut units = [0; 2];
            let len = stroke.text.map(|c| c.encode_utf16(&mut units).len());
            key(pid()?, stroke.key, stroke.flags, len.map(|n| &units[..n]))?;
        }
        return Ok(());
    }
    for (n, line) in text.replace("\r\n", "\n").split('\n').enumerate() {
        if n > 0 {
            key(pid()?, RETURN, if soft_breaks { keys::SHIFT } else { 0 }, None)?;
        }
        for (m, part) in line.split('\t').enumerate() {
            if m > 0 {
                key(pid()?, TAB, 0, None)?;
            }
            // One event carries at most 20 UTF-16 units; never split a character between two.
            let mut chunk: Vec<u16> = Vec::new();
            for c in part.chars() {
                if chunk.len() + c.len_utf16() > 20 {
                    key(pid()?, 0, 0, Some(&chunk))?;
                    chunk.clear();
                }
                chunk.extend_from_slice(c.encode_utf16(&mut [0; 2]));
            }
            if !chunk.is_empty() {
                key(pid()?, 0, 0, Some(&chunk))?;
            }
        }
    }
    Ok(())
}

/// Press one key per character, as lists do that jump to the option being spelled.
pub fn spell(pid: impl Fn() -> Result<i32, String>, text: &str) -> Result<(), String> {
    for c in text.to_lowercase().chars() {
        let code = keys::chord(&[c.to_string()]).map_or(0, |c| c.key);
        key(pid()?, code, 0, Some(c.encode_utf16(&mut [0; 2])))?;
    }
    Ok(())
}

/// Whether an app has asked the system to keep typed keys to itself, as password fields do.
pub fn secure() -> bool {
    unsafe { IsSecureEventInputEnabled() != 0 }
}

/// Whether the person clicked, or pressed a modifier as Command-Tab does, within `within`.
pub fn person_acted(within: Duration) -> bool {
    // Mouse buttons down and modifier changes, from the hardware only.
    [1, 3, 25, 12].into_iter().any(|kind| {
        let seconds = unsafe { CGEventSourceSecondsSinceLastEventType(1, kind) };
        (0.0..=within.as_secs_f64()).contains(&seconds)
    })
}

/// Time since the person last used a real mouse, trackpad or keyboard.
pub fn since_person() -> Duration {
    // Hardware state only: events this process posts do not count.
    let seconds = unsafe { CGEventSourceSecondsSinceLastEventType(1, u32::MAX) };
    Duration::try_from_secs_f64(seconds.max(0.0)).unwrap_or(Duration::MAX)
}
