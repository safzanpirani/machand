//! Mouse and key events posted to one app, so the person's pointer and front window stay put.

use super::ax::CGPoint;
use super::cf::{CFTypeRef, Cf};
use crate::keys::Chord;
use std::ffi::{c_char, c_void};
use std::sync::OnceLock;
use std::time::Duration;
use winhand_proto::protocol::MouseButton;

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventCreateMouseEvent(source: CFTypeRef, kind: u32, at: CGPoint, button: u32) -> CFTypeRef;
    fn CGEventCreateKeyboardEvent(source: CFTypeRef, key: u16, down: bool) -> CFTypeRef;
    fn CGEventCreateScrollWheelEvent2(source: CFTypeRef, units: u32, n: u32, dy: i32, dx: i32, dz: i32) -> CFTypeRef;
    fn CGEventSetIntegerValueField(event: CFTypeRef, field: u32, value: i64);
    fn CGEventSetFlags(event: CFTypeRef, flags: u64);
    fn CGEventSetLocation(event: CFTypeRef, at: CGPoint);
    fn CGEventKeyboardSetUnicodeString(event: CFTypeRef, len: usize, text: *const u16);
    fn CGEventPostToPid(pid: i32, event: CFTypeRef);
    fn CGEventSourceSecondsSinceLastEventType(state: i32, kind: u32) -> f64;
}

unsafe extern "C" {
    fn dlopen(path: *const c_char, mode: i32) -> *mut c_void;
    fn dlsym(handle: *mut c_void, name: *const c_char) -> *mut c_void;
}

type SetField = unsafe extern "C" fn(CFTypeRef, u32, i64);
type SetWindowLocation = unsafe extern "C" fn(CFTypeRef, CGPoint);

/// Two private window-server calls. Without them an event cannot name the window it is for.
fn window_calls() -> Result<(SetField, SetWindowLocation), String> {
    static CALLS: OnceLock<Option<(SetField, SetWindowLocation)>> = OnceLock::new();
    CALLS
        .get_or_init(|| unsafe {
            let lib = dlopen(c"/System/Library/PrivateFrameworks/SkyLight.framework/SkyLight".as_ptr(), 1);
            if lib.is_null() {
                return None;
            }
            let set = dlsym(lib, c"SLEventSetIntegerValueField".as_ptr());
            let at = dlsym(lib, c"CGEventSetWindowLocation".as_ptr());
            // SAFETY: these are the signatures of the two calls.
            (!set.is_null() && !at.is_null()).then(|| {
                (
                    std::mem::transmute::<*mut c_void, SetField>(set),
                    std::mem::transmute::<*mut c_void, SetWindowLocation>(at),
                )
            })
        })
        .ok_or_else(|| "this macOS version offers no way to send input to one window".into())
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

/// Click a point of a window without moving the pointer or raising the window.
pub fn click(spot: Spot, button: MouseButton, count: u8) -> Result<(), String> {
    let calls = window_calls()?;
    let (down, up, number) = match button {
        MouseButton::Left => (1, 2, 0),
        MouseButton::Right => (3, 4, 1),
        MouseButton::Middle => (25, 26, 2),
    };
    let post = |kind: u32, clicks: i64| -> Result<(), String> {
        let event = unsafe { Cf::owned(CGEventCreateMouseEvent(std::ptr::null(), kind, spot.screen, number)) }
            .ok_or("could not create a mouse event")?;
        unsafe {
            CGEventSetIntegerValueField(event.raw(), 1, clicks);
            // The subtype that marks an event as aimed at a window.
            calls.0(event.raw(), 7, 3);
        }
        spot.address(&event, calls);
        unsafe { CGEventPostToPid(spot.pid, event.raw()) };
        Ok(())
    };
    post(5, 0)?;
    pause(15);
    for n in 1..=i64::from(count.clamp(1, 3)) {
        post(down, n)?;
        pause(20);
        post(up, n)?;
        pause(20);
    }
    Ok(())
}

/// Scroll by lines at a point: positive `dy` goes up, positive `dx` goes left.
pub fn scroll(spot: Spot, dx: i32, dy: i32) -> Result<(), String> {
    let calls = window_calls()?;
    let event = unsafe { Cf::owned(CGEventCreateScrollWheelEvent2(std::ptr::null(), 1, 2, dy, dx, 0)) }
        .ok_or("could not create a scroll event")?;
    unsafe { CGEventSetLocation(event.raw(), spot.screen) };
    spot.address(&event, calls);
    unsafe { CGEventPostToPid(spot.pid, event.raw()) };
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
            CGEventPostToPid(pid, event.raw());
        }
        pause(4);
    }
    Ok(())
}

pub fn press_keys(pid: i32, chord: Chord) -> Result<(), String> {
    key(pid, chord.key, chord.flags, None)
}

/// Type text into whatever holds the keyboard inside the app.
pub fn type_text(pid: i32, text: &str) -> Result<(), String> {
    const RETURN: u16 = 36;
    const TAB: u16 = 48;
    for (n, line) in text.replace("\r\n", "\n").split('\n').enumerate() {
        if n > 0 {
            key(pid, RETURN, 0, None)?;
        }
        for (m, part) in line.split('\t').enumerate() {
            if m > 0 {
                key(pid, TAB, 0, None)?;
            }
            // One event carries at most 20 UTF-16 units; never split a character between two.
            let mut chunk: Vec<u16> = Vec::new();
            for c in part.chars() {
                if chunk.len() + c.len_utf16() > 20 {
                    key(pid, 0, 0, Some(&chunk))?;
                    chunk.clear();
                }
                chunk.extend_from_slice(c.encode_utf16(&mut [0; 2]));
            }
            if !chunk.is_empty() {
                key(pid, 0, 0, Some(&chunk))?;
            }
        }
    }
    Ok(())
}

/// Time since the person last used a real mouse, trackpad or keyboard.
pub fn since_person() -> Duration {
    // Hardware state only: events this process posts do not count.
    let seconds = unsafe { CGEventSourceSecondsSinceLastEventType(1, u32::MAX) };
    Duration::try_from_secs_f64(seconds.max(0.0)).unwrap_or(Duration::MAX)
}
