//! Windows, displays, running apps and window images.

use super::cf::{CFTypeRef, Cf};
use block2::RcBlock;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyClass, AnyObject};
use objc2::{Encode, Encoding, class, msg_send, sel};
use std::ffi::{c_char, c_void};
use std::sync::{Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};
use winhand_proto::geometry::{DisplayInfo, Rect, VirtualDesktop};

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct CGPair {
    pub a: f64,
    pub b: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct CGRect {
    pub origin: CGPair,
    pub size: CGPair,
}

// SAFETY: the same layout as CGRect in CoreGraphics.
unsafe impl Encode for CGRect {
    const ENCODING: Encoding = Encoding::Struct(
        "CGRect",
        &[
            Encoding::Struct("CGPoint", &[f64::ENCODING, f64::ENCODING]),
            Encoding::Struct("CGSize", &[f64::ENCODING, f64::ENCODING]),
        ],
    );
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGWindowListCopyWindowInfo(options: u32, relative_to: u32) -> CFTypeRef;
    fn CGPreflightScreenCaptureAccess() -> bool;
    fn CGRequestScreenCaptureAccess() -> bool;
    fn CGGetActiveDisplayList(max: u32, out: *mut u32, count: *mut u32) -> i32;
    fn CGDisplayBounds(id: u32) -> CGRect;
    fn CGMainDisplayID() -> u32;
    fn CGDisplayIsAsleep(id: u32) -> u32;
    fn CGSessionCopyCurrentDictionary() -> CFTypeRef;
    fn CGImageGetWidth(image: CFTypeRef) -> usize;
    fn CGImageGetHeight(image: CFTypeRef) -> usize;
    fn CGColorSpaceCreateDeviceRGB() -> CFTypeRef;
    fn CGBitmapContextCreate(
        data: *mut c_void,
        width: usize,
        height: usize,
        bits: usize,
        row: usize,
        space: CFTypeRef,
        info: u32,
    ) -> CFTypeRef;
    fn CGContextDrawImage(context: CFTypeRef, rect: CGRect, image: CFTypeRef);
    fn CGBitmapContextCreateImage(context: CFTypeRef) -> CFTypeRef;
}
unsafe extern "C" {
    fn dlsym(handle: *mut c_void, name: *const c_char) -> *mut c_void;
    fn proc_pidpath(pid: i32, buffer: *mut c_void, size: u32) -> i32;
}
#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOPMAssertionDeclareUserActivity(name: CFTypeRef, kind: i32, id: *mut u32) -> i32;
}
#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {}
#[link(name = "ScreenCaptureKit", kind = "framework")]
unsafe extern "C" {}

/// One window as the window server lists it.
#[derive(Debug, Clone)]
pub struct Win {
    pub id: u32,
    pub pid: i32,
    pub app: String,
    pub title: String,
    pub rect: Rect,
    pub layer: i64,
    pub on_screen: bool,
}

impl Win {
    /// A window of an app, as opposed to menus, panels above everything and helper windows without an area.
    pub fn ordinary(&self) -> bool {
        self.layer == 0 && self.rect.width > 1 && self.rect.height > 1
    }
}

/// Windows from front to back; with `all`, also hidden, minimized and other-Space ones.
pub fn windows(all: bool) -> Vec<Win> {
    list(u32::from(!all) | 16, 0)
}

/// The windows on the screen that are above this one. For a window that is not on the screen the system names all of them.
pub fn above(window: u32) -> Vec<Win> {
    list(2 | 16, window)
}

fn list(options: u32, window: u32) -> Vec<Win> {
    let Some(list) = (unsafe { Cf::owned(CGWindowListCopyWindowInfo(options, window)) }) else {
        return Vec::new();
    };
    list.as_array()
        .unwrap_or_default()
        .iter()
        .filter_map(|w| {
            let num = |key: &str| w.get(key).and_then(|v| v.as_i64());
            let bounds = w.get("kCGWindowBounds")?;
            let side = |key: &str| bounds.get(key).and_then(|v| v.as_f64()).map(|v| v.round() as i32);
            if w.get("kCGWindowAlpha").and_then(|v| v.as_f64()) == Some(0.0) {
                return None;
            }
            Some(Win {
                id: u32::try_from(num("kCGWindowNumber")?).ok()?,
                pid: i32::try_from(num("kCGWindowOwnerPID")?).ok()?,
                app: w.get("kCGWindowOwnerName").and_then(|v| v.as_string()).unwrap_or_default(),
                title: w.get("kCGWindowName").and_then(|v| v.as_string()).unwrap_or_default(),
                rect: Rect::new(side("X")?, side("Y")?, side("Width")?, side("Height")?),
                layer: num("kCGWindowLayer").unwrap_or(0),
                on_screen: w.get("kCGWindowIsOnscreen").and_then(|v| v.as_bool()) == Some(true),
            })
        })
        .collect()
}

pub fn window(id: u32) -> Option<Win> {
    windows(true).into_iter().find(|w| w.id == id)
}

/// Whether a process draws views inside the windows of other apps, as the one for file panels does. Its program says so;
/// a window title or display name would not.
pub fn view_service(pid: i32) -> bool {
    let mut path = [0u8; 4096];
    // SAFETY: the buffer is writable for the length passed, including the terminating zero.
    let len = unsafe { proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32) };
    let path = std::ffi::CStr::from_bytes_until_nul(&path).ok().and_then(|path| path.to_str().ok());
    len > 0 && path.is_some_and(crate::roles::is_view_service)
}

pub fn can_record() -> bool {
    unsafe { CGPreflightScreenCaptureAccess() }
}

pub fn request_recording() -> bool {
    unsafe { CGRequestScreenCaptureAccess() }
}

pub fn locked() -> bool {
    let Some(session) = (unsafe { Cf::owned(CGSessionCopyCurrentDictionary()) }) else {
        return true;
    };
    session.get("CGSSessionScreenIsLocked").and_then(|v| v.as_bool()) == Some(true)
}

/// Wake a sleeping display. macOS reports the session as locked while the display sleeps, even
/// when waking needs no password, and often for half a second after it. A Mac that does need one stays locked.
/// Tells whether there was anything to wait for.
pub fn wake(deadline: Instant) -> bool {
    let asleep = || {
        let main = unsafe { CGMainDisplayID() };
        main != 0 && unsafe { CGDisplayIsAsleep(main) } != 0
    };
    let sleeps = asleep();
    if !sleeps && !locked() {
        return false;
    }
    let give_up = deadline.min(Instant::now() + Duration::from_millis(if sleeps { 3_000 } else { 2_000 }));
    if sleeps {
        // IOKit reuses or replaces the previous assertion ID. It expires with the display idle timer.
        static ACTIVITY: Mutex<u32> = Mutex::new(0);
        let mut id = ACTIVITY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let name = Cf::string("MacHand is using this Mac");
        if Instant::now() >= give_up || unsafe { IOPMAssertionDeclareUserActivity(name.raw(), 0, &mut *id) } != 0 {
            return true;
        }
    }
    // The display counts as awake a moment before the session counts as locked, so one good look is not enough.
    let mut calm = 0;
    while Instant::now() < give_up && calm < 4 {
        calm = if asleep() || locked() { 0 } else { calm + 1 };
        std::thread::sleep(Duration::from_millis(20).min(give_up.saturating_duration_since(Instant::now())));
    }
    true
}

pub fn displays() -> (VirtualDesktop, Vec<DisplayInfo>) {
    let (mut ids, mut count) = ([0u32; 16], 0u32);
    unsafe { CGGetActiveDisplayList(16, ids.as_mut_ptr(), &mut count) };
    let main = unsafe { CGMainDisplayID() };
    let list: Vec<DisplayInfo> = ids[..count as usize]
        .iter()
        .enumerate()
        .map(|(i, &id)| {
            let b = unsafe { CGDisplayBounds(id) };
            let bounds =
                Rect::new(b.origin.a as i32, b.origin.b as i32, b.size.a as i32, b.size.b as i32);
            DisplayInfo {
                index: i as u32,
                device_name: format!("display {id}"),
                is_primary: id == main,
                bounds,
                work_area: bounds,
                dpi_x: 72,
                dpi_y: 72,
                // Every coordinate this daemon takes or gives is in points.
                scale: 1.0,
                orientation_deg: 0,
            }
        })
        .collect();
    let left = list.iter().map(|d| d.bounds.x).min().unwrap_or(0);
    let top = list.iter().map(|d| d.bounds.y).min().unwrap_or(0);
    let right = list.iter().map(|d| d.bounds.right()).max().unwrap_or(0);
    let bottom = list.iter().map(|d| d.bounds.bottom()).max().unwrap_or(0);
    (VirtualDesktop::new(left, top, right - left, bottom - top), list)
}

/// What the menu bar and the Dock leave free on the display that holds the middle of `window`.
pub fn work_area(window: Rect) -> Rect {
    let displays = displays().1;
    let main = displays.iter().find(|d| d.is_primary).map_or(Rect::default(), |d| d.bounds);
    let whole = displays.iter().map(|d| d.bounds).find(|b| b.contains(window.center())).unwrap_or(main);
    // AppKit counts upwards from the lower edge of the main display.
    let flip = |r: CGRect| {
        let top = f64::from(main.height) - r.origin.b - r.size.b;
        Rect::new(r.origin.a as i32, top as i32, r.size.a as i32, r.size.b as i32)
    };
    let free = autoreleasepool(|_| unsafe {
        let screens: Retained<AnyObject> = msg_send![class!(NSScreen), screens];
        let n: usize = msg_send![&*screens, count];
        (0..n).find_map(|i| {
            let screen: Retained<AnyObject> = msg_send![&*screens, objectAtIndex: i];
            let (frame, free): (CGRect, CGRect) = (msg_send![&*screen, frame], msg_send![&*screen, visibleFrame]);
            (flip(frame) == whole).then(|| flip(free))
        })
    });
    // AppKit may learn late or never of a display that changed while this process runs. The menu bar still
    // pushes a window down that is as large as the display.
    free.unwrap_or(whole)
}

fn workspace() -> Retained<AnyObject> {
    unsafe { msg_send![class!(NSWorkspace), sharedWorkspace] }
}

/// The app the person is using, asked from the system each time. NSWorkspace learns of a switch
/// through a notification, which a background process may get late or never.
pub fn front_pid() -> Option<i32> {
    type Front = unsafe extern "C" fn(*mut [u32; 2]) -> i32;
    type Pid = unsafe extern "C" fn(*const [u32; 2], *mut i32) -> i32;
    static CALLS: OnceLock<Option<(Front, Pid)>> = OnceLock::new();
    // Both are deprecated, so they are looked up instead of linked.
    let calls = CALLS.get_or_init(|| unsafe {
        let everywhere = std::ptr::without_provenance_mut(usize::MAX - 1);
        let (front, pid) = (dlsym(everywhere, c"GetFrontProcess".as_ptr()), dlsym(everywhere, c"GetProcessPID".as_ptr()));
        // SAFETY: these are the signatures of the two calls.
        (!front.is_null() && !pid.is_null())
            .then(|| (std::mem::transmute::<*mut c_void, Front>(front), std::mem::transmute::<*mut c_void, Pid>(pid)))
    });
    if let Some((front, process)) = calls {
        let (mut serial, mut pid) = ([0u32; 2], 0);
        if unsafe { front(&raw mut serial) == 0 && process(&raw const serial, &raw mut pid) == 0 } && pid > 0 {
            return Some(pid);
        }
    }
    autoreleasepool(|_| {
        let app: Option<Retained<AnyObject>> = unsafe { msg_send![&*workspace(), frontmostApplication] };
        app.map(|a| unsafe { msg_send![&*a, processIdentifier] })
    })
}

/// Bring an app to the front.
pub fn activate(pid: i32) -> bool {
    autoreleasepool(|_| {
        let app: Option<Retained<AnyObject>> = unsafe {
            msg_send![class!(NSRunningApplication), runningApplicationWithProcessIdentifier: pid]
        };
        // NSApplicationActivateIgnoringOtherApps
        app.is_some_and(|a| unsafe { msg_send![&*a, activateWithOptions: 2usize] })
    })
}

/// Match new file/URL windows to the default handler, not the first unrelated window to appear.
pub fn handler(path: &str) -> Option<Cf> {
    autoreleasepool(|_| unsafe {
        let text = Cf::string(path);
        let name = text.raw().cast::<AnyObject>();
        let url: Option<Retained<AnyObject>> = if !path.starts_with('/') && path.contains(':') {
            msg_send![class!(NSURL), URLWithString: name]
        } else {
            msg_send![class!(NSURL), fileURLWithPath: name]
        };
        let application: Option<Retained<AnyObject>> = msg_send![&*workspace(), URLForApplicationToOpenURL: &*url?];
        Cf::borrowed(Retained::as_ptr(&application?).cast())
    })
}

pub fn bundle_url(pid: i32) -> Option<Cf> {
    autoreleasepool(|_| unsafe {
        let app: Option<Retained<AnyObject>> = msg_send![class!(NSRunningApplication), runningApplicationWithProcessIdentifier: pid];
        let url: Option<Retained<AnyObject>> = msg_send![&*app?, bundleURL];
        Cf::borrowed(Retained::as_ptr(&url?).cast())
    })
}

/// The folder of the app a process runs from.
pub fn bundle_path(pid: i32) -> Option<std::path::PathBuf> {
    autoreleasepool(|_| unsafe {
        let app: Option<Retained<AnyObject>> = msg_send![class!(NSRunningApplication), runningApplicationWithProcessIdentifier: pid];
        let url: Option<Retained<AnyObject>> = msg_send![&*app?, bundleURL];
        let path: Option<Retained<AnyObject>> = msg_send![&*url?, path];
        Cf::borrowed(Retained::as_ptr(&path?).cast())?.as_string().map(Into::into)
    })
}

/// The file name of the app a process runs from, such as "Safari.app". Unlike the name of the process it is not translated.
pub fn bundle_name(pid: i32) -> Option<String> {
    autoreleasepool(|_| unsafe {
        let app: Option<Retained<AnyObject>> = msg_send![class!(NSRunningApplication), runningApplicationWithProcessIdentifier: pid];
        let url: Option<Retained<AnyObject>> = msg_send![&*app?, bundleURL];
        let name: Option<Retained<AnyObject>> = msg_send![&*url?, lastPathComponent];
        Cf::borrowed(Retained::as_ptr(&name?).cast())?.as_string()
    })
}

/// Running apps without a Dock icon: the ones that may live in the menu bar only.
pub const ACCESSORY: isize = 1;
/// Running apps with a Dock icon and menus of their own.
pub const REGULAR: isize = 0;

pub fn apps(wanted: isize) -> Vec<(i32, String)> {
    autoreleasepool(|_| {
        let apps: Retained<AnyObject> = unsafe { msg_send![&*workspace(), runningApplications] };
        let n: usize = unsafe { msg_send![&*apps, count] };
        (0..n)
            .filter_map(|i| {
                let app: Retained<AnyObject> = unsafe { msg_send![&*apps, objectAtIndex: i] };
                let policy: isize = unsafe { msg_send![&*app, activationPolicy] };
                let name: Option<Retained<AnyObject>> = unsafe { msg_send![&*app, localizedName] };
                let pid: i32 = unsafe { msg_send![&*app, processIdentifier] };
                let name = unsafe { Cf::borrowed(Retained::as_ptr(&name?).cast()) }?.as_string()?;
                (policy == wanted).then_some((pid, name))
            })
            .collect()
    })
}

/// A window image as tightly packed RGBA rows.
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Longest image side; larger windows are scaled down by the system while capturing.
const MAX_SIDE: f64 = 2560.0;
const CAPTURE_WAIT: Duration = Duration::from_secs(4);

pub(super) fn error_text(error: *mut AnyObject) -> String {
    if error.is_null() {
        return "no image was returned".into();
    }
    let text: Option<Retained<AnyObject>> = unsafe { msg_send![error, localizedDescription] };
    text.and_then(|t| unsafe { Cf::borrowed(Retained::as_ptr(&t).cast()) })
        .and_then(|t| t.as_string())
        .unwrap_or_else(|| "unknown error".into())
}

/// Capture one window through ScreenCaptureKit, whatever covers it. `alone`: without the dialogs that hang on it.
pub fn capture(id: u32, alone: bool) -> Result<Image, String> {
    struct Shared(Retained<AnyObject>);
    // SAFETY: ScreenCaptureKit content objects are immutable once delivered.
    unsafe impl Send for Shared {}

    let (tx, rx) = mpsc::channel::<Result<Shared, String>>();
    let got_content = RcBlock::new(move |content: *mut AnyObject, error: *mut AnyObject| {
        let content = unsafe { Retained::retain(content) };
        let _ = tx.send(content.map(Shared).ok_or_else(|| error_text(error)));
    });
    unsafe {
        let _: () = msg_send![
            class!(SCShareableContent),
            getShareableContentExcludingDesktopWindows: false,
            onScreenWindowsOnly: false,
            completionHandler: &*got_content
        ];
    }
    let content = rx.recv_timeout(CAPTURE_WAIT).map_err(|_| "listing windows for capture timed out")??;
    let content = content.0;

    let (tx, rx) = mpsc::channel::<Result<Cf, String>>();
    let got_image = RcBlock::new(move |image: *mut c_void, error: *mut AnyObject| {
        let image = unsafe { Cf::borrowed(image.cast_const()) };
        let _ = tx.send(image.ok_or_else(|| error_text(error)));
    });
    autoreleasepool(|_| -> Result<(), String> {
        let windows: Retained<AnyObject> = unsafe { msg_send![&*content, windows] };
        let n: usize = unsafe { msg_send![&*windows, count] };
        let window = (0..n)
            .map(|i| -> Retained<AnyObject> { unsafe { msg_send![&*windows, objectAtIndex: i] } })
            .find(|w| {
                let wid: u32 = unsafe { msg_send![&**w, windowID] };
                wid == id
            })
            .ok_or("the window cannot be captured (it may be minimized or closed)")?;
        unsafe {
            let raw: *mut AnyObject = msg_send![class!(SCContentFilter), alloc];
            let raw: *mut AnyObject = msg_send![raw, initWithDesktopIndependentWindow: &*window];
            let filter = Retained::from_raw(raw).ok_or("no capture filter for the window")?;
            let rect: CGRect = msg_send![&*filter, contentRect];
            let scale: f32 = msg_send![&*filter, pointPixelScale];
            let (w, h) = (rect.size.a * f64::from(scale), rect.size.b * f64::from(scale));
            if w < 1.0 || h < 1.0 {
                return Err("the window has no size".into());
            }
            let fit = (MAX_SIDE / w.max(h)).min(1.0);
            let raw: *mut AnyObject = msg_send![class!(SCStreamConfiguration), new];
            let config = Retained::from_raw(raw).ok_or("no capture configuration")?;
            let _: () = msg_send![&*config, setWidth: (w * fit).round() as usize];
            let _: () = msg_send![&*config, setHeight: (h * fit).round() as usize];
            let _: () = msg_send![&*config, setShowsCursor: false];
            let _: () = msg_send![&*config, setIgnoreShadowsSingleWindow: true];
            // Since macOS 14.2.
            if alone && msg_send![&*config, respondsToSelector: sel!(setIncludeChildWindows:)] {
                let _: () = msg_send![&*config, setIncludeChildWindows: false];
            }
            let _: () = msg_send![
                AnyClass::get(c"SCScreenshotManager").ok_or("screenshots need macOS 14")?,
                captureImageWithFilter: &*filter,
                configuration: &*config,
                completionHandler: &*got_image
            ];
        }
        Ok(())
    })?;
    let image = rx.recv_timeout(CAPTURE_WAIT).map_err(|_| "the capture timed out")??;
    rgba(&image)
}

/// An image of our own as the system's kind.
pub(super) fn cg_image(width: u32, height: u32, rgba: &mut [u8]) -> Result<Cf, String> {
    let (width, height) = (width as usize, height as usize);
    let space = unsafe { Cf::owned(CGColorSpaceCreateDeviceRGB()) }.ok_or("no colour space")?;
    let context = unsafe {
        Cf::owned(CGBitmapContextCreate(rgba.as_mut_ptr().cast(), width, height, 8, width * 4, space.raw(), 5 | (4 << 12)))
    }
    .ok_or("no bitmap for the image")?;
    // The image has a copy of the pixels.
    unsafe { Cf::owned(CGBitmapContextCreateImage(context.raw())) }.ok_or_else(|| "no image of the bitmap".to_string())
}

fn rgba(image: &Cf) -> Result<Image, String> {
    let (width, height) = unsafe { (CGImageGetWidth(image.raw()), CGImageGetHeight(image.raw())) };
    let mut data = vec![0u8; width * height * 4];
    let space = unsafe { Cf::owned(CGColorSpaceCreateDeviceRGB()) }.ok_or("no colour space")?;
    // kCGImageAlphaNoneSkipLast with big-endian words: bytes in R, G, B, x order.
    let context = unsafe {
        Cf::owned(CGBitmapContextCreate(
            data.as_mut_ptr().cast(),
            width,
            height,
            8,
            width * 4,
            space.raw(),
            5 | (4 << 12),
        ))
    }
    .ok_or("no bitmap for the image")?;
    let all = CGRect { origin: CGPair::default(), size: CGPair { a: width as f64, b: height as f64 } };
    unsafe { CGContextDrawImage(context.raw(), all, image.raw()) };
    drop(context);
    Ok(Image { width: width as u32, height: height as u32, rgba: data })
}

/// Run the app's main loop. The system's calls for apps and keyboard layouts need it.
pub fn run_app() -> ! {
    unsafe {
        let app: Retained<AnyObject> = msg_send![class!(NSApplication), sharedApplication];
        // NSApplicationActivationPolicyAccessory: no Dock icon, never in front.
        let _: bool = msg_send![&*app, setActivationPolicy: 1isize];
        let _: () = msg_send![&*app, run];
    }
    std::process::exit(0)
}
