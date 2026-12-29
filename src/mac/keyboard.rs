//! Keeps the person's keyboard where it is while an app behind theirs opens a menu or drags an item.
//!
//! AppKit then takes the keyboard for itself, also in an app that is not active, and the person's window stops hearing
//! keys until the menu or the drag ends. The window server tells the app that loses it with an event of its own. A
//! listener on that app drops the event, so its window never gives up, and the keyboard is given back at once.
//! The way to do this was learned from Cua Driver (MIT).

use super::input;
use super::screen;
use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::mpsc;
use std::time::{Duration, Instant};

type Callback = extern "C" fn(*mut c_void, u32, *mut c_void, *mut c_void) -> *mut c_void;

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn CGEventTapCreateForPid(pid: i32, place: u32, options: u32, events: u64, heard: Callback, info: *mut c_void) -> *mut c_void;
    fn CGEventTapEnable(tap: *mut c_void, enable: bool);
    fn CGEventGetIntegerValueField(event: *mut c_void, field: u32) -> i64;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFMachPortCreateRunLoopSource(allocator: *const c_void, port: *mut c_void, order: isize) -> *mut c_void;
    fn CFMachPortInvalidate(port: *mut c_void);
    fn CFRunLoopGetCurrent() -> *mut c_void;
    fn CFRunLoopAddSource(run_loop: *mut c_void, source: *mut c_void, mode: *const c_void);
    fn CFRunLoopRunInMode(mode: *const c_void, seconds: f64, once: u8) -> i32;
    fn CFRelease(object: *const c_void);
    static kCFRunLoopDefaultMode: *const c_void;
}

/// The window server's notices about the keyboard are events of this type.
const NOTICE: u32 = 21;
/// Their kind, and the kind that says "you lost it".
const KIND: u32 = 64;
const LOST: i64 = 0x4000;
/// What a tap hears when it was switched off, for being slow or by the person's input.
const SWITCHED_OFF: u32 = 0xFFFF_FFFE;
/// The process that took it.
const TAKER: u32 = 73;

struct Heard {
    /// The app that is used behind the person's.
    used: i32,
    /// For a menu, not for a drag.
    menu: bool,
    /// It took the keyboard, and that is not put right yet.
    taken: AtomicBool,
    /// While the keyboard is taken for a moment to learn a number, the used app must not hear of it: its menu would close.
    asking: AtomicBool,
    /// The system switched a tap off, as it does with one that answered late.
    off: AtomicBool,
}

struct Tap {
    port: *mut c_void,
    source: *mut c_void,
    info: *mut (Arc<Heard>, bool),
}

impl Tap {
    /// Listen to the notices of `pid`: the person's app, or else the used one.
    fn new(pid: i32, persons: bool, heard: &Arc<Heard>) -> Option<Self> {
        let info = Box::into_raw(Box::new((heard.clone(), persons)));
        // SAFETY: the box lives until the tap is gone, and both are used on this thread only.
        unsafe {
            let port = CGEventTapCreateForPid(pid, 0, 0, 1 << NOTICE, notice, info.cast());
            if port.is_null() {
                drop(Box::from_raw(info));
                return None;
            }
            let source = CFMachPortCreateRunLoopSource(std::ptr::null(), port, 0);
            // The port is dead already when the app quit in between.
            if source.is_null() {
                CFMachPortInvalidate(port);
                CFRelease(port);
                drop(Box::from_raw(info));
                return None;
            }
            CFRunLoopAddSource(CFRunLoopGetCurrent(), source, kCFRunLoopDefaultMode);
            CGEventTapEnable(port, true);
            Some(Self { port, source, info })
        }
    }
}

impl Drop for Tap {
    fn drop(&mut self) {
        // SAFETY: made in `new`, and nothing hears the tap once its port is invalid.
        unsafe {
            CFMachPortInvalidate(self.port);
            CFRelease(self.source);
            CFRelease(self.port);
            drop(Box::from_raw(self.info));
        }
    }
}

extern "C" fn notice(_: *mut c_void, kind: u32, event: *mut c_void, info: *mut c_void) -> *mut c_void {
    // SAFETY: `info` is the box of the tap that calls.
    let (heard, persons) = unsafe { &*info.cast::<(Arc<Heard>, bool)>() };
    let field = |f| unsafe { CGEventGetIntegerValueField(event, f) };
    if kind >= SWITCHED_OFF {
        heard.off.store(true, SeqCst);
        return event;
    }
    if kind != NOTICE || field(KIND) != LOST {
        return event;
    }
    let taker = field(TAKER);
    let drop_it = if *persons {
        let used = taker == i64::from(heard.used);
        if used {
            heard.taken.store(true, SeqCst);
        }
        used || heard.asking.load(SeqCst) && taker == i64::from(std::process::id())
    } else {
        heard.asking.load(SeqCst) && taker == i64::from(std::process::id())
    };
    if drop_it { std::ptr::null_mut() } else { event }
}

/// While this lives, and shortly after it, `used` cannot keep the keyboard of the app in front.
pub struct Keep {
    stop: Arc<AtomicBool>,
}

/// A drag or a menu may take the keyboard, and tell of its end, a little late.
const LINGER: Duration = Duration::from_millis(500);

impl Keep {
    /// None when `used` is in front itself, or when this macOS version offers no way.
    pub fn from(used: i32, menu: bool) -> Option<Self> {
        let front = screen::front_pid().filter(|front| *front != used)?;
        if !input::can_give_back() {
            return None;
        }
        let keep = Self { stop: Arc::new(AtomicBool::new(false)) };
        let stop = keep.stop.clone();
        let (ready, is_ready) = mpsc::channel();
        std::thread::spawn(move || {
            let heard = Arc::new(Heard { used, menu, taken: AtomicBool::new(false), asking: AtomicBool::new(false), off: AtomicBool::new(false) });
            let taps = (Tap::new(front, true, &heard), Tap::new(used, false, &heard));
            let _ = ready.send(taps.0.is_some());
            let Some(persons) = &taps.0 else { return };
            // In front, the used app has the keyboard by right: the person went there, or gets the front back first.
            let is_taken = || heard.taken.load(SeqCst) && screen::front_pid() != Some(used);
            let mut end = None;
            while end.is_none_or(|end| Instant::now() < end) {
                if end.is_none() && stop.load(SeqCst) {
                    end = Some(Instant::now() + LINGER);
                }
                if heard.off.swap(false, SeqCst) {
                    // SAFETY: the ports live as long as the taps.
                    [Some(persons), taps.1.as_ref()].into_iter().flatten().for_each(|tap| unsafe { CGEventTapEnable(tap.port, true) });
                }
                if !is_taken() {
                    listen(50);
                }
                if is_taken() {
                    heard.taken.store(false, SeqCst);
                    give_back(&heard);
                }
            }
        });
        // One that starts too late must not go on dropping notices, so `keep` stops it as it goes out of scope.
        is_ready.recv_timeout(Duration::from_millis(300)).unwrap_or(false).then_some(keep)
    }
}

impl Drop for Keep {
    fn drop(&mut self) {
        self.stop.store(true, SeqCst);
    }
}

/// Let the taps of this thread hear for so many milliseconds, or until something came.
fn listen(ms: u32) {
    // SAFETY: the mode is a constant of the system.
    let why = unsafe { CFRunLoopRunInMode(kCFRunLoopDefaultMode, f64::from(ms) / 1_000.0, 1) };
    // The app behind a tap quit, and there is nothing left to wait for.
    if why == 1 {
        std::thread::sleep(Duration::from_millis(ms.into()));
    }
}

fn listen_until(until: Instant, done: impl Fn() -> bool) {
    while Instant::now() < until && !done() {
        listen(5);
    }
}

/// The used app took the keyboard, and the person's app has not heard of it.
fn give_back(heard: &Heard) {
    if heard.menu {
        // One that loses the keyboard before it shows comes up over the person's window.
        let shows = || screen::windows(false).iter().any(|w| w.pid == heard.used && w.layer >= 101);
        listen_until(Instant::now() + Duration::from_millis(60), shows);
    }
    heard.asking.store(true, SeqCst);
    input::give_back_keyboard();
    // The notices of the question itself are still on their way.
    listen_until(Instant::now() + Duration::from_millis(150), || heard.taken.load(SeqCst));
    // Taken again, it is asked for again, and the old notices must not get through until then.
    heard.asking.store(heard.taken.load(SeqCst), SeqCst);
}
