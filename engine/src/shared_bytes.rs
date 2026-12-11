// bytes that several threads read and write at once: the backing store of a SharedArrayBuffer
// and of a shared WebAssembly memory. the allocation is made at its maximum size and never
// moves, so growing on one thread only raises the length the other threads read

use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU16, AtomicU32, AtomicU64, AtomicUsize, Ordering};

// the wide atomics below read the same little-endian bytes the byte accessors write
const _: () = assert!(cfg!(target_endian = "little"));

// every atomic width up to eight bytes is aligned when its offset in the store is
const STORE_ALIGN: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AtomicOp {
    Load,
    Store,
    Add,
    Sub,
    And,
    Or,
    Xor,
    Exchange,
    CompareExchange,
}

pub(crate) struct SharedBytes {
    base: NonNull<u8>,
    capacity: usize,
    len: AtomicUsize,
}

// SAFETY: the allocation is only ever reached through atomics, so any number of threads may
// hold the store and use it at once
unsafe impl Send for SharedBytes {}
// SAFETY: as above
unsafe impl Sync for SharedBytes {}

impl Drop for SharedBytes {
    fn drop(&mut self) {
        // SAFETY: base came from alloc_zeroed with this same layout in new, and no reference
        // into the allocation outlives the store
        unsafe { dealloc(self.base.as_ptr(), Self::layout(self.capacity)) }
    }
}

impl std::fmt::Debug for SharedBytes {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "SharedBytes({} of {})",
            self.len(),
            self.capacity
        )
    }
}

impl SharedBytes {
    fn layout(capacity: usize) -> Layout {
        Layout::from_size_align(capacity.max(1), STORE_ALIGN).expect("a store layout is valid")
    }

    // zeroed bytes with room to grow to capacity; None when the host has no such block
    pub(crate) fn new(len: usize, capacity: usize) -> Option<Arc<Self>> {
        if len > capacity || capacity > isize::MAX as usize - STORE_ALIGN {
            return None;
        }
        // SAFETY: the layout has a size of at least one byte
        let base = NonNull::new(unsafe { alloc_zeroed(Self::layout(capacity)) })?;
        Some(Arc::new(Self {
            base,
            capacity,
            len: AtomicUsize::new(len),
        }))
    }

    pub(crate) fn len(&self) -> usize {
        self.len.load(Ordering::SeqCst)
    }

    // raises the length to at least len; false past the capacity
    pub(crate) fn grow_to(&self, len: usize) -> bool {
        if len > self.capacity {
            return false;
        }
        self.len.fetch_max(len, Ordering::SeqCst);
        true
    }

    fn cells(&self) -> &[AtomicU8] {
        // SAFETY: the allocation holds capacity initialized bytes for as long as self lives,
        // the length never passes capacity nor shrinks, and AtomicU8 has the size and
        // alignment of u8; every access to these bytes on any thread goes through an atomic
        unsafe { std::slice::from_raw_parts(self.base.as_ptr().cast::<AtomicU8>(), self.len()) }
    }

    fn span(&self, offset: usize, len: usize) -> Option<&[AtomicU8]> {
        self.cells().get(offset..offset.checked_add(len)?)
    }

    pub(crate) fn read(&self, offset: usize, out: &mut [u8]) -> bool {
        let Some(cells) = self.span(offset, out.len()) else {
            return false;
        };
        for (byte, cell) in out.iter_mut().zip(cells) {
            *byte = cell.load(Ordering::Relaxed);
        }
        true
    }

    pub(crate) fn read_vec(&self, offset: usize, len: usize) -> Option<Vec<u8>> {
        let cells = self.span(offset, len)?;
        Some(
            cells
                .iter()
                .map(|cell| cell.load(Ordering::Relaxed))
                .collect(),
        )
    }

    pub(crate) fn write(&self, offset: usize, bytes: &[u8]) -> bool {
        let Some(cells) = self.span(offset, bytes.len()) else {
            return false;
        };
        for (cell, byte) in cells.iter().zip(bytes) {
            cell.store(*byte, Ordering::Relaxed);
        }
        true
    }

    // moves len bytes inside the store as memmove does, overlap included
    pub(crate) fn copy_within(&self, from: usize, to: usize, len: usize) -> bool {
        let cells = self.cells();
        let in_bounds = |start: usize| start.checked_add(len).is_some_and(|end| end <= cells.len());
        if !in_bounds(from) || !in_bounds(to) {
            return false;
        }
        let step = |index: usize| {
            cells[to + index].store(
                cells[from + index].load(Ordering::Relaxed),
                Ordering::Relaxed,
            )
        };
        if to <= from {
            (0..len).for_each(step);
        } else {
            (0..len).rev().for_each(step);
        }
        true
    }

    // one sequentially consistent operation on the width bytes at offset, returning the value
    // held before it, zero-extended; None when the bytes are out of bounds or the offset is
    // not a multiple of the width
    pub(crate) fn atomic(
        &self,
        offset: usize,
        width: usize,
        op: AtomicOp,
        operand: u64,
        replacement: u64,
    ) -> Option<u64> {
        if !offset.is_multiple_of(width) {
            return None;
        }
        let cell = self.span(offset, width)?.as_ptr();
        macro_rules! apply {
            ($atomic:ty, $word:ty) => {{
                // SAFETY: cell points at width in-bounds bytes of the allocation; the base is
                // aligned to STORE_ALIGN and offset is a multiple of the width, so the
                // pointer is aligned for the atomic; the bytes are only accessed atomically
                let atomic = unsafe { &*cell.cast::<$atomic>() };
                let operand = operand as $word;
                let order = Ordering::SeqCst;
                u64::from(match op {
                    AtomicOp::Load => atomic.load(order),
                    AtomicOp::Store | AtomicOp::Exchange => atomic.swap(operand, order),
                    AtomicOp::Add => atomic.fetch_add(operand, order),
                    AtomicOp::Sub => atomic.fetch_sub(operand, order),
                    AtomicOp::And => atomic.fetch_and(operand, order),
                    AtomicOp::Or => atomic.fetch_or(operand, order),
                    AtomicOp::Xor => atomic.fetch_xor(operand, order),
                    AtomicOp::CompareExchange => atomic
                        .compare_exchange(operand, replacement as $word, order, order)
                        .unwrap_or_else(|held| held),
                })
            }};
        }
        Some(match width {
            1 => apply!(AtomicU8, u8),
            2 => apply!(AtomicU16, u16),
            4 => apply!(AtomicU32, u32),
            8 => apply!(AtomicU64, u64),
            _ => return None,
        })
    }
}

// what an atomic operation leaves in a little-endian slot no other thread can reach, with the
// value held before it
pub(crate) fn plain_atomic(slot: &mut [u8], op: AtomicOp, operand: u64, replacement: u64) -> u64 {
    let width = slot.len();
    let mask = if width == 8 {
        u64::MAX
    } else {
        (1 << (width * 8)) - 1
    };
    let mut word = [0; 8];
    word[..width].copy_from_slice(slot);
    let held = u64::from_le_bytes(word);
    let operand = operand & mask;
    let next = match op {
        AtomicOp::Load => held,
        AtomicOp::Store | AtomicOp::Exchange => operand,
        AtomicOp::Add => held.wrapping_add(operand),
        AtomicOp::Sub => held.wrapping_sub(operand),
        AtomicOp::And => held & operand,
        AtomicOp::Or => held | operand,
        AtomicOp::Xor => held ^ operand,
        AtomicOp::CompareExchange if held == operand => replacement,
        AtomicOp::CompareExchange => held,
    };
    slot.copy_from_slice(&next.to_le_bytes()[..width]);
    held
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_access_is_bounded_by_the_current_length_and_growth_keeps_contents() {
        let store = SharedBytes::new(4, 8).expect("a small store allocates");
        assert!(store.write(1, &[7, 8, 9]));
        assert!(!store.write(2, &[1, 2, 3]));
        assert_eq!(store.read_vec(0, 4), Some(vec![0, 7, 8, 9]));
        assert!(store.grow_to(8) && store.grow_to(6) && !store.grow_to(9));
        assert_eq!(store.len(), 8);
        assert!(store.copy_within(1, 2, 3));
        assert_eq!(store.read_vec(0, 6), Some(vec![0, 7, 7, 8, 9, 0]));
        assert!(store.copy_within(2, 1, 3) && !store.copy_within(6, 0, 3));
        assert_eq!(store.read_vec(0, 8), Some(vec![0, 7, 8, 9, 9, 0, 0, 0]));
        let mut out = [0; 2];
        assert!(store.read(6, &mut out) && !store.read(7, &mut out));
        assert!(SharedBytes::new(9, 8).is_none());
    }

    #[test]
    fn atomic_operations_match_their_plain_forms_at_every_width() {
        let ops = [
            (AtomicOp::Store, 0x1122_3344_5566_7788, 0),
            (AtomicOp::Add, 0xffff_ffff_ffff_fff0, 0),
            (AtomicOp::Sub, 3, 0),
            (AtomicOp::And, 0x0f0f_0f0f_0f0f_0f0f, 0),
            (AtomicOp::Or, 0x8000_0000_0000_8080, 0),
            (AtomicOp::Xor, 0xffff_ffff_ffff_ffff, 0),
            (AtomicOp::Exchange, 0x0102_0304_0506_0708, 0),
            (AtomicOp::CompareExchange, 0x0102_0304_0506_0708, 0x55),
            (AtomicOp::CompareExchange, 0x99, 0x66),
            (AtomicOp::Load, 0, 0),
        ];
        for width in [1, 2, 4, 8] {
            let store = SharedBytes::new(16, 16).expect("a small store allocates");
            let mut plain = [0u8; 8];
            for (op, operand, replacement) in ops {
                let held = store.atomic(8, width, op, operand, replacement);
                let expected = plain_atomic(&mut plain[..width], op, operand, replacement);
                assert_eq!(held, Some(expected), "{op:?} at width {width}");
                assert_eq!(store.read_vec(8, width).as_deref(), Some(&plain[..width]));
            }
            assert_eq!(store.atomic(16, width, AtomicOp::Load, 0, 0), None);
            if width > 1 {
                assert_eq!(store.atomic(1, width, AtomicOp::Load, 0, 0), None);
            }
        }
    }

    #[test]
    fn threads_adding_atomically_lose_no_update() {
        let store = SharedBytes::new(8, 8).expect("a small store allocates");
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for _ in 0..20_000 {
                        store.atomic(4, 4, AtomicOp::Add, 1, 0);
                    }
                });
            }
        });
        assert_eq!(store.atomic(4, 4, AtomicOp::Load, 0, 0), Some(80_000));
    }
}
