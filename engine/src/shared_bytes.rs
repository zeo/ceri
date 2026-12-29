// bytes that several threads read and write at once: the backing store of a SharedArrayBuffer
// and of a shared WebAssembly memory. the allocation is made at its maximum size and never
// moves, so growing on one thread only raises the length the other threads read

use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::ptr::NonNull;
use std::sync::atomic::{
    AtomicBool, AtomicU8, AtomicU16, AtomicU32, AtomicU64, AtomicUsize, Ordering,
};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

// the wide atomics below read the same little-endian bytes the byte accessors write
const _: () = assert!(cfg!(target_endian = "little"));

// every atomic width up to eight bytes is aligned when its offset in the store is
const STORE_ALIGN: usize = 8;

// how long a blocked thread sleeps between looks at its stop flag
const WAIT_SLICE: Duration = Duration::from_millis(20);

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WaitOutcome {
    Woken,
    NotEqual,
    TimedOut,
    // the thread's stop flag was raised while it slept
    Stopped,
}

// a reservation follows the backing allocation, even when other workers keep it alive
#[derive(Debug)]
pub(crate) struct Budget {
    used: AtomicUsize,
    limit: usize,
}

#[derive(Debug)]
pub(crate) struct Reservation {
    budget: &'static Budget,
    bytes: usize,
}

impl Budget {
    pub(crate) const fn new(limit: usize) -> Self {
        Self {
            used: AtomicUsize::new(0),
            limit,
        }
    }

    pub(crate) fn reservation(&'static self) -> Reservation {
        Reservation {
            budget: self,
            bytes: 0,
        }
    }
}

impl Reservation {
    pub(crate) fn bytes(&self) -> usize {
        self.bytes
    }

    pub(crate) fn grow(&mut self, extra: usize) -> bool {
        if extra == 0 {
            return true;
        }
        let result = self
            .budget
            .used
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(extra)
                    .filter(|&next| next <= self.budget.limit)
            });
        if result.is_err() {
            return false;
        }
        self.bytes += extra;
        true
    }

    pub(crate) fn release(&mut self, bytes: usize) {
        self.bytes -= bytes;
        self.budget.used.fetch_sub(bytes, Ordering::Relaxed);
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.release(self.bytes);
    }
}

pub(crate) static STORES: Budget = Budget::new(if usize::BITS >= 64 {
    1024 << 20
} else {
    256 << 20
});

pub(crate) struct SharedBytes {
    _reservation: Reservation,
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
        let mut reservation = STORES.reservation();
        if !reservation.grow(capacity) {
            return None;
        }
        // SAFETY: the layout has a size of at least one byte
        let base = NonNull::new(unsafe { alloc_zeroed(Self::layout(capacity)) })?;
        Some(Arc::new(Self {
            _reservation: reservation,
            base,
            capacity,
            len: AtomicUsize::new(len),
        }))
    }

    pub(crate) fn len(&self) -> usize {
        self.len.load(Ordering::SeqCst)
    }

    // where the store lives, which names it in the waiter table
    fn identity(&self) -> usize {
        self.base.as_ptr() as usize
    }

    // adds delta bytes and returns the length before, or None past the capacity
    pub(crate) fn grow_by(&self, delta: usize) -> Option<usize> {
        self.len
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |len| {
                len.checked_add(delta).filter(|next| *next <= self.capacity)
            })
            .ok()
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

    pub(crate) fn fill(&self, offset: usize, len: usize, value: u8) -> bool {
        let Some(cells) = self.span(offset, len) else {
            return false;
        };
        for cell in cells {
            cell.store(value, Ordering::Relaxed);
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

    // sleeps while the width bytes at offset hold expected, until a notify at that offset, the
    // timeout, or the thread's stop flag; None when this thread may not block
    pub(crate) fn wait(
        &self,
        offset: usize,
        width: usize,
        expected: u64,
        timeout: Option<Duration>,
    ) -> Option<WaitOutcome> {
        let stop = BLOCKING.with(|blocking| blocking.borrow().clone())?;
        let deadline = timeout.and_then(|timeout| Instant::now().checked_add(timeout));
        let key = (self.identity(), offset);
        let mut queues = waiter_queues();
        // the comparison runs under the table lock that notify takes, so a store followed by
        // a notify cannot fall between the comparison and the enqueue
        if self.atomic(offset, width, AtomicOp::Load, 0, 0) != Some(expected) {
            return Some(WaitOutcome::NotEqual);
        }
        let waiter = Arc::new(Waiter::default());
        queues.entry(key).or_default().push_back(waiter.clone());
        loop {
            if waiter.woken.load(Ordering::SeqCst) {
                return Some(WaitOutcome::Woken);
            }
            let now = Instant::now();
            let outcome = if stop.load(Ordering::Acquire) {
                Some(WaitOutcome::Stopped)
            } else if deadline.is_some_and(|deadline| now >= deadline) {
                Some(WaitOutcome::TimedOut)
            } else {
                None
            };
            if let Some(outcome) = outcome {
                remove_waiter(&mut queues, key, &waiter);
                return Some(outcome);
            }
            let slice = deadline.map_or(WAIT_SLICE, |deadline| (deadline - now).min(WAIT_SLICE));
            queues = waiter
                .condvar
                .wait_timeout(queues, slice)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    // queues a waiter that never blocks, for the caller to poll; None when the bytes do not
    // hold expected
    pub(crate) fn wait_async(
        self: &Arc<Self>,
        offset: usize,
        width: usize,
        expected: u64,
    ) -> Option<AsyncWaiter> {
        let mut queues = waiter_queues();
        if self.atomic(offset, width, AtomicOp::Load, 0, 0) != Some(expected) {
            return None;
        }
        let waiter = Arc::new(Waiter::default());
        queues
            .entry((self.identity(), offset))
            .or_default()
            .push_back(waiter.clone());
        Some(AsyncWaiter {
            store: self.clone(),
            offset,
            waiter,
        })
    }

    // wakes up to count waiters at offset, oldest first, and returns how many
    pub(crate) fn notify(&self, offset: usize, count: usize) -> usize {
        let key = (self.identity(), offset);
        let mut queues = waiter_queues();
        let Some(queue) = queues.get_mut(&key) else {
            return 0;
        };
        let woken = count.min(queue.len());
        for waiter in queue.drain(..woken) {
            waiter.woken.store(true, Ordering::SeqCst);
            waiter.condvar.notify_one();
        }
        if queue.is_empty() {
            queues.remove(&key);
        }
        woken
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

#[derive(Default)]
struct Waiter {
    woken: AtomicBool,
    condvar: Condvar,
}

// waiters by store address and byte offset in the store; a queued waiter's thread or its
// AsyncWaiter holds the store, so an address is never reused while it has an entry
type WaiterQueues = BTreeMap<(usize, usize), VecDeque<Arc<Waiter>>>;

static WAITERS: Mutex<WaiterQueues> = Mutex::new(BTreeMap::new());

fn waiter_queues() -> MutexGuard<'static, WaiterQueues> {
    WAITERS.lock().unwrap_or_else(PoisonError::into_inner)
}

fn remove_waiter(queues: &mut WaiterQueues, key: (usize, usize), waiter: &Arc<Waiter>) {
    if let Some(queue) = queues.get_mut(&key) {
        queue.retain(|queued| !Arc::ptr_eq(queued, waiter));
        if queue.is_empty() {
            queues.remove(&key);
        }
    }
}

// a queued waiter owned by a thread that keeps running, as Atomics.waitAsync makes
pub(crate) struct AsyncWaiter {
    store: Arc<SharedBytes>,
    offset: usize,
    waiter: Arc<Waiter>,
}

impl AsyncWaiter {
    pub(crate) fn woken(&self) -> bool {
        self.waiter.woken.load(Ordering::SeqCst)
    }

    // leaves the queue on a timeout; false when a notify got there first
    pub(crate) fn cancel(&self) -> bool {
        let mut queues = waiter_queues();
        if self.woken() {
            return false;
        }
        remove_waiter(
            &mut queues,
            (self.store.identity(), self.offset),
            &self.waiter,
        );
        true
    }
}

impl Drop for AsyncWaiter {
    fn drop(&mut self) {
        self.cancel();
    }
}

thread_local! {
    // set on threads that may sleep in a wait; raising the flag ends a sleep in progress
    static BLOCKING: RefCell<Option<Arc<AtomicBool>>> = const { RefCell::new(None) };
}

// lets this thread block in SharedBytes::wait until stop is raised; a worker thread calls it,
// the thread that runs a window never does
pub(crate) fn allow_blocking(stop: Arc<AtomicBool>) {
    BLOCKING.with(|blocking| *blocking.borrow_mut() = Some(stop));
}

// true once this thread was told to stop
pub(crate) fn stopped() -> bool {
    BLOCKING.with(|blocking| {
        let blocking = blocking.borrow();
        blocking
            .as_ref()
            .is_some_and(|stop| stop.load(Ordering::Acquire))
    })
}

pub(crate) fn can_block() -> bool {
    BLOCKING.with(|blocking| blocking.borrow().is_some())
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
        assert_eq!(store.grow_by(4), Some(4));
        assert_eq!(store.grow_by(1), None);
        assert!(store.grow_to(6) && !store.grow_to(9));
        assert_eq!(store.len(), 8);
        assert!(store.copy_within(1, 2, 3));
        assert_eq!(store.read_vec(0, 6), Some(vec![0, 7, 7, 8, 9, 0]));
        assert!(store.copy_within(2, 1, 3) && store.fill(6, 2, 5) && !store.fill(7, 2, 5));
        assert_eq!(store.read_vec(0, 8), Some(vec![0, 7, 8, 9, 9, 0, 5, 5]));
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

    #[test]
    fn wait_needs_a_blocking_thread_and_ends_on_notify_timeout_or_stop() {
        let store = SharedBytes::new(8, 8).expect("a small store allocates");
        assert_eq!(store.wait(0, 4, 0, None), None);
        let timed_out = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let sleeper = scope.spawn(|| {
                allow_blocking(Arc::new(AtomicBool::new(false)));
                assert_eq!(store.wait(0, 4, 1, None), Some(WaitOutcome::NotEqual));
                assert_eq!(
                    store.wait(0, 4, 0, Some(Duration::from_millis(5))),
                    Some(WaitOutcome::TimedOut)
                );
                timed_out.store(true, Ordering::SeqCst);
                store.wait(0, 4, 0, None)
            });
            while !timed_out.load(Ordering::SeqCst) || store.notify(0, usize::MAX) == 0 {
                std::thread::yield_now();
            }
            assert_eq!(
                sleeper.join().expect("the sleeper ends"),
                Some(WaitOutcome::Woken)
            );

            let stop = Arc::new(AtomicBool::new(false));
            let stopped = scope.spawn({
                let stop = stop.clone();
                let store = &store;
                move || {
                    allow_blocking(stop);
                    store.wait(4, 4, 0, None)
                }
            });
            stop.store(true, Ordering::Release);
            assert_eq!(
                stopped.join().expect("the thread ends"),
                Some(WaitOutcome::Stopped)
            );
        });
        assert!(
            waiter_queues()
                .keys()
                .all(|(store_id, _)| *store_id != store.identity())
        );
    }

    #[test]
    fn async_waiters_are_woken_in_order_or_cancelled() {
        let store = SharedBytes::new(8, 8).expect("a small store allocates");
        assert!(store.wait_async(0, 4, 1).is_none());
        let first = store.wait_async(0, 4, 0).expect("the value matches");
        let second = store.wait_async(0, 4, 0).expect("the value matches");
        assert_eq!(store.notify(4, 1), 0);
        assert_eq!(store.notify(0, 1), 1);
        assert!(first.woken() && !second.woken());
        assert!(!first.cancel() && second.cancel());
        assert_eq!(store.notify(0, 1), 0);
    }
}
