// a script string behind one thin pointer: the count, the length and the bytes share one
// allocation, so a value holding it stays two words wide where an Rc<str> would make it three

use std::alloc::{Layout, alloc, dealloc, handle_alloc_error};
use std::cell::{Cell, UnsafeCell};
use std::fmt;
use std::ptr::NonNull;

const ASCII_UNKNOWN: u32 = 0;
const ASCII_YES: u32 = 1;
const ASCII_NO: u32 = 2;
pub(crate) const HAS_SURROGATE: u32 = 4;

fn has_unpaired_surrogate(units: &[u16]) -> bool {
    let mut i = 0;
    while i < units.len() {
        let u = units[i];
        if (0xd800..0xdc00).contains(&u) {
            if units
                .get(i + 1)
                .is_some_and(|&low| (0xdc00..0xe000).contains(&low))
            {
                i += 2;
                continue;
            }
            return true;
        }
        if (0xdc00..0xe000).contains(&u) {
            return true;
        }
        i += 1;
    }
    false
}

#[inline(always)]
fn surrogate_meta_offset(utf8_len: usize) -> usize {
    let align = std::mem::align_of::<usize>();
    (DATA_OFFSET + utf8_len + align - 1) & !(align - 1)
}

fn surrogate_layout(utf8_len: usize, u16_len: usize) -> (Layout, usize) {
    let meta_off = surrogate_meta_offset(utf8_len);
    let size = meta_off
        .checked_add(std::mem::size_of::<usize>())
        .and_then(|s| s.checked_add(u16_len.checked_mul(2)?))
        .expect("a string fits in memory");
    let layout = Layout::from_size_align(size, HEADER_ALIGN).expect("a string fits in memory");
    (layout, meta_off)
}

#[repr(C)]
struct Header {
    count: Cell<u32>,
    flags: Cell<u32>,
    len: usize,
}

const _: () = {
    assert!(std::mem::size_of::<Header>() == 16);
    assert!(std::mem::offset_of!(Header, count) == 0);
    assert!(std::mem::offset_of!(Header, flags) == 4);
    assert!(std::mem::offset_of!(Header, len) == 8);
};

pub(crate) struct JsStr(NonNull<Header>);

const DATA_OFFSET: usize = std::mem::size_of::<Header>();
const HEADER_ALIGN: usize = std::mem::align_of::<Header>();
const SMALL32_CAP: usize = 32;
const SMALL64_CAP: usize = 64;
const POOL_LIMIT: usize = 4096;

// the bytes an allocation holding len bytes has room for: past the pooled sizes, the next of
// eight steps between powers of two, so a string built up by appending grows in place until
// it outgrows its step, and the drop of any string finds its layout from its length alone
#[inline(always)]
fn capacity_for(len: usize) -> usize {
    if len <= SMALL32_CAP {
        SMALL32_CAP
    } else if len <= SMALL64_CAP {
        SMALL64_CAP
    } else {
        let step = (len.next_power_of_two() / 8).max(16);
        len.div_ceil(step) * step
    }
}

#[inline(always)]
fn layout_for(len: usize) -> (Layout, usize) {
    let bucket = capacity_for(len);
    let size = DATA_OFFSET
        .checked_add(bucket)
        .expect("a string fits in memory");
    let layout = Layout::from_size_align(size, HEADER_ALIGN).expect("a string fits in memory");
    (layout, DATA_OFFSET)
}

struct StrPool {
    s32: Vec<*mut u8>,
    s64: Vec<*mut u8>,
}

impl StrPool {
    const fn new() -> Self {
        Self {
            s32: Vec::new(),
            s64: Vec::new(),
        }
    }
}

impl Drop for StrPool {
    fn drop(&mut self) {
        let l32 = layout_for(SMALL32_CAP).0;
        let l64 = layout_for(SMALL64_CAP).0;
        // safety: every cached pointer was allocated with the bucket's layout
        unsafe {
            for ptr in self.s32.drain(..) {
                dealloc(ptr, l32);
            }
            for ptr in self.s64.drain(..) {
                dealloc(ptr, l64);
            }
        }
    }
}

// swaps STR_POOL out once for a burst of string allocations to avoid per-string tls lookups
pub(super) struct StrPoolBatch {
    s32: Vec<*mut u8>,
    s64: Vec<*mut u8>,
}

impl StrPoolBatch {
    pub(super) fn take() -> Self {
        STR_POOL
            .try_with(|cell| {
                let pool = unsafe { &mut *cell.get() };
                Self {
                    s32: std::mem::take(&mut pool.s32),
                    s64: std::mem::take(&mut pool.s64),
                }
            })
            .unwrap_or_else(|_| Self {
                s32: Vec::new(),
                s64: Vec::new(),
            })
    }

    #[inline]
    fn alloc_raw(&mut self, len: usize) -> *mut u8 {
        let pooled = if len <= SMALL32_CAP {
            self.s32.pop()
        } else if len <= SMALL64_CAP {
            self.s64.pop()
        } else {
            None
        };
        match pooled {
            Some(ptr) => ptr,
            None => unsafe {
                let (layout, _) = layout_for(len);
                let raw = alloc(layout);
                if raw.is_null() {
                    handle_alloc_error(layout);
                }
                raw
            },
        }
    }

    #[inline]
    pub(super) fn new_ascii(&mut self, text: &str) -> JsStr {
        debug_assert!(text.is_ascii());
        let len = text.len();
        if len == 0 {
            return EMPTY.with(JsStr::clone);
        }
        if len == 1 {
            let b = text.as_bytes()[0];
            return ASCII_CHARS.with(|table| table[b as usize].clone());
        }
        self.alloc_bytes(text, ASCII_YES)
    }

    #[inline]
    pub(super) fn new_str(&mut self, text: &str) -> JsStr {
        let len = text.len();
        if len == 0 {
            return EMPTY.with(JsStr::clone);
        }
        if len == 1 {
            let b = text.as_bytes()[0];
            if b < 128 {
                return ASCII_CHARS.with(|table| table[b as usize].clone());
            }
        }
        self.alloc_bytes(text, ASCII_UNKNOWN)
    }

    #[inline]
    fn alloc_bytes(&mut self, text: &str, flags: u32) -> JsStr {
        let len = text.len();
        unsafe {
            let raw = self.alloc_raw(len);
            let header = NonNull::new_unchecked(raw.cast::<Header>());
            header.as_ptr().write(Header {
                count: Cell::new(1),
                flags: Cell::new(flags),
                len,
            });
            std::ptr::copy_nonoverlapping(text.as_ptr(), raw.add(DATA_OFFSET), len);
            JsStr(header)
        }
    }
}

impl Drop for StrPoolBatch {
    fn drop(&mut self) {
        let l32 = layout_for(SMALL32_CAP).0;
        let l64 = layout_for(SMALL64_CAP).0;
        let _ = STR_POOL.try_with(|cell| {
            let pool = unsafe { &mut *cell.get() };
            let room32 = POOL_LIMIT.saturating_sub(pool.s32.len());
            let take32 = self.s32.len().min(room32);
            pool.s32.extend(self.s32.drain(self.s32.len() - take32..));
            let room64 = POOL_LIMIT.saturating_sub(pool.s64.len());
            let take64 = self.s64.len().min(room64);
            pool.s64.extend(self.s64.drain(self.s64.len() - take64..));
        });
        unsafe {
            for ptr in self.s32.drain(..) {
                dealloc(ptr, l32);
            }
            for ptr in self.s64.drain(..) {
                dealloc(ptr, l64);
            }
        }
    }
}

#[derive(Default)]
struct CachedWideStr {
    ptr: usize,
    units: Option<std::rc::Rc<[u16]>>,
}

thread_local! {
    static STR_POOL: UnsafeCell<StrPool> = const { UnsafeCell::new(StrPool::new()) };
    static EMPTY: JsStr = JsStr::alloc_bytes("", ASCII_YES);
    static ASCII_CHARS: [JsStr; 128] = std::array::from_fn(|byte| {
        let buf = [byte as u8];
        // safety: byte < 128 is always valid ascii utf-8
        let s = unsafe { std::str::from_utf8_unchecked(&buf) };
        JsStr::alloc_bytes(s, ASCII_YES)
    });
    // the units of the last strings > SMALL64_CAP read by index, apart from them so Header
    // stays 16 bytes (JIT offsets 0/8/16)
    static STR_CACHE: std::cell::RefCell<[CachedWideStr; 16]> = const {
        std::cell::RefCell::new([const { CachedWideStr { ptr: 0, units: None } }; 16])
    };
}

impl JsStr {
    #[inline(always)]
    pub(crate) fn header_addr(&self) -> u64 {
        self.0.as_ptr() as usize as u64
    }

    #[inline]
    pub(crate) fn new(text: &str) -> Self {
        let len = text.len();
        if len == 0 {
            return EMPTY.with(JsStr::clone);
        }
        if len == 1 {
            let b = text.as_bytes()[0];
            if b < 128 {
                return ASCII_CHARS.with(|table| table[b as usize].clone());
            }
        }
        Self::alloc_bytes(text, ASCII_UNKNOWN)
    }

    #[inline]
    pub(crate) fn new_ascii(text: &str) -> Self {
        debug_assert!(text.is_ascii());
        let len = text.len();
        if len == 0 {
            return EMPTY.with(JsStr::clone);
        }
        if len == 1 {
            let b = text.as_bytes()[0];
            return ASCII_CHARS.with(|table| table[b as usize].clone());
        }
        Self::alloc_bytes(text, ASCII_YES)
    }

    fn alloc_raw(len: usize) -> *mut u8 {
        let pooled = if len <= SMALL32_CAP {
            STR_POOL
                .try_with(|cell| unsafe { (&mut *cell.get()).s32.pop() })
                .ok()
                .flatten()
        } else if len <= SMALL64_CAP {
            STR_POOL
                .try_with(|cell| unsafe { (&mut *cell.get()).s64.pop() })
                .ok()
                .flatten()
        } else {
            None
        };
        match pooled {
            Some(ptr) => ptr,
            None => unsafe {
                let (layout, _) = layout_for(len);
                let raw = alloc(layout);
                if raw.is_null() {
                    handle_alloc_error(layout);
                }
                raw
            },
        }
    }

    fn alloc_bytes(text: &str, flags: u32) -> Self {
        let len = text.len();
        // safety: the layout is never zero-sized, as it holds the header; the header and the
        // bytes are written before anything reads them
        unsafe {
            let raw = Self::alloc_raw(len);
            let header = NonNull::new_unchecked(raw.cast::<Header>());
            header.as_ptr().write(Header {
                count: Cell::new(1),
                flags: Cell::new(flags),
                len,
            });
            std::ptr::copy_nonoverlapping(text.as_ptr(), raw.add(DATA_OFFSET), len);
            Self(header)
        }
    }

    #[inline]
    pub(crate) fn concat_js(a: &Self, b: &Self) -> Self {
        let fa = a.header().flags.get();
        let fb = b.header().flags.get();
        if ((fa | fb) & HAS_SURROGATE) != 0 {
            let mut units = a.to_utf16();
            units.extend(b.to_utf16());
            return Self::from_utf16(&units);
        }
        let flags = if fa == ASCII_YES && fb == ASCII_YES {
            ASCII_YES
        } else {
            ASCII_UNKNOWN
        };
        Self::concat_with_flags(a, b, flags)
    }

    // a + b where a is given up: a string nothing else holds takes b's bytes into the room
    // after its own, or into a larger allocation that keeps them, instead of being copied
    pub(crate) fn concat_owned(a: Self, b: &Self) -> Self {
        let fa = a.header().flags.get();
        let fb = b.header().flags.get();
        if a.header().count.get() != 1 || ((fa | fb) & HAS_SURROGATE) != 0 || b.is_empty() {
            return Self::concat_js(&a, b);
        }
        let len = a.header().len;
        let added = b.header().len;
        let total = len + added;
        let flags = if fa == ASCII_YES && fb == ASCII_YES {
            ASCII_YES
        } else {
            ASCII_UNKNOWN
        };
        let a = std::mem::ManuallyDrop::new(a);
        let mut raw = a.0.as_ptr().cast::<u8>();
        // safety: the one handle to this allocation is ours; it was allocated, pooled or not,
        // with layout_for(len), and holds capacity_for(len) bytes after the header
        unsafe {
            forget_wide_units(raw);
            if total > capacity_for(len) {
                let (old, _) = layout_for(len);
                let (new, _) = layout_for(total);
                raw = std::alloc::realloc(raw, old, new.size());
                if raw.is_null() {
                    handle_alloc_error(new);
                }
            }
            std::ptr::copy_nonoverlapping(b.as_ptr(), raw.add(DATA_OFFSET + len), added);
            let header = raw.cast::<Header>();
            (*header).len = total;
            (*header).flags.set(flags);
            Self(NonNull::new_unchecked(header))
        }
    }

    // how many handles hold this string
    #[inline(always)]
    pub(crate) fn handles(&self) -> u32 {
        self.header().count.get()
    }

    pub(crate) fn from_utf16(units: &[u16]) -> Self {
        if units.is_empty() {
            return EMPTY.with(JsStr::clone);
        }
        if units.len() == 1 && units[0] < 128 {
            return ASCII_CHARS.with(|table| table[units[0] as usize].clone());
        }
        if units.iter().all(|&u| u < 128) {
            let len = units.len();
            unsafe {
                let raw = Self::alloc_raw(len);
                let header = NonNull::new_unchecked(raw.cast::<Header>());
                header.as_ptr().write(Header {
                    count: Cell::new(1),
                    flags: Cell::new(ASCII_YES),
                    len,
                });
                let dst = raw.add(DATA_OFFSET);
                for (i, &unit) in units.iter().enumerate() {
                    dst.add(i).write(unit as u8);
                }
                return Self(header);
            }
        }
        if !has_unpaired_surrogate(units) {
            let text = String::from_utf16(units).expect("validated utf-16");
            let flags = if text.is_ascii() { ASCII_YES } else { ASCII_NO };
            return Self::alloc_bytes(&text, flags);
        }
        Self::alloc_surrogate(units)
    }

    #[cold]
    #[inline(never)]
    fn alloc_surrogate(units: &[u16]) -> Self {
        let utf8 = String::from_utf16_lossy(units);
        let (layout, meta_off) = surrogate_layout(utf8.len(), units.len());
        // safety: header, valid utf-8 bytes, u16 length, and aligned u16 slice fit in layout
        unsafe {
            let raw = alloc(layout);
            if raw.is_null() {
                handle_alloc_error(layout);
            }
            let header = NonNull::new_unchecked(raw.cast::<Header>());
            header.as_ptr().write(Header {
                count: Cell::new(1),
                flags: Cell::new(HAS_SURROGATE),
                len: utf8.len(),
            });
            std::ptr::copy_nonoverlapping(utf8.as_ptr(), raw.add(DATA_OFFSET), utf8.len());
            raw.add(meta_off).cast::<usize>().write(units.len());
            let units_ptr = raw
                .add(meta_off + std::mem::size_of::<usize>())
                .cast::<u16>();
            std::ptr::copy_nonoverlapping(units.as_ptr(), units_ptr, units.len());
            Self(header)
        }
    }

    #[inline(always)]
    pub(crate) fn has_surrogates(&self) -> bool {
        self.header().flags.get() == HAS_SURROGATE
    }

    #[inline(always)]
    pub(crate) fn surrogate_units(&self) -> Option<&[u16]> {
        if self.header().flags.get() != HAS_SURROGATE {
            return None;
        }
        // safety: has_surrogate allocations always store u16 len and slice at meta_off
        unsafe {
            let raw = self.0.as_ptr().cast::<u8>();
            let meta_off = surrogate_meta_offset(self.header().len);
            let u16_len = raw.add(meta_off).cast::<usize>().read();
            let units_ptr = raw
                .add(meta_off + std::mem::size_of::<usize>())
                .cast::<u16>();
            Some(std::slice::from_raw_parts(units_ptr, u16_len))
        }
    }

    pub(crate) fn to_utf16(&self) -> Vec<u16> {
        if let Some(units) = self.surrogate_units() {
            units.to_vec()
        } else {
            self.as_str().encode_utf16().collect()
        }
    }

    pub(crate) fn surrogate_byte_map(&self) -> Option<Vec<(usize, u16)>> {
        let units = self.surrogate_units()?;
        let mut map = Vec::new();
        let mut byte_pos = 0usize;
        let mut i = 0usize;
        while i < units.len() {
            let u = units[i];
            if (0xd800..0xdc00).contains(&u)
                && let Some(&low) = units.get(i + 1)
                && (0xdc00..0xe000).contains(&low)
            {
                byte_pos += 4;
                i += 2;
            } else if (0xd800..0xe000).contains(&u) {
                map.push((byte_pos, u));
                byte_pos += 3;
                i += 1;
            } else {
                byte_pos += char::from_u32(u as u32).map_or(3, char::len_utf8);
                i += 1;
            }
        }
        (!map.is_empty()).then_some(map)
    }

    #[inline]
    pub(crate) fn cmp_utf16(&self, other: &Self) -> std::cmp::Ordering {
        if self.is_ascii_fast() && other.is_ascii_fast() {
            return self.as_bytes().cmp(other.as_bytes());
        }
        match (self.surrogate_units(), other.surrogate_units()) {
            (Some(a), Some(b)) => a.cmp(b),
            (Some(a), None) => a.iter().copied().cmp(other.as_str().encode_utf16()),
            (None, Some(b)) => self.as_str().encode_utf16().cmp(b.iter().copied()),
            (None, None) => self
                .as_str()
                .encode_utf16()
                .cmp(other.as_str().encode_utf16()),
        }
    }

    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "windows", target_os = "linux")
    ))]
    pub(crate) unsafe fn eq_raw_headers(a: *const u8, b: *const u8) -> bool {
        unsafe {
            let fa = *(a.add(4) as *const u32);
            let fb = *(b.add(4) as *const u32);
            if ((fa | fb) & HAS_SURROGATE) != 0 {
                if fa != fb {
                    return false;
                }
                let la = *(a.add(8) as *const usize);
                let lb = *(b.add(8) as *const usize);
                let ma = surrogate_meta_offset(la);
                let mb = surrogate_meta_offset(lb);
                let ua_len = a.add(ma).cast::<usize>().read();
                let ub_len = b.add(mb).cast::<usize>().read();
                if ua_len != ub_len {
                    return false;
                }
                let ua = std::slice::from_raw_parts(
                    a.add(ma + std::mem::size_of::<usize>()).cast::<u16>(),
                    ua_len,
                );
                let ub = std::slice::from_raw_parts(
                    b.add(mb + std::mem::size_of::<usize>()).cast::<u16>(),
                    ub_len,
                );
                return ua == ub;
            }
            let len = *(a.add(8) as *const usize);
            let sa = std::slice::from_raw_parts(a.add(16), len);
            let sb = std::slice::from_raw_parts(b.add(16), len);
            sa == sb
        }
    }

    #[inline]
    pub(crate) fn concat_str_i64(a: &JsStr, n: i64) -> Self {
        let mut buf = [0u8; 24];
        let digits = format_i64_bytes(n, &mut buf);
        if (a.header().flags.get() & HAS_SURROGATE) != 0 {
            return Self::concat_js(a, &Self::new(digits));
        }
        let flags = if a.is_ascii_fast() {
            ASCII_YES
        } else {
            ASCII_NO
        };
        Self::concat_with_flags(a.as_str(), digits, flags)
    }

    #[inline]
    pub(crate) fn concat_i64_str(n: i64, b: &JsStr) -> Self {
        let mut buf = [0u8; 24];
        let digits = format_i64_bytes(n, &mut buf);
        if (b.header().flags.get() & HAS_SURROGATE) != 0 {
            return Self::concat_js(&Self::new(digits), b);
        }
        let flags = if b.is_ascii_fast() {
            ASCII_YES
        } else {
            ASCII_NO
        };
        Self::concat_with_flags(digits, b.as_str(), flags)
    }

    #[inline]
    fn concat_with_flags(a: &str, b: &str, flags: u32) -> Self {
        let len = a.len() + b.len();
        if len == 0 {
            return EMPTY.with(JsStr::clone);
        }
        if len == 1 {
            let byte = if a.is_empty() {
                b.as_bytes()[0]
            } else {
                a.as_bytes()[0]
            };
            if byte < 128 {
                return ASCII_CHARS.with(|table| table[byte as usize].clone());
            }
        }
        // safety: raw has DATA_OFFSET + len bytes and both slices are valid utf-8
        unsafe {
            let raw = Self::alloc_raw(len);
            let header = NonNull::new_unchecked(raw.cast::<Header>());
            header.as_ptr().write(Header {
                count: Cell::new(1),
                flags: Cell::new(flags),
                len,
            });
            std::ptr::copy_nonoverlapping(a.as_ptr(), raw.add(DATA_OFFSET), a.len());
            std::ptr::copy_nonoverlapping(b.as_ptr(), raw.add(DATA_OFFSET + a.len()), b.len());
            Self(header)
        }
    }

    #[inline(always)]
    pub(crate) fn is_ascii_fast(&self) -> bool {
        let flags = self.header().flags.get();
        if flags != ASCII_UNKNOWN {
            return flags == ASCII_YES;
        }
        self.compute_is_ascii_slow()
    }

    #[cold]
    #[inline(never)]
    fn compute_is_ascii_slow(&self) -> bool {
        let ascii = self.as_str().is_ascii();
        self.header()
            .flags
            .set(if ascii { ASCII_YES } else { ASCII_NO });
        ascii
    }

    #[inline(always)]
    pub(crate) fn utf16_len(&self) -> usize {
        if self.is_ascii_fast() {
            self.header().len
        } else if let Some(units) = self.surrogate_units() {
            units.len()
        } else if let Some(units) = self.cached_units() {
            // a scanner reading a long string a unit at a time asks for its length each time
            units.len()
        } else {
            super::strings::utf16_length(self.as_str())
        }
    }

    #[inline(always)]
    fn header(&self) -> &Header {
        // SAFETY: the header lives while any handle to it does
        unsafe { self.0.as_ref() }
    }

    #[inline(always)]
    pub(crate) fn as_str(&self) -> &str {
        let len = self.header().len;
        // SAFETY: Header is repr(C) with align >= 1 so u8 bytes immediately follow it
        unsafe {
            let bytes = self.0.as_ptr().cast::<u8>().add(DATA_OFFSET);
            std::str::from_utf8_unchecked(std::slice::from_raw_parts(bytes, len))
        }
    }

    #[inline(always)]
    pub(crate) fn ptr_eq(left: &Self, right: &Self) -> bool {
        left.0 == right.0
    }

    #[inline(always)]
    pub(crate) fn is_ascii_cached(&self) -> bool {
        self.is_ascii_fast()
    }

    pub(crate) fn unit_at(&self, index: usize) -> Option<u16> {
        if let Some(units) = self.surrogate_units() {
            return units.get(index).copied();
        }
        if self.header().len <= SMALL64_CAP {
            return self.as_str().encode_utf16().nth(index);
        }
        self.utf16_shared().get(index).copied()
    }

    pub(crate) fn with_utf16_units<R>(&self, f: impl FnOnce(&[u16]) -> R) -> R {
        if let Some(units) = self.surrogate_units() {
            return f(units);
        }
        if self.header().len <= SMALL64_CAP {
            let units: Vec<u16> = self.as_str().encode_utf16().collect();
            return f(&units);
        }
        f(&self.utf16_shared())
    }

    // the units utf16_shared made for this string, while it still holds them
    pub(crate) fn cached_units(&self) -> Option<std::rc::Rc<[u16]>> {
        if self.header().len <= SMALL64_CAP {
            return None;
        }
        let key = self.0.as_ptr() as usize;
        STR_CACHE.with(|cell| {
            let cache = cell.borrow();
            cache.iter().find(|kept| kept.ptr == key)?.units.clone()
        })
    }

    fn encode_units(&self) -> std::rc::Rc<[u16]> {
        if self.is_ascii_fast() {
            return self.as_bytes().iter().map(|&b| u16::from(b)).collect();
        }
        self.as_str().encode_utf16().collect()
    }

    // the utf-16 units of a string, kept for the last few long strings read so a loop over one
    // subject encodes it once; the handle outlives any call made while it is held
    pub(crate) fn utf16_shared(&self) -> std::rc::Rc<[u16]> {
        if let Some(units) = self.surrogate_units() {
            return units.into();
        }
        if self.header().len <= SMALL64_CAP {
            return self.encode_units();
        }
        let key = self.0.as_ptr() as usize;
        STR_CACHE.with(|cell| {
            let mut cache = cell.borrow_mut();
            if let Some(pos) = cache.iter().position(|e| e.ptr == key && e.units.is_some()) {
                cache.swap(0, pos);
            } else {
                cache.rotate_right(1);
                cache[0] = CachedWideStr {
                    ptr: key,
                    units: Some(self.encode_units()),
                };
            }
            cache[0].units.clone().expect("units populated")
        })
    }

    #[inline(always)]
    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "windows", target_os = "linux")
    ))]
    pub(crate) fn as_raw_ptr(&self) -> *mut u8 {
        self.0.as_ptr().cast()
    }

    #[cold]
    #[inline(never)]
    fn dealloc_slow(&mut self) {
        let len = self.header().len;
        let ptr = self.0.as_ptr().cast::<u8>();
        if self.header().flags.get() == HAS_SURROGATE {
            // safety: has_surrogate allocations are never pooled and store exact u16_len at meta_off
            unsafe {
                let meta_off = surrogate_meta_offset(len);
                let u16_len = ptr.add(meta_off).cast::<usize>().read();
                let (layout, _) = surrogate_layout(len, u16_len);
                dealloc(ptr, layout);
            }
            return;
        }
        if len <= SMALL32_CAP {
            let recycled = STR_POOL
                .try_with(|cell| {
                    let pool = unsafe { &mut *cell.get() };
                    if pool.s32.len() < POOL_LIMIT {
                        pool.s32.push(ptr);
                        true
                    } else {
                        false
                    }
                })
                .unwrap_or(false);
            if recycled {
                return;
            }
        } else if len <= SMALL64_CAP {
            let recycled = STR_POOL
                .try_with(|cell| {
                    let pool = unsafe { &mut *cell.get() };
                    if pool.s64.len() < POOL_LIMIT {
                        pool.s64.push(ptr);
                        true
                    } else {
                        false
                    }
                })
                .unwrap_or(false);
            if recycled {
                return;
            }
        }
        let (layout, _) = layout_for(len);
        forget_wide_units(ptr);
        // safety: this was the last handle, and the layout matches allocation
        unsafe { dealloc(ptr, layout) }
    }
}

// the utf-16 units kept for a string whose allocation is going away or changing
fn forget_wide_units(ptr: *mut u8) {
    let _ = STR_CACHE.try_with(|cell| {
        let mut cache = cell.borrow_mut();
        for entry in &mut *cache {
            if entry.ptr == ptr as usize {
                *entry = CachedWideStr::default();
            }
        }
    });
}

impl Clone for JsStr {
    #[inline(always)]
    fn clone(&self) -> Self {
        let count = &self.header().count;
        count.set(count.get() + 1);
        Self(self.0)
    }
}

impl Drop for JsStr {
    #[inline]
    fn drop(&mut self) {
        let count = &self.header().count;
        let next = count.get() - 1;
        count.set(next);
        if next == 0 {
            self.dealloc_slow();
        }
    }
}

impl std::ops::Deref for JsStr {
    type Target = str;

    #[inline(always)]
    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<str> for JsStr {
    fn as_ref(&self) -> &str {
        self
    }
}

impl std::borrow::Borrow<str> for JsStr {
    fn borrow(&self) -> &str {
        self
    }
}

impl PartialEq for JsStr {
    fn eq(&self, other: &Self) -> bool {
        if Self::ptr_eq(self, other) {
            return true;
        }
        let mask = self.header().flags.get() | other.header().flags.get();
        if (mask & HAS_SURROGATE) == 0 {
            return **self == **other;
        }
        self.surrogate_units() == other.surrogate_units()
    }
}

impl Eq for JsStr {}

impl PartialEq<str> for JsStr {
    fn eq(&self, other: &str) -> bool {
        !self.has_surrogates() && &**self == other
    }
}

impl PartialEq<&str> for JsStr {
    fn eq(&self, other: &&str) -> bool {
        !self.has_surrogates() && &**self == *other
    }
}

impl PartialOrd for JsStr {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for JsStr {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        match (self.surrogate_units(), other.surrogate_units()) {
            (None, None) => (**self).cmp(&**other),
            (Some(a), Some(b)) => a.cmp(b),
            (None, Some(_)) => std::cmp::Ordering::Less,
            (Some(_), None) => std::cmp::Ordering::Greater,
        }
    }
}

impl std::hash::Hash for JsStr {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        if let Some(units) = self.surrogate_units() {
            0xffu8.hash(state);
            units.hash(state);
        } else {
            (**self).hash(state);
        }
    }
}

impl fmt::Debug for JsStr {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, formatter)
    }
}

impl fmt::Display for JsStr {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&**self, formatter)
    }
}

impl Default for JsStr {
    fn default() -> Self {
        Self::new("")
    }
}

impl From<&str> for JsStr {
    fn from(text: &str) -> Self {
        Self::new(text)
    }
}

impl From<String> for JsStr {
    fn from(text: String) -> Self {
        Self::new(&text)
    }
}

impl From<&String> for JsStr {
    fn from(text: &String) -> Self {
        Self::new(text)
    }
}

impl From<&JsStr> for JsStr {
    fn from(text: &JsStr) -> Self {
        text.clone()
    }
}

impl From<char> for JsStr {
    fn from(character: char) -> Self {
        Self::new(character.encode_utf8(&mut [0; 4]))
    }
}

fn format_i64_bytes(n: i64, buf: &mut [u8; 24]) -> &str {
    let mut v = n.unsigned_abs();
    let mut pos = buf.len();
    loop {
        pos -= 1;
        buf[pos] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    if n < 0 {
        pos -= 1;
        buf[pos] = b'-';
    }
    // safety: buf[pos..] contains only ascii digits and optional '-'
    unsafe { std::str::from_utf8_unchecked(&buf[pos..]) }
}

impl From<JsStr> for String {
    fn from(text: JsStr) -> Self {
        text.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::JsStr;

    #[test]
    fn a_thin_string_reads_back_what_it_was_made_from_and_frees_with_its_last_handle() {
        assert_eq!(std::mem::size_of::<JsStr>(), 8);
        let made = JsStr::from("héllo, wörld");
        let shared = made.clone();
        drop(made);
        assert_eq!(&*shared, "héllo, wörld");
        assert_eq!(shared.len(), "héllo, wörld".len());
        assert_eq!(JsStr::from(""), JsStr::default());
        let (a, b) = (JsStr::from("a"), JsStr::from("b"));
        assert!(a < b);
        assert_eq!(JsStr::from(String::from("x")), "x");
    }

    #[test]
    fn a_string_nothing_else_holds_grows_in_place_and_a_shared_one_is_copied() {
        let mut built = JsStr::from("");
        let mut expected = String::new();
        let mut moves = 0;
        for i in 0..20_000 {
            let piece = JsStr::from(format!("ab{}", i % 7).as_str());
            let before = built.as_ptr();
            built = JsStr::concat_owned(built, &piece);
            moves += usize::from(before != built.as_ptr());
            expected.push_str(&piece);
        }
        assert_eq!(&*built, expected);
        assert!(moves < 200, "{moves} moves");
        let kept = built.clone();
        let grown = JsStr::concat_owned(built, &JsStr::from("é"));
        assert_eq!(&*kept, expected);
        assert_eq!(&*grown, format!("{expected}é"));
        assert_eq!(grown.utf16_len(), expected.len() + 1);
        let wide = JsStr::concat_owned(JsStr::from("ü".repeat(40).as_str()), &JsStr::from("x"));
        assert_eq!(wide.with_utf16_units(<[u16]>::len), 41);
        let wider = JsStr::concat_owned(wide, &JsStr::from("y"));
        assert_eq!(wider.with_utf16_units(<[u16]>::len), 42);
    }

    #[test]
    fn str_pool_batch_round_trips_and_nests() {
        let mut outer = super::StrPoolBatch::take();
        let a = outer.new_ascii("hello");
        let b = outer.new_str("héllo");
        let mut inner = super::StrPoolBatch::take();
        let c = inner.new_ascii("world");
        assert_eq!(&*a, "hello");
        assert_eq!(&*b, "héllo");
        assert_eq!(&*c, "world");
        drop(c);
        drop(inner);
        drop(b);
        drop(a);
        drop(outer);
        let d = JsStr::new_ascii("after");
        assert_eq!(&*d, "after");
    }
}
