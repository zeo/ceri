// compact managed arena and mark-sweep GC heap for script objects, arrays and scopes:
// each runtime owns chunked slabs indexed by 8-byte Copy handles packing (heap_id, gen, slot),
// eliminating per-object Rc/RefCell/Weak allocations and reclaiming empty chunks in bulk

use super::object::{JsObject, ObjectClass, ObjectTemplate, Slot};
use super::vm::{Closure, Frame, Scope};
use super::*;
use std::cell::{Cell, UnsafeCell};
use std::marker::PhantomData;
use std::num::NonZeroU64;
use std::ops::{Deref, DerefMut};

const CHUNK_SHIFT: usize = 10;
const CHUNK_SIZE: usize = 1 << CHUNK_SHIFT;
const CHUNK_MASK: usize = CHUNK_SIZE - 1;

const INDEX_MASK: u64 = 0x00FF_FFFF;
const GEN_SHIFT: u32 = 24;
const GEN_MASK: u64 = 0x00FF_FFFF;
const HEAP_SHIFT: u32 = 48;

const META_GEN_MASK: u32 = 0x00FF_FFFF;
const META_ALIVE: u32 = 1 << 24;
const META_MARKED: u32 = 1 << 25;
const META_PINNED: u32 = 1 << 26;
pub(super) const META_OLD: u32 = 1 << 27;
pub(super) const META_DIRTY: u32 = 1 << 28;
const META_CACHED_SCOPE: u32 = 1 << 29;
const META_IN_INTERIOR: u32 = 1 << 30;

// a quick collection costs mostly what it keeps, so few of them cost less than many
const NURSERY_THRESHOLD: usize = 524_288;
const MINIMUM_THRESHOLD: usize = 524_288;
// how many entries ahead of itself a sweep asks for memory
const SWEEP_AHEAD: usize = 16;
// how many values ahead of a new one memory is asked for
const MAKE_AHEAD: usize = 6;

#[derive(Debug)]
pub(super) struct BorrowError;

#[repr(C)]
pub(super) struct Entry<T> {
    pub(super) meta: Cell<u32>,
    pub(super) borrow: Cell<i32>,
    pub(super) value: UnsafeCell<Option<T>>,
}

pub(super) struct GcRef<'a, T> {
    entry: *const Entry<T>,
    slab_borrows: *const Cell<usize>,
    _marker: PhantomData<&'a T>,
}

impl<T> Deref for GcRef<'_, T> {
    type Target = T;

    #[inline(always)]
    fn deref(&self) -> &T {
        // safety: entry is alive and shared-borrowed; GC never sweeps while active_borrows > 0
        unsafe { (*(*self.entry).value.get()).as_ref().unwrap_unchecked() }
    }
}

impl<T> Drop for GcRef<'_, T> {
    #[inline(always)]
    fn drop(&mut self) {
        unsafe {
            let entry = &*self.entry;
            entry.borrow.set(entry.borrow.get() - 1);
            let borrows = &*self.slab_borrows;
            borrows.set(borrows.get() - 1);
        }
    }
}

pub(super) struct GcRefMut<'a, T> {
    entry: *const Entry<T>,
    slab_borrows: *const Cell<usize>,
    _marker: PhantomData<&'a mut T>,
}

impl<T> Deref for GcRefMut<'_, T> {
    type Target = T;

    #[inline(always)]
    fn deref(&self) -> &T {
        unsafe { (*(*self.entry).value.get()).as_ref().unwrap_unchecked() }
    }
}

impl<T> DerefMut for GcRefMut<'_, T> {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut T {
        unsafe { (*(*self.entry).value.get()).as_mut().unwrap_unchecked() }
    }
}

impl<T> Drop for GcRefMut<'_, T> {
    #[inline(always)]
    fn drop(&mut self) {
        unsafe {
            (*self.entry).borrow.set(0);
            let borrows = &*self.slab_borrows;
            borrows.set(borrows.get() - 1);
        }
    }
}

#[repr(C)]
struct Slab<T> {
    chunks_ptr: Cell<*const *mut Entry<T>>,
    chunks: UnsafeCell<Vec<*mut Entry<T>>>,
    chunk_gen: UnsafeCell<Vec<u32>>,
    free_list: UnsafeCell<Vec<u32>>,
    live: Cell<usize>,
    active_borrows: Cell<usize>,
    pinned_chunks: Cell<usize>,
    // when each slot's value was made, counted in allocations, beside the chunks so entries
    // keep the size compiled code steps through them by
    births: UnsafeCell<Vec<Vec<u64>>>,
    next_birth: Cell<u64>,
    young: UnsafeCell<Vec<u32>>,
    dirty: UnsafeCell<Vec<*const Entry<T>>>,
    old_interior: UnsafeCell<Vec<*const Entry<T>>>,
}

impl<T> Default for Slab<T> {
    fn default() -> Self {
        Self {
            chunks_ptr: Cell::new(std::ptr::null()),
            chunks: UnsafeCell::new(Vec::new()),
            chunk_gen: UnsafeCell::new(Vec::new()),
            free_list: UnsafeCell::new(Vec::new()),
            live: Cell::new(0),
            active_borrows: Cell::new(0),
            pinned_chunks: Cell::new(0),
            births: UnsafeCell::new(Vec::new()),
            next_birth: Cell::new(0),
            young: UnsafeCell::new(Vec::new()),
            dirty: UnsafeCell::new(Vec::new()),
            old_interior: UnsafeCell::new(Vec::new()),
        }
    }
}

impl<T> Drop for Slab<T> {
    fn drop(&mut self) {
        let chunks = self.chunks.get_mut();
        for &ptr in chunks.iter() {
            if !ptr.is_null() {
                let slice_ptr = std::ptr::slice_from_raw_parts_mut(ptr, CHUNK_SIZE);
                // safety: each non-null pointer came from Box::into_raw of length CHUNK_SIZE
                drop(unsafe { Box::from_raw(slice_ptr) });
            }
        }
    }
}

impl<T> Slab<T> {
    #[inline(always)]
    fn alloc(&self, value: T) -> (u32, u32) {
        let free_list = unsafe { &mut *self.free_list.get() };
        let index = match free_list.pop() {
            Some(index) => index,
            None => self.grow(),
        };
        // collections are rare enough for the memory of what they freed to have left the caches
        if let Some(&soon) = free_list.iter().nth_back(MAKE_AHEAD) {
            let base =
                unsafe { *(&*self.chunks.get()).get_unchecked(soon as usize >> CHUNK_SHIFT) };
            fetch_ahead(base.wrapping_add(soon as usize & CHUNK_MASK));
        }
        let chunk = (index as usize) >> CHUNK_SHIFT;
        let offset = (index as usize) & CHUNK_MASK;
        let entry = unsafe {
            let base = *(&*self.chunks.get()).get_unchecked(chunk);
            &*base.add(offset)
        };
        let epoch = entry.meta.get() & META_GEN_MASK;
        debug_assert!(
            epoch != 0 && (entry.meta.get() & META_ALIVE) == 0 && entry.borrow.get() == 0
        );
        unsafe {
            *entry.value.get() = Some(value);
            *(&mut *self.births.get())
                .get_unchecked_mut(chunk)
                .get_unchecked_mut(offset) = self.next_birth.get();
        }
        self.next_birth.set(self.next_birth.get() + 1);
        entry.meta.set(epoch | META_ALIVE);
        self.live.set(self.live.get() + 1);
        unsafe { (&mut *self.young.get()).push(index) };
        (index, epoch)
    }

    #[inline]
    fn free_slot(&self, index: u32, expected_gen: u32) -> bool {
        self.take_free_slot(index, expected_gen).is_some()
    }

    #[inline(always)]
    fn take_free_slot(&self, index: u32, expected_gen: u32) -> Option<T> {
        let entry = self.entry_if_alive(index, expected_gen)?;
        let entry = unsafe { &*entry };
        if entry.borrow.get() != 0 {
            return None;
        }
        let meta = entry.meta.get();
        if (meta & META_PINNED) != 0 {
            return None;
        }
        let taken = unsafe { (*entry.value.get()).take() };
        let mut next_gen = ((meta & META_GEN_MASK) + 1) & META_GEN_MASK;
        if next_gen == 0 {
            next_gen = 1;
        }
        entry.meta.set(next_gen);
        self.live.set(self.live.get() - 1);
        unsafe {
            (&mut *self.free_list.get()).push(index);
        }
        // calls make and free their scopes in turn without bringing on a collection
        let young = unsafe { &mut *self.young.get() };
        while young.last().is_some_and(|&last| {
            let base =
                unsafe { *(&*self.chunks.get()).get_unchecked(last as usize >> CHUNK_SHIFT) };
            (unsafe { (*base.add(last as usize & CHUNK_MASK)).meta.get() } & META_ALIVE) == 0
        }) {
            young.pop();
        }
        taken
    }

    #[cold]
    #[inline(never)]
    fn grow(&self) -> u32 {
        let chunks = unsafe { &mut *self.chunks.get() };
        let chunk_gen = unsafe { &mut *self.chunk_gen.get() };
        let free_list = unsafe { &mut *self.free_list.get() };
        let slot = match chunks.iter().position(|ptr| ptr.is_null()) {
            Some(slot) => slot,
            None => {
                let slot = chunks.len();
                assert!(
                    (slot << CHUNK_SHIFT) <= INDEX_MASK as usize,
                    "script arena exceeded slot limit"
                );
                chunks.push(std::ptr::null_mut());
                chunk_gen.push(1);
                unsafe { &mut *self.births.get() }.push(Vec::new());
                slot
            }
        };
        let births = unsafe { &mut *self.births.get() };
        births[slot] = vec![0; CHUNK_SIZE];
        let initial_gen = chunk_gen[slot];
        let mut entries: Vec<Entry<T>> = Vec::with_capacity(CHUNK_SIZE);
        for _ in 0..CHUNK_SIZE {
            entries.push(Entry {
                meta: Cell::new(initial_gen),
                borrow: Cell::new(0),
                value: UnsafeCell::new(None),
            });
        }
        let ptr = Box::into_raw(entries.into_boxed_slice()) as *mut Entry<T>;
        chunks[slot] = ptr;
        self.chunks_ptr.set(chunks.as_ptr());
        let base_index = (slot << CHUNK_SHIFT) as u32;
        free_list.reserve(CHUNK_SIZE - 1);
        for offset in (1..CHUNK_SIZE as u32).rev() {
            free_list.push(base_index + offset);
        }
        base_index
    }

    #[inline(always)]
    fn entry_if_alive(&self, index: u32, expected_gen: u32) -> Option<*const Entry<T>> {
        let chunk = (index as usize) >> CHUNK_SHIFT;
        let offset = (index as usize) & CHUNK_MASK;
        let chunks = unsafe { &*self.chunks.get() };
        let base = *chunks.get(chunk)?;
        if base.is_null() {
            return None;
        }
        let entry = unsafe { base.add(offset) };
        let meta = unsafe { (*entry).meta.get() };
        if (meta & (META_ALIVE | META_GEN_MASK)) == (META_ALIVE | expected_gen) {
            Some(entry)
        } else {
            None
        }
    }

    #[inline(always)]
    fn entry_live(&self, index: u32, expected_gen: u32) -> *const Entry<T> {
        let chunk = (index as usize) >> CHUNK_SHIFT;
        let offset = (index as usize) & CHUNK_MASK;
        let entry = unsafe {
            let base = *self.chunks_ptr.get().add(chunk);
            base.add(offset)
        };
        // a handle the collector did not know of must end the page, and not read what is there now
        let meta = unsafe { (*entry).meta.get() };
        if (meta & (META_ALIVE | META_GEN_MASK)) != (META_ALIVE | expected_gen) {
            outlived();
        }
        entry
    }

    #[inline(always)]
    fn borrow<'a>(&'a self, index: u32, epoch: u32) -> GcRef<'a, T> {
        let entry = self.entry_live(index, epoch);
        let state = unsafe { (*entry).borrow.get() };
        assert!(state >= 0, "already mutably borrowed");
        unsafe { (*entry).borrow.set(state + 1) };
        self.active_borrows.set(self.active_borrows.get() + 1);
        GcRef {
            entry,
            slab_borrows: &self.active_borrows,
            _marker: PhantomData,
        }
    }

    #[inline(always)]
    fn try_borrow<'a>(&'a self, index: u32, epoch: u32) -> Result<GcRef<'a, T>, BorrowError> {
        let Some(entry) = self.entry_if_alive(index, epoch) else {
            return Err(BorrowError);
        };
        let state = unsafe { (*entry).borrow.get() };
        if state < 0 {
            return Err(BorrowError);
        }
        unsafe { (*entry).borrow.set(state + 1) };
        self.active_borrows.set(self.active_borrows.get() + 1);
        Ok(GcRef {
            entry,
            slab_borrows: &self.active_borrows,
            _marker: PhantomData,
        })
    }

    #[inline(always)]
    fn borrow_mut<'a>(&'a self, index: u32, epoch: u32) -> GcRefMut<'a, T> {
        let entry = self.entry_live(index, epoch);
        let state = unsafe { (*entry).borrow.get() };
        assert!(state == 0, "already borrowed");
        self.mark_dirty(entry);
        unsafe { (*entry).borrow.set(-1) };
        self.active_borrows.set(self.active_borrows.get() + 1);
        GcRefMut {
            entry,
            slab_borrows: &self.active_borrows,
            _marker: PhantomData,
        }
    }

    #[inline(always)]
    fn mark_dirty(&self, entry: *const Entry<T>) {
        let meta = unsafe { (*entry).meta.get() };
        if (meta & (META_OLD | META_DIRTY)) == META_OLD {
            self.mark_dirty_cold(entry, meta);
        }
    }

    #[cold]
    #[inline(never)]
    fn mark_dirty_cold(&self, entry: *const Entry<T>, meta: u32) {
        if (meta & (META_ALIVE | META_OLD | META_DIRTY)) == (META_ALIVE | META_OLD) {
            unsafe {
                (*entry).meta.set(meta | META_DIRTY);
                (&mut *self.dirty.get()).push(entry);
            }
        }
    }

    #[inline(always)]
    fn mark_in_interior(&self, entry: *const Entry<T>) {
        let meta = unsafe { (*entry).meta.get() };
        if (meta & (META_ALIVE | META_OLD | META_IN_INTERIOR)) == (META_ALIVE | META_OLD) {
            unsafe {
                (*entry).meta.set(meta | META_IN_INTERIOR);
                (&mut *self.old_interior.get()).push(entry);
            }
        }
    }

    #[inline]
    fn is_alive(&self, index: u32, epoch: u32) -> bool {
        self.entry_if_alive(index, epoch).is_some()
    }

    #[inline]
    fn is_marked(&self, index: u32, epoch: u32, minor: bool) -> bool {
        let Some(entry) = self.entry_if_alive(index, epoch) else {
            return false;
        };
        let meta = unsafe { (*entry).meta.get() };
        let mask = if minor {
            META_MARKED | META_OLD | META_PINNED
        } else {
            META_MARKED | META_PINNED
        };
        (meta & mask) != 0
    }

    fn pin_all(&self, needs_interior: impl Fn(&T) -> bool) -> usize {
        let chunks = unsafe { &*self.chunks.get() };
        self.pinned_chunks.set(chunks.len());
        unsafe {
            (&mut *self.young.get()).clear();
            (&mut *self.dirty.get()).clear();
        }
        let mut pinned = 0usize;
        let old_interior = unsafe { &mut *self.old_interior.get() };
        for &ptr in chunks {
            if ptr.is_null() {
                continue;
            }
            for offset in 0..CHUNK_SIZE {
                let entry_ptr = unsafe { ptr.add(offset) };
                let entry = unsafe { &*entry_ptr };
                let meta = entry.meta.get();
                if (meta & META_ALIVE) != 0 {
                    let mut next_meta = (meta & !META_DIRTY) | META_PINNED | META_OLD;
                    if (next_meta & META_IN_INTERIOR) == 0 {
                        let wants_interior = (next_meta & META_CACHED_SCOPE) != 0
                            || unsafe { (*entry.value.get()).as_ref() }
                                .is_some_and(&needs_interior);
                        if wants_interior {
                            next_meta |= META_IN_INTERIOR;
                            old_interior.push(entry_ptr);
                        }
                    }
                    entry.meta.set(next_meta);
                    pinned += 1;
                }
            }
        }
        pinned
    }

    fn push_dirty_and_interior(
        &self,
        needs_interior: impl Fn(&T) -> bool,
        out: &mut Vec<*const Entry<T>>,
    ) {
        let dirty = unsafe { &mut *self.dirty.get() };
        let old_interior = unsafe { &mut *self.old_interior.get() };
        for entry in dirty.drain(..) {
            let meta = unsafe { (*entry).meta.get() };
            if (meta & (META_ALIVE | META_OLD)) == (META_ALIVE | META_OLD) {
                unsafe { (*entry).meta.set(meta & !META_DIRTY) };
                // skip entries already in old_interior so each old root is pushed once
                if (meta & META_IN_INTERIOR) != 0 {
                    continue;
                }
                // what was written may itself change later without a word to the heap, as a
                // promise does once it settles
                if unsafe { (*(*entry).value.get()).as_ref() }.is_some_and(&needs_interior) {
                    unsafe { (*entry).meta.set((*entry).meta.get() | META_IN_INTERIOR) };
                    old_interior.push(entry);
                } else {
                    out.push(entry);
                }
            }
        }
        old_interior.retain(|&entry| {
            let meta = unsafe { (*entry).meta.get() };
            if (meta & (META_ALIVE | META_OLD)) == (META_ALIVE | META_OLD) {
                out.push(entry);
                true
            } else {
                false
            }
        });
    }

    // what was made since a floor and is still there, by index and generation
    fn young_from(&self, floor: u64) -> Vec<(u32, u32)> {
        let chunks = unsafe { &*self.chunks.get() };
        let births = unsafe { &*self.births.get() };
        let young = unsafe { &*self.young.get() };
        (young.iter())
            .filter_map(|&index| {
                let (chunk, offset) = (index as usize >> CHUNK_SHIFT, index as usize & CHUNK_MASK);
                let base = chunks[chunk];
                if base.is_null() || births[chunk][offset] < floor {
                    return None;
                }
                let meta = unsafe { (*base.add(offset)).meta.get() };
                (meta & META_ALIVE != 0).then_some((index, meta & META_GEN_MASK))
            })
            .collect()
    }

    fn push_young_born_before(&self, floor: u64, out: &mut Vec<*const Entry<T>>) {
        let chunks = unsafe { &*self.chunks.get() };
        let births = unsafe { &*self.births.get() };
        let young = unsafe { &*self.young.get() };
        for &index in young {
            let chunk = (index as usize) >> CHUNK_SHIFT;
            let offset = (index as usize) & CHUNK_MASK;
            let base = unsafe { *chunks.get_unchecked(chunk) };
            if base.is_null() {
                continue;
            }
            let entry = unsafe { base.add(offset) };
            let meta = unsafe { (*entry).meta.get() };
            if (meta & (META_ALIVE | META_OLD | META_PINNED | META_MARKED)) == META_ALIVE
                && unsafe { *births.get_unchecked(chunk).get_unchecked(offset) } < floor
            {
                unsafe { (*entry).meta.set(meta | META_MARKED) };
                out.push(entry);
            }
        }
    }

    fn sweep_young(
        &self,
        needs_interior: impl Fn(&T) -> bool,
        fetch_contents: impl Fn(&T),
        mut on_dead: impl FnMut(&mut T),
    ) -> (usize, usize) {
        if self.active_borrows.get() != 0 {
            return (0, 0);
        }
        let chunks = unsafe { &*self.chunks.get() };
        let free_list = unsafe { &mut *self.free_list.get() };
        let old_interior = unsafe { &mut *self.old_interior.get() };
        let mut young = std::mem::take(unsafe { &mut *self.young.get() });
        let mut swept = 0usize;
        let mut promoted = 0usize;
        let mut live = self.live.get();
        let entry_of = |index: u32| {
            let chunk = unsafe { *chunks.get_unchecked((index as usize) >> CHUNK_SHIFT) };
            (!chunk.is_null()).then(|| unsafe { chunk.add((index as usize) & CHUNK_MASK) })
        };
        for (at, &index) in young.iter().enumerate() {
            if at % CHUNK_SIZE == 0 {
                crate::host::between::pause();
            }
            if let Some(far) = young.get(at + SWEEP_AHEAD).and_then(|&far| entry_of(far)) {
                fetch_ahead(far);
            }
            if let Some(near) = young
                .get(at + SWEEP_AHEAD / 2)
                .and_then(|&near| entry_of(near))
                && let Some(value) = unsafe { (*(*near).value.get()).as_ref() }
            {
                fetch_contents(value);
            }
            let chunk = (index as usize) >> CHUNK_SHIFT;
            let offset = (index as usize) & CHUNK_MASK;
            let base = unsafe { *chunks.get_unchecked(chunk) };
            if base.is_null() {
                continue;
            }
            let entry_ptr = unsafe { base.add(offset) };
            let entry = unsafe { &*entry_ptr };
            let meta = entry.meta.get();
            if (meta & (META_ALIVE | META_OLD | META_PINNED)) != META_ALIVE {
                continue;
            }
            if (meta & META_MARKED) != 0 {
                let mut next_meta = (meta & !(META_MARKED | META_DIRTY)) | META_OLD;
                if (next_meta & META_IN_INTERIOR) == 0 {
                    let wants_interior = (next_meta & META_CACHED_SCOPE) != 0
                        || unsafe { (*entry.value.get()).as_ref() }.is_some_and(&needs_interior);
                    if wants_interior {
                        next_meta |= META_IN_INTERIOR;
                        old_interior.push(entry_ptr);
                    }
                }
                entry.meta.set(next_meta);
                promoted += 1;
            } else {
                unsafe {
                    if let Some(val) = (*entry.value.get()).as_mut() {
                        on_dead(val);
                    }
                    *entry.value.get() = None;
                }
                let mut next_gen = ((meta & META_GEN_MASK) + 1) & META_GEN_MASK;
                if next_gen == 0 {
                    next_gen = 1;
                }
                entry.meta.set(next_gen);
                free_list.push(index);
                live -= 1;
                swept += 1;
            }
        }
        young.clear();
        unsafe { *self.young.get() = young };
        self.live.set(live);
        (swept, promoted)
    }

    fn push_pinned(&self, out: &mut Vec<*const Entry<T>>) {
        let chunks = unsafe { &*self.chunks.get() };
        let limit = self.pinned_chunks.get().min(chunks.len());
        for &ptr in &chunks[..limit] {
            if ptr.is_null() {
                continue;
            }
            for offset in 0..CHUNK_SIZE {
                let entry = unsafe { ptr.add(offset) };
                let meta = unsafe { (*entry).meta.get() };
                if (meta & (META_ALIVE | META_PINNED)) == (META_ALIVE | META_PINNED)
                    && (meta & META_MARKED) == 0
                {
                    unsafe { (*entry).meta.set(meta | META_MARKED) };
                    out.push(entry);
                }
            }
        }
    }

    // marks every live value made before floor as a root, for a collection that may free only
    // what came after
    fn push_born_before(&self, floor: u64, out: &mut Vec<*const Entry<T>>) {
        let chunks = unsafe { &*self.chunks.get() };
        let births = unsafe { &*self.births.get() };
        for (&ptr, born) in chunks.iter().zip(births) {
            if ptr.is_null() {
                continue;
            }
            for (offset, &birth) in born.iter().enumerate() {
                let entry = unsafe { ptr.add(offset) };
                let meta = unsafe { (*entry).meta.get() };
                if birth < floor && (meta & (META_ALIVE | META_MARKED)) == META_ALIVE {
                    unsafe { (*entry).meta.set(meta | META_MARKED) };
                    out.push(entry);
                }
            }
        }
    }

    fn sweep_with(
        &self,
        needs_interior: impl Fn(&T) -> bool,
        mut on_dead: impl FnMut(&mut T),
    ) -> usize {
        if self.active_borrows.get() != 0 {
            return 0;
        }
        unsafe {
            (&mut *self.young.get()).clear();
            (&mut *self.dirty.get()).clear();
        }
        let old_interior = unsafe { &mut *self.old_interior.get() };
        old_interior.clear();
        let chunks = unsafe { &mut *self.chunks.get() };
        let chunk_gen = unsafe { &mut *self.chunk_gen.get() };
        let births = unsafe { &mut *self.births.get() };
        let free_list = unsafe { &mut *self.free_list.get() };
        free_list.clear();
        let mut swept = 0usize;
        let mut total_live = 0usize;
        for (chunk_idx, ptr) in chunks.iter_mut().enumerate() {
            if ptr.is_null() {
                continue;
            }
            crate::host::between::pause();
            let base = *ptr;
            let base_index = (chunk_idx << CHUNK_SHIFT) as u32;
            let free_mark = free_list.len();
            free_list.reserve(CHUNK_SIZE);
            let mut free_ptr = unsafe { free_list.as_mut_ptr().add(free_mark) };
            let mut free_added = 0usize;
            let mut survivors = 0usize;
            let mut max_gen = chunk_gen[chunk_idx];
            for offset in 0..CHUNK_SIZE {
                let entry_ptr = unsafe { base.add(offset) };
                let entry = unsafe { &*entry_ptr };
                let meta = entry.meta.get();
                if (meta & META_ALIVE) == 0 {
                    unsafe {
                        free_ptr.write(base_index + offset as u32);
                        free_ptr = free_ptr.add(1);
                    }
                    free_added += 1;
                    continue;
                }
                if (meta & (META_MARKED | META_PINNED)) != 0 {
                    let mut next_meta =
                        (meta & !(META_MARKED | META_DIRTY | META_IN_INTERIOR)) | META_OLD;
                    let wants_interior = (next_meta & META_CACHED_SCOPE) != 0
                        || unsafe { (*entry.value.get()).as_ref() }.is_some_and(&needs_interior);
                    if wants_interior {
                        next_meta |= META_IN_INTERIOR;
                        old_interior.push(entry_ptr);
                    }
                    entry.meta.set(next_meta);
                    survivors += 1;
                } else {
                    unsafe {
                        if let Some(val) = (*entry.value.get()).as_mut() {
                            on_dead(val);
                        }
                        *entry.value.get() = None;
                    }
                    let mut next_gen = ((meta & META_GEN_MASK) + 1) & META_GEN_MASK;
                    if next_gen == 0 {
                        next_gen = 1;
                    }
                    max_gen = max_gen.max(next_gen);
                    entry.meta.set(next_gen);
                    unsafe {
                        free_ptr.write(base_index + offset as u32);
                        free_ptr = free_ptr.add(1);
                    }
                    free_added += 1;
                    swept += 1;
                }
            }
            if survivors == 0 {
                let slice_ptr = std::ptr::slice_from_raw_parts_mut(base, CHUNK_SIZE);
                drop(unsafe { Box::from_raw(slice_ptr) });
                *ptr = std::ptr::null_mut();
                births[chunk_idx] = Vec::new();
                let mut next_chunk_gen = (max_gen + 1) & META_GEN_MASK;
                if next_chunk_gen == 0 {
                    next_chunk_gen = 1;
                }
                chunk_gen[chunk_idx] = next_chunk_gen;
            } else {
                unsafe {
                    free_list.set_len(free_mark + free_added);
                }
                total_live += survivors;
            }
        }
        // pop from lowest chunks first so high chunks drain to zero and return to the OS
        free_list.reverse();
        free_list.shrink_to(free_list.len().max(4096));
        self.live.set(total_live);
        swept
    }
}

#[cold]
#[inline(never)]
fn outlived() -> ! {
    panic!("a script value outlived what it refers to")
}

#[inline(always)]
fn slot_bucket(len: usize) -> Option<(usize, usize)> {
    if len <= 4 {
        Some((0, 4))
    } else if len <= 8 {
        Some((1, 8))
    } else if len <= 16 {
        Some((2, 16))
    } else if len <= 32 {
        Some((3, 32))
    } else {
        None
    }
}

#[repr(C)]
pub(super) struct Heap {
    pub(super) id: u16,
    objects: Slab<JsObject>,
    arrays: Slab<ArrayData>,
    scopes: Slab<Scope>,
    // the realm whose code runs, which new arrays belong to
    realm: Cell<u16>,
    allocs_since_gc: Cell<usize>,
    swept: Cell<bool>,
    gc_threshold: Cell<usize>,
    old_threshold: Cell<usize>,
    old_live: Cell<usize>,
    // the held bytes past which a collection is due
    held_ceiling: Cell<usize>,
    // size-bucketed recycled scope slot vectors (caps 4/8/16/32) avoiding reallocs on reuse
    slot_pool: UnsafeCell<[Vec<Vec<Value>>; 4]>,
    // recycled 4-slot JsObject property buffers avoiding mimalloc churn on descriptors and small objects
    prop_slot4_pool: UnsafeCell<Vec<*mut super::object::Slot>>,
    // recycled 4-slot ArrayVec buffers avoiding mimalloc churn on small array literals and rest args
    array4_pool: UnsafeCell<Vec<*mut Value>>,
    error_stacks: UnsafeCell<HashMap<NonZeroU64, JsStr>>,
    lookups: UnsafeCell<Option<super::lookups::Lookups>>,
    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "windows", target_os = "linux")
    ))]
    jit_pool: UnsafeCell<super::jit::JitPool>,
}

#[cfg(all(
    target_arch = "x86_64",
    any(target_os = "windows", target_os = "linux")
))]
impl Heap {
    pub(super) const OFF_ID: usize = std::mem::offset_of!(Self, id);
    pub(super) const OFF_OBJECTS_CHUNKS: usize =
        std::mem::offset_of!(Self, objects) + std::mem::offset_of!(Slab<JsObject>, chunks_ptr);
    pub(super) const OFF_ARRAYS_CHUNKS: usize =
        std::mem::offset_of!(Self, arrays) + std::mem::offset_of!(Slab<ArrayData>, chunks_ptr);

    #[inline]
    pub(super) fn jit_pool_ptr(&self) -> *mut super::jit::JitPool {
        self.jit_pool.get()
    }
}

impl Drop for Heap {
    fn drop(&mut self) {
        let pool = self.prop_slot4_pool.get_mut();
        for ptr in pool.drain(..) {
            // safety: every pooled pointer came from Vec::<Slot>::with_capacity(4)
            drop(unsafe { Vec::from_raw_parts(ptr, 0, 4) });
        }
        let apool = self.array4_pool.get_mut();
        for ptr in apool.drain(..) {
            // safety: every pooled pointer came from Vec::<Value>::with_capacity(4)
            drop(unsafe { Vec::from_raw_parts(ptr, 0, 4) });
        }
    }
}

impl Heap {
    #[inline]
    pub(super) fn birth_floor(&self) -> [u64; 3] {
        [
            self.objects.next_birth.get(),
            self.arrays.next_birth.get(),
            self.scopes.next_birth.get(),
        ]
    }

    #[inline(always)]
    pub(super) fn lookups(&self) -> *mut super::lookups::Lookups {
        // safety: single-threaded, and the caller holds no reference from an earlier call
        unsafe { (*self.lookups.get()).get_or_insert_default() }
    }

    fn new(id: u16) -> Box<Self> {
        Box::new(Self {
            id,
            objects: Slab::default(),
            arrays: Slab::default(),
            scopes: Slab::default(),
            allocs_since_gc: Cell::new(0),
            realm: Cell::new(0),
            swept: Cell::new(false),
            gc_threshold: Cell::new(NURSERY_THRESHOLD),
            old_threshold: Cell::new(MINIMUM_THRESHOLD),
            old_live: Cell::new(0),
            held_ceiling: Cell::new(HELD_HEADROOM),
            slot_pool: UnsafeCell::new([const { Vec::new() }; 4]),
            prop_slot4_pool: UnsafeCell::new(Vec::new()),
            array4_pool: UnsafeCell::new(Vec::new()),
            error_stacks: UnsafeCell::new(HashMap::default()),
            lookups: UnsafeCell::new(None),
            #[cfg(all(
                target_arch = "x86_64",
                any(target_os = "windows", target_os = "linux")
            ))]
            jit_pool: UnsafeCell::new(super::jit::JitPool::default()),
        })
    }

    #[inline(always)]
    pub(super) fn pop_prop_slot4(&self) -> std::ptr::NonNull<super::object::Slot> {
        let pool = unsafe { &mut *self.prop_slot4_pool.get() };
        if let Some(&soon) = pool.iter().nth_back(MAKE_AHEAD) {
            fetch_ahead(soon);
        }
        if let Some(ptr) = pool.pop() {
            // safety: pooled pointers are non-null allocations of capacity 4
            return unsafe { std::ptr::NonNull::new_unchecked(ptr) };
        }
        let mut vec = std::mem::ManuallyDrop::new(Vec::<super::object::Slot>::with_capacity(4));
        std::ptr::NonNull::new(vec.as_mut_ptr()).expect("vec pointer is non-null")
    }

    #[inline(always)]
    pub(super) fn recycle_prop_slot4(&self, ptr: *mut super::object::Slot) -> bool {
        const PROP_SLOT4_POOL_CAP: usize = 4_096;
        let pool = unsafe { &mut *self.prop_slot4_pool.get() };
        if pool.len() < PROP_SLOT4_POOL_CAP {
            pool.push(ptr);
            true
        } else {
            false
        }
    }

    #[inline(always)]
    pub(super) fn pop_array4(&self) -> std::ptr::NonNull<Value> {
        let pool = unsafe { &mut *self.array4_pool.get() };
        if let Some(ptr) = pool.pop() {
            // safety: pooled pointers are non-null allocations of capacity 4
            return unsafe { std::ptr::NonNull::new_unchecked(ptr) };
        }
        let mut vec = std::mem::ManuallyDrop::new(Vec::<Value>::with_capacity(4));
        std::ptr::NonNull::new(vec.as_mut_ptr()).expect("vec pointer is non-null")
    }

    #[inline(always)]
    pub(super) fn recycle_array4(&self, ptr: *mut Value) -> bool {
        const ARRAY4_POOL_CAP: usize = 4_096;
        let pool = unsafe { &mut *self.array4_pool.get() };
        if pool.len() < ARRAY4_POOL_CAP {
            pool.push(ptr);
            true
        } else {
            false
        }
    }

    #[inline(always)]
    fn pop_slot_vec(&self, len: usize) -> Vec<Value> {
        if let Some((bucket, cap)) = slot_bucket(len) {
            let pool = unsafe { &mut (*self.slot_pool.get())[bucket] };
            if let Some(soon) = pool.iter().nth_back(MAKE_AHEAD) {
                fetch_ahead(soon.as_ptr());
            }
            if let Some(reused) = pool.pop() {
                debug_assert!(reused.capacity() >= len);
                return reused;
            }
            return Vec::with_capacity(cap);
        }
        Vec::with_capacity(len)
    }

    #[inline(always)]
    pub(super) fn alloc_scope_slots(&self, len: usize, uninit: bool) -> Vec<Value> {
        if len == 0 {
            return Vec::new();
        }
        let mut buf = self.pop_slot_vec(len);
        unsafe {
            let ptr = buf.as_mut_ptr();
            if uninit {
                for i in 0..len {
                    std::ptr::write(ptr.add(i), Value::Uninitialized);
                }
            } else {
                // unroll small scope slot fills so llvm emits inline stores instead of memset
                match len {
                    1 => std::ptr::write(ptr, Value::Undefined),
                    2 => {
                        std::ptr::write(ptr, Value::Undefined);
                        std::ptr::write(ptr.add(1), Value::Undefined);
                    }
                    3 => {
                        std::ptr::write(ptr, Value::Undefined);
                        std::ptr::write(ptr.add(1), Value::Undefined);
                        std::ptr::write(ptr.add(2), Value::Undefined);
                    }
                    4 => {
                        std::ptr::write(ptr, Value::Undefined);
                        std::ptr::write(ptr.add(1), Value::Undefined);
                        std::ptr::write(ptr.add(2), Value::Undefined);
                        std::ptr::write(ptr.add(3), Value::Undefined);
                    }
                    5 => {
                        for i in 0..5 {
                            std::ptr::write(ptr.add(i), Value::Undefined);
                        }
                    }
                    6 => {
                        for i in 0..6 {
                            std::ptr::write(ptr.add(i), Value::Undefined);
                        }
                    }
                    7 => {
                        for i in 0..7 {
                            std::ptr::write(ptr.add(i), Value::Undefined);
                        }
                    }
                    8 => {
                        for i in 0..8 {
                            std::ptr::write(ptr.add(i), Value::Undefined);
                        }
                    }
                    _ => {
                        for i in 0..len {
                            std::ptr::write(ptr.add(i), Value::Undefined);
                        }
                    }
                }
            }
            buf.set_len(len);
        }
        buf
    }

    #[inline]
    pub(super) fn clone_scope_slots(&self, src: &[Value]) -> Vec<Value> {
        let len = src.len();
        if len == 0 {
            return Vec::new();
        }
        let mut buf = self.pop_slot_vec(len);
        unsafe {
            let dst = buf.as_mut_ptr();
            let sp = src.as_ptr();
            for i in 0..len {
                let val = &*sp.add(i);
                if val.is_copy() {
                    std::ptr::copy_nonoverlapping(val as *const Value, dst.add(i), 1);
                } else {
                    std::ptr::write(dst.add(i), val.clone());
                }
            }
            buf.set_len(len);
        }
        buf
    }

    #[inline(always)]
    pub(super) fn recycle_scope_slots(&self, mut slots: Vec<Value>) {
        let len = slots.len();
        let ptr = slots.as_mut_ptr();
        // safety: shrink len to 0 before dropping so unwind cannot double-drop
        unsafe {
            slots.set_len(0);
            for i in 0..len {
                let slot = ptr.add(i);
                if !(*slot).is_copy() {
                    std::ptr::read(slot).fast_drop();
                }
            }
        }
        let cap = slots.capacity();
        if cap > 0
            && let Some((bucket, expected)) = slot_bucket(cap)
            && cap >= expected
        {
            let pool = unsafe { &mut (*self.slot_pool.get())[bucket] };
            // about two megabytes of each size
            if pool.len() < (131_072 / expected) {
                pool.push(slots);
            }
        }
    }

    fn raise_held_ceiling(&self) {
        let held = held_bytes();
        self.held_ceiling
            .set(held.saturating_add((held / 4).clamp(32 * 1024 * 1024, 128 * 1024 * 1024)));
    }

    #[inline]
    fn live_count(&self) -> usize {
        self.objects.live.get() + self.arrays.live.get() + self.scopes.live.get()
    }

    #[inline]
    fn active_borrows(&self) -> usize {
        self.objects.active_borrows.get()
            + self.arrays.active_borrows.get()
            + self.scopes.active_borrows.get()
    }

    // direct non-reentrant accessors used inside run_fast where no GC or overlapping borrow
    // can happen during the reference lifetime
    #[inline(always)]
    pub(super) unsafe fn scope_at_ref(&self, start: &ScopeRef, depth: u16) -> Option<&Scope> {
        let mut raw = start.0;
        let mut steps = depth;
        loop {
            let (heap_id, epoch, index) = unpack_handle(raw);
            if heap_id != self.id {
                return None;
            }
            let entry = self.scopes.entry_live(index, epoch);
            if unsafe { (*entry).borrow.get() } < 0 {
                return None;
            }
            let scope = unsafe { (*(*entry).value.get()).as_ref().unwrap_unchecked() };
            if steps == 0 {
                return Some(scope);
            }
            raw = scope.parent.as_ref()?.0;
            steps -= 1;
        }
    }

    #[inline(always)]
    #[allow(clippy::mut_from_ref)]
    pub(super) unsafe fn scope_at_mut(&self, start: &ScopeRef, depth: u16) -> Option<&mut Scope> {
        let mut raw = start.0;
        let mut steps = depth;
        loop {
            let (heap_id, epoch, index) = unpack_handle(raw);
            if heap_id != self.id {
                return None;
            }
            let entry = self.scopes.entry_live(index, epoch);
            if steps == 0 {
                if unsafe { (*entry).borrow.get() } != 0 {
                    return None;
                }
                self.scopes.mark_dirty(entry);
                return Some(unsafe { (*(*entry).value.get()).as_mut().unwrap_unchecked() });
            }
            if unsafe { (*entry).borrow.get() } < 0 {
                return None;
            }
            let scope = unsafe { (*(*entry).value.get()).as_ref().unwrap_unchecked() };
            raw = scope.parent.as_ref()?.0;
            steps -= 1;
        }
    }

    #[inline(always)]
    pub(super) unsafe fn scope_slots_fast(
        &self,
        scope_ref: &ScopeRef,
    ) -> Option<(*mut Value, usize, Option<ScopeRef>)> {
        let (heap_id, epoch, index) = unpack_handle(scope_ref.0);
        if heap_id != self.id {
            return None;
        }
        let entry = self.scopes.entry_live(index, epoch);
        if unsafe { (*entry).borrow.get() } != 0 {
            return None;
        }
        let meta = unsafe { (*entry).meta.get() };
        if (meta & META_CACHED_SCOPE) == 0 {
            unsafe { (*entry).meta.set(meta | META_CACHED_SCOPE) };
        }
        if (meta & META_OLD) != 0 {
            self.scopes.mark_in_interior(entry);
        }
        let scope = unsafe { (*(*entry).value.get()).as_mut().unwrap_unchecked() };
        if scope.layout.grows {
            Some((std::ptr::null_mut(), 0, scope.parent.clone()))
        } else {
            Some((
                scope.slots.as_mut_ptr(),
                scope.slots.len(),
                scope.parent.clone(),
            ))
        }
    }

    #[inline(always)]
    pub(super) unsafe fn mark_scope_cached(&self, scope_ref: &ScopeRef) {
        let (heap_id, epoch, index) = unpack_handle(scope_ref.0);
        if heap_id != self.id {
            return;
        }
        let entry = self.scopes.entry_live(index, epoch);
        let meta = unsafe { (*entry).meta.get() };
        if (meta & META_CACHED_SCOPE) == 0 {
            unsafe { (*entry).meta.set(meta | META_CACHED_SCOPE) };
        }
        if (meta & META_OLD) != 0 {
            self.scopes.mark_in_interior(entry);
        }
    }

    #[inline(always)]
    pub(super) unsafe fn object_ref(&self, handle: &ObjectHandle) -> Option<&JsObject> {
        let (heap_id, epoch, index) = unpack_handle(handle.0);
        if heap_id != self.id {
            return None;
        }
        let entry = self.objects.entry_live(index, epoch);
        if unsafe { (*entry).borrow.get() } < 0 {
            return None;
        }
        Some(unsafe { (*(*entry).value.get()).as_ref().unwrap_unchecked() })
    }

    #[inline(always)]
    #[allow(clippy::mut_from_ref)]
    pub(super) unsafe fn object_mut(&self, handle: &ObjectHandle) -> Option<&mut JsObject> {
        let (heap_id, epoch, index) = unpack_handle(handle.0);
        if heap_id != self.id {
            return None;
        }
        let entry = self.objects.entry_live(index, epoch);
        if unsafe { (*entry).borrow.get() } != 0 {
            return None;
        }
        self.objects.mark_dirty(entry);
        Some(unsafe { (*(*entry).value.get()).as_mut().unwrap_unchecked() })
    }

    #[inline(always)]
    pub(super) unsafe fn array_ref(&self, handle: &ArrayHandle) -> Option<&ArrayData> {
        let (heap_id, epoch, index) = unpack_handle(handle.0);
        if heap_id != self.id {
            return None;
        }
        let entry = self.arrays.entry_live(index, epoch);
        if unsafe { (*entry).borrow.get() } < 0 {
            return None;
        }
        Some(unsafe { (*(*entry).value.get()).as_ref().unwrap_unchecked() })
    }

    #[inline(always)]
    #[allow(clippy::mut_from_ref)]
    pub(super) unsafe fn array_mut(&self, handle: &ArrayHandle) -> Option<&mut ArrayData> {
        let (heap_id, epoch, index) = unpack_handle(handle.0);
        if heap_id != self.id {
            return None;
        }
        let entry = self.arrays.entry_live(index, epoch);
        if unsafe { (*entry).borrow.get() } != 0 {
            return None;
        }
        self.arrays.mark_dirty(entry);
        Some(unsafe { (*(*entry).value.get()).as_mut().unwrap_unchecked() })
    }

    #[inline(always)]
    pub(super) fn alloc_object_fast(&self, object: JsObject) -> ObjectHandle {
        let (index, epoch) = self.objects.alloc(object);
        self.allocs_since_gc.set(self.allocs_since_gc.get() + 1);
        ObjectHandle(pack_handle(self.id, epoch, index))
    }

    pub(super) fn realm(&self) -> u16 {
        self.realm.get()
    }

    pub(super) fn set_realm(&self, realm: u16) {
        self.realm.set(realm);
    }

    #[inline(always)]
    pub(super) fn alloc_array_fast(&self, mut array: ArrayData) -> ArrayHandle {
        array.realm = self.realm.get();
        let (index, epoch) = self.arrays.alloc(array);
        self.allocs_since_gc.set(self.allocs_since_gc.get() + 1);
        ArrayHandle(pack_handle(self.id, epoch, index))
    }

    #[inline(always)]
    pub(super) fn alloc_scope_fast(&self, scope: Scope) -> ScopeRef {
        let (index, epoch) = self.scopes.alloc(scope);
        self.allocs_since_gc.set(self.allocs_since_gc.get() + 1);
        ScopeRef(pack_handle(self.id, epoch, index))
    }

    #[inline(always)]
    pub(super) fn free_scope_fast(&self, scope: ScopeRef) {
        let _ = self.free_scope_and_parent_raw(scope);
    }

    // frees a non-escaped scope in one slab lookup and returns its parent's raw handle bits (or 0)
    #[inline(always)]
    pub(super) fn free_scope_and_parent_raw(&self, scope: ScopeRef) -> u64 {
        let (heap_id, epoch, index) = unpack_handle(scope.0);
        if heap_id == self.id {
            if let Some(mut freed) = self.scopes.take_free_slot(index, epoch) {
                let parent_raw = freed.parent.as_ref().map_or(0, ScopeRef::raw_bits);
                let slots = std::mem::take(&mut freed.slots);
                self.recycle_scope_slots(slots);
                if freed.extra.is_none() {
                    // slots was taken and extra is None; drop only Rc<Layout> without drop_glue
                    let md = std::mem::ManuallyDrop::new(freed);
                    unsafe {
                        std::ptr::drop_in_place(
                            &md.layout as *const _ as *mut Rc<super::compiler::Layout>,
                        );
                    }
                } else {
                    drop(freed);
                }
                let count = self.allocs_since_gc.get();
                if count > 0 {
                    self.allocs_since_gc.set(count - 1);
                }
                parent_raw
            } else {
                0
            }
        } else {
            free_scope(scope);
            0
        }
    }
}

#[inline(always)]
pub(super) fn heap_ptr(id: u16) -> *const Heap {
    heap_for(id).expect("runtime heap is alive")
}

thread_local! {
    static HEAPS: UnsafeCell<Vec<Option<Box<Heap>>>> = const { UnsafeCell::new(Vec::new()) };
    static ACTIVE_ID: Cell<u16> = const { Cell::new(0) };
    static ACTIVE_PTR: Cell<*const Heap> = const { Cell::new(std::ptr::null()) };
}

#[inline(always)]
fn pack_handle(heap_id: u16, epoch: u32, index: u32) -> NonZeroU64 {
    debug_assert!(epoch != 0 && (epoch & !META_GEN_MASK) == 0);
    debug_assert!((index as u64 & !INDEX_MASK) == 0);
    let raw = ((heap_id as u64) << HEAP_SHIFT) | ((epoch as u64) << GEN_SHIFT) | (index as u64);
    unsafe { NonZeroU64::new_unchecked(raw) }
}

#[inline(always)]
fn unpack_handle(raw: NonZeroU64) -> (u16, u32, u32) {
    let bits = raw.get();
    let heap_id = (bits >> HEAP_SHIFT) as u16;
    let epoch = ((bits >> GEN_SHIFT) & GEN_MASK) as u32;
    let index = (bits & INDEX_MASK) as u32;
    (heap_id, epoch, index)
}

#[inline(always)]
fn active_heap() -> *const Heap {
    let ptr = ACTIVE_PTR.get();
    if !ptr.is_null() {
        return ptr;
    }
    ensure_default_heap()
}

#[cold]
#[inline(never)]
fn ensure_default_heap() -> *const Heap {
    HEAPS.with(|cell| {
        let heaps = unsafe { &mut *cell.get() };
        if heaps.is_empty() {
            heaps.push(Some(Heap::new(0)));
        } else if heaps[0].is_none() {
            heaps[0] = Some(Heap::new(0));
        }
        let ptr: *const Heap = &**heaps[0].as_ref().expect("default heap initialized");
        ACTIVE_ID.set(0);
        ACTIVE_PTR.set(ptr);
        ptr
    })
}

#[inline(always)]
fn heap_for(id: u16) -> Option<*const Heap> {
    if ACTIVE_ID.get() == id {
        let ptr = ACTIVE_PTR.get();
        if !ptr.is_null() {
            return Some(ptr);
        }
    }
    heap_for_slow(id)
}

#[cold]
#[inline(never)]
fn heap_for_slow(id: u16) -> Option<*const Heap> {
    HEAPS.with(|cell| {
        let heaps = unsafe { &*cell.get() };
        heaps
            .get(id as usize)
            .and_then(|slot| slot.as_deref())
            .map(|heap| heap as *const Heap)
    })
}

pub(super) struct HeapGuard {
    prev_id: u16,
    restore: bool,
}

impl Drop for HeapGuard {
    #[inline(always)]
    fn drop(&mut self) {
        if self.restore {
            let ptr = heap_for_slow(self.prev_id).unwrap_or(std::ptr::null());
            ACTIVE_ID.set(if ptr.is_null() { 0 } else { self.prev_id });
            ACTIVE_PTR.set(ptr);
        }
    }
}

#[inline]
pub(super) fn set_error_stack(handle: &ObjectHandle, stack: JsStr) {
    let (heap_id, _, _) = unpack_handle(handle.0);
    if let Some(ptr) = heap_for(heap_id) {
        let heap = unsafe { &*ptr };
        let stacks = unsafe { &mut *heap.error_stacks.get() };
        stacks.insert(handle.0, stack);
    }
}

pub(super) fn get_error_stack(handle: &ObjectHandle) -> Option<JsStr> {
    let (heap_id, _, _) = unpack_handle(handle.0);
    let ptr = heap_for(heap_id)?;
    let heap = unsafe { &*ptr };
    let stacks = unsafe { &*heap.error_stacks.get() };
    stacks.get(&handle.0).cloned()
}

pub(super) fn enter(id: u16) -> HeapGuard {
    let prev_id = ACTIVE_ID.get();
    let prev_ptr = ACTIVE_PTR.get();
    if prev_id == id && !prev_ptr.is_null() {
        return HeapGuard {
            prev_id: 0,
            restore: false,
        };
    }
    let ptr = heap_for_slow(id).unwrap_or(std::ptr::null());
    ACTIVE_ID.set(if ptr.is_null() { 0 } else { id });
    ACTIVE_PTR.set(ptr);
    HeapGuard {
        prev_id,
        restore: true,
    }
}

pub(super) fn create_heap() -> u16 {
    HEAPS.with(|cell| {
        let heaps = unsafe { &mut *cell.get() };
        if heaps.is_empty() {
            heaps.push(None);
        }
        let id = match heaps
            .iter()
            .enumerate()
            .skip(1)
            .find(|(_, slot)| slot.is_none())
        {
            Some((slot, _)) => slot as u16,
            None => {
                let slot = heaps.len();
                assert!(slot <= u16::MAX as usize, "too many live script runtimes");
                heaps.push(None);
                slot as u16
            }
        };
        heaps[id as usize] = Some(Heap::new(id));
        id
    })
}

pub(super) fn destroy_heap(id: u16) -> usize {
    if id == 0 {
        return 0;
    }
    let taken = HEAPS.with(|cell| {
        let heaps = unsafe { &mut *cell.get() };
        let taken = heaps.get_mut(id as usize).and_then(Option::take);
        if ACTIVE_ID.get() == id {
            ACTIVE_ID.set(0);
            ACTIVE_PTR.set(std::ptr::null());
        }
        taken
    });
    match taken {
        Some(heap) => {
            let cleared = heap.live_count();
            drop(heap);
            cleared
        }
        None => 0,
    }
}

pub(super) fn pin_current(id: u16) {
    if let Some(ptr) = heap_for(id) {
        let heap = unsafe { &*ptr };
        let pinned = heap.objects.pin_all(object_needs_old_interior)
            + heap.arrays.pin_all(array_needs_old_interior)
            + heap.scopes.pin_all(scope_needs_old_interior);
        heap.old_live
            .set(heap.old_live.get().saturating_add(pinned));
        heap.allocs_since_gc.set(0);
    }
}

// whether a collection ran since the last call
pub(super) fn take_swept(id: u16) -> bool {
    heap_for(id).is_some_and(|ptr| unsafe { (*ptr).swept.replace(false) })
}

#[inline]
pub(super) fn gc_due(id: u16) -> bool {
    let Some(ptr) = heap_for(id) else {
        return false;
    };
    let heap = unsafe { &*ptr };
    heap.allocs_since_gc.get() >= heap.gc_threshold.get() || held_bytes() >= heap.held_ceiling.get()
}

// whether a collection has to look at everything, not only at what is new
#[inline]
pub(super) fn full_due(id: u16) -> bool {
    heap_for(id).is_some_and(|ptr| {
        let heap = unsafe { &*ptr };
        heap.old_live.get() >= heap.old_threshold.get() || held_bytes() >= heap.held_ceiling.get()
    })
}

// whether a run made enough since the floor to collect while it goes on. all from before stays
// then, and turns old whether or not anything needs it, so less waits for a run that can free it
fn worth_it_in_run(id: u16, floor: [u64; 3]) -> bool {
    heap_for(id).is_some_and(|ptr| {
        let heap = unsafe { &*ptr };
        let made: u64 = (heap.birth_floor().iter().zip(floor))
            .map(|(now, then)| now - then)
            .sum();
        held_bytes() >= heap.held_ceiling.get()
            || (made as usize).min(heap.allocs_since_gc.get()) >= heap.gc_threshold.get()
    })
}

// how many objects, arrays and scopes the heap has made so far: what a run makes is counted
// from here
#[inline]
pub(super) fn birth_floor(id: u16) -> [u64; 3] {
    heap_for(id).map_or([0; 3], |ptr| unsafe { (*ptr).birth_floor() })
}

// every object made since a floor, for one that keeps them all; nothing may have been
// collected in between
pub(super) fn objects_since(id: u16, floor: [u64; 3]) -> Vec<ObjectHandle> {
    let Some(heap) = heap_for(id) else {
        return Vec::new();
    };
    let made = unsafe { (*heap).objects.young_from(floor[0]) };
    made.into_iter()
        .map(|(index, epoch)| ObjectHandle(pack_handle(id, epoch, index)))
        .collect()
}

#[inline]
pub(super) fn allocs_since_gc(id: u16) -> usize {
    heap_for(id).map_or(0, |ptr| unsafe { (*ptr).allocs_since_gc.get() })
}

// the most object slots the heap has had at once
#[cfg(test)]
pub(super) fn object_slots(id: u16) -> usize {
    heap_for(id).map_or(0, |ptr| unsafe {
        (*(*ptr).objects.chunks.get()).len() * CHUNK_SIZE
    })
}

#[inline]
pub(super) fn live_count(id: u16) -> usize {
    heap_for(id).map_or(0, |ptr| unsafe { (*ptr).live_count() })
}

// releases cold inline caches, JIT code slabs, dead shape transitions and scratch pools when idle
pub(super) fn trim_caches(id: u16) {
    let Some(ptr) = heap_for(id) else {
        return;
    };
    let heap = unsafe { &*ptr };
    if heap.active_borrows() != 0 {
        return;
    }
    for pool in unsafe { &mut *heap.slot_pool.get() } {
        pool.clear();
        pool.shrink_to_fit();
    }
    unsafe {
        let pool = &mut *heap.prop_slot4_pool.get();
        for ptr in pool.drain(..) {
            // safety: every pooled pointer came from Vec::<Slot>::with_capacity(4)
            drop(Vec::from_raw_parts(ptr, 0, 4));
        }
        pool.shrink_to_fit();
        let apool = &mut *heap.array4_pool.get();
        for ptr in apool.drain(..) {
            // safety: every pooled pointer came from Vec::<Value>::with_capacity(4)
            drop(Vec::from_raw_parts(ptr, 0, 4));
        }
        apool.shrink_to_fit();
    }
    super::compiler::clear_code_cache();
    super::pattern::clear_pattern_cache();

    fn reset_code_tree(code: &super::compiler::Code, seen: &mut crate::hashing::HashSet<usize>) {
        let code_ptr = code as *const super::compiler::Code as usize;
        if !seen.insert(code_ptr) {
            return;
        }
        #[cfg(all(
            target_arch = "x86_64",
            any(target_os = "windows", target_os = "linux")
        ))]
        {
            code.jit_hits.set(0);
            code.jit_code.clear();
        }
        for ic in &code.ics {
            ic.trim();
        }
        for child in &code.children {
            reset_code_tree(child, seen);
        }
        for class in &code.classes {
            reset_code_tree(&class.constructor, seen);
        }
    }

    let mut seen_code = crate::hashing::HashSet::default();
    let mut seen_shape = crate::hashing::HashSet::default();
    unsafe {
        for &base in &*heap.objects.chunks.get() {
            if base.is_null() {
                continue;
            }
            for offset in 0..CHUNK_SIZE {
                let entry = &*base.add(offset);
                if (entry.meta.get() & META_ALIVE) != 0
                    && let Some(obj) = &*entry.value.get()
                {
                    let sp = Rc::as_ptr(&obj.shape) as usize;
                    if seen_shape.insert(sp) {
                        obj.shape.prune_transitions();
                    }
                    if let ObjectClass::Function(closure) = &obj.class {
                        reset_code_tree(&closure.code, &mut seen_code);
                    }
                }
            }
        }
        #[cfg(all(
            target_arch = "x86_64",
            any(target_os = "windows", target_os = "linux")
        ))]
        (*heap.jit_pool.get()).clear_active();
        (*heap.objects.free_list.get()).shrink_to_fit();
        (*heap.arrays.free_list.get()).shrink_to_fit();
        (*heap.scopes.free_list.get()).shrink_to_fit();
        (*heap.error_stacks.get()).shrink_to_fit();
    }
}

#[inline]
pub(super) fn alloc_object(object: JsObject) -> ObjectHandle {
    let heap = unsafe { &*active_heap() };
    let (index, epoch) = heap.objects.alloc(object);
    heap.allocs_since_gc.set(heap.allocs_since_gc.get() + 1);
    ObjectHandle(pack_handle(heap.id, epoch, index))
}

// an object that holds as much as many small ones counts as them toward the next collection
pub(super) fn charge_allocations(count: usize) {
    let heap = unsafe { &*active_heap() };
    heap.allocs_since_gc
        .set(heap.allocs_since_gc.get().saturating_add(count));
    // the births say what a run made, so it counts there as well
    let births = &heap.objects.next_birth;
    births.set(births.get().saturating_add(count as u64));
}

#[inline]
pub(super) fn alloc_array(mut array: ArrayData) -> ArrayHandle {
    let heap = unsafe { &*active_heap() };
    array.realm = heap.realm.get();
    let (index, epoch) = heap.arrays.alloc(array);
    heap.allocs_since_gc.set(heap.allocs_since_gc.get() + 1);
    ArrayHandle(pack_handle(heap.id, epoch, index))
}

#[inline]
pub(super) fn alloc_scope(scope: Scope) -> ScopeRef {
    let heap = unsafe { &*active_heap() };
    let (index, epoch) = heap.scopes.alloc(scope);
    heap.allocs_since_gc.set(heap.allocs_since_gc.get() + 1);
    ScopeRef(pack_handle(heap.id, epoch, index))
}

pub(super) fn scope_slots(len: usize) -> Vec<Value> {
    unsafe { &*active_heap() }.alloc_scope_slots(len, false)
}

#[inline]
pub(super) fn free_scope(scope: ScopeRef) {
    let (heap_id, epoch, index) = unpack_handle(scope.0);
    if let Some(ptr) = heap_for(heap_id) {
        let heap = unsafe { &*ptr };
        if heap.scopes.free_slot(index, epoch) {
            let count = heap.allocs_since_gc.get();
            if count > 0 {
                heap.allocs_since_gc.set(count - 1);
            }
        }
    }
}

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub(super) struct ObjectHandle(NonZeroU64);

impl ObjectHandle {
    #[inline(always)]
    pub(super) fn borrow(&self) -> GcRef<'_, JsObject> {
        let (heap_id, epoch, index) = unpack_handle(self.0);
        let heap = unsafe { &*heap_for(heap_id).expect("object heap is alive") };
        heap.objects.borrow(index, epoch)
    }

    #[inline(always)]
    pub(super) fn borrow_mut(&self) -> GcRefMut<'_, JsObject> {
        let (heap_id, epoch, index) = unpack_handle(self.0);
        let heap = unsafe { &*heap_for(heap_id).expect("object heap is alive") };
        heap.objects.borrow_mut(index, epoch)
    }

    #[inline(always)]
    pub(super) fn try_borrow(&self) -> Result<GcRef<'_, JsObject>, BorrowError> {
        let (heap_id, epoch, index) = unpack_handle(self.0);
        let Some(ptr) = heap_for(heap_id) else {
            return Err(BorrowError);
        };
        unsafe { (*ptr).objects.try_borrow(index, epoch) }
    }

    #[inline(always)]
    pub(super) fn ptr_eq(left: &Self, right: &Self) -> bool {
        left.0 == right.0
    }

    #[inline(always)]
    pub(super) fn id(&self) -> usize {
        self.0.get() as usize
    }

    #[inline(always)]
    pub(super) fn raw_bits(&self) -> u64 {
        self.0.get()
    }

    #[inline(always)]
    pub(super) fn downgrade(&self) -> ObjectWeak {
        ObjectWeak(self.0)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(super) struct ObjectWeak(NonZeroU64);

impl ObjectWeak {
    #[inline(always)]
    pub(super) fn upgrade(&self) -> Option<ObjectHandle> {
        let (heap_id, epoch, index) = unpack_handle(self.0);
        let ptr = heap_for(heap_id)?;
        unsafe { (*ptr).objects.is_alive(index, epoch) }.then_some(ObjectHandle(self.0))
    }

    #[inline(always)]
    pub(super) fn is_alive(&self) -> bool {
        let (heap_id, epoch, index) = unpack_handle(self.0);
        let Some(ptr) = heap_for(heap_id) else {
            return false;
        };
        unsafe { (*ptr).objects.is_alive(index, epoch) }
    }

    #[inline(always)]
    pub(super) fn matches(&self, handle: &ObjectHandle) -> bool {
        self.0 == handle.0
    }
}

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub(super) struct ArrayHandle(NonZeroU64);

impl ArrayHandle {
    #[inline(always)]
    pub(super) fn borrow(&self) -> GcRef<'_, ArrayData> {
        let (heap_id, epoch, index) = unpack_handle(self.0);
        let heap = unsafe { &*heap_for(heap_id).expect("array heap is alive") };
        heap.arrays.borrow(index, epoch)
    }

    #[inline(always)]
    pub(super) fn borrow_mut(&self) -> GcRefMut<'_, ArrayData> {
        let (heap_id, epoch, index) = unpack_handle(self.0);
        let heap = unsafe { &*heap_for(heap_id).expect("array heap is alive") };
        heap.arrays.borrow_mut(index, epoch)
    }

    #[inline(always)]
    pub(super) fn ptr_eq(left: &Self, right: &Self) -> bool {
        left.0 == right.0
    }

    // the slots of arrays and of objects are counted alike, so the number of an array is turned
    // around: one list of visited values can then hold both
    #[inline(always)]
    pub(super) fn id(&self) -> usize {
        !self.0.get() as usize
    }
}

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub(super) struct ScopeRef(NonZeroU64);

impl ScopeRef {
    #[inline(always)]
    pub(super) fn raw_bits(&self) -> u64 {
        self.0.get()
    }

    #[inline(always)]
    pub(super) unsafe fn from_raw(raw: u64) -> Self {
        Self(unsafe { NonZeroU64::new_unchecked(raw) })
    }

    #[inline(always)]
    pub(super) fn borrow(&self) -> GcRef<'_, Scope> {
        let (heap_id, epoch, index) = unpack_handle(self.0);
        let heap = unsafe { &*heap_for(heap_id).expect("scope heap is alive") };
        heap.scopes.borrow(index, epoch)
    }

    #[inline(always)]
    pub(super) fn borrow_mut(&self) -> GcRefMut<'_, Scope> {
        let (heap_id, epoch, index) = unpack_handle(self.0);
        let heap = unsafe { &*heap_for(heap_id).expect("scope heap is alive") };
        heap.scopes.borrow_mut(index, epoch)
    }
}

type RcSet =
    std::collections::HashSet<usize, std::hash::BuildHasherDefault<super::object::KeyHasher>>;

pub(super) struct Tracer {
    heap: *const Heap,
    heap_id: u16,
    minor: bool,
    obj_chunks_ptr: *const *mut Entry<JsObject>,
    obj_chunks_len: usize,
    arr_chunks_ptr: *const *mut Entry<ArrayData>,
    arr_chunks_len: usize,
    scope_chunks_ptr: *const *mut Entry<Scope>,
    scope_chunks_len: usize,
    object_proto_raw: u64,
    function_proto_raw: u64,
    last_marked_proto_raw: u64,
    last_marked_scope_raw: u64,
    objects: Vec<*const Entry<JsObject>>,
    arrays: Vec<*const Entry<ArrayData>>,
    scopes: Vec<*const Entry<Scope>>,
    weak_maps: Vec<Rc<RefCell<super::collections::Collection>>>,
    seen_rc: RcSet,
    host_objects: super::HostObjectMap,
    // listeners of abort signals and requests live as long as their target does, so one that
    // closes over its own target can be collected
    target_listeners: super::HashMap<u32, Vec<events::Listener>>,
    target_handlers: super::HashMap<u32, Vec<(String, Value)>>,
    // realms some marked function or array belongs to
    realms: Vec<bool>,
    // the detached trees this collection tries, which are no roots of it
    pub(super) detached: Option<super::detached::Detached>,
    followed: usize,
}

// how far the bytes held outside the heap may grow before a collection is due, at the least
const HELD_HEADROOM: usize = 64 * 1024 * 1024;

thread_local! {
    static HELD: Cell<usize> = const { Cell::new(0) };
}

// bytes a script value keeps outside the heap, which its object count says nothing of
#[derive(Debug, Default)]
pub(super) struct Held(usize);

impl Held {
    pub(super) fn new(bytes: usize) -> Self {
        HELD.with(|held| held.set(held.get().saturating_add(bytes)));
        Self(bytes)
    }
}

impl Clone for Held {
    fn clone(&self) -> Self {
        Self::new(self.0)
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        // the count may be gone already while its thread ends
        let _ = HELD.try_with(|held| held.set(held.get().saturating_sub(self.0)));
    }
}

pub(super) fn held_bytes() -> usize {
    HELD.with(Cell::get)
}

pub(super) fn held_address(held: &Rc<dyn std::any::Any>) -> usize {
    Rc::as_ptr(held).cast::<()>() as usize
}

impl Value {
    // the interface and storage of a value whose properties a page can add to or patch, but
    // which is no object itself
    pub(super) fn host_interface(&self) -> Option<(&'static str, Rc<dyn std::any::Any>)> {
        Some(match self {
            Value::Response(held) => ("Response", held.clone()),
            Value::Request(held) => ("Request", held.clone()),
            Value::Headers(held) => ("Headers", held.clone()),
            Value::FormData(held) => ("FormData", held.clone()),
            Value::Blob(held) => ("Blob", held.clone()),
            Value::File(held) => ("File", held.clone()),
            Value::Error(held) => ("DOMException", held.clone()),
            Value::AbortController(held) => {
                let tasks = held.borrow().signal.borrow().priority.is_some();
                let name = if tasks {
                    "TaskController"
                } else {
                    "AbortController"
                };
                (name, held.clone())
            }
            _ => return None,
        })
    }
}

#[inline(always)]
unsafe fn mark_chunk_entry<T>(
    chunks_ptr: *const *mut Entry<T>,
    chunks_len: usize,
    index: u32,
    epoch: u32,
    minor: bool,
) -> Option<*const Entry<T>> {
    let chunk = (index as usize) >> CHUNK_SHIFT;
    if chunk >= chunks_len {
        return None;
    }
    let base = unsafe { *chunks_ptr.add(chunk) };
    if base.is_null() {
        return None;
    }
    let entry = unsafe { base.add((index as usize) & CHUNK_MASK) };
    let meta = unsafe { (*entry).meta.get() };
    // most edges hit already-marked objects (or old objects during minor gc), so exit early
    let skip_mask = if minor {
        META_MARKED | META_OLD | META_PINNED
    } else {
        META_MARKED
    };
    if (meta & skip_mask) != 0 {
        return None;
    }
    if (meta & (META_ALIVE | META_GEN_MASK)) == (META_ALIVE | epoch) {
        unsafe { (*entry).meta.set(meta | META_MARKED) };
        Some(entry)
    } else {
        None
    }
}

impl Tracer {
    fn new(
        heap: *const Heap,
        heap_id: u16,
        minor: bool,
        object_proto_raw: u64,
        function_proto_raw: u64,
    ) -> Self {
        // safety: heap chunks never move or grow while Tracer is alive during GC marking
        let (obj_ptr, obj_len, obj_cap, arr_ptr, arr_len, arr_cap, scope_ptr, scope_len, scope_cap) = unsafe {
            let h = &*heap;
            let oc = &*h.objects.chunks.get();
            let ac = &*h.arrays.chunks.get();
            let sc = &*h.scopes.chunks.get();
            (
                oc.as_ptr(),
                oc.len(),
                h.objects.live.get().clamp(256, 131_072),
                ac.as_ptr(),
                ac.len(),
                h.arrays.live.get().clamp(64, 32_768),
                sc.as_ptr(),
                sc.len(),
                h.scopes.live.get().clamp(64, 16_384),
            )
        };
        Self {
            heap,
            heap_id,
            minor,
            obj_chunks_ptr: obj_ptr,
            obj_chunks_len: obj_len,
            arr_chunks_ptr: arr_ptr,
            arr_chunks_len: arr_len,
            scope_chunks_ptr: scope_ptr,
            scope_chunks_len: scope_len,
            object_proto_raw,
            function_proto_raw,
            last_marked_proto_raw: 0,
            last_marked_scope_raw: 0,
            objects: Vec::with_capacity(obj_cap),
            arrays: Vec::with_capacity(arr_cap),
            scopes: Vec::with_capacity(scope_cap),
            weak_maps: Vec::new(),
            host_objects: HashMap::default(),
            target_listeners: HashMap::default(),
            target_handlers: HashMap::default(),
            realms: Vec::new(),
            detached: None,
            followed: 0,
            seen_rc: RcSet::default(),
        }
    }

    #[inline]
    pub(super) fn visit_rc<T: ?Sized>(&mut self, rc: &Rc<T>) -> bool {
        self.seen_rc.insert(Rc::as_ptr(rc) as *const () as usize)
    }

    #[inline(always)]
    fn mark_object_bits(&mut self, bits: u64) {
        if ((bits >> HEAP_SHIFT) as u16) != self.heap_id {
            return;
        }
        let index = (bits & INDEX_MASK) as u32;
        let epoch = ((bits >> GEN_SHIFT) & GEN_MASK) as u32;
        if let Some(entry) = unsafe {
            mark_chunk_entry(
                self.obj_chunks_ptr,
                self.obj_chunks_len,
                index,
                epoch,
                self.minor,
            )
        } {
            self.objects.push(entry);
        }
    }

    #[inline(always)]
    fn mark_array_bits(&mut self, bits: u64) {
        if ((bits >> HEAP_SHIFT) as u16) != self.heap_id {
            return;
        }
        let index = (bits & INDEX_MASK) as u32;
        let epoch = ((bits >> GEN_SHIFT) & GEN_MASK) as u32;
        if let Some(entry) = unsafe {
            mark_chunk_entry(
                self.arr_chunks_ptr,
                self.arr_chunks_len,
                index,
                epoch,
                self.minor,
            )
        } {
            self.arrays.push(entry);
        }
    }

    #[inline(always)]
    fn mark_scope_bits(&mut self, bits: u64) {
        if bits == self.last_marked_scope_raw {
            return;
        }
        if ((bits >> HEAP_SHIFT) as u16) != self.heap_id {
            return;
        }
        let index = (bits & INDEX_MASK) as u32;
        let epoch = ((bits >> GEN_SHIFT) & GEN_MASK) as u32;
        if let Some(entry) = unsafe {
            mark_chunk_entry(
                self.scope_chunks_ptr,
                self.scope_chunks_len,
                index,
                epoch,
                self.minor,
            )
        } {
            self.scopes.push(entry);
        }
        self.last_marked_scope_raw = bits;
    }

    #[inline(always)]
    pub(super) fn mark_object(&mut self, handle: ObjectHandle) {
        self.mark_object_bits(handle.0.get());
    }

    #[inline(always)]
    pub(super) fn mark_array(&mut self, handle: ArrayHandle) {
        self.mark_array_bits(handle.0.get());
    }

    #[inline(always)]
    pub(super) fn mark_scope(&mut self, handle: ScopeRef) {
        self.mark_scope_bits(handle.0.get());
    }

    #[cold]
    #[inline(never)]
    fn reach_realm(&mut self, realm: u16) {
        let index = usize::from(realm);
        if self.realms.len() <= index {
            self.realms.resize(index + 1, false);
        }
        self.realms[index] = true;
    }

    pub(super) fn reached_realm(&self, realm: u16) -> bool {
        self.realms.get(usize::from(realm)) == Some(&true)
    }

    // whether this collection keeps all that outlived an earlier one
    pub(super) fn is_minor(&self) -> bool {
        self.minor
    }

    #[inline]
    pub(super) fn is_object_marked(&self, weak: ObjectWeak) -> bool {
        let (heap_id, epoch, index) = unpack_handle(weak.0);
        if heap_id != self.heap_id {
            return true;
        }
        unsafe { (*self.heap).objects.is_marked(index, epoch, self.minor) }
    }

    #[inline(always)]
    pub(super) fn trace_slot(&mut self, slot: &Slot) {
        match slot {
            Slot::Data(value) => self.trace_value(value),
            Slot::Accessor(accessors) => self.trace_accessor_slow(accessors),
        }
    }

    #[cold]
    #[inline(never)]
    fn trace_accessor_slow(&mut self, accessors: &super::object::Accessors) {
        if let Some(get) = &accessors.get {
            self.trace_value(get);
        }
        if let Some(set) = &accessors.set {
            self.trace_value(set);
        }
    }

    pub(super) fn trace_object_template(&mut self, template: &ObjectTemplate) {
        for slot in template.slots() {
            self.trace_slot(slot);
        }
    }

    #[inline(always)]
    pub(super) fn trace_element(&mut self, handle: &ElementHandle) {
        if self.detached.is_some() {
            self.meet_detached(handle, true);
        }
        self.mark_object(handle.object.clone());
    }

    // for a handle made just now from a weak one, which is no reference of its own
    fn trace_borrowed_element(&mut self, handle: &ElementHandle) {
        if self.detached.is_some() {
            self.meet_detached(handle, false);
        }
        self.mark_object(handle.object.clone());
    }

    pub(super) fn trace_promise(&mut self, promise: &PromiseHandle) {
        if !self.visit_rc(promise) {
            return;
        }
        let data = promise.borrow();
        match &data.outcome {
            PromiseOutcome::Pending => {}
            PromiseOutcome::Fulfilled(value) | PromiseOutcome::Rejected(value) => {
                self.trace_value(value);
            }
        }
        for reaction in &data.reactions {
            if let Some(fulfilled) = &reaction.fulfilled {
                self.trace_value(fulfilled);
            }
            if let Some(rejected) = &reaction.rejected {
                self.trace_value(rejected);
            }
            if let Some(posting) = &reaction.posting {
                posting.trace(self);
            }
            self.trace_promise(&reaction.next);
        }
        if let Some(object) = &data.object {
            self.mark_object(object.clone());
        }
    }

    pub(super) fn trace_abort_signal(&mut self, signal: &AbortSignalHandle) {
        if !self.visit_rc(signal) {
            return;
        }
        let data = signal.borrow();
        if let Some(reason) = &data.reason {
            self.trace_value(reason);
        }
        for step in &data.steps {
            self.trace_value(step);
        }
        let followers = data.priority.iter().flat_map(|it| &it.dependents);
        for dependent in data.dependents.iter().chain(followers) {
            self.trace_abort_signal(dependent);
        }
        self.mark_object(data.object.clone());
        let id = events::object_target(&data.object);
        if let Some(id) = id {
            self.trace_target(id);
        }
    }

    fn trace_target(&mut self, id: u32) {
        if let Some(listeners) = self.target_listeners.remove(&id) {
            for listener in &listeners {
                listener.trace(self);
            }
            self.target_listeners.insert(id, listeners);
        }
        if let Some(handlers) = self.target_handlers.remove(&id) {
            for (_, handler) in &handlers {
                self.trace_value(handler);
            }
            self.target_handlers.insert(id, handlers);
        }
    }

    pub(super) fn trace_event(&mut self, event: &Rc<events::EventRecord>) {
        if !self.visit_rc(event) {
            return;
        }
        event.trace(self);
    }

    #[inline(always)]
    pub(super) fn trace_closure(&mut self, closure: &Rc<Closure>) {
        if let Some(scope) = &closure.scope {
            self.mark_scope_bits(scope.0.get());
        }
        if closure.has_meta() {
            closure.trace_meta(self);
        }
    }

    pub(super) fn trace_frame(&mut self, frame: &Frame) {
        frame.trace(self);
    }

    pub(super) fn trace_typed_array(&mut self, array: &TypedArrayHandle) {
        if !self.visit_rc(array) {
            return;
        }
        if let Some(object) = &array.borrow().object {
            self.mark_object(object.clone());
        }
    }

    #[inline(always)]
    pub(super) fn trace_value(&mut self, value: &Value) {
        match value {
            Value::Object(handle) => self.mark_object(handle.clone()),
            Value::Array(handle) => self.mark_array(handle.clone()),
            Value::Element(handle) => self.trace_element(handle),
            Value::Undefined
            | Value::Uninitialized
            | Value::Null
            | Value::Bool(_)
            | Value::Number(_)
            | Value::ArrayIter(_)
            | Value::String(_)
            | Value::Symbol(_) => {}
            other => self.trace_value_slow(other),
        }
    }

    #[cold]
    #[inline(never)]
    fn trace_value_slow(&mut self, value: &Value) {
        if !self.host_objects.is_empty()
            && let Some((_, held)) = value.host_interface()
            && let Some((_, object)) = self.host_objects.get(&held_address(&held))
        {
            self.mark_object(object.clone());
        }
        match value {
            Value::Undefined
            | Value::Uninitialized
            | Value::Null
            | Value::Bool(_)
            | Value::Number(_)
            | Value::String(_)
            | Value::Symbol(_)
            | Value::BigInt(_)
            | Value::Error(_)
            | Value::Bytes(_)
            | Value::Document
            | Value::Window
            | Value::Location(_)
            | Value::Navigator
            | Value::Crypto
            | Value::SubtleCrypto
            | Value::Storage(_)
            | Value::WebAssemblyNamespace
            | Value::Blob(_)
            | Value::File(_)
            | Value::Headers(_) => {}
            Value::FileList(files) => {
                for file in files.iter() {
                    self.trace_value_slow(&Value::File(file.clone()));
                }
            }
            Value::FormData(form) => {
                for (_, entry) in &form.borrow().pairs {
                    if let super::FormDataEntry::File(file) = entry {
                        self.trace_value_slow(&Value::File(file.clone()));
                    }
                }
            }
            Value::Object(handle) => self.mark_object(handle.clone()),
            Value::Array(handle) => self.mark_array(handle.clone()),
            Value::ArrayIter(_) => {}
            Value::Binding(cell) | Value::ConstBinding(cell) => {
                if self.visit_rc(cell) {
                    self.trace_value(&cell.borrow());
                }
            }
            Value::Element(handle)
            | Value::Dataset(handle)
            | Value::Style(handle)
            | Value::ClassList(handle)
            | Value::AnimatedClass(handle) => self.trace_element(handle),
            Value::TokenList(list) => self.trace_element(&list.0),
            Value::NodeList(list) => {
                if self.visit_rc(list) {
                    for handle in list.current().iter() {
                        self.trace_element(handle);
                    }
                    if let Some(added) = list.added.get() {
                        self.trace_value(&Value::Object(added.clone()));
                    }
                }
            }
            Value::Iterator(iter) => {
                if self.visit_rc(iter) {
                    for value in &iter.borrow().values {
                        self.trace_value(value);
                    }
                }
            }
            Value::Validity(handle) => self.trace_element(handle),
            Value::Range(range) => self.mark_object(range.object.clone()),
            Value::Selection(selection) => {
                self.mark_object(selection.object.clone());
                if let Some(range) = selection.range() {
                    self.mark_object(range.object.clone());
                }
            }
            Value::Event(event) => self.trace_event(event),
            Value::Response(response) => {
                self.trace_value(&Value::Headers(response.headers.clone()));
                if let Some(object) = &response.stream.borrow().object {
                    self.mark_object(object.clone());
                }
            }
            Value::Request(request) => {
                self.trace_value(&Value::Headers(request.headers.clone()));
                if let Some(signal) = &request.signal {
                    self.trace_abort_signal(signal);
                }
                if let Some(object) = &request.stream.borrow().object {
                    self.mark_object(object.clone());
                }
            }
            Value::TypedArray(array) => self.trace_typed_array(array),
            Value::Promise(promise) => self.trace_promise(promise),
            Value::History(history) => {
                if self.visit_rc(history) {
                    let history = history.borrow();
                    self.trace_value(&history.state);
                    for value in history.overrides.values() {
                        self.trace_value(value);
                    }
                }
            }
            Value::AbortController(ctrl) => self.trace_abort_signal(&ctrl.borrow().signal),
            Value::AbortSignal(signal) => self.trace_abort_signal(signal),
            Value::VmIterator(iter) => {
                if self.visit_rc(iter) {
                    iter.borrow().trace(self);
                }
            }
            Value::Builtin(builtin) => self.trace_builtin(builtin),
        }
    }

    fn trace_builtin(&mut self, builtin: &Builtin) {
        match builtin {
            Builtin::CeriInvoke
            | Builtin::CeriListen
            | Builtin::CeriUnlisten(_)
            | Builtin::CeriEmit
            | Builtin::DocumentGetElementById
            | Builtin::DocumentQuerySelector
            | Builtin::DocumentQuerySelectorAll
            | Builtin::DocumentCreateElement
            | Builtin::DocumentCreateTextNode
            | Builtin::DocumentImportNode
            | Builtin::DocumentAdoptNode
            | Builtin::DocumentCreateRange
            | Builtin::DocumentCreateTreeWalker
            | Builtin::DocumentCreateNodeIterator
            | Builtin::DocumentGetSelection
            | Builtin::LocationAssign
            | Builtin::LocationReplace
            | Builtin::LocationReload
            | Builtin::LocationToString
            | Builtin::WindowScrollTo
            | Builtin::WindowScrollBy
            | Builtin::WindowAlert
            | Builtin::WindowConfirm
            | Builtin::WindowPrompt
            | Builtin::WindowPrint
            | Builtin::WindowNoop
            | Builtin::WindowFocus
            | Builtin::WindowOpen
            | Builtin::WindowClose
            | Builtin::WindowGetSelection
            | Builtin::ClipboardReadText
            | Builtin::ClipboardWriteText
            | Builtin::HistoryPushState
            | Builtin::HistoryReplaceState
            | Builtin::HistoryBack
            | Builtin::HistoryForward
            | Builtin::HistoryGo
            | Builtin::StorageClear(_)
            | Builtin::StorageGetItem(_)
            | Builtin::StorageKey(_)
            | Builtin::StorageRemoveItem(_)
            | Builtin::StorageSetItem(_)
            | Builtin::FormDataAppend(_)
            | Builtin::FormDataDelete(_)
            | Builtin::FormDataGet(_)
            | Builtin::FormDataGetAll(_)
            | Builtin::FormDataHas(_)
            | Builtin::FormDataSet(_)
            | Builtin::FormDataKeys(_)
            | Builtin::FormDataValues(_)
            | Builtin::FormDataEntries(_)
            | Builtin::FormDataForEach(_)
            | Builtin::BlobSlice(_)
            | Builtin::BlobText(_)
            | Builtin::BlobStream(_)
            | Builtin::BlobBytes(_)
            | Builtin::BlobUint8(_)
            | Builtin::FileSlice(_)
            | Builtin::FileText(_)
            | Builtin::FileStream(_)
            | Builtin::FileBytes(_)
            | Builtin::FileUint8(_)
            | Builtin::FileListItem(_)
            | Builtin::StructuredClone
            | Builtin::Atob
            | Builtin::Btoa
            | Builtin::CreateImageBitmap
            | Builtin::WindowPostMessage
            | Builtin::DocumentGetAnimations
            | Builtin::SetTimeout
            | Builtin::ClearTimeout
            | Builtin::SetInterval
            | Builtin::QueueMicrotask
            | Builtin::RequestAnimationFrame
            | Builtin::CancelAnimationFrame
            | Builtin::CeriQuery
            | Builtin::ResponseErrorConstructor
            | Builtin::ResponseJsonConstructor
            | Builtin::ResponseRedirectConstructor
            | Builtin::NumberIsFinite
            | Builtin::ArrayIsArray
            | Builtin::Fetch
            | Builtin::SubtleDigest
            | Builtin::SubtleImportKey
            | Builtin::SubtleExportKey
            | Builtin::SubtleGenerateKey
            | Builtin::SubtleSign
            | Builtin::SubtleVerify
            | Builtin::SubtleEncrypt
            | Builtin::SubtleDecrypt
            | Builtin::SubtleDeriveBits
            | Builtin::SubtleDeriveKey
            | Builtin::SubtleWrapKey
            | Builtin::SubtleUnwrapKey
            | Builtin::CryptoGetRandomValues
            | Builtin::CryptoRandomUuid
            | Builtin::CanvasGradientAddColorStop(_)
            | Builtin::CanvasPatternSetTransform(_)
            | Builtin::ClipboardItemConstructor
            | Builtin::ClipboardItemGetType(_)
            | Builtin::ClipboardRead
            | Builtin::ClipboardWrite
            | Builtin::AbortSignalAbort
            | Builtin::AbortSignalTimeout
            | Builtin::AbortSignalAny
            | Builtin::WorkerGlobalImportScripts
            | Builtin::WorkerGlobalPostMessage
            | Builtin::WorkerGlobalClose
            | Builtin::WebAssemblyInstantiate
            | Builtin::WebAssemblyFunction(_) => {}
            Builtin::Native(native) => self.trace_native(native),
            Builtin::ElementFocus(h)
            | Builtin::ElementBlur(h)
            | Builtin::ElementRequestSubmit(h)
            | Builtin::SelectAdd(h)
            | Builtin::SelectItem(h)
            | Builtin::SelectRemove(h)
            | Builtin::ElementSubmit(h)
            | Builtin::ElementReset(h)
            | Builtin::ElementCheckValidity(h)
            | Builtin::ElementReportValidity(h)
            | Builtin::ElementSetCustomValidity(h)
            | Builtin::CanvasGetContext(h)
            | Builtin::CanvasCaptureStream(h)
            | Builtin::ElementAnimate(h)
            | Builtin::ElementGetAnimations(h)
            | Builtin::ElementClick(h)
            | Builtin::ElementAppendChild(h)
            | Builtin::ElementAppend(h)
            | Builtin::ElementPrepend(h)
            | Builtin::ElementReplaceChildren(h)
            | Builtin::ElementBefore(h)
            | Builtin::ElementAfter(h)
            | Builtin::ElementReplaceWith(h)
            | Builtin::ElementInsertAdjacentHtml(h)
            | Builtin::ElementRemoveChild(h)
            | Builtin::ElementInsertBefore(h)
            | Builtin::ElementRemove(h)
            | Builtin::ElementHasChildNodes(h)
            | Builtin::ElementCloneNode(h)
            | Builtin::ElementSelect(h)
            | Builtin::ElementShowPicker(h)
            | Builtin::ElementSetSelectionRange(h)
            | Builtin::ElementSetRangeText(h)
            | Builtin::ElementSplitText(h)
            | Builtin::ElementNormalize(h)
            | Builtin::ElementSubstringData(h)
            | Builtin::ElementAppendData(h)
            | Builtin::ElementInsertData(h)
            | Builtin::ElementDeleteData(h)
            | Builtin::ElementReplaceData(h)
            | Builtin::ElementSetAttribute(h)
            | Builtin::ElementRemoveAttribute(h)
            | Builtin::ElementGetAttribute(h)
            | Builtin::ElementQuerySelector(h)
            | Builtin::ElementQuerySelectorAll(h)
            | Builtin::TokenListAdd(h, _)
            | Builtin::TokenListRemove(h, _)
            | Builtin::TokenListContains(h, _)
            | Builtin::TokenListToggle(h, _)
            | Builtin::TokenListItem(h, _)
            | Builtin::TokenListReplace(h, _)
            | Builtin::TokenListSupports(h, _)
            | Builtin::TokenListToString(h, _)
            | Builtin::TokenListForEach(h, _)
            | Builtin::Style(h, _) => self.trace_element(h),
            Builtin::TokenListWalk(boxed) => self.trace_element(&boxed.0),
            Builtin::NodeListItem(list)
            | Builtin::NodeListNamedItem(list)
            | Builtin::NodeListForEach(list)
            | Builtin::NodeListKeys(list)
            | Builtin::NodeListValues(list)
            | Builtin::NodeListEntries(list) => self.trace_value(&Value::NodeList(list.clone())),
            Builtin::IteratorNext(iter) | Builtin::IteratorJoin(iter) => {
                if self.visit_rc(iter) {
                    for value in &iter.borrow().values {
                        self.trace_value(value);
                    }
                }
            }
            Builtin::AbortControllerAbort(ctrl) => self.trace_abort_signal(&ctrl.borrow().signal),
            Builtin::AbortSignalThrowIfAborted(s) | Builtin::AbortSignalAbortWith(s) => {
                self.trace_abort_signal(s);
            }
            Builtin::ClipboardWriteStep(boxed) => {
                if self.visit_rc(&boxed.0) {
                    boxed.0.borrow().trace(self);
                }
            }
            Builtin::ClipboardWriteFailed(write) => {
                if self.visit_rc(write) {
                    write.borrow().trace(self);
                }
            }
            Builtin::RequestClone(r)
            | Builtin::RequestText(r)
            | Builtin::RequestJson(r)
            | Builtin::RequestBytes(r)
            | Builtin::RequestUint8(r)
            | Builtin::RequestBlob(r)
            | Builtin::RequestFormData(r) => {
                if let Some(signal) = &r.signal {
                    self.trace_abort_signal(signal);
                }
                if let Some(object) = &r.stream.borrow().object {
                    self.mark_object(object.clone());
                }
            }
            Builtin::ResponseClone(r)
            | Builtin::ResponseText(r)
            | Builtin::ResponseJson(r)
            | Builtin::ResponseBytes(r)
            | Builtin::ResponseUint8(r)
            | Builtin::ResponseBlob(r)
            | Builtin::ResponseFormData(r) => {
                if let Some(object) = &r.stream.borrow().object {
                    self.mark_object(object.clone());
                }
            }
        }
    }

    fn trace_native(&mut self, native: &super::realm::Native) {
        use super::realm::Native;
        match native {
            Native::AsyncResume(handle, _) => {
                if self.visit_rc(&handle.0) {
                    let state = handle.0.borrow();
                    if let Some(frame) = &state.frame {
                        self.trace_frame(frame);
                    }
                    self.trace_promise(&state.promise);
                    if let Some(generator) = &state.generator
                        && self.visit_rc(generator)
                    {
                        generator.borrow().trace(self);
                    }
                }
            }
            Native::Promise(func) => func.trace(self),
            Native::ProxyRevoke(proxy) => {
                if self.visit_rc(proxy) {
                    if let Some(target) = &*proxy.target.borrow() {
                        self.trace_value(target);
                    }
                    if let Some(handler) = &*proxy.handler.borrow() {
                        self.trace_value(handler);
                    }
                }
            }
            Native::ViewTransition(transition, _) => transition.trace(self),
            Native::Stream(func) => func.trace(self),
            Native::CacheStep(step) => step.trace(self),
            Native::Nav(func) => func.trace(self),
            Native::PerfDeliver(observer) => observer.trace(self),
            Native::Wasm(member) => member.trace(self),
            Native::WebGpu(member) => member.trace(self),
            _ => {}
        }
    }

    pub(super) fn trace_jsobject(&mut self, object: &JsObject) {
        if object.realm != 0 {
            self.reach_realm(object.realm);
        }
        if object.properties.len != 0
            && object.properties.cap != super::object::SHARED_PRIMITIVE_CAP
        {
            for slot in object.slots() {
                // safety: Slot niche layout puts Value's repr(C, u8) tag at offset 0 for Slot::Data
                let raw_ptr = slot as *const Slot as *const u8;
                let tag = unsafe { *raw_ptr };
                if tag <= VALUE_TAG_NUMBER || tag.wrapping_sub(VALUE_TAG_ARRAY_ITER) <= 2 {
                    continue;
                }
                if tag == VALUE_TAG_OBJECT {
                    let bits = unsafe { *(raw_ptr.add(8) as *const u64) };
                    self.mark_object_bits(bits);
                    continue;
                }
                if tag == VALUE_TAG_ARRAY {
                    let bits = unsafe { *(raw_ptr.add(8) as *const u64) };
                    self.mark_array_bits(bits);
                    continue;
                }
                self.trace_slot(slot);
            }
        }
        if let Some(prototype) = object.own_prototype() {
            let bits = prototype.0.get();
            if bits != self.object_proto_raw
                && bits != self.function_proto_raw
                && bits != self.last_marked_proto_raw
            {
                self.last_marked_proto_raw = bits;
                self.mark_object_bits(bits);
            }
        }
        if (object.jit_flags & super::object::JIT_FLAG_ORDINARY) != 0 {
            return;
        }
        match &object.class {
            ObjectClass::Ordinary
            | ObjectClass::Arguments(None)
            | ObjectClass::RawJson
            | ObjectClass::ModuleNamespace
            | ObjectClass::DeferredModuleNamespace(_)
            | ObjectClass::Locale(_)
            | ObjectClass::DisplayNames(_)
            | ObjectClass::DurationFormat(_)
            | ObjectClass::UrlPattern(_)
            | ObjectClass::Temporal(_)
            | ObjectClass::Boolean(_)
            | ObjectClass::Number(_)
            | ObjectClass::String(_)
            | ObjectClass::Symbol(_)
            | ObjectClass::BigInt(_)
            | ObjectClass::Error
            | ObjectClass::RegExp(_)
            | ObjectClass::Date(_)
            | ObjectClass::SyncReader
            | ObjectClass::Observer(_)
            | ObjectClass::DataView(_)
            | ObjectClass::TextDecoder(_)
            | ObjectClass::Intl(_)
            | ObjectClass::UrlSearchParams(_)
            | ObjectClass::Promise
            | ObjectClass::ImageData
            | ObjectClass::Path(_)
            | ObjectClass::Matrix(_)
            | ObjectClass::Segmenter(_)
            | ObjectClass::TypedArray(_)
            | ObjectClass::ImageBitmap(_)
            | ObjectClass::FileSystem(_) => {}
            ObjectClass::EventTarget(id) => self.trace_target(*id),
            ObjectClass::XPath(object) => object.trace(self),
            ObjectClass::StyleOm(object) => object.trace(self),
            ObjectClass::Url(state) => self.mark_object(state.borrow().search_params.clone()),
            ObjectClass::Walk(state) => {
                let state = state.borrow();
                self.trace_element(&state.root);
                self.trace_element(&state.current);
                self.trace_value(&state.filter);
            }
            ObjectClass::Arguments(Some(mapped)) => self.mark_scope(mapped.scope.clone()),
            ObjectClass::ArrayProto(array) => self.mark_array(array.clone()),
            ObjectClass::TypedArrayProto(array) => {
                if let Some(object) = &array.borrow().object {
                    self.mark_object(object.clone());
                }
            }
            ObjectClass::Function(closure) => self.trace_closure(closure),
            ObjectClass::Bound(bound) => {
                self.trace_value(&bound.target);
                self.trace_value(&bound.this);
                for arg in &bound.arguments {
                    self.trace_value(arg);
                }
            }
            ObjectClass::Offscreen(canvas) => {
                self.trace_target(canvas.target);
                self.trace_element(&canvas.element);
            }
            ObjectClass::Navigation(record) => self.mark_object(record.1.clone()),
            ObjectClass::Record(record) => self.mark_object(record.1.clone()),
            ObjectClass::Gamepad(record) => record.trace(self),
            ObjectClass::CryptoKey(key) => key.trace(self),
            ObjectClass::MediaMetadata(metadata) => metadata.trace(self),
            ObjectClass::Transfer(object) => object.transfer().trace(self),
            ObjectClass::Svg(value) => {
                if let Some(owner) = value.owner() {
                    self.trace_borrowed_element(&owner);
                }
            }
            ObjectClass::Internals(handle) | ObjectClass::CustomStates(handle) => {
                if let Some(handle) = handle.upgrade() {
                    self.trace_borrowed_element(&handle);
                }
            }
            ObjectClass::Canvas2d(context) => context.trace(self),
            ObjectClass::WebGl(gl) => gl.trace(self),
            ObjectClass::Wasm(wasm_obj) => wasm_obj.trace(self),
            ObjectClass::WebGpu(gpu_obj) => gpu_obj.trace(self),
            ObjectClass::WebCodecs(wc_obj) => wc_obj.trace(self),
            ObjectClass::IndexedDb(item) => item.trace(self),
            ObjectClass::Caches(_) => {}
            ObjectClass::PerfObserver(observer) => observer.trace(self),
            ObjectClass::PerfEntries(entries) => {
                for entry in entries.iter() {
                    entry.trace(self);
                }
            }
            ObjectClass::PerfEntry(entry) => entry.trace(self),
            ObjectClass::Generator(generator) => {
                if self.visit_rc(generator) {
                    generator.borrow().trace(self);
                }
            }
            ObjectClass::AsyncGenerator(generator) => {
                if self.visit_rc(generator) {
                    generator.borrow().trace(self);
                }
            }
            ObjectClass::Native(native) => self.trace_native(native),
            ObjectClass::Proxy(proxy) => {
                if self.visit_rc(proxy) {
                    if let Some(target) = &*proxy.target.borrow() {
                        self.trace_value(target);
                    }
                    if let Some(handler) = &*proxy.handler.borrow() {
                        self.trace_value(handler);
                    }
                }
            }
            ObjectClass::Highlight(record) => {
                if self.visit_rc(&record.ranges) {
                    record.ranges.borrow().trace_strong(self);
                }
            }
            ObjectClass::StaticRange(range) => {
                for container in &range.containers {
                    self.trace_value(container);
                }
            }
            ObjectClass::Map(collection)
            | ObjectClass::Set(collection)
            | ObjectClass::HighlightRegistry(collection) => {
                if self.visit_rc(collection) {
                    collection.borrow().trace_strong(self);
                }
            }
            ObjectClass::WeakMap(collection) | ObjectClass::WeakSet(collection) => {
                if self.visit_rc(collection) {
                    collection.borrow().trace_non_object_keys(self);
                    self.weak_maps.push(collection.clone());
                }
            }
            ObjectClass::WeakRef(target) => target.trace(self),
            ObjectClass::ArrayIterator(iter) => {
                if self.visit_rc(iter) {
                    self.trace_value(&iter.borrow().target);
                }
            }
            ObjectClass::RegExpIterator(iter) => {
                if self.visit_rc(iter) {
                    self.trace_value(&iter.borrow().matcher);
                }
            }
            ObjectClass::Cursor(cursor) => {
                if self.visit_rc(cursor) {
                    let col = cursor.borrow().collection.clone();
                    if self.visit_rc(&col) {
                        col.borrow().trace_strong(self);
                    }
                }
            }
            ObjectClass::Registry(registry) => {
                if self.visit_rc(registry) {
                    registry.borrow().trace(self);
                }
            }
            ObjectClass::FontFace(face) => face.trace(self),
            ObjectClass::Sheet(sheet) => sheet.trace(self),
            ObjectClass::CssRule(rule) => rule.trace(self),
            ObjectClass::RuleList(array) => self.mark_array(array.clone()),
            ObjectClass::MediaList(owner) => self.mark_object(owner.clone()),
            ObjectClass::Attr(record) => record.trace(self),
            ObjectClass::NamedNodeMap(owner) => self.trace_element(owner),
            ObjectClass::DisposableStack(stack) => stack.trace(self),
            ObjectClass::Stream(stream) => stream.trace(self),
            ObjectClass::IteratorHelper(helper) => {
                if self.visit_rc(helper) {
                    helper.borrow().trace(self);
                }
            }
        }
    }

    // no script runs in a pause, so nothing moves under the tracer
    fn rest_now_and_then(&mut self) {
        self.followed = self.followed.wrapping_add(1);
        if self.followed.is_multiple_of(CHUNK_SIZE) {
            crate::host::between::pause();
        }
    }

    fn drain(&mut self) {
        loop {
            let mut progressed = false;
            while let Some(entry) = self.objects.pop() {
                progressed = true;
                self.rest_now_and_then();
                // safety: marked entries stay alive and chunks do not move during marking
                let object = unsafe { (*(*entry).value.get()).as_ref().unwrap_unchecked() };
                self.trace_jsobject(object);
            }
            while let Some(entry) = self.arrays.pop() {
                progressed = true;
                self.rest_now_and_then();
                // safety: marked entries stay alive and chunks do not move during marking
                let array = unsafe { (*(*entry).value.get()).as_ref().unwrap_unchecked() };
                if array.realm != 0 {
                    self.reach_realm(array.realm);
                }
                for value in array.values.as_slice() {
                    let raw_ptr = value as *const Value as *const u8;
                    let tag = unsafe { *raw_ptr };
                    if tag <= VALUE_TAG_NUMBER || tag.wrapping_sub(VALUE_TAG_ARRAY_ITER) <= 2 {
                        continue;
                    }
                    if tag == VALUE_TAG_OBJECT {
                        self.mark_object_bits(unsafe { *(raw_ptr.add(8) as *const u64) });
                        continue;
                    }
                    if tag == VALUE_TAG_ARRAY {
                        self.mark_array_bits(unsafe { *(raw_ptr.add(8) as *const u64) });
                        continue;
                    }
                    self.trace_value(value);
                }
                if let Some(extra) = &array.extra {
                    for (_, property) in &extra.properties {
                        self.trace_slot(&property.slot);
                    }
                    if let Some(Some(prototype)) = &extra.prototype {
                        self.mark_object(prototype.clone());
                    }
                }
            }
            while let Some(entry) = self.scopes.pop() {
                progressed = true;
                self.rest_now_and_then();
                // safety: marked entries stay alive and chunks do not move during marking
                let scope = unsafe { (*(*entry).value.get()).as_ref().unwrap_unchecked() };
                for value in &scope.slots {
                    let raw_ptr = value as *const Value as *const u8;
                    let tag = unsafe { *raw_ptr };
                    if tag <= VALUE_TAG_NUMBER || tag.wrapping_sub(VALUE_TAG_ARRAY_ITER) <= 2 {
                        continue;
                    }
                    if tag == VALUE_TAG_OBJECT {
                        self.mark_object_bits(unsafe { *(raw_ptr.add(8) as *const u64) });
                        continue;
                    }
                    if tag == VALUE_TAG_ARRAY {
                        self.mark_array_bits(unsafe { *(raw_ptr.add(8) as *const u64) });
                        continue;
                    }
                    self.trace_value(value);
                }
                if let Some(parent) = &scope.parent {
                    self.mark_scope_bits(parent.0.get());
                }
            }
            if !progressed && !self.trace_waiting_trees() {
                break;
            }
        }
    }

    pub(super) fn mark_reachable(&mut self) {
        self.drain();
        self.ephemeron_fixpoint();
    }

    fn ephemeron_fixpoint(&mut self) {
        if self.weak_maps.is_empty() {
            return;
        }
        loop {
            let maps = self.weak_maps.clone();
            for collection in maps {
                collection.borrow().trace_weak_values(self);
            }
            // everything was followed before the tables were, so what waits now came from them
            if self.objects.is_empty()
                && self.arrays.is_empty()
                && self.scopes.is_empty()
                && !(self.detached.as_ref()).is_some_and(super::detached::Detached::is_waiting)
            {
                break;
            }
            self.drain();
        }
    }
}

#[inline(always)]
pub(super) fn value_has_interior(value: &Value) -> bool {
    !matches!(
        value,
        Value::Undefined
            | Value::Null
            | Value::Uninitialized
            | Value::Bool(_)
            | Value::Number(_)
            | Value::Object(_)
            | Value::Array(_)
            | Value::ArrayIter(_)
            | Value::String(_)
            | Value::Symbol(_)
            | Value::BigInt(_)
            | Value::Element(_)
    )
}

#[inline(always)]
fn slot_has_interior(slot: &Slot) -> bool {
    match slot {
        Slot::Data(value) => value_has_interior(value),
        Slot::Accessor(accessors) => {
            accessors.get.as_ref().is_some_and(value_has_interior)
                || accessors.set.as_ref().is_some_and(value_has_interior)
        }
    }
}

// whether what the class holds can change, or lead to something new, without a write to the
// object: only classes that hold nothing or name objects fixed as they are made do not
fn class_has_interior(class: &ObjectClass) -> bool {
    if let ObjectClass::Bound(bound) = class {
        return [&bound.target, &bound.this]
            .into_iter()
            .chain(&bound.arguments)
            .any(value_has_interior);
    }
    if let ObjectClass::Function(closure) = class {
        return closure.may_change();
    }
    !matches!(
        class,
        ObjectClass::Ordinary
            | ObjectClass::Arguments(None)
            | ObjectClass::Arguments(Some(_))
            | ObjectClass::RawJson
            | ObjectClass::ModuleNamespace
            | ObjectClass::DeferredModuleNamespace(_)
            | ObjectClass::Locale(_)
            | ObjectClass::DisplayNames(_)
            | ObjectClass::DurationFormat(_)
            | ObjectClass::UrlPattern(_)
            | ObjectClass::Temporal(_)
            | ObjectClass::Boolean(_)
            | ObjectClass::Number(_)
            | ObjectClass::String(_)
            | ObjectClass::Symbol(_)
            | ObjectClass::BigInt(_)
            | ObjectClass::Error
            | ObjectClass::RegExp(_)
            | ObjectClass::Date(_)
            | ObjectClass::SyncReader
            | ObjectClass::Observer(_)
            | ObjectClass::DataView(_)
            | ObjectClass::TextDecoder(_)
            | ObjectClass::Intl(_)
            | ObjectClass::UrlSearchParams(_)
            | ObjectClass::Promise
            | ObjectClass::ImageData
            | ObjectClass::Path(_)
            | ObjectClass::Matrix(_)
            | ObjectClass::Segmenter(_)
            | ObjectClass::TypedArray(_)
            | ObjectClass::ImageBitmap(_)
            | ObjectClass::FileSystem(_)
            | ObjectClass::EventTarget(_)
            | ObjectClass::Caches(_)
            | ObjectClass::Offscreen(_)
            | ObjectClass::Navigation(_)
            | ObjectClass::Record(_)
            | ObjectClass::PerfEntries(_)
            | ObjectClass::RuleList(_)
            | ObjectClass::MediaList(_)
            | ObjectClass::NamedNodeMap(_)
            | ObjectClass::ArrayProto(_)
            | ObjectClass::Internals(_)
            | ObjectClass::CustomStates(_)
    )
}

// asks for memory a loop reaches a few steps on, so that it is there by then
#[inline(always)]
fn fetch_ahead<T>(at: *const T) {
    // safety: a hint alone, which reads nothing and faults on no address
    #[cfg(target_arch = "x86_64")]
    unsafe {
        use std::arch::x86_64::{_MM_HINT_T0, _mm_prefetch};
        _mm_prefetch::<_MM_HINT_T0>(at.cast());
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = at;
}

#[inline(always)]
fn fetch_object(object: &JsObject) {
    fetch_ahead(object.properties.ptr.as_ptr());
    if let ObjectClass::Function(closure) = &object.class {
        fetch_ahead(Rc::as_ptr(closure));
    }
}

#[inline(always)]
fn fetch_array(array: &ArrayData) {
    fetch_ahead(array.values.as_slice().as_ptr());
}

#[inline(always)]
fn fetch_scope(scope: &Scope) {
    fetch_ahead(scope.slots.as_ptr());
}

fn object_needs_old_interior(object: &JsObject) -> bool {
    if (object.jit_flags & super::object::JIT_FLAG_ORDINARY) == 0
        && class_has_interior(&object.class)
    {
        return true;
    }
    object.properties.len != 0
        && object.properties.cap != super::object::SHARED_PRIMITIVE_CAP
        && object.slots().iter().any(slot_has_interior)
}

fn array_needs_old_interior(array: &ArrayData) -> bool {
    array.values.as_slice().iter().any(value_has_interior)
        || array.extra.as_ref().is_some_and(|extra| {
            extra
                .properties
                .iter()
                .any(|(_, p)| slot_has_interior(&p.slot))
        })
}

fn scope_needs_old_interior(scope: &Scope) -> bool {
    scope.slots.iter().any(value_has_interior)
}

impl ScriptRuntime {
    pub(super) fn collect_if_due(&mut self) -> usize {
        if self.nested_runs > 1 || self.gc_inhibit != 0 || !gc_due(self.heap_id) {
            return 0;
        }
        if self.holders != 0 || (self.nested_runs == 1 && !self.gc_safepoint_allowed) {
            return 0;
        }
        self.collect_auto()
    }

    // compiled code writes to the scopes of the frames that run through pointers it took
    // before, so once old they are followed at each collection
    fn keep_running_scopes(&self, heap: &Heap) {
        for frame in &self.frames {
            let mut next = frame.scope.clone();
            while let Some(scope) = next {
                // safety: a running frame holds its scopes, and nothing borrows any now
                unsafe { heap.mark_scope_cached(&scope) };
                next = unsafe { heap.scope_at_ref(&scope, 0) }.and_then(|it| it.parent.clone());
            }
        }
    }

    // for the vm loop only, where no native frame sits above the innermost run
    pub(super) fn collect_at_safepoint(&mut self) -> usize {
        if self.gc_inhibit != 0 || !gc_due(self.heap_id) {
            return 0;
        }
        if self.holders == 0
            && (self.nested_runs == 0 || (self.nested_runs == 1 && self.gc_safepoint_allowed))
        {
            return self.collect_auto();
        }
        // native code under this run may hold anything made before it began, out of sight of
        // the tracer, so only what the run made itself may go
        match self.young_floors.get(self.nested_runs - 1) {
            Some(&floor) if worth_it_in_run(self.heap_id, floor) => self.collect_minor(Some(floor)),
            _ => 0,
        }
    }

    pub(super) fn collect_auto(&mut self) -> usize {
        if full_due(self.heap_id) {
            self.collect_with(None, &mut None)
        } else {
            self.collect_minor(None)
        }
    }

    // a collection between two pieces of script, which hands what a large one freed back to
    // the system
    pub(super) fn collect_and_release(&mut self) {
        let held = held_bytes();
        let full = full_due(self.heap_id);
        let cleared = self.collect_auto();
        // what a minor one frees is taken again soon
        if (full && cleared >= 32_768) || held.saturating_sub(held_bytes()) >= 32 << 20 {
            crate::release_memory();
        }
    }

    pub(crate) fn collect_garbage(&mut self) -> usize {
        self.collect_with(None, &mut None)
    }

    // a collection that holds these detached trees only as far as the page reaches them
    pub(super) fn collect_around(
        &mut self,
        detached: super::detached::Detached,
    ) -> super::detached::Detached {
        let mut detached = Some(detached);
        self.collect_with(None, &mut detached);
        detached.expect("the collection gives the trees back")
    }

    fn collect_minor(&mut self, young_from: Option<[u64; 3]>) -> usize {
        let _profile = crate::profile::scope("script: young garbage");
        let Some(heap_ptr) = heap_for(self.heap_id) else {
            return 0;
        };
        let heap = unsafe { &*heap_ptr };
        if heap.active_borrows() != 0 {
            return 0;
        }
        let object_proto_raw = self.intrinsics.object_prototype.raw_bits();
        let function_proto_raw = self.intrinsics.function_prototype.raw_bits();
        let mut tracer = Tracer::new(
            heap_ptr,
            self.heap_id,
            true,
            object_proto_raw,
            function_proto_raw,
        );
        tracer.host_objects = self.host_objects.take();
        heap.objects
            .push_dirty_and_interior(object_needs_old_interior, &mut tracer.objects);
        heap.arrays
            .push_dirty_and_interior(array_needs_old_interior, &mut tracer.arrays);
        heap.scopes
            .push_dirty_and_interior(scope_needs_old_interior, &mut tracer.scopes);
        if let Some([objects, arrays, scopes]) = young_from {
            heap.objects
                .push_young_born_before(objects, &mut tracer.objects);
            heap.arrays
                .push_young_born_before(arrays, &mut tracer.arrays);
            heap.scopes
                .push_young_born_before(scopes, &mut tracer.scopes);
        }
        self.trace_roots(&mut tracer);
        {
            let mut buffer_objects = self.intrinsics.buffer_objects.borrow_mut();
            buffer_objects.retain(|_, (weak, object)| {
                if weak.strong_count() > 0 {
                    tracer.mark_object(object.clone());
                    true
                } else {
                    false
                }
            });
        }
        {
            let mut buffer_flags = self.intrinsics.buffer_flags.borrow_mut();
            if !buffer_flags.is_empty() {
                buffer_flags.retain(|_, (weak, _)| weak.strong_count() > 0);
            }
        }
        tracer.mark_reachable();
        let weak_maps = std::mem::take(&mut tracer.weak_maps);
        let mut host_objects = std::mem::take(&mut tracer.host_objects);
        host_objects.retain(|_, (_, object)| tracer.is_object_marked(object.downgrade()));
        self.host_objects.replace(host_objects);
        drop(tracer);

        // invalidate JIT GetGlobal inline caches before sweeping any handles
        self.global.bump_version();
        let (obj_swept, obj_promoted) =
            heap.objects
                .sweep_young(object_needs_old_interior, fetch_object, |obj| {
                    obj.properties.recycle_into(heap)
                });
        let (arr_swept, arr_promoted) =
            heap.arrays
                .sweep_young(array_needs_old_interior, fetch_array, |array| {
                    array.values.recycle_into(heap)
                });
        let (scope_swept, scope_promoted) =
            heap.scopes
                .sweep_young(scope_needs_old_interior, fetch_scope, |scope| {
                    heap.recycle_scope_slots(std::mem::take(&mut scope.slots))
                });
        let cleared = obj_swept + arr_swept + scope_swept;
        let promoted = obj_promoted + arr_promoted + scope_promoted;
        let stacks = unsafe { &mut *heap.error_stacks.get() };
        if !stacks.is_empty() {
            stacks.retain(|&raw, _| {
                let (_, epoch, index) = unpack_handle(raw);
                heap.objects.entry_if_alive(index, epoch).is_some()
            });
        }
        self.keep_running_scopes(heap);
        heap.old_live
            .set(heap.old_live.get().saturating_add(promoted));
        heap.allocs_since_gc.set(0);
        if young_from.is_some() {
            heap.raise_held_ceiling();
        }
        heap.swept.set(true);
        let targets = &self.event_targets;
        self.xhr.retain(|id, _| {
            targets
                .get(id)
                .is_some_and(super::object::ObjectWeak::is_alive)
        });
        for collection in weak_maps {
            if let Ok(mut collection) = collection.try_borrow_mut() {
                collection.prune();
            }
        }
        cleared
    }

    fn collect_with(
        &mut self,
        young_from: Option<[u64; 3]>,
        detached: &mut Option<super::detached::Detached>,
    ) -> usize {
        let _profile = crate::profile::scope("script: garbage");
        let Some(heap_ptr) = heap_for(self.heap_id) else {
            return 0;
        };
        let heap = unsafe { &*heap_ptr };
        if heap.active_borrows() != 0 {
            return 0;
        }
        let object_proto_raw = self.intrinsics.object_prototype.raw_bits();
        let function_proto_raw = self.intrinsics.function_prototype.raw_bits();
        let mut tracer = Tracer::new(
            heap_ptr,
            self.heap_id,
            false,
            object_proto_raw,
            function_proto_raw,
        );
        tracer.host_objects = self.host_objects.take();
        tracer.detached = detached.take();
        for id in self.signals.keys().chain(self.xhr.keys()) {
            let target = events::ListenerTarget::Object(*id);
            if let Some(listeners) = self.event_listeners.remove(&target) {
                tracer.target_listeners.insert(*id, listeners);
            }
        }
        if !self.xhr.is_empty() {
            let own = |(target, _): &(events::ListenerTarget, String), _: &mut Value| matches!(target, events::ListenerTarget::Object(id) if self.xhr.contains_key(id));
            for ((target, event), handler) in self.event_handlers.extract_if(own) {
                if let events::ListenerTarget::Object(id) = target {
                    let handlers = tracer.target_handlers.entry(id).or_default();
                    handlers.push((event, handler));
                }
            }
        }
        // pinned intrinsics are roots and their outgoing edges (e.g. properties added to
        // Object.prototype or global constructors) must be traced too
        heap.objects.push_pinned(&mut tracer.objects);
        heap.arrays.push_pinned(&mut tracer.arrays);
        heap.scopes.push_pinned(&mut tracer.scopes);
        if let Some([objects, arrays, scopes]) = young_from {
            heap.objects.push_born_before(objects, &mut tracer.objects);
            heap.arrays.push_born_before(arrays, &mut tracer.arrays);
            heap.scopes.push_born_before(scopes, &mut tracer.scopes);
        }
        tracer.mark_object(self.intrinsics.object_prototype.clone());
        tracer.mark_object(self.intrinsics.function_prototype.clone());
        self.trace_roots(&mut tracer);
        {
            let mut buffer_objects = self.intrinsics.buffer_objects.borrow_mut();
            buffer_objects.retain(|_, (weak, object)| {
                if weak.strong_count() > 0 {
                    tracer.mark_object(object.clone());
                    true
                } else {
                    false
                }
            });
        }
        {
            let mut buffer_flags = self.intrinsics.buffer_flags.borrow_mut();
            if !buffer_flags.is_empty() {
                buffer_flags.retain(|_, (weak, _)| weak.strong_count() > 0);
            }
        }
        tracer.mark_reachable();
        let mut released = self.retired_realms();
        self.trace_reached_realms(&mut released, &mut tracer);
        while tracer.follow_met_trees() {
            self.trace_reached_realms(&mut released, &mut tracer);
        }
        if tracer.count_detached() {
            // a realm only the trees left over lead to goes with them, and refers to them too
            let mut counted = released.clone();
            self.trace_reached_realms(&mut counted, &mut tracer);
            released = counted;
            tracer.close_detached();
        }
        *detached = tracer.detached.take();
        let doomed = detached.as_mut().map(super::detached::Detached::settle);
        let weak_maps = std::mem::take(&mut tracer.weak_maps);
        for (id, listeners) in std::mem::take(&mut tracer.target_listeners) {
            self.event_listeners
                .insert(events::ListenerTarget::Object(id), listeners);
        }
        for (id, handlers) in std::mem::take(&mut tracer.target_handlers) {
            let target = events::ListenerTarget::Object(id);
            self.event_handlers.extend(
                handlers
                    .into_iter()
                    .map(|(event, handler)| ((target, event), handler)),
            );
        }
        let mut host_objects = std::mem::take(&mut tracer.host_objects);
        host_objects.retain(|_, (_, object)| tracer.is_object_marked(object.downgrade()));
        self.host_objects.replace(host_objects);
        drop(tracer);
        self.release_realms(&released);

        // invalidate JIT GetGlobal inline caches before sweeping any handles
        self.global.bump_version();
        let cleared = heap.objects.sweep_with(object_needs_old_interior, |obj| {
            obj.properties.recycle_into(heap)
        }) + heap.arrays.sweep_with(array_needs_old_interior, |array| {
            array.values.recycle_into(heap)
        }) + heap.scopes.sweep_with(scope_needs_old_interior, |scope| {
            heap.recycle_scope_slots(std::mem::take(&mut scope.slots))
        });
        let stacks = unsafe { &mut *heap.error_stacks.get() };
        if !stacks.is_empty() {
            stacks.retain(|&raw, _| {
                let (_, epoch, index) = unpack_handle(raw);
                heap.objects.entry_if_alive(index, epoch).is_some()
            });
        }
        self.keep_running_scopes(heap);
        let survivors = heap.live_count();
        heap.old_live.set(survivors);
        heap.allocs_since_gc.set(0);
        heap.swept.set(true);
        // nested runs cannot collect pre-floor garbage, so do not ratchet the threshold on it
        if young_from.is_none() {
            heap.gc_threshold.set(NURSERY_THRESHOLD);
            heap.old_threshold
                .set(survivors.saturating_mul(2).max(MINIMUM_THRESHOLD));
        }
        // a request nothing reaches gives up its response now, so it is not counted as held
        let targets = &self.event_targets;
        self.xhr.retain(|id, _| {
            targets
                .get(id)
                .is_some_and(super::object::ObjectWeak::is_alive)
        });
        heap.raise_held_ceiling();

        for collection in weak_maps {
            if let Ok(mut collection) = collection.try_borrow_mut() {
                collection.prune();
                if let Some(doomed) = &doomed {
                    collection.forget_nodes(doomed);
                }
            }
        }
        cleared
    }
}

#[cfg(test)]
fn live_nodes() -> usize {
    HEAPS.with(|cell| {
        let heaps = unsafe { &*cell.get() };
        heaps.iter().flatten().map(|heap| heap.live_count()).sum()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::navigation::{AppUrl, NavigationError, Resource, ResourceProvider};

    #[test]
    fn arena_handles_and_entries_stay_compact() {
        assert_eq!(std::mem::size_of::<ObjectHandle>(), 8);
        assert_eq!(std::mem::size_of::<ObjectWeak>(), 8);
        assert_eq!(std::mem::size_of::<ArrayHandle>(), 8);
        assert_eq!(std::mem::size_of::<ScopeRef>(), 8);
        assert!(!std::mem::needs_drop::<ObjectHandle>());
        assert!(!std::mem::needs_drop::<ObjectWeak>());
        assert!(!std::mem::needs_drop::<ArrayHandle>());
        assert!(!std::mem::needs_drop::<ScopeRef>());
        assert_eq!(std::mem::size_of::<Entry<JsObject>>(), 64);
        assert_eq!(std::mem::size_of::<Entry<ArrayData>>(), 40);
        assert_eq!(std::mem::size_of::<vm::Closure>(), 24);
        assert_eq!(std::mem::size_of::<Value>(), 16);
        assert_eq!(std::mem::size_of::<Slot>(), 16);
        assert_eq!(std::mem::size_of::<compiler::Op>(), 16);
        // verify Value repr(C, u8) and Slot niche layout assumptions used by JIT
        assert_eq!(Value::Undefined.tag(), VALUE_TAG_UNDEFINED);
        assert_eq!(Value::Null.tag(), VALUE_TAG_NULL);
        assert_eq!(Value::Uninitialized.tag(), VALUE_TAG_UNINITIALIZED);
        assert_eq!(Value::Bool(true).tag(), VALUE_TAG_BOOL);
        assert_eq!(Value::Number(1.5).tag(), VALUE_TAG_NUMBER);
        assert_eq!(Value::ArrayIter(0).tag(), VALUE_TAG_ARRAY_ITER);
        let iter_val = Value::ArrayIter(0x1234_5678);
        let iter_slot = unsafe { *((&iter_val as *const Value as *const u8).add(8) as *const u32) };
        assert_eq!(iter_slot, 0x1234_5678);
        assert_eq!(std::mem::size_of::<vm::VmIter>(), 16);
        assert_eq!(std::mem::offset_of!(vm::VmIter, 0), 0);
        assert_eq!(std::mem::offset_of!(vm::VmIter, 1), 8);
        assert_eq!(Value::String(JsStr::new("")).tag(), VALUE_TAG_STRING);
        assert_eq!(Value::Symbol(JsStr::new("s")).tag(), VALUE_TAG_SYMBOL);
        assert_eq!(
            Value::Binding(Rc::new(RefCell::new(Value::Undefined))).tag(),
            VALUE_TAG_BINDING
        );
        assert_eq!(
            Value::ConstBinding(Rc::new(RefCell::new(Value::Undefined))).tag(),
            VALUE_TAG_CONST_BINDING
        );
        assert_eq!(VALUE_TAG_CONST_BINDING, VALUE_TAG_COUNT - 1);
        let data_slot = Slot::Data(Value::Number(42.5));
        let acc_slot = Slot::accessor(None, None);
        let data_tag = unsafe { *(&data_slot as *const Slot as *const u8) };
        let data_num = unsafe { *((&data_slot as *const Slot as *const u8).add(8) as *const f64) };
        let acc_tag = unsafe { *(&acc_slot as *const Slot as *const u8) };
        assert_eq!(data_tag, VALUE_TAG_NUMBER);
        assert_eq!(data_num, 42.5);
        assert!(acc_tag >= VALUE_TAG_COUNT);
        // verify Entry<JsObject> niche-packs Option<JsObject> at offset 8
        let entry = Entry {
            meta: Cell::new(1),
            borrow: Cell::new(0),
            value: UnsafeCell::new(Some(JsObject::new())),
        };
        let entry_base = &entry as *const Entry<JsObject> as usize;
        let obj_addr =
            unsafe { (*entry.value.get()).as_ref().unwrap() as *const JsObject as usize };
        assert_eq!(
            obj_addr - entry_base,
            std::mem::offset_of!(Entry<JsObject>, value)
        );
        // verify Option<ObjectHandle> niche-packs None as 0u64 and MonoIc fits four 16-byte entries
        assert_eq!(std::mem::size_of::<Option<ObjectHandle>>(), 8);
        let none_bits: u64 = unsafe { std::mem::transmute(Option::<ObjectHandle>::None) };
        assert_eq!(none_bits, 0);
        assert_eq!(std::mem::size_of::<super::object::MonoEntry>(), 16);
        assert_eq!(
            std::mem::size_of::<super::object::MonoIc>(),
            16 * super::object::MONO_COUNT
        );
        // verify Entry<ArrayData> niche layout and ArrayData::extra None == 0u64 for JIT array ICs
        assert_eq!(std::mem::size_of::<Entry<ArrayData>>(), 40);
        let arr_entry = Entry {
            meta: Cell::new(1),
            borrow: Cell::new(0),
            value: UnsafeCell::new(Some(ArrayData::default())),
        };
        let arr_base = &arr_entry as *const Entry<ArrayData> as usize;
        let arr_addr =
            unsafe { (*arr_entry.value.get()).as_ref().unwrap() as *const ArrayData as usize };
        assert_eq!(
            arr_addr - arr_base,
            std::mem::offset_of!(Entry<ArrayData>, value)
        );
        let extra_off =
            std::mem::offset_of!(Entry<ArrayData>, value) + std::mem::offset_of!(ArrayData, extra);
        let extra_none = unsafe { *((arr_base + extra_off) as *const u64) };
        assert_eq!(extra_none, 0);
        // verify repr(c) arrayvec ptr/len offsets inside entry<arraydata> for inline jit array ops
        let populated = Entry {
            meta: Cell::new(1),
            borrow: Cell::new(0),
            value: UnsafeCell::new(Some(ArrayData::from(vec![
                Value::Number(7.0),
                Value::Number(9.0),
            ]))),
        };
        let pop_base = &populated as *const Entry<ArrayData> as usize;
        let ptr_off = std::mem::offset_of!(Entry<ArrayData>, value)
            + std::mem::offset_of!(ArrayData, values)
            + std::mem::offset_of!(ArrayVec, ptr);
        let len_off = std::mem::offset_of!(Entry<ArrayData>, value)
            + std::mem::offset_of!(ArrayData, values)
            + std::mem::offset_of!(ArrayVec, len);
        let raw_ptr = unsafe { *((pop_base + ptr_off) as *const *const Value) };
        let raw_len = unsafe { *((pop_base + len_off) as *const u32) };
        assert_eq!(raw_len, 2);
        assert!(matches!(unsafe { &*raw_ptr }, Value::Number(n) if *n == 7.0));
        assert!(matches!(unsafe { &*raw_ptr.add(1) }, Value::Number(n) if *n == 9.0));
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn test_runtime(markup: &str) -> Box<ScriptRuntime> {
        let document = Rc::new(RefCell::new(
            crate::dom::Document::parse(markup).expect("document should parse"),
        ));
        Box::new(ScriptRuntime::new(document))
    }

    #[test]
    fn a_released_runtime_leaves_none_of_its_nodes_whatever_holds_them() {
        let kept = test_runtime("<p></p>");
        let baseline = live_nodes();
        let mut page = test_runtime("<p id='out'></p>");
        page.execute(
            r#"
            const map = new Map();
            for (let i = 0; i < 500; i++) { const box = { i }; box.self = () => map; map.set(box, [box]); }
            document.getElementById("out").addEventListener("click", () => map);
            "#,
        )
        .expect("script should run");
        assert!(live_nodes() > baseline + 1000);
        page.release_heap();
        assert_eq!(live_nodes(), baseline, "a released runtime's nodes all go");
        drop(kept);
    }

    #[test]
    fn lists_windows_and_locations_list_what_they_hold() {
        let document = Document::parse("<p id=a></p><p></p>").expect("document");
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
        runtime
            .execute(
                r##"
            const list = document.querySelectorAll("p");
            const own = (object, key) => Object.getOwnPropertyDescriptor(object, key);
            console.log(Object.keys(list).join(), list.hasOwnProperty(1), list.hasOwnProperty(2), JSON.stringify(Object.keys(document.getElementsByTagName("p"))));
            const named = own(document.getElementsByTagName("p"), "a");
            console.log(named.value.id, named.enumerable, own(document.getElementsByTagName("p"), "item"));
            var mine = 1;
            const keys = Object.keys(window);
            console.log(["name", "onload", "onmessage", "innerWidth", "alert", "mine"].map((key) => keys.filter((other) => other === key).length).join());
            console.log(Object.keys(location).length, own(location, "href").get.call(location) === location.href, JSON.parse(JSON.stringify(location)).href === location.href);
            const error = new DOMException("no", "AbortError");
            const read = (name) => own(DOMException.prototype, name).get.call(error);
            console.log(read("name"), read("message"), read("code"), String(error));
            class Mine extends DOMException {}
            const own_error = new Mine("yes", "DataError");
            console.log(own_error.name, own_error.message, own_error.code, own_error instanceof Mine, own_error instanceof DOMException, new Mine("", "AbortError").code);
            document.body.className = "x y";
            console.log(own(DOMTokenList.prototype, "value").get.call(document.body.classList), String(document.body.classList), "clipboard" in Navigator.prototype, own(History.prototype, "length").get.call(history));
        "##,
            )
            .expect("script");
        let output = runtime.logs();
        assert_eq!(
            output,
            [
                "0,1 true false [\"0\",\"1\"]",
                "a false undefined",
                "1,1,1,1,1,1",
                "13 true true",
                "AbortError no 20 AbortError: no",
                "DataError yes 0 true true 20",
                "x y x y true 0",
            ]
        );
    }

    #[test]
    fn web_interfaces_list_their_members_and_language_ones_do_not() {
        let document = Document::parse("<body></body>").expect("document");
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
        let script = r#"
            const keys = o => { const all = []; for (const k in o) all.push(k); return all; };
            const blob = keys(new Blob(["a"]));
            console.log(["size", "type", "slice", "text"].every(k => blob.includes(k)), blob.includes("constructor"));
            console.log(keys(new Headers()).includes("append"), keys(new URLSearchParams()).includes("get"));
            console.log(Object.keys(URL).includes("createObjectURL"), Object.keys(URL).includes("prototype"));
            console.log(keys([]).length, keys(new Map()).length, keys(new Error("x")).length, keys(() => 1).length, keys(Promise.resolve()).length);
            function tagged() {}
            tagged.note = 1;
            console.log(keys(document.childNodes).includes("item"), keys(new DOMException("x")).includes("ABORT_ERR"), keys(document.implementation).includes("createDocument"), keys(performance).includes("now"));
            console.log(keys(tagged).join(), keys("ab").join(), keys(5).length);
            console.log(Object.keys(Blob.prototype).some(k => k.startsWith("@@")));
            "#;
        runtime.execute(script).expect("script");
        assert_eq!(
            runtime.logs(),
            [
                "true false",
                "true true",
                "true false",
                "0 0 0 0 0",
                "true true true true",
                "note 0,1 0",
                "false"
            ]
        );
    }

    #[test]
    fn host_values_take_subclasses_patches_and_expandos() {
        let document = Document::parse("<body></body>").expect("document");
        let mut runtime = ScriptRuntime::with_resources(
            Rc::new(RefCell::new(document)),
            Default::default(),
            crate::AppUrl::parse("https://app.ceri.invalid/").expect("url"),
        );
        runtime
            .execute(
                r##"
                class Reply extends Response {
                    constructor(body, note) { super(body, { status: 201 }); this.note = note; }
                    get status() { return super.status + 1; }
                    json() { return "mine"; }
                    toString() { return "a reply"; }
                }
                var reply = new Reply("{}", { deep: "kept" });
                console.log(reply instanceof Reply, reply instanceof Response, reply.status, reply.json(), reply.ok, `${reply}`);
                console.log(Object.getPrototypeOf(reply) === Reply.prototype, reply.constructor.name, Object.keys(reply).join());
                for (const [name, args] of [["Blob", [["a"]]], ["File", [["a"], "n"]], ["FormData", []],
                    ["Headers", []], ["Request", ["/x"]], ["Response", []], ["AbortController", []]]) {
                    const Base = globalThis[name];
                    class Own extends Base { extra() { return "extra"; } }
                    const own = new Own(...args), plain = new Base(...args);
                    let bare = "";
                    try { Base(...args); } catch (error) { bare = error.name; }
                    Base.prototype.patched = function () { return this === own ? "own" : "plain"; };
                    console.log(name, typeof Base, own.extra(), own instanceof Base, plain instanceof Own,
                        own.patched(), plain.patched(), bare, Object.keys(own).length, String(own));
                }
                console.log(new File([], "n") instanceof Blob, Object.getPrototypeOf(File) === Blob);
                var headers = new Headers({ a: "1" });
                const get = Headers.prototype.get;
                Headers.prototype.get = function (name) { return "patched " + get.call(this, name); };
                console.log(headers.get("a"));
                Headers.prototype.get = get;
                headers.get = () => "own";
                console.log(headers.get("a"), delete headers.get, headers.get("a"));
                console.log(Response.error().type, Response.json({}).status, Object.getOwnPropertyNames(Response).sort().join());
                var form = new FormData();
                form.append("f", Object.assign(new File(["x"], "n"), { tag: { deep: "in form" } }));
                var loop = new Blob(["x"]);
                loop.self = loop;
                loop = null;
                "##,
            )
            .expect("script");
        let held = runtime.host_objects.borrow().len();
        runtime.collect_garbage();
        assert!(runtime.host_objects.borrow().len() < held);
        runtime
            .execute("console.log(reply.note.deep, form.get('f').tag.deep, reply.json())")
            .expect("script");
        let row = |name: &str| {
            format!("{name} function extra true false own plain TypeError 0 [object {name}]")
        };
        assert_eq!(
            runtime.logs(),
            [
                "true true 202 mine true a reply".to_string(),
                "true Reply note".to_string(),
                row("Blob"),
                row("File"),
                row("FormData"),
                row("Headers"),
                row("Request"),
                row("Response"),
                row("AbortController"),
                "true true".to_string(),
                "patched 1".to_string(),
                "own true 1".to_string(),
                "error 200 error,json,length,name,prototype,redirect".to_string(),
                "kept in form mine".to_string(),
            ]
        );
    }

    #[test]
    fn exceptions_of_the_platform_take_properties_and_know_where_they_were_thrown() {
        let document = Document::parse("<input id=i>").expect("document");
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
        runtime
            .execute(
                r##"
                "use strict";
                var kept;
                function fails() { document.querySelector("!!"); }
                try { fails(); } catch (error) { kept = error; }
                kept.type = "error";
                kept.deep = { note: "kept" };
                Object.defineProperty(kept, "hidden", { value: 1 });
                console.log(kept.name, kept.code, kept.type, kept.hidden, Object.keys(kept).join());
                console.log(kept instanceof DOMException, kept instanceof Error, Object.getPrototypeOf(kept) === DOMException.prototype);
                const [header, first] = kept.stack.split("\n");
                console.log(header === `SyntaxError: ${kept.message}`, first.includes("fails"));
                const reason = AbortSignal.abort().reason;
                console.log(reason.stack.startsWith("AbortError: "), "type" in reason);
                const validity = document.getElementById("i").validity;
                validity.own = 2;
                console.log(validity.own, validity.valid, document.getElementById("i").validity.own);
                const headers = new Headers();
                headers.append({ toString: () => "a" }, { toString: () => "b" });
                console.log(headers.get({ toString: () => "A" }));
                kept.self = kept;
                "##,
            )
            .expect("script");
        runtime.collect_garbage();
        runtime
            .execute("console.log(kept.deep.note, kept.self === kept, typeof kept.stack)")
            .expect("script");
        assert_eq!(
            runtime.logs(),
            [
                "SyntaxError 12 error 1 type,deep",
                "true true true",
                "true true",
                "true false",
                "2 true 2",
                "b",
                "kept true string",
            ]
        );
    }

    #[test]
    fn closures_that_hold_their_own_scope_are_collected() {
        let document =
            crate::dom::Document::parse(r#"<p id="out"></p>"#).expect("document should parse");
        let document = Rc::new(RefCell::new(document));
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime.collect_garbage();
        let baseline = live_nodes();
        runtime
            .execute(
                r#"
                function make(n) { const data = [n]; const self = () => self && data; return data.length; }
                const kept = (() => { const box = { n: 1 }; const self = () => box; box.self = self; return self; })();
                let total = 0;
                for (let i = 0; i < 2000; i++) total += make(i);
                globalThis.check = () => kept().n + total;
                "#,
            )
            .expect("script should run");
        runtime.collect_garbage();
        // the 2000 calls each left a scope, an array and a closure in a cycle; what is left
        // beyond the runtime itself is the script's own top level
        let grown = live_nodes().saturating_sub(baseline);
        assert!(
            grown < 200,
            "{grown} nodes outlived the calls that made them"
        );
        runtime
            .execute(r#"document.getElementById("out").textContent = String(check());"#)
            .expect("what is still reachable keeps working");
        let out = document.borrow().find_element_by_id("out").unwrap();
        assert_eq!(
            document.borrow().element_text_content(out).as_deref(),
            Some("2001")
        );
    }

    #[test]
    fn wave5_prop_ic_stays_compact_and_trim_caches_resets_jit() {
        assert!(std::mem::size_of::<super::object::PropIc>() <= 80);
        let mut page = test_runtime("<p></p>");
        page.execute(
            r#"
            function hot(o) { return o.x + o.y; }
            const sample = { x: 2, y: 3 };
            let sum = 0;
            for (let i = 0; i < 64; i++) sum += hot(sample);
            if (sum !== 320) throw new Error("unexpected sum: " + sum);
            "#,
        )
        .expect("hot loop should succeed");
        page.rest();
        page.execute("if (hot({ x: 10, y: 20 }) !== 30) throw new Error('re-run failed');")
            .expect("execution after rest should re-warm cleanly");
    }

    #[test]
    fn buffers_that_only_garbage_holds_bring_on_a_collection() {
        let mut page = test_runtime("<p></p>");
        let before = held_bytes();
        for _ in 0..40 {
            page.execute(
                "(() => { const box = { bytes: new ArrayBuffer(8 << 20) }; box.self = box; })();",
            )
            .expect("script should run");
        }
        let held = held_bytes() - before;
        assert!(held <= HELD_HEADROOM + (8 << 20), "{held} bytes are held");
        page.execute("globalThis.kept = new ArrayBuffer(8 << 20); kept.transfer(16);")
            .expect("script should run");
        page.collect_garbage();
        assert!(held_bytes() - before < 1024);
    }

    #[test]
    fn a_long_chain_of_observer_rounds_collects_what_it_leaves() {
        let mut page = test_runtime("<p id='p'></p>");
        let before = held_bytes();
        page.execute(
            r#"
            const target = document.getElementById("p");
            let rounds = 0;
            new MutationObserver(() => {
                const box = { bytes: new ArrayBuffer(8 << 20) };
                box.self = box;
                if (++rounds < 40) target.setAttribute("round", rounds);
            }).observe(target, { attributes: true });
            target.setAttribute("round", 0);
            "#,
        )
        .expect("script should run");
        page.advance_time(1).expect("the rounds should end");
        page.execute("if (rounds !== 40) throw new Error(String(rounds));")
            .expect("every round should have run");
        let held = held_bytes() - before;
        assert!(held <= HELD_HEADROOM + (8 << 20), "{held} bytes are held");
    }

    #[test]
    fn a_finished_request_its_own_listener_names_is_collected() {
        struct Hello;
        impl ResourceProvider for Hello {
            fn provide(&self, _url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
                Ok(Some(Resource::new("text/plain", b"hello".to_vec())))
            }
        }
        let document = crate::dom::Document::parse("<p></p>").expect("document should parse");
        let mut page = ScriptRuntime::with_context(
            Rc::new(RefCell::new(document)),
            None,
            Some(Rc::new(Hello)),
            Some(AppUrl::parse("https://app.ceri.invalid/").expect("url should parse")),
            None,
            None,
            None,
        );
        page.execute(
            r#"
            globalThis.seen = [];
            for (const kind of ["arraybuffer", "blob"]) {
                const request = new XMLHttpRequest();
                request.open("GET", "/hello");
                request.responseType = kind;
                request.onload = () => seen.push(request.response === request.response);
                request.addEventListener("loadend", () => seen.push(request.status));
                request.send();
            }
            globalThis.idle = new XMLHttpRequest();
            idle.onload = () => idle;
            idle.addEventListener("error", () => seen.push("error"));
            "#,
        )
        .expect("script should run");
        page.collect_garbage();
        assert_eq!(page.xhr.len(), 3);
        page.advance_time(10).expect("the requests should report");
        page.execute("if (seen.join() !== 'true,200,true,200') throw new Error(seen.join());")
            .expect("both requests should have answered");
        page.collect_garbage();
        assert_eq!(page.xhr.len(), 1);
        page.execute("idle.dispatchEvent(new Event('error')); if (!idle.onload || seen.at(-1) !== 'error') throw new Error('lost');")
            .expect("a request the page still holds keeps its listeners");
    }

    #[test]
    fn minor_gc_preserves_old_to_young_edges_and_collects_young_garbage() {
        let document = crate::dom::Document::parse("<p></p>").expect("document should parse");
        let mut page = ScriptRuntime::new(Rc::new(RefCell::new(document)));
        page.execute(
            r#"
            globalThis.oldObj = { slot: null, count: 0 };
            globalThis.oldArr = [null, 1, 2];
            globalThis.setProp = function (o, v) { o.slot = v; };
            globalThis.setElem = function (a, i, v) { a[i] = v; };
            globalThis.makeScope = function (initial) {
                let held = initial;
                return {
                    set(v) { held = v; },
                    get() { return held; },
                };
            };
            globalThis.oldScope = makeScope("start");
            for (let i = 0; i < 64; i++) {
                setProp(oldObj, { n: i });
                setElem(oldArr, 0, { k: i });
                oldScope.set({ s: i });
            }
            "#,
        )
        .expect("setup should run");
        // promote objects, array, and cached closure scope into old generation
        page.collect_garbage();
        page.execute(
            r#"
            for (let i = 0; i < 5000; i++) {
                const trash = { i, arr: [i, i + 1] };
                if (i === 4999) {
                    setProp(oldObj, { tag: "obj-young", v: trash.i });
                    setElem(oldArr, 0, { tag: "arr-young", v: trash.arr[1] });
                    oldScope.set({ tag: "scope-young", v: 77 });
                }
            }
            "#,
        )
        .expect("mutations should run");
        let before = live_count(page.heap_id);
        let cleared = page.collect_minor(None);
        assert!(
            cleared >= 4000,
            "minor gc should sweep dead young objects, cleared={cleared}, before={before}"
        );
        page.execute(
            r#"
            if (oldObj.slot.tag !== "obj-young" || oldObj.slot.v !== 4999) throw new Error("oldObj lost");
            if (oldArr[0].tag !== "arr-young" || oldArr[0].v !== 5000) throw new Error("oldArr lost");
            if (oldScope.get().tag !== "scope-young" || oldScope.get().v !== 77) throw new Error("oldScope lost");
            "#,
        )
        .expect("promoted edges should survive minor gc");
        // minor gc leaves overwritten old objects for the next full gc
        let full_cleared = page.collect_garbage();
        assert!(
            full_cleared <= 4,
            "unexpected survivors left after minor gc: {full_cleared}"
        );
        assert_eq!(page.collect_garbage(), 0);
    }

    // runs a script, makes all it left old, runs another, collects what is new, and checks
    fn after_a_minor_collection(markup: &str, first: &str, second: &str, check: &str) {
        let mut page = test_runtime(markup);
        page.execute(first).expect("the first script should run");
        page.collect_garbage();
        page.execute(second).expect("the second script should run");
        page.collect_minor(None);
        // takes the slots of whatever was lost
        page.execute(
            "globalThis.fill = []; for (let i = 0; i < 4000; i++) fill.push({ no: [i] });",
        )
        .expect("the page should go on");
        page.execute(check).expect("nothing in use should be lost");
    }

    #[test]
    fn quick_collections_look_again_only_at_old_functions_that_can_change() {
        let looked_at = |make: &str| {
            let mut page = test_runtime("<p></p>");
            page.collect_garbage();
            let count = |page: &ScriptRuntime| {
                let heap = unsafe { &*heap_for(page.heap_id).unwrap() };
                unsafe { (*heap.objects.old_interior.get()).len() }
            };
            let before = count(&page);
            page.execute(&format!(
                "globalThis.made = []; for (let i = 0; i < 500; i++) made.push({make});"
            ))
            .expect("the page should run");
            page.collect_minor(None);
            count(&page) - before
        };
        assert!(looked_at("() => i") < 100);
        assert!(looked_at("function () { return i }") < 100);
        assert!(looked_at("(function () { return () => this }).call({ i })") < 100);
        assert!(looked_at("(function () { return () => this }).call(new Map([[i, {}]]))") >= 500);
        assert!(looked_at("class { value = i }") >= 500);
        assert!(looked_at("({ get() { return super.x + i } }).get") >= 500);
    }

    #[test]
    fn an_old_arrow_keeps_what_the_map_it_calls_this_came_to_hold() {
        after_a_minor_collection(
            "<p></p>",
            "globalThis.add = (function () { return (k, v) => v ? this.set(k, v) : this.get(k) })
                .call(new Map());",
            "for (let i = 0; i < 50; i++) add(i, { n: [i] });",
            "for (let i = 0; i < 50; i++) if (add(i).n[0] !== i) throw new Error('lost ' + i);",
        );
    }

    #[test]
    fn a_promise_an_old_object_came_to_hold_keeps_what_it_settles_with() {
        let mut page = test_runtime("<p></p>");
        let made = "globalThis.cache = { slot: null };
            globalThis.list = [null];
            globalThis.keep = (() => { let held; return { set(v) { held = v }, get() { return held } } })();
            globalThis.open = null;
            const gate = new Promise((done) => open = done);
            globalThis.late = async (n) => { await gate; return { n: 'v' + n } };";
        page.execute(made).expect("the first script should run");
        page.collect_garbage();
        page.execute("cache.slot = late(0); list[0] = late(1); keep.set(late(2));")
            .expect("the promises should be made");
        page.collect_minor(None);
        page.execute("open()").expect("the promises should settle");
        page.collect_minor(None);
        // takes the slots of whatever was lost
        page.execute(
            "globalThis.fill = []; for (let i = 0; i < 4000; i++) fill.push({ no: [i] });",
        )
        .expect("the page should go on");
        page.execute("globalThis.got = []; for (const p of [cache.slot, list[0], keep.get()]) p.then((v) => got.push(v.n));")
            .expect("the promises should answer");
        page.execute("if (got.join() !== 'v0,v1,v2') throw new Error('lost ' + got);")
            .expect("what the promises settled with should last");
    }

    #[test]
    fn a_listener_added_to_an_old_signal_outlives_a_minor_collection() {
        after_a_minor_collection(
            "<p></p>",
            "globalThis.stop = new AbortController(); globalThis.signal = stop.signal; globalThis.req = new XMLHttpRequest(); globalThis.seen = [];",
            "(() => { const a = { n: 1 }; signal.addEventListener('abort', () => seen.push(a.n)); req.addEventListener('load', () => seen.push(a.n + 1)); req.onerror = () => seen.push(a.n + 2) })();",
            "stop.abort(); req.dispatchEvent(new Event('load')); req.dispatchEvent(new Event('error')); if (seen.join() !== '1,2,3') throw new Error('lost ' + seen);",
        );
    }

    #[test]
    fn what_an_old_bound_function_or_weak_ref_leads_to_outlives_a_minor_collection() {
        after_a_minor_collection(
            "<p></p>",
            "globalThis.bound = (function () { return this }).bind(new Headers());",
            "bound().extra = { n: 5 };",
            "if (bound().extra.n !== 5) throw new Error('lost');",
        );
    }

    #[test]
    fn a_loop_keeps_what_it_writes_to_a_scope_that_turned_old_under_it() {
        let mut page = test_runtime("<p></p>");
        page.execute(
            "globalThis.kept = [];
            function run(rounds) {
                let last = null;
                const read = () => last;
                kept.push(read);
                for (let i = 0; i < rounds; i++) {
                    last = { i, more: [i] };
                    if (i === rounds - 1) continue;
                    const waste = { a: i, b: { i } };
                }
                return read;
            }
            for (let i = 0; i < 40; i++) run(300);
            const read = run(1000000);
            for (let i = 0; i < 400000; i++) { const waste = { a: i, b: { i } }; }
            for (const one of kept.slice(0, 40)) if (one().more[0] !== 299) throw new Error('lost');
            if (read().i !== 999999 || read().more[0] !== 999999) throw new Error('lost');",
        )
        .expect("nothing in use should be lost");
    }

    #[test]
    fn calls_that_free_their_scopes_leave_no_list_of_them() {
        let mut page = test_runtime("<p></p>");
        page.execute(
            "function f(n) { let a = n; if (n < 0) globalThis.g = () => a; return a; } let s = 0; for (let i = 0; i < 90000; i++) s += f(i);",
        )
        .expect("the calls should run");
        let heap = unsafe { &*heap_ptr(page.heap_id) };
        let young = unsafe { &*heap.scopes.young.get() }.len();
        assert!(young <= heap.allocs_since_gc.get() + 64, "{young}");
    }
}
