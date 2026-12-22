//! The few CoreFoundation calls the daemon needs, behind one owning reference.

use std::ffi::{CStr, c_char, c_void};
use std::ptr;

pub type CFTypeRef = *const c_void;
type CFIndex = isize;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(cf: CFTypeRef);
    fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
    fn CFEqual(a: CFTypeRef, b: CFTypeRef) -> bool;
    fn CFHash(cf: CFTypeRef) -> usize;
    fn CFGetTypeID(cf: CFTypeRef) -> usize;
    fn CFStringGetTypeID() -> usize;
    fn CFBooleanGetTypeID() -> usize;
    fn CFNumberGetTypeID() -> usize;
    fn CFArrayGetTypeID() -> usize;
    fn CFURLGetTypeID() -> usize;
    fn CFAttributedStringGetTypeID() -> usize;
    fn CFAttributedStringGetString(s: CFTypeRef) -> CFTypeRef;
    fn CFURLGetString(u: CFTypeRef) -> CFTypeRef;
    fn CFStringCreateWithBytes(
        alloc: CFTypeRef,
        bytes: *const u8,
        len: CFIndex,
        encoding: u32,
        external: bool,
    ) -> CFTypeRef;
    fn CFStringGetLength(s: CFTypeRef) -> CFIndex;
    fn CFStringGetMaximumSizeForEncoding(len: CFIndex, encoding: u32) -> CFIndex;
    fn CFStringGetCString(s: CFTypeRef, buf: *mut c_char, size: CFIndex, encoding: u32) -> bool;
    fn CFBooleanGetValue(b: CFTypeRef) -> bool;
    fn CFNumberGetValue(n: CFTypeRef, kind: CFIndex, out: *mut c_void) -> bool;
    fn CFNumberCreate(alloc: CFTypeRef, kind: CFIndex, value: *const c_void) -> CFTypeRef;
    fn CFArrayGetCount(a: CFTypeRef) -> CFIndex;
    fn CFArrayGetValueAtIndex(a: CFTypeRef, i: CFIndex) -> CFTypeRef;
    fn CFArrayCreate(
        alloc: CFTypeRef,
        values: *const CFTypeRef,
        n: CFIndex,
        callbacks: *const c_void,
    ) -> CFTypeRef;
    fn CFDictionaryGetValue(d: CFTypeRef, key: CFTypeRef) -> CFTypeRef;
    static kCFTypeArrayCallBacks: c_void;
    static kCFBooleanTrue: CFTypeRef;
    static kCFBooleanFalse: CFTypeRef;
}

const UTF8: u32 = 0x0800_0100;
const FLOAT64: CFIndex = 13;
const SINT64: CFIndex = 4;

/// An owned CoreFoundation reference.
pub struct Cf(CFTypeRef);

// SAFETY: CoreFoundation reference counts are atomic, and the objects held here are immutable
// values or accessibility elements, which are plain (pid, token) values.
unsafe impl Send for Cf {}
unsafe impl Sync for Cf {}

impl Drop for Cf {
    fn drop(&mut self) {
        unsafe { CFRelease(self.0) }
    }
}

impl Clone for Cf {
    fn clone(&self) -> Self {
        Self(unsafe { CFRetain(self.0) })
    }
}

impl PartialEq for Cf {
    fn eq(&self, other: &Self) -> bool {
        unsafe { CFEqual(self.0, other.0) }
    }
}

impl Cf {
    /// Take over a reference from a `Create` or `Copy` call.
    pub unsafe fn owned(raw: CFTypeRef) -> Option<Self> {
        (!raw.is_null()).then_some(Self(raw))
    }

    /// Keep a reference somebody else owns.
    pub unsafe fn borrowed(raw: CFTypeRef) -> Option<Self> {
        (!raw.is_null()).then(|| Self(unsafe { CFRetain(raw) }))
    }

    pub fn raw(&self) -> CFTypeRef {
        self.0
    }

    pub fn string(s: &str) -> Self {
        let raw = unsafe {
            CFStringCreateWithBytes(ptr::null(), s.as_ptr(), s.len() as CFIndex, UTF8, false)
        };
        assert!(!raw.is_null(), "CFString from valid UTF-8");
        Self(raw)
    }

    pub fn bool(value: bool) -> Self {
        Self(unsafe { CFRetain(if value { kCFBooleanTrue } else { kCFBooleanFalse }) })
    }

    pub fn number(value: f64) -> Self {
        let raw = unsafe { CFNumberCreate(ptr::null(), FLOAT64, (&raw const value).cast()) };
        assert!(!raw.is_null(), "CFNumber from a double");
        Self(raw)
    }

    pub fn array(items: &[Cf]) -> Self {
        let raws: Vec<CFTypeRef> = items.iter().map(Cf::raw).collect();
        let raw = unsafe {
            CFArrayCreate(
                ptr::null(),
                raws.as_ptr(),
                raws.len() as CFIndex,
                &raw const kCFTypeArrayCallBacks,
            )
        };
        assert!(!raw.is_null(), "CFArray of retained values");
        Self(raw)
    }

    pub fn type_id(&self) -> usize {
        unsafe { CFGetTypeID(self.0) }
    }

    pub fn hash(&self) -> usize {
        unsafe { CFHash(self.0) }
    }

    /// The text of a string, attributed string or URL.
    pub fn as_string(&self) -> Option<String> {
        let id = self.type_id();
        let s = unsafe {
            if id == CFStringGetTypeID() {
                self.0
            } else if id == CFAttributedStringGetTypeID() {
                CFAttributedStringGetString(self.0)
            } else if id == CFURLGetTypeID() {
                CFURLGetString(self.0)
            } else {
                return None;
            }
        };
        let size = unsafe { CFStringGetMaximumSizeForEncoding(CFStringGetLength(s), UTF8) } + 1;
        let mut buf = vec![0u8; usize::try_from(size).ok()?];
        if !unsafe { CFStringGetCString(s, buf.as_mut_ptr().cast(), size, UTF8) } {
            return None;
        }
        CStr::from_bytes_until_nul(&buf).ok().map(|c| c.to_string_lossy().into_owned())
    }

    pub fn as_bool(&self) -> Option<bool> {
        unsafe {
            if self.type_id() == CFBooleanGetTypeID() {
                Some(CFBooleanGetValue(self.0))
            } else {
                self.as_i64().map(|n| n != 0)
            }
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        if self.type_id() != unsafe { CFNumberGetTypeID() } {
            return None;
        }
        let mut out = 0i64;
        unsafe { CFNumberGetValue(self.0, SINT64, (&raw mut out).cast()) };
        Some(out)
    }

    pub fn as_f64(&self) -> Option<f64> {
        if self.type_id() != unsafe { CFNumberGetTypeID() } {
            return None;
        }
        let mut out = 0f64;
        unsafe { CFNumberGetValue(self.0, FLOAT64, (&raw mut out).cast()) };
        Some(out)
    }

    pub fn as_array(&self) -> Option<Vec<Cf>> {
        if self.type_id() != unsafe { CFArrayGetTypeID() } {
            return None;
        }
        let n = unsafe { CFArrayGetCount(self.0) };
        Some((0..n).filter_map(|i| unsafe { Cf::borrowed(CFArrayGetValueAtIndex(self.0, i)) }).collect())
    }

    /// A value of a dictionary with string keys.
    pub fn get(&self, key: &str) -> Option<Cf> {
        let key = Cf::string(key);
        unsafe { Cf::borrowed(CFDictionaryGetValue(self.0, key.raw())) }
    }
}
