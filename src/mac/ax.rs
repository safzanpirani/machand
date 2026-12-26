//! Accessibility elements: batched reads, actions and notifications.

use super::cf::{CFTypeRef, Cf};
use std::cell::Cell;
use std::ffi::c_void;
use std::sync::LazyLock;
use std::time::{Duration, Instant};
use winhand_proto::geometry::Rect;

type AXError = i32;
type AXObserverRef = *const c_void;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct CGPoint {
    pub x: f64,
    pub y: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct CGSize {
    pub width: f64,
    pub height: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CFRange {
    location: isize,
    length: isize,
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> bool;
    fn AXIsProcessTrustedWithOptions(options: CFTypeRef) -> bool;
    fn AXUIElementCreateApplication(pid: i32) -> CFTypeRef;
    fn AXUIElementCreateSystemWide() -> CFTypeRef;
    fn AXUIElementGetTypeID() -> usize;
    fn AXUIElementCopyAttributeValue(el: CFTypeRef, name: CFTypeRef, out: *mut CFTypeRef) -> AXError;
    fn AXUIElementCopyMultipleAttributeValues(
        el: CFTypeRef,
        names: CFTypeRef,
        options: u32,
        out: *mut CFTypeRef,
    ) -> AXError;
    fn AXUIElementSetAttributeValue(el: CFTypeRef, name: CFTypeRef, value: CFTypeRef) -> AXError;
    fn AXUIElementIsAttributeSettable(el: CFTypeRef, name: CFTypeRef, out: *mut u8) -> AXError;
    fn AXUIElementCopyActionNames(el: CFTypeRef, out: *mut CFTypeRef) -> AXError;
    fn AXUIElementCopyAttributeNames(el: CFTypeRef, out: *mut CFTypeRef) -> AXError;
    fn AXUIElementPerformAction(el: CFTypeRef, name: CFTypeRef) -> AXError;
    fn AXUIElementCopyElementAtPosition(app: CFTypeRef, x: f32, y: f32, out: *mut CFTypeRef) -> AXError;
    fn AXUIElementGetPid(el: CFTypeRef, out: *mut i32) -> AXError;
    fn AXUIElementSetMessagingTimeout(el: CFTypeRef, seconds: f32) -> AXError;
    fn AXValueGetTypeID() -> usize;
    fn AXValueGetValue(v: CFTypeRef, kind: u32, out: *mut c_void) -> bool;
    fn AXValueCreate(kind: u32, value: *const c_void) -> CFTypeRef;
    // Private, and the only link between an accessibility window and its window number.
    fn _AXUIElementGetWindow(el: CFTypeRef, out: *mut u32) -> AXError;

    fn AXObserverCreate(
        pid: i32,
        callback: extern "C" fn(AXObserverRef, CFTypeRef, CFTypeRef, *mut c_void),
        out: *mut AXObserverRef,
    ) -> AXError;
    fn AXObserverAddNotification(o: AXObserverRef, el: CFTypeRef, name: CFTypeRef, ctx: *mut c_void) -> AXError;
    fn AXObserverGetRunLoopSource(o: AXObserverRef) -> CFTypeRef;
    fn CFRunLoopGetCurrent() -> CFTypeRef;
    fn CFRunLoopAddSource(rl: CFTypeRef, source: CFTypeRef, mode: CFTypeRef);
    fn CFRunLoopRemoveSource(rl: CFTypeRef, source: CFTypeRef, mode: CFTypeRef);
    fn CFRunLoopRunInMode(mode: CFTypeRef, seconds: f64, return_after_source: bool) -> i32;
    fn CFDictionaryCreate(
        alloc: CFTypeRef,
        keys: *const CFTypeRef,
        values: *const CFTypeRef,
        n: isize,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> CFTypeRef;
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;
    static kCFRunLoopDefaultMode: CFTypeRef;
}

const VALUE_POINT: u32 = 1;
const VALUE_SIZE: u32 = 2;
const VALUE_RANGE: u32 = 4;
const VALUE_ERROR: u32 = 5;
/// kAXErrorNoValue and kAXErrorAttributeUnsupported: the element has nothing there, which is an answer.
const NO_VALUE: i32 = -25212;
const NO_ATTRIBUTE: i32 = -25205;

/// Why an accessibility call failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AxFailure {
    /// The element no longer exists.
    Gone,
    /// The app did not answer in time. After a press this means the outcome is unknown.
    NoAnswer,
    /// The element has no such attribute or action.
    Unsupported,
    Other(i32),
}

impl std::fmt::Display for AxFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Gone => f.write_str("the control no longer exists"),
            Self::NoAnswer => f.write_str("the app did not answer in time"),
            Self::Unsupported => f.write_str("the control does not support it"),
            Self::Other(code) => write!(f, "accessibility error {code}"),
        }
    }
}

fn check(code: AXError) -> Result<(), AxFailure> {
    match code {
        0 => Ok(()),
        -25202 => Err(AxFailure::Gone),
        -25204 => Err(AxFailure::NoAnswer),
        -25205 | -25206 | -25208 | -25212 => Err(AxFailure::Unsupported),
        other => Err(AxFailure::Other(other)),
    }
}

/// Everything a listing needs about one element, read in one round trip to its app.
#[derive(Default)]
pub struct Fields {
    pub role: String,
    pub subrole: String,
    /// Whether the element said what its subrole is, or that it has none.
    pub judged: bool,
    pub title: String,
    pub description: String,
    pub value: Option<Cf>,
    pub enabled: Option<bool>,
    pub focused: bool,
    pub selected: Option<bool>,
    pub rect: Option<Rect>,
    pub children: Vec<Ax>,
    pub visible_rows: Option<Vec<Ax>>,
    pub identifier: Option<String>,
    pub placeholder: String,
    pub help: String,
    pub url: Option<String>,
    pub expanded: Option<bool>,
}

const FIELDS: [&str; 18] = [
    "AXRole",
    "AXSubrole",
    "AXTitle",
    "AXDescription",
    "AXValue",
    "AXEnabled",
    "AXFocused",
    "AXSelected",
    "AXPosition",
    "AXSize",
    "AXChildren",
    "AXVisibleRows",
    "AXIdentifier",
    "AXPlaceholderValue",
    "AXHelp",
    "AXURL",
    "AXExpanded",
    "AXDisclosing",
];
static FIELD_NAMES: LazyLock<Cf> =
    LazyLock::new(|| Cf::array(&FIELDS.iter().map(|f| Cf::string(f)).collect::<Vec<_>>()));

/// One accessibility element.
#[derive(Clone, PartialEq)]
pub struct Ax(Cf);

impl Ax {
    /// Only the system-wide element changes the default for child elements returned by AX.
    pub fn set_default_timeout() {
        if let Some(system) = unsafe { Cf::owned(AXUIElementCreateSystemWide()) } {
            Self(system).set_timeout(Duration::from_millis(1_500));
        }
    }

    pub fn app(pid: i32) -> Self {
        // SAFETY: the create call returns an owned element for any pid.
        Self(unsafe { Cf::owned(AXUIElementCreateApplication(pid)) }.expect("application element"))
    }

    pub fn trusted(prompt: bool) -> bool {
        if !prompt {
            return unsafe { AXIsProcessTrusted() };
        }
        let (key, yes) = (Cf::string("AXTrustedCheckOptionPrompt"), Cf::bool(true));
        unsafe {
            let options = Cf::owned(CFDictionaryCreate(
                std::ptr::null(),
                &key.raw(),
                &yes.raw(),
                1,
                &raw const kCFTypeDictionaryKeyCallBacks,
                &raw const kCFTypeDictionaryValueCallBacks,
            ));
            AXIsProcessTrustedWithOptions(options.as_ref().map_or(std::ptr::null(), Cf::raw))
        }
    }

    /// The longest any later call on this element may wait.
    pub fn set_timeout(&self, limit: Duration) {
        unsafe { AXUIElementSetMessagingTimeout(self.0.raw(), limit.as_secs_f32()) };
    }

    fn from_cf(cf: Cf) -> Option<Self> {
        (cf.type_id() == unsafe { AXUIElementGetTypeID() }).then_some(Self(cf))
    }

    /// A value that stays the same for this element while it exists.
    pub fn identity(&self) -> i32 {
        self.0.hash() as i32
    }

    pub fn pid(&self) -> Option<i32> {
        let mut pid = 0;
        (unsafe { AXUIElementGetPid(self.0.raw(), &mut pid) } == 0).then_some(pid)
    }

    /// The number of the window that holds this element.
    pub fn window_id(&self) -> Option<u32> {
        let mut id = 0;
        (unsafe { _AXUIElementGetWindow(self.0.raw(), &mut id) } == 0 && id != 0).then_some(id)
    }

    pub fn attr(&self, name: &str) -> Result<Cf, AxFailure> {
        let key = Cf::string(name);
        let mut out = std::ptr::null();
        check(unsafe { AXUIElementCopyAttributeValue(self.0.raw(), key.raw(), &mut out) })?;
        unsafe { Cf::owned(out) }.ok_or(AxFailure::Unsupported)
    }

    pub fn text(&self, name: &str) -> Option<String> {
        self.attr(name).ok()?.as_string()
    }

    pub fn flag(&self, name: &str) -> Option<bool> {
        self.attr(name).ok()?.as_bool()
    }

    pub fn element(&self, name: &str) -> Option<Ax> {
        Self::from_cf(self.attr(name).ok()?)
    }

    pub fn elements(&self, name: &str) -> Result<Vec<Ax>, AxFailure> {
        Ok(self.attr(name)?.as_array().unwrap_or_default().into_iter().filter_map(Self::from_cf).collect())
    }

    pub fn set(&self, name: &str, value: &Cf) -> Result<(), AxFailure> {
        let key = Cf::string(name);
        check(unsafe { AXUIElementSetAttributeValue(self.0.raw(), key.raw(), value.raw()) })
    }

    pub fn set_elements(&self, name: &str, elements: &[Ax]) -> Result<(), AxFailure> {
        self.set(name, &Cf::array(&elements.iter().map(|e| e.0.clone()).collect::<Vec<_>>()))
    }

    pub fn set_point(&self, name: &str, x: f64, y: f64) -> Result<(), AxFailure> {
        let point = CGPoint { x, y };
        self.set_struct(name, VALUE_POINT, (&raw const point).cast())
    }

    pub fn set_size(&self, name: &str, width: f64, height: f64) -> Result<(), AxFailure> {
        let size = CGSize { width, height };
        self.set_struct(name, VALUE_SIZE, (&raw const size).cast())
    }

    /// Put the caret at `location` (in UTF-16 units) with nothing selected.
    pub fn set_caret(&self, location: usize) -> Result<(), AxFailure> {
        self.set_selection(location, 0)
    }

    pub fn set_selection(&self, location: usize, length: usize) -> Result<(), AxFailure> {
        let range = CFRange { location: location as isize, length: length as isize };
        self.set_struct("AXSelectedTextRange", VALUE_RANGE, (&raw const range).cast())
    }

    /// Where the selected text starts and how long it is, in UTF-16 units.
    pub fn selection(&self) -> Option<(usize, usize)> {
        let value = self.attr("AXSelectedTextRange").ok().filter(|v| v.type_id() == unsafe { AXValueGetTypeID() })?;
        let mut range = CFRange { location: 0, length: 0 };
        // SAFETY: AXValueGetValue writes the struct only when the value is of this kind.
        if !unsafe { AXValueGetValue(value.raw(), VALUE_RANGE, (&raw mut range).cast()) } {
            return None;
        }
        Some((range.location.try_into().ok()?, range.length.try_into().ok()?))
    }

    fn set_struct(&self, name: &str, kind: u32, value: *const c_void) -> Result<(), AxFailure> {
        // SAFETY: `value` points at the struct `kind` names, alive for this call.
        let value = unsafe { Cf::owned(AXValueCreate(kind, value)) }.ok_or(AxFailure::Other(0))?;
        self.set(name, &value)
    }

    pub fn settable(&self, name: &str) -> bool {
        let key = Cf::string(name);
        let mut out = 0u8;
        unsafe { AXUIElementIsAttributeSettable(self.0.raw(), key.raw(), &mut out) == 0 && out != 0 }
    }

    pub fn actions(&self) -> Vec<String> {
        self.names(AXUIElementCopyActionNames).unwrap_or_default()
    }

    /// Whether the element names this attribute. Some apps answer for one they do not have, and accept a new value for it.
    pub fn has(&self, name: &str) -> bool {
        self.names(AXUIElementCopyAttributeNames).is_ok_and(|names| names.iter().any(|n| n == name))
    }

    fn names(&self, ask: unsafe extern "C" fn(CFTypeRef, *mut CFTypeRef) -> AXError) -> Result<Vec<String>, AxFailure> {
        let mut out = std::ptr::null();
        check(unsafe { ask(self.0.raw(), &mut out) })?;
        Ok(unsafe { Cf::owned(out) }
            .and_then(|a| a.as_array())
            .unwrap_or_default()
            .iter()
            .filter_map(Cf::as_string)
            .collect())
    }

    /// Many apps accept and ignore unknown actions. A successful empty list means none are available.
    pub fn perform(&self, action: &str) -> Result<(), AxFailure> {
        let can = self.names(AXUIElementCopyActionNames)?;
        if !can.iter().any(|a| a == action) {
            return Err(AxFailure::Unsupported);
        }
        let name = Cf::string(action);
        check(unsafe { AXUIElementPerformAction(self.0.raw(), name.raw()) })
    }

    /// The element this app reports at a screen point, whatever covers the app's windows.
    pub fn at(&self, x: f64, y: f64) -> Option<Ax> {
        let mut out = std::ptr::null();
        if unsafe { AXUIElementCopyElementAtPosition(self.0.raw(), x as f32, y as f32, &mut out) } != 0 {
            return None;
        }
        Self::from_cf(unsafe { Cf::owned(out) }?)
    }

    pub fn rect(&self) -> Option<Rect> {
        rect_of(self.attr("AXPosition").ok().as_ref(), self.attr("AXSize").ok().as_ref())
    }

    pub fn fields(&self) -> Result<Fields, AxFailure> {
        let mut out = std::ptr::null();
        check(unsafe {
            AXUIElementCopyMultipleAttributeValues(self.0.raw(), FIELD_NAMES.raw(), 0, &mut out)
        })?;
        let mut values = unsafe { Cf::owned(out) }
            .and_then(|a| a.as_array())
            .filter(|v| v.len() == FIELDS.len())
            .ok_or(AxFailure::Other(0))?
            .into_iter();
        let mut next = || values.next().expect("one value per field");
        let text = |v: Cf| v.as_string().unwrap_or_default();
        let list = |v: Cf| -> Option<Vec<Ax>> {
            Some(v.as_array()?.into_iter().filter_map(Self::from_cf).collect())
        };
        // Missing attributes come back as an error value, which none of the readers accept.
        let judged;
        let mut fields = Fields {
            role: text(next()),
            subrole: {
                let value = next();
                judged = value.as_string().is_some() || matches!(error_of(&value), Some(NO_VALUE | NO_ATTRIBUTE));
                text(value)
            },
            title: text(next()),
            description: text(next()),
            value: Some(next()),
            enabled: next().as_bool(),
            focused: next().as_bool() == Some(true),
            selected: next().as_bool(),
            ..Fields::default()
        };
        let (position, size) = (next(), next());
        fields.rect = rect_of(Some(&position), Some(&size));
        fields.children = list(next()).unwrap_or_default();
        fields.visible_rows = list(next());
        fields.judged = judged;
        fields.identifier = next().as_string().filter(|s| !s.is_empty());
        fields.placeholder = text(next());
        fields.help = text(next());
        fields.url = next().as_string();
        let (expanded, disclosing) = (next().as_bool(), next().as_bool());
        fields.expanded = expanded.or(disclosing);
        Ok(fields)
    }
}

/// The error that stands in a list of values for an attribute that could not be read.
fn error_of(value: &Cf) -> Option<i32> {
    let mut code = 0i32;
    (value.type_id() == unsafe { AXValueGetTypeID() }
        && unsafe { AXValueGetValue(value.raw(), VALUE_ERROR, (&raw mut code).cast()) })
    .then_some(code)
}

fn rect_of(position: Option<&Cf>, size: Option<&Cf>) -> Option<Rect> {
    let is_value = |v: &&Cf| v.type_id() == unsafe { AXValueGetTypeID() };
    let (mut p, mut s) = (CGPoint::default(), CGSize::default());
    let read = unsafe {
        AXValueGetValue(position.filter(is_value)?.raw(), VALUE_POINT, (&raw mut p).cast())
            && AXValueGetValue(size.filter(is_value)?.raw(), VALUE_SIZE, (&raw mut s).cast())
    };
    read.then(|| {
        Rect::new(p.x.round() as i32, p.y.round() as i32, s.width.round() as i32, s.height.round() as i32)
    })
}

/// Wakes a waiting request when an app reports that something changed.
pub struct Watcher<'a> {
    /// Keeps the notifications registered.
    _observer: Cf,
    source: Cf,
    _counts: [&'a Cell<u64>; 2],
}

extern "C" fn on_change(_: AXObserverRef, _: CFTypeRef, _: CFTypeRef, count: *mut c_void) {
    // SAFETY: the counters given to `Watcher::new` outlive the watcher, and this runs on its thread.
    let count = unsafe { &*count.cast::<Cell<u64>>() };
    count.set(count.get() + 1);
}

impl<'a> Watcher<'a> {
    /// `count` counts what changed, `caret` how often only a cursor or a selection in a text moved.
    pub fn new(app: &Ax, count: &'a Cell<u64>, caret: &'a Cell<u64>) -> Option<Self> {
        let mut raw = std::ptr::null();
        check(unsafe { AXObserverCreate(app.pid()?, on_change, &mut raw) }).ok()?;
        let observer = unsafe { Cf::owned(raw) }?;
        for name in [
            "AXValueChanged",
            "AXTitleChanged",
            "AXUIElementDestroyed",
            "AXCreated",
            "AXLayoutChanged",
            "AXLoadComplete",
            "AXSelectedChildrenChanged",
            "AXSelectedRowsChanged",
            "AXRowCountChanged",
            "AXFocusedUIElementChanged",
            "AXWindowCreated",
            "AXMenuOpened",
            "AXMenuClosed",
            "AXLiveRegionChanged",
            "AXExpandedChanged",
            "AXSelectedTextChanged",
        ] {
            let count = if name == "AXSelectedTextChanged" { caret } else { count };
            let name = Cf::string(name);
            let status = unsafe { AXObserverAddNotification(observer.raw(), app.0.raw(), name.raw(), std::ptr::from_ref(count).cast_mut().cast()) };
            if check(status) == Err(AxFailure::NoAnswer) {
                break;
            }
        }
        let source = unsafe { Cf::borrowed(AXObserverGetRunLoopSource(observer.raw())) }?;
        unsafe { CFRunLoopAddSource(CFRunLoopGetCurrent(), source.raw(), kCFRunLoopDefaultMode) };
        Some(Self { _observer: observer, source, _counts: [count, caret] })
    }

    /// Run this thread's loop until a change arrives or `until` passes.
    pub fn wait(&self, until: Instant) {
        let left = until.saturating_duration_since(Instant::now());
        unsafe { CFRunLoopRunInMode(kCFRunLoopDefaultMode, left.as_secs_f64(), true) };
    }
}

impl Drop for Watcher<'_> {
    fn drop(&mut self) {
        unsafe { CFRunLoopRemoveSource(CFRunLoopGetCurrent(), self.source.raw(), kCFRunLoopDefaultMode) };
    }
}
