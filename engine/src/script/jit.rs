// pure-Rust baseline x86-64 JIT compiler: lowers hot bytecode functions directly to native
// machine code operating on the shared vm_stack, register frame, cached scope chain, and
// monomorphic inline caches, with direct JIT-to-JIT tail jumps and zero-sync leaf helpers

use super::ast::BinaryOperator;
use super::compiler::{Code, Op};
use super::heap::{Entry, Heap};
use super::object::{
    IcGetHit, JIT_FLAG_NO_PROTO_IC, JIT_FLAG_ORDINARY, JIT_FLAG_PROXY, JsObject, MONO_ARRAY_LENGTH,
    MONO_ARRAY_METHOD, MONO_COUNT, MONO_MISSING, MONO_OWN_DATA, MONO_OWN_GETTER, MONO_PROTO_DATA,
    MONO_PROTO_GETTER, MONO_STRING_LENGTH, MONO_STRING_METHOD, MonoEntry, PropIc, Properties,
    SHARED_PRIMITIVE_CAP, Slot,
};
use super::vm::{
    Closure, FLAG_CALLBACK_REUSE, FLAG_CALLEE_ON_STACK, FLAG_CONSTRUCT, FLAG_OWNS_SCOPE,
    FLAG_USES_REGS, FastNativeCall, Frame, Grown, Handler, MAX_FRAMES, Pending, RunResult, Scope,
    VmIter,
};
use super::*;
use std::cell::Cell;
use std::mem::offset_of;

pub(super) const JIT_THRESHOLD: u32 = 16;
const MAX_JIT_OPS: usize = 32_768;
const SCOPE_CACHE_DEPTH: usize = 6;

// helper return status codes shared between generated machine code and Rust helpers
const STATUS_OK: u32 = 0;
const STATUS_FRAME_CHANGED: u32 = 1;
const STATUS_DONE: u32 = 2;
const STATUS_ERR: u32 = 3;
const STATUS_DISPATCH_NEXT: u32 = 4;
const STATUS_CALLBACK_DONE: u32 = 5;
const STATUS_FALLBACK: u32 = u32::MAX;

// x86-64 register numbers
pub(super) const RAX: u8 = 0;
pub(super) const RCX: u8 = 1;
pub(super) const RDX: u8 = 2;
pub(super) const RBX: u8 = 3;
pub(super) const RSP: u8 = 4;
pub(super) const RBP: u8 = 5;
pub(super) const RSI: u8 = 6;
pub(super) const RDI: u8 = 7;
pub(super) const R8: u8 = 8;
pub(super) const R9: u8 = 9;
pub(super) const R10: u8 = 10;
pub(super) const R11: u8 = 11;
pub(super) const R12: u8 = 12;
pub(super) const R13: u8 = 13;
pub(super) const R14: u8 = 14;
pub(super) const R15: u8 = 15;

// pinned callee-saved roles across generated code
pub(super) const R_RT: u8 = RBX;
pub(super) const R_HEAP: u8 = R12;
pub(super) const R_SP: u8 = R13;
pub(super) const R_REGS: u8 = R14;
pub(super) const R_CTX: u8 = R15;

pub(super) const XMM0: u8 = 0;
pub(super) const XMM1: u8 = 1;
pub(super) const XMM2: u8 = 2;
pub(super) const XMM3: u8 = 3;
pub(super) const XMM4: u8 = 4;

// condition codes for 0F 8x rel32
pub(super) const CC_O: u8 = 0x0;
pub(super) const CC_B: u8 = 0x2;
pub(super) const CC_AE: u8 = 0x3;
pub(super) const CC_E: u8 = 0x4;
pub(super) const CC_NE: u8 = 0x5;
pub(super) const CC_BE: u8 = 0x6;
pub(super) const CC_A: u8 = 0x7;
pub(super) const CC_S: u8 = 0x8;
pub(super) const CC_P: u8 = 0xA;
pub(super) const CC_L: u8 = 0xC;
pub(super) const CC_GE: u8 = 0xD;
pub(super) const CC_LE: u8 = 0xE;
pub(super) const CC_G: u8 = 0xF;

// layout constants checked at compile time and verified by heap::tests
pub(super) const VAL_SIZE: i32 = 16;
pub(super) const ENTRY_OBJ_SIZE: usize = std::mem::size_of::<Entry<JsObject>>();
pub(super) const OFF_ENTRY_BORROW: i32 = offset_of!(Entry<JsObject>, borrow) as i32;
const OFF_ENTRY_VAL: i32 = offset_of!(Entry<JsObject>, value) as i32;
pub(super) const OFF_OBJ_PROPS_PTR: i32 =
    OFF_ENTRY_VAL + offset_of!(JsObject, properties) as i32 + offset_of!(Properties, ptr) as i32;
const OFF_OBJ_PROPS_CAP: i32 =
    OFF_ENTRY_VAL + offset_of!(JsObject, properties) as i32 + offset_of!(Properties, cap) as i32;
const OFF_OBJ_PROTOTYPE: i32 = OFF_ENTRY_VAL + offset_of!(JsObject, prototype) as i32;
pub(super) const OFF_OBJ_SHAPE_ID: i32 = OFF_ENTRY_VAL + offset_of!(JsObject, shape_id) as i32;
pub(super) const OFF_OBJ_JIT_FLAGS: i32 = OFF_ENTRY_VAL + offset_of!(JsObject, jit_flags) as i32;

const MONO_ENTRY_SIZE: i32 = std::mem::size_of::<MonoEntry>() as i32;
const OFF_MONO_SHAPE_ID: i32 = offset_of!(MonoEntry, shape_id) as i32;
const OFF_MONO_PROTO_SHAPE_ID: i32 = offset_of!(MonoEntry, proto_shape_id) as i32;
const OFF_MONO_INDEX: i32 = offset_of!(MonoEntry, index) as i32;
const OFF_MONO_KIND: i32 = offset_of!(MonoEntry, kind) as i32;
const OFF_MONO_WRITABLE: i32 = offset_of!(MonoEntry, writable) as i32;

pub(super) const OFF_HEAP_ID: i32 = Heap::OFF_ID as i32;
pub(super) const OFF_HEAP_OBJ_CHUNKS: i32 = Heap::OFF_OBJECTS_CHUNKS as i32;
pub(super) const OFF_HEAP_ARR_CHUNKS: i32 = Heap::OFF_ARRAYS_CHUNKS as i32;
pub(super) const ENTRY_ARR_SIZE: usize = std::mem::size_of::<Entry<ArrayData>>();
pub(super) const OFF_ARR_ENTRY_BORROW: i32 = offset_of!(Entry<ArrayData>, borrow) as i32;
const OFF_ARR_ENTRY_VAL: i32 = offset_of!(Entry<ArrayData>, value) as i32;
pub(super) const OFF_ARR_PTR: i32 =
    OFF_ARR_ENTRY_VAL + offset_of!(ArrayData, values) as i32 + offset_of!(ArrayVec, ptr) as i32;
pub(super) const OFF_ARR_LEN: i32 =
    OFF_ARR_ENTRY_VAL + offset_of!(ArrayData, values) as i32 + offset_of!(ArrayVec, len) as i32;
pub(super) const OFF_ARR_EXTRA: i32 = OFF_ARR_ENTRY_VAL + offset_of!(ArrayData, extra) as i32;
const OFF_ARR_REALM: i32 = OFF_ARR_ENTRY_VAL + offset_of!(ArrayData, realm) as i32;

pub(super) const MAX_FAST_FRAMES: usize = 64;

#[repr(C)]
pub(super) struct FastFrame {
    callee_this: Value,
    caller_return_target: *const u8,
    caller_return_base: *mut Value,
    caller_regs: *mut Value,
    caller_this_ptr: *const Value,
    callee_regs: *mut Value,
    caller_next_pc: u32,
    caller_max_pushes: u16,
    callee_reg_count: u16,
    saved_scope_ptrs: [*mut Value; 2],
    saved_scope_lens: [usize; 2],
    saved_cached_scope_raw: u64,
    saved_cached_scope_depth: u8,
    scope_restore_count: u8,
    flags: u8,
    pending_count: u8,
    chain_base: u32,
    owned_scope_raw: u64,
    iter_base: u32,
    handler_base: u32,
}

impl FastFrame {
    pub(super) fn empty() -> Self {
        Self {
            callee_this: Value::Undefined,
            caller_return_target: std::ptr::null(),
            caller_return_base: std::ptr::null_mut(),
            caller_regs: std::ptr::null_mut(),
            caller_this_ptr: std::ptr::null(),
            callee_regs: std::ptr::null_mut(),
            caller_next_pc: 0,
            caller_max_pushes: 0,
            callee_reg_count: 0,
            saved_scope_ptrs: [std::ptr::null_mut(); 2],
            saved_scope_lens: [0; 2],
            saved_cached_scope_raw: 0,
            saved_cached_scope_depth: 0,
            scope_restore_count: 0,
            flags: 0,
            pending_count: 0,
            chain_base: 0,
            owned_scope_raw: 0,
            iter_base: 0,
            handler_base: 0,
        }
    }
}

const _: () = assert!(std::mem::size_of::<FastFrame>() == 128);

const OFF_FF_CALLEE_THIS: i32 = offset_of!(FastFrame, callee_this) as i32;
const OFF_FF_CALLER_RET_TARGET: i32 = offset_of!(FastFrame, caller_return_target) as i32;
const OFF_FF_CALLER_RET_BASE: i32 = offset_of!(FastFrame, caller_return_base) as i32;
const OFF_FF_CALLER_REGS: i32 = offset_of!(FastFrame, caller_regs) as i32;
const OFF_FF_CALLER_THIS_PTR: i32 = offset_of!(FastFrame, caller_this_ptr) as i32;
const OFF_FF_CALLEE_REGS: i32 = offset_of!(FastFrame, callee_regs) as i32;
const OFF_FF_CALLER_NEXT_PC: i32 = offset_of!(FastFrame, caller_next_pc) as i32;
const OFF_FF_CALLER_MAX_PUSHES: i32 = offset_of!(FastFrame, caller_max_pushes) as i32;
const OFF_FF_SAVED_SCOPE_PTR0: i32 = offset_of!(FastFrame, saved_scope_ptrs) as i32;
const OFF_FF_SAVED_SCOPE_PTR1: i32 = OFF_FF_SAVED_SCOPE_PTR0 + 8;
const OFF_FF_SAVED_SCOPE_LEN0: i32 = offset_of!(FastFrame, saved_scope_lens) as i32;
const OFF_FF_SAVED_SCOPE_LEN1: i32 = OFF_FF_SAVED_SCOPE_LEN0 + 8;
const OFF_FF_SAVED_CACHED_SCOPE_RAW: i32 = offset_of!(FastFrame, saved_cached_scope_raw) as i32;
const OFF_FF_SAVED_CACHED_SCOPE_DEPTH: i32 = offset_of!(FastFrame, saved_cached_scope_depth) as i32;
const OFF_FF_SCOPE_RESTORE: i32 = offset_of!(FastFrame, scope_restore_count) as i32;
const FF_FLAG_SCOPE_ESCAPED: u8 = 1 << 0;
const FF_FLAG_CONSTRUCT: u8 = 1 << 1;

const OFF_FF_FLAGS: i32 = offset_of!(FastFrame, flags) as i32;
const OFF_FF_PENDING_COUNT: i32 = offset_of!(FastFrame, pending_count) as i32;
const OFF_FF_CHAIN_BASE: i32 = offset_of!(FastFrame, chain_base) as i32;
const OFF_FF_OWNED_SCOPE_RAW: i32 = offset_of!(FastFrame, owned_scope_raw) as i32;
const OFF_FF_CALLEE_REG_COUNT: i32 = offset_of!(FastFrame, callee_reg_count) as i32;
const OFF_FF_ITER_BASE: i32 = offset_of!(FastFrame, iter_base) as i32;
const OFF_FF_HANDLER_BASE: i32 = offset_of!(FastFrame, handler_base) as i32;

const CALL_IC_EMPTY: u8 = 0;
const CALL_IC_FAST_JS: u8 = 1;
const CALL_IC_NATIVE: u8 = 2;
const CALL_IC_LEAF_FN: u8 = 3;
const CALL_IC_SCOPED_JS: u8 = 4;
const CALL_IC_NEW_JS: u8 = 5;
const CALL_IC_FLAG_STRICT: u8 = 1;
const CALL_IC_FLAG_BOUND_THIS: u8 = 2;

#[repr(C)]
#[derive(Clone, Copy)]
struct CallIc {
    callee_handle: u64,
    target_ptr: *const u8,
    scope_raw: u64,
    scope_ptr0: *mut Value,
    scope_len0: usize,
    scope_ptr1: *mut Value,
    scope_len1: usize,
    reg_count: u16,
    max_pushes: u16,
    max_scope_depth: u8,
    kind: u8,
    flags: u8,
    _pad: u8,
    bound_this: [u64; 2],
}

impl CallIc {
    const EMPTY: Self = Self {
        callee_handle: 0,
        target_ptr: std::ptr::null(),
        scope_raw: 0,
        scope_ptr0: std::ptr::null_mut(),
        scope_len0: 0,
        scope_ptr1: std::ptr::null_mut(),
        scope_len1: 0,
        reg_count: 0,
        max_pushes: 0,
        max_scope_depth: 0,
        kind: CALL_IC_EMPTY,
        flags: 0,
        _pad: 0,
        bound_this: [0; 2],
    };
}

const _: () = assert!(std::mem::size_of::<CallIc>() == 80);
const CALL_IC_SIZE: i32 = std::mem::size_of::<CallIc>() as i32;

#[repr(C)]
#[derive(Clone, Copy)]
struct CallIcPair {
    entries: [CallIc; 4],
    next: u8,
}

impl CallIcPair {
    const EMPTY: Self = Self {
        entries: [CallIc::EMPTY; 4],
        next: 0,
    };

    #[inline(always)]
    fn select_slot(&mut self, handle: u64) -> &mut CallIc {
        let fits = |entry: &CallIc| entry.kind == CALL_IC_EMPTY || entry.callee_handle == handle;
        if let Some(idx) = self.entries.iter().position(fits) {
            return &mut self.entries[idx];
        }
        let idx = (self.next & 3) as usize;
        self.next = self.next.wrapping_add(1);
        &mut self.entries[idx]
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct GlobalIc {
    version: u64,
    value_bits: [u64; 2],
}

impl GlobalIc {
    const EMPTY: Self = Self {
        version: u64::MAX,
        value_bits: [0; 2],
    };
}

const OFF_GLOBAL_IC_VER: i32 = offset_of!(GlobalIc, version) as i32;
const OFF_GLOBAL_IC_VAL: i32 = offset_of!(GlobalIc, value_bits) as i32;
static ZERO_GLOBAL_VERSION: u64 = 0;

#[inline(always)]
fn global_version_ptr(rt: &ScriptRuntime) -> *const u64 {
    if rt.active_realm == 0 {
        rt.global.version_ptr()
    } else {
        &ZERO_GLOBAL_VERSION as *const u64
    }
}

#[inline(always)]
fn copy_value_bits(val: &Value) -> [u64; 2] {
    debug_assert!(val.is_copy());
    unsafe { std::ptr::read(val as *const Value as *const [u64; 2]) }
}

const OFF_CALL_IC_HANDLE: i32 = offset_of!(CallIc, callee_handle) as i32;
const OFF_CALL_IC_TARGET_PTR: i32 = offset_of!(CallIc, target_ptr) as i32;
const OFF_CALL_IC_SCOPE_RAW: i32 = offset_of!(CallIc, scope_raw) as i32;
const OFF_CALL_IC_SCOPE_PTR0: i32 = offset_of!(CallIc, scope_ptr0) as i32;
const OFF_CALL_IC_SCOPE_LEN0: i32 = offset_of!(CallIc, scope_len0) as i32;
const OFF_CALL_IC_SCOPE_PTR1: i32 = offset_of!(CallIc, scope_ptr1) as i32;
const OFF_CALL_IC_SCOPE_LEN1: i32 = offset_of!(CallIc, scope_len1) as i32;
const OFF_CALL_IC_REG_COUNT: i32 = offset_of!(CallIc, reg_count) as i32;
const OFF_CALL_IC_MAX_PUSHES: i32 = offset_of!(CallIc, max_pushes) as i32;
const OFF_CALL_IC_MAX_SCOPE_DEPTH: i32 = offset_of!(CallIc, max_scope_depth) as i32;
const OFF_CALL_IC_KIND: i32 = offset_of!(CallIc, kind) as i32;
const OFF_CALL_IC_FLAGS: i32 = offset_of!(CallIc, flags) as i32;
const OFF_CALL_IC_BOUND_THIS: i32 = offset_of!(CallIc, bound_this) as i32;

// stack-allocated scratch area inside the JIT prologue (RSP+0..RSP+56)
const SCRATCH_VAL: i32 = 0;
const SCRATCH_TMP: i32 = 16;
const SCRATCH_SAVE0: i32 = 32;
const SCRATCH_SAVE1: i32 = 40;
const SCRATCH_SAVE2: i32 = 48;

// what a slab holds before its first code
pub(super) const SLAB_HEADER: usize = os_mem::UNWIND_HEADER;

const SLAB_SIZE: usize = 65_536;
const PAGE_SIZE: usize = 4_096;

#[cfg(target_os = "windows")]
mod os_mem {
    const MEM_COMMIT_RESERVE: u32 = 0x3000;
    const MEM_RELEASE: u32 = 0x8000;
    const PAGE_READWRITE: u32 = 0x04;
    const PAGE_EXECUTE_READ: u32 = 0x20;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn VirtualAlloc(addr: *mut u8, size: usize, alloc_type: u32, protect: u32) -> *mut u8;
        fn VirtualProtect(
            addr: *mut u8,
            size: usize,
            new_protect: u32,
            old_protect: *mut u32,
        ) -> i32;
        fn VirtualFree(addr: *mut u8, size: usize, free_type: u32) -> i32;
        fn RtlAddFunctionTable(table: *const u8, count: u32, base: u64) -> u8;
        fn RtlDeleteFunctionTable(table: *const u8) -> u8;
    }

    // a RUNTIME_FUNCTION for the whole slab and its UNWIND_INFO, which undoes the one frame
    // every compiled function shares: 56 bytes of scratch under six pushed registers. no
    // prologue is declared, as nothing unwinds from inside one
    pub(super) const UNWIND_HEADER: usize = 32;
    const UNWIND_INFO: [u8; 20] = [
        1, 0, 7, 0, 0, 0x62, 0, 0xF0, 0, 0xE0, 0, 0xD0, 0, 0xC0, 0, 0x30, 0, 0x50, 0, 0,
    ];

    // tells the unwinder how to walk out of code in the slab, so a panic in a helper that
    // compiled code called reaches the frames that entered it
    pub(super) unsafe fn register_unwind(base: *mut u8, cap: usize) {
        unsafe {
            let words = [UNWIND_HEADER as u32, cap as u32, 12];
            std::ptr::copy_nonoverlapping(words.as_ptr().cast::<u8>(), base, 12);
            std::ptr::copy_nonoverlapping(UNWIND_INFO.as_ptr(), base.add(12), UNWIND_INFO.len());
            RtlAddFunctionTable(base, 1, base as u64);
        }
    }

    pub(super) fn alloc_rw(len: usize) -> Option<*mut u8> {
        let len = len.max(super::PAGE_SIZE);
        // safety: requesting a fresh anonymous RW allocation from the OS
        let ptr = unsafe {
            VirtualAlloc(
                std::ptr::null_mut(),
                len,
                MEM_COMMIT_RESERVE,
                PAGE_READWRITE,
            )
        };
        if ptr.is_null() { None } else { Some(ptr) }
    }

    pub(super) unsafe fn protect_rw(ptr: *mut u8, len: usize) -> bool {
        let mut old = 0u32;
        unsafe { VirtualProtect(ptr, len, PAGE_READWRITE, &mut old) != 0 }
    }

    pub(super) unsafe fn protect_rx(ptr: *mut u8, len: usize) -> bool {
        let mut old = 0u32;
        unsafe { VirtualProtect(ptr, len, PAGE_EXECUTE_READ, &mut old) != 0 }
    }

    pub(super) unsafe fn free_exec(ptr: *mut u8, _len: usize) {
        unsafe {
            RtlDeleteFunctionTable(ptr);
            VirtualFree(ptr, 0, MEM_RELEASE);
        }
    }
}

#[cfg(target_os = "linux")]
mod os_mem {
    const PROT_READ: i32 = 1;
    const PROT_WRITE: i32 = 2;
    const PROT_EXEC: i32 = 4;
    const MAP_PRIVATE: i32 = 0x02;
    const MAP_ANONYMOUS: i32 = 0x20;

    unsafe extern "C" {
        fn mmap(
            addr: *mut u8,
            len: usize,
            prot: i32,
            flags: i32,
            fd: i32,
            offset: isize,
        ) -> *mut u8;
        fn mprotect(addr: *mut u8, len: usize, prot: i32) -> i32;
        fn munmap(addr: *mut u8, len: usize) -> i32;
        fn __register_frame(begin: *const u8);
        fn __deregister_frame(begin: *const u8);
    }

    // an .eh_frame of one CIE and one FDE for the whole slab. the CIE describes the one frame
    // every compiled function shares, from its frame pointer: the return address, the caller's
    // rbp, then rbx and r12 to r15 below it
    pub(super) const UNWIND_HEADER: usize = 80;
    const CIE: [u8; 40] = [
        36, 0, 0, 0, 0, 0, 0, 0, 1, b'z', b'R', 0, 1, 0x78, 16, 1, 0, 0x0c, 6, 16, 0x90, 1, 0x86,
        2, 0x83, 3, 0x8c, 4, 0x8d, 5, 0x8e, 6, 0x8f, 7, 0, 0, 0, 0, 0, 0,
    ];

    // tells the unwinder how to walk out of code in the slab, so a panic in a helper that
    // compiled code called reaches the frames that entered it
    pub(super) unsafe fn register_unwind(base: *mut u8, cap: usize) {
        unsafe {
            std::ptr::copy_nonoverlapping(CIE.as_ptr(), base, CIE.len());
            let fde = base.add(CIE.len());
            fde.cast::<u32>().write(28);
            fde.add(4).cast::<u32>().write(CIE.len() as u32 + 4);
            fde.add(8)
                .cast::<u64>()
                .write(base as u64 + UNWIND_HEADER as u64);
            fde.add(16)
                .cast::<u64>()
                .write((cap - UNWIND_HEADER) as u64);
            // the rest of the header is zero: no augmentation data, padding, and the end mark
            __register_frame(base);
        }
    }

    pub(super) fn alloc_rw(len: usize) -> Option<*mut u8> {
        let len = len.max(super::PAGE_SIZE);
        // safety: requesting a fresh anonymous RW mapping from the OS
        let ptr = unsafe {
            mmap(
                std::ptr::null_mut(),
                len,
                PROT_READ | PROT_WRITE,
                MAP_PRIVATE | MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if ptr.is_null() || ptr == usize::MAX as *mut u8 {
            None
        } else {
            Some(ptr)
        }
    }

    pub(super) unsafe fn protect_rw(ptr: *mut u8, len: usize) -> bool {
        unsafe { mprotect(ptr, len, PROT_READ | PROT_WRITE) == 0 }
    }

    pub(super) unsafe fn protect_rx(ptr: *mut u8, len: usize) -> bool {
        unsafe { mprotect(ptr, len, PROT_READ | PROT_EXEC) == 0 }
    }

    pub(super) unsafe fn free_exec(ptr: *mut u8, len: usize) {
        unsafe {
            __deregister_frame(ptr);
            munmap(ptr, len);
        }
    }
}

pub(super) struct ExecSlab {
    base: *mut u8,
    cap: usize,
    used: Cell<usize>,
    rx_end: Cell<usize>,
}

impl ExecSlab {
    pub(super) fn new(cap: usize) -> Option<Self> {
        let base = os_mem::alloc_rw(cap)?;
        // safety: the fresh allocation is writable and at least a page long
        unsafe { os_mem::register_unwind(base, cap) };
        Some(Self {
            base,
            cap,
            used: Cell::new(os_mem::UNWIND_HEADER),
            rx_end: Cell::new(0),
        })
    }

    // carves a 16-byte-aligned code slice with strict W^X transitions on touched pages only
    pub(super) fn alloc_slice(&self, code: &[u8]) -> Option<*const u8> {
        let start = (self.used.get() + 15) & !15;
        let end = start.checked_add(code.len().max(1))?;
        if end > self.cap {
            return None;
        }
        let page_start = start & !(PAGE_SIZE - 1);
        let page_end = (end + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
        let prev_rx = self.rx_end.get();
        unsafe {
            if page_start < prev_rx {
                let rw_len = prev_rx.min(page_end) - page_start;
                if !os_mem::protect_rw(self.base.add(page_start), rw_len) {
                    return None;
                }
            }
            let dst = self.base.add(start);
            std::ptr::copy_nonoverlapping(code.as_ptr(), dst, code.len());
            if !os_mem::protect_rx(self.base.add(page_start), page_end - page_start) {
                return None;
            }
            self.used.set(end);
            if page_end > prev_rx {
                self.rx_end.set(page_end);
            }
            Some(dst)
        }
    }
}

impl Drop for ExecSlab {
    fn drop(&mut self) {
        // safety: base/cap came from os_mem::alloc_rw and every JitCode referencing it has dropped
        unsafe { os_mem::free_exec(self.base, self.cap) };
    }
}

#[derive(Default)]
pub(super) struct JitPool {
    active: Option<Rc<ExecSlab>>,
    slab_count: usize,
}

impl JitPool {
    fn alloc(&mut self, code: &[u8]) -> Option<(Rc<ExecSlab>, *const u8)> {
        if let Some(slab) = self.active.as_ref()
            && let Some(ptr) = slab.alloc_slice(code)
        {
            return Some((slab.clone(), ptr));
        }
        let need = (os_mem::UNWIND_HEADER + code.len().max(1) + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
        let slab = Rc::new(ExecSlab::new(SLAB_SIZE.max(need))?);
        let ptr = slab.alloc_slice(code)?;
        self.active = Some(slab.clone());
        self.slab_count += 1;
        Some((slab, ptr))
    }

    #[cfg(test)]
    pub(super) fn slab_count(&self) -> usize {
        self.slab_count
    }

    pub(super) fn clear_active(&mut self) {
        self.active = None;
        self.slab_count = 0;
    }
}

pub(super) struct JitCode {
    _slab: Rc<ExecSlab>,
    _call_ics: Box<[std::cell::UnsafeCell<CallIcPair>]>,
    _global_ics: Box<[std::cell::UnsafeCell<GlobalIc>]>,
    _shapes: Box<[Rc<super::object::Shape>]>,
    ptr: *const u8,
    pc_offsets: Box<[u32]>,
}

impl std::fmt::Debug for JitCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("JitCode")
    }
}

impl JitCode {
    #[inline(always)]
    pub(super) fn entry(&self) -> extern "sysv64-unwind" fn(*mut JitRun, *const u8) -> u32 {
        // safety: ptr starts with our sysv64 prologue inside an RX ExecSlab
        unsafe { std::mem::transmute(self.ptr) }
    }

    #[inline(always)]
    pub(super) fn try_target(&self, pc: usize) -> Option<*const u8> {
        let offset = unsafe { *self.pc_offsets.get_unchecked(pc) };
        if offset == u32::MAX {
            None
        } else {
            Some(unsafe { self.ptr.add(offset as usize) })
        }
    }

    #[inline(always)]
    pub(super) fn target(&self, pc: usize) -> *const u8 {
        self.try_target(pc).expect("jit entry pc")
    }
}

#[repr(C)]
pub(super) struct JitCtx {
    pub(super) rt: *mut ScriptRuntime,
    pub(super) heap: *const Heap,
    pub(super) stack_ptr: *mut Value,
    pub(super) stack_end: *mut Value,
    pub(super) stack_safe_limit: *mut Value,
    pub(super) sp: *mut Value,
    pub(super) regs: *mut Value,
    pub(super) this_ptr: *const Value,
    pub(super) next_target: *const u8,
    pub(super) array_proto: u64,
    pub(super) string_proto: u64,
    pub(super) global_version_ptr: *const u64,
    // the realm whose code runs, as arrays carry it
    pub(super) realm: u32,
    pub(super) scope_ptrs: [*mut Value; SCOPE_CACHE_DEPTH],
    pub(super) scope_lens: [usize; SCOPE_CACHE_DEPTH],
    // head ScopeRef raw bits and valid depth currently cached in scope_ptrs/scope_lens
    pub(super) cached_scope_raw: u64,
    pub(super) steps: u64,
    pub(super) safepoint_at: u64,
    pub(super) reg_base: usize,
    pub(super) top: usize,
    pub(super) frame_floor: usize,
    pub(super) max_pushes: usize,
    pub(super) fast_frames: *mut FastFrame,
    pub(super) iters_ptr: *mut VmIter,
    pub(super) typeof_headers: [u64; 6],
    pub(super) fast_depth: u32,
    pub(super) fast_limit: u32,
    pub(super) chain_len: u32,
    pub(super) handler_len: u32,
    pub(super) iter_len: u32,
    pub(super) cached_scope_depth: u8,
    pub(super) sampling: u8,
    pub(super) callback_reuse: u8,
}

#[derive(Clone, Copy)]
struct DeepScopeSave {
    ptrs: [*mut Value; SCOPE_CACHE_DEPTH],
    lens: [usize; SCOPE_CACHE_DEPTH],
    raw: u64,
    depth: u8,
}

#[repr(C)]
pub(super) struct JitRun {
    pub(super) ctx: JitCtx,
    pub(super) error: Option<ScriptError>,
    pub(super) result: Option<RunResult>,
    // direct return slot for reusable callback frames to avoid Option<RunResult> churn
    pub(super) callback_ret: Value,
    // keeps the returning function's Rc<Code> alive across the tail-jump into its caller
    pub(super) prev_code: Option<Rc<Code>>,
    deep_scope_saves: Vec<DeepScopeSave>,
}

#[inline]
fn typeof_headers() -> [u64; 6] {
    thread_local! {
        static STATE: ([JsStr; 6], [u64; 6]) = {
            let keep = [
                super::operations::type_name("undefined"),
                super::operations::type_name("object"),
                super::operations::type_name("boolean"),
                super::operations::type_name("number"),
                super::operations::type_name("string"),
                super::operations::type_name("symbol"),
            ];
            let headers = [
                keep[0].header_addr(),
                keep[1].header_addr(),
                keep[2].header_addr(),
                keep[3].header_addr(),
                keep[4].header_addr(),
                keep[5].header_addr(),
            ];
            (keep, headers)
        };
    }
    STATE.with(|(_, headers)| *headers)
}

const OFF_CTX_RT: i32 = offset_of!(JitCtx, rt) as i32;
const OFF_CTX_HEAP: i32 = offset_of!(JitCtx, heap) as i32;
const OFF_CTX_STACK_END: i32 = offset_of!(JitCtx, stack_end) as i32;
const OFF_CTX_STACK_SAFE_LIMIT: i32 = offset_of!(JitCtx, stack_safe_limit) as i32;
pub(super) const OFF_CTX_SP: i32 = offset_of!(JitCtx, sp) as i32;
pub(super) const OFF_CTX_REGS: i32 = offset_of!(JitCtx, regs) as i32;
const OFF_CTX_THIS_PTR: i32 = offset_of!(JitCtx, this_ptr) as i32;
const OFF_CTX_NEXT_TARGET: i32 = offset_of!(JitCtx, next_target) as i32;
const OFF_CTX_ARRAY_PROTO: i32 = offset_of!(JitCtx, array_proto) as i32;
const OFF_CTX_REALM: i32 = offset_of!(JitCtx, realm) as i32;
const OFF_CTX_STRING_PROTO: i32 = offset_of!(JitCtx, string_proto) as i32;
const OFF_CTX_GLOBAL_VER_PTR: i32 = offset_of!(JitCtx, global_version_ptr) as i32;
const OFF_CTX_SCOPE_PTRS: i32 = offset_of!(JitCtx, scope_ptrs) as i32;
const OFF_CTX_SCOPE_LENS: i32 = offset_of!(JitCtx, scope_lens) as i32;
const OFF_CTX_CACHED_SCOPE_RAW: i32 = offset_of!(JitCtx, cached_scope_raw) as i32;
pub(super) const OFF_CTX_STEPS: i32 = offset_of!(JitCtx, steps) as i32;
pub(super) const OFF_CTX_SAFEPOINT: i32 = offset_of!(JitCtx, safepoint_at) as i32;
const OFF_CTX_TOP: i32 = offset_of!(JitCtx, top) as i32;
const OFF_CTX_FRAME_FLOOR: i32 = offset_of!(JitCtx, frame_floor) as i32;
const OFF_CTX_MAX_PUSHES: i32 = offset_of!(JitCtx, max_pushes) as i32;
const OFF_CTX_FAST_FRAMES: i32 = offset_of!(JitCtx, fast_frames) as i32;
const OFF_CTX_ITERS_PTR: i32 = offset_of!(JitCtx, iters_ptr) as i32;
const OFF_CTX_TYPEOF_HEADERS: i32 = offset_of!(JitCtx, typeof_headers) as i32;
const OFF_CTX_FAST_DEPTH: i32 = offset_of!(JitCtx, fast_depth) as i32;
const OFF_CTX_FAST_LIMIT: i32 = offset_of!(JitCtx, fast_limit) as i32;
const OFF_CTX_CHAIN_LEN: i32 = offset_of!(JitCtx, chain_len) as i32;
const OFF_CTX_HANDLER_LEN: i32 = offset_of!(JitCtx, handler_len) as i32;
const OFF_CTX_ITER_LEN: i32 = offset_of!(JitCtx, iter_len) as i32;
const OFF_CTX_CACHED_SCOPE_DEPTH: i32 = offset_of!(JitCtx, cached_scope_depth) as i32;
const OFF_CTX_CALLBACK_REUSE: i32 = offset_of!(JitCtx, callback_reuse) as i32;
const OFF_RUN_CALLBACK_RET: i32 = offset_of!(JitRun, callback_ret) as i32;

pub(super) enum JitOutcome {
    FrameChanged,
    Done(RunResult),
    Error(ScriptError),
}

pub(super) struct Asm {
    pub(super) code: Vec<u8>,
    labels: Vec<Option<usize>>,
    fixups: Vec<(usize, usize)>,
}

impl Asm {
    pub(super) fn new(capacity: usize) -> Self {
        Self {
            code: Vec::with_capacity(capacity),
            labels: Vec::new(),
            fixups: Vec::new(),
        }
    }

    pub(super) fn label(&mut self) -> usize {
        let id = self.labels.len();
        self.labels.push(None);
        id
    }

    pub(super) fn bind(&mut self, label: usize) {
        self.labels[label] = Some(self.code.len());
    }

    pub(super) fn patch_labels(&mut self) {
        for &(patch_at, label) in &self.fixups {
            let target = self.labels[label].expect("all labels bound") as isize;
            let rel = (target - (patch_at as isize + 4)) as i32;
            self.code[patch_at..patch_at + 4].copy_from_slice(&rel.to_le_bytes());
        }
    }

    #[inline(always)]
    pub(super) fn emit(&mut self, byte: u8) {
        self.code.push(byte);
    }

    #[inline(always)]
    fn emit_u32(&mut self, v: u32) {
        self.code.extend_from_slice(&v.to_le_bytes());
    }

    #[inline(always)]
    fn emit_i32(&mut self, v: i32) {
        self.code.extend_from_slice(&v.to_le_bytes());
    }

    #[inline(always)]
    fn emit_u64(&mut self, v: u64) {
        self.code.extend_from_slice(&v.to_le_bytes());
    }

    #[inline(always)]
    fn rex(&mut self, w: u8, r: u8, x: u8, b: u8) {
        let byte = 0x40 | (w << 3) | ((r >> 3) << 2) | ((x >> 3) << 1) | (b >> 3);
        self.emit(byte);
    }

    #[inline(always)]
    pub(super) fn rex_if(&mut self, w: u8, r: u8, x: u8, b: u8) {
        let byte = 0x40 | (w << 3) | ((r >> 3) << 2) | ((x >> 3) << 1) | (b >> 3);
        if byte != 0x40 {
            self.emit(byte);
        }
    }

    #[inline(always)]
    pub(super) fn modrm(&mut self, mode: u8, reg: u8, rm: u8) {
        self.emit((mode << 6) | ((reg & 7) << 3) | (rm & 7));
    }

    // encodes [base + disp], handling RSP/R12 (SIB) and RBP/R13 (disp8=0) accurately
    pub(super) fn emit_mem(&mut self, reg: u8, base: u8, disp: i32) {
        let b7 = base & 7;
        let need_sib = b7 == 4;
        if disp == 0 && b7 != 5 {
            self.modrm(0, reg, b7);
            if need_sib {
                self.emit(0x24);
            }
        } else if (-128..=127).contains(&disp) {
            self.modrm(1, reg, b7);
            if need_sib {
                self.emit(0x24);
            }
            self.emit(disp as i8 as u8);
        } else {
            self.modrm(2, reg, b7);
            if need_sib {
                self.emit(0x24);
            }
            self.emit_i32(disp);
        }
    }

    fn emit_mem_sib(&mut self, reg: u8, base: u8, index: u8, scale_shift: u8, disp: i32) {
        debug_assert!((index & 7) != 4);
        let sib = (scale_shift << 6) | ((index & 7) << 3) | (base & 7);
        if disp == 0 && (base & 7) != 5 {
            self.modrm(0, reg, 4);
            self.emit(sib);
        } else if (-128..=127).contains(&disp) {
            self.modrm(1, reg, 4);
            self.emit(sib);
            self.emit(disp as i8 as u8);
        } else {
            self.modrm(2, reg, 4);
            self.emit(sib);
            self.emit_i32(disp);
        }
    }

    pub(super) fn push(&mut self, r: u8) {
        if r >= 8 {
            self.emit(0x41);
        }
        self.emit(0x50 + (r & 7));
    }

    pub(super) fn pop(&mut self, r: u8) {
        if r >= 8 {
            self.emit(0x41);
        }
        self.emit(0x58 + (r & 7));
    }

    pub(super) fn ret(&mut self) {
        self.emit(0xC3);
    }

    pub(super) fn mov_rr(&mut self, dst: u8, src: u8) {
        self.rex(1, src, 0, dst);
        self.emit(0x89);
        self.modrm(3, src, dst);
    }

    pub(super) fn mov_ri64(&mut self, dst: u8, imm: u64) {
        self.rex(1, 0, 0, dst);
        self.emit(0xB8 + (dst & 7));
        self.emit_u64(imm);
    }

    pub(super) fn mov_ri32(&mut self, dst: u8, imm: u32) {
        self.rex_if(0, 0, 0, dst);
        self.emit(0xB8 + (dst & 7));
        self.emit_u32(imm);
    }

    pub(super) fn mov_r_mem(&mut self, dst: u8, base: u8, disp: i32) {
        self.rex(1, dst, 0, base);
        self.emit(0x8B);
        self.emit_mem(dst, base, disp);
    }

    pub(super) fn mov_mem_r(&mut self, base: u8, disp: i32, src: u8) {
        self.rex(1, src, 0, base);
        self.emit(0x89);
        self.emit_mem(src, base, disp);
    }

    pub(super) fn mov_r32_r32(&mut self, dst: u8, src: u8) {
        self.rex_if(0, src, 0, dst);
        self.emit(0x89);
        self.modrm(3, src, dst);
    }

    pub(super) fn align16(&mut self) {
        while (self.code.len() & 15) != 0 {
            self.emit(0x90);
        }
    }

    pub(super) fn mov_r32_mem(&mut self, dst: u8, base: u8, disp: i32) {
        self.rex_if(0, dst, 0, base);
        self.emit(0x8B);
        self.emit_mem(dst, base, disp);
    }

    fn mov_mem32_r(&mut self, base: u8, disp: i32, src: u8) {
        self.rex_if(0, src, 0, base);
        self.emit(0x89);
        self.emit_mem(src, base, disp);
    }

    fn mov_mem16_r(&mut self, base: u8, disp: i32, src: u8) {
        self.emit(0x66);
        self.rex_if(0, src, 0, base);
        self.emit(0x89);
        self.emit_mem(src, base, disp);
    }

    fn mov_m32_imm(&mut self, base: u8, disp: i32, imm: i32) {
        self.rex_if(0, 0, 0, base);
        self.emit(0xC7);
        self.emit_mem(0, base, disp);
        self.emit_i32(imm);
    }

    pub(super) fn movzx_r_m8(&mut self, dst: u8, base: u8, disp: i32) {
        self.rex_if(0, dst, 0, base);
        self.emit(0x0F);
        self.emit(0xB6);
        self.emit_mem(dst, base, disp);
    }

    fn movzx_r_m16(&mut self, dst: u8, base: u8, disp: i32) {
        self.rex_if(0, dst, 0, base);
        self.emit(0x0F);
        self.emit(0xB7);
        self.emit_mem(dst, base, disp);
    }

    pub(super) fn mov_m8_imm(&mut self, base: u8, disp: i32, imm: u8) {
        self.rex_if(0, 0, 0, base);
        self.emit(0xC6);
        self.emit_mem(0, base, disp);
        self.emit(imm);
    }

    fn mov_m8_r(&mut self, base: u8, disp: i32, src: u8) {
        if src >= 4 || base >= 8 {
            self.rex(0, src, 0, base);
        }
        self.emit(0x88);
        self.emit_mem(src, base, disp);
    }

    pub(super) fn mov_r_sib(&mut self, dst: u8, base: u8, index: u8, scale_shift: u8, disp: i32) {
        self.rex(1, dst, index, base);
        self.emit(0x8B);
        self.emit_mem_sib(dst, base, index, scale_shift, disp);
    }

    pub(super) fn lea_mem(&mut self, dst: u8, base: u8, disp: i32) {
        self.rex(1, dst, 0, base);
        self.emit(0x8D);
        self.emit_mem(dst, base, disp);
    }

    pub(super) fn lea_sib(&mut self, dst: u8, base: u8, index: u8, scale_shift: u8, disp: i32) {
        self.rex(1, dst, index, base);
        self.emit(0x8D);
        self.emit_mem_sib(dst, base, index, scale_shift, disp);
    }

    fn lea_rip_label(&mut self, dst: u8, label: usize) {
        self.rex(1, dst, 0, 0);
        self.emit(0x8D);
        self.modrm(0, dst, 5);
        let at = self.code.len();
        self.emit_i32(0);
        self.fixups.push((at, label));
    }

    fn alu_ri(&mut self, ext: u8, r: u8, imm: i32) {
        self.rex(1, 0, 0, r);
        if (-128..=127).contains(&imm) {
            self.emit(0x83);
            self.modrm(3, ext, r);
            self.emit(imm as i8 as u8);
        } else {
            self.emit(0x81);
            self.modrm(3, ext, r);
            self.emit_i32(imm);
        }
    }

    pub(super) fn add_ri(&mut self, r: u8, imm: i32) {
        self.alu_ri(0, r, imm);
    }

    pub(super) fn sub_ri(&mut self, r: u8, imm: i32) {
        self.alu_ri(5, r, imm);
    }

    pub(super) fn add_rr(&mut self, dst: u8, src: u8) {
        self.rex(1, src, 0, dst);
        self.emit(0x01);
        self.modrm(3, src, dst);
    }

    fn sub_rr(&mut self, dst: u8, src: u8) {
        self.rex(1, src, 0, dst);
        self.emit(0x29);
        self.modrm(3, src, dst);
    }

    pub(super) fn add_r32_rr(&mut self, dst: u8, src: u8) {
        self.rex_if(0, src, 0, dst);
        self.emit(0x01);
        self.modrm(3, src, dst);
    }

    pub(super) fn add_r32_imm(&mut self, r: u8, imm: i32) {
        self.rex_if(0, 0, 0, r);
        if (-128..=127).contains(&imm) {
            self.emit(0x83);
            self.modrm(3, 0, r);
            self.emit(imm as i8 as u8);
        } else {
            self.emit(0x81);
            self.modrm(3, 0, r);
            self.emit_i32(imm);
        }
    }

    pub(super) fn sub_r32_rr(&mut self, dst: u8, src: u8) {
        self.rex_if(0, src, 0, dst);
        self.emit(0x29);
        self.modrm(3, src, dst);
    }

    pub(super) fn sub_r32_imm(&mut self, r: u8, imm: i32) {
        self.rex_if(0, 0, 0, r);
        if (-128..=127).contains(&imm) {
            self.emit(0x83);
            self.modrm(3, 5, r);
            self.emit(imm as i8 as u8);
        } else {
            self.emit(0x81);
            self.modrm(3, 5, r);
            self.emit_i32(imm);
        }
    }

    pub(super) fn imul_r32_rr(&mut self, dst: u8, src: u8) {
        self.rex_if(0, dst, 0, src);
        self.emit(0x0F);
        self.emit(0xAF);
        self.modrm(3, dst, src);
    }

    pub(super) fn imul_r32_rri(&mut self, dst: u8, src: u8, imm: i32) {
        self.rex_if(0, dst, 0, src);
        if (-128..=127).contains(&imm) {
            self.emit(0x6B);
            self.modrm(3, dst, src);
            self.emit(imm as i8 as u8);
        } else {
            self.emit(0x69);
            self.modrm(3, dst, src);
            self.emit_i32(imm);
        }
    }

    pub(super) fn or_r32_imm(&mut self, r: u8, imm: i32) {
        self.rex_if(0, 0, 0, r);
        self.emit(0x81);
        self.modrm(3, 1, r);
        self.emit_i32(imm);
    }

    pub(super) fn xor_r32_imm(&mut self, r: u8, imm: i32) {
        self.rex_if(0, 0, 0, r);
        self.emit(0x81);
        self.modrm(3, 6, r);
        self.emit_i32(imm);
    }

    pub(super) fn shl_r32_ri(&mut self, r: u8, n: u8) {
        self.rex_if(0, 0, 0, r);
        self.emit(0xC1);
        self.modrm(3, 4, r);
        self.emit(n);
    }

    pub(super) fn sar_r32_ri(&mut self, r: u8, n: u8) {
        self.rex_if(0, 0, 0, r);
        self.emit(0xC1);
        self.modrm(3, 7, r);
        self.emit(n);
    }

    pub(super) fn and_r32_imm(&mut self, r: u8, imm: i32) {
        self.rex_if(0, 0, 0, r);
        self.emit(0x81);
        self.modrm(3, 4, r);
        self.emit_i32(imm);
    }

    pub(super) fn and_r32_rr(&mut self, dst: u8, src: u8) {
        self.rex_if(0, src, 0, dst);
        self.emit(0x21);
        self.modrm(3, src, dst);
    }

    pub(super) fn or_r32_rr(&mut self, dst: u8, src: u8) {
        self.rex_if(0, src, 0, dst);
        self.emit(0x09);
        self.modrm(3, src, dst);
    }

    pub(super) fn xor_r32_rr(&mut self, dst: u8, src: u8) {
        self.rex_if(0, src, 0, dst);
        self.emit(0x31);
        self.modrm(3, src, dst);
    }

    pub(super) fn shl_ri(&mut self, r: u8, n: u8) {
        self.rex(1, 0, 0, r);
        self.emit(0xC1);
        self.modrm(3, 4, r);
        self.emit(n);
    }

    pub(super) fn shr_ri(&mut self, r: u8, n: u8) {
        self.rex(1, 0, 0, r);
        self.emit(0xC1);
        self.modrm(3, 5, r);
        self.emit(n);
    }

    pub(super) fn shr_r32_ri(&mut self, r: u8, n: u8) {
        self.rex_if(0, 0, 0, r);
        self.emit(0xC1);
        self.modrm(3, 5, r);
        self.emit(n);
    }

    pub(super) fn shl_r32_cl(&mut self, r: u8) {
        self.rex_if(0, 0, 0, r);
        self.emit(0xD3);
        self.modrm(3, 4, r);
    }

    pub(super) fn sar_r32_cl(&mut self, r: u8) {
        self.rex_if(0, 0, 0, r);
        self.emit(0xD3);
        self.modrm(3, 7, r);
    }

    fn shr_r32_cl(&mut self, r: u8) {
        self.rex_if(0, 0, 0, r);
        self.emit(0xD3);
        self.modrm(3, 5, r);
    }

    fn add_m32_imm(&mut self, base: u8, disp: i32, imm: i32) {
        self.rex_if(0, 0, 0, base);
        if (-128..=127).contains(&imm) {
            self.emit(0x83);
            self.emit_mem(0, base, disp);
            self.emit(imm as i8 as u8);
        } else {
            self.emit(0x81);
            self.emit_mem(0, base, disp);
            self.emit_i32(imm);
        }
    }

    fn sub_m32_imm(&mut self, base: u8, disp: i32, imm: i32) {
        self.rex_if(0, 0, 0, base);
        if (-128..=127).contains(&imm) {
            self.emit(0x83);
            self.emit_mem(5, base, disp);
            self.emit(imm as i8 as u8);
        } else {
            self.emit(0x81);
            self.emit_mem(5, base, disp);
            self.emit_i32(imm);
        }
    }

    pub(super) fn add_m64_imm(&mut self, base: u8, disp: i32, imm: i32) {
        self.rex(1, 0, 0, base);
        if (-128..=127).contains(&imm) {
            self.emit(0x83);
            self.emit_mem(0, base, disp);
            self.emit(imm as i8 as u8);
        } else {
            self.emit(0x81);
            self.emit_mem(0, base, disp);
            self.emit_i32(imm);
        }
    }

    pub(super) fn cmp_r32_r32(&mut self, a: u8, b: u8) {
        self.rex_if(0, b, 0, a);
        self.emit(0x39);
        self.modrm(3, b, a);
    }

    pub(super) fn cmp_r_r(&mut self, a: u8, b: u8) {
        self.rex(1, b, 0, a);
        self.emit(0x39);
        self.modrm(3, b, a);
    }

    fn cmp_r_imm(&mut self, r: u8, imm: i32) {
        self.alu_ri(7, r, imm);
    }

    pub(super) fn cmp_r8_imm(&mut self, r: u8, imm: u8) {
        if r >= 4 {
            self.rex(0, 0, 0, r);
        }
        self.emit(0x80);
        self.modrm(3, 7, r);
        self.emit(imm);
    }

    pub(super) fn cmp_r32_imm(&mut self, r: u8, imm: i32) {
        self.rex_if(0, 0, 0, r);
        self.emit(0x81);
        self.modrm(3, 7, r);
        self.emit_i32(imm);
    }

    fn cmp_r8_mem(&mut self, r: u8, base: u8, disp: i32) {
        if r >= 4 || base >= 8 {
            self.rex(0, r, 0, base);
        }
        self.emit(0x3A);
        self.emit_mem(r, base, disp);
    }

    pub(super) fn cmp_r16_mem(&mut self, r: u8, base: u8, disp: i32) {
        self.emit(0x66);
        self.rex_if(0, r, 0, base);
        self.emit(0x3B);
        self.emit_mem(r, base, disp);
    }

    pub(super) fn cmp_r32_mem(&mut self, r: u8, base: u8, disp: i32) {
        self.rex_if(0, r, 0, base);
        self.emit(0x3B);
        self.emit_mem(r, base, disp);
    }

    fn cmp_r_mem(&mut self, r: u8, base: u8, disp: i32) {
        self.rex(1, r, 0, base);
        self.emit(0x3B);
        self.emit_mem(r, base, disp);
    }

    pub(super) fn cmp_m8_imm(&mut self, base: u8, disp: i32, imm: u8) {
        self.rex_if(0, 0, 0, base);
        self.emit(0x80);
        self.emit_mem(7, base, disp);
        self.emit(imm);
    }

    pub(super) fn cmp_m32_imm(&mut self, base: u8, disp: i32, imm: i32) {
        self.rex_if(0, 0, 0, base);
        self.emit(0x81);
        self.emit_mem(7, base, disp);
        self.emit_i32(imm);
    }

    pub(super) fn cmp_m64_imm(&mut self, base: u8, disp: i32, imm: i32) {
        self.rex(1, 0, 0, base);
        if (-128..=127).contains(&imm) {
            self.emit(0x83);
            self.emit_mem(7, base, disp);
            self.emit(imm as i8 as u8);
        } else {
            self.emit(0x81);
            self.emit_mem(7, base, disp);
            self.emit_i32(imm);
        }
    }

    fn test_rr(&mut self, a: u8, b: u8) {
        self.rex(1, b, 0, a);
        self.emit(0x85);
        self.modrm(3, b, a);
    }

    pub(super) fn test_r32(&mut self, a: u8, b: u8) {
        self.rex_if(0, b, 0, a);
        self.emit(0x85);
        self.modrm(3, b, a);
    }

    pub(super) fn test_m8_imm(&mut self, base: u8, disp: i32, imm: u8) {
        self.rex_if(0, 0, 0, base);
        self.emit(0xF6);
        self.emit_mem(0, base, disp);
        self.emit(imm);
    }

    fn xor_m8_imm(&mut self, base: u8, disp: i32, imm: u8) {
        self.rex_if(0, 0, 0, base);
        self.emit(0x80);
        self.emit_mem(6, base, disp);
        self.emit(imm);
    }

    fn movdqu_load(&mut self, xmm: u8, base: u8, disp: i32) {
        self.emit(0xF3);
        self.rex_if(0, xmm, 0, base);
        self.emit(0x0F);
        self.emit(0x6F);
        self.emit_mem(xmm, base, disp);
    }

    fn movdqu_store(&mut self, base: u8, disp: i32, xmm: u8) {
        self.emit(0xF3);
        self.rex_if(0, xmm, 0, base);
        self.emit(0x0F);
        self.emit(0x7F);
        self.emit_mem(xmm, base, disp);
    }

    pub(super) fn movsd_load(&mut self, xmm: u8, base: u8, disp: i32) {
        self.emit(0xF2);
        self.rex_if(0, xmm, 0, base);
        self.emit(0x0F);
        self.emit(0x10);
        self.emit_mem(xmm, base, disp);
    }

    pub(super) fn movsd_store(&mut self, base: u8, disp: i32, xmm: u8) {
        self.emit(0xF2);
        self.rex_if(0, xmm, 0, base);
        self.emit(0x0F);
        self.emit(0x11);
        self.emit_mem(xmm, base, disp);
    }

    fn sse_sd(&mut self, op: u8, dst: u8, src: u8) {
        self.emit(0xF2);
        self.rex_if(0, dst, 0, src);
        self.emit(0x0F);
        self.emit(op);
        self.modrm(3, dst, src);
    }

    pub(super) fn addsd(&mut self, dst: u8, src: u8) {
        self.sse_sd(0x58, dst, src);
    }

    pub(super) fn subsd(&mut self, dst: u8, src: u8) {
        self.sse_sd(0x5C, dst, src);
    }

    pub(super) fn mulsd(&mut self, dst: u8, src: u8) {
        self.sse_sd(0x59, dst, src);
    }

    pub(super) fn divsd(&mut self, dst: u8, src: u8) {
        self.sse_sd(0x5E, dst, src);
    }

    pub(super) fn sqrtsd(&mut self, dst: u8, src: u8) {
        self.sse_sd(0x51, dst, src);
    }

    pub(super) fn ucomisd(&mut self, a: u8, b: u8) {
        self.emit(0x66);
        self.rex_if(0, a, 0, b);
        self.emit(0x0F);
        self.emit(0x2E);
        self.modrm(3, a, b);
    }

    fn xorpd(&mut self, a: u8, b: u8) {
        self.emit(0x66);
        self.rex_if(0, a, 0, b);
        self.emit(0x0F);
        self.emit(0x57);
        self.modrm(3, a, b);
    }

    pub(super) fn cvttsd2si_r32(&mut self, dst: u8, xmm: u8) {
        self.emit(0xF2);
        self.rex_if(0, dst, 0, xmm);
        self.emit(0x0F);
        self.emit(0x2C);
        self.modrm(3, dst, xmm);
    }

    fn cvttsd2si_r64(&mut self, dst: u8, xmm: u8) {
        self.emit(0xF2);
        self.rex(1, dst, 0, xmm);
        self.emit(0x0F);
        self.emit(0x2C);
        self.modrm(3, dst, xmm);
    }

    pub(super) fn cvtsi2sd_r32(&mut self, xmm: u8, src: u8) {
        self.emit(0xF2);
        self.rex_if(0, xmm, 0, src);
        self.emit(0x0F);
        self.emit(0x2A);
        self.modrm(3, xmm, src);
    }

    fn cvtsi2sd_r64(&mut self, xmm: u8, src: u8) {
        self.emit(0xF2);
        self.rex(1, xmm, 0, src);
        self.emit(0x0F);
        self.emit(0x2A);
        self.modrm(3, xmm, src);
    }

    pub(super) fn movq_xmm_r(&mut self, xmm: u8, r: u8) {
        self.emit(0x66);
        self.rex(1, xmm, 0, r);
        self.emit(0x0F);
        self.emit(0x6E);
        self.modrm(3, xmm, r);
    }

    pub(super) fn jmp(&mut self, label: usize) {
        self.emit(0xE9);
        let at = self.code.len();
        self.emit_i32(0);
        self.fixups.push((at, label));
    }

    pub(super) fn jcc(&mut self, cc: u8, label: usize) {
        self.emit(0x0F);
        self.emit(0x80 + cc);
        let at = self.code.len();
        self.emit_i32(0);
        self.fixups.push((at, label));
    }

    fn jmp_r(&mut self, r: u8) {
        self.rex_if(0, 0, 0, r);
        self.emit(0xFF);
        self.modrm(3, 4, r);
    }

    fn call_r(&mut self, r: u8) {
        self.rex_if(0, 0, 0, r);
        self.emit(0xFF);
        self.modrm(3, 2, r);
    }

    pub(super) fn call_abs(&mut self, addr: usize) {
        self.mov_ri64(RAX, addr as u64);
        self.call_r(RAX);
    }
}

// a function compiled code may enter or answer for in place: one of another realm switches to
// it first, which the general call path does
#[inline(always)]
unsafe fn callee_ref<'a>(
    rt: &ScriptRuntime,
    heap: &'a Heap,
    handle: &ObjectHandle,
) -> Option<&'a super::object::JsObject> {
    unsafe { heap.object_ref(handle) }.filter(|object| object.realm == rt.active_realm)
}

#[inline(always)]
fn compute_fast_limit(rt: &ScriptRuntime) -> u32 {
    MAX_FRAMES
        .saturating_sub(rt.frames.len())
        .min(MAX_FAST_FRAMES) as u32
}

#[inline(always)]
fn ensure_fast_frames_ptr(rt: &mut ScriptRuntime) -> *mut FastFrame {
    if rt.fast_frames.is_empty() {
        rt.fast_frames
            .resize_with(MAX_FAST_FRAMES, FastFrame::empty);
    }
    rt.fast_frames.as_mut_ptr()
}

#[cold]
#[inline(never)]
unsafe fn materialize_fast_frames(run: *mut JitRun) {
    unsafe {
        let ctx = &mut (*run).ctx;
        let depth = ctx.fast_depth as usize;
        if depth == 0 {
            return;
        }
        ctx.fast_depth = 0;
        (*run).deep_scope_saves.clear();
        let rt = &mut *ctx.rt;
        let heap = &*ctx.heap;
        let stack_ptr = ctx.stack_ptr;
        let fast_ptr = ctx.fast_frames;
        let mut total_pending = 0usize;
        for i in 0..depth {
            total_pending += (*fast_ptr.add(i)).pending_count as usize;
        }
        let mut running_pending = rt.vm_pending.len() - total_pending;
        let mut top = ctx.top;
        for i in 0..depth {
            let ff = &mut *fast_ptr.add(i);
            let pending_base = running_pending as u32;
            running_pending += ff.pending_count as usize;
            ff.pending_count = 0;
            rt.frames.get_unchecked_mut(top).pc = ff.caller_next_pc as usize;
            let callee_regs = ff.callee_regs;
            let reg_base =
                (callee_regs as usize - stack_ptr as usize) / std::mem::size_of::<Value>();
            let return_base = (ff.caller_return_base as usize - stack_ptr as usize)
                / std::mem::size_of::<Value>();
            let callee_val = &*callee_regs.sub(1);
            let closure = match callee_val {
                Value::Object(obj) => match heap.object_ref(obj) {
                    Some(borrowed) => match &borrowed.class {
                        ObjectClass::Function(closure) => closure.clone(),
                        ObjectClass::Bound(bound) => match &bound.target {
                            Value::Object(target_h) => match heap.object_ref(target_h) {
                                Some(target_obj) => match &target_obj.class {
                                    ObjectClass::Function(closure) => closure.clone(),
                                    _ => unreachable!("fast frame bound target must be a function"),
                                },
                                None => unreachable!("fast frame bound target must be alive"),
                            },
                            _ => unreachable!("fast frame bound target must be an object"),
                        },
                        _ => unreachable!("fast frame callee must be a function"),
                    },
                    None => unreachable!("fast frame callee must be alive"),
                },
                _ => unreachable!("fast frame callee must be an object"),
            };
            let code = closure.code.clone();
            let pc = code.entry;
            let owned_raw = ff.owned_scope_raw;
            ff.owned_scope_raw = 0;
            let ff_flags = ff.flags;
            ff.flags = 0;
            let escaped_scopes = u16::from((ff_flags & FF_FLAG_SCOPE_ESCAPED) != 0);
            let (stack_base, scope, mut flags) = if owned_raw != 0 {
                (
                    reg_base,
                    Some(super::heap::ScopeRef::from_raw(owned_raw)),
                    FLAG_OWNS_SCOPE | FLAG_CALLEE_ON_STACK,
                )
            } else {
                (
                    reg_base + code.registers as usize,
                    closure.scope.clone(),
                    FLAG_USES_REGS | FLAG_CALLEE_ON_STACK,
                )
            };
            if (ff_flags & FF_FLAG_CONSTRUCT) != 0 {
                flags |= FLAG_CONSTRUCT;
            }
            let this = std::ptr::replace(&mut ff.callee_this, Value::Undefined);
            push_frame_fast(
                &mut rt.frames,
                Frame {
                    code,
                    closure: Some(closure),
                    pc,
                    reg_base,
                    stack_base,
                    return_base,
                    return_target: ff.caller_return_target,
                    handler_base: ff.handler_base,
                    chain_base: ff.chain_base,
                    pending_base,
                    iter_base: ff.iter_base,
                    scope,
                    this,
                    function: Value::Undefined,
                    scopes: 0,
                    escaped_scopes,
                    flags,
                    extra: None,
                },
            );
            top += 1;
        }
        let last = rt.frames.get_unchecked(top);
        ctx.top = top;
        ctx.reg_base = last.reg_base;
        ctx.regs = stack_ptr.add(last.reg_base);
        ctx.max_pushes = last.code.max_pushes as usize;
        ctx.this_ptr = &last.this as *const Value;
        ctx.fast_limit = compute_fast_limit(rt);
    }
}

#[inline(always)]
unsafe fn ensure_materialized(run: *mut JitRun) {
    unsafe {
        if (*run).ctx.fast_depth != 0 {
            materialize_fast_frames(run);
        }
    }
}

#[inline(always)]
unsafe fn sync_from_jit(run: *mut JitRun) -> &'static mut ScriptRuntime {
    unsafe {
        ensure_materialized(run);
        let ctx = &mut (*run).ctx;
        let rt = &mut *ctx.rt;
        let new_len = (ctx.sp as usize - ctx.stack_ptr as usize) / std::mem::size_of::<Value>();
        rt.vm_stack.set_len(new_len);
        rt.steps = ctx.steps;
        rt
    }
}

#[inline(always)]
fn scope_raw(scope: &Option<super::heap::ScopeRef>) -> u64 {
    scope.as_ref().map_or(0, super::heap::ScopeRef::raw_bits)
}

#[inline(always)]
unsafe fn sync_to_jit(run: *mut JitRun, rt: &mut ScriptRuntime, refresh_scopes: bool) {
    unsafe {
        let ctx = &mut (*run).ctx;
        let cap = rt.vm_stack.capacity();
        let len = rt.vm_stack.len();
        if cap - len < ctx.max_pushes {
            rt.vm_stack.reserve(ctx.max_pushes);
        }
        let base = rt.vm_stack.as_mut_ptr();
        let cap = rt.vm_stack.capacity();
        ctx.stack_ptr = base;
        ctx.stack_end = base.add(cap);
        ctx.stack_safe_limit = base.add(cap.saturating_sub(ctx.max_pushes));
        ctx.sp = base.add(rt.vm_stack.len());
        ctx.regs = base.add(ctx.reg_base);
        ctx.this_ptr = &rt.frames.get_unchecked(ctx.top).this as *const Value;
        ctx.global_version_ptr = global_version_ptr(rt);
        ctx.steps = rt.steps;
        ctx.fast_limit = compute_fast_limit(rt);
        ctx.iters_ptr = rt.vm_iters.as_mut_ptr();
        ctx.chain_len = rt.vm_chains.len() as u32;
        ctx.handler_len = rt.vm_handlers.len() as u32;
        ctx.iter_len = rt.vm_iters.len() as u32;
        if refresh_scopes {
            let max_depth = rt.frames.get_unchecked(ctx.top).code.max_scope_depth;
            if max_depth > 0 {
                refresh_scope_cache(ctx, rt);
            } else {
                ctx.cached_scope_raw = 0;
                ctx.cached_scope_depth = 0;
            }
        } else if ctx.cached_scope_raw != scope_raw(&rt.frames.get_unchecked(ctx.top).scope) {
            ctx.cached_scope_raw = 0;
            ctx.cached_scope_depth = 0;
        }
    }
}

#[cold]
#[inline(never)]
pub(super) unsafe fn refresh_scope_cache(ctx: &mut JitCtx, rt: &ScriptRuntime) {
    let frame = unsafe { rt.frames.get_unchecked(ctx.top) };
    let limit = (frame.code.max_scope_depth as usize).min(SCOPE_CACHE_DEPTH);
    if limit == 0 {
        ctx.cached_scope_raw = 0;
        ctx.cached_scope_depth = 0;
        return;
    }
    let heap = unsafe { &*ctx.heap };
    let head_raw = scope_raw(&frame.scope);
    let mut cur = frame.scope.as_ref();
    let mut depth = 0;
    while depth < limit {
        let Some(scope_ref) = cur else {
            break;
        };
        let Some(scope) = (unsafe { heap.scope_at_mut(scope_ref, 0) }) else {
            break;
        };
        unsafe { heap.mark_scope_cached(scope_ref) };
        if scope.layout.grows {
            unsafe {
                *ctx.scope_ptrs.get_unchecked_mut(depth) = std::ptr::null_mut();
                *ctx.scope_lens.get_unchecked_mut(depth) = 0;
            }
        } else {
            unsafe {
                *ctx.scope_ptrs.get_unchecked_mut(depth) = scope.slots.as_mut_ptr();
                *ctx.scope_lens.get_unchecked_mut(depth) = scope.slots.len();
            }
        }
        cur = scope.parent.as_ref();
        depth += 1;
    }
    // zero only remaining active slots directly (avoiding glibc memset call overhead)
    while depth < limit {
        unsafe {
            std::ptr::write(ctx.scope_ptrs.as_mut_ptr().add(depth), std::ptr::null_mut());
            std::ptr::write(ctx.scope_lens.as_mut_ptr().add(depth), 0);
        }
        depth += 1;
    }
    ctx.cached_scope_raw = head_raw;
    ctx.cached_scope_depth = if head_raw != 0 { limit as u8 } else { 0 };
}

#[inline(always)]
unsafe fn fill_scope_cache_fast(
    ctx: &mut JitCtx,
    rt: &ScriptRuntime,
    heap: &Heap,
    head: &Option<super::heap::ScopeRef>,
    max_scope_depth: u8,
) {
    unsafe {
        if let Some(s0) = head.as_ref() {
            let limit = (max_scope_depth as usize).min(SCOPE_CACHE_DEPTH);
            if limit == 1 {
                if let Some((p0, l0, _)) = heap.scope_slots_fast(s0) {
                    ctx.scope_ptrs[0] = p0;
                    ctx.scope_lens[0] = l0;
                    ctx.cached_scope_raw = s0.raw_bits();
                    ctx.cached_scope_depth = 1;
                    return;
                }
            } else {
                let mut cur = Some(s0.clone());
                let mut i = 0usize;
                while i < limit {
                    let Some(sr) = cur.as_ref() else {
                        break;
                    };
                    let Some((ptr, len, parent)) = heap.scope_slots_fast(sr) else {
                        refresh_scope_cache(ctx, rt);
                        return;
                    };
                    *ctx.scope_ptrs.get_unchecked_mut(i) = ptr;
                    *ctx.scope_lens.get_unchecked_mut(i) = len;
                    cur = parent;
                    i += 1;
                }
                while i < limit {
                    *ctx.scope_ptrs.get_unchecked_mut(i) = std::ptr::null_mut();
                    *ctx.scope_lens.get_unchecked_mut(i) = 0;
                    i += 1;
                }
                ctx.cached_scope_raw = s0.raw_bits();
                ctx.cached_scope_depth = limit as u8;
                return;
            }
        }
        refresh_scope_cache(ctx, rt);
    }
}

// transitions ctx to the current top frame and returns STATUS_DISPATCH_NEXT if compiled
#[inline(always)]
unsafe fn try_dispatch_top(run: *mut JitRun, rt: &mut ScriptRuntime) -> u32 {
    unsafe {
        let new_top = rt.frames.len() - 1;
        let frame = rt.frames.get_unchecked(new_top);
        let code_ref: &Code = &frame.code;
        let jit_opt = if let Some(cached) = code_ref.jit_code.get_cached() {
            cached
        } else {
            let hits = code_ref.jit_hits.get().wrapping_add(1);
            code_ref.jit_hits.set(hits);
            if hits >= JIT_THRESHOLD {
                let heap = &*(*run).ctx.heap;
                let compiled = compile(heap, code_ref);
                code_ref.jit_code.set(compiled);
                code_ref.jit_code.get()
            } else {
                None
            }
        };
        let Some(jit) = jit_opt else {
            return STATUS_FRAME_CHANGED;
        };
        let pc = frame.pc;
        let reg_base = frame.reg_base;
        let max_pushes = code_ref.max_pushes as usize;
        let Some(target) = jit.try_target(pc) else {
            return STATUS_FRAME_CHANGED;
        };
        let ctx = &mut (*run).ctx;
        ctx.top = new_top;
        ctx.reg_base = reg_base;
        ctx.max_pushes = max_pushes;
        ctx.next_target = target;
        sync_to_jit(run, rt, true);
        STATUS_DISPATCH_NEXT
    }
}

// leaf helpers never run js, reallocate vm_stack, or trigger gc
extern "sysv64-unwind" fn helper_clone_in_place(ptr: *mut Value) {
    unsafe {
        let copy = (*ptr).clone();
        std::ptr::write(ptr, copy);
    }
}

pub(super) extern "sysv64-unwind" fn helper_copy_slot(dst: *mut Value, src: *const Value) {
    unsafe {
        let copy = (*src).clone();
        drop_slot_fast(dst);
        std::ptr::write(dst, copy);
    }
}

extern "sysv64-unwind" fn helper_drop_in_place(ptr: *mut Value) {
    unsafe {
        drop_value_slow(std::ptr::read(ptr));
    }
}

extern "sysv64-unwind" fn helper_drop_range(mut cur: *mut Value, end: *mut Value) {
    unsafe {
        while cur < end {
            drop_slot_fast(cur);
            cur = cur.add(1);
        }
    }
}

extern "sysv64-unwind" fn helper_truthy_slow(ptr: *const Value) -> u32 {
    unsafe { u32::from(super::operations::is_truthy(&*ptr)) }
}

extern "sysv64-unwind" fn helper_read_binding(slot_ptr: *const Value, out: *mut Value) -> u32 {
    unsafe {
        match &*slot_ptr {
            Value::Binding(cell) | Value::ConstBinding(cell) => {
                let inner = cell.borrow();
                if matches!(*inner, Value::Uninitialized) {
                    return 0;
                }
                std::ptr::write(out, inner.clone());
                1
            }
            _ => 0,
        }
    }
}

#[inline(always)]
unsafe fn try_leaf_dom_getter(
    rt: &mut ScriptRuntime,
    heap: &Heap,
    recv: &Value,
    getter: &Value,
) -> Option<Value> {
    if !matches!(recv, Value::Element(_)) || rt.has_custom_elements() {
        return None;
    }
    let Value::Object(fn_handle) = getter else {
        return None;
    };
    let fn_obj = unsafe { heap.object_ref(fn_handle)? };
    let ObjectClass::Native(native) = &fn_obj.class else {
        return None;
    };
    let super::realm::Native::Dom(member) = &**native else {
        return None;
    };
    if member.access != super::interfaces::Access::Get || !member.is_leaf_hot() {
        return None;
    }
    rt.call_dom_hot(*member, recv, &[]).ok().flatten()
}

#[inline(always)]
unsafe fn ic_get_leaf_value(
    rt: &mut ScriptRuntime,
    heap: &Heap,
    ic: &PropIc,
    recv: &Value,
    key_ptr: *const JsStr,
) -> Option<Value> {
    match rt.jit_ic_get_hit(heap, recv, ic) {
        Some(IcGetHit::Value(val)) => return Some(val),
        Some(IcGetHit::Missing) => return Some(Value::Undefined),
        Some(IcGetHit::Getter(getter)) => {
            if let Some(val) = unsafe { try_leaf_dom_getter(rt, heap, recv, &getter) } {
                getter.fast_drop();
                return Some(val);
            }
            getter.fast_drop();
            return None;
        }
        None => {}
    }
    let key: &str = unsafe { &*key_ptr };
    let handle = match recv {
        Value::Object(h) => h,
        Value::Element(e) => &e.object,
        _ => return None,
    };
    let obj = unsafe { heap.object_ref(handle)? };
    match obj.own_data_or_getter_or_missing(heap, key)? {
        IcGetHit::Value(val) => {
            if !ic.is_megamorphic() {
                obj.record_get_ic_fast(heap, key, ic);
            }
            Some(val)
        }
        IcGetHit::Missing => {
            if !ic.is_megamorphic() {
                obj.record_get_ic_fast(heap, key, ic);
            }
            Some(Value::Undefined)
        }
        IcGetHit::Getter(getter) => {
            let result = unsafe { try_leaf_dom_getter(rt, heap, recv, &getter) };
            getter.fast_drop();
            if result.is_some() && !ic.is_megamorphic() {
                obj.record_get_ic_fast(heap, key, ic);
            }
            result
        }
    }
}

extern "sysv64-unwind" fn helper_ic_get_leaf_replace(
    rt: *mut ScriptRuntime,
    heap: *const Heap,
    ic: *const PropIc,
    slot: *mut Value,
    key_ptr: *const JsStr,
) -> u32 {
    unsafe {
        let Some(val) = ic_get_leaf_value(&mut *rt, &*heap, &*ic, &*slot, key_ptr) else {
            return 0;
        };
        let old = std::mem::replace(&mut *slot, val);
        old.fast_drop();
        1
    }
}

extern "sysv64-unwind" fn helper_ic_get_leaf_push(
    rt: *mut ScriptRuntime,
    heap: *const Heap,
    ic: *const PropIc,
    recv: *const Value,
    out: *mut Value,
    key_ptr: *const JsStr,
) -> u32 {
    unsafe {
        let Some(val) = ic_get_leaf_value(&mut *rt, &*heap, &*ic, &*recv, key_ptr) else {
            return 0;
        };
        std::ptr::write(out, val);
        1
    }
}

extern "sysv64-unwind" fn helper_ic_get_leaf_method(
    rt: *mut ScriptRuntime,
    heap: *const Heap,
    ic: *const PropIc,
    recv: *const Value,
    out: *mut Value,
    key_ptr: *const JsStr,
) -> u32 {
    unsafe {
        let Some(val) = ic_get_leaf_value(&mut *rt, &*heap, &*ic, &*recv, key_ptr) else {
            return 0;
        };
        std::ptr::write(out, (*recv).clone());
        std::ptr::write(out.add(1), val);
        1
    }
}

extern "sysv64-unwind" fn helper_ic_set_leaf(
    heap: *const Heap,
    ic: *const PropIc,
    obj_ptr: *mut Value,
    val_ptr: *mut Value,
    pop: u32,
) -> u32 {
    unsafe {
        let Value::Object(handle) = &*obj_ptr else {
            return 0;
        };
        let heap = &*heap;
        let Some(target) = heap.object_mut(handle) else {
            return 0;
        };
        if pop != 0 {
            let val = std::ptr::read(val_ptr);
            match target.ic_set_fast(handle, heap, &*ic, val) {
                Ok(()) => 1,
                Err(val) => {
                    std::ptr::write(val_ptr, val);
                    0
                }
            }
        } else {
            let val = (*val_ptr).clone();
            if target.ic_set_fast(handle, heap, &*ic, val).is_ok() {
                // obj_ptr holds Copy Value::Object; replace with value from val_ptr
                std::ptr::write(obj_ptr, std::ptr::read(val_ptr));
                1
            } else {
                0
            }
        }
    }
}

extern "sysv64-unwind" fn helper_array_len_leaf(
    heap: *const Heap,
    recv: *const Value,
    out: *mut Value,
) -> u32 {
    unsafe {
        let Value::Array(array) = &*recv else {
            return 0;
        };
        let Some(data) = (*heap).array_ref(array) else {
            return 0;
        };
        // Value::Array is Copy so overwriting recv in place needs no drop
        std::ptr::write(out, Value::Number(data.logical_len() as f64));
        1
    }
}

extern "sysv64-unwind" fn helper_str_len_leaf(
    recv: *const Value,
    out: *mut Value,
    replace: u32,
) -> u32 {
    unsafe {
        let Value::String(text) = &*recv else {
            return 0;
        };
        let len = text.utf16_len();
        if replace != 0 {
            let old = std::mem::replace(&mut *out, Value::Number(len as f64));
            old.fast_drop();
        } else {
            std::ptr::write(out, Value::Number(len as f64));
        }
        1
    }
}

extern "sysv64-unwind" fn helper_split_regex_pop_leaf(
    rt: *const ScriptRuntime,
    heap: *const Heap,
    code: *const Code,
    slot: *mut Value,
    pat_flags: u64,
    cache: u32,
) -> u32 {
    unsafe {
        let pattern = pat_flags as u32;
        let flags = (pat_flags >> 32) as u32;
        u32::from((*rt).try_split_regex_pop(
            &*heap,
            &*code,
            pattern,
            flags,
            cache as u16,
            &mut *slot,
        ))
    }
}

#[inline(always)]
fn write_usize_decimal(mut n: usize, buf: &mut [u8; 24]) -> &str {
    if n == 0 {
        return "0";
    }
    let mut pos = buf.len();
    while n > 0 {
        pos -= 1;
        buf[pos] = b'0' + (n % 10) as u8;
        n /= 10;
    }
    // safety: buf[pos..] contains only ASCII digits
    unsafe { std::str::from_utf8_unchecked(&buf[pos..]) }
}

enum IndexLeafOutcome {
    Value(Value),
    Getter(Value),
    Miss,
}

#[cold]
#[inline(never)]
unsafe fn jit_get_index_fast_ext(
    rt: *mut ScriptRuntime,
    heap: &Heap,
    recv: &Value,
    key_val: &Value,
) -> IndexLeafOutcome {
    unsafe {
        let rt_ref = &mut *rt;
        match (recv, key_val) {
            (Value::Array(array), Value::Number(number)) => {
                let num = *number;
                if num >= 0.0 && num.fract() == 0.0 {
                    let idx = num as usize;
                    if (idx as f64) == num
                        && idx < u32::MAX as usize
                        && let Some(data) = heap.array_ref(array)
                    {
                        if let Some(val) = data.values.get(idx)
                            && !matches!(val, Value::Uninitialized)
                        {
                            return IndexLeafOutcome::Value(val.clone());
                        }
                        if data.is_plain_in(rt_ref.active_realm) && rt_ref.array_protos_clean(heap)
                        {
                            return IndexLeafOutcome::Value(Value::Undefined);
                        }
                    }
                }
                IndexLeafOutcome::Miss
            }
            (Value::Object(obj), Value::Number(number)) => {
                let num = *number;
                if num >= 0.0 && num.fract() == 0.0 {
                    let idx = num as usize;
                    if (idx as f64) == num && idx < u32::MAX as usize {
                        let mut buf = [0u8; 24];
                        let key = write_usize_decimal(idx, &mut buf);
                        let Some(data) = heap.object_ref(obj) else {
                            return IndexLeafOutcome::Miss;
                        };
                        return match data.own_data_or_getter_or_missing(heap, key) {
                            Some(IcGetHit::Value(v)) => IndexLeafOutcome::Value(v),
                            Some(IcGetHit::Missing) => IndexLeafOutcome::Value(Value::Undefined),
                            Some(IcGetHit::Getter(g)) => IndexLeafOutcome::Getter(g),
                            None => IndexLeafOutcome::Miss,
                        };
                    }
                }
                IndexLeafOutcome::Miss
            }
            (Value::Object(_) | Value::Element(_), Value::String(key) | Value::Symbol(key)) => {
                let handle = match recv {
                    Value::Object(h) => h,
                    Value::Element(e) => &e.object,
                    _ => unreachable!(),
                };
                let Some(data) = heap.object_ref(handle) else {
                    return IndexLeafOutcome::Miss;
                };
                match data.own_data_or_getter_or_missing(heap, key) {
                    Some(IcGetHit::Value(v)) => IndexLeafOutcome::Value(v),
                    Some(IcGetHit::Missing) => IndexLeafOutcome::Value(Value::Undefined),
                    Some(IcGetHit::Getter(getter)) => {
                        if let Some(out) = try_leaf_dom_getter(rt_ref, heap, recv, &getter) {
                            getter.fast_drop();
                            IndexLeafOutcome::Value(out)
                        } else {
                            IndexLeafOutcome::Getter(getter)
                        }
                    }
                    None => IndexLeafOutcome::Miss,
                }
            }
            _ => match ScriptRuntime::jit_try_fast_get_index(heap, recv, key_val) {
                Some(v) => IndexLeafOutcome::Value(v),
                None => IndexLeafOutcome::Miss,
            },
        }
    }
}

#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
unsafe fn try_push_index_getter_fast(
    run: *mut JitRun,
    heap: &Heap,
    getter_val: Value,
    recv_ptr: *const Value,
    callee_at: usize,
    drop_slot: *mut Value,
    next_pc: usize,
    return_target: *const u8,
) -> u32 {
    unsafe {
        let ctx = &mut (*run).ctx;
        if ctx.steps + 1 >= ctx.safepoint_at {
            getter_val.fast_drop();
            return 0;
        }
        let rt = &*ctx.rt;
        if ctx.fast_depth >= ctx.fast_limit
            || rt.frames.len() + (ctx.fast_depth as usize) >= MAX_FRAMES
        {
            getter_val.fast_drop();
            return 0;
        }
        let Value::Object(fn_h) = &getter_val else {
            getter_val.fast_drop();
            return 0;
        };
        let Some(fn_obj) = callee_ref(rt, heap, fn_h) else {
            getter_val.fast_drop();
            return 0;
        };
        let (closure, bound_args, bound_this): (&Rc<Closure>, Option<&[Value]>, Option<&Value>) =
            match &fn_obj.class {
                ObjectClass::Function(closure) => (closure, None, None),
                ObjectClass::Bound(bound) if bound.arguments.len() <= 8 => {
                    let Value::Object(target_h) = &bound.target else {
                        getter_val.fast_drop();
                        return 0;
                    };
                    let Some(target_obj) = callee_ref(rt, heap, target_h) else {
                        getter_val.fast_drop();
                        return 0;
                    };
                    let ObjectClass::Function(closure) = &target_obj.class else {
                        getter_val.fast_drop();
                        return 0;
                    };
                    (closure, Some(bound.arguments.as_slice()), Some(&bound.this))
                }
                _ => {
                    getter_val.fast_drop();
                    return 0;
                }
            };
        let fast_call = closure.code.fast_call;
        if fast_call == 0 {
            getter_val.fast_drop();
            return 0;
        }
        let jit = if let Some(cached) = closure.code.jit_code.get_cached() {
            cached
        } else {
            let hits = closure.code.jit_hits.get().wrapping_add(1);
            closure.code.jit_hits.set(hits);
            if hits >= JIT_THRESHOLD {
                let compiled = compile(heap, &closure.code);
                closure.code.jit_code.set(compiled);
                closure.code.jit_code.get()
            } else {
                None
            }
        };
        let Some(jit) = jit else {
            getter_val.fast_drop();
            return 0;
        };
        let entry_target = jit.target(closure.code.entry);
        let bound_len = bound_args.map_or(0, |a| a.len());
        let stack_ptr = ctx.stack_ptr;
        let arg_start = callee_at + 1;
        let cap_slots =
            (ctx.stack_end as usize - stack_ptr as usize) / std::mem::size_of::<Value>();
        let max_pushes = closure.code.max_pushes as usize;
        let resolve_this = || {
            if closure.code.uses_lexical_this {
                closure.lexical_this().unwrap_or(Value::Undefined)
            } else if let Some(bt) = bound_this {
                if closure.code.strict_or_arrow || !matches!(bt, Value::Undefined | Value::Null) {
                    bt.clone()
                } else {
                    (*ctx.rt).global_this_value()
                }
            } else {
                (*recv_ptr).clone()
            }
        };
        if fast_call == 1 {
            let reg_count = closure.code.registers as usize;
            if arg_start + reg_count.max(bound_len) + max_pushes <= cap_slots
                && let Some(scope_switch) = resolve_fast_scope(ctx, heap, closure)
            {
                let this_val = resolve_this();
                if !drop_slot.is_null() {
                    drop_slot_fast(drop_slot);
                    drop_slot_fast(stack_ptr.add(callee_at));
                }
                if let Some(args) = bound_args {
                    for (i, arg) in args.iter().enumerate() {
                        std::ptr::write(stack_ptr.add(arg_start + i), arg.clone());
                    }
                }
                std::ptr::write(stack_ptr.add(callee_at), getter_val);
                ctx.steps += 1;
                return push_fast_frame_rust(
                    run,
                    arg_start,
                    callee_at,
                    bound_len,
                    closure.code.param_slots.len(),
                    reg_count,
                    max_pushes,
                    entry_target,
                    this_val,
                    next_pc,
                    return_target,
                    scope_switch,
                    false,
                );
            }
        } else if fast_call == 2
            && !closure.code.layout.grows
            && arg_start + bound_len + max_pushes <= cap_slots
            && let Some(parent_hint) =
                resolve_parent_scope_hint(ctx, heap, closure, closure.code.max_scope_depth)
        {
            let this_val = resolve_this();
            if !drop_slot.is_null() {
                drop_slot_fast(drop_slot);
                drop_slot_fast(stack_ptr.add(callee_at));
            }
            if let Some(args) = bound_args {
                for (i, arg) in args.iter().enumerate() {
                    std::ptr::write(stack_ptr.add(arg_start + i), arg.clone());
                }
            }
            std::ptr::write(stack_ptr.add(callee_at), getter_val);
            ctx.steps += 1;
            return push_scoped_fast_frame_rust(
                run,
                heap,
                closure,
                arg_start,
                callee_at,
                bound_len,
                max_pushes,
                entry_target,
                this_val,
                next_pc,
                return_target,
                parent_hint,
            );
        }
        getter_val.fast_drop();
        0
    }
}

extern "sysv64-unwind" fn helper_get_index_push(
    run: *mut JitRun,
    arr_ptr: *const Value,
    idx_ptr: *const Value,
    out_ptr: *mut Value,
    next_pc: usize,
    return_target: *const u8,
) -> u32 {
    unsafe {
        let ctx = &(*run).ctx;
        let heap = &*ctx.heap;
        if let (Value::Array(array), Value::Number(number)) = (&*arr_ptr, &*idx_ptr) {
            let num = *number;
            if num >= 0.0 && num.fract() == 0.0 {
                let idx = num as usize;
                if let Some(data) = heap.array_ref(array) {
                    if let Some(val) = data.values.get(idx)
                        && !matches!(val, Value::Uninitialized)
                    {
                        std::ptr::write(out_ptr, val.clone());
                        return 1;
                    }
                    if (idx as f64) == num
                        && idx < u32::MAX as usize
                        && data.is_plain_in((*ctx.rt).active_realm)
                        && (*ctx.rt).array_protos_clean(heap)
                    {
                        std::ptr::write(out_ptr, Value::Undefined);
                        return 1;
                    }
                }
            }
            return 0;
        }
        match jit_get_index_fast_ext(ctx.rt, heap, &*arr_ptr, &*idx_ptr) {
            IndexLeafOutcome::Value(val) => {
                std::ptr::write(out_ptr, val);
                1
            }
            IndexLeafOutcome::Getter(getter) => {
                let callee_at =
                    (out_ptr as usize - ctx.stack_ptr as usize) / std::mem::size_of::<Value>();
                try_push_index_getter_fast(
                    run,
                    heap,
                    getter,
                    arr_ptr,
                    callee_at,
                    std::ptr::null_mut(),
                    next_pc,
                    return_target,
                )
            }
            IndexLeafOutcome::Miss => 0,
        }
    }
}

#[inline(always)]
fn fast_trunc(n: f64) -> f64 {
    if n > -4_503_599_254_740_992.0 && n < 4_503_599_254_740_992.0 {
        (n as i64) as f64
    } else if n.is_nan() {
        0.0
    } else {
        n
    }
}

#[inline(always)]
unsafe fn drop_slot_fast(slot: *mut Value) {
    unsafe {
        if !(*slot).is_copy() {
            std::ptr::read(slot).fast_drop();
        }
    }
}

extern "sysv64-unwind" fn helper_get_index_replace(
    run: *mut JitRun,
    arr_ptr: *mut Value,
    idx_ptr: *mut Value,
    next_pc: usize,
    return_target: *const u8,
) -> u32 {
    unsafe {
        let ctx = &(*run).ctx;
        let heap = &*ctx.heap;
        if let (Value::Array(array), Value::Number(number)) = (&*arr_ptr, &*idx_ptr) {
            let num = *number;
            let idx = num as usize;
            if (idx as f64) == num
                && let Some(data) = heap.array_ref(array)
            {
                if let Some(val) = data.values.get(idx)
                    && !matches!(val, Value::Uninitialized)
                {
                    // array and index values are both Copy so overwriting *arr_ptr skips drop
                    std::ptr::write(arr_ptr, val.clone());
                    return 1;
                }
                if idx < u32::MAX as usize
                    && data.is_plain_in((*ctx.rt).active_realm)
                    && (*ctx.rt).array_protos_clean(heap)
                {
                    std::ptr::write(arr_ptr, Value::Undefined);
                    return 1;
                }
            }
            return 0;
        }
        match jit_get_index_fast_ext(ctx.rt, heap, &*arr_ptr, &*idx_ptr) {
            IndexLeafOutcome::Value(val) => {
                std::ptr::read(idx_ptr).fast_drop();
                let old = std::mem::replace(&mut *arr_ptr, val);
                old.fast_drop();
                1
            }
            IndexLeafOutcome::Getter(getter) => {
                let callee_at =
                    (arr_ptr as usize - ctx.stack_ptr as usize) / std::mem::size_of::<Value>();
                try_push_index_getter_fast(
                    run,
                    heap,
                    getter,
                    arr_ptr,
                    callee_at,
                    idx_ptr,
                    next_pc,
                    return_target,
                )
            }
            IndexLeafOutcome::Miss => 0,
        }
    }
}

extern "sysv64-unwind" fn helper_dirty_object(heap: *const Heap, entry: *const ()) {
    unsafe { (*heap).mark_object_dirty(entry) };
}

extern "sysv64-unwind" fn helper_dirty_array(heap: *const Heap, entry: *const ()) {
    unsafe { (*heap).mark_array_dirty(entry) };
}

extern "sysv64-unwind" fn helper_set_index_leaf(
    rt: *const ScriptRuntime,
    heap: *const Heap,
    obj_ptr: *mut Value,
    key_ptr: *mut Value,
    val_ptr: *mut Value,
    pop_all: u32,
) -> u32 {
    unsafe {
        if let (Value::Array(array), Value::Number(number)) = (&*obj_ptr, &*key_ptr) {
            let num = *number;
            if num >= 0.0 && num.fract() == 0.0 {
                let idx = num as usize;
                if (idx as f64) == num
                    && let Some(data) = (*heap).array_mut(array)
                    && data.extra.is_none()
                    && idx < data.values.len()
                    && (!matches!(data.values[idx], Value::Uninitialized)
                        || (data.realm == (*rt).active_realm && (*rt).array_protos_clean(&*heap)))
                {
                    let val = if pop_all != 0 {
                        std::ptr::read(val_ptr)
                    } else {
                        let v = (*val_ptr).clone();
                        std::ptr::write(obj_ptr, std::ptr::read(val_ptr));
                        v
                    };
                    let old = std::mem::replace(&mut data.values[idx], val);
                    old.fast_drop();
                    return 1;
                }
            }
        }
        if pop_all != 0 {
            let val = std::ptr::read(val_ptr);
            match (*rt).jit_try_fast_set_index(&*heap, &*obj_ptr, &*key_ptr, val) {
                Ok(()) => {
                    std::ptr::read(key_ptr).fast_drop();
                    std::ptr::read(obj_ptr).fast_drop();
                    1
                }
                Err(val) => {
                    std::ptr::write(val_ptr, val);
                    0
                }
            }
        } else {
            let val = (*val_ptr).clone();
            if (*rt)
                .jit_try_fast_set_index(&*heap, &*obj_ptr, &*key_ptr, val)
                .is_ok()
            {
                std::ptr::read(key_ptr).fast_drop();
                let old = std::mem::replace(&mut *obj_ptr, std::ptr::read(val_ptr));
                old.fast_drop();
                1
            } else {
                0
            }
        }
    }
}

extern "sysv64-unwind" fn helper_new_object(
    rt: *const ScriptRuntime,
    heap: *const Heap,
    out: *mut Value,
) {
    unsafe {
        let obj = (*rt).jit_new_object(&*heap);
        std::ptr::write(out, obj);
    }
}

extern "sysv64-unwind" fn helper_make_object4(
    rt: *const ScriptRuntime,
    heap: *const Heap,
    shape_ptr: *const super::object::Shape,
    src_ptr: *mut Value,
) {
    unsafe {
        let obj = (*rt).jit_make_object4(&*heap, shape_ptr, src_ptr);
        std::ptr::write(src_ptr, obj);
    }
}

extern "sysv64-unwind" fn helper_make_object_pre(
    rt: *const ScriptRuntime,
    heap: *const Heap,
    shape_ptr: *const super::object::Shape,
    src_ptr: *mut Value,
) {
    unsafe {
        let obj = (*rt).jit_make_object_pre(&*heap, shape_ptr, src_ptr);
        std::ptr::write(src_ptr, obj);
    }
}

extern "sysv64-unwind" fn helper_construct_return(
    ret: *mut Value,
    ff: *mut FastFrame,
) -> *mut FastFrame {
    unsafe {
        let ret_val = &*ret;
        if super::operations::is_primitive(ret_val) {
            let old_ret = std::ptr::read(ret);
            old_ret.fast_drop();
            let this_val = std::ptr::read(&(*ff).callee_this);
            std::ptr::write(&mut (*ff).callee_this, Value::Undefined);
            std::ptr::write(ret, this_val);
        } else {
            let old_this = std::ptr::read(&(*ff).callee_this);
            std::ptr::write(&mut (*ff).callee_this, Value::Undefined);
            old_this.fast_drop();
        }
        ff
    }
}

extern "sysv64-unwind" fn helper_drop_this(ff: *mut FastFrame) -> *mut FastFrame {
    unsafe {
        let old_this = std::ptr::read(&(*ff).callee_this);
        std::ptr::write(&mut (*ff).callee_this, Value::Undefined);
        old_this.fast_drop();
        ff
    }
}

extern "sysv64-unwind" fn helper_new_object_with_proto(
    heap: *const Heap,
    proto_ptr: *const Value,
    out: *mut Value,
) {
    unsafe {
        if let Value::Object(proto) = &*proto_ptr {
            let instance = (*heap).alloc_object_fast(JsObject::with_prototype(
                Some(proto.clone()),
                ObjectClass::Ordinary,
            ));
            std::ptr::write(out, Value::Object(instance));
        }
    }
}

extern "sysv64-unwind" fn helper_new_array(heap: *const Heap, out: *mut Value) {
    unsafe {
        let array = (*heap).alloc_array_fast(ArrayData::default());
        std::ptr::write(out, Value::Array(array));
    }
}

extern "sysv64-unwind" fn helper_make_array(
    heap: *const Heap,
    src_ptr: *const Value,
    count: u32,
    out: *mut Value,
) {
    unsafe {
        let count = count as usize;
        let heap = &*heap;
        let data = if count <= 4 {
            ArrayData::from(ArrayVec::from_raw_up_to4(heap, src_ptr, count))
        } else {
            let mut values = Vec::with_capacity(count);
            std::ptr::copy_nonoverlapping(src_ptr, values.as_mut_ptr(), count);
            values.set_len(count);
            ArrayData::from(values)
        };
        let array = heap.alloc_array_fast(data);
        std::ptr::write(out, Value::Array(array));
    }
}

extern "sysv64-unwind" fn helper_array_push(
    heap: *const Heap,
    arr_ptr: *const Value,
    val_ptr: *const Value,
) {
    unsafe {
        let val = std::ptr::read(val_ptr);
        if let Value::Array(array) = &*arr_ptr {
            if let Some(data) = (*heap).array_mut(array) {
                data.values.push(val);
            } else {
                array.borrow_mut().push(val);
            }
        } else {
            val.fast_drop();
        }
    }
}

extern "sysv64-unwind" fn helper_define_field(
    heap: *const Heap,
    code: *const Code,
    name: u32,
    obj_ptr: *const Value,
    val_ptr: *const Value,
) {
    unsafe {
        let val = std::ptr::read(val_ptr);
        if let Value::Object(object) = &*obj_ptr {
            let key: &str = (&*code).names.get_unchecked(name as usize);
            if let Some(target) = (*heap).object_mut(object) {
                target.define_key(key, super::object::Property::data(val));
            } else {
                object
                    .borrow_mut()
                    .define_key(key, super::object::Property::data(val));
            }
        } else {
            val.fast_drop();
        }
    }
}

extern "sysv64-unwind" fn helper_define_accessor_leaf(
    heap: *const Heap,
    code: *const Code,
    name: u32,
    getter: u32,
    obj_ptr: *const Value,
    fn_ptr: *const Value,
) -> u32 {
    unsafe {
        let (Value::Object(object), Value::Object(fn_h)) = (&*obj_ptr, &*fn_ptr) else {
            return 0;
        };
        let key: &str = (&*code).names.get_unchecked(name as usize);
        if super::object::is_symbol_key(key) || key.starts_with(super::object::PRIVATE_PREFIX) {
            return 0;
        }
        let heap = &*heap;
        if let Some(fn_obj) = heap.object_ref(fn_h)
            && let ObjectClass::Function(closure) = &fn_obj.class
            && closure.code.uses_home
        {
            closure.set_home_object(object.clone());
        }
        let Some(target) = heap.object_mut(object) else {
            return 0;
        };
        let func = Value::Object(fn_h.clone());
        let ok = if getter != 0 {
            target.merge_accessor_fast(key, Some(func), None, true)
        } else {
            target.merge_accessor_fast(key, None, Some(func), true)
        };
        u32::from(ok.is_ok())
    }
}

extern "sysv64-unwind" fn helper_define_literal_method_leaf(
    heap: *const Heap,
    code: *const Code,
    name: u32,
    obj_ptr: *const Value,
    fn_ptr: *const Value,
) -> u32 {
    unsafe {
        let (Value::Object(object), Value::Object(fn_h)) = (&*obj_ptr, &*fn_ptr) else {
            return 0;
        };
        let key: &str = (&*code).names.get_unchecked(name as usize);
        if super::object::is_symbol_key(key) || key.starts_with(super::object::PRIVATE_PREFIX) {
            return 0;
        }
        let heap = &*heap;
        if let Some(fn_obj) = heap.object_ref(fn_h)
            && let ObjectClass::Function(closure) = &fn_obj.class
            && closure.code.uses_home
        {
            closure.set_home_object(object.clone());
        }
        let Some(target) = heap.object_mut(object) else {
            return 0;
        };
        target.define_key(
            key,
            super::object::Property::data(Value::Object(fn_h.clone())),
        );
        1
    }
}

extern "sysv64-unwind" fn helper_array_spread_leaf(
    rt: *const ScriptRuntime,
    heap: *const Heap,
    dst_ptr: *const Value,
    src_ptr: *const Value,
) -> u32 {
    unsafe {
        let (Value::Array(dst_h), Value::Array(src_h)) = (&*dst_ptr, &*src_ptr) else {
            return 0;
        };
        if super::heap::ArrayHandle::ptr_eq(dst_h, src_h) {
            return 0;
        }
        let rt = &*rt;
        let heap = &*heap;
        if !rt.array_protos_clean(heap) {
            return 0;
        }
        let iter_ok = heap
            .object_ref(&rt.intrinsics.array_prototype)
            .is_some_and(|p| p.array_iterator_intact(&rt.intrinsics.array_values));
        if !iter_ok {
            return 0;
        }
        let next_ok = heap
            .object_ref(&rt.intrinsics.array_iterator_prototype)
            .is_some_and(|proto| {
                proto.shape_keys().first().is_some_and(|k| &**k == "next")
                    && matches!(
                        proto.properties.first(),
                        Some(super::object::Slot::Data(Value::Object(next_obj)))
                            if heap.object_ref(next_obj).is_some_and(|o| matches!(
                                &o.class,
                                ObjectClass::Native(n) if matches!(**n, Native::ArrayIteratorNext)
                            ))
                    )
            });
        if !next_ok {
            return 0;
        }
        let Some(src) = heap.array_ref(src_h) else {
            return 0;
        };
        if !src.is_plain_in(rt.active_realm) {
            return 0;
        }
        let src_len = src.values.len();
        let Some(dst) = heap.array_mut(dst_h) else {
            return 0;
        };
        if dst.values.len().saturating_add(src_len) > MAX_RUNTIME_ARRAY_LENGTH {
            return 0;
        }
        dst.values.reserve(src_len);
        for v in &src.values {
            dst.values.push(v.clone().filled());
        }
        1
    }
}

#[inline(always)]
unsafe fn fast_frame_closure<'a>(heap: &'a Heap, ff: &FastFrame) -> Option<&'a Rc<Closure>> {
    unsafe {
        let callee_val = &*ff.callee_regs.sub(1);
        match callee_val {
            Value::Object(obj) => {
                let borrowed = heap.object_ref(obj)?;
                match &borrowed.class {
                    ObjectClass::Function(closure) => Some(closure),
                    ObjectClass::Bound(bound) => match &bound.target {
                        Value::Object(target_h) => match &heap.object_ref(target_h)?.class {
                            ObjectClass::Function(closure) => Some(closure),
                            _ => None,
                        },
                        _ => None,
                    },
                    _ => None,
                }
            }
            _ => None,
        }
    }
}

extern "sysv64-unwind" fn helper_free_fast_scope(heap: *const Heap, scope_raw: u64) {
    unsafe {
        (*heap).free_scope_fast(super::heap::ScopeRef::from_raw(scope_raw));
    }
}

unsafe fn fill_deep_scope_cache(ctx: &mut JitCtx, raw: u64, depth: u8) {
    unsafe {
        if raw == 0 || depth == 0 {
            ctx.cached_scope_raw = 0;
            ctx.cached_scope_depth = 0;
            return;
        }
        let heap = &*ctx.heap;
        let limit = (depth as usize).min(SCOPE_CACHE_DEPTH);
        let mut cur = Some(super::heap::ScopeRef::from_raw(raw));
        let mut i = 0usize;
        while i < limit {
            let Some(sr) = cur.as_ref() else {
                break;
            };
            let Some((ptr, len, parent)) = heap.scope_slots_fast(sr) else {
                for j in 0..limit {
                    *ctx.scope_ptrs.get_unchecked_mut(j) = std::ptr::null_mut();
                    *ctx.scope_lens.get_unchecked_mut(j) = 0;
                }
                ctx.cached_scope_raw = 0;
                ctx.cached_scope_depth = 0;
                return;
            };
            *ctx.scope_ptrs.get_unchecked_mut(i) = ptr;
            *ctx.scope_lens.get_unchecked_mut(i) = len;
            cur = parent;
            i += 1;
        }
        while i < limit {
            *ctx.scope_ptrs.get_unchecked_mut(i) = std::ptr::null_mut();
            *ctx.scope_lens.get_unchecked_mut(i) = 0;
            i += 1;
        }
        ctx.cached_scope_raw = raw;
        ctx.cached_scope_depth = limit as u8;
    }
}

extern "sysv64-unwind" fn helper_pop_deep_scope(run: *mut JitRun) {
    unsafe {
        if let Some(save) = (*run).deep_scope_saves.pop() {
            let ctx = &mut (*run).ctx;
            ctx.scope_ptrs = save.ptrs;
            ctx.scope_lens = save.lens;
            ctx.cached_scope_raw = save.raw;
            ctx.cached_scope_depth = save.depth;
        }
    }
}

extern "sysv64-unwind" fn helper_closure(run: *mut JitRun, child_idx: u32, out: *mut Value) {
    unsafe {
        let ctx = &(*run).ctx;
        if ctx.fast_depth > 0 {
            let heap = &*ctx.heap;
            let ff = &mut *ctx.fast_frames.add(ctx.fast_depth as usize - 1);
            if let Some(closure) = fast_frame_closure(heap, ff) {
                let child = closure
                    .code
                    .children
                    .get_unchecked(child_idx as usize)
                    .clone();
                let scope = if child.captures_nothing {
                    None
                } else if ff.owned_scope_raw != 0 {
                    ff.flags |= FF_FLAG_SCOPE_ESCAPED;
                    Some(super::heap::ScopeRef::from_raw(ff.owned_scope_raw))
                } else {
                    closure.scope.clone()
                };
                let home = if child.kind == super::ast::FunctionKind::Arrow && child.uses_home {
                    closure.home()
                } else {
                    None
                };
                let lexical_this = child.uses_lexical_this.then(|| ff.callee_this.clone());
                let val = (*ctx.rt).jit_make_closure_from(heap, child, scope, home, lexical_this);
                std::ptr::write(out, val);
                return;
            }
        }
        ensure_materialized(run);
        let ctx = &(*run).ctx;
        let val = (*ctx.rt).jit_make_closure(&*ctx.heap, ctx.top, child_idx);
        std::ptr::write(out, val);
    }
}

extern "sysv64-unwind" fn helper_get_global_leaf(
    rt: *const ScriptRuntime,
    code: *const Code,
    name: u32,
    out: *mut Value,
    global_ic: *mut GlobalIc,
) -> u32 {
    unsafe {
        let rt = &*rt;
        let key: &str = (&*code).names.get_unchecked(name as usize);
        let Some((val, cacheable)) = rt.jit_get_global_fast(key) else {
            return 0;
        };
        if cacheable && !global_ic.is_null() {
            if val.is_copy() {
                let ic = &mut *global_ic;
                ic.value_bits = copy_value_bits(&val);
                ic.version = rt.global.version();
            } else if matches!(val, Value::Document | Value::Window) {
                let ic = &mut *global_ic;
                ic.value_bits = [u64::from(val.tag()), 0];
                ic.version = rt.global.version();
            }
        }
        std::ptr::write(out, val);
        1
    }
}

extern "sysv64-unwind" fn helper_set_global_or_step(
    run: *mut JitRun,
    code: *const Code,
    name: u32,
    op_pc: usize,
) -> u32 {
    unsafe {
        let ctx = &(*run).ctx;
        let val_ptr = ctx.sp.sub(1);
        if helper_set_global_leaf(ctx.rt, code, name, val_ptr) != 0 {
            return 0;
        }
        helper_step_op(run, op_pc, 0)
    }
}

extern "sysv64-unwind" fn helper_init_global_or_step(
    run: *mut JitRun,
    code: *const Code,
    name: u32,
    op_pc: usize,
) -> u32 {
    unsafe {
        let ctx = &(*run).ctx;
        let val_ptr = ctx.sp.sub(1);
        if helper_init_global_leaf(ctx.rt, ctx, code, name, val_ptr) != 0 {
            return 0;
        }
        helper_step_op(run, op_pc, 0)
    }
}

unsafe fn helper_set_global_leaf(
    rt: *const ScriptRuntime,
    code: *const Code,
    name: u32,
    val_ptr: *const Value,
) -> u32 {
    unsafe {
        let rt = &*rt;
        let key: &str = (&*code).names.get_unchecked(name as usize);
        if rt.active_realm != 0
            || key == "location"
            || if rt.worker_sender.is_some() {
                super::workers::is_worker_handler(key)
            } else {
                super::interfaces::is_window_handler(key)
            }
        {
            return 0;
        }
        let global = rt.global.borrow();
        if !global.lexicals.is_empty() && global.lexicals.contains(key) {
            let lex_key = super::operations::global_lexical_key(key);
            return match global.values.get(&lex_key) {
                Some(Value::Uninitialized) | None | Some(Value::ConstBinding(_)) => 0,
                Some(Value::Binding(cell)) => {
                    let cell = cell.clone();
                    drop(global);
                    *cell.borrow_mut() = (*val_ptr).clone();
                    1
                }
                Some(_) => {
                    drop(global);
                    let mut global = rt.global.borrow_mut();
                    if let Some(slot) = global.values.get_mut(&lex_key) {
                        *slot = (*val_ptr).clone();
                        1
                    } else {
                        0
                    }
                }
            };
        }
        if let Some(prop) = global.accessors.get(key) {
            if matches!(prop.slot, Slot::Data(_)) && prop.writable {
                drop(global);
                let mut global = rt.global.borrow_mut();
                if let Some(prop) = global.accessors.get_mut(key) {
                    prop.slot = Slot::Data((*val_ptr).clone());
                    return 1;
                }
            }
            return 0;
        }
        match global.values.get(key) {
            Some(Value::Uninitialized) | None | Some(Value::ConstBinding(_)) => 0,
            Some(Value::Binding(cell)) => {
                let cell = cell.clone();
                drop(global);
                *cell.borrow_mut() = (*val_ptr).clone();
                1
            }
            Some(_) => {
                drop(global);
                let mut global = rt.global.borrow_mut();
                if let Some(slot) = global.values.get_mut(key) {
                    *slot = (*val_ptr).clone();
                    1
                } else {
                    0
                }
            }
        }
    }
}

unsafe fn helper_init_global_leaf(
    rt: *const ScriptRuntime,
    ctx: *const JitCtx,
    code: *const Code,
    name: u32,
    val_ptr: *const Value,
) -> u32 {
    unsafe {
        let rt = &*rt;
        if rt.active_realm != 0 {
            return 0;
        }
        let key: &str = (&*code).names.get_unchecked(name as usize);
        let is_lex = {
            let global = rt.global.borrow();
            !global.lexicals.is_empty() && global.lexicals.contains(key)
        };
        if is_lex {
            let lex_key = super::operations::global_lexical_key(key);
            rt.global
                .borrow_mut()
                .values
                .insert(lex_key, (*val_ptr).clone());
            return 1;
        }
        let is_eval = if (*ctx).fast_depth == 0 {
            rt.frames.get((*ctx).top).is_some_and(Frame::is_eval)
        } else {
            false
        };
        let mut global = rt.global.borrow_mut();
        let non_configurable = global
            .accessors
            .get(key)
            .is_some_and(|property| !property.configurable);
        if non_configurable {
            if let Some(property) = global.accessors.get_mut(key) {
                property.slot = Slot::Data((*val_ptr).clone());
            }
        } else {
            global.values.remove(key);
            global.accessors.remove(key);
            global.hidden.remove(key);
            if is_eval {
                global.values.insert(key.to_string(), (*val_ptr).clone());
            } else {
                global.accessors.insert(
                    key.to_string(),
                    super::object::Property {
                        slot: Slot::Data((*val_ptr).clone()),
                        enumerable: true,
                        writable: true,
                        configurable: false,
                    },
                );
            }
        }
        1
    }
}

#[inline(always)]
unsafe fn deep_scope_slot_mut(
    ctx: *const JitCtx,
    heap: &Heap,
    depth: u16,
    index: u16,
) -> Option<*mut Value> {
    unsafe {
        let head_raw = if (*ctx).cached_scope_raw != 0 {
            (*ctx).cached_scope_raw
        } else if (*ctx).fast_depth == 0 {
            let rt = &*(*ctx).rt;
            scope_raw(&rt.frames.get((*ctx).top)?.scope)
        } else {
            return None;
        };
        if head_raw == 0 {
            return None;
        }
        let head = super::heap::ScopeRef::from_raw(head_raw);
        let scope = heap.scope_at_mut(&head, depth)?;
        scope
            .slots
            .get_mut(index as usize)
            .map(|slot| slot as *mut Value)
    }
}

extern "sysv64-unwind" fn helper_get_local_deep(
    ctx: *const JitCtx,
    depth: u32,
    index: u32,
    out: *mut Value,
) -> u32 {
    unsafe {
        let heap = &*(*ctx).heap;
        let Some(slot) = deep_scope_slot_mut(ctx, heap, depth as u16, index as u16) else {
            return 0;
        };
        match &*slot {
            Value::Uninitialized => 0,
            Value::Binding(cell) | Value::ConstBinding(cell) => {
                let inner = cell.borrow();
                if matches!(*inner, Value::Uninitialized) {
                    return 0;
                }
                std::ptr::write(out, inner.clone());
                1
            }
            val => {
                std::ptr::write(out, val.clone());
                1
            }
        }
    }
}

extern "sysv64-unwind" fn helper_set_local_deep(
    ctx: *const JitCtx,
    depth: u32,
    index: u32,
    val_ptr: *const Value,
    pop: u32,
) -> u32 {
    unsafe {
        let heap = &*(*ctx).heap;
        let Some(slot) = deep_scope_slot_mut(ctx, heap, depth as u16, index as u16) else {
            return 0;
        };
        let tag = (*slot).tag();
        if tag == VALUE_TAG_UNINITIALIZED || tag >= VALUE_TAG_BINDING {
            return 0;
        }
        let val = if pop != 0 {
            std::ptr::read(val_ptr)
        } else {
            (*val_ptr).clone()
        };
        let old = std::ptr::replace(slot, val);
        if !old.is_copy() {
            drop_value_slow(old);
        }
        1
    }
}

extern "sysv64-unwind" fn helper_get_local_prop_deep(
    ctx: *const JitCtx,
    depth_index: u32,
    ic: *const PropIc,
    out: *mut Value,
    key_ptr: *const JsStr,
) -> u32 {
    unsafe {
        let heap = &*(*ctx).heap;
        let depth = (depth_index & 0xFFFF) as u16;
        let index = (depth_index >> 16) as u16;
        let Some(slot) = deep_scope_slot_mut(ctx, heap, depth, index) else {
            return 0;
        };
        let tag = (*slot).tag();
        if tag == VALUE_TAG_UNINITIALIZED || tag >= VALUE_TAG_BINDING {
            return 0;
        }
        let recv = (*slot).clone();
        let val = ic_get_leaf_value(&mut *(*ctx).rt, heap, &*ic, &recv, key_ptr);
        recv.fast_drop();
        let Some(val) = val else {
            return 0;
        };
        std::ptr::write(out, val);
        1
    }
}

extern "sysv64-unwind" fn helper_init_this_slot(
    _rt: *const ScriptRuntime,
    ctx: *const JitCtx,
    slot: u32,
) -> u32 {
    unsafe {
        let ptr = (*ctx).scope_ptrs[0];
        let idx = slot as usize;
        if ptr.is_null() || idx >= (*ctx).scope_lens[0] {
            return 0;
        }
        let this_val = (*(*ctx).this_ptr).clone();
        let dst = ptr.add(idx);
        let old = std::ptr::replace(dst, this_val);
        old.fast_drop();
        1
    }
}

// writes the function the current frame runs, for a named function expression's own name
extern "sysv64-unwind" fn helper_running_function(
    run: *const JitRun,
    out: *mut Value,
    regs: *const Value,
) {
    unsafe {
        let ctx = &(*run).ctx;
        let rt = &*ctx.rt;
        let frame = rt.frames.get_unchecked(ctx.top);
        let callee = if ctx.fast_depth != 0 || frame.callee_on_stack() {
            (*regs.sub(1)).clone()
        } else {
            frame.function_value(&[])
        };
        std::ptr::replace(out, ScriptRuntime::unbound(callee)).fast_drop();
    }
}

extern "sysv64-unwind" fn helper_global_this_leaf(rt: *const ScriptRuntime, out: *mut Value) {
    unsafe { std::ptr::write(out, (*rt).global_this_value()) };
}

extern "sysv64-unwind" fn helper_typeof_leaf(rt: *const ScriptRuntime, slot: *mut Value) {
    unsafe {
        let val = std::ptr::read(slot);
        let res = (*rt).jit_typeof(&val);
        val.fast_drop();
        std::ptr::write(slot, res);
    }
}

extern "sysv64-unwind" fn helper_push_handler(
    run: *mut JitRun,
    sp_offset: usize,
    catch: u32,
    finally: u32,
) {
    unsafe {
        let ctx = &mut (*run).ctx;
        let rt = &mut *ctx.rt;
        let (stack_base, scopes, chain_base, iter_base) = if ctx.fast_depth > 0 {
            let ff = &*ctx.fast_frames.add(ctx.fast_depth as usize - 1);
            let sb = ((ff.callee_regs as usize - ctx.stack_ptr as usize)
                / std::mem::size_of::<Value>())
                + ff.callee_reg_count as usize;
            (sb, 0u16, ff.chain_base as usize, ff.iter_base as usize)
        } else {
            let frame = rt.frames.get_unchecked(ctx.top);
            (
                frame.stack_base,
                frame.scopes,
                frame.chain_base as usize,
                frame.iter_base as usize,
            )
        };
        let chains = rt.vm_chains.len() - chain_base;
        let iters = rt.vm_iters.len() - iter_base;
        rt.vm_handlers.push(Handler {
            catch,
            finally,
            stack: sp_offset - stack_base,
            scopes,
            chains,
            iters,
        });
        ctx.handler_len = rt.vm_handlers.len() as u32;
    }
}

extern "sysv64-unwind" fn helper_pop_handler(run: *mut JitRun) {
    unsafe {
        let ctx = &mut (*run).ctx;
        let rt = &mut *ctx.rt;
        let base = if ctx.fast_depth > 0 {
            (*ctx.fast_frames.add(ctx.fast_depth as usize - 1)).handler_base as usize
        } else {
            rt.frames.get_unchecked(ctx.top).handler_base as usize
        };
        if rt.vm_handlers.len() > base {
            rt.vm_handlers.pop();
            ctx.handler_len = rt.vm_handlers.len() as u32;
        }
    }
}

extern "sysv64-unwind" fn helper_completion_normal(run: *mut JitRun) {
    unsafe {
        let ctx = &mut (*run).ctx;
        if ctx.fast_depth > 0 {
            let ff = &mut *ctx.fast_frames.add(ctx.fast_depth as usize - 1);
            if ff.pending_count < u8::MAX {
                ff.pending_count += 1;
                (*ctx.rt).vm_pending.push(Pending::Normal);
                return;
            }
            ensure_materialized(run);
        }
        (*(*run).ctx.rt).vm_pending.push(Pending::Normal);
    }
}

extern "sysv64-unwind" fn helper_chain_start(run: *mut JitRun, sp_offset: usize) {
    unsafe {
        let ctx = &mut (*run).ctx;
        let rt = &mut *ctx.rt;
        let stack_base = if ctx.fast_depth > 0 {
            let ff = &*ctx.fast_frames.add(ctx.fast_depth as usize - 1);
            ((ff.callee_regs as usize - ctx.stack_ptr as usize) / std::mem::size_of::<Value>())
                + ff.callee_reg_count as usize
        } else {
            rt.frames.get_unchecked(ctx.top).stack_base
        };
        rt.vm_chains.push(sp_offset - stack_base);
        ctx.chain_len = rt.vm_chains.len() as u32;
    }
}

extern "sysv64-unwind" fn helper_chain_end(run: *mut JitRun) {
    unsafe {
        let ctx = &mut (*run).ctx;
        let rt = &mut *ctx.rt;
        let base = if ctx.fast_depth > 0 {
            (*ctx.fast_frames.add(ctx.fast_depth as usize - 1)).chain_base as usize
        } else {
            rt.frames.get_unchecked(ctx.top).chain_base as usize
        };
        if rt.vm_chains.len() > base {
            rt.vm_chains.pop();
            ctx.chain_len = rt.vm_chains.len() as u32;
        }
    }
}

extern "sysv64-unwind" fn helper_args_iter(run: *mut JitRun, slot: *mut Value) {
    unsafe {
        ensure_materialized(run);
        let ctx = &mut (*run).ctx;
        let rt = &mut *ctx.rt;
        rt.jit_args_iter(&mut *slot);
        ctx.iters_ptr = rt.vm_iters.as_mut_ptr();
        ctx.iter_len = rt.vm_iters.len() as u32;
    }
}

extern "sysv64-unwind" fn helper_get_iter_leaf(run: *mut JitRun, slot: *mut Value) -> u32 {
    unsafe {
        let ctx = &mut (*run).ctx;
        let rt = &mut *ctx.rt;
        let ok = rt.jit_get_iter_fast(&*ctx.heap, &mut *slot);
        if ok {
            ctx.iters_ptr = rt.vm_iters.as_mut_ptr();
            ctx.iter_len = rt.vm_iters.len() as u32;
            1
        } else {
            0
        }
    }
}

extern "sysv64-unwind" fn helper_iter_close_leaf(run: *mut JitRun, slot: *const Value) -> u32 {
    unsafe {
        if let Value::ArrayIter(iter_slot) = &*slot {
            let ctx = &mut (*run).ctx;
            let rt = &mut *ctx.rt;
            rt.jit_iter_close_array(*iter_slot);
            ctx.iter_len = rt.vm_iters.len() as u32;
            1
        } else {
            0
        }
    }
}

extern "sysv64-unwind" fn helper_iter_rest_leaf(
    rt: *mut ScriptRuntime,
    heap: *const Heap,
    iter_slot: *const Value,
    out: *mut Value,
) -> u32 {
    unsafe {
        let Some(val) = (*rt).jit_iter_rest_fast(&*heap, &*iter_slot) else {
            return 0;
        };
        std::ptr::write(out, val);
        1
    }
}

extern "sysv64-unwind" fn helper_nullish_chain(ctx: *mut JitCtx) {
    unsafe {
        let ctx = &mut *ctx;
        let rt = &mut *ctx.rt;
        let stack_ptr = ctx.stack_ptr;
        let sp_len = (ctx.sp as usize - stack_ptr as usize) / std::mem::size_of::<Value>();
        let (stack_base, chain_base) = if ctx.fast_depth > 0 {
            let ff = &*ctx.fast_frames.add(ctx.fast_depth as usize - 1);
            let sb = ((ff.callee_regs as usize - stack_ptr as usize)
                / std::mem::size_of::<Value>())
                + ff.callee_reg_count as usize;
            (sb, ff.chain_base as usize)
        } else {
            let frame = rt.frames.get_unchecked(ctx.top);
            (frame.stack_base, frame.chain_base as usize)
        };
        let mark = if rt.vm_chains.len() > chain_base {
            let m = rt.vm_chains.pop().expect("checked above");
            ctx.chain_len = rt.vm_chains.len() as u32;
            (stack_base + m).min(sp_len)
        } else {
            sp_len
        };
        let mut cur = stack_ptr.add(mark);
        let end = ctx.sp;
        while cur < end {
            drop_slot_fast(cur);
            cur = cur.add(1);
        }
        let dst = stack_ptr.add(mark);
        std::ptr::write(dst, Value::Undefined);
        ctx.sp = dst.add(1);
    }
}

extern "sysv64-unwind" fn helper_exit_no_finally(
    ctx: *mut JitCtx,
    handlers: u32,
    scopes: u32,
) -> u32 {
    unsafe {
        let ctx = &mut *ctx;
        let rt = &mut *ctx.rt;
        let handler_base = if ctx.fast_depth > 0 {
            (*ctx.fast_frames.add(ctx.fast_depth as usize - 1)).handler_base as usize
        } else {
            let frame = rt.frames.get_unchecked(ctx.top);
            if frame.scopes > scopes as u16 {
                return 0;
            }
            frame.handler_base as usize
        };
        let stop_at = handler_base + handlers as usize;
        let cur_len = rt.vm_handlers.len();
        if cur_len > stop_at {
            for handler in &rt.vm_handlers[stop_at..cur_len] {
                if handler.finally != super::compiler::NO_TARGET {
                    return 0;
                }
            }
            rt.vm_handlers.truncate(stop_at);
            ctx.handler_len = stop_at as u32;
        }
        1
    }
}

extern "sysv64-unwind" fn helper_for_in_prepare_leaf(
    rt: *const ScriptRuntime,
    heap: *const Heap,
    slot: *mut Value,
) -> u32 {
    unsafe {
        let rt = &*rt;
        if rt.has_proxies {
            return 0;
        }
        let Value::Object(object) = &*slot else {
            return 0;
        };
        let heap = &*heap;
        let Some(obj) = heap.object_ref(object) else {
            return 0;
        };
        if matches!(
            obj.class,
            ObjectClass::ModuleNamespace
                | ObjectClass::DeferredModuleNamespace(_)
                | ObjectClass::String(_)
        ) {
            return 0;
        }
        let mut walk = obj.prototype_or(&rt.intrinsics);
        while let Some(proto) = walk {
            let Some(borrowed) = heap.object_ref(&proto) else {
                return 0;
            };
            if borrowed.has_enumerable()
                || (borrowed.jit_flags & super::object::JIT_FLAG_NO_PROTO_IC) != 0
            {
                return 0;
            }
            walk = borrowed.prototype_or(&rt.intrinsics);
        }
        let shape_id = if (obj.jit_flags & super::object::JIT_FLAG_NO_PROTO_IC) == 0 {
            obj.shape_id
        } else {
            0
        };
        let iter = super::operations::VmIterator::Keys {
            keys: obj.own_enumerable_jsstr_rc(),
            index: 0,
            object: Value::Object(object.clone()),
            cached_shape_id: shape_id,
        };
        // *slot holds a Copy object handle so overwriting skips drop
        std::ptr::write(
            slot,
            Value::VmIterator(Rc::new(std::cell::RefCell::new(iter))),
        );
        1
    }
}

extern "sysv64-unwind" fn helper_new_regexp_leaf(
    rt: *mut ScriptRuntime,
    code: *const Code,
    pattern: u32,
    flags: u32,
    out: *mut Value,
) -> u32 {
    unsafe {
        let rt = &mut *rt;
        let code = &*code;
        let pat = code.names.get_unchecked(pattern as usize);
        let flg = code.names.get_unchecked(flags as usize);
        let proto = rt.intrinsics.regexp_prototype.clone();
        match rt.regexp_with_prototype(pat, flg, proto) {
            Ok(val) => {
                std::ptr::write(out, val);
                1
            }
            Err(_) => 0,
        }
    }
}

extern "sysv64-unwind" fn helper_for_in_next_leaf(
    heap: *const Heap,
    iter_slot: *const Value,
    out: *mut Value,
) -> u32 {
    // 0 = slow path, 1 = pushed key, 2 = done (jump to target)
    unsafe {
        let Value::VmIterator(state) = &*iter_slot else {
            return 0;
        };
        let Ok(mut borrowed) = state.try_borrow_mut() else {
            return 0;
        };
        let super::operations::VmIterator::Keys {
            keys,
            index,
            object,
            cached_shape_id,
        } = &mut *borrowed
        else {
            return 0;
        };
        if *index >= keys.len() {
            return 2;
        }
        let valid = if *cached_shape_id != 0 {
            matches!(
                object,
                Value::Object(obj)
                    if (*heap)
                        .object_ref(obj)
                        .is_some_and(|o| o.shape_id == *cached_shape_id)
            )
        } else {
            !matches!(object, Value::Object(_))
        };
        if !valid {
            return 0;
        }
        let key = keys.get_unchecked(*index).clone();
        *index += 1;
        std::ptr::write(out, Value::String(key));
        1
    }
}

extern "sysv64-unwind" fn helper_instanceof_leaf(
    heap: *const Heap,
    left: *const Value,
    right: *const Value,
) -> u32 {
    // 0 = slow path, 1 = false, 2 = true
    unsafe {
        let Value::Object(ctor_handle) = &*right else {
            return 0;
        };
        let heap = &*heap;
        let Some(ctor) = heap.object_ref(ctor_handle) else {
            return 0;
        };
        if (ctor.jit_flags & JIT_FLAG_NO_PROTO_IC) != 0
            || !matches!(
                ctor.class,
                super::object::ObjectClass::Function(_) | super::object::ObjectClass::Native(_)
            )
        {
            return 0;
        }
        // check @@hasInstance along the constructor's prototype chain before ordinary walk
        let mut target_proto: Option<ObjectHandle> = None;
        let mut cur = Some(ctor_handle.clone());
        let mut checked_has_instance = false;
        while let Some(handle) = cur {
            let Some(borrowed) = heap.object_ref(&handle) else {
                return 0;
            };
            if (borrowed.jit_flags & JIT_FLAG_NO_PROTO_IC) != 0 {
                return 0;
            }
            if !checked_has_instance && let Some(prop) = borrowed.property("@@hasInstance") {
                match prop.slot {
                    Slot::Data(Value::Undefined | Value::Null) => {}
                    Slot::Data(Value::Object(checker)) => {
                        let Some(checker_obj) = heap.object_ref(checker) else {
                            return 0;
                        };
                        if !matches!(
                            checker_obj.class,
                            super::object::ObjectClass::Native(ref native)
                                if matches!(**native, super::realm::Native::FunctionHasInstance)
                        ) {
                            return 0;
                        }
                    }
                    _ => return 0,
                }
                checked_has_instance = true;
            }
            if target_proto.is_none()
                && let Some(prop) = borrowed.property("prototype")
            {
                match prop.slot {
                    Slot::Data(Value::Object(proto)) => {
                        target_proto = Some(proto.clone());
                    }
                    _ => return 0,
                }
            }
            if checked_has_instance && target_proto.is_some() {
                break;
            }
            cur = borrowed.prototype.clone();
        }
        let Some(target_proto) = target_proto else {
            return 0;
        };
        let mut cur = match &*left {
            Value::Object(obj) => {
                let Some(borrowed) = heap.object_ref(obj) else {
                    return 0;
                };
                if (borrowed.jit_flags & JIT_FLAG_NO_PROTO_IC) != 0 {
                    return 0;
                }
                borrowed.prototype.clone()
            }
            Value::Undefined
            | Value::Null
            | Value::Bool(_)
            | Value::Number(_)
            | Value::String(_)
            | Value::Symbol(_)
            | Value::BigInt(_) => return 1,
            _ => return 0,
        };
        while let Some(handle) = cur {
            if ObjectHandle::ptr_eq(&handle, &target_proto) {
                return 2;
            }
            let Some(borrowed) = heap.object_ref(&handle) else {
                return 0;
            };
            if (borrowed.jit_flags & JIT_FLAG_NO_PROTO_IC) != 0 {
                return 0;
            }
            cur = borrowed.prototype.clone();
        }
        1
    }
}

extern "sysv64-unwind" fn helper_in_leaf(
    rt: *const ScriptRuntime,
    heap: *const Heap,
    left: *const Value,
    right: *const Value,
) -> u32 {
    // 0 = slow path, 1 = false, 2 = true
    unsafe {
        let (Value::String(key) | Value::Symbol(key)) = &*left else {
            return 0;
        };
        let obj = match &*right {
            Value::Object(obj) => obj,
            Value::Element(handle) => &handle.object,
            _ => return 0,
        };
        let rt = &*rt;
        let heap = &*heap;
        let key_str: &str = key;
        let mut cur = Some(obj.clone());
        while let Some(handle) = cur {
            let Some(borrowed) = heap.object_ref(&handle) else {
                return 0;
            };
            if (borrowed.jit_flags & super::object::JIT_FLAG_NO_PROTO_IC) != 0 {
                return 0;
            }
            if borrowed.contains_key(key_str) {
                return 2;
            }
            cur = borrowed.prototype_or(&rt.intrinsics);
        }
        1
    }
}

extern "sysv64-unwind" fn helper_str_eq(a: *const Value, b: *const Value) -> u32 {
    unsafe {
        if let (Value::String(sa), Value::String(sb)) = (&*a, &*b) {
            u32::from(sa == sb)
        } else {
            0
        }
    }
}

extern "sysv64-unwind" fn helper_str_eq_raw(a: *const u8, b: *const u8) -> u32 {
    unsafe { u32::from(JsStr::eq_raw_headers(a, b)) }
}

extern "sysv64-unwind" fn helper_add_str_or_num(
    l: *const Value,
    r: *const Value,
    out: *mut Value,
    drop_inputs: u32,
    append_slot: *mut Value,
) -> u32 {
    unsafe {
        let res = match (&*l, &*r) {
            (Value::String(sl), Value::String(sr)) => {
                if !append_slot.is_null() {
                    super::vm::release_append_target(&*l, &mut *append_slot);
                }
                if sl.len() + sr.len() > MAX_JOINED_STRING_BYTES {
                    return 0;
                }
                if drop_inputs != 0 && !sl.is_empty() {
                    let Value::String(owned) = std::ptr::read(l) else {
                        unreachable!();
                    };
                    let res = JsStr::concat_owned(owned, sr);
                    std::ptr::read(r).fast_drop();
                    std::ptr::write(out, Value::String(res));
                    return 1;
                }
                if sl.is_empty() {
                    sr.clone()
                } else if sr.is_empty() {
                    sl.clone()
                } else {
                    JsStr::concat_js(sl, sr)
                }
            }
            (Value::String(s), Value::Number(n)) => {
                let Some(i) = exact_i64(*n) else {
                    return 0;
                };
                if s.len() + 24 > MAX_JOINED_STRING_BYTES {
                    return 0;
                }
                if (0..64).contains(&i) && s.len() <= 16 && s.is_ascii_fast() {
                    cached_concat_str_small_int(s, i as u8)
                } else {
                    JsStr::concat_str_i64(s, i)
                }
            }
            (Value::Number(n), Value::String(s)) => {
                let Some(i) = exact_i64(*n) else {
                    return 0;
                };
                if s.len() + 24 > MAX_JOINED_STRING_BYTES {
                    return 0;
                }
                JsStr::concat_i64_str(i, s)
            }
            _ => return 0,
        };
        if drop_inputs != 0 {
            std::ptr::read(r).fast_drop();
            std::ptr::read(l).fast_drop();
        }
        std::ptr::write(out, Value::String(res));
        1
    }
}

#[inline(always)]
fn cached_concat_str_small_int(prefix: &JsStr, n: u8) -> JsStr {
    struct Entry {
        len: u8,
        n: u8,
        bytes: [u8; 16],
        value: JsStr,
    }
    thread_local! {
        static CACHE: std::cell::RefCell<[Option<Entry>; 64]> =
            const { std::cell::RefCell::new([const { None }; 64]) };
    }
    let bytes = prefix.as_str().as_bytes();
    let len = bytes.len();
    let mut hash = (n as usize).wrapping_mul(0x9e37_79b9);
    for &b in bytes {
        hash = hash.rotate_left(5) ^ usize::from(b);
    }
    let slot = hash & 63;
    CACHE.with(|cache| {
        let mut table = cache.borrow_mut();
        if let Some(entry) = &table[slot]
            && entry.n == n
            && entry.len as usize == len
            && &entry.bytes[..len] == bytes
        {
            return entry.value.clone();
        }
        let value = JsStr::concat_str_i64(prefix, i64::from(n));
        let mut buf = [0u8; 16];
        buf[..len].copy_from_slice(bytes);
        table[slot] = Some(Entry {
            len: len as u8,
            n,
            bytes: buf,
            value: value.clone(),
        });
        value
    })
}

#[inline(always)]
fn exact_i64(n: f64) -> Option<i64> {
    if n == 0.0 {
        return Some(0);
    }
    if n.is_finite()
        && n.fract() == 0.0
        && (-9_007_199_254_740_991.0..=9_007_199_254_740_991.0).contains(&n)
    {
        Some(n as i64)
    } else {
        None
    }
}

#[inline(always)]
unsafe fn push_stack_bytes(buf: *mut u8, pos: &mut usize, bytes: &[u8]) -> bool {
    let end = *pos + bytes.len();
    if end > 256 {
        return false;
    }
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), buf.add(*pos), bytes.len()) };
    *pos = end;
    true
}

#[inline(always)]
unsafe fn push_stack_i64(buf: *mut u8, pos: &mut usize, n: i64) -> bool {
    let mut tmp = std::mem::MaybeUninit::<[u8; 24]>::uninit();
    let ptr = tmp.as_mut_ptr() as *mut u8;
    let mut idx = 24usize;
    let neg = n < 0;
    let mut u = if neg {
        n.wrapping_neg() as u64
    } else {
        n as u64
    };
    unsafe {
        loop {
            idx -= 1;
            *ptr.add(idx) = b'0' + (u % 10) as u8;
            u /= 10;
            if u == 0 {
                break;
            }
        }
        if neg {
            idx -= 1;
            *ptr.add(idx) = b'-';
        }
        push_stack_bytes(buf, pos, std::slice::from_raw_parts(ptr.add(idx), 24 - idx))
    }
}

#[cold]
#[inline(never)]
unsafe fn template_concat_heap(slice: &[Value]) -> Option<JsStr> {
    let mut cap = 0usize;
    let mut has_surrogate = false;
    for v in slice {
        match v {
            Value::String(s) => {
                cap += s.len();
                has_surrogate |= s.has_surrogates();
            }
            Value::Number(_) => cap += 16,
            Value::Bool(_) => cap += 5,
            Value::Null => cap += 4,
            Value::Undefined => cap += 9,
            _ => return None,
        }
    }
    if has_surrogate {
        let mut units = Vec::with_capacity(cap);
        for v in slice {
            match v {
                Value::String(s) => units.extend(s.to_utf16()),
                Value::Number(num) => units.extend(number_to_string(*num).encode_utf16()),
                Value::Bool(b) => units.extend((if *b { "true" } else { "false" }).encode_utf16()),
                Value::Null => units.extend("null".encode_utf16()),
                Value::Undefined => units.extend("undefined".encode_utf16()),
                _ => unreachable!(),
            }
        }
        return Some(JsStr::from_utf16(&units));
    }
    let mut text = String::with_capacity(cap);
    for v in slice {
        match v {
            Value::String(s) => text.push_str(s),
            Value::Number(num) => text.push_str(&number_to_string(*num)),
            Value::Bool(b) => text.push_str(if *b { "true" } else { "false" }),
            Value::Null => text.push_str("null"),
            Value::Undefined => text.push_str("undefined"),
            _ => unreachable!(),
        }
    }
    Some(JsStr::from(text))
}

extern "sysv64-unwind" fn helper_template_concat(
    src: *mut Value,
    count: u32,
    out: *mut Value,
) -> u32 {
    unsafe {
        let n = count as usize;
        let slice = std::slice::from_raw_parts(src, n);
        let mut buf = std::mem::MaybeUninit::<[u8; 256]>::uninit();
        let buf_ptr = buf.as_mut_ptr() as *mut u8;
        let mut pos = 0usize;
        let mut fit = true;
        for v in slice {
            fit = match v {
                Value::String(s) => {
                    !s.has_surrogates() && push_stack_bytes(buf_ptr, &mut pos, s.as_bytes())
                }
                Value::Number(num) => {
                    let n_val = *num;
                    let int = n_val as i64;
                    if n_val.is_finite()
                        && (int as f64) == n_val
                        && (-999_999_999_999..=999_999_999_999).contains(&int)
                    {
                        push_stack_i64(buf_ptr, &mut pos, int)
                    } else {
                        let s = number_to_string(n_val);
                        push_stack_bytes(buf_ptr, &mut pos, s.as_bytes())
                    }
                }
                Value::Bool(b) => {
                    push_stack_bytes(buf_ptr, &mut pos, if *b { b"true" } else { b"false" })
                }
                Value::Null => push_stack_bytes(buf_ptr, &mut pos, b"null"),
                Value::Undefined => push_stack_bytes(buf_ptr, &mut pos, b"undefined"),
                _ => return 0,
            };
            if !fit {
                break;
            }
        }
        let res = if fit {
            // safety: every appended piece is valid utf-8
            JsStr::new(std::str::from_utf8_unchecked(std::slice::from_raw_parts(
                buf_ptr, pos,
            )))
        } else {
            let Some(text) = template_concat_heap(slice) else {
                return 0;
            };
            text
        };
        for i in 0..n {
            let p = src.add(i);
            if !(*p).is_copy() {
                drop_value_slow(std::ptr::read(p));
            }
        }
        std::ptr::write(out, Value::String(res));
        1
    }
}

extern "sysv64-unwind" fn helper_push_scope(run: *mut JitRun, block: u32, is_var: u32) {
    unsafe {
        ensure_materialized(run);
        let ctx = &mut (*run).ctx;
        let rt = &mut *ctx.rt;
        let heap = &*ctx.heap;
        let prev_raw = scope_raw(&rt.frames.get_unchecked(ctx.top).scope);
        let (ptr, len) = rt.jit_push_scope(heap, ctx.top, block, is_var != 0);
        let new_raw = scope_raw(&rt.frames.get_unchecked(ctx.top).scope);
        if prev_raw != 0 && ctx.cached_scope_raw == prev_raw && ctx.cached_scope_depth > 0 {
            let new_depth = (ctx.cached_scope_depth as usize + 1).min(SCOPE_CACHE_DEPTH);
            for i in (1..new_depth).rev() {
                *ctx.scope_ptrs.get_unchecked_mut(i) = *ctx.scope_ptrs.get_unchecked(i - 1);
                *ctx.scope_lens.get_unchecked_mut(i) = *ctx.scope_lens.get_unchecked(i - 1);
            }
            ctx.scope_ptrs[0] = ptr;
            ctx.scope_lens[0] = len;
            ctx.cached_scope_raw = new_raw;
            ctx.cached_scope_depth = new_depth as u8;
        } else {
            let needed = rt.frames.get_unchecked(ctx.top).code.max_scope_depth;
            if needed <= 1 {
                ctx.scope_ptrs[0] = ptr;
                ctx.scope_lens[0] = len;
                ctx.cached_scope_raw = new_raw;
                ctx.cached_scope_depth = u8::from(new_raw != 0);
            } else {
                refresh_scope_cache(ctx, rt);
            }
        }
    }
}

extern "sysv64-unwind" fn helper_pop_scope(run: *mut JitRun) {
    unsafe {
        ensure_materialized(run);
        let ctx = &mut (*run).ctx;
        let rt = &mut *ctx.rt;
        let heap = &*ctx.heap;
        let prev_raw = scope_raw(&rt.frames.get_unchecked(ctx.top).scope);
        rt.jit_pop_scope(heap, ctx.top);
        let frame = rt.frames.get_unchecked(ctx.top);
        let new_raw = scope_raw(&frame.scope);
        let needed = frame.code.max_scope_depth;
        if prev_raw != 0
            && new_raw != 0
            && ctx.cached_scope_raw == prev_raw
            && ctx.cached_scope_depth > 1
            && ctx.cached_scope_depth > needed
        {
            let new_depth = (ctx.cached_scope_depth - 1) as usize;
            for i in 0..new_depth {
                *ctx.scope_ptrs.get_unchecked_mut(i) = *ctx.scope_ptrs.get_unchecked(i + 1);
                *ctx.scope_lens.get_unchecked_mut(i) = *ctx.scope_lens.get_unchecked(i + 1);
            }
            ctx.cached_scope_raw = new_raw;
            ctx.cached_scope_depth = new_depth as u8;
        } else if needed > 0 {
            refresh_scope_cache(ctx, rt);
        } else {
            ctx.cached_scope_raw = 0;
            ctx.cached_scope_depth = 0;
        }
    }
}

extern "sysv64-unwind" fn helper_clone_scope(run: *mut JitRun) {
    unsafe {
        ensure_materialized(run);
        let ctx = &mut (*run).ctx;
        let rt = &mut *ctx.rt;
        let heap = &*ctx.heap;
        let prev_raw = scope_raw(&rt.frames.get_unchecked(ctx.top).scope);
        let (ptr, len) = rt.jit_clone_scope(heap, ctx.top);
        ctx.scope_ptrs[0] = ptr;
        ctx.scope_lens[0] = len;
        let new_raw = scope_raw(&rt.frames.get_unchecked(ctx.top).scope);
        ctx.cached_scope_depth = if ctx.cached_scope_raw == prev_raw {
            ctx.cached_scope_depth.max(1)
        } else {
            1
        };
        ctx.cached_scope_raw = new_raw;
    }
}

extern "sysv64-unwind" fn helper_uninitialize(ctx: *mut JitCtx, index: u32, count: u32) -> u32 {
    unsafe {
        let ptr = (*ctx).scope_ptrs[0];
        if ptr.is_null() {
            return 0;
        }
        let len = (*ctx).scope_lens[0];
        let start = index as usize;
        let end = (start + count as usize).min(len);
        for i in start..end {
            let slot = ptr.add(i);
            if !(*slot).is_copy() {
                drop_value_slow(std::ptr::read(slot));
            }
            std::ptr::write(slot, Value::Uninitialized);
        }
        1
    }
}

extern "sysv64-unwind" fn helper_end_finally_normal(run: *mut JitRun) -> u32 {
    unsafe {
        let ctx = &mut (*run).ctx;
        if ctx.fast_depth > 0 {
            let ff = &mut *ctx.fast_frames.add(ctx.fast_depth as usize - 1);
            if ff.pending_count == 0 {
                return 1;
            }
            let rt = &mut *ctx.rt;
            if matches!(rt.vm_pending.last(), Some(Pending::Normal)) {
                rt.vm_pending.pop();
                ff.pending_count -= 1;
                return 1;
            }
            return 0;
        }
        u32::from((*ctx.rt).jit_end_finally_normal(ctx.top))
    }
}

pub(super) extern "sysv64-unwind" fn helper_safepoint(run: *mut JitRun) -> u32 {
    unsafe {
        let rt = sync_from_jit(run);
        let sampling = (*run).ctx.sampling != 0;
        match rt.jit_hit_safepoint(sampling) {
            Ok(next_target) => {
                (*run).ctx.safepoint_at = next_target;
                sync_to_jit(run, rt, false);
                STATUS_OK
            }
            Err(err) => {
                (*run).error = Some(err);
                STATUS_ERR
            }
        }
    }
}

extern "sysv64-unwind" fn helper_safepoint_osr(run: *mut JitRun, target_pc: u32) -> u32 {
    unsafe {
        let rt = sync_from_jit(run);
        let sampling = (*run).ctx.sampling != 0;
        let next_target = match rt.jit_hit_safepoint(sampling) {
            Ok(next) => next,
            Err(err) => {
                (*run).error = Some(err);
                return STATUS_ERR;
            }
        };
        (*run).ctx.safepoint_at = next_target;
        let top = (*run).ctx.top;
        let target = target_pc as usize;
        if let Some(frame) = rt.frames.get(top)
            && frame.code.jit_code.is_tier1()
        {
            let code = Rc::clone(&frame.code);
            let is_target = compute_is_target(&code);
            if (super::jit_opt::match_prop_sum_loop(&code, target, &is_target).is_some()
                || super::jit_opt::match_array_sum_loop(&code, target, &is_target).is_some()
                || super::jit_opt::match_array_fill_loop(&code, target, &is_target).is_some())
                && let Some(tier2) = compile(&*super::heap::heap_ptr(rt.heap_id), &code)
            {
                code.jit_code.upgrade(tier2);
                rt.frames.get_unchecked_mut(top).pc = target;
                return STATUS_FRAME_CHANGED;
            }
        }
        sync_to_jit(run, rt, false);
        STATUS_OK
    }
}

pub(super) extern "sysv64-unwind" fn helper_is_native_math_sqrt(rt: *const ScriptRuntime) -> u32 {
    unsafe {
        let rt = &*rt;
        let Some((Value::Object(math_handle), _)) = rt.jit_get_global_fast("Math") else {
            return 0;
        };
        let heap = &*super::heap::heap_ptr(rt.heap_id);
        let Some(math_obj) = heap.object_ref(&math_handle) else {
            return 0;
        };
        if (math_obj.jit_flags & JIT_FLAG_PROXY) != 0 {
            return 0;
        }
        let Some(prop) = math_obj.property("sqrt") else {
            return 0;
        };
        let Some(Value::Object(sqrt_handle)) = prop.slot.value() else {
            return 0;
        };
        let Some(sqrt_obj) = heap.object_ref(sqrt_handle) else {
            return 0;
        };
        if (sqrt_obj.jit_flags & JIT_FLAG_PROXY) != 0 {
            return 0;
        }
        u32::from(matches!(
            &sqrt_obj.class,
            ObjectClass::Native(native)
                if matches!(**native, Native::Math(super::numbers::MathFunction::Sqrt))
        ))
    }
}

extern "sysv64-unwind" fn helper_reserve_headroom(run: *mut JitRun) -> u32 {
    unsafe {
        let rt = sync_from_jit(run);
        sync_to_jit(run, rt, false);
        STATUS_OK
    }
}

extern "sysv64-unwind" fn helper_tdz_reg(
    run: *mut JitRun,
    name_or_reg: u32,
    from_layout: u32,
    next_pc: usize,
) -> u32 {
    unsafe {
        let rt = sync_from_jit(run);
        let top = (*run).ctx.top;
        rt.frames.get_unchecked_mut(top).pc = next_pc;
        let name = if from_layout != 0 {
            rt.frames.get_unchecked(top).code.layout.names[name_or_reg as usize].clone()
        } else {
            rt.frames.get_unchecked(top).code.names[name_or_reg as usize].clone()
        };
        (*run).error =
            Some(rt.reference_error(format!("cannot access {name} before initialization")));
        STATUS_ERR
    }
}

extern "sysv64-unwind" fn helper_require_coercible_err(run: *mut JitRun, next_pc: usize) -> u32 {
    unsafe {
        let rt = sync_from_jit(run);
        let top = (*run).ctx.top;
        rt.frames.get_unchecked_mut(top).pc = next_pc;
        (*run).error = Some(rt.type_error("cannot destructure null or undefined"));
        STATUS_ERR
    }
}

extern "sysv64-unwind" fn helper_step_op(
    run: *mut JitRun,
    op_pc: usize,
    refresh_scopes: u32,
) -> u32 {
    unsafe {
        let rt = sync_from_jit(run);
        let top = (*run).ctx.top;
        let frame_floor = (*run).ctx.frame_floor;
        let heap = &*(*run).ctx.heap;
        let op = *rt.frames.get_unchecked(top).code.ops.get_unchecked(op_pc);
        let is_tail_call = matches!(
            op,
            Op::TailCallMethod(_)
                | Op::TailCallMethodSpread
                | Op::TailCallEval(_)
                | Op::TailCallEvalSpread
        );
        if matches!(op, Op::EndFinally) || is_tail_call {
            // keep returning function's executable page alive if the op finishes the frame
            (*run).prev_code = Some(rt.frames.get_unchecked(top).code.clone());
        }
        let next_pc = op_pc + 1;
        rt.frames.get_unchecked_mut(top).pc = next_pc;
        let frames_before = rt.frames.len();
        match rt.jit_exec_op(
            heap,
            op,
            op_pc,
            next_pc,
            frame_floor,
            &mut (*run).ctx.safepoint_at,
            (*run).ctx.sampling != 0,
        ) {
            Ok(Some(res)) => {
                (*run).result = Some(res);
                STATUS_DONE
            }
            Ok(None) => {
                if is_tail_call
                    || rt.frames.len() != frames_before
                    || rt.frames.get_unchecked(top).pc != next_pc
                {
                    try_dispatch_top(run, rt)
                } else {
                    sync_to_jit(run, rt, refresh_scopes != 0);
                    STATUS_OK
                }
            }
            Err(err) => {
                (*run).error = Some(err);
                STATUS_ERR
            }
        }
    }
}

#[cold]
#[inline(never)]
unsafe fn grow_stack_for_jit(
    ctx: &mut JitCtx,
    rt: &mut ScriptRuntime,
    cur_len: usize,
    need: usize,
    max_pushes: usize,
) {
    unsafe {
        rt.vm_stack.set_len(cur_len);
        rt.vm_stack.reserve(need);
        let base = rt.vm_stack.as_mut_ptr();
        let cap = rt.vm_stack.capacity();
        ctx.stack_ptr = base;
        ctx.stack_end = base.add(cap);
        ctx.stack_safe_limit = base.add(cap.saturating_sub(max_pushes));
    }
}

#[cold]
#[inline(never)]
fn reserve_frame_slot(frames: &mut Vec<Frame>) {
    frames.reserve(64);
}

#[cold]
#[inline(never)]
fn push_frame_grow(frames: &mut Vec<Frame>, frame: Frame) {
    frames.reserve(64);
    frames.push(frame);
}

#[inline(always)]
fn push_frame_fast(frames: &mut Vec<Frame>, frame: Frame) {
    let len = frames.len();
    if len < frames.capacity() {
        unsafe {
            frames.as_mut_ptr().add(len).write(frame);
            frames.set_len(len + 1);
        }
    } else {
        push_frame_grow(frames, frame);
    }
}

#[inline(always)]
unsafe fn fill_undefined_fast(ptr: *mut Value, count: usize) {
    unsafe {
        // unroll common register counts so llvm avoids memset plt overhead
        match count {
            0 => {}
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
            _ => {
                for i in 0..count {
                    std::ptr::write(ptr.add(i), Value::Undefined);
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
struct LeafCall {
    count: usize,
    is_method: bool,
    sp_len: usize,
    arg_start: usize,
    callee_at: usize,
    return_base: usize,
}

#[cfg_attr(not(debug_assertions), inline(always))]
#[cfg_attr(debug_assertions, inline(never))]
unsafe fn try_fast_leaf_object_math(
    ctx: &mut JitCtx,
    heap: &Heap,
    native_ref: &Native,
    call: LeafCall,
) -> bool {
    let LeafCall {
        count: count_usize,
        is_method,
        sp_len,
        arg_start,
        return_base,
        ..
    } = call;
    unsafe {
        let stack_ptr = ctx.stack_ptr;
        match native_ref {
            Native::ArrayIsArray => {
                let rt = &*ctx.rt;
                let is_arr = if count_usize == 0 {
                    Some(false)
                } else {
                    match &*stack_ptr.add(arg_start) {
                        Value::Array(_) => Some(true),
                        Value::Object(obj) => {
                            if ObjectHandle::ptr_eq(obj, &rt.intrinsics.array_prototype) {
                                Some(true)
                            } else {
                                heap.object_ref(obj)
                                    .is_some_and(|o| (o.jit_flags & JIT_FLAG_PROXY) == 0)
                                    .then_some(false)
                            }
                        }
                        other
                            if other.is_copy()
                                || matches!(other, Value::String(_) | Value::Element(_)) =>
                        {
                            Some(false)
                        }
                        _ => None,
                    }
                };
                if let Some(is_arr) = is_arr {
                    for i in return_base..sp_len {
                        drop_slot_fast(stack_ptr.add(i));
                    }
                    std::ptr::write(stack_ptr.add(return_base), Value::Bool(is_arr));
                    ctx.sp = stack_ptr.add(return_base + 1);
                    return true;
                }
            }
            Native::ObjectGetOwnPropertyNames if count_usize == 1 => {
                if let Value::Object(target) = &*stack_ptr.add(arg_start)
                    && let Some(target_obj) = heap.object_ref(target)
                    && (target_obj.jit_flags & JIT_FLAG_NO_PROTO_IC) == 0
                {
                    let keys = target_obj.own_string_key_values();
                    let arr = heap.alloc_array_fast(ArrayData::from(keys));
                    if is_method {
                        drop_slot_fast(stack_ptr.add(return_base));
                    }
                    std::ptr::write(stack_ptr.add(return_base), Value::Array(arr));
                    ctx.sp = stack_ptr.add(return_base + 1);
                    return true;
                }
            }
            Native::ObjectKeys if count_usize == 1 => {
                if let Value::Object(target) = &*stack_ptr.add(arg_start)
                    && let Some(target_obj) = heap.object_ref(target)
                    && (target_obj.jit_flags & JIT_FLAG_NO_PROTO_IC) == 0
                {
                    let keys = target_obj.own_enumerable_string_key_values();
                    let arr = heap.alloc_array_fast(ArrayData::from(keys));
                    if is_method {
                        drop_slot_fast(stack_ptr.add(return_base));
                    }
                    std::ptr::write(stack_ptr.add(return_base), Value::Array(arr));
                    ctx.sp = stack_ptr.add(return_base + 1);
                    return true;
                }
            }
            Native::ObjectValues | Native::ObjectEntries if count_usize == 1 => {
                let want_entries = matches!(native_ref, Native::ObjectEntries);
                if let Value::Object(target) = &*stack_ptr.add(arg_start)
                    && let Some(target_obj) = heap.object_ref(target)
                    && matches!(target_obj.class, ObjectClass::Ordinary)
                    && (target_obj.jit_flags & JIT_FLAG_NO_PROTO_IC) == 0
                    && target_obj.has_no_indexed_keys()
                    && target_obj.has_no_accessors()
                {
                    let mut out = Vec::with_capacity(target_obj.shape.keys.len());
                    let mut ok = true;
                    for (idx, key) in target_obj.shape.keys.iter().enumerate() {
                        if !target_obj.is_slot_enumerable(idx)
                            || super::object::is_symbol_key(key)
                            || super::object::is_private_key(key)
                        {
                            continue;
                        }
                        match target_obj
                            .properties
                            .get(idx)
                            .and_then(super::object::Slot::value)
                        {
                            Some(val)
                                if !matches!(val, Value::Binding(_) | Value::ConstBinding(_)) =>
                            {
                                if want_entries {
                                    let pair = heap.alloc_array_fast(ArrayData::from(vec![
                                        Value::String(super::JsStr::from(&**key)),
                                        val.clone(),
                                    ]));
                                    out.push(Value::Array(pair));
                                } else {
                                    out.push(val.clone());
                                }
                            }
                            _ => {
                                ok = false;
                                break;
                            }
                        }
                    }
                    if ok {
                        let arr = heap.alloc_array_fast(ArrayData::from(out));
                        if is_method {
                            drop_slot_fast(stack_ptr.add(return_base));
                        }
                        std::ptr::write(stack_ptr.add(return_base), Value::Array(arr));
                        ctx.sp = stack_ptr.add(return_base + 1);
                        return true;
                    }
                }
            }
            Native::ObjectCreate
                if count_usize == 1
                    || (count_usize == 2
                        && matches!(&*stack_ptr.add(arg_start + 1), Value::Undefined)) =>
            {
                let proto = match &*stack_ptr.add(arg_start) {
                    Value::Object(prototype) => Some(Some(prototype.clone())),
                    Value::Null => Some(None),
                    _ => None,
                };
                if let Some(prototype) = proto {
                    let object = heap.alloc_object_fast(JsObject::with_prototype(
                        prototype,
                        ObjectClass::Ordinary,
                    ));
                    if is_method {
                        drop_slot_fast(stack_ptr.add(return_base));
                    }
                    std::ptr::write(stack_ptr.add(return_base), Value::Object(object));
                    ctx.sp = stack_ptr.add(return_base + 1);
                    return true;
                }
            }
            Native::ObjectGetOwnPropertyDescriptor if count_usize == 2 => {
                if let (Value::Object(target), Value::String(key)) =
                    (&*stack_ptr.add(arg_start), &*stack_ptr.add(arg_start + 1))
                    && let Some(target_obj) = heap.object_ref(target)
                    && (target_obj.jit_flags & JIT_FLAG_NO_PROTO_IC) == 0
                {
                    let result = match target_obj.property(key) {
                        Some(prop) => (&*ctx.rt).descriptor_value_fast(heap, prop),
                        None => Value::Undefined,
                    };
                    if is_method {
                        drop_slot_fast(stack_ptr.add(return_base));
                    }
                    std::ptr::read(stack_ptr.add(arg_start + 1)).fast_drop();
                    std::ptr::write(stack_ptr.add(return_base), result);
                    ctx.sp = stack_ptr.add(return_base + 1);
                    return true;
                }
            }
            Native::ObjectHasOwn if count_usize == 2 => {
                if let (Value::Object(target), Value::String(key)) =
                    (&*stack_ptr.add(arg_start), &*stack_ptr.add(arg_start + 1))
                    && let Some(target_obj) = heap.object_ref(target)
                    && (target_obj.jit_flags & JIT_FLAG_NO_PROTO_IC) == 0
                {
                    let has = target_obj.contains_key(key);
                    if is_method {
                        drop_slot_fast(stack_ptr.add(return_base));
                    }
                    std::ptr::read(stack_ptr.add(arg_start + 1)).fast_drop();
                    std::ptr::write(stack_ptr.add(return_base), Value::Bool(has));
                    ctx.sp = stack_ptr.add(return_base + 1);
                    return true;
                }
            }
            Native::ObjectGetPrototypeOf if count_usize == 1 => {
                if let Value::Object(target) = &*stack_ptr.add(arg_start)
                    && let Some(target_obj) = heap.object_ref(target)
                    && (target_obj.jit_flags & JIT_FLAG_PROXY) == 0
                {
                    let proto = ScriptRuntime::prototype_value(
                        target_obj.prototype_or(&(*ctx.rt).intrinsics),
                    );
                    if is_method {
                        drop_slot_fast(stack_ptr.add(return_base));
                    }
                    std::ptr::write(stack_ptr.add(return_base), proto);
                    ctx.sp = stack_ptr.add(return_base + 1);
                    return true;
                }
            }
            Native::ObjectDefineProperty if count_usize >= 3 => {
                if let (Value::Object(target_h), Value::String(key), Value::Object(desc_h)) = (
                    &*stack_ptr.add(arg_start),
                    &*stack_ptr.add(arg_start + 1),
                    &*stack_ptr.add(arg_start + 2),
                ) && !ObjectHandle::ptr_eq(target_h, desc_h)
                {
                    let rt = &*ctx.rt;
                    let desc_parsed = heap.object_ref(desc_h).and_then(|desc_obj| {
                        if !matches!(desc_obj.class, ObjectClass::Ordinary) || desc_obj.is_orphan()
                        {
                            return None;
                        }
                        let proto_clean = match &desc_obj.prototype {
                            None => true,
                            Some(p) => {
                                ObjectHandle::ptr_eq(p, &rt.intrinsics.object_prototype)
                                    && heap.object_ref(p).is_some_and(|o| {
                                        o.shape_id == rt.intrinsics.object_proto_shape
                                    })
                            }
                        };
                        proto_clean
                            .then(|| desc_obj.extract_plain_descriptor(heap))
                            .flatten()
                    });
                    if let Some((prop, present)) = desc_parsed
                        && let Some(target_obj) = heap.object_mut(target_h)
                        && matches!(target_obj.class, ObjectClass::Ordinary)
                        && !target_obj.is_orphan()
                        && target_obj
                            .define_descriptor_fast(key, prop, present)
                            .is_ok()
                    {
                        let out = Value::Object(target_h.clone());
                        if is_method {
                            drop_slot_fast(stack_ptr.add(return_base));
                        }
                        for i in (arg_start + 1)..sp_len {
                            drop_slot_fast(stack_ptr.add(i));
                        }
                        std::ptr::write(stack_ptr.add(return_base), out);
                        ctx.sp = stack_ptr.add(return_base + 1);
                        return true;
                    }
                }
            }
            Native::Math(mf) => {
                use super::numbers::MathFunction as MF;
                let result = match (mf, count_usize) {
                    (
                        MF::Abs
                        | MF::Floor
                        | MF::Ceil
                        | MF::Trunc
                        | MF::Sqrt
                        | MF::Round
                        | MF::Sin
                        | MF::Cos,
                        1,
                    ) => {
                        if let Value::Number(x) = &*stack_ptr.add(arg_start) {
                            let x = *x;
                            Some(match mf {
                                MF::Abs => x.abs(),
                                MF::Floor => x.floor(),
                                MF::Ceil => x.ceil(),
                                MF::Trunc => x.trunc(),
                                MF::Sqrt => x.sqrt(),
                                MF::Round => super::numbers::round(x),
                                MF::Sin => x.sin(),
                                MF::Cos => x.cos(),
                                _ => unreachable!(),
                            })
                        } else {
                            None
                        }
                    }
                    (MF::Min | MF::Max | MF::Imul, 2) => {
                        if let (Value::Number(x), Value::Number(y)) =
                            (&*stack_ptr.add(arg_start), &*stack_ptr.add(arg_start + 1))
                        {
                            let (x, y) = (*x, *y);
                            Some(match mf {
                                MF::Max => {
                                    if x.is_nan() || y.is_nan() {
                                        f64::NAN
                                    } else if y > x
                                        || (y == 0.0 && x == 0.0 && x.is_sign_negative())
                                    {
                                        y
                                    } else {
                                        x
                                    }
                                }
                                MF::Min => {
                                    if x.is_nan() || y.is_nan() {
                                        f64::NAN
                                    } else if y < x
                                        || (y == 0.0 && x == 0.0 && y.is_sign_negative())
                                    {
                                        y
                                    } else {
                                        x
                                    }
                                }
                                MF::Imul => f64::from(
                                    super::operations::to_int32_number(x)
                                        .wrapping_mul(super::operations::to_int32_number(y)),
                                ),
                                _ => unreachable!(),
                            })
                        } else {
                            None
                        }
                    }
                    _ => None,
                };
                if let Some(num) = result {
                    if is_method {
                        drop_slot_fast(stack_ptr.add(return_base));
                    }
                    std::ptr::write(stack_ptr.add(return_base), Value::Number(num));
                    ctx.sp = stack_ptr.add(return_base + 1);
                    return true;
                }
            }
            Native::FunctionBind if is_method => {
                if let Value::Object(fn_h) = &*stack_ptr.add(return_base)
                    && let Some(fn_obj) = heap.object_ref(fn_h)
                    && matches!(
                        fn_obj.class,
                        ObjectClass::Function(_) | ObjectClass::Native(_) | ObjectClass::Bound(_)
                    )
                {
                    let keys = fn_obj.shape_keys();
                    let (len_slot, name_slot) =
                        if keys.len() >= 2 && &*keys[0] == "length" && &*keys[1] == "name" {
                            (fn_obj.properties.first(), fn_obj.properties.get(1))
                        } else {
                            (fn_obj.slot_ref("length"), fn_obj.slot_ref("name"))
                        };
                    if let (
                        Some(super::object::Slot::Data(Value::Number(raw_len))),
                        Some(super::object::Slot::Data(Value::String(target_name))),
                    ) = (len_slot, name_slot)
                    {
                        let bound_len = count_usize.saturating_sub(1);
                        let raw_len = *raw_len;
                        let length = if raw_len == f64::INFINITY {
                            f64::INFINITY
                        } else if raw_len.is_finite() {
                            (fast_trunc(raw_len).max(0.0) - bound_len as f64).max(0.0)
                        } else {
                            0.0
                        };
                        let key = (target_name.clone(), length.to_bits());
                        let rt = &*ctx.rt;
                        if let Some(template) = rt.bound_templates.get(&key) {
                            let prototype = fn_obj.prototype_or(&rt.intrinsics);
                            let bound_this = if count_usize >= 1 {
                                std::ptr::read(stack_ptr.add(arg_start))
                            } else {
                                Value::Undefined
                            };
                            let bound_args = if bound_len == 0 {
                                Vec::new()
                            } else {
                                let mut v = Vec::with_capacity(bound_len);
                                for i in 0..bound_len {
                                    v.push(std::ptr::read(stack_ptr.add(arg_start + 1 + i)));
                                }
                                v
                            };
                            let target_val = std::ptr::read(stack_ptr.add(return_base));
                            let class =
                                ObjectClass::Bound(Box::new(super::object::BoundFunction {
                                    target: target_val,
                                    this: bound_this,
                                    arguments: bound_args,
                                }));
                            let made = heap.alloc_object_fast(JsObject::from_template(
                                template, prototype, class,
                            ));
                            std::ptr::write(stack_ptr.add(return_base), Value::Object(made));
                            ctx.sp = stack_ptr.add(return_base + 1);
                            return true;
                        }
                    }
                }
            }
            Native::ObjectHasOwnProperty if is_method && count_usize == 1 => {
                if let (Value::Object(target), Value::String(key)) =
                    (&*stack_ptr.add(return_base), &*stack_ptr.add(arg_start))
                    && let Some(target_obj) = heap.object_ref(target)
                    && (target_obj.jit_flags & JIT_FLAG_NO_PROTO_IC) == 0
                {
                    let has = target_obj.contains_key(key);
                    std::ptr::read(stack_ptr.add(arg_start)).fast_drop();
                    std::ptr::write(stack_ptr.add(return_base), Value::Bool(has));
                    ctx.sp = stack_ptr.add(return_base + 1);
                    return true;
                }
            }
            Native::Date(super::dates::DateMethod::Now) => {
                let now = super::dates::time_clip((*ctx.rt).now_milliseconds());
                for i in return_base..sp_len {
                    drop_slot_fast(stack_ptr.add(i));
                }
                std::ptr::write(stack_ptr.add(return_base), Value::Number(now));
                ctx.sp = stack_ptr.add(return_base + 1);
                return true;
            }
            _ => {}
        }
        false
    }
}

#[cold]
#[inline(never)]
unsafe fn ascii_case_convert_small(bytes: &[u8], upper: bool) -> JsStr {
    let mut buf = std::mem::MaybeUninit::<[u8; 256]>::uninit();
    let ptr = buf.as_mut_ptr() as *mut u8;
    for (i, &b) in bytes.iter().enumerate() {
        let converted = if upper {
            b.to_ascii_uppercase()
        } else {
            b.to_ascii_lowercase()
        };
        unsafe { *ptr.add(i) = converted };
    }
    JsStr::new_ascii(unsafe {
        std::str::from_utf8_unchecked(std::slice::from_raw_parts(ptr, bytes.len()))
    })
}

#[cfg_attr(not(debug_assertions), inline(always))]
#[cfg_attr(debug_assertions, inline(never))]
unsafe fn try_fast_leaf_array(
    ctx: &mut JitCtx,
    heap: &Heap,
    method: super::arrays::ArrayMethod,
    call: LeafCall,
) -> bool {
    let LeafCall {
        count: count_usize,
        sp_len,
        arg_start,
        return_base,
        ..
    } = call;
    unsafe {
        let stack_ptr = ctx.stack_ptr;
        match method {
            super::arrays::ArrayMethod::Pop => {
                if let Value::Array(arr_h) = &*stack_ptr.add(return_base)
                    && let Some(array) = heap.array_mut(arr_h)
                    && array.is_plain_in((*ctx.rt).active_realm)
                    && (&*ctx.rt).array_protos_clean(heap)
                {
                    let value = array.values.pop().unwrap_or(Value::Undefined).filled();
                    for i in arg_start..sp_len {
                        drop_slot_fast(stack_ptr.add(i));
                    }
                    std::ptr::write(stack_ptr.add(return_base), value);
                    ctx.sp = stack_ptr.add(return_base + 1);
                    return true;
                }
            }
            super::arrays::ArrayMethod::Push => {
                if let Value::Array(arr_h) = &*stack_ptr.add(return_base)
                    && let Some(array) = heap.array_mut(arr_h)
                    && array.is_plain_in((*ctx.rt).active_realm)
                    && (&*ctx.rt).array_protos_clean(heap)
                    && array.values.len().saturating_add(count_usize) <= MAX_RUNTIME_ARRAY_LENGTH
                {
                    if count_usize > 1 {
                        array.values.reserve(count_usize);
                    }
                    for i in 0..count_usize {
                        array
                            .values
                            .push(std::ptr::read(stack_ptr.add(arg_start + i)));
                    }
                    let new_len = array.values.len();
                    std::ptr::write(stack_ptr.add(return_base), Value::Number(new_len as f64));
                    ctx.sp = stack_ptr.add(return_base + 1);
                    return true;
                }
            }
            super::arrays::ArrayMethod::IndexOf if count_usize == 1 => {
                if let Value::Array(arr_h) = &*stack_ptr.add(return_base)
                    && let Some(array) = heap.array_ref(arr_h)
                    && array.is_plain_in((*ctx.rt).active_realm)
                    && (&*ctx.rt).array_protos_clean(heap)
                {
                    let needle = &*stack_ptr.add(arg_start);
                    let mut found = -1.0;
                    for (i, val) in array.values.iter().enumerate() {
                        if !matches!(val, Value::Uninitialized) && values_equal(val, needle) {
                            found = i as f64;
                            break;
                        }
                    }
                    drop_slot_fast(stack_ptr.add(arg_start));
                    std::ptr::write(stack_ptr.add(return_base), Value::Number(found));
                    ctx.sp = stack_ptr.add(return_base + 1);
                    return true;
                }
            }
            super::arrays::ArrayMethod::Includes if count_usize == 1 => {
                if let Value::Array(arr_h) = &*stack_ptr.add(return_base)
                    && let Some(array) = heap.array_ref(arr_h)
                    && array.is_plain_in((*ctx.rt).active_realm)
                    && (&*ctx.rt).array_protos_clean(heap)
                {
                    let needle = &*stack_ptr.add(arg_start);
                    let mut found = false;
                    for val in &array.values {
                        let elem = if matches!(val, Value::Uninitialized) {
                            &Value::Undefined
                        } else {
                            val
                        };
                        if super::operations::same_value_zero(elem, needle) {
                            found = true;
                            break;
                        }
                    }
                    drop_slot_fast(stack_ptr.add(arg_start));
                    std::ptr::write(stack_ptr.add(return_base), Value::Bool(found));
                    ctx.sp = stack_ptr.add(return_base + 1);
                    return true;
                }
            }
            super::arrays::ArrayMethod::Slice if count_usize <= 2 => {
                if let Value::Array(arr_h) = &*stack_ptr.add(return_base)
                    && let Some(array) = heap.array_ref(arr_h)
                    && array.is_plain_in((*ctx.rt).active_realm)
                    && (&*ctx.rt).array_protos_clean(heap)
                    && heap
                        .object_ref(&(*ctx.rt).intrinsics.array_prototype)
                        .is_some_and(|p| p.array_constructor_intact(heap))
                {
                    let len = array.values.len();
                    let len_f = len as f64;
                    let start_opt = if count_usize == 0 {
                        Some(0.0)
                    } else {
                        match &*stack_ptr.add(arg_start) {
                            Value::Undefined => Some(0.0),
                            Value::Number(n) => Some(fast_trunc(*n)),
                            _ => None,
                        }
                    };
                    let end_opt = if count_usize < 2 {
                        Some(len_f)
                    } else {
                        match &*stack_ptr.add(arg_start + 1) {
                            Value::Undefined => Some(len_f),
                            Value::Number(n) => Some(fast_trunc(*n)),
                            _ => None,
                        }
                    };
                    if let (Some(raw_s), Some(raw_e)) = (start_opt, end_opt) {
                        let start = if raw_s < 0.0 {
                            (len_f + raw_s).max(0.0)
                        } else {
                            raw_s.min(len_f)
                        } as usize;
                        let end = if raw_e < 0.0 {
                            (len_f + raw_e).max(0.0)
                        } else {
                            raw_e.min(len_f)
                        } as usize;
                        if start >= end
                            || array.values[start..end]
                                .iter()
                                .all(|v| !matches!(v, Value::Uninitialized))
                        {
                            let picked = if start < end {
                                array.values[start..end].to_vec()
                            } else {
                                Vec::new()
                            };
                            std::ptr::write(
                                stack_ptr.add(return_base),
                                Value::Array(heap.alloc_array_fast(ArrayData::from(picked))),
                            );
                            ctx.sp = stack_ptr.add(return_base + 1);
                            return true;
                        }
                    }
                }
            }
            super::arrays::ArrayMethod::Concat => {
                let rt = &*ctx.rt;
                let protos_exact =
                    heap.object_ref(&rt.intrinsics.array_prototype)
                        .is_some_and(|p| {
                            p.shape_id == rt.intrinsics.array_proto_shape
                                && p.own_prototype().is_some_and(|proto| {
                                    ObjectHandle::ptr_eq(proto, &rt.intrinsics.object_prototype)
                                })
                                && p.array_constructor_intact(heap)
                        })
                        && heap
                            .object_ref(&rt.intrinsics.object_prototype)
                            .is_some_and(|o| {
                                o.shape_id == rt.intrinsics.object_proto_shape
                                    && o.own_prototype().is_none()
                            });
                if protos_exact && let Value::Array(recv_h) = &*stack_ptr.add(return_base) {
                    let mut total_len = heap.array_ref(recv_h).and_then(|recv| {
                        (recv.is_plain_in(rt.active_realm)
                            && recv
                                .values
                                .iter()
                                .all(|v| !matches!(v, Value::Uninitialized)))
                        .then_some(recv.values.len())
                    });
                    if let Some(ref mut len) = total_len {
                        let mut ok = true;
                        for i in 0..count_usize {
                            let add = match &*stack_ptr.add(arg_start + i) {
                                Value::Array(arr_h) => heap.array_ref(arr_h).and_then(|arr| {
                                    (arr.is_plain_in(rt.active_realm)
                                        && arr
                                            .values
                                            .iter()
                                            .all(|v| !matches!(v, Value::Uninitialized)))
                                    .then_some(arr.values.len())
                                }),
                                v if super::operations::is_primitive(v)
                                    && !matches!(v, Value::Uninitialized) =>
                                {
                                    Some(1)
                                }
                                _ => None,
                            };
                            match add.and_then(|n| len.checked_add(n)) {
                                Some(next) if next <= MAX_RUNTIME_ARRAY_LENGTH => *len = next,
                                _ => {
                                    ok = false;
                                    break;
                                }
                            }
                        }
                        if ok {
                            let mut result = Vec::with_capacity(*len);
                            if let Some(recv) = heap.array_ref(recv_h) {
                                result.extend(recv.values.iter().cloned());
                            }
                            for i in 0..count_usize {
                                let slot = stack_ptr.add(arg_start + i);
                                match &*slot {
                                    Value::Array(arr_h) => {
                                        if let Some(arr) = heap.array_ref(arr_h) {
                                            result.extend(arr.values.iter().cloned());
                                        }
                                    }
                                    _ => {
                                        // primitive arg is moved directly into result without cloning or dropping
                                        result.push(std::ptr::read(slot));
                                    }
                                }
                            }
                            std::ptr::write(
                                stack_ptr.add(return_base),
                                Value::Array(heap.alloc_array_fast(ArrayData::from(result))),
                            );
                            ctx.sp = stack_ptr.add(return_base + 1);
                            return true;
                        }
                    }
                }
            }
            super::arrays::ArrayMethod::Join if count_usize <= 1 => {
                if let Value::Array(arr_h) = &*stack_ptr.add(return_base)
                    && !(*ctx.rt)
                        .joining
                        .iter()
                        .any(|j| ArrayHandle::ptr_eq(j, arr_h))
                    && let Some(array) = heap.array_ref(arr_h)
                    && array.is_plain_in((*ctx.rt).active_realm)
                    && (&*ctx.rt).array_protos_clean(heap)
                {
                    let sep_opt: Option<std::borrow::Cow<'_, str>> = if count_usize == 0 {
                        Some(std::borrow::Cow::Borrowed(","))
                    } else {
                        match &*stack_ptr.add(arg_start) {
                            Value::Undefined => Some(std::borrow::Cow::Borrowed(",")),
                            Value::Null => Some(std::borrow::Cow::Borrowed("null")),
                            Value::Bool(b) => Some(std::borrow::Cow::Borrowed(if *b {
                                "true"
                            } else {
                                "false"
                            })),
                            Value::Number(n) => Some(std::borrow::Cow::Owned(
                                super::operations::number_to_string(*n),
                            )),
                            Value::String(s) => Some(std::borrow::Cow::Borrowed(s.as_str())),
                            _ => None,
                        }
                    };
                    if let Some(sep) = sep_opt {
                        let all_simple = array.values.iter().all(|v| {
                            matches!(
                                v,
                                Value::Undefined
                                    | Value::Null
                                    | Value::Uninitialized
                                    | Value::Bool(_)
                                    | Value::Number(_)
                                    | Value::String(_)
                            )
                        });
                        if all_simple {
                            let sep_ref: &str = &sep;
                            let mut out = String::new();
                            for (i, val) in array.values.iter().enumerate() {
                                if i > 0 {
                                    out.push_str(sep_ref);
                                }
                                match val {
                                    Value::Undefined | Value::Null | Value::Uninitialized => {}
                                    Value::Bool(b) => {
                                        out.push_str(if *b { "true" } else { "false" })
                                    }
                                    Value::Number(n) => {
                                        out.push_str(&super::operations::number_to_string(*n))
                                    }
                                    Value::String(s) => out.push_str(s.as_str()),
                                    _ => unreachable!(),
                                }
                            }
                            let joined = JsStr::new(&out);
                            if count_usize >= 1 {
                                drop_slot_fast(stack_ptr.add(arg_start));
                            }
                            std::ptr::write(stack_ptr.add(return_base), Value::String(joined));
                            ctx.sp = stack_ptr.add(return_base + 1);
                            return true;
                        }
                    }
                }
            }
            m @ (super::arrays::ArrayMethod::ForEach
            | super::arrays::ArrayMethod::Map
            | super::arrays::ArrayMethod::Filter
            | super::arrays::ArrayMethod::Some
            | super::arrays::ArrayMethod::Every
            | super::arrays::ArrayMethod::Find
            | super::arrays::ArrayMethod::FindIndex
            | super::arrays::ArrayMethod::FlatMap)
                if count_usize >= 1 =>
            {
                if let Value::Array(arr_h) = &*stack_ptr.add(return_base)
                    && let Some(array) = heap.array_ref(arr_h)
                    && array.values.is_empty()
                    && !array.is_sparse()
                {
                    let cb_ok = match &*stack_ptr.add(arg_start) {
                        Value::Object(cb_h) => heap.object_ref(cb_h).is_some_and(|o| {
                            matches!(
                                o.class,
                                ObjectClass::Function(_)
                                    | ObjectClass::Native(_)
                                    | ObjectClass::Bound(_)
                            )
                        }),
                        Value::Builtin(_) => true,
                        _ => false,
                    };
                    if cb_ok {
                        let result = match m {
                            super::arrays::ArrayMethod::Map
                            | super::arrays::ArrayMethod::Filter
                            | super::arrays::ArrayMethod::FlatMap => {
                                if array.is_plain_in((*ctx.rt).active_realm)
                                    && heap
                                        .object_ref(&(*ctx.rt).intrinsics.array_prototype)
                                        .is_some_and(|p| p.array_constructor_intact(heap))
                                {
                                    Some(Value::Array(
                                        heap.alloc_array_fast(ArrayData::from(Vec::new())),
                                    ))
                                } else {
                                    None
                                }
                            }
                            super::arrays::ArrayMethod::Some => Some(Value::Bool(false)),
                            super::arrays::ArrayMethod::Every => Some(Value::Bool(true)),
                            super::arrays::ArrayMethod::FindIndex => Some(Value::Number(-1.0)),
                            _ => Some(Value::Undefined),
                        };
                        if let Some(res) = result {
                            for i in arg_start..sp_len {
                                drop_slot_fast(stack_ptr.add(i));
                            }
                            std::ptr::write(stack_ptr.add(return_base), res);
                            ctx.sp = stack_ptr.add(return_base + 1);
                            return true;
                        }
                    }
                }
            }
            _ => {}
        }
        false
    }
}

#[cfg_attr(not(debug_assertions), inline(always))]
#[cfg_attr(debug_assertions, inline(never))]
unsafe fn try_fast_leaf_collection(
    ctx: &mut JitCtx,
    heap: &Heap,
    col_m: super::collections::CollectionMethod,
    call: LeafCall,
) -> bool {
    let LeafCall {
        count: count_usize,
        sp_len,
        arg_start,
        return_base,
        ..
    } = call;
    use super::collections::{CollectionKind as CK, CollectionMethod as CM};
    if count_usize > 2 {
        return false;
    }
    unsafe {
        let stack_ptr = ctx.stack_ptr;
        if let Value::Object(recv_h) = &*stack_ptr.add(return_base)
            && let Some(recv_obj) = heap.object_ref(recv_h)
        {
            let col_opt = match (&recv_obj.class, col_m) {
                (
                    ObjectClass::Map(col),
                    CM::Get(CK::Map)
                    | CM::Has(CK::Map)
                    | CM::Set(CK::Map)
                    | CM::Delete(CK::Map)
                    | CM::Clear(CK::Map)
                    | CM::Size(CK::Map),
                )
                | (
                    ObjectClass::Set(col),
                    CM::Has(CK::Set)
                    | CM::Add(CK::Set)
                    | CM::Delete(CK::Set)
                    | CM::Clear(CK::Set)
                    | CM::Size(CK::Set),
                ) => Some(col),
                _ => None,
            };
            if let Some(col) = col_opt {
                match col_m {
                    CM::Get(_) => {
                        if let Ok(map) = col.try_borrow() {
                            let res = if count_usize == 0 {
                                map.get(&Value::Undefined)
                            } else {
                                map.get(&*stack_ptr.add(arg_start))
                            }
                            .unwrap_or(Value::Undefined);
                            drop(map);
                            for i in arg_start..sp_len {
                                drop_slot_fast(stack_ptr.add(i));
                            }
                            std::ptr::write(stack_ptr.add(return_base), res);
                            ctx.sp = stack_ptr.add(return_base + 1);
                            return true;
                        }
                    }
                    CM::Has(_) => {
                        if let Ok(map) = col.try_borrow() {
                            let has = if count_usize == 0 {
                                map.has(&Value::Undefined)
                            } else {
                                map.has(&*stack_ptr.add(arg_start))
                            };
                            drop(map);
                            for i in arg_start..sp_len {
                                drop_slot_fast(stack_ptr.add(i));
                            }
                            std::ptr::write(stack_ptr.add(return_base), Value::Bool(has));
                            ctx.sp = stack_ptr.add(return_base + 1);
                            return true;
                        }
                    }
                    CM::Size(_) => {
                        if let Ok(map) = col.try_borrow() {
                            let len = map.len() as f64;
                            drop(map);
                            for i in arg_start..sp_len {
                                drop_slot_fast(stack_ptr.add(i));
                            }
                            std::ptr::write(stack_ptr.add(return_base), Value::Number(len));
                            ctx.sp = stack_ptr.add(return_base + 1);
                            return true;
                        }
                    }
                    CM::Delete(_) => {
                        if let Ok(mut map) = col.try_borrow_mut() {
                            let deleted = if count_usize == 0 {
                                map.delete(&Value::Undefined)
                            } else {
                                map.delete(&*stack_ptr.add(arg_start))
                            };
                            drop(map);
                            for i in arg_start..sp_len {
                                drop_slot_fast(stack_ptr.add(i));
                            }
                            std::ptr::write(stack_ptr.add(return_base), Value::Bool(deleted));
                            ctx.sp = stack_ptr.add(return_base + 1);
                            return true;
                        }
                    }
                    CM::Clear(_) => {
                        if let Ok(mut map) = col.try_borrow_mut() {
                            map.clear();
                            drop(map);
                            for i in arg_start..sp_len {
                                drop_slot_fast(stack_ptr.add(i));
                            }
                            std::ptr::write(stack_ptr.add(return_base), Value::Undefined);
                            ctx.sp = stack_ptr.add(return_base + 1);
                            return true;
                        }
                    }
                    CM::Set(_) | CM::Add(_) => {
                        if let Ok(mut map) = col.try_borrow_mut()
                            && map.len() < MAX_RUNTIME_ARRAY_LENGTH
                        {
                            let key = if count_usize >= 1 {
                                std::ptr::read(stack_ptr.add(arg_start))
                            } else {
                                Value::Undefined
                            };
                            let val = if matches!(col_m, CM::Set(_)) && count_usize >= 2 {
                                std::ptr::read(stack_ptr.add(arg_start + 1))
                            } else {
                                if count_usize >= 2 {
                                    std::ptr::read(stack_ptr.add(arg_start + 1)).fast_drop();
                                }
                                Value::Undefined
                            };
                            map.set(key, val);
                            drop(map);
                            // return_base already holds Copy receiver this
                            ctx.sp = stack_ptr.add(return_base + 1);
                            return true;
                        }
                    }
                    _ => {}
                }
            }
        }
        false
    }
}

#[cfg_attr(not(debug_assertions), inline(always))]
#[cfg_attr(debug_assertions, inline(never))]
unsafe fn try_fast_leaf_string(
    ctx: &mut JitCtx,
    method: super::strings::StringMethod,
    call: LeafCall,
) -> bool {
    let LeafCall {
        count: count_usize,
        sp_len,
        callee_at,
        arg_start,
        return_base,
        ..
    } = call;
    unsafe {
        let stack_ptr = ctx.stack_ptr;
        match method {
            super::strings::StringMethod::Slice if count_usize <= 2 => {
                if let Value::String(text) = &*stack_ptr.add(return_base)
                    && text.is_ascii_fast()
                {
                    let len = text.len() as f64;
                    let start_opt = if count_usize == 0 {
                        Some(0.0)
                    } else {
                        match &*stack_ptr.add(arg_start) {
                            Value::Undefined => Some(0.0),
                            Value::Number(n) => Some(fast_trunc(*n)),
                            _ => None,
                        }
                    };
                    let end_opt = if count_usize < 2 {
                        Some(len)
                    } else {
                        match &*stack_ptr.add(arg_start + 1) {
                            Value::Undefined => Some(len),
                            Value::Number(n) => Some(fast_trunc(*n)),
                            _ => None,
                        }
                    };
                    if let (Some(raw_s), Some(raw_e)) = (start_opt, end_opt) {
                        let s = if raw_s < 0.0 {
                            (len + raw_s).max(0.0)
                        } else {
                            raw_s.min(len)
                        } as usize;
                        let e = if raw_e < 0.0 {
                            (len + raw_e).max(0.0)
                        } else {
                            raw_e.min(len)
                        } as usize;
                        if s == 0 && e == text.len() {
                            ctx.sp = stack_ptr.add(return_base + 1);
                            return true;
                        }
                        let res = if e <= s {
                            JsStr::new_ascii("")
                        } else {
                            JsStr::new_ascii(&text[s..e])
                        };
                        std::ptr::read(stack_ptr.add(return_base)).fast_drop();
                        std::ptr::write(stack_ptr.add(return_base), Value::String(res));
                        ctx.sp = stack_ptr.add(return_base + 1);
                        return true;
                    }
                }
            }
            super::strings::StringMethod::Substring if count_usize <= 2 => {
                if let Value::String(text) = &*stack_ptr.add(return_base)
                    && text.is_ascii_fast()
                {
                    let len = text.len() as f64;
                    let start_opt = if count_usize == 0 {
                        Some(0.0)
                    } else {
                        match &*stack_ptr.add(arg_start) {
                            Value::Undefined => Some(0.0),
                            Value::Number(n) => Some(fast_trunc(*n)),
                            _ => None,
                        }
                    };
                    let end_opt = if count_usize < 2 {
                        Some(len)
                    } else {
                        match &*stack_ptr.add(arg_start + 1) {
                            Value::Undefined => Some(len),
                            Value::Number(n) => Some(fast_trunc(*n)),
                            _ => None,
                        }
                    };
                    if let (Some(raw_s), Some(raw_e)) = (start_opt, end_opt) {
                        let s = raw_s.clamp(0.0, len) as usize;
                        let e = raw_e.clamp(0.0, len) as usize;
                        let (lo, hi) = if s <= e { (s, e) } else { (e, s) };
                        if lo == 0 && hi == text.len() {
                            ctx.sp = stack_ptr.add(return_base + 1);
                            return true;
                        }
                        let res = if lo == hi {
                            JsStr::new_ascii("")
                        } else {
                            JsStr::new_ascii(&text[lo..hi])
                        };
                        std::ptr::read(stack_ptr.add(return_base)).fast_drop();
                        std::ptr::write(stack_ptr.add(return_base), Value::String(res));
                        ctx.sp = stack_ptr.add(return_base + 1);
                        return true;
                    }
                }
            }
            method @ (super::strings::StringMethod::CharCodeAt
            | super::strings::StringMethod::CodePointAt)
                if count_usize <= 1 =>
            {
                if let Value::String(text) = &*stack_ptr.add(return_base) {
                    let idx_opt = if count_usize == 0 {
                        Some(0.0)
                    } else {
                        match &*stack_ptr.add(arg_start) {
                            Value::Undefined => Some(0.0),
                            Value::Number(n) => Some(fast_trunc(*n)),
                            _ => None,
                        }
                    };
                    if let Some(idx) = idx_opt {
                        let point = matches!(method, super::strings::StringMethod::CodePointAt);
                        let missing = if point {
                            Value::Undefined
                        } else {
                            Value::Number(f64::NAN)
                        };
                        let result = if idx < 0.0 || idx >= text.len() as f64 {
                            // UTF-16 length is <= UTF-8 byte length so idx >= text.len() is always out of range
                            missing
                        } else if text.is_ascii_fast() {
                            Value::Number(f64::from(text.as_bytes()[idx as usize]))
                        } else {
                            let units = text.utf16_shared();
                            let index = idx as usize;
                            match units.get(index) {
                                None => missing,
                                Some(&unit)
                                    if point
                                        && (0xd800..0xdc00).contains(&unit)
                                        && units
                                            .get(index + 1)
                                            .is_some_and(|low| (0xdc00..0xe000).contains(low)) =>
                                {
                                    let low = units[index + 1];
                                    Value::Number(f64::from(
                                        0x10000
                                            + ((u32::from(unit) - 0xd800) << 10)
                                            + (u32::from(low) - 0xdc00),
                                    ))
                                }
                                Some(&unit) => Value::Number(f64::from(unit)),
                            }
                        };
                        std::ptr::read(stack_ptr.add(return_base)).fast_drop();
                        std::ptr::write(stack_ptr.add(return_base), result);
                        ctx.sp = stack_ptr.add(return_base + 1);
                        return true;
                    }
                }
            }
            super::strings::StringMethod::LocaleCompare if count_usize <= 1 => {
                return leaf_string_locale_compare(ctx, count_usize, call);
            }
            super::strings::StringMethod::CharAt if count_usize <= 1 => {
                if let Value::String(text) = &*stack_ptr.add(return_base) {
                    let idx_opt = if count_usize == 0 {
                        Some(0.0)
                    } else {
                        match &*stack_ptr.add(arg_start) {
                            Value::Undefined => Some(0.0),
                            Value::Number(n) => Some(fast_trunc(*n)),
                            _ => None,
                        }
                    };
                    if let Some(idx) = idx_opt {
                        let ch_opt = if idx < 0.0 || idx >= text.len() as f64 {
                            Some(JsStr::new_ascii(""))
                        } else if idx == 0.0 && text.as_bytes()[0] < 0x80 {
                            Some(JsStr::new_ascii(&text[..1]))
                        } else if text.is_ascii_fast() {
                            let i = idx as usize;
                            Some(JsStr::new_ascii(&text[i..i + 1]))
                        } else {
                            None
                        };
                        if let Some(ch) = ch_opt {
                            std::ptr::read(stack_ptr.add(return_base)).fast_drop();
                            std::ptr::write(stack_ptr.add(return_base), Value::String(ch));
                            ctx.sp = stack_ptr.add(return_base + 1);
                            return true;
                        }
                    }
                }
            }
            super::strings::StringMethod::Trim => {
                if let Value::String(text) = &*stack_ptr.add(return_base)
                    && text.is_ascii_fast()
                {
                    let bytes = text.as_bytes();
                    let is_ws = |b: u8| b == b' ' || (0x09..=0x0d).contains(&b);
                    let mut start = 0usize;
                    while start < bytes.len() && is_ws(bytes[start]) {
                        start += 1;
                    }
                    let mut end = bytes.len();
                    while end > start && is_ws(bytes[end - 1]) {
                        end -= 1;
                    }
                    if start == 0 && end == bytes.len() {
                        for i in callee_at..sp_len {
                            drop_slot_fast(stack_ptr.add(i));
                        }
                        ctx.sp = stack_ptr.add(return_base + 1);
                        return true;
                    }
                    let trimmed = if start == end {
                        JsStr::new_ascii("")
                    } else {
                        JsStr::new_ascii(&text[start..end])
                    };
                    for i in return_base..sp_len {
                        drop_slot_fast(stack_ptr.add(i));
                    }
                    std::ptr::write(stack_ptr.add(return_base), Value::String(trimmed));
                    ctx.sp = stack_ptr.add(return_base + 1);
                    return true;
                }
            }
            super::strings::StringMethod::ToUpperCase => {
                if let Value::String(text) = &*stack_ptr.add(return_base)
                    && text.is_ascii_fast()
                {
                    let bytes = text.as_bytes();
                    if !bytes.iter().any(u8::is_ascii_lowercase) {
                        for i in callee_at..sp_len {
                            drop_slot_fast(stack_ptr.add(i));
                        }
                        ctx.sp = stack_ptr.add(return_base + 1);
                        return true;
                    } else if bytes.len() <= 256 {
                        let upper = ascii_case_convert_small(bytes, true);
                        for i in return_base..sp_len {
                            drop_slot_fast(stack_ptr.add(i));
                        }
                        std::ptr::write(stack_ptr.add(return_base), Value::String(upper));
                        ctx.sp = stack_ptr.add(return_base + 1);
                        return true;
                    }
                }
            }
            super::strings::StringMethod::ToLowerCase => {
                if let Value::String(text) = &*stack_ptr.add(return_base)
                    && text.is_ascii_fast()
                {
                    let bytes = text.as_bytes();
                    if !bytes.iter().any(u8::is_ascii_uppercase) {
                        for i in callee_at..sp_len {
                            drop_slot_fast(stack_ptr.add(i));
                        }
                        ctx.sp = stack_ptr.add(return_base + 1);
                        return true;
                    } else if bytes.len() <= 256 {
                        let lowered = ascii_case_convert_small(bytes, false);
                        for i in return_base..sp_len {
                            drop_slot_fast(stack_ptr.add(i));
                        }
                        std::ptr::write(stack_ptr.add(return_base), Value::String(lowered));
                        ctx.sp = stack_ptr.add(return_base + 1);
                        return true;
                    }
                }
            }
            sm @ (super::strings::StringMethod::Includes
            | super::strings::StringMethod::StartsWith
            | super::strings::StringMethod::EndsWith
            | super::strings::StringMethod::IndexOf)
                if count_usize == 1 =>
            {
                if let Value::String(text) = &*stack_ptr.add(return_base)
                    && let Value::String(needle) = &*stack_ptr.add(arg_start)
                    && (!matches!(sm, super::strings::StringMethod::IndexOf)
                        || (text.is_ascii_fast() && needle.is_ascii_fast()))
                {
                    let out = match sm {
                        super::strings::StringMethod::Includes => {
                            let found = if needle.len() == 1 {
                                text.as_bytes().contains(&needle.as_bytes()[0])
                            } else {
                                text.contains(needle.as_str())
                            };
                            Value::Bool(found)
                        }
                        super::strings::StringMethod::StartsWith => {
                            Value::Bool(text.starts_with(needle.as_str()))
                        }
                        super::strings::StringMethod::EndsWith => {
                            Value::Bool(text.ends_with(needle.as_str()))
                        }
                        super::strings::StringMethod::IndexOf => {
                            let pos = if needle.len() == 1 {
                                let b = needle.as_bytes()[0];
                                text.as_bytes().iter().position(|&c| c == b)
                            } else {
                                text.find(needle.as_str())
                            };
                            Value::Number(pos.map_or(-1.0, |i| i as f64))
                        }
                        _ => unreachable!(),
                    };
                    std::ptr::read(stack_ptr.add(arg_start)).fast_drop();
                    std::ptr::read(stack_ptr.add(return_base)).fast_drop();
                    std::ptr::write(stack_ptr.add(return_base), out);
                    ctx.sp = stack_ptr.add(return_base + 1);
                    return true;
                }
            }
            _ => {}
        }
        false
    }
}

#[cfg_attr(not(debug_assertions), inline(always))]
#[cfg_attr(debug_assertions, inline(never))]
unsafe fn try_fast_leaf_dom(
    ctx: &mut JitCtx,
    member: super::interfaces::DomMember,
    call: LeafCall,
) -> bool {
    let LeafCall {
        count: count_usize,
        arg_start,
        return_base,
        ..
    } = call;
    unsafe {
        if count_usize > 4 || (*ctx.rt).has_custom_elements() || !member.is_hot() {
            return false;
        }
        let stack_ptr = ctx.stack_ptr;
        let this_ref = &*stack_ptr.add(return_base);
        if !matches!(this_ref, Value::Element(_) | Value::Document) {
            return false;
        }
        let args_slice = std::slice::from_raw_parts(stack_ptr.add(arg_start), count_usize);
        let Some(value) = (*ctx.rt).call_dom_leaf_hot(member, this_ref, args_slice) else {
            return false;
        };
        for i in 0..count_usize {
            drop_slot_fast(stack_ptr.add(arg_start + i));
        }
        drop_slot_fast(stack_ptr.add(return_base));
        std::ptr::write(stack_ptr.add(return_base), value);
        ctx.sp = stack_ptr.add(return_base + 1);
        true
    }
}

#[inline(always)]
unsafe fn prep_leaf_call(ctx: &JitCtx, count: u32, is_method: bool) -> Option<LeafCall> {
    let count_usize = count as usize;
    let sp_len = (ctx.sp as usize - ctx.stack_ptr as usize) / std::mem::size_of::<Value>();
    if sp_len < count_usize + 1 + usize::from(is_method) {
        return None;
    }
    let arg_start = sp_len - count_usize;
    let callee_at = arg_start - 1;
    let return_base = callee_at - usize::from(is_method);
    Some(LeafCall {
        count: count_usize,
        is_method,
        sp_len,
        arg_start,
        callee_at,
        return_base,
    })
}

#[cold]
#[inline(never)]
unsafe fn leaf_string_locale_compare(ctx: &mut JitCtx, count_usize: usize, call: LeafCall) -> bool {
    unsafe {
        let stack_ptr = ctx.stack_ptr;
        if let Value::String(text) = &*stack_ptr.add(call.return_base) {
            let other_opt = if count_usize == 0 {
                Some("undefined")
            } else if let Value::String(other) = &*stack_ptr.add(call.arg_start) {
                Some(other.as_str())
            } else {
                None
            };
            if let Some(other) = other_opt {
                let collation = (*ctx.rt).collation();
                let order = collation.compare(text, other, collation.defaults());
                let num = f64::from(order as i8);
                for i in call.return_base..call.sp_len {
                    drop_slot_fast(stack_ptr.add(i));
                }
                std::ptr::write(stack_ptr.add(call.return_base), Value::Number(num));
                ctx.sp = stack_ptr.add(call.return_base + 1);
                return true;
            }
        }
        false
    }
}

#[inline(never)]
unsafe fn try_fast_leaf_object_assign(ctx: &mut JitCtx, heap: &Heap, call: LeafCall) -> bool {
    unsafe {
        let LeafCall {
            count: count_usize,
            is_method,
            sp_len,
            arg_start,
            return_base,
            ..
        } = call;
        if !is_method || !(2..=5).contains(&count_usize) {
            return false;
        }
        let stack_ptr = ctx.stack_ptr;
        let Value::Object(target_h) = &*stack_ptr.add(arg_start) else {
            return false;
        };
        let sources = std::slice::from_raw_parts(stack_ptr.add(arg_start + 1), count_usize - 1);
        let rt = &*ctx.rt;
        if rt.try_object_assign_plain(heap, target_h, sources) != sources.len() {
            return false;
        }
        let out = std::ptr::read(stack_ptr.add(arg_start));
        drop_slot_fast(stack_ptr.add(return_base));
        for i in (arg_start + 1)..sp_len {
            drop_slot_fast(stack_ptr.add(i));
        }
        std::ptr::write(stack_ptr.add(return_base), out);
        ctx.sp = stack_ptr.add(return_base + 1);
        true
    }
}

#[inline(never)]
unsafe fn try_fast_leaf_string_regexp(
    ctx: &mut JitCtx,
    heap: &Heap,
    method: super::strings::StringMethod,
    call: LeafCall,
) -> bool {
    use super::regexp::RegExpMethod as RM;
    use super::strings::StringMethod as SM;
    unsafe {
        let LeafCall {
            count: count_usize,
            sp_len,
            arg_start,
            return_base,
            ..
        } = call;
        let stack_ptr = ctx.stack_ptr;
        let Value::String(text) = &*stack_ptr.add(return_base) else {
            return false;
        };
        let rt = &mut *ctx.rt;
        let out: Option<Value> = match method {
            SM::Replace if count_usize == 2 => {
                let rep_val = &*stack_ptr.add(arg_start + 1);
                let rep_prim = match rep_val {
                    Value::String(s) => Some(s.clone()),
                    Value::Undefined => Some(JsStr::new_ascii("undefined")),
                    Value::Null => Some(JsStr::new_ascii("null")),
                    Value::Bool(b) => Some(JsStr::new_ascii(if *b { "true" } else { "false" })),
                    Value::Number(n) => Some(JsStr::new(&super::operations::number_to_string(*n))),
                    _ => None,
                };
                if let Some(rep_str) = rep_prim {
                    match &*stack_ptr.add(arg_start) {
                        Value::String(needle) => {
                            ScriptRuntime::try_string_replace_text(method, text, needle, &rep_str)
                                .map(Value::String)
                        }
                        pat @ Value::Object(pat_h)
                            if rt.plain_regexp_data(heap, pat).is_some()
                                && rt.regexp_proto_slot_intact(heap, 5, RM::Replace)
                                && rt.regexp_flags_and_exec_intact(heap)
                                && heap
                                    .object_ref(pat_h)
                                    .and_then(|o| o.plain_writable_last_index())
                                    .is_some() =>
                        {
                            let subj = Value::String(text.clone());
                            let rep_v = Value::String(rep_str);
                            rt.call_regexp_replace_slice(pat, &subj, &rep_v).ok()
                        }
                        _ => None,
                    }
                } else {
                    None
                }
            }
            SM::Search if count_usize == 1 => {
                let pat = &*stack_ptr.add(arg_start);
                if matches!(pat, Value::Object(_))
                    && rt.regexp_proto_slot_intact(heap, 6, RM::Search)
                {
                    rt.regexp_search_str(heap, pat, text).ok().flatten()
                } else {
                    None
                }
            }
            SM::Match if count_usize == 1 => {
                let pat = &*stack_ptr.add(arg_start);
                if let Value::Object(pat_h) = pat
                    && let Some(data) = rt.plain_regexp_data(heap, pat)
                    && !data.regex.flags.sticky
                    && rt.regexp_proto_slot_intact(heap, 3, RM::Match)
                    && heap
                        .object_ref(pat_h)
                        .and_then(|o| o.plain_writable_last_index())
                        .is_some()
                {
                    rt.regexp_match_str(heap, pat, text).ok().flatten()
                } else {
                    None
                }
            }
            SM::Split if count_usize <= 2 => {
                let limit_opt = match count_usize {
                    0 | 1 => Some(u32::MAX as usize),
                    2 => match &*stack_ptr.add(arg_start + 1) {
                        Value::Undefined => Some(u32::MAX as usize),
                        Value::Number(n) if n.is_finite() => {
                            Some(super::operations::to_uint32_number(*n) as usize)
                        }
                        _ => None,
                    },
                    _ => None,
                };
                if let Some(limit) = limit_opt {
                    if limit == 0
                        && (count_usize == 0
                            || matches!(
                                &*stack_ptr.add(arg_start),
                                Value::Undefined | Value::String(_)
                            ))
                    {
                        Some(Value::Array(
                            heap.alloc_array_fast(ArrayData::from(Vec::new())),
                        ))
                    } else if count_usize == 0
                        || matches!(&*stack_ptr.add(arg_start), Value::Undefined)
                    {
                        Some(Value::Array(heap.alloc_array_fast(ArrayData::from(vec![
                            Value::String(text.clone()),
                        ]))))
                    } else if let Value::String(sep_str) = &*stack_ptr.add(arg_start) {
                        if text.is_ascii() && sep_str.is_ascii() {
                            let parts = ScriptRuntime::split_ascii_parts(text, sep_str, limit);
                            Some(Value::Array(heap.alloc_array_fast(ArrayData::from(parts))))
                        } else {
                            None
                        }
                    } else if let Some(data) =
                        rt.intrinsic_regexp_split(heap, &*stack_ptr.add(arg_start))
                    {
                        rt.regexp_split_str_fast(heap, &data, text, limit).ok()
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
            _ => None,
        };
        let Some(result) = out else {
            return false;
        };
        for i in return_base..sp_len {
            drop_slot_fast(stack_ptr.add(i));
        }
        std::ptr::write(stack_ptr.add(return_base), result);
        ctx.sp = stack_ptr.add(return_base + 1);
        true
    }
}

#[inline(never)]
extern "sysv64-unwind" fn leaf_call_object_assign(
    ctx: *mut JitCtx,
    count: u32,
    method: u32,
    _native_ptr: *const Native,
) -> u32 {
    unsafe {
        if method == 0 {
            return 0;
        }
        let ctx = &mut *ctx;
        let Some(call) = prep_leaf_call(ctx, count, true) else {
            return 0;
        };
        let heap = &*ctx.heap;
        u32::from(try_fast_leaf_object_assign(ctx, heap, call))
    }
}

#[inline(never)]
extern "sysv64-unwind" fn leaf_call_string_regexp(
    ctx: *mut JitCtx,
    count: u32,
    method: u32,
    native_ptr: *const Native,
) -> u32 {
    unsafe {
        if method == 0 {
            return 0;
        }
        let ctx = &mut *ctx;
        let Some(call) = prep_leaf_call(ctx, count, true) else {
            return 0;
        };
        let Native::String(str_m) = &*native_ptr else {
            return 0;
        };
        let heap = &*ctx.heap;
        u32::from(try_fast_leaf_string_regexp(ctx, heap, *str_m, call))
    }
}

#[inline(never)]
extern "sysv64-unwind" fn leaf_call_object_math(
    ctx: *mut JitCtx,
    count: u32,
    method: u32,
    native_ptr: *const Native,
) -> u32 {
    unsafe {
        let ctx = &mut *ctx;
        let Some(call) = prep_leaf_call(ctx, count, method != 0) else {
            return 0;
        };
        let heap = &*ctx.heap;
        u32::from(try_fast_leaf_object_math(ctx, heap, &*native_ptr, call))
    }
}

#[inline(never)]
extern "sysv64-unwind" fn leaf_call_array(
    ctx: *mut JitCtx,
    count: u32,
    method: u32,
    native_ptr: *const Native,
) -> u32 {
    unsafe {
        if method == 0 {
            return 0;
        }
        let ctx = &mut *ctx;
        let Some(call) = prep_leaf_call(ctx, count, true) else {
            return 0;
        };
        let Native::Array(arr_m) = &*native_ptr else {
            return 0;
        };
        let heap = &*ctx.heap;
        u32::from(try_fast_leaf_array(ctx, heap, *arr_m, call))
    }
}

#[inline(never)]
extern "sysv64-unwind" fn leaf_call_collection(
    ctx: *mut JitCtx,
    count: u32,
    method: u32,
    native_ptr: *const Native,
) -> u32 {
    unsafe {
        if method == 0 {
            return 0;
        }
        let ctx = &mut *ctx;
        let Some(call) = prep_leaf_call(ctx, count, true) else {
            return 0;
        };
        let Native::Collection(col_m) = &*native_ptr else {
            return 0;
        };
        let heap = &*ctx.heap;
        u32::from(try_fast_leaf_collection(ctx, heap, *col_m, call))
    }
}

#[inline(never)]
extern "sysv64-unwind" fn leaf_call_string(
    ctx: *mut JitCtx,
    count: u32,
    method: u32,
    native_ptr: *const Native,
) -> u32 {
    unsafe {
        if method == 0 {
            return 0;
        }
        let ctx = &mut *ctx;
        let Some(call) = prep_leaf_call(ctx, count, true) else {
            return 0;
        };
        let Native::String(str_m) = &*native_ptr else {
            return 0;
        };
        u32::from(try_fast_leaf_string(ctx, *str_m, call))
    }
}

#[inline(never)]
extern "sysv64-unwind" fn leaf_call_dom(
    ctx: *mut JitCtx,
    count: u32,
    method: u32,
    native_ptr: *const Native,
) -> u32 {
    unsafe {
        if method == 0 {
            return 0;
        }
        let ctx = &mut *ctx;
        let Some(call) = prep_leaf_call(ctx, count, true) else {
            return 0;
        };
        let Native::Dom(member) = &*native_ptr else {
            return 0;
        };
        u32::from(try_fast_leaf_dom(ctx, *member, call))
    }
}

extern "sysv64-unwind" fn helper_rem_f64(a: f64, b: f64) -> f64 {
    a % b
}

#[inline]
fn specialized_leaf_target(native: &Native, is_method: bool) -> Option<*const u8> {
    use super::arrays::ArrayMethod as AM;
    use super::collections::CollectionMethod as CM;
    use super::strings::StringMethod as SM;
    match native {
        Native::ArrayIsArray
        | Native::ObjectGetOwnPropertyNames
        | Native::ObjectKeys
        | Native::ObjectValues
        | Native::ObjectEntries
        | Native::ObjectCreate
        | Native::ObjectDefineProperty
        | Native::ObjectGetOwnPropertyDescriptor
        | Native::ObjectHasOwn
        | Native::ObjectGetPrototypeOf
        | Native::Math(_)
        | Native::FunctionBind
        | Native::ObjectHasOwnProperty
        | Native::Date(super::dates::DateMethod::Now) => {
            Some(leaf_call_object_math as *const () as *const u8)
        }
        Native::ObjectAssign if is_method => {
            Some(leaf_call_object_assign as *const () as *const u8)
        }
        Native::Array(
            AM::Pop
            | AM::Push
            | AM::IndexOf
            | AM::Includes
            | AM::Join
            | AM::Slice
            | AM::Concat
            | AM::ForEach
            | AM::Map
            | AM::Filter
            | AM::Some
            | AM::Every
            | AM::Find
            | AM::FindIndex
            | AM::FlatMap,
        ) if is_method => Some(leaf_call_array as *const () as *const u8),
        Native::Collection(
            CM::Get(_)
            | CM::Has(_)
            | CM::Set(_)
            | CM::Add(_)
            | CM::Delete(_)
            | CM::Clear(_)
            | CM::Size(_),
        ) if is_method => Some(leaf_call_collection as *const () as *const u8),
        Native::String(
            SM::Slice
            | SM::Substring
            | SM::CharCodeAt
            | SM::CodePointAt
            | SM::CharAt
            | SM::Trim
            | SM::LocaleCompare
            | SM::ToLowerCase
            | SM::ToUpperCase
            | SM::Includes
            | SM::StartsWith
            | SM::EndsWith
            | SM::IndexOf,
        ) if is_method => Some(leaf_call_string as *const () as *const u8),
        Native::String(SM::Match | SM::Search | SM::Replace | SM::Split) if is_method => {
            Some(leaf_call_string_regexp as *const () as *const u8)
        }
        Native::Dom(member) if is_method && member.is_hot() => {
            Some(leaf_call_dom as *const () as *const u8)
        }
        _ => None,
    }
}

#[inline(never)]
unsafe fn try_fast_leaf_native(
    ctx: &mut JitCtx,
    heap: &Heap,
    count_usize: usize,
    is_method: bool,
    resolved_native: *const Native,
) -> bool {
    unsafe {
        let sp_len = (ctx.sp as usize - ctx.stack_ptr as usize) / std::mem::size_of::<Value>();
        if sp_len < count_usize + 1 + usize::from(is_method) {
            return false;
        }
        let arg_start = sp_len - count_usize;
        let callee_at = arg_start - 1;
        let return_base = callee_at - usize::from(is_method);
        let stack_ptr = ctx.stack_ptr;
        let native_ref = if !resolved_native.is_null() {
            &*resolved_native
        } else if let Value::Builtin(b) = &*stack_ptr.add(callee_at)
            && matches!(b.as_ref(), Builtin::ArrayIsArray)
        {
            &Native::ArrayIsArray
        } else {
            return false;
        };
        let call = LeafCall {
            count: count_usize,
            is_method,
            sp_len,
            arg_start,
            callee_at,
            return_base,
        };
        match native_ref {
            Native::ArrayIsArray
            | Native::ObjectGetOwnPropertyNames
            | Native::ObjectKeys
            | Native::ObjectValues
            | Native::ObjectEntries
            | Native::ObjectCreate
            | Native::ObjectDefineProperty
            | Native::ObjectGetOwnPropertyDescriptor
            | Native::ObjectHasOwn
            | Native::ObjectGetPrototypeOf
            | Native::Math(_)
            | Native::FunctionBind
            | Native::ObjectHasOwnProperty
            | Native::Date(super::dates::DateMethod::Now) => {
                try_fast_leaf_object_math(ctx, heap, native_ref, call)
            }
            Native::ObjectAssign if is_method => try_fast_leaf_object_assign(ctx, heap, call),
            Native::Array(method) if is_method => try_fast_leaf_array(ctx, heap, *method, call),
            Native::Collection(col_m) if is_method => {
                try_fast_leaf_collection(ctx, heap, *col_m, call)
            }
            Native::String(
                super::strings::StringMethod::Match
                | super::strings::StringMethod::Search
                | super::strings::StringMethod::Replace
                | super::strings::StringMethod::Split,
            ) if is_method => try_fast_leaf_string_regexp(
                ctx,
                heap,
                match native_ref {
                    Native::String(m) => *m,
                    _ => unreachable!(),
                },
                call,
            ),
            Native::String(method) if is_method => try_fast_leaf_string(ctx, *method, call),
            Native::Dom(member) if is_method => try_fast_leaf_dom(ctx, *member, call),
            _ => false,
        }
    }
}

#[cfg_attr(not(debug_assertions), inline(always))]
#[cfg_attr(debug_assertions, inline(never))]
unsafe fn resolve_closure_jit_entry(heap: &Heap, code: &Code) -> Option<*const u8> {
    let jit = if let Some(cached) = code.jit_code.get_cached() {
        cached
    } else {
        let hits = code.jit_hits.get().wrapping_add(1);
        code.jit_hits.set(hits);
        if hits >= JIT_THRESHOLD {
            let compiled = compile(heap, code);
            code.jit_code.set(compiled);
            code.jit_code.get()
        } else {
            None
        }
    };
    jit.map(|j| j.target(code.entry))
}

#[derive(Clone, Copy)]
enum CallApplyTarget {
    Js,
    Native(*const Native),
}

#[cfg_attr(not(debug_assertions), inline(always))]
#[cfg_attr(debug_assertions, inline(never))]
unsafe fn resolve_call_apply_target(
    rt: &ScriptRuntime,
    heap: &Heap,
    val: &Value,
) -> Option<CallApplyTarget> {
    match val {
        Value::Object(target_h) => match unsafe { callee_ref(rt, heap, target_h) }?.class {
            ObjectClass::Function(ref closure) => {
                if closure.code.fast_call != 0
                    && unsafe { resolve_closure_jit_entry(heap, &closure.code) }.is_some()
                {
                    Some(CallApplyTarget::Js)
                } else {
                    None
                }
            }
            ObjectClass::Bound(ref bound) if bound.arguments.len() <= 8 => {
                let Value::Object(inner_h) = &bound.target else {
                    return None;
                };
                let inner_obj = unsafe { callee_ref(rt, heap, inner_h)? };
                let ObjectClass::Function(closure) = &inner_obj.class else {
                    return None;
                };
                if closure.code.fast_call != 0
                    && unsafe { resolve_closure_jit_entry(heap, &closure.code) }.is_some()
                {
                    Some(CallApplyTarget::Js)
                } else {
                    None
                }
            }
            ObjectClass::Native(ref n)
                if !matches!(n.as_ref(), Native::FunctionCall | Native::FunctionApply) =>
            {
                Some(CallApplyTarget::Native(n.as_ref() as *const Native))
            }
            _ => None,
        },
        Value::Builtin(_) => Some(CallApplyTarget::Native(std::ptr::null())),
        _ => None,
    }
}

#[cfg_attr(not(debug_assertions), inline(always))]
#[cfg_attr(debug_assertions, inline(never))]
unsafe fn try_rewrite_function_call_apply(
    ctx: &mut JitCtx,
    heap: &Heap,
    native: &Native,
    this_ptr_slot: *mut Value,
    callee_ptr: *mut Value,
    arg_start_ptr: *mut Value,
    count_usize: usize,
) -> Option<(usize, CallApplyTarget)> {
    unsafe {
        let target_kind = resolve_call_apply_target(&*ctx.rt, heap, &*this_ptr_slot)?;
        match native {
            Native::FunctionCall => {
                let new_count = if count_usize == 0 {
                    let target = std::ptr::replace(this_ptr_slot, Value::Undefined);
                    std::ptr::write(callee_ptr, target);
                    0usize
                } else {
                    let new_count = count_usize - 1;
                    let target = std::ptr::read(this_ptr_slot);
                    let new_this = std::ptr::read(arg_start_ptr);
                    std::ptr::write(this_ptr_slot, new_this);
                    std::ptr::write(callee_ptr, target);
                    if new_count > 0 {
                        std::ptr::copy(arg_start_ptr.add(1), arg_start_ptr, new_count);
                    }
                    ctx.sp = arg_start_ptr.add(new_count);
                    new_count
                };
                Some((new_count, target_kind))
            }
            Native::FunctionApply => {
                let mut buf: [Value; 8] = [const { Value::Undefined }; 8];
                let apply_len = if count_usize <= 1 {
                    0usize
                } else {
                    let len = match &*arg_start_ptr.add(1) {
                        Value::Undefined | Value::Null => 0usize,
                        Value::Array(arr_h) => {
                            let arr = heap.array_ref(arr_h)?;
                            if arr.extra.is_some()
                                || arr.values.len() > 8
                                || arr.values.iter().any(|v| matches!(v, Value::Uninitialized))
                            {
                                return None;
                            }
                            for (i, val) in arr.values.iter().enumerate() {
                                buf[i] = val.clone();
                            }
                            arr.values.len()
                        }
                        _ => return None,
                    };
                    if (ctx.stack_end as usize) < (arg_start_ptr.add(len) as usize) {
                        return None;
                    }
                    len
                };
                if count_usize == 0 {
                    let target = std::ptr::replace(this_ptr_slot, Value::Undefined);
                    std::ptr::write(callee_ptr, target);
                } else {
                    for i in 1..count_usize {
                        drop_slot_fast(arg_start_ptr.add(i));
                    }
                    let target = std::ptr::read(this_ptr_slot);
                    let new_this = std::ptr::read(arg_start_ptr);
                    std::ptr::write(this_ptr_slot, new_this);
                    std::ptr::write(callee_ptr, target);
                    for (i, item) in buf.iter_mut().take(apply_len).enumerate() {
                        std::ptr::write(
                            arg_start_ptr.add(i),
                            std::mem::replace(item, Value::Undefined),
                        );
                    }
                }
                ctx.sp = arg_start_ptr.add(apply_len);
                Some((apply_len, target_kind))
            }
            _ => None,
        }
    }
}

extern "sysv64-unwind" fn helper_call_native(
    run: *mut JitRun,
    count: u32,
    method: u32,
    next_pc: usize,
    return_target: *const u8,
    resolved_native: *const Native,
) -> u32 {
    unsafe {
        let ctx = &mut (*run).ctx;
        let heap = &*ctx.heap;
        let count_usize = count as usize;
        let is_method = method != 0;
        if try_fast_leaf_native(ctx, heap, count_usize, is_method, resolved_native) {
            return STATUS_OK;
        }
        // zero-sync Function.prototype.call/apply targeting a JIT JS function or another native
        if is_method
            && !resolved_native.is_null()
            && matches!(
                &*resolved_native,
                Native::FunctionCall | Native::FunctionApply
            )
        {
            let stack_ptr = ctx.stack_ptr;
            let sp_len = (ctx.sp as usize - stack_ptr as usize) / std::mem::size_of::<Value>();
            if sp_len >= count_usize + 2 {
                let arg_start_ptr = ctx.sp.sub(count_usize);
                let callee_ptr = arg_start_ptr.sub(1);
                let this_ptr_slot = callee_ptr.sub(1);
                if let Some((new_count, target_kind)) = try_rewrite_function_call_apply(
                    ctx,
                    heap,
                    &*resolved_native,
                    this_ptr_slot,
                    callee_ptr,
                    arg_start_ptr,
                    count_usize,
                ) {
                    return match target_kind {
                        CallApplyTarget::Js => helper_call(
                            run,
                            new_count as u32,
                            1,
                            next_pc,
                            return_target,
                            std::ptr::null_mut(),
                        ),
                        CallApplyTarget::Native(target_native) => helper_call_native(
                            run,
                            new_count as u32,
                            1,
                            next_pc,
                            return_target,
                            target_native,
                        ),
                    };
                }
            }
        }
        let rt = sync_from_jit(run);
        let top = (*run).ctx.top;
        rt.frames.get_unchecked_mut(top).pc = next_pc;
        let heap = &*(*run).ctx.heap;
        let before = rt.frames.len();
        match rt.jit_call_fast_native(heap, count_usize, is_method) {
            Ok(FastNativeCall::Done) => {
                sync_to_jit(run, rt, false);
                STATUS_OK
            }
            Ok(FastNativeCall::FramePushed) => {
                if rt.frames.len() > before {
                    rt.frames.get_unchecked_mut(before).return_target = return_target;
                }
                try_dispatch_top(run, rt)
            }
            Ok(FastNativeCall::FallbackMethod(new_count)) => {
                match rt.jit_call_in_loop_stack(new_count, true) {
                    Ok(()) if rt.frames.len() == before => {
                        sync_to_jit(run, rt, false);
                        STATUS_OK
                    }
                    Ok(()) => {
                        if rt.frames.len() > before {
                            rt.frames.get_unchecked_mut(before).return_target = return_target;
                        }
                        try_dispatch_top(run, rt)
                    }
                    Err(err) => {
                        (*run).error = Some(err);
                        STATUS_ERR
                    }
                }
            }
            Ok(FastNativeCall::NotHandled) => {
                match rt.jit_call_in_loop_stack(count_usize, is_method) {
                    Ok(()) if rt.frames.len() == before => {
                        sync_to_jit(run, rt, false);
                        STATUS_OK
                    }
                    Ok(()) => {
                        if rt.frames.len() > before {
                            rt.frames.get_unchecked_mut(before).return_target = return_target;
                        }
                        try_dispatch_top(run, rt)
                    }
                    Err(err) => {
                        (*run).error = Some(err);
                        STATUS_ERR
                    }
                }
            }
            Err(err) => {
                (*run).error = Some(err);
                STATUS_ERR
            }
        }
    }
}

#[cold]
#[inline(never)]
unsafe fn helper_call_slow(
    run: *mut JitRun,
    count: u32,
    method: u32,
    next_pc: usize,
    return_target: *const u8,
) -> u32 {
    unsafe {
        let rt = sync_from_jit(run);
        let top = (*run).ctx.top;
        rt.frames.get_unchecked_mut(top).pc = next_pc;
        let heap = &*(*run).ctx.heap;
        let method = method != 0;
        let before = rt.frames.len();
        if rt.jit_call_plain(heap, count as usize, method) {
            rt.frames.get_unchecked_mut(before).return_target = return_target;
            return try_dispatch_top(run, rt);
        }
        match rt.jit_call_fast_native(heap, count as usize, method) {
            Ok(FastNativeCall::Done) => {
                sync_to_jit(run, rt, false);
                STATUS_OK
            }
            Ok(FastNativeCall::FramePushed) => {
                if rt.frames.len() > before {
                    rt.frames.get_unchecked_mut(before).return_target = return_target;
                }
                try_dispatch_top(run, rt)
            }
            Ok(FastNativeCall::FallbackMethod(new_count)) => {
                match rt.jit_call_in_loop_stack(new_count, true) {
                    Ok(()) if rt.frames.len() == before => {
                        sync_to_jit(run, rt, false);
                        STATUS_OK
                    }
                    Ok(()) => {
                        if rt.frames.len() > before {
                            rt.frames.get_unchecked_mut(before).return_target = return_target;
                        }
                        try_dispatch_top(run, rt)
                    }
                    Err(err) => {
                        (*run).error = Some(err);
                        STATUS_ERR
                    }
                }
            }
            Ok(FastNativeCall::NotHandled) => {
                match rt.jit_call_in_loop_stack(count as usize, method) {
                    Ok(()) if rt.frames.len() == before => {
                        sync_to_jit(run, rt, false);
                        STATUS_OK
                    }
                    Ok(()) => {
                        if rt.frames.len() > before {
                            rt.frames.get_unchecked_mut(before).return_target = return_target;
                        }
                        try_dispatch_top(run, rt)
                    }
                    Err(err) => {
                        (*run).error = Some(err);
                        STATUS_ERR
                    }
                }
            }
            Err(err) => {
                (*run).error = Some(err);
                STATUS_ERR
            }
        }
    }
}

#[inline(always)]
unsafe fn fill_scoped_params(
    heap: &Heap,
    code: &Code,
    slots: &mut [Value],
    arg_base: *mut Value,
    count_usize: usize,
) {
    unsafe { fill_scoped_params_args(heap, code, slots, &[], arg_base, count_usize) }
}

#[cfg_attr(not(debug_assertions), inline(always))]
#[cfg_attr(debug_assertions, inline(never))]
unsafe fn fill_scoped_params_args(
    heap: &Heap,
    code: &Code,
    slots: &mut [Value],
    bound_args: &[Value],
    arg_base: *mut Value,
    count_usize: usize,
) {
    unsafe {
        let param_count = code.param_slots.len();
        let bound_len = bound_args.len();
        let total_count = bound_len + count_usize;
        let copy_count = total_count.min(param_count);
        for (pos, slot) in code.param_slots.iter().take(copy_count).enumerate() {
            if pos < bound_len {
                if let Some(slot) = slot {
                    std::ptr::write(
                        slots.as_mut_ptr().add(*slot as usize),
                        bound_args[pos].clone(),
                    );
                }
            } else {
                let arg_ptr = arg_base.add(pos - bound_len);
                if let Some(slot) = slot {
                    // slots were freshly filled with Copy Value::Undefined, so overwrite directly
                    let arg = std::ptr::read(arg_ptr);
                    std::ptr::write(slots.as_mut_ptr().add(*slot as usize), arg);
                } else {
                    drop_slot_fast(arg_ptr);
                }
            }
        }
        let arg_consumed = copy_count.saturating_sub(bound_len);
        if let Some(rest_slot) = code.rest_slot {
            let rem = total_count.saturating_sub(param_count);
            let data = if bound_len == 0 && rem <= 4 {
                ArrayData::from(ArrayVec::from_raw_up_to4(
                    heap,
                    arg_base.add(param_count),
                    rem,
                ))
            } else if rem == 0 {
                ArrayData::from(Vec::new())
            } else {
                let mut v = Vec::with_capacity(rem);
                for arg in bound_args.iter().skip(param_count) {
                    v.push(arg.clone());
                }
                if count_usize > arg_consumed {
                    let rest_stack = count_usize - arg_consumed;
                    let dst_idx = v.len();
                    std::ptr::copy_nonoverlapping(
                        arg_base.add(arg_consumed),
                        v.as_mut_ptr().add(dst_idx),
                        rest_stack,
                    );
                    v.set_len(dst_idx + rest_stack);
                }
                ArrayData::from(v)
            };
            let rest_arr = heap.alloc_array_fast(data);
            std::ptr::write(
                slots.as_mut_ptr().add(rest_slot as usize),
                Value::Array(rest_arr),
            );
        } else if count_usize > arg_consumed {
            for i in arg_consumed..count_usize {
                drop_slot_fast(arg_base.add(i));
            }
        }
    }
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
unsafe fn helper_call_scoped(
    ctx: &mut JitCtx,
    rt: &mut ScriptRuntime,
    heap: &Heap,
    code: Rc<Code>,
    closure: Rc<Closure>,
    entry_target: *const u8,
    this: Value,
    arg_start: usize,
    return_base: usize,
    count_usize: usize,
    return_target: *const u8,
    handler_base: u32,
    chain_base: u32,
    pending_base: u32,
    iter_base: u32,
) -> u32 {
    unsafe {
        let mut slots = heap.alloc_scope_slots(code.layout.names.len(), false);
        let max_pushes = code.max_pushes as usize;
        let max_scope_depth = code.max_scope_depth;
        let initial_stack = if code.simple_params {
            fill_scoped_params(
                heap,
                &code,
                &mut slots,
                ctx.stack_ptr.add(arg_start),
                count_usize,
            );
            let cap_slots =
                (ctx.stack_end as usize - ctx.stack_ptr as usize) / std::mem::size_of::<Value>();
            if arg_start + max_pushes > cap_slots {
                grow_stack_for_jit(ctx, rt, arg_start, max_pushes, max_pushes);
            } else {
                ctx.stack_safe_limit = ctx.stack_end.sub(max_pushes);
            }
            0usize
        } else {
            for (slot, kind) in slots.iter_mut().zip(code.layout.kinds.iter()) {
                if *kind == super::compiler::BindingKind::Param {
                    // slots were freshly filled with Copy Value::Undefined, avoid drop_glue
                    std::ptr::write(slot, Value::Uninitialized);
                }
            }
            let args_vec = if count_usize == 0 {
                Vec::new()
            } else {
                let mut v = Vec::with_capacity(count_usize);
                std::ptr::copy_nonoverlapping(
                    ctx.stack_ptr.add(arg_start),
                    v.as_mut_ptr(),
                    count_usize,
                );
                v.set_len(count_usize);
                v
            };
            let args_array = heap.alloc_array_fast(ArrayData::from(args_vec));
            let cap_slots =
                (ctx.stack_end as usize - ctx.stack_ptr as usize) / std::mem::size_of::<Value>();
            if arg_start + 1 + max_pushes > cap_slots {
                grow_stack_for_jit(ctx, rt, arg_start, 1 + max_pushes, max_pushes);
            } else {
                ctx.stack_safe_limit = ctx.stack_end.sub(max_pushes);
            }
            std::ptr::write(ctx.stack_ptr.add(arg_start), Value::Array(args_array));
            1usize
        };
        let grows = code.layout.grows;
        let (slot_ptr, slot_len) = if grows {
            (std::ptr::null_mut(), 0usize)
        } else {
            (slots.as_mut_ptr(), slots.len())
        };
        let parent_raw = scope_raw(&closure.scope);
        let scope = heap.alloc_scope_fast(Scope {
            slots,
            parent: closure.scope.clone(),
            layout: code.layout.clone(),
            extra: Grown::default(),
        });
        let new_scope_raw = scope.raw_bits();
        let pc = code.entry;
        let new_top = rt.frames.len();
        push_frame_fast(
            &mut rt.frames,
            Frame {
                code,
                closure: Some(closure),
                pc,
                reg_base: arg_start,
                stack_base: arg_start,
                return_base,
                return_target,
                handler_base,
                chain_base,
                pending_base,
                iter_base,
                scope: Some(scope),
                this,
                function: Value::Undefined,
                scopes: 0,
                escaped_scopes: 0,
                flags: FLAG_OWNS_SCOPE | FLAG_CALLEE_ON_STACK,
                extra: None,
            },
        );
        ctx.top = new_top;
        ctx.reg_base = arg_start;
        ctx.max_pushes = max_pushes;
        ctx.sp = ctx.stack_ptr.add(arg_start + initial_stack);
        ctx.regs = ctx.stack_ptr.add(arg_start);
        ctx.this_ptr = &rt.frames.get_unchecked(new_top).this as *const Value;
        ctx.next_target = entry_target;
        ctx.fast_limit = compute_fast_limit(rt);
        if max_scope_depth > 0 {
            let needed = (max_scope_depth as usize).min(SCOPE_CACHE_DEPTH);
            if parent_raw != 0
                && ctx.cached_scope_raw == parent_raw
                && ctx.cached_scope_depth as usize + 1 >= needed
            {
                let new_depth = (ctx.cached_scope_depth as usize + 1).min(SCOPE_CACHE_DEPTH);
                for i in (1..new_depth).rev() {
                    *ctx.scope_ptrs.get_unchecked_mut(i) = *ctx.scope_ptrs.get_unchecked(i - 1);
                    *ctx.scope_lens.get_unchecked_mut(i) = *ctx.scope_lens.get_unchecked(i - 1);
                }
                ctx.scope_ptrs[0] = slot_ptr;
                ctx.scope_lens[0] = slot_len;
                ctx.cached_scope_raw = new_scope_raw;
                ctx.cached_scope_depth = new_depth as u8;
            } else if max_scope_depth == 1 {
                ctx.scope_ptrs[0] = slot_ptr;
                ctx.scope_lens[0] = slot_len;
                ctx.cached_scope_raw = new_scope_raw;
                ctx.cached_scope_depth = 1;
            } else {
                fill_scope_cache_fast(
                    ctx,
                    rt,
                    heap,
                    &rt.frames.get_unchecked(new_top).scope,
                    max_scope_depth,
                );
            }
        }
        STATUS_DISPATCH_NEXT
    }
}

#[cfg_attr(not(debug_assertions), inline(always))]
#[cfg_attr(debug_assertions, inline(never))]
unsafe fn call_ic_scope_slots(
    heap: &Heap,
    closure: &Closure,
) -> (*mut Value, usize, *mut Value, usize) {
    if closure.code.max_scope_depth == 1
        && let Some(s0) = closure.scope.as_ref()
        && let Some((ptr0, len0, _)) = unsafe { heap.scope_slots_fast(s0) }
        && !ptr0.is_null()
    {
        (ptr0, len0, std::ptr::null_mut(), 0)
    } else if closure.code.max_scope_depth == 2
        && let Some(s0) = closure.scope.as_ref()
        && let Some((ptr0, len0, parent)) = unsafe { heap.scope_slots_fast(s0) }
        && !ptr0.is_null()
    {
        match parent.as_ref() {
            Some(s1) => {
                if let Some((ptr1, len1, _)) = unsafe { heap.scope_slots_fast(s1) }
                    && !ptr1.is_null()
                {
                    (ptr0, len0, ptr1, len1)
                } else {
                    (std::ptr::null_mut(), 0, std::ptr::null_mut(), 0)
                }
            }
            None => (ptr0, len0, std::ptr::null_mut(), 0),
        }
    } else {
        (std::ptr::null_mut(), 0, std::ptr::null_mut(), 0)
    }
}

#[cfg_attr(not(debug_assertions), inline(always))]
#[cfg_attr(debug_assertions, inline(never))]
#[allow(clippy::too_many_arguments)]
unsafe fn populate_call_ic_new(
    heap: &Heap,
    call_ic: *mut CallIcPair,
    callee_handle: u64,
    entry_target: *const u8,
    closure: &Closure,
    ctor_shape_id: u32,
    proto_slot_idx: u32,
) {
    if call_ic.is_null() {
        return;
    }
    let (scope_ptr0, scope_len0, scope_ptr1, scope_len1) =
        unsafe { call_ic_scope_slots(heap, closure) };
    unsafe {
        let ic = (*call_ic).select_slot(callee_handle);
        ic.callee_handle = callee_handle;
        ic.target_ptr = entry_target;
        ic.scope_raw = scope_raw(&closure.scope);
        ic.scope_ptr0 = scope_ptr0;
        ic.scope_len0 = scope_len0;
        ic.scope_ptr1 = scope_ptr1;
        ic.scope_len1 = scope_len1;
        ic.reg_count = closure.code.registers;
        ic.max_pushes = closure.code.max_pushes as u16;
        ic.max_scope_depth = closure.code.max_scope_depth;
        ic.flags = 0;
        ic.bound_this = [(ctor_shape_id as u64) | ((proto_slot_idx as u64) << 32), 0];
        ic.kind = CALL_IC_NEW_JS;
    }
}

#[cfg_attr(not(debug_assertions), inline(always))]
#[cfg_attr(debug_assertions, inline(never))]
#[allow(clippy::too_many_arguments)]
unsafe fn populate_call_ic_js(
    heap: &Heap,
    call_ic: *mut CallIcPair,
    callee_handle: u64,
    entry_target: *const u8,
    closure: &Closure,
    count_usize: usize,
    is_method: bool,
    bound_this: Option<&Value>,
) {
    if call_ic.is_null()
        || count_usize > closure.code.param_slots.len()
        || closure.code.registers > 255
        || closure.code.max_pushes > 4095
    {
        return;
    }
    let (flags, bound_bits) = if let Some(bt) = bound_this {
        if !bt.is_copy() {
            return;
        }
        (CALL_IC_FLAG_BOUND_THIS, copy_value_bits(bt))
    } else if closure.code.uses_lexical_this {
        let lex = closure.lexical_this().unwrap_or(Value::Undefined);
        if !lex.is_copy() {
            return;
        }
        let bits = copy_value_bits(&lex);
        lex.fast_drop();
        (CALL_IC_FLAG_BOUND_THIS, bits)
    } else if is_method || closure.code.strict_or_arrow {
        (
            if closure.code.strict_or_arrow {
                CALL_IC_FLAG_STRICT
            } else {
                0
            },
            [0; 2],
        )
    } else {
        return;
    };
    let (scope_ptr0, scope_len0, scope_ptr1, scope_len1) =
        unsafe { call_ic_scope_slots(heap, closure) };
    unsafe {
        let ic = (*call_ic).select_slot(callee_handle);
        ic.callee_handle = callee_handle;
        ic.target_ptr = entry_target;
        ic.scope_raw = scope_raw(&closure.scope);
        ic.scope_ptr0 = scope_ptr0;
        ic.scope_len0 = scope_len0;
        ic.scope_ptr1 = scope_ptr1;
        ic.scope_len1 = scope_len1;
        ic.reg_count = closure.code.registers;
        ic.max_pushes = closure.code.max_pushes as u16;
        ic.max_scope_depth = closure.code.max_scope_depth;
        ic.flags = flags;
        ic.bound_this = bound_bits;
        ic.kind = CALL_IC_FAST_JS;
    }
}

#[inline(always)]
unsafe fn populate_call_ic_native(
    call_ic: *mut CallIcPair,
    callee_handle: u64,
    native: &Native,
    is_method: bool,
) {
    if call_ic.is_null() {
        return;
    }
    unsafe {
        let ic = (*call_ic).select_slot(callee_handle);
        let native_ptr = native as *const Native;
        ic.callee_handle = callee_handle;
        if let Some(leaf_target) = specialized_leaf_target(native, is_method) {
            ic.target_ptr = leaf_target;
            ic.scope_raw = native_ptr as u64;
            ic.kind = CALL_IC_LEAF_FN;
        } else {
            ic.target_ptr = native_ptr as *const u8;
            ic.scope_raw = native_ptr as u64;
            ic.kind = CALL_IC_NATIVE;
        }
    }
}

#[cfg_attr(not(debug_assertions), inline(always))]
#[cfg_attr(debug_assertions, inline(never))]
#[allow(clippy::too_many_arguments)]
unsafe fn populate_call_ic_scoped(
    heap: &Heap,
    call_ic: *mut CallIcPair,
    callee_handle: u64,
    entry_target: *const u8,
    closure: &Rc<Closure>,
    is_method: bool,
    bound_this: Option<&Value>,
) {
    // a cached scoped call binds arguments straight into slots, which parameter expressions
    // cannot take: they read their arguments as an array
    if call_ic.is_null() || closure.code.max_pushes > 4095 || !closure.code.simple_params {
        return;
    }
    let (flags, bound_bits) = if let Some(bt) = bound_this {
        if !bt.is_copy() {
            return;
        }
        (CALL_IC_FLAG_BOUND_THIS, copy_value_bits(bt))
    } else if closure.code.uses_lexical_this {
        let lex = closure.lexical_this().unwrap_or(Value::Undefined);
        if !lex.is_copy() {
            lex.fast_drop();
            return;
        }
        let bits = copy_value_bits(&lex);
        lex.fast_drop();
        (CALL_IC_FLAG_BOUND_THIS, bits)
    } else if is_method || closure.code.strict_or_arrow {
        (
            if closure.code.strict_or_arrow {
                CALL_IC_FLAG_STRICT
            } else {
                0
            },
            [0; 2],
        )
    } else {
        (0, [0; 2])
    };
    let (parent_ptr, parent_len) = if closure.code.max_scope_depth == 2
        && let Some(s0) = closure.scope.as_ref()
        && let Some((ptr0, len0, _)) = unsafe { heap.scope_slots_fast(s0) }
    {
        (ptr0, len0)
    } else {
        (std::ptr::null_mut(), 0)
    };
    unsafe {
        let ic = (*call_ic).select_slot(callee_handle);
        ic.callee_handle = callee_handle;
        ic.target_ptr = entry_target;
        ic.scope_raw = Rc::as_ptr(closure) as u64;
        ic.scope_ptr0 = parent_ptr;
        ic.scope_len0 = parent_len;
        ic.scope_ptr1 = std::ptr::null_mut();
        ic.scope_len1 = 0;
        ic.reg_count = 0;
        ic.max_pushes = closure.code.max_pushes as u16;
        ic.max_scope_depth = closure.code.max_scope_depth;
        ic.flags = flags;
        ic.bound_this = bound_bits;
        ic.kind = CALL_IC_SCOPED_JS;
    }
}

#[derive(Clone, Copy)]
enum FastScopeSwitch {
    Same,
    Switch1 {
        raw: u64,
        ptr0: *mut Value,
        len0: usize,
    },
    Switch2 {
        raw: u64,
        ptr0: *mut Value,
        len0: usize,
        ptr1: *mut Value,
        len1: usize,
    },
    SwitchDeep {
        raw: u64,
        depth: u8,
    },
}

#[derive(Clone, Copy)]
enum ParentScopeHint {
    None(u8),
    One(*mut Value, usize),
    Deep(u8),
}

#[cfg_attr(not(debug_assertions), inline(always))]
#[cfg_attr(debug_assertions, inline(never))]
unsafe fn resolve_fast_scope(
    ctx: &JitCtx,
    heap: &Heap,
    closure: &Closure,
) -> Option<FastScopeSwitch> {
    let limit = (closure.code.max_scope_depth as usize).min(SCOPE_CACHE_DEPTH);
    if limit == 0 {
        return Some(FastScopeSwitch::Same);
    }
    let new_scope_raw = scope_raw(&closure.scope);
    if new_scope_raw == 0 {
        return None;
    }
    if ctx.cached_scope_raw == new_scope_raw && ctx.cached_scope_depth >= limit as u8 {
        return Some(FastScopeSwitch::Same);
    }
    if limit >= 3 {
        return Some(FastScopeSwitch::SwitchDeep {
            raw: new_scope_raw,
            depth: limit as u8,
        });
    }
    let s0 = closure.scope.as_ref()?;
    let (ptr0, len0, cur) = unsafe { heap.scope_slots_fast(s0)? };
    if limit == 1 {
        return Some(FastScopeSwitch::Switch1 {
            raw: new_scope_raw,
            ptr0,
            len0,
        });
    }
    let (ptr1, len1) = match cur.as_ref() {
        Some(s1) => {
            let (p1, l1, _) = unsafe { heap.scope_slots_fast(s1)? };
            (p1, l1)
        }
        None => (std::ptr::null_mut(), 0),
    };
    Some(FastScopeSwitch::Switch2 {
        raw: new_scope_raw,
        ptr0,
        len0,
        ptr1,
        len1,
    })
}

#[cfg_attr(not(debug_assertions), inline(always))]
#[cfg_attr(debug_assertions, inline(never))]
unsafe fn apply_tail_scope_switch(
    run: *mut JitRun,
    ff: &mut FastFrame,
    scope_switch: FastScopeSwitch,
) {
    let ctx = unsafe { &mut (*run).ctx };
    match scope_switch {
        FastScopeSwitch::Same => {}
        FastScopeSwitch::Switch1 { raw, ptr0, len0 } => {
            if ff.scope_restore_count == 0 {
                ff.saved_scope_ptrs[0] = ctx.scope_ptrs[0];
                ff.saved_scope_lens[0] = ctx.scope_lens[0];
                ff.saved_cached_scope_raw = ctx.cached_scope_raw;
                ff.saved_cached_scope_depth = ctx.cached_scope_depth;
                ff.scope_restore_count = 1;
            }
            ctx.scope_ptrs[0] = ptr0;
            ctx.scope_lens[0] = len0;
            ctx.cached_scope_raw = raw;
            ctx.cached_scope_depth = 1;
        }
        FastScopeSwitch::Switch2 {
            raw,
            ptr0,
            len0,
            ptr1,
            len1,
        } => {
            if ff.scope_restore_count == 0 {
                ff.saved_scope_ptrs[0] = ctx.scope_ptrs[0];
                ff.saved_scope_lens[0] = ctx.scope_lens[0];
                ff.saved_scope_ptrs[1] = ctx.scope_ptrs[1];
                ff.saved_scope_lens[1] = ctx.scope_lens[1];
                ff.saved_cached_scope_raw = ctx.cached_scope_raw;
                ff.saved_cached_scope_depth = ctx.cached_scope_depth;
                ff.scope_restore_count = 2;
            } else if ff.scope_restore_count == 1 {
                ff.saved_scope_ptrs[1] = ctx.scope_ptrs[1];
                ff.saved_scope_lens[1] = ctx.scope_lens[1];
                ff.scope_restore_count = 2;
            }
            ctx.scope_ptrs[0] = ptr0;
            ctx.scope_lens[0] = len0;
            ctx.scope_ptrs[1] = ptr1;
            ctx.scope_lens[1] = len1;
            ctx.cached_scope_raw = raw;
            ctx.cached_scope_depth = 2;
        }
        FastScopeSwitch::SwitchDeep { raw, depth } => {
            if ff.scope_restore_count < 3 {
                let mut save = DeepScopeSave {
                    ptrs: ctx.scope_ptrs,
                    lens: ctx.scope_lens,
                    raw: ctx.cached_scope_raw,
                    depth: ctx.cached_scope_depth,
                };
                if ff.scope_restore_count >= 1 {
                    save.ptrs[0] = ff.saved_scope_ptrs[0];
                    save.lens[0] = ff.saved_scope_lens[0];
                    save.raw = ff.saved_cached_scope_raw;
                    save.depth = ff.saved_cached_scope_depth;
                    if ff.scope_restore_count == 2 {
                        save.ptrs[1] = ff.saved_scope_ptrs[1];
                        save.lens[1] = ff.saved_scope_lens[1];
                    }
                }
                ff.saved_cached_scope_raw = save.raw;
                ff.saved_cached_scope_depth = save.depth;
                unsafe { (*run).deep_scope_saves.push(save) };
                ff.scope_restore_count = 3;
            }
            unsafe { fill_deep_scope_cache(ctx, raw, depth) };
        }
    }
}

#[cfg_attr(not(debug_assertions), inline(always))]
#[cfg_attr(debug_assertions, inline(never))]
#[allow(clippy::too_many_arguments)]
unsafe fn push_fast_frame_rust(
    run: *mut JitRun,
    arg_start: usize,
    return_base: usize,
    count_usize: usize,
    param_count: usize,
    reg_count: usize,
    max_pushes: usize,
    entry_target: *const u8,
    this: Value,
    next_pc: usize,
    return_target: *const u8,
    scope_switch: FastScopeSwitch,
    construct: bool,
) -> u32 {
    unsafe {
        let ctx = &mut (*run).ctx;
        let stack_ptr = ctx.stack_ptr;
        let keep = count_usize.min(param_count);
        if count_usize > keep {
            for i in (arg_start + keep)..(arg_start + count_usize) {
                drop_slot_fast(stack_ptr.add(i));
            }
        }
        let new_len = arg_start + reg_count;
        fill_undefined_fast(
            stack_ptr.add(arg_start + keep),
            new_len - (arg_start + keep),
        );
        let depth = ctx.fast_depth as usize;
        let ff = &mut *ctx.fast_frames.add(depth);
        ctx.fast_depth = (depth + 1) as u32;
        std::ptr::write(&mut ff.callee_this, this);
        ff.caller_return_target = return_target;
        ff.caller_return_base = stack_ptr.add(return_base);
        ff.caller_regs = ctx.regs;
        ff.caller_this_ptr = ctx.this_ptr;
        ff.callee_regs = stack_ptr.add(arg_start);
        ff.caller_next_pc = next_pc as u32;
        ff.caller_max_pushes = ctx.max_pushes as u16;
        ff.owned_scope_raw = 0;
        ff.flags = if construct { FF_FLAG_CONSTRUCT } else { 0 };
        ff.pending_count = 0;
        ff.callee_reg_count = reg_count as u16;
        ff.chain_base = ctx.chain_len;
        ff.iter_base = ctx.iter_len;
        ff.handler_base = ctx.handler_len;
        ff.scope_restore_count = 0;
        apply_tail_scope_switch(run, ff, scope_switch);
        ctx.max_pushes = max_pushes;
        ctx.stack_safe_limit = ctx.stack_end.sub(max_pushes);
        ctx.sp = stack_ptr.add(new_len);
        ctx.regs = stack_ptr.add(arg_start);
        ctx.this_ptr = &ff.callee_this as *const Value;
        ctx.next_target = entry_target;
        STATUS_DISPATCH_NEXT
    }
}

#[cfg_attr(not(debug_assertions), inline(always))]
#[cfg_attr(debug_assertions, inline(never))]
unsafe fn resolve_parent_scope_hint(
    ctx: &JitCtx,
    heap: &Heap,
    closure: &Closure,
    max_scope_depth: u8,
) -> Option<ParentScopeHint> {
    let limit = (max_scope_depth as usize).min(SCOPE_CACHE_DEPTH);
    if limit <= 1 {
        return Some(ParentScopeHint::None(limit as u8));
    }
    if limit == 2 {
        let Some(parent) = closure.scope.as_ref() else {
            return Some(ParentScopeHint::One(std::ptr::null_mut(), 0));
        };
        if ctx.cached_scope_raw == parent.raw_bits() && ctx.cached_scope_depth >= 1 {
            return Some(ParentScopeHint::One(ctx.scope_ptrs[0], ctx.scope_lens[0]));
        }
        let (p1, l1, _) = unsafe { heap.scope_slots_fast(parent)? };
        return Some(ParentScopeHint::One(p1, l1));
    }
    Some(ParentScopeHint::Deep(limit as u8))
}

#[cfg_attr(not(debug_assertions), inline(always))]
#[cfg_attr(debug_assertions, inline(never))]
#[allow(clippy::too_many_arguments)]
unsafe fn push_scoped_fast_frame_rust(
    run: *mut JitRun,
    heap: &Heap,
    closure: &Closure,
    arg_start: usize,
    return_base: usize,
    count_usize: usize,
    max_pushes: usize,
    entry_target: *const u8,
    this: Value,
    next_pc: usize,
    return_target: *const u8,
    parent_hint: ParentScopeHint,
) -> u32 {
    unsafe {
        let ctx = &mut (*run).ctx;
        let stack_ptr = ctx.stack_ptr;
        let code = &closure.code;
        debug_assert!(code.simple_params);
        let mut slots = heap.alloc_scope_slots(code.layout.names.len(), false);
        fill_scoped_params(
            heap,
            code,
            &mut slots,
            stack_ptr.add(arg_start),
            count_usize,
        );
        let slot_ptr = slots.as_mut_ptr();
        let slot_len = slots.len();
        let scope = heap.alloc_scope_fast(Scope {
            slots,
            parent: closure.scope.clone(),
            layout: code.layout.clone(),
            extra: Grown::default(),
        });
        let owned_raw = scope.raw_bits();
        let depth = ctx.fast_depth as usize;
        let ff = &mut *ctx.fast_frames.add(depth);
        ctx.fast_depth = (depth + 1) as u32;
        std::ptr::write(&mut ff.callee_this, this);
        ff.caller_return_target = return_target;
        ff.caller_return_base = stack_ptr.add(return_base);
        ff.caller_regs = ctx.regs;
        ff.caller_this_ptr = ctx.this_ptr;
        ff.callee_regs = stack_ptr.add(arg_start);
        ff.caller_next_pc = next_pc as u32;
        ff.caller_max_pushes = ctx.max_pushes as u16;
        ff.owned_scope_raw = owned_raw;
        ff.flags = 0;
        ff.pending_count = 0;
        ff.callee_reg_count = 0;
        ff.chain_base = ctx.chain_len;
        ff.iter_base = ctx.iter_len;
        ff.handler_base = ctx.handler_len;
        ff.scope_restore_count = 0;
        let switch = match parent_hint {
            ParentScopeHint::None(0) => FastScopeSwitch::Same,
            ParentScopeHint::None(_) => FastScopeSwitch::Switch1 {
                raw: owned_raw,
                ptr0: slot_ptr,
                len0: slot_len,
            },
            ParentScopeHint::One(p1, l1) => FastScopeSwitch::Switch2 {
                raw: owned_raw,
                ptr0: slot_ptr,
                len0: slot_len,
                ptr1: p1,
                len1: l1,
            },
            ParentScopeHint::Deep(count) => FastScopeSwitch::SwitchDeep {
                raw: owned_raw,
                depth: count,
            },
        };
        apply_tail_scope_switch(run, ff, switch);
        ctx.max_pushes = max_pushes;
        ctx.stack_safe_limit = ctx.stack_end.sub(max_pushes);
        ctx.sp = stack_ptr.add(arg_start);
        ctx.regs = stack_ptr.add(arg_start);
        ctx.this_ptr = &ff.callee_this as *const Value;
        ctx.next_target = entry_target;
        STATUS_DISPATCH_NEXT
    }
}

extern "sysv64-unwind" fn helper_call_scoped_ic(
    run: *mut JitRun,
    count: u32,
    method: u32,
    next_pc: usize,
    return_target: *const u8,
    ic: *const CallIc,
) -> u32 {
    unsafe {
        let ctx = &mut (*run).ctx;
        let rt = &*ctx.rt;
        let ic = &*ic;
        let count_usize = count as usize;
        let is_method = method != 0;
        let max_pushes = ic.max_pushes as usize;
        let stack_ptr = ctx.stack_ptr;
        let sp_len = (ctx.sp as usize - stack_ptr as usize) / std::mem::size_of::<Value>();
        let needed_prefix = count_usize + 1 + usize::from(is_method);
        let cap_slots =
            (ctx.stack_end as usize - stack_ptr as usize) / std::mem::size_of::<Value>();
        if ctx.fast_depth < ctx.fast_limit
            && sp_len >= needed_prefix
            && (sp_len - count_usize) + max_pushes <= cap_slots
        {
            let arg_start = sp_len - count_usize;
            let return_base = arg_start - 1 - usize::from(is_method);
            let closure = &*(ic.scope_raw as *const Closure);
            let this = if (ic.flags & CALL_IC_FLAG_BOUND_THIS) != 0 {
                if is_method {
                    drop_slot_fast(stack_ptr.add(return_base));
                    std::ptr::write(stack_ptr.add(return_base), Value::Undefined);
                }
                std::mem::transmute::<[u64; 2], Value>(ic.bound_this)
            } else if is_method {
                let raw_this = std::ptr::replace(stack_ptr.add(return_base), Value::Undefined);
                if (ic.flags & CALL_IC_FLAG_STRICT) != 0
                    || !matches!(raw_this, Value::Undefined | Value::Null)
                {
                    raw_this
                } else {
                    rt.global_this_value()
                }
            } else if (ic.flags & CALL_IC_FLAG_STRICT) != 0 {
                Value::Undefined
            } else {
                rt.global_this_value()
            };
            let limit = (ic.max_scope_depth as usize).min(SCOPE_CACHE_DEPTH);
            let parent_hint = match limit {
                0 | 1 => ParentScopeHint::None(limit as u8),
                2 => ParentScopeHint::One(ic.scope_ptr0, ic.scope_len0),
                _ => ParentScopeHint::Deep(limit as u8),
            };
            return push_scoped_fast_frame_rust(
                run,
                &*ctx.heap,
                closure,
                arg_start,
                return_base,
                count_usize,
                max_pushes,
                ic.target_ptr,
                this,
                next_pc,
                return_target,
                parent_hint,
            );
        }
        helper_call(
            run,
            count,
            method,
            next_pc,
            return_target,
            std::ptr::null_mut(),
        )
    }
}

#[cfg_attr(not(debug_assertions), inline(always))]
#[cfg_attr(debug_assertions, inline(never))]
unsafe fn restore_fast_frame_scope_cache(run: *mut JitRun, ff: &mut FastFrame) {
    let ctx = unsafe { &mut (*run).ctx };
    let count = ff.scope_restore_count;
    ff.scope_restore_count = 0;
    match count {
        0 => {}
        1 => {
            ctx.scope_ptrs[0] = ff.saved_scope_ptrs[0];
            ctx.scope_lens[0] = ff.saved_scope_lens[0];
            ctx.cached_scope_raw = ff.saved_cached_scope_raw;
            ctx.cached_scope_depth = ff.saved_cached_scope_depth;
        }
        2 => {
            ctx.scope_ptrs[0] = ff.saved_scope_ptrs[0];
            ctx.scope_lens[0] = ff.saved_scope_lens[0];
            ctx.scope_ptrs[1] = ff.saved_scope_ptrs[1];
            ctx.scope_lens[1] = ff.saved_scope_lens[1];
            ctx.cached_scope_raw = ff.saved_cached_scope_raw;
            ctx.cached_scope_depth = ff.saved_cached_scope_depth;
        }
        _ => {
            helper_pop_deep_scope(run);
        }
    }
}

#[cfg_attr(not(debug_assertions), inline(always))]
#[cfg_attr(debug_assertions, inline(never))]
unsafe fn release_fast_frame_scope(run: *mut JitRun, ff: &mut FastFrame) {
    unsafe {
        let owned_raw = ff.owned_scope_raw;
        if owned_raw != 0 {
            ff.owned_scope_raw = 0;
            let escaped = (ff.flags & FF_FLAG_SCOPE_ESCAPED) != 0;
            ff.flags &= !FF_FLAG_SCOPE_ESCAPED;
            if !escaped {
                (*(*run).ctx.heap).free_scope_fast(super::heap::ScopeRef::from_raw(owned_raw));
            }
            if ff.scope_restore_count != 0 {
                restore_fast_frame_scope_cache(run, ff);
            }
        }
    }
}

#[cfg_attr(not(debug_assertions), inline(always))]
#[cfg_attr(debug_assertions, inline(never))]
unsafe fn pop_fast_frame_after_leaf(run: *mut JitRun) -> u32 {
    unsafe {
        let ctx = &mut (*run).ctx;
        let drop_end = ctx.sp.sub(1);
        let ret_val = std::ptr::read(drop_end);
        let depth = ctx.fast_depth as usize - 1;
        ctx.fast_depth = depth as u32;
        let ff = &mut *ctx.fast_frames.add(depth);
        let mut cur = ff.callee_regs;
        while cur < drop_end {
            drop_slot_fast(cur);
            cur = cur.add(1);
        }
        std::ptr::replace(&mut ff.callee_this, Value::Undefined).fast_drop();
        release_fast_frame_scope(run, ff);
        restore_fast_frame_scope_cache(run, ff);
        std::ptr::write(ff.caller_return_base, ret_val);
        ctx.sp = ff.caller_return_base.add(1);
        ctx.regs = ff.caller_regs;
        ctx.this_ptr = ff.caller_this_ptr;
        ctx.max_pushes = ff.caller_max_pushes as usize;
        ctx.stack_safe_limit = ctx.stack_end.sub(ctx.max_pushes);
        ctx.next_target = ff.caller_return_target;
        STATUS_DISPATCH_NEXT
    }
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
unsafe fn helper_call_bound(
    run: *mut JitRun,
    count: u32,
    method: u32,
    next_pc: usize,
    return_target: *const u8,
    arg_start: usize,
    callee_at: usize,
    return_base: usize,
    call_ic: *mut CallIcPair,
) -> u32 {
    unsafe {
        let ctx = &mut (*run).ctx;
        let heap = &*ctx.heap;
        let count_usize = count as usize;
        let is_method = method != 0;
        let stack_ptr = ctx.stack_ptr;
        let resolved = match &*stack_ptr.add(callee_at) {
            Value::Object(obj) => {
                let callee_bits = obj.raw_bits();
                if let Some(borrowed) = callee_ref(&*ctx.rt, heap, obj)
                    && let ObjectClass::Bound(bound) = &borrowed.class
                    && bound.arguments.len() <= 8
                    && let Value::Object(target_h) = &bound.target
                    && let Some(target_obj) = callee_ref(&*ctx.rt, heap, target_h)
                    && let ObjectClass::Function(closure) = &target_obj.class
                    && closure.code.fast_call != 0
                    && let Some(jit) = closure.code.jit_code.get()
                {
                    let fast_call = closure.code.fast_call;
                    let entry_target = jit.target(closure.code.entry);
                    let bound_len = bound.arguments.len();
                    let total_count = bound_len + count_usize;
                    let this = if closure.code.uses_lexical_this {
                        closure.lexical_this().unwrap_or(Value::Undefined)
                    } else if closure.code.strict_or_arrow
                        || !matches!(bound.this, Value::Undefined | Value::Null)
                    {
                        bound.this.clone()
                    } else {
                        (*ctx.rt).global_this_value()
                    };
                    if fast_call == 1 {
                        if bound_len == 0 {
                            populate_call_ic_js(
                                heap,
                                call_ic,
                                callee_bits,
                                entry_target,
                                closure,
                                count_usize,
                                is_method,
                                Some(&this),
                            );
                        }
                        let reg_count = closure.code.registers as usize;
                        let max_pushes = closure.code.max_pushes as usize;
                        let cap_slots = (ctx.stack_end as usize - stack_ptr as usize)
                            / std::mem::size_of::<Value>();
                        if ctx.fast_depth < ctx.fast_limit
                            && arg_start + total_count.max(reg_count) + max_pushes <= cap_slots
                            && let Some(scope_switch) = resolve_fast_scope(ctx, heap, closure)
                        {
                            if bound_len > 0 {
                                if count_usize > 0 {
                                    std::ptr::copy(
                                        stack_ptr.add(arg_start),
                                        stack_ptr.add(arg_start + bound_len),
                                        count_usize,
                                    );
                                }
                                for (i, arg) in bound.arguments.iter().enumerate() {
                                    std::ptr::write(stack_ptr.add(arg_start + i), arg.clone());
                                }
                            }
                            if is_method {
                                let old =
                                    std::ptr::replace(stack_ptr.add(return_base), Value::Undefined);
                                old.fast_drop();
                            }
                            return push_fast_frame_rust(
                                run,
                                arg_start,
                                return_base,
                                total_count,
                                closure.code.param_slots.len(),
                                reg_count,
                                max_pushes,
                                entry_target,
                                this,
                                next_pc,
                                return_target,
                                scope_switch,
                                false,
                            );
                        }
                        if bound_len == 0 {
                            Some((
                                fast_call,
                                entry_target,
                                closure.clone(),
                                bound.target.clone(),
                                this,
                            ))
                        } else {
                            this.fast_drop();
                            None
                        }
                    } else {
                        if fast_call == 2 && !closure.code.layout.grows {
                            if bound_len == 0 {
                                populate_call_ic_scoped(
                                    heap,
                                    call_ic,
                                    callee_bits,
                                    entry_target,
                                    closure,
                                    is_method,
                                    Some(&this),
                                );
                            }
                            let max_pushes = closure.code.max_pushes as usize;
                            let cap_slots = (ctx.stack_end as usize - stack_ptr as usize)
                                / std::mem::size_of::<Value>();
                            if ctx.fast_depth < ctx.fast_limit
                                && arg_start + total_count + max_pushes <= cap_slots
                                && let Some(parent_hint) = resolve_parent_scope_hint(
                                    ctx,
                                    heap,
                                    closure,
                                    closure.code.max_scope_depth,
                                )
                            {
                                if bound_len > 0 {
                                    if count_usize > 0 {
                                        std::ptr::copy(
                                            stack_ptr.add(arg_start),
                                            stack_ptr.add(arg_start + bound_len),
                                            count_usize,
                                        );
                                    }
                                    for (i, arg) in bound.arguments.iter().enumerate() {
                                        std::ptr::write(stack_ptr.add(arg_start + i), arg.clone());
                                    }
                                }
                                if is_method {
                                    let old = std::ptr::replace(
                                        stack_ptr.add(return_base),
                                        Value::Undefined,
                                    );
                                    old.fast_drop();
                                }
                                return push_scoped_fast_frame_rust(
                                    run,
                                    heap,
                                    closure,
                                    arg_start,
                                    return_base,
                                    total_count,
                                    max_pushes,
                                    entry_target,
                                    this,
                                    next_pc,
                                    return_target,
                                    parent_hint,
                                );
                            }
                        }
                        if bound_len == 0 {
                            Some((
                                fast_call,
                                entry_target,
                                closure.clone(),
                                bound.target.clone(),
                                this,
                            ))
                        } else {
                            this.fast_drop();
                            None
                        }
                    }
                } else {
                    None
                }
            }
            _ => None,
        };
        let Some((fast_call, entry_target, closure, target_val, this)) = resolved else {
            return helper_call_slow(run, count, method, next_pc, return_target);
        };
        ensure_materialized(run);
        let ctx = &mut (*run).ctx;
        let rt = &mut *ctx.rt;
        let heap = &*ctx.heap;
        let code = closure.code.clone();
        rt.frames.get_unchecked_mut(ctx.top).pc = next_pc;
        std::ptr::write(ctx.stack_ptr.add(callee_at), target_val);
        if is_method {
            let old = std::ptr::replace(ctx.stack_ptr.add(return_base), Value::Undefined);
            old.fast_drop();
        }
        let handler_base = rt.vm_handlers.len() as u32;
        let chain_base = rt.vm_chains.len() as u32;
        let pending_base = rt.vm_pending.len() as u32;
        let iter_base = rt.vm_iters.len() as u32;
        if fast_call == 1 {
            let max_pushes = code.max_pushes as usize;
            let max_scope_depth = code.max_scope_depth;
            let new_top = rt.frames.len();
            let reg_count = code.registers as usize;
            let keep = count_usize.min(code.param_slots.len());
            if count_usize > keep {
                for i in (arg_start + keep)..(arg_start + count_usize) {
                    drop_slot_fast(ctx.stack_ptr.add(i));
                }
            }
            let new_len = arg_start + reg_count;
            if (ctx.stack_end as usize - ctx.stack_ptr as usize)
                < (new_len + max_pushes) * std::mem::size_of::<Value>()
            {
                grow_stack_for_jit(
                    ctx,
                    rt,
                    arg_start + keep,
                    reg_count.saturating_sub(keep) + max_pushes,
                    max_pushes,
                );
            } else {
                ctx.stack_safe_limit = ctx.stack_end.sub(max_pushes);
            }
            fill_undefined_fast(
                ctx.stack_ptr.add(arg_start + keep),
                new_len - (arg_start + keep),
            );
            let pc = code.entry;
            let new_scope_raw = scope_raw(&closure.scope);
            let scope = closure.scope.clone();
            if new_top == rt.frames.capacity() {
                reserve_frame_slot(&mut rt.frames);
            }
            rt.frames.as_mut_ptr().add(new_top).write(Frame {
                code,
                closure: Some(closure),
                pc,
                reg_base: arg_start,
                stack_base: new_len,
                return_base,
                return_target,
                handler_base,
                chain_base,
                pending_base,
                iter_base,
                scope,
                this,
                function: Value::Undefined,
                scopes: 0,
                escaped_scopes: 0,
                flags: FLAG_USES_REGS | FLAG_CALLEE_ON_STACK,
                extra: None,
            });
            rt.frames.set_len(new_top + 1);
            ctx.top = new_top;
            ctx.reg_base = arg_start;
            ctx.max_pushes = max_pushes;
            ctx.sp = ctx.stack_ptr.add(new_len);
            ctx.regs = ctx.stack_ptr.add(arg_start);
            ctx.this_ptr = &rt.frames.get_unchecked(new_top).this as *const Value;
            ctx.next_target = entry_target;
            ctx.fast_limit = compute_fast_limit(rt);
            if max_scope_depth > 0
                && (new_scope_raw == 0
                    || ctx.cached_scope_raw != new_scope_raw
                    || ctx.cached_scope_depth < max_scope_depth)
            {
                fill_scope_cache_fast(
                    ctx,
                    rt,
                    heap,
                    &rt.frames.get_unchecked(new_top).scope,
                    max_scope_depth,
                );
            }
            STATUS_DISPATCH_NEXT
        } else {
            helper_call_scoped(
                ctx,
                rt,
                heap,
                code,
                closure,
                entry_target,
                this,
                arg_start,
                return_base,
                count_usize,
                return_target,
                handler_base,
                chain_base,
                pending_base,
                iter_base,
            )
        }
    }
}

extern "sysv64-unwind" fn helper_new(
    run: *mut JitRun,
    count: u32,
    next_pc: usize,
    return_target: *const u8,
    call_ic: *mut CallIcPair,
) -> u32 {
    unsafe {
        let ctx = &mut (*run).ctx;
        let rt = &*ctx.rt;
        let heap = &*ctx.heap;
        let count_usize = count as usize;
        let stack_ptr = ctx.stack_ptr;
        let sp = ctx.sp;
        let needed_bytes = (count_usize + 1) * std::mem::size_of::<Value>();
        if ctx.fast_depth >= ctx.fast_limit
            || rt.frames.len() + (ctx.fast_depth as usize) >= MAX_FRAMES
            || (sp as usize - stack_ptr as usize) < needed_bytes
        {
            return STATUS_FALLBACK;
        }
        let arg_start_ptr = sp.sub(count_usize);
        let callee_ptr = arg_start_ptr.sub(1);
        let Value::Object(obj) = &*callee_ptr else {
            return STATUS_FALLBACK;
        };
        let Some(ctor_obj) = callee_ref(rt, heap, obj) else {
            return STATUS_FALLBACK;
        };
        let ObjectClass::Function(closure) = &ctor_obj.class else {
            return STATUS_FALLBACK;
        };
        if closure.code.kind != super::ast::FunctionKind::Normal
            || closure.code.is_async
            || closure.code.is_generator
            || closure.code.fast_call != 1
            || count_usize > closure.code.param_slots.len()
            || closure.code.registers > 255
            || closure.code.max_pushes > 4095
        {
            return STATUS_FALLBACK;
        }
        let Some(jit) = closure.code.jit_code.get() else {
            return STATUS_FALLBACK;
        };
        if ctor_obj.shape_id == 0 {
            return STATUS_FALLBACK;
        }
        let Some(proto_slot_idx) = ctor_obj.slot_position("prototype") else {
            return STATUS_FALLBACK;
        };
        let Ok(proto_slot_u32) = u32::try_from(proto_slot_idx) else {
            return STATUS_FALLBACK;
        };
        let Some(Slot::Data(Value::Object(proto))) = ctor_obj.properties.get(proto_slot_idx) else {
            return STATUS_FALLBACK;
        };
        let reg_count = closure.code.registers as usize;
        let max_pushes = closure.code.max_pushes as usize;
        let arg_start =
            (arg_start_ptr as usize - stack_ptr as usize) / std::mem::size_of::<Value>();
        let cap_slots =
            (ctx.stack_end as usize - stack_ptr as usize) / std::mem::size_of::<Value>();
        if arg_start + reg_count + max_pushes > cap_slots {
            return STATUS_FALLBACK;
        }
        let Some(scope_switch) = resolve_fast_scope(ctx, heap, closure) else {
            return STATUS_FALLBACK;
        };
        let entry_target = jit.target(closure.code.entry);
        let proto_handle = proto.clone();
        let param_count = closure.code.param_slots.len();
        populate_call_ic_new(
            heap,
            call_ic,
            obj.raw_bits(),
            entry_target,
            closure,
            ctor_obj.shape_id,
            proto_slot_u32,
        );
        let instance = Value::Object(heap.alloc_object_fast(JsObject::with_prototype(
            Some(proto_handle),
            ObjectClass::Ordinary,
        )));
        push_fast_frame_rust(
            run,
            arg_start,
            arg_start - 1,
            count_usize,
            param_count,
            reg_count,
            max_pushes,
            entry_target,
            instance,
            next_pc,
            return_target,
            scope_switch,
            true,
        )
    }
}

extern "sysv64-unwind" fn helper_call(
    run: *mut JitRun,
    count: u32,
    method: u32,
    next_pc: usize,
    return_target: *const u8,
    call_ic: *mut CallIcPair,
) -> u32 {
    unsafe {
        let ctx = &mut (*run).ctx;
        let rt = &mut *ctx.rt;
        let heap = &*ctx.heap;
        let count_usize = count as usize;
        let is_method = method != 0;
        let stack_ptr = ctx.stack_ptr;
        let sp = ctx.sp;
        let needed_bytes =
            (count_usize + 1 + usize::from(is_method)) * std::mem::size_of::<Value>();
        // fused zero-sync fast path for plain JIT-to-JIT JS calls
        if rt.frames.len() + (ctx.fast_depth as usize) < MAX_FRAMES
            && (sp as usize - stack_ptr as usize) >= needed_bytes
        {
            let arg_start_ptr = sp.sub(count_usize);
            let callee_ptr = arg_start_ptr.sub(1);
            let (fast_call, entry_target, closure) = match &*callee_ptr {
                Value::Object(obj) => match callee_ref(rt, heap, obj) {
                    Some(borrowed) => match &borrowed.class {
                        ObjectClass::Function(closure) => {
                            let fast_call = closure.code.fast_call;
                            if fast_call != 0
                                && let Some(jit) = closure.code.jit_code.get()
                            {
                                let entry_target = jit.target(closure.code.entry);
                                if fast_call == 1 {
                                    populate_call_ic_js(
                                        heap,
                                        call_ic,
                                        obj.raw_bits(),
                                        entry_target,
                                        closure,
                                        count_usize,
                                        is_method,
                                        None,
                                    );
                                    let reg_count = closure.code.registers as usize;
                                    let max_pushes = closure.code.max_pushes as usize;
                                    let arg_start = (arg_start_ptr as usize - stack_ptr as usize)
                                        / std::mem::size_of::<Value>();
                                    let cap_slots = (ctx.stack_end as usize - stack_ptr as usize)
                                        / std::mem::size_of::<Value>();
                                    if ctx.fast_depth < ctx.fast_limit
                                        && arg_start + reg_count + max_pushes <= cap_slots
                                        && let Some(scope_switch) =
                                            resolve_fast_scope(ctx, heap, closure)
                                    {
                                        let return_base = arg_start - 1 - usize::from(is_method);
                                        let raw_this = if is_method {
                                            std::ptr::replace(
                                                stack_ptr.add(return_base),
                                                Value::Undefined,
                                            )
                                        } else {
                                            Value::Undefined
                                        };
                                        let this = if closure.code.uses_lexical_this {
                                            raw_this.fast_drop();
                                            closure.lexical_this().unwrap_or(Value::Undefined)
                                        } else if closure.code.strict_or_arrow
                                            || !matches!(raw_this, Value::Undefined | Value::Null)
                                        {
                                            raw_this
                                        } else {
                                            rt.global_this_value()
                                        };
                                        return push_fast_frame_rust(
                                            run,
                                            arg_start,
                                            return_base,
                                            count_usize,
                                            closure.code.param_slots.len(),
                                            reg_count,
                                            max_pushes,
                                            entry_target,
                                            this,
                                            next_pc,
                                            return_target,
                                            scope_switch,
                                            false,
                                        );
                                    }
                                } else if fast_call == 2 && !closure.code.layout.grows {
                                    populate_call_ic_scoped(
                                        heap,
                                        call_ic,
                                        obj.raw_bits(),
                                        entry_target,
                                        closure,
                                        is_method,
                                        None,
                                    );
                                    let max_pushes = closure.code.max_pushes as usize;
                                    let arg_start = (arg_start_ptr as usize - stack_ptr as usize)
                                        / std::mem::size_of::<Value>();
                                    let cap_slots = (ctx.stack_end as usize - stack_ptr as usize)
                                        / std::mem::size_of::<Value>();
                                    if ctx.fast_depth < ctx.fast_limit
                                        && arg_start + max_pushes <= cap_slots
                                        && let Some(parent_hint) = resolve_parent_scope_hint(
                                            ctx,
                                            heap,
                                            closure,
                                            closure.code.max_scope_depth,
                                        )
                                    {
                                        let return_base = arg_start - 1 - usize::from(is_method);
                                        let raw_this = if is_method {
                                            std::ptr::replace(
                                                stack_ptr.add(return_base),
                                                Value::Undefined,
                                            )
                                        } else {
                                            Value::Undefined
                                        };
                                        let this = if closure.code.uses_lexical_this {
                                            raw_this.fast_drop();
                                            closure.lexical_this().unwrap_or(Value::Undefined)
                                        } else if closure.code.strict_or_arrow
                                            || !matches!(raw_this, Value::Undefined | Value::Null)
                                        {
                                            raw_this
                                        } else {
                                            rt.global_this_value()
                                        };
                                        return push_scoped_fast_frame_rust(
                                            run,
                                            heap,
                                            closure,
                                            arg_start,
                                            return_base,
                                            count_usize,
                                            max_pushes,
                                            entry_target,
                                            this,
                                            next_pc,
                                            return_target,
                                            parent_hint,
                                        );
                                    }
                                }
                                (fast_call, entry_target, closure.clone())
                            } else {
                                return helper_call_slow(
                                    run,
                                    count,
                                    method,
                                    next_pc,
                                    return_target,
                                );
                            }
                        }
                        ObjectClass::Native(native) => {
                            let native_ptr = native.as_ref() as *const Native;
                            populate_call_ic_native(
                                call_ic,
                                obj.raw_bits(),
                                native.as_ref(),
                                is_method,
                            );
                            return helper_call_native(
                                run,
                                count,
                                method,
                                next_pc,
                                return_target,
                                native_ptr,
                            );
                        }
                        ObjectClass::Bound(_) => {
                            let arg_start = (arg_start_ptr as usize - stack_ptr as usize)
                                / std::mem::size_of::<Value>();
                            let callee_at = arg_start - 1;
                            let return_base = callee_at - usize::from(is_method);
                            return helper_call_bound(
                                run,
                                count,
                                method,
                                next_pc,
                                return_target,
                                arg_start,
                                callee_at,
                                return_base,
                                call_ic,
                            );
                        }
                        _ => {
                            return helper_call_slow(run, count, method, next_pc, return_target);
                        }
                    },
                    None => {
                        return helper_call_slow(run, count, method, next_pc, return_target);
                    }
                },
                Value::Builtin(_) => {
                    return helper_call_native(
                        run,
                        count,
                        method,
                        next_pc,
                        return_target,
                        std::ptr::null(),
                    );
                }
                _ => {
                    return helper_call_slow(run, count, method, next_pc, return_target);
                }
            };
            ensure_materialized(run);
            let ctx = &mut (*run).ctx;
            let rt = &mut *ctx.rt;
            let heap = &*ctx.heap;
            let arg_start =
                (arg_start_ptr as usize - stack_ptr as usize) / std::mem::size_of::<Value>();
            let return_base = arg_start - 1 - usize::from(is_method);
            let code = closure.code.clone();
            rt.frames.get_unchecked_mut(ctx.top).pc = next_pc;
            let raw_this = if is_method {
                std::ptr::replace(stack_ptr.add(return_base), Value::Undefined)
            } else {
                Value::Undefined
            };
            let this = if code.uses_lexical_this {
                raw_this.fast_drop();
                closure.lexical_this().unwrap_or(Value::Undefined)
            } else if code.strict_or_arrow || !matches!(raw_this, Value::Undefined | Value::Null) {
                raw_this
            } else {
                rt.global_this_value()
            };
            let handler_base = rt.vm_handlers.len() as u32;
            let chain_base = rt.vm_chains.len() as u32;
            let pending_base = rt.vm_pending.len() as u32;
            let iter_base = rt.vm_iters.len() as u32;
            if fast_call == 1 {
                let max_pushes = code.max_pushes as usize;
                let max_scope_depth = code.max_scope_depth;
                let new_top = rt.frames.len();
                let reg_count = code.registers as usize;
                let keep = count_usize.min(code.param_slots.len());
                if count_usize > keep {
                    for i in (arg_start + keep)..(arg_start + count_usize) {
                        drop_slot_fast(stack_ptr.add(i));
                    }
                }
                let new_len = arg_start + reg_count;
                if (ctx.stack_end as usize - stack_ptr as usize)
                    < (new_len + max_pushes) * std::mem::size_of::<Value>()
                {
                    grow_stack_for_jit(
                        ctx,
                        rt,
                        arg_start + keep,
                        reg_count.saturating_sub(keep) + max_pushes,
                        max_pushes,
                    );
                } else {
                    ctx.stack_safe_limit = ctx.stack_end.sub(max_pushes);
                }
                let base_ptr = ctx.stack_ptr;
                fill_undefined_fast(base_ptr.add(arg_start + keep), new_len - (arg_start + keep));
                let pc = code.entry;
                let new_scope_raw = scope_raw(&closure.scope);
                let scope = closure.scope.clone();
                if new_top == rt.frames.capacity() {
                    reserve_frame_slot(&mut rt.frames);
                }
                rt.frames.as_mut_ptr().add(new_top).write(Frame {
                    code,
                    closure: Some(closure),
                    pc,
                    reg_base: arg_start,
                    stack_base: new_len,
                    return_base,
                    return_target,
                    handler_base,
                    chain_base,
                    pending_base,
                    iter_base,
                    scope,
                    this,
                    function: Value::Undefined,
                    scopes: 0,
                    escaped_scopes: 0,
                    flags: FLAG_USES_REGS | FLAG_CALLEE_ON_STACK,
                    extra: None,
                });
                rt.frames.set_len(new_top + 1);
                ctx.top = new_top;
                ctx.reg_base = arg_start;
                ctx.max_pushes = max_pushes;
                ctx.sp = base_ptr.add(new_len);
                ctx.regs = base_ptr.add(arg_start);
                ctx.this_ptr = &rt.frames.get_unchecked(new_top).this as *const Value;
                ctx.next_target = entry_target;
                ctx.fast_limit = compute_fast_limit(rt);
                if max_scope_depth > 0
                    && (new_scope_raw == 0
                        || ctx.cached_scope_raw != new_scope_raw
                        || ctx.cached_scope_depth < max_scope_depth)
                {
                    fill_scope_cache_fast(
                        ctx,
                        rt,
                        heap,
                        &rt.frames.get_unchecked(new_top).scope,
                        max_scope_depth,
                    );
                }
                return STATUS_DISPATCH_NEXT;
            }
            return helper_call_scoped(
                ctx,
                rt,
                heap,
                code,
                closure,
                entry_target,
                this,
                arg_start,
                return_base,
                count_usize,
                return_target,
                handler_base,
                chain_base,
                pending_base,
                iter_base,
            );
        }
        helper_call_slow(run, count, method, next_pc, return_target)
    }
}

#[inline(never)]
unsafe fn helper_tail_call_slow(run: *mut JitRun, count_usize: usize, try_plain: bool) -> u32 {
    unsafe {
        let ctx = &mut (*run).ctx;
        let rt = &mut *ctx.rt;
        let heap = &*ctx.heap;
        let top = ctx.top;
        let frame_floor = ctx.frame_floor;
        let stack_ptr = ctx.stack_ptr;
        let sp_len = (ctx.sp as usize - stack_ptr as usize) / std::mem::size_of::<Value>();
        let this_at = sp_len - count_usize - 2;
        let frame = rt.frames.get_unchecked(top);
        let saved_return_base = frame.return_base;
        let saved_return_target = frame.return_target;
        let chain_base = frame.chain_base as usize;
        let pending_base = frame.pending_base as usize;
        let iter_base = frame.iter_base as usize;
        // keep caller jit page alive across arbitrary native or js execution in the tail callee
        (*run).prev_code = Some(frame.code.clone());
        let needs_cleanup = (rt.vm_chains.len() > chain_base)
            | (rt.vm_pending.len() > pending_base)
            | (rt.vm_iters.len() > iter_base)
            | (frame.scopes > 0)
            | ((frame.flags & FLAG_OWNS_SCOPE) != 0);
        if needs_cleanup {
            clean_return_slow(ctx, rt, heap, top, chain_base, pending_base, iter_base);
        }
        let frame_ptr = rt.frames.as_mut_ptr().add(top);
        rt.frames.set_len(top);
        std::ptr::drop_in_place(frame_ptr);
        if saved_return_base < this_at {
            let mut cur = stack_ptr.add(saved_return_base);
            let dead_end = stack_ptr.add(this_at);
            while cur < dead_end {
                if !(*cur).is_copy() {
                    drop_value_slow(std::ptr::read(cur));
                }
                cur = cur.add(1);
            }
            std::ptr::copy(
                stack_ptr.add(this_at),
                stack_ptr.add(saved_return_base),
                count_usize + 2,
            );
        }
        rt.vm_stack.set_len(saved_return_base + count_usize + 2);
        rt.steps = ctx.steps;
        if try_plain && rt.jit_call_plain(heap, count_usize, true) {
            rt.frames.get_unchecked_mut(top).return_target = saved_return_target;
            (*run).ctx.steps = rt.steps;
            return try_dispatch_top(run, rt);
        }
        let finished_sync = match rt.jit_call_fast_native(heap, count_usize, true) {
            Ok(FastNativeCall::Done) => true,
            Ok(FastNativeCall::FramePushed) => false,
            Ok(FastNativeCall::FallbackMethod(new_count)) => {
                match rt.jit_call_in_loop_stack(new_count, true) {
                    Ok(()) => rt.frames.len() == top,
                    Err(err) => {
                        (*run).ctx.steps = rt.steps;
                        (*run).error = Some(err);
                        return STATUS_ERR;
                    }
                }
            }
            Ok(FastNativeCall::NotHandled) => match rt.jit_call_in_loop_stack(count_usize, true) {
                Ok(()) => rt.frames.len() == top,
                Err(err) => {
                    (*run).ctx.steps = rt.steps;
                    (*run).error = Some(err);
                    return STATUS_ERR;
                }
            },
            Err(err) => {
                (*run).ctx.steps = rt.steps;
                (*run).error = Some(err);
                return STATUS_ERR;
            }
        };
        if !finished_sync {
            if rt.frames.len() > top {
                rt.frames.get_unchecked_mut(top).return_target = saved_return_target;
            }
            (*run).ctx.steps = rt.steps;
            return try_dispatch_top(run, rt);
        }
        if top == frame_floor {
            let ret_val = rt.vm_stack.pop().unwrap_or(Value::Undefined);
            (*run).ctx.cached_scope_raw = 0;
            (*run).ctx.cached_scope_depth = 0;
            (*run).ctx.steps = rt.steps;
            (*run).result = Some(RunResult::Return(ret_val));
            return STATUS_DONE;
        }
        if !saved_return_target.is_null() {
            let new_top = top - 1;
            let caller = rt.frames.get_unchecked(new_top);
            let max_pushes = caller.code.max_pushes as usize;
            let reg_base = caller.reg_base;
            let max_scope_depth = caller.code.max_scope_depth;
            let caller_scope_raw = scope_raw(&caller.scope);
            let ctx = &mut (*run).ctx;
            ctx.top = new_top;
            ctx.reg_base = reg_base;
            ctx.max_pushes = max_pushes;
            ctx.next_target = saved_return_target;
            sync_to_jit(run, rt, false);
            if max_scope_depth > 0
                && (caller_scope_raw == 0
                    || ctx.cached_scope_raw != caller_scope_raw
                    || ctx.cached_scope_depth < max_scope_depth)
            {
                fill_scope_cache_fast(
                    ctx,
                    rt,
                    heap,
                    &rt.frames.get_unchecked(new_top).scope,
                    max_scope_depth,
                );
            }
            return STATUS_DISPATCH_NEXT;
        }
        (*run).ctx.steps = rt.steps;
        try_dispatch_top(run, rt)
    }
}

#[cfg_attr(not(debug_assertions), inline(always))]
#[cfg_attr(debug_assertions, inline(never))]
#[allow(clippy::too_many_arguments)]
unsafe fn resolve_tail_call_this(
    rt: &ScriptRuntime,
    closure: &Closure,
    this_ptr_slot: *mut Value,
    bound_this: Option<&Value>,
) -> Value {
    unsafe {
        if let Some(bt) = bound_this {
            drop_slot_fast(this_ptr_slot);
            std::ptr::write(this_ptr_slot, Value::Undefined);
            if closure.code.uses_lexical_this {
                closure.lexical_this().unwrap_or(Value::Undefined)
            } else if closure.code.strict_or_arrow || !matches!(bt, Value::Undefined | Value::Null)
            {
                bt.clone()
            } else {
                rt.global_this_value()
            }
        } else {
            let raw_this = std::ptr::replace(this_ptr_slot, Value::Undefined);
            if closure.code.uses_lexical_this {
                raw_this.fast_drop();
                closure.lexical_this().unwrap_or(Value::Undefined)
            } else if closure.code.strict_or_arrow
                || !matches!(raw_this, Value::Undefined | Value::Null)
            {
                raw_this
            } else {
                rt.global_this_value()
            }
        }
    }
}

#[cfg_attr(not(debug_assertions), inline(always))]
#[cfg_attr(debug_assertions, inline(never))]
#[allow(clippy::too_many_arguments)]
unsafe fn try_tail_call_fast_js(
    run: *mut JitRun,
    heap: &Heap,
    callee_bits: u64,
    callee_val: Value,
    closure: &Rc<Closure>,
    entry_target: *const u8,
    ff_ptr: *mut FastFrame,
    caller_ret_base: *mut Value,
    this_ptr_slot: *mut Value,
    arg_start_ptr: *mut Value,
    count_usize: usize,
    bound_this: Option<&Value>,
    bound_args: &[Value],
    call_ic: *mut CallIcPair,
) -> Option<u32> {
    unsafe {
        let ctx = &mut (*run).ctx;
        let reg_count = closure.code.registers as usize;
        let max_pushes = closure.code.max_pushes as usize;
        let new_regs = caller_ret_base.add(1);
        let new_sp = new_regs.add(reg_count);
        if (ctx.stack_end as usize) < (new_sp as usize) + max_pushes * std::mem::size_of::<Value>()
        {
            return None;
        }
        let ff = &mut *ff_ptr;
        let (base_raw, base_depth) = if ff.owned_scope_raw != 0 && ff.scope_restore_count != 0 {
            (ff.saved_cached_scope_raw, ff.saved_cached_scope_depth)
        } else {
            (ctx.cached_scope_raw, ctx.cached_scope_depth)
        };
        let saved_raw = ctx.cached_scope_raw;
        let saved_depth = ctx.cached_scope_depth;
        ctx.cached_scope_raw = base_raw;
        ctx.cached_scope_depth = base_depth;
        let scope_switch = resolve_fast_scope(ctx, heap, closure);
        ctx.cached_scope_raw = saved_raw;
        ctx.cached_scope_depth = saved_depth;
        let scope_switch = scope_switch?;
        let new_this = resolve_tail_call_this(&*ctx.rt, closure, this_ptr_slot, bound_this);
        if bound_args.is_empty() && !call_ic.is_null() {
            populate_call_ic_js(
                heap,
                call_ic,
                callee_bits,
                entry_target,
                closure,
                count_usize,
                true,
                bound_this.map(|_| &new_this),
            );
        }
        release_fast_frame_scope(run, ff);
        let param_count = closure.code.param_slots.len();
        let bound_keep = bound_args.len().min(param_count);
        let keep_total = (bound_args.len() + count_usize).min(param_count);
        let arg_keep = keep_total - bound_keep;
        let mut cur = ff.callee_regs;
        while cur < this_ptr_slot {
            drop_slot_fast(cur);
            cur = cur.add(1);
        }
        if count_usize > arg_keep {
            for i in arg_keep..count_usize {
                drop_slot_fast(arg_start_ptr.add(i));
            }
        }
        std::ptr::replace(&mut ff.callee_this, new_this).fast_drop();
        std::ptr::write(caller_ret_base, callee_val);
        // copy stack args before writing bound args because new_regs + bound_keep can overlap arg_start_ptr
        if arg_keep > 0 {
            std::ptr::copy(arg_start_ptr, new_regs.add(bound_keep), arg_keep);
        }
        for (i, arg) in bound_args.iter().take(bound_keep).enumerate() {
            std::ptr::write(new_regs.add(i), arg.clone());
        }
        fill_undefined_fast(new_regs.add(keep_total), reg_count - keep_total);
        apply_tail_scope_switch(run, ff, scope_switch);
        ff.callee_regs = new_regs;
        ff.callee_reg_count = reg_count as u16;
        ctx.regs = new_regs;
        ctx.sp = new_sp;
        ctx.this_ptr = &ff.callee_this as *const Value;
        ctx.max_pushes = max_pushes;
        ctx.stack_safe_limit = ctx.stack_end.sub(max_pushes);
        ctx.next_target = entry_target;
        Some(STATUS_DISPATCH_NEXT)
    }
}

#[cfg_attr(not(debug_assertions), inline(always))]
#[cfg_attr(debug_assertions, inline(never))]
#[allow(clippy::too_many_arguments)]
unsafe fn commit_tail_scoped_fast_frame(
    run: *mut JitRun,
    heap: &Heap,
    closure: &Closure,
    entry_target: *const u8,
    ff_ptr: *mut FastFrame,
    caller_ret_base: *mut Value,
    this_ptr_slot: *mut Value,
    arg_start_ptr: *mut Value,
    count_usize: usize,
    callee_val: Value,
    new_this: Value,
    parent_hint: ParentScopeHint,
    bound_args: &[Value],
) -> u32 {
    unsafe {
        let ctx = &mut (*run).ctx;
        let code = &closure.code;
        debug_assert!(code.simple_params);
        let max_pushes = code.max_pushes as usize;
        let new_regs = caller_ret_base.add(1);
        let mut slots = heap.alloc_scope_slots(code.layout.names.len(), false);
        fill_scoped_params_args(
            heap,
            code,
            &mut slots,
            bound_args,
            arg_start_ptr,
            count_usize,
        );
        let slot_ptr = slots.as_mut_ptr();
        let slot_len = slots.len();
        let scope = heap.alloc_scope_fast(Scope {
            slots,
            parent: closure.scope.clone(),
            layout: code.layout.clone(),
            extra: Grown::default(),
        });
        let owned_raw = scope.raw_bits();
        let ff = &mut *ff_ptr;
        let mut cur = ff.callee_regs;
        while cur < this_ptr_slot {
            drop_slot_fast(cur);
            cur = cur.add(1);
        }
        std::ptr::replace(&mut ff.callee_this, new_this).fast_drop();
        release_fast_frame_scope(run, ff);
        std::ptr::write(caller_ret_base, callee_val);
        ff.owned_scope_raw = owned_raw;
        ff.flags &= !FF_FLAG_SCOPE_ESCAPED;
        ff.callee_regs = new_regs;
        ff.callee_reg_count = 0;
        let switch = match parent_hint {
            ParentScopeHint::None(0) => FastScopeSwitch::Same,
            ParentScopeHint::None(_) => FastScopeSwitch::Switch1 {
                raw: owned_raw,
                ptr0: slot_ptr,
                len0: slot_len,
            },
            ParentScopeHint::One(p1, l1) => FastScopeSwitch::Switch2 {
                raw: owned_raw,
                ptr0: slot_ptr,
                len0: slot_len,
                ptr1: p1,
                len1: l1,
            },
            ParentScopeHint::Deep(count) => FastScopeSwitch::SwitchDeep {
                raw: owned_raw,
                depth: count,
            },
        };
        apply_tail_scope_switch(run, ff, switch);
        ctx.regs = new_regs;
        ctx.sp = new_regs;
        ctx.this_ptr = &ff.callee_this as *const Value;
        ctx.max_pushes = max_pushes;
        ctx.stack_safe_limit = ctx.stack_end.sub(max_pushes);
        ctx.next_target = entry_target;
        STATUS_DISPATCH_NEXT
    }
}

#[cfg_attr(not(debug_assertions), inline(always))]
#[cfg_attr(debug_assertions, inline(never))]
#[allow(clippy::too_many_arguments)]
unsafe fn try_tail_call_scoped_js(
    run: *mut JitRun,
    heap: &Heap,
    callee_bits: u64,
    callee_val: Value,
    closure: &Rc<Closure>,
    entry_target: *const u8,
    ff_ptr: *mut FastFrame,
    caller_ret_base: *mut Value,
    this_ptr_slot: *mut Value,
    arg_start_ptr: *mut Value,
    count_usize: usize,
    bound_this: Option<&Value>,
    bound_args: &[Value],
    call_ic: *mut CallIcPair,
) -> Option<u32> {
    unsafe {
        let ctx = &mut (*run).ctx;
        let max_pushes = closure.code.max_pushes as usize;
        let new_regs = caller_ret_base.add(1);
        if (ctx.stack_end as usize)
            < (new_regs as usize) + max_pushes * std::mem::size_of::<Value>()
        {
            return None;
        }
        let parent_hint =
            resolve_parent_scope_hint(ctx, heap, closure, closure.code.max_scope_depth)?;
        let new_this = resolve_tail_call_this(&*ctx.rt, closure, this_ptr_slot, bound_this);
        if bound_args.is_empty() && !call_ic.is_null() {
            populate_call_ic_scoped(
                heap,
                call_ic,
                callee_bits,
                entry_target,
                closure,
                true,
                bound_this.map(|_| &new_this),
            );
        }
        Some(commit_tail_scoped_fast_frame(
            run,
            heap,
            closure,
            entry_target,
            ff_ptr,
            caller_ret_base,
            this_ptr_slot,
            arg_start_ptr,
            count_usize,
            callee_val,
            new_this,
            parent_hint,
            bound_args,
        ))
    }
}

extern "sysv64-unwind" fn helper_tail_call_scoped_ic(
    run: *mut JitRun,
    count: u32,
    op_pc: usize,
    return_target: *const u8,
    call_ic: *mut CallIcPair,
    ic: *const CallIc,
) -> u32 {
    unsafe {
        let ctx = &mut (*run).ctx;
        let ic = &*ic;
        let count_usize = count as usize;
        let stack_ptr = ctx.stack_ptr;
        let sp = ctx.sp;
        let needed_bytes = (count_usize + 2) * std::mem::size_of::<Value>();
        if ctx.fast_depth == 0 || (sp as usize - stack_ptr as usize) < needed_bytes {
            return helper_tail_call(run, count, op_pc, return_target, call_ic);
        }
        let fast_idx = ctx.fast_depth as usize - 1;
        let ff_ptr = ctx.fast_frames.add(fast_idx);
        let caller_ret_base = (*ff_ptr).caller_return_base;
        let new_regs = caller_ret_base.add(1);
        let max_pushes = ic.max_pushes as usize;
        if ((*ff_ptr).flags & FF_FLAG_CONSTRUCT) != 0
            || (*ff_ptr).handler_base != ctx.handler_len
            || (*ff_ptr).iter_base != ctx.iter_len
            || (*ff_ptr).pending_count != 0
            || (ctx.stack_end as usize)
                < (new_regs as usize) + max_pushes * std::mem::size_of::<Value>()
        {
            return helper_tail_call(run, count, op_pc, return_target, call_ic);
        }
        let arg_start_ptr = sp.sub(count_usize);
        let callee_ptr = arg_start_ptr.sub(1);
        let this_ptr_slot = callee_ptr.sub(1);
        let closure = &*(ic.scope_raw as *const Closure);
        let new_this = if (ic.flags & CALL_IC_FLAG_BOUND_THIS) != 0 {
            drop_slot_fast(this_ptr_slot);
            std::ptr::write(this_ptr_slot, Value::Undefined);
            std::mem::transmute::<[u64; 2], Value>(ic.bound_this)
        } else {
            let raw_this = std::ptr::replace(this_ptr_slot, Value::Undefined);
            if (ic.flags & CALL_IC_FLAG_STRICT) != 0
                || !matches!(raw_this, Value::Undefined | Value::Null)
            {
                raw_this
            } else {
                (*ctx.rt).global_this_value()
            }
        };
        let limit = (ic.max_scope_depth as usize).min(SCOPE_CACHE_DEPTH);
        let parent_hint = match limit {
            0 | 1 => ParentScopeHint::None(limit as u8),
            2 => ParentScopeHint::One(ic.scope_ptr0, ic.scope_len0),
            _ => ParentScopeHint::Deep(limit as u8),
        };
        let callee_val = std::ptr::replace(callee_ptr, Value::Undefined);
        commit_tail_scoped_fast_frame(
            run,
            &*ctx.heap,
            closure,
            ic.target_ptr,
            ff_ptr,
            caller_ret_base,
            this_ptr_slot,
            arg_start_ptr,
            count_usize,
            callee_val,
            new_this,
            parent_hint,
            &[],
        )
    }
}

#[cfg_attr(not(debug_assertions), inline(always))]
#[cfg_attr(debug_assertions, inline(never))]
#[allow(clippy::too_many_arguments)]
unsafe fn try_tail_call_fast_frame_inner(
    run: *mut JitRun,
    heap: &Heap,
    ff_ptr: *mut FastFrame,
    caller_ret_base: *mut Value,
    this_ptr_slot: *mut Value,
    callee_ptr: *mut Value,
    arg_start_ptr: *mut Value,
    count_usize: usize,
    call_ic: *mut CallIcPair,
) -> Option<u32> {
    unsafe {
        let ctx = &mut (*run).ctx;
        match &*callee_ptr {
            Value::Object(obj) => {
                let borrowed = callee_ref(&*ctx.rt, heap, obj)?;
                match &borrowed.class {
                    ObjectClass::Function(closure)
                        if closure.code.fast_call == 1
                            && let Some(entry_target) =
                                resolve_closure_jit_entry(heap, &closure.code) =>
                    {
                        return try_tail_call_fast_js(
                            run,
                            heap,
                            obj.raw_bits(),
                            Value::Object(obj.clone()),
                            closure,
                            entry_target,
                            ff_ptr,
                            caller_ret_base,
                            this_ptr_slot,
                            arg_start_ptr,
                            count_usize,
                            None,
                            &[],
                            call_ic,
                        );
                    }
                    ObjectClass::Function(closure)
                        if closure.code.fast_call == 2
                            && !closure.code.layout.grows
                            && let Some(entry_target) =
                                resolve_closure_jit_entry(heap, &closure.code) =>
                    {
                        return try_tail_call_scoped_js(
                            run,
                            heap,
                            obj.raw_bits(),
                            Value::Object(obj.clone()),
                            closure,
                            entry_target,
                            ff_ptr,
                            caller_ret_base,
                            this_ptr_slot,
                            arg_start_ptr,
                            count_usize,
                            None,
                            &[],
                            call_ic,
                        );
                    }
                    ObjectClass::Bound(bound)
                        if bound.arguments.len() <= 8
                            && let Value::Object(target_h) = &bound.target
                            && let Some(target_obj) = callee_ref(&*ctx.rt, heap, target_h)
                            && let ObjectClass::Function(closure) = &target_obj.class
                            && (closure.code.fast_call == 1
                                || (closure.code.fast_call == 2 && !closure.code.layout.grows))
                            && let Some(entry_target) =
                                resolve_closure_jit_entry(heap, &closure.code) =>
                    {
                        if closure.code.fast_call == 1 {
                            return try_tail_call_fast_js(
                                run,
                                heap,
                                obj.raw_bits(),
                                Value::Object(obj.clone()),
                                closure,
                                entry_target,
                                ff_ptr,
                                caller_ret_base,
                                this_ptr_slot,
                                arg_start_ptr,
                                count_usize,
                                Some(&bound.this),
                                &bound.arguments,
                                call_ic,
                            );
                        }
                        return try_tail_call_scoped_js(
                            run,
                            heap,
                            obj.raw_bits(),
                            Value::Object(obj.clone()),
                            closure,
                            entry_target,
                            ff_ptr,
                            caller_ret_base,
                            this_ptr_slot,
                            arg_start_ptr,
                            count_usize,
                            Some(&bound.this),
                            &bound.arguments,
                            call_ic,
                        );
                    }
                    ObjectClass::Native(native) => {
                        let native_ptr = native.as_ref() as *const Native;
                        populate_call_ic_native(call_ic, obj.raw_bits(), native.as_ref(), true);
                        if try_fast_leaf_native(ctx, heap, count_usize, true, native_ptr) {
                            return Some(pop_fast_frame_after_leaf(run));
                        }
                    }
                    _ => {}
                }
            }
            Value::Builtin(_)
                if try_fast_leaf_native(ctx, heap, count_usize, true, std::ptr::null()) =>
            {
                return Some(pop_fast_frame_after_leaf(run));
            }
            _ => {}
        }
        None
    }
}

#[cfg_attr(not(debug_assertions), inline(always))]
#[cfg_attr(debug_assertions, inline(never))]
unsafe fn try_tail_call_fast_frame(
    run: *mut JitRun,
    count_usize: usize,
    call_ic: *mut CallIcPair,
) -> Option<u32> {
    unsafe {
        let ctx = &mut (*run).ctx;
        let heap = &*ctx.heap;
        let stack_ptr = ctx.stack_ptr;
        let sp = ctx.sp;
        let needed_bytes = (count_usize + 2) * std::mem::size_of::<Value>();
        if (sp as usize - stack_ptr as usize) < needed_bytes {
            return None;
        }
        let arg_start_ptr = sp.sub(count_usize);
        let callee_ptr = arg_start_ptr.sub(1);
        let this_ptr_slot = callee_ptr.sub(1);
        let fast_idx = ctx.fast_depth as usize - 1;
        let ff_ptr = ctx.fast_frames.add(fast_idx);
        if ((*ff_ptr).flags & FF_FLAG_CONSTRUCT) != 0
            || (*ff_ptr).handler_base != ctx.handler_len
            || (*ff_ptr).iter_base != ctx.iter_len
            || (*ff_ptr).pending_count != 0
        {
            return None;
        }
        let caller_ret_base = (*ff_ptr).caller_return_base;
        let call_apply = if let Value::Object(obj) = &*callee_ptr
            && let Some(borrowed) = callee_ref(&*ctx.rt, heap, obj)
            && let ObjectClass::Native(native) = &borrowed.class
            && matches!(
                native.as_ref(),
                Native::FunctionCall | Native::FunctionApply
            ) {
            Some((obj.raw_bits(), native.as_ref() as *const Native))
        } else {
            None
        };
        if let Some((callee_bits, native_ptr)) = call_apply {
            populate_call_ic_native(call_ic, callee_bits, &*native_ptr, true);
            if let Some((new_count, _)) = try_rewrite_function_call_apply(
                ctx,
                heap,
                &*native_ptr,
                this_ptr_slot,
                callee_ptr,
                arg_start_ptr,
                count_usize,
            ) {
                if let Some(status) = try_tail_call_fast_frame_inner(
                    run,
                    heap,
                    ff_ptr,
                    caller_ret_base,
                    this_ptr_slot,
                    callee_ptr,
                    arg_start_ptr,
                    new_count,
                    std::ptr::null_mut(),
                ) {
                    return Some(status);
                }
                ensure_materialized(run);
                return Some(helper_tail_call_slow(run, new_count, true));
            }
            return None;
        }
        try_tail_call_fast_frame_inner(
            run,
            heap,
            ff_ptr,
            caller_ret_base,
            this_ptr_slot,
            callee_ptr,
            arg_start_ptr,
            count_usize,
            call_ic,
        )
    }
}

extern "sysv64-unwind" fn helper_tail_call(
    run: *mut JitRun,
    count: u32,
    op_pc: usize,
    return_target: *const u8,
    call_ic: *mut CallIcPair,
) -> u32 {
    unsafe {
        let ctx = &mut (*run).ctx;
        let count_usize = count as usize;
        if ctx.fast_depth > 0
            && let Some(status) = try_tail_call_fast_frame(run, count_usize, call_ic)
        {
            return status;
        }
        ensure_materialized(run);
        let ctx = &mut (*run).ctx;
        let rt = &mut *ctx.rt;
        let heap = &*ctx.heap;
        let top = ctx.top;
        let frame = rt.frames.get_unchecked(top);
        let eligible = !frame.construct()
            && !frame.is_eval()
            && (frame.flags & FLAG_CALLBACK_REUSE) == 0
            && rt.vm_handlers.len() == frame.handler_base as usize;
        if !eligible {
            return helper_call(
                run,
                count,
                1,
                op_pc + 1,
                return_target,
                std::ptr::null_mut(),
            );
        }
        let stack_ptr = ctx.stack_ptr;
        let sp = ctx.sp;
        let needed_bytes = (count_usize + 2) * std::mem::size_of::<Value>();
        if (sp as usize - stack_ptr as usize) < needed_bytes {
            return helper_step_op(run, op_pc, 0);
        }
        let mut count_usize = count_usize;
        let mut call_ic = call_ic;
        let arg_start_ptr = sp.sub(count_usize);
        let callee_ptr = arg_start_ptr.sub(1);
        let this_ptr_slot = callee_ptr.sub(1);
        let call_apply = if let Value::Object(obj) = &*callee_ptr
            && let Some(borrowed) = callee_ref(rt, heap, obj)
            && let ObjectClass::Native(native) = &borrowed.class
            && matches!(
                native.as_ref(),
                Native::FunctionCall | Native::FunctionApply
            ) {
            Some((obj.raw_bits(), native.as_ref() as *const Native))
        } else {
            None
        };
        if let Some((callee_bits, native_ptr)) = call_apply {
            populate_call_ic_native(call_ic, callee_bits, &*native_ptr, true);
            if let Some((new_count, _)) = try_rewrite_function_call_apply(
                ctx,
                heap,
                &*native_ptr,
                this_ptr_slot,
                callee_ptr,
                arg_start_ptr,
                count_usize,
            ) {
                count_usize = new_count;
                call_ic = std::ptr::null_mut();
            }
        }
        struct BoundArgStash {
            len: u8,
            items: [std::mem::MaybeUninit<Value>; 8],
        }
        impl BoundArgStash {
            const EMPTY: Self = Self {
                len: 0,
                items: [const { std::mem::MaybeUninit::uninit() }; 8],
            };
            #[inline(always)]
            fn from_slice(args: &[Value]) -> Self {
                let mut stash = Self::EMPTY;
                stash.len = args.len() as u8;
                for (i, arg) in args.iter().enumerate() {
                    stash.items[i].write(arg.clone());
                }
                stash
            }
            #[inline(always)]
            fn as_slice(&self) -> &[Value] {
                unsafe {
                    std::slice::from_raw_parts(
                        self.items.as_ptr() as *const Value,
                        self.len as usize,
                    )
                }
            }
            #[inline(always)]
            unsafe fn write_into(&mut self, dst: *mut Value, keep: usize) {
                let n = self.len as usize;
                self.len = 0;
                for (i, slot) in self.items.iter_mut().take(keep).enumerate() {
                    unsafe { std::ptr::write(dst.add(i), slot.assume_init_read()) };
                }
                for slot in self.items.iter_mut().take(n).skip(keep) {
                    unsafe { slot.assume_init_drop() };
                }
            }
            #[inline(always)]
            fn push_into(&mut self, dst: &mut Vec<Value>) {
                let n = self.len as usize;
                self.len = 0;
                for slot in self.items.iter_mut().take(n) {
                    dst.push(unsafe { slot.assume_init_read() });
                }
            }
        }
        impl Drop for BoundArgStash {
            #[inline(always)]
            fn drop(&mut self) {
                if self.len == 0 {
                    return;
                }
                for slot in self.items.iter_mut().take(self.len as usize) {
                    unsafe { slot.assume_init_drop() };
                }
            }
        }
        enum TailTarget {
            Js {
                fast_call: u8,
                entry_target: *const u8,
                closure: Rc<Closure>,
                callee_val: Value,
                bound_this: Option<Value>,
                bound_args: BoundArgStash,
            },
            LeafNative(*const Native),
            Slow,
        }
        let target = match &*callee_ptr {
            Value::Object(obj) => match callee_ref(rt, heap, obj) {
                Some(borrowed) => match &borrowed.class {
                    ObjectClass::Function(closure) => {
                        let fast_call = closure.code.fast_call;
                        if fast_call != 0
                            && (fast_call == 1 || !closure.code.layout.grows)
                            && let Some(entry_target) =
                                resolve_closure_jit_entry(heap, &closure.code)
                        {
                            if fast_call == 1 {
                                populate_call_ic_js(
                                    heap,
                                    call_ic,
                                    obj.raw_bits(),
                                    entry_target,
                                    closure,
                                    count_usize,
                                    true,
                                    None,
                                );
                            } else {
                                populate_call_ic_scoped(
                                    heap,
                                    call_ic,
                                    obj.raw_bits(),
                                    entry_target,
                                    closure,
                                    true,
                                    None,
                                );
                            }
                            TailTarget::Js {
                                fast_call,
                                entry_target,
                                closure: closure.clone(),
                                callee_val: Value::Object(obj.clone()),
                                bound_this: None,
                                bound_args: BoundArgStash::EMPTY,
                            }
                        } else {
                            TailTarget::Slow
                        }
                    }
                    ObjectClass::Bound(bound) if bound.arguments.len() <= 8 => {
                        if let Value::Object(target_h) = &bound.target
                            && let Some(target_obj) = callee_ref(rt, heap, target_h)
                            && let ObjectClass::Function(closure) = &target_obj.class
                            && closure.code.fast_call != 0
                            && (closure.code.fast_call == 1 || !closure.code.layout.grows)
                            && let Some(entry_target) =
                                resolve_closure_jit_entry(heap, &closure.code)
                        {
                            let bound_len = bound.arguments.len();
                            if bound_len == 0 {
                                let resolved_this = if closure.code.uses_lexical_this {
                                    closure.lexical_this().unwrap_or(Value::Undefined)
                                } else if closure.code.strict_or_arrow
                                    || !matches!(bound.this, Value::Undefined | Value::Null)
                                {
                                    bound.this.clone()
                                } else {
                                    rt.global_this_value()
                                };
                                if closure.code.fast_call == 1 {
                                    populate_call_ic_js(
                                        heap,
                                        call_ic,
                                        obj.raw_bits(),
                                        entry_target,
                                        closure,
                                        count_usize,
                                        true,
                                        Some(&resolved_this),
                                    );
                                } else {
                                    populate_call_ic_scoped(
                                        heap,
                                        call_ic,
                                        obj.raw_bits(),
                                        entry_target,
                                        closure,
                                        true,
                                        Some(&resolved_this),
                                    );
                                }
                                resolved_this.fast_drop();
                            }
                            TailTarget::Js {
                                fast_call: closure.code.fast_call,
                                entry_target,
                                closure: closure.clone(),
                                callee_val: bound.target.clone(),
                                bound_this: Some(bound.this.clone()),
                                bound_args: BoundArgStash::from_slice(&bound.arguments),
                            }
                        } else {
                            TailTarget::Slow
                        }
                    }
                    ObjectClass::Native(native) => {
                        populate_call_ic_native(call_ic, obj.raw_bits(), native.as_ref(), true);
                        TailTarget::LeafNative(native.as_ref() as *const Native)
                    }
                    _ => TailTarget::Slow,
                },
                None => TailTarget::Slow,
            },
            Value::Builtin(_) => TailTarget::LeafNative(std::ptr::null()),
            _ => TailTarget::Slow,
        };
        match target {
            TailTarget::LeafNative(resolved_native) => {
                if try_fast_leaf_native(ctx, heap, count_usize, true, resolved_native) {
                    return helper_return(run, op_pc + 1);
                }
                helper_tail_call_slow(run, count_usize, false)
            }
            TailTarget::Slow => helper_tail_call_slow(run, count_usize, true),
            TailTarget::Js {
                fast_call,
                entry_target,
                closure,
                callee_val,
                bound_this,
                mut bound_args,
            } => {
                let bound_len = bound_args.len as usize;
                let raw_this = match bound_this {
                    Some(bt) => {
                        let old = std::ptr::replace(this_ptr_slot, Value::Undefined);
                        old.fast_drop();
                        bt
                    }
                    None => std::ptr::replace(this_ptr_slot, Value::Undefined),
                };
                let frame = rt.frames.get_unchecked(top);
                let saved_return_base = frame.return_base;
                let saved_return_target = frame.return_target;
                let handler_base = frame.handler_base;
                let chain_base = frame.chain_base;
                let pending_base = frame.pending_base;
                let iter_base = frame.iter_base;
                let needs_cleanup = (rt.vm_chains.len() > chain_base as usize)
                    | (rt.vm_pending.len() > pending_base as usize)
                    | (rt.vm_iters.len() > iter_base as usize)
                    | (frame.scopes > 0)
                    | ((frame.flags & FLAG_OWNS_SCOPE) != 0);
                if needs_cleanup {
                    clean_return_slow(
                        ctx,
                        rt,
                        heap,
                        top,
                        chain_base as usize,
                        pending_base as usize,
                        iter_base as usize,
                    );
                }
                let frame_ptr = rt.frames.as_mut_ptr().add(top);
                rt.frames.set_len(top);
                if let Some(keep_code) = Frame::drop_in_place_keep_unique_code(frame_ptr) {
                    (*run).prev_code = Some(keep_code);
                }
                let arg_start =
                    (arg_start_ptr as usize - stack_ptr as usize) / std::mem::size_of::<Value>();
                let this_at = arg_start - 2;
                let mut cur = stack_ptr.add(saved_return_base);
                let dead_end = stack_ptr.add(this_at);
                while cur < dead_end {
                    drop_slot_fast(cur);
                    cur = cur.add(1);
                }
                let code = closure.code.clone();
                let this = if code.uses_lexical_this {
                    raw_this.fast_drop();
                    closure.lexical_this().unwrap_or(Value::Undefined)
                } else if code.strict_or_arrow
                    || !matches!(raw_this, Value::Undefined | Value::Null)
                {
                    raw_this
                } else {
                    rt.global_this_value()
                };
                let new_reg_base = saved_return_base + 1;
                if fast_call == 1 {
                    let max_pushes = code.max_pushes as usize;
                    let max_scope_depth = code.max_scope_depth;
                    let reg_count = code.registers as usize;
                    let param_count = code.param_slots.len();
                    let bound_keep = bound_len.min(param_count);
                    let keep = (bound_len + count_usize).min(param_count);
                    let arg_keep = keep - bound_keep;
                    if count_usize > arg_keep {
                        for i in (arg_start + arg_keep)..(arg_start + count_usize) {
                            drop_slot_fast(stack_ptr.add(i));
                        }
                    }
                    std::ptr::write(stack_ptr.add(saved_return_base), callee_val);
                    if arg_keep > 0 {
                        std::ptr::copy(
                            stack_ptr.add(arg_start),
                            stack_ptr.add(new_reg_base + bound_keep),
                            arg_keep,
                        );
                    }
                    bound_args.write_into(stack_ptr.add(new_reg_base), bound_keep);
                    let new_len = new_reg_base + reg_count;
                    if (ctx.stack_end as usize - stack_ptr as usize)
                        < (new_len + max_pushes) * std::mem::size_of::<Value>()
                    {
                        grow_stack_for_jit(
                            ctx,
                            rt,
                            new_reg_base + keep,
                            reg_count.saturating_sub(keep) + max_pushes,
                            max_pushes,
                        );
                    } else {
                        ctx.stack_safe_limit = ctx.stack_end.sub(max_pushes);
                    }
                    let base_ptr = ctx.stack_ptr;
                    fill_undefined_fast(
                        base_ptr.add(new_reg_base + keep),
                        new_len - (new_reg_base + keep),
                    );
                    let pc = code.entry;
                    let new_scope_raw = scope_raw(&closure.scope);
                    let scope = closure.scope.clone();
                    rt.frames.as_mut_ptr().add(top).write(Frame {
                        code,
                        closure: Some(closure),
                        pc,
                        reg_base: new_reg_base,
                        stack_base: new_len,
                        return_base: saved_return_base,
                        return_target: saved_return_target,
                        handler_base,
                        chain_base,
                        pending_base,
                        iter_base,
                        scope,
                        this,
                        function: Value::Undefined,
                        scopes: 0,
                        escaped_scopes: 0,
                        flags: FLAG_USES_REGS | FLAG_CALLEE_ON_STACK,
                        extra: None,
                    });
                    rt.frames.set_len(top + 1);
                    ctx.top = top;
                    ctx.reg_base = new_reg_base;
                    ctx.max_pushes = max_pushes;
                    ctx.sp = base_ptr.add(new_len);
                    ctx.regs = base_ptr.add(new_reg_base);
                    ctx.this_ptr = &rt.frames.get_unchecked(top).this as *const Value;
                    ctx.next_target = entry_target;
                    if max_scope_depth > 0
                        && (new_scope_raw == 0
                            || ctx.cached_scope_raw != new_scope_raw
                            || ctx.cached_scope_depth < max_scope_depth)
                    {
                        fill_scope_cache_fast(
                            ctx,
                            rt,
                            heap,
                            &rt.frames.get_unchecked(top).scope,
                            max_scope_depth,
                        );
                    }
                    return STATUS_DISPATCH_NEXT;
                }
                let mut slots = heap.alloc_scope_slots(code.layout.names.len(), false);
                let max_pushes = code.max_pushes as usize;
                let max_scope_depth = code.max_scope_depth;
                let initial_stack = if code.simple_params {
                    fill_scoped_params_args(
                        heap,
                        &code,
                        &mut slots,
                        bound_args.as_slice(),
                        stack_ptr.add(arg_start),
                        count_usize,
                    );
                    std::ptr::write(stack_ptr.add(saved_return_base), callee_val);
                    let cap_slots = (ctx.stack_end as usize - ctx.stack_ptr as usize)
                        / std::mem::size_of::<Value>();
                    if new_reg_base + max_pushes > cap_slots {
                        grow_stack_for_jit(ctx, rt, new_reg_base, max_pushes, max_pushes);
                    } else {
                        ctx.stack_safe_limit = ctx.stack_end.sub(max_pushes);
                    }
                    0usize
                } else {
                    for (slot, kind) in slots.iter_mut().zip(code.layout.kinds.iter()) {
                        if *kind == super::compiler::BindingKind::Param {
                            std::ptr::write(slot, Value::Uninitialized);
                        }
                    }
                    let total_count = bound_len + count_usize;
                    let args_vec = if total_count == 0 {
                        Vec::new()
                    } else {
                        let mut v = Vec::with_capacity(total_count);
                        bound_args.push_into(&mut v);
                        if count_usize > 0 {
                            let start = v.len();
                            std::ptr::copy_nonoverlapping(
                                stack_ptr.add(arg_start),
                                v.as_mut_ptr().add(start),
                                count_usize,
                            );
                            v.set_len(total_count);
                        }
                        v
                    };
                    let args_array = heap.alloc_array_fast(ArrayData::from(args_vec));
                    std::ptr::write(stack_ptr.add(saved_return_base), callee_val);
                    let cap_slots = (ctx.stack_end as usize - ctx.stack_ptr as usize)
                        / std::mem::size_of::<Value>();
                    if new_reg_base + 1 + max_pushes > cap_slots {
                        grow_stack_for_jit(ctx, rt, new_reg_base, 1 + max_pushes, max_pushes);
                    } else {
                        ctx.stack_safe_limit = ctx.stack_end.sub(max_pushes);
                    }
                    std::ptr::write(ctx.stack_ptr.add(new_reg_base), Value::Array(args_array));
                    1usize
                };
                let grows = code.layout.grows;
                let (slot_ptr, slot_len) = if grows {
                    (std::ptr::null_mut(), 0usize)
                } else {
                    (slots.as_mut_ptr(), slots.len())
                };
                let parent_raw = scope_raw(&closure.scope);
                let scope = heap.alloc_scope_fast(Scope {
                    slots,
                    parent: closure.scope.clone(),
                    layout: code.layout.clone(),
                    extra: Grown::default(),
                });
                let new_scope_raw = scope.raw_bits();
                let pc = code.entry;
                rt.frames.as_mut_ptr().add(top).write(Frame {
                    code,
                    closure: Some(closure),
                    pc,
                    reg_base: new_reg_base,
                    stack_base: new_reg_base,
                    return_base: saved_return_base,
                    return_target: saved_return_target,
                    handler_base,
                    chain_base,
                    pending_base,
                    iter_base,
                    scope: Some(scope),
                    this,
                    function: Value::Undefined,
                    scopes: 0,
                    escaped_scopes: 0,
                    flags: FLAG_OWNS_SCOPE | FLAG_CALLEE_ON_STACK,
                    extra: None,
                });
                rt.frames.set_len(top + 1);
                ctx.top = top;
                ctx.reg_base = new_reg_base;
                ctx.max_pushes = max_pushes;
                ctx.sp = ctx.stack_ptr.add(new_reg_base + initial_stack);
                ctx.regs = ctx.stack_ptr.add(new_reg_base);
                ctx.this_ptr = &rt.frames.get_unchecked(top).this as *const Value;
                ctx.next_target = entry_target;
                if max_scope_depth > 0 {
                    let needed = (max_scope_depth as usize).min(SCOPE_CACHE_DEPTH);
                    if parent_raw != 0
                        && ctx.cached_scope_raw == parent_raw
                        && ctx.cached_scope_depth as usize + 1 >= needed
                    {
                        let new_depth =
                            (ctx.cached_scope_depth as usize + 1).min(SCOPE_CACHE_DEPTH);
                        for i in (1..new_depth).rev() {
                            *ctx.scope_ptrs.get_unchecked_mut(i) =
                                *ctx.scope_ptrs.get_unchecked(i - 1);
                            *ctx.scope_lens.get_unchecked_mut(i) =
                                *ctx.scope_lens.get_unchecked(i - 1);
                        }
                        ctx.scope_ptrs[0] = slot_ptr;
                        ctx.scope_lens[0] = slot_len;
                        ctx.cached_scope_raw = new_scope_raw;
                        ctx.cached_scope_depth = new_depth as u8;
                    } else if max_scope_depth == 1 {
                        ctx.scope_ptrs[0] = slot_ptr;
                        ctx.scope_lens[0] = slot_len;
                        ctx.cached_scope_raw = new_scope_raw;
                        ctx.cached_scope_depth = 1;
                    } else {
                        fill_scope_cache_fast(
                            ctx,
                            rt,
                            heap,
                            &rt.frames.get_unchecked(top).scope,
                            max_scope_depth,
                        );
                    }
                }
                STATUS_DISPATCH_NEXT
            }
        }
    }
}

#[inline(never)]
unsafe fn clean_return_slow(
    ctx: &mut JitCtx,
    rt: &mut ScriptRuntime,
    heap: &Heap,
    top: usize,
    chain_base: usize,
    pending_base: usize,
    iter_base: usize,
) {
    unsafe {
        let frame = rt.frames.get_unchecked_mut(top);
        let has_extras = (rt.vm_chains.len() > chain_base)
            | (rt.vm_pending.len() > pending_base)
            | (rt.vm_iters.len() > iter_base)
            | (frame.scopes > 0);
        if has_extras {
            if rt.vm_chains.len() > chain_base {
                rt.vm_chains.truncate(chain_base);
                ctx.chain_len = chain_base as u32;
            }
            if rt.vm_pending.len() > pending_base {
                rt.vm_pending.truncate(pending_base);
            }
            if rt.vm_iters.len() > iter_base {
                rt.vm_iters.truncate(iter_base);
                ctx.iter_len = iter_base as u32;
            }
            let frame = rt.frames.get_unchecked_mut(top);
            if frame.scopes > 0 {
                ScriptRuntime::jit_restore_scopes(heap, frame);
            }
            ctx.cached_scope_raw = 0;
            ctx.cached_scope_depth = 0;
            let frame = rt.frames.get_unchecked_mut(top);
            if (frame.flags & FLAG_OWNS_SCOPE) != 0
                && frame.escaped_scopes == 0
                && let Some(scope) = frame.scope.take()
            {
                heap.free_scope_fast(scope);
            }
        } else if (frame.flags & FLAG_OWNS_SCOPE) != 0 {
            let popped_raw = scope_raw(&frame.scope);
            let matched = popped_raw != 0 && ctx.cached_scope_raw == popped_raw;
            let parent_raw = if frame.escaped_scopes == 0
                && let Some(scope) = frame.scope.take()
            {
                heap.free_scope_and_parent_raw(scope)
            } else if matched && ctx.cached_scope_depth >= 2 {
                frame
                    .scope
                    .as_ref()
                    .and_then(|s| heap.scope_at_ref(s, 0).map(|sc| scope_raw(&sc.parent)))
                    .unwrap_or(0)
            } else {
                0
            };
            if matched {
                let depth = ctx.cached_scope_depth as usize;
                if depth >= 2 && parent_raw != 0 {
                    for i in 0..(depth - 1) {
                        *ctx.scope_ptrs.get_unchecked_mut(i) = *ctx.scope_ptrs.get_unchecked(i + 1);
                        *ctx.scope_lens.get_unchecked_mut(i) = *ctx.scope_lens.get_unchecked(i + 1);
                    }
                    ctx.cached_scope_raw = parent_raw;
                    ctx.cached_scope_depth = (depth - 1) as u8;
                } else {
                    ctx.cached_scope_raw = 0;
                    ctx.cached_scope_depth = 0;
                }
            }
        }
    }
}

#[cold]
#[inline(never)]
unsafe fn helper_return_slow(run: *mut JitRun, next_pc: usize) -> u32 {
    unsafe {
        let rt = sync_from_jit(run);
        let top = (*run).ctx.top;
        let frame_floor = (*run).ctx.frame_floor;
        let heap = &*(*run).ctx.heap;
        rt.frames.get_unchecked_mut(top).pc = next_pc;
        match rt.jit_return(heap, top, frame_floor) {
            Ok((Some(res), finished_code)) => {
                if let Some(code) = finished_code {
                    (*run).prev_code = Some(code);
                }
                (*run).ctx.cached_scope_raw = 0;
                (*run).ctx.cached_scope_depth = 0;
                (*run).result = Some(res);
                STATUS_DONE
            }
            Ok((None, finished_code)) => {
                if let Some(code) = finished_code {
                    // keep returning function's executable page alive across tail-jump into caller
                    (*run).prev_code = Some(code);
                }
                try_dispatch_top(run, rt)
            }
            Err(err) => {
                (*run).error = Some(err);
                STATUS_ERR
            }
        }
    }
}

extern "sysv64-unwind" fn helper_return(run: *mut JitRun, next_pc: usize) -> u32 {
    unsafe {
        ensure_materialized(run);
        let ctx = &mut (*run).ctx;
        let rt = &mut *ctx.rt;
        let top = ctx.top;
        let heap = &*ctx.heap;
        let frame = rt.frames.get_unchecked_mut(top);
        let return_target = frame.return_target;
        let at_floor = top == ctx.frame_floor;
        if (at_floor || !return_target.is_null())
            && rt.vm_handlers.len() == frame.handler_base as usize
            && !frame.construct()
        {
            let return_base = frame.return_base;
            let reg_base = frame.reg_base;
            let chain_base = frame.chain_base as usize;
            let pending_base = frame.pending_base as usize;
            let iter_base = frame.iter_base as usize;
            let drop_end = ctx.sp.sub(1);
            let ret_val = std::ptr::read(drop_end);
            let stack_ptr = ctx.stack_ptr;
            #[cfg(debug_assertions)]
            for i in return_base..reg_base {
                debug_assert!((*stack_ptr.add(i)).is_copy());
            }
            // slots in return_base..reg_base hold only Copy receiver/callee placeholders
            let mut cur = stack_ptr.add(reg_base);
            while cur < drop_end {
                drop_slot_fast(cur);
                cur = cur.add(1);
            }
            let has_extras = (rt.vm_chains.len() > chain_base)
                | (rt.vm_pending.len() > pending_base)
                | (rt.vm_iters.len() > iter_base)
                | (frame.scopes > 0);
            if has_extras {
                clean_return_slow(ctx, rt, heap, top, chain_base, pending_base, iter_base);
            } else if (frame.flags & FLAG_OWNS_SCOPE) != 0 {
                let popped_raw = scope_raw(&frame.scope);
                let matched = popped_raw != 0 && ctx.cached_scope_raw == popped_raw;
                let parent_raw = if frame.escaped_scopes == 0
                    && let Some(scope) = frame.scope.take()
                {
                    heap.free_scope_and_parent_raw(scope)
                } else if matched && ctx.cached_scope_depth >= 2 {
                    frame
                        .scope
                        .as_ref()
                        .and_then(|s| heap.scope_at_ref(s, 0).map(|sc| scope_raw(&sc.parent)))
                        .unwrap_or(0)
                } else {
                    0
                };
                if matched {
                    let depth = ctx.cached_scope_depth as usize;
                    if depth >= 2 && parent_raw != 0 {
                        for i in 0..(depth - 1) {
                            *ctx.scope_ptrs.get_unchecked_mut(i) =
                                *ctx.scope_ptrs.get_unchecked(i + 1);
                            *ctx.scope_lens.get_unchecked_mut(i) =
                                *ctx.scope_lens.get_unchecked(i + 1);
                        }
                        ctx.cached_scope_raw = parent_raw;
                        ctx.cached_scope_depth = (depth - 1) as u8;
                    } else {
                        ctx.cached_scope_raw = 0;
                        ctx.cached_scope_depth = 0;
                    }
                }
            }
            if at_floor && (rt.frames.get_unchecked(top).flags & FLAG_CALLBACK_REUSE) != 0 {
                // keep the reusable callback frame and callee slot intact across iterations
                rt.vm_stack.set_len(reg_base);
                std::ptr::write(&mut (*run).callback_ret, ret_val);
                return STATUS_CALLBACK_DONE;
            }
            let frame_ptr = rt.frames.as_mut_ptr().add(top);
            rt.frames.set_len(top);
            if let Some(keep_code) = Frame::drop_in_place_keep_unique_code(frame_ptr) {
                (*run).prev_code = Some(keep_code);
            }
            if at_floor {
                rt.vm_stack.set_len(return_base);
                (*run).result = Some(RunResult::Return(ret_val));
                return STATUS_DONE;
            }
            std::ptr::write(stack_ptr.add(return_base), ret_val);
            let new_top = top - 1;
            let new_len = return_base + 1;
            let caller = rt.frames.get_unchecked(new_top);
            let max_pushes = caller.code.max_pushes as usize;
            let reg_base = caller.reg_base;
            let max_scope_depth = caller.code.max_scope_depth;
            let caller_scope_raw = scope_raw(&caller.scope);
            if (ctx.stack_end as usize - stack_ptr as usize)
                < (new_len + max_pushes) * std::mem::size_of::<Value>()
            {
                grow_stack_for_jit(ctx, rt, new_len, max_pushes, max_pushes);
            } else {
                ctx.stack_safe_limit = ctx.stack_end.sub(max_pushes);
            }
            let base_ptr = ctx.stack_ptr;
            ctx.top = new_top;
            ctx.reg_base = reg_base;
            ctx.max_pushes = max_pushes;
            ctx.sp = base_ptr.add(new_len);
            ctx.regs = base_ptr.add(reg_base);
            ctx.this_ptr = &rt.frames.get_unchecked(new_top).this as *const Value;
            ctx.next_target = return_target;
            ctx.fast_limit = compute_fast_limit(rt);
            if max_scope_depth > 0
                && (caller_scope_raw == 0
                    || ctx.cached_scope_raw != caller_scope_raw
                    || ctx.cached_scope_depth < max_scope_depth)
            {
                fill_scope_cache_fast(
                    ctx,
                    rt,
                    heap,
                    &rt.frames.get_unchecked(new_top).scope,
                    max_scope_depth,
                );
            }
            return STATUS_DISPATCH_NEXT;
        }
        helper_return_slow(run, next_pc)
    }
}

extern "sysv64-unwind" fn helper_ic_getter(
    run: *mut JitRun,
    entry: *const MonoEntry,
    recv_ptr: *const Value,
    mode: u32,
    next_pc: usize,
    return_target: *const u8,
) -> u32 {
    unsafe {
        let ctx = &mut (*run).ctx;
        let next_steps = ctx.steps + 1;
        if next_steps >= ctx.safepoint_at {
            return STATUS_FALLBACK;
        }
        let rt = &mut *ctx.rt;
        if rt.frames.len() + (ctx.fast_depth as usize) >= MAX_FRAMES {
            return STATUS_FALLBACK;
        }
        let Value::Object(recv_handle) = &*recv_ptr else {
            return STATUS_FALLBACK;
        };
        let recv_handle = recv_handle.clone();
        let heap = &*ctx.heap;
        let Some(recv_obj) = heap.object_ref(&recv_handle) else {
            return STATUS_FALLBACK;
        };
        let entry = &*entry;
        let slot = if entry.kind == MONO_OWN_GETTER {
            recv_obj.properties.get(entry.index as usize)
        } else if entry.kind == MONO_PROTO_GETTER {
            let Some(proto_h) = recv_obj.prototype.as_ref() else {
                return STATUS_FALLBACK;
            };
            let Some(proto_obj) = heap.object_ref(proto_h) else {
                return STATUS_FALLBACK;
            };
            if proto_obj.shape_id != entry.proto_shape_id
                || (proto_obj.jit_flags & JIT_FLAG_PROXY) != 0
            {
                return STATUS_FALLBACK;
            }
            proto_obj.properties.get(entry.index as usize)
        } else {
            return STATUS_FALLBACK;
        };
        let Some(super::object::Slot::Accessor(accessors)) = slot else {
            return STATUS_FALLBACK;
        };
        let Some(getter_val @ Value::Object(fn_handle)) = &accessors.get else {
            return STATUS_FALLBACK;
        };
        let getter_val = getter_val.clone();
        let Some(fn_obj) = callee_ref(rt, heap, fn_handle) else {
            return STATUS_FALLBACK;
        };
        let (closure, is_bound, bound_this) = match &fn_obj.class {
            ObjectClass::Function(closure) => (closure, false, None),
            ObjectClass::Bound(bound) if bound.arguments.is_empty() => {
                let Value::Object(target_h) = &bound.target else {
                    return STATUS_FALLBACK;
                };
                let Some(target_obj) = callee_ref(rt, heap, target_h) else {
                    return STATUS_FALLBACK;
                };
                let ObjectClass::Function(closure) = &target_obj.class else {
                    return STATUS_FALLBACK;
                };
                (closure, true, Some(&bound.this))
            }
            _ => return STATUS_FALLBACK,
        };
        let fast_call = closure.code.fast_call;
        if fast_call == 0 {
            return STATUS_FALLBACK;
        }
        let jit = if let Some(cached) = closure.code.jit_code.get_cached() {
            cached
        } else {
            let hits = closure.code.jit_hits.get().wrapping_add(1);
            closure.code.jit_hits.set(hits);
            if hits >= JIT_THRESHOLD {
                let compiled = compile(heap, &closure.code);
                closure.code.jit_code.set(compiled);
                closure.code.jit_code.get()
            } else {
                None
            }
        };
        let Some(jit) = jit else {
            return STATUS_FALLBACK;
        };
        let entry_target = jit.target(closure.code.entry);
        let stack_ptr = ctx.stack_ptr;
        let sp_len = (ctx.sp as usize - stack_ptr as usize) / std::mem::size_of::<Value>();
        let is_method = matches!(mode, 2 | 4);
        let callee_at = if mode == 0 {
            sp_len - 1
        } else if is_method {
            sp_len + 1
        } else {
            sp_len
        };
        let arg_start = callee_at + 1;
        let resolve_this = || {
            if closure.code.uses_lexical_this {
                closure.lexical_this().unwrap_or(Value::Undefined)
            } else if let Some(bt) = bound_this {
                if closure.code.strict_or_arrow || !matches!(bt, Value::Undefined | Value::Null) {
                    bt.clone()
                } else {
                    rt.global_this_value()
                }
            } else {
                Value::Object(recv_handle.clone())
            }
        };
        if fast_call == 1 {
            let reg_count = closure.code.registers as usize;
            let max_pushes = closure.code.max_pushes as usize;
            let cap_slots =
                (ctx.stack_end as usize - stack_ptr as usize) / std::mem::size_of::<Value>();
            if ctx.fast_depth < ctx.fast_limit
                && arg_start + reg_count + max_pushes <= cap_slots
                && let Some(scope_switch) = resolve_fast_scope(ctx, heap, closure)
            {
                let this_val = resolve_this();
                let _ = is_bound;
                ctx.steps = next_steps;
                if is_method {
                    std::ptr::write(stack_ptr.add(sp_len), Value::Object(recv_handle));
                }
                std::ptr::write(stack_ptr.add(callee_at), getter_val);
                return push_fast_frame_rust(
                    run,
                    arg_start,
                    callee_at,
                    0,
                    closure.code.param_slots.len(),
                    reg_count,
                    max_pushes,
                    entry_target,
                    this_val,
                    next_pc,
                    return_target,
                    scope_switch,
                    false,
                );
            }
        } else if fast_call == 2 && !closure.code.layout.grows {
            let max_pushes = closure.code.max_pushes as usize;
            let cap_slots =
                (ctx.stack_end as usize - stack_ptr as usize) / std::mem::size_of::<Value>();
            if ctx.fast_depth < ctx.fast_limit
                && arg_start + max_pushes <= cap_slots
                && let Some(parent_hint) =
                    resolve_parent_scope_hint(ctx, heap, closure, closure.code.max_scope_depth)
            {
                let this_val = resolve_this();
                ctx.steps = next_steps;
                if is_method {
                    std::ptr::write(stack_ptr.add(sp_len), Value::Object(recv_handle));
                }
                std::ptr::write(stack_ptr.add(callee_at), getter_val);
                return push_scoped_fast_frame_rust(
                    run,
                    heap,
                    closure,
                    arg_start,
                    callee_at,
                    0,
                    max_pushes,
                    entry_target,
                    this_val,
                    next_pc,
                    return_target,
                    parent_hint,
                );
            }
        }
        if is_bound {
            getter_val.fast_drop();
            return STATUS_FALLBACK;
        }
        let closure = closure.clone();
        let code = closure.code.clone();
        let max_pushes = code.max_pushes as usize;
        let max_scope_depth = code.max_scope_depth;
        ensure_materialized(run);
        let ctx = &mut (*run).ctx;
        let rt = &mut *ctx.rt;
        let heap = &*ctx.heap;
        ctx.steps = next_steps;
        rt.frames.get_unchecked_mut(ctx.top).pc = next_pc;
        let handler_base = rt.vm_handlers.len() as u32;
        let chain_base = rt.vm_chains.len() as u32;
        let pending_base = rt.vm_pending.len() as u32;
        let iter_base = rt.vm_iters.len() as u32;
        let this_val = if code.uses_lexical_this {
            closure.lexical_this().unwrap_or(Value::Undefined)
        } else {
            Value::Object(recv_handle.clone())
        };
        if fast_call == 1 {
            let new_top = rt.frames.len();
            let reg_count = code.registers as usize;
            let new_len = arg_start + reg_count;
            let cap_slots =
                (ctx.stack_end as usize - ctx.stack_ptr as usize) / std::mem::size_of::<Value>();
            if new_len + max_pushes > cap_slots {
                grow_stack_for_jit(ctx, rt, sp_len, (new_len - sp_len) + max_pushes, max_pushes);
            } else {
                ctx.stack_safe_limit = ctx.stack_end.sub(max_pushes);
            }
            if is_method {
                std::ptr::write(ctx.stack_ptr.add(sp_len), Value::Object(recv_handle));
            }
            std::ptr::write(ctx.stack_ptr.add(callee_at), getter_val);
            fill_undefined_fast(ctx.stack_ptr.add(arg_start), reg_count);
            let pc = code.entry;
            let new_scope_raw = scope_raw(&closure.scope);
            let scope = closure.scope.clone();
            push_frame_fast(
                &mut rt.frames,
                Frame {
                    code,
                    closure: Some(closure),
                    pc,
                    reg_base: arg_start,
                    stack_base: new_len,
                    return_base: callee_at,
                    return_target,
                    handler_base,
                    chain_base,
                    pending_base,
                    iter_base,
                    scope,
                    this: this_val,
                    function: Value::Undefined,
                    scopes: 0,
                    escaped_scopes: 0,
                    flags: FLAG_USES_REGS | FLAG_CALLEE_ON_STACK,
                    extra: None,
                },
            );
            ctx.top = new_top;
            ctx.reg_base = arg_start;
            ctx.max_pushes = max_pushes;
            ctx.sp = ctx.stack_ptr.add(new_len);
            ctx.regs = ctx.stack_ptr.add(arg_start);
            ctx.this_ptr = &rt.frames.get_unchecked(new_top).this as *const Value;
            ctx.next_target = entry_target;
            ctx.fast_limit = compute_fast_limit(rt);
            if max_scope_depth > 0
                && (new_scope_raw == 0
                    || ctx.cached_scope_raw != new_scope_raw
                    || ctx.cached_scope_depth < max_scope_depth)
            {
                fill_scope_cache_fast(
                    ctx,
                    rt,
                    heap,
                    &rt.frames.get_unchecked(new_top).scope,
                    max_scope_depth,
                );
            }
            STATUS_DISPATCH_NEXT
        } else {
            let cap_slots =
                (ctx.stack_end as usize - ctx.stack_ptr as usize) / std::mem::size_of::<Value>();
            if arg_start + max_pushes > cap_slots {
                grow_stack_for_jit(
                    ctx,
                    rt,
                    sp_len,
                    (arg_start - sp_len) + max_pushes,
                    max_pushes,
                );
            } else {
                ctx.stack_safe_limit = ctx.stack_end.sub(max_pushes);
            }
            if is_method {
                std::ptr::write(ctx.stack_ptr.add(sp_len), Value::Object(recv_handle));
            }
            std::ptr::write(ctx.stack_ptr.add(callee_at), getter_val);
            helper_call_scoped(
                ctx,
                rt,
                heap,
                code,
                closure,
                entry_target,
                this_val,
                arg_start,
                callee_at,
                0,
                return_target,
                handler_base,
                chain_base,
                pending_base,
                iter_base,
            )
        }
    }
}

extern "sysv64-unwind" fn helper_get_prop_slow(
    run: *mut JitRun,
    op_pc: usize,
    name: u32,
    ic: u32,
    mode: u32,
    return_target: *const u8,
) -> u32 {
    unsafe {
        let rt = sync_from_jit(run);
        let top = (*run).ctx.top;
        let next_pc = op_pc + 1;
        let heap = &*(*run).ctx.heap;
        let cache = &*rt
            .frames
            .get_unchecked(top)
            .code
            .ics
            .as_ptr()
            .add(ic as usize);
        let frames_before = rt.frames.len();
        let res = rt.jit_get_prop_ic_or_slow(
            heap,
            top,
            op_pc,
            next_pc,
            name,
            ic,
            cache,
            mode,
            &mut (*run).ctx.safepoint_at,
            (*run).ctx.sampling != 0,
        );
        match res {
            Ok(()) => {
                if rt.frames.len() != frames_before {
                    if rt.frames.len() > frames_before {
                        rt.frames.get_unchecked_mut(frames_before).return_target = return_target;
                    }
                    try_dispatch_top(run, rt)
                } else {
                    sync_to_jit(run, rt, false);
                    STATUS_OK
                }
            }
            Err(err) => {
                (*run).error = Some(err);
                STATUS_ERR
            }
        }
    }
}

extern "sysv64-unwind" fn helper_set_prop_slow(
    run: *mut JitRun,
    next_pc: usize,
    name: u32,
    ic: u32,
    pop: u32,
) -> u32 {
    unsafe {
        let rt = sync_from_jit(run);
        let top = (*run).ctx.top;
        let heap = &*(*run).ctx.heap;
        let cache = &*rt
            .frames
            .get_unchecked(top)
            .code
            .ics
            .as_ptr()
            .add(ic as usize);
        rt.frames.get_unchecked_mut(top).pc = next_pc;
        match rt.jit_set_prop_ic_or_slow(heap, name, ic, cache, pop != 0) {
            Ok(()) => {
                sync_to_jit(run, rt, false);
                STATUS_OK
            }
            Err(err) => {
                (*run).error = Some(err);
                STATUS_ERR
            }
        }
    }
}

// held across a run of compiled code and forgotten when it returns, so it drops only when a
// panic in a helper unwinds through. the stacks compiled code writes through raw pointers
// may then hold slots a helper had moved out of, which the runtime leaks when it goes
struct Unwound(*mut ScriptRuntime);

impl Drop for Unwound {
    fn drop(&mut self) {
        // safety: the runtime outlives the run of compiled code this guards
        unsafe { (*self.0).jit_unwound = true };
    }
}

pub(super) fn can_compile(code: &Code) -> bool {
    !code.is_generator && !code.is_async && !code.ops.is_empty() && code.ops.len() <= MAX_JIT_OPS
}

fn compute_is_target(code: &Code) -> Vec<bool> {
    let ops_len = code.ops.len();
    let mut is_target = vec![false; ops_len + 1];
    if code.entry <= ops_len {
        is_target[code.entry] = true;
    }
    for op in code.ops.iter() {
        match *op {
            Op::Jump(t)
            | Op::JumpIfFalse(t)
            | Op::JumpIfTrue(t)
            | Op::JumpIfFalseKeep(t)
            | Op::JumpIfTrueKeep(t)
            | Op::JumpIfNotNullishKeep(t)
            | Op::JumpIfNotUndefined(t)
            | Op::JumpIfNullishChain(t)
            | Op::JumpIfRegFalse { target: t, .. }
            | Op::JumpIfRegTrue { target: t, .. }
            | Op::JumpIfNotCompare { target: t, .. }
            | Op::JumpIfNotCompareRegs { target: t, .. }
            | Op::IterStep(t)
            | Op::IterResultUnpack(t)
            | Op::ForInNext(t)
            | Op::DelegateStep(t)
            | Op::DelegateUnpack(t)
            | Op::Exit { target: t, .. } => {
                let t = t as usize;
                if t <= ops_len {
                    is_target[t] = true;
                }
            }
            Op::PushHandler { catch, finally } => {
                if (catch as usize) <= ops_len {
                    is_target[catch as usize] = true;
                }
                if (finally as usize) <= ops_len {
                    is_target[finally as usize] = true;
                }
            }
            _ => {}
        }
    }
    is_target
}

pub(super) fn compile(heap: &Heap, code: &Code) -> Option<JitCode> {
    if !can_compile(code) {
        return None;
    }
    let mut c = Compiler::new(heap.realm(), code);
    c.emit_all();
    c.finish(heap)
}

struct Compiler<'a> {
    code: &'a Code,
    realm: u16,
    asm: Asm,
    pc_labels: Vec<usize>,
    epilogue: usize,
    dispatch_next: usize,
    return_entry: usize,
    call_commit_tail: usize,
    call_native_tail: usize,
    call_slow_tail: usize,
    tail_call_commit_tail: usize,
    tail_call_leaf_tail: usize,
    tail_call_slow_tail: usize,
    has_tail_calls: bool,
    has_handlers: bool,
    has_iters: bool,
    has_push_scope: bool,
    code_has_cleanup: bool,
    call_ics: Box<[std::cell::UnsafeCell<CallIcPair>]>,
    call_ic_next: usize,
    global_ics: Box<[std::cell::UnsafeCell<GlobalIc>]>,
    global_ic_next: usize,
    shapes: Vec<Rc<super::object::Shape>>,
    stubs: Vec<Stub>,
    block_start: usize,
}

enum Stub {
    StepOp {
        label: usize,
        op_pc: usize,
        refresh_scopes: bool,
        cont: usize,
    },
    TdzReg {
        label: usize,
        name_or_reg: u32,
        from_layout: u32,
        next_pc: usize,
    },
    RequireCoercibleErr {
        label: usize,
        next_pc: usize,
    },
    Safepoint {
        label: usize,
        cont: usize,
        osr_target: Option<u32>,
    },
    ReserveHeadroom {
        label: usize,
        cont: usize,
    },
    NullishChain {
        label: usize,
        target: usize,
        op_pc: usize,
    },
    GetIndexLeaf {
        label: usize,
        op_pc: usize,
        reg_pair: Option<(u16, u16)>,
        cont: usize,
    },
    SetIndexLeaf {
        label: usize,
        op_pc: usize,
        pop_all: bool,
        cont: usize,
    },
    TypeofSlow {
        label: usize,
        cont: usize,
    },
    UninitSlow {
        label: usize,
        op_pc: usize,
        index: u16,
        count: u16,
        cont: usize,
    },
    CallSlow {
        check_native: usize,
        slow_call: usize,
        count: u32,
        method: u32,
        next_pc: usize,
        call_ic_ptr: *mut CallIcPair,
        cont: usize,
    },
    NewSlow {
        slow_new: usize,
        full_slow: usize,
        op_pc: usize,
        count: u32,
        next_pc: usize,
        call_ic_ptr: *mut CallIcPair,
        cont: usize,
    },
    TailCallSlow {
        check_leaf: usize,
        slow_tail: usize,
        count: u32,
        op_pc: usize,
        call_ic_ptr: *mut CallIcPair,
        cont: usize,
    },
    GetGlobalSlow {
        label: usize,
        op_pc: usize,
        name: u32,
        global_ic_ptr: *mut GlobalIc,
        cont: usize,
    },
    TypeofGlobalSlow {
        label: usize,
        op_pc: usize,
        name: u32,
        global_ic_ptr: *mut GlobalIc,
        cont: usize,
    },
    ThisGetPropSlow {
        label: usize,
        getter_slow: usize,
        op_pc: usize,
        name: u32,
        ic: u32,
        ic_ptr: *const PropIc,
        cont: usize,
    },
    NumConstBinSlow {
        label: usize,
        op_pc: usize,
        value_bits: u64,
        cont: usize,
    },
    GetPropSlow {
        label: usize,
        getter_slow: usize,
        full_slow: usize,
        op_pc: usize,
        name: u32,
        ic: u32,
        mode: u32,
        ic_ptr: *const PropIc,
        recv_reg_or_local: Option<(bool, u16, u16)>, // (is_reg, depth_or_0, slot)
        cont: usize,
    },
    SetPropSlow {
        label: usize,
        next_pc: usize,
        name: u32,
        ic: u32,
        pop: u32,
        ic_ptr: *const PropIc,
        cont: usize,
    },
}

impl<'a> Compiler<'a> {
    fn new(realm: u16, code: &'a Code) -> Self {
        let mut asm = Asm::new(code.ops.len() * 32 + 192);
        let mut pc_labels = Vec::with_capacity(code.ops.len() + 1);
        for _ in 0..=code.ops.len() {
            pc_labels.push(asm.label());
        }
        let epilogue = asm.label();
        let dispatch_next = asm.label();
        let return_entry = asm.label();
        let call_commit_tail = asm.label();
        let call_native_tail = asm.label();
        let call_slow_tail = asm.label();
        let tail_call_commit_tail = asm.label();
        let tail_call_leaf_tail = asm.label();
        let tail_call_slow_tail = asm.label();
        let mut call_ic_count = 0usize;
        let mut global_ic_count = 0usize;
        let mut has_tail_calls = false;
        let mut has_handlers = false;
        let mut has_iters = false;
        let mut has_push_scope = false;
        let mut code_has_cleanup = false;
        for op in code.ops.iter() {
            match op {
                Op::Call(_) | Op::CallMethod(_) | Op::New(_) => call_ic_count += 1,
                Op::TailCallMethod(_) => {
                    call_ic_count += 1;
                    has_tail_calls = true;
                }
                Op::GetGlobal(_) | Op::TypeofGlobal(_) => global_ic_count += 1,
                Op::PushHandler { .. } => {
                    has_handlers = true;
                    code_has_cleanup = true;
                }
                Op::PushScope(_) | Op::PushVarScope(_) => {
                    has_push_scope = true;
                    code_has_cleanup = true;
                }
                Op::GetIterator(_) | Op::ForInPrepare => {
                    has_iters = true;
                    code_has_cleanup = true;
                }
                _ => {}
            }
        }
        let call_ics: Box<[std::cell::UnsafeCell<CallIcPair>]> = (0..call_ic_count)
            .map(|_| std::cell::UnsafeCell::new(CallIcPair::EMPTY))
            .collect();
        let global_ics: Box<[std::cell::UnsafeCell<GlobalIc>]> = (0..global_ic_count)
            .map(|_| std::cell::UnsafeCell::new(GlobalIc::EMPTY))
            .collect();
        Self {
            code,
            realm,
            asm,
            pc_labels,
            epilogue,
            dispatch_next,
            return_entry,
            call_commit_tail,
            call_native_tail,
            call_slow_tail,
            tail_call_commit_tail,
            tail_call_leaf_tail,
            tail_call_slow_tail,
            has_tail_calls,
            has_handlers,
            has_iters,
            has_push_scope,
            code_has_cleanup,
            call_ics,
            call_ic_next: 0,
            global_ics,
            global_ic_next: 0,
            shapes: Vec::new(),
            stubs: Vec::new(),
            block_start: 0,
        }
    }

    fn emit_prologue(&mut self) {
        self.asm.push(RBP);
        self.asm.mov_rr(RBP, RSP);
        self.asm.push(RBX);
        self.asm.push(R12);
        self.asm.push(R13);
        self.asm.push(R14);
        self.asm.push(R15);
        self.asm.sub_ri(RSP, 56);
        self.asm.mov_rr(R_CTX, RDI);
        self.asm.mov_r_mem(R_RT, R_CTX, OFF_CTX_RT);
        self.asm.mov_r_mem(R_HEAP, R_CTX, OFF_CTX_HEAP);
        self.asm.mov_r_mem(R_SP, R_CTX, OFF_CTX_SP);
        self.asm.mov_r_mem(R_REGS, R_CTX, OFF_CTX_REGS);
        self.asm.jmp_r(RSI);
    }

    fn emit_epilogue(&mut self) {
        // shared return path: inline fast-frame return, inline callback-reuse return, else helper_return
        let fast_ret = self.asm.label();
        let slow_ret = self.asm.label();
        let fast_drop_loop = self.asm.label();
        let fast_drop_noncopy = self.asm.label();
        let fast_drop_done = self.asm.label();
        let fast_drop_this = self.asm.label();
        let fast_construct = self.asm.label();
        let fast_this_done = self.asm.label();
        let fast_free_scope = self.asm.label();
        let fast_free_scope_clear = self.asm.label();
        let fast_free_scope_done = self.asm.label();
        let fast_restore_scope = self.asm.label();
        let fast_restore_deep = self.asm.label();
        let fast_restore_meta = self.asm.label();
        let fast_scope_done = self.asm.label();

        self.asm.bind(self.return_entry);
        self.asm.cmp_m32_imm(R_CTX, OFF_CTX_FAST_DEPTH, 0);
        self.asm.jcc(CC_NE, fast_ret);
        if self.code.fast_call == 1 && !self.code_has_cleanup {
            let cb_drop_loop = self.asm.label();
            let cb_drop_noncopy = self.asm.label();
            let cb_drop_done = self.asm.label();
            self.asm.cmp_m8_imm(R_CTX, OFF_CTX_CALLBACK_REUSE, 0);
            self.asm.jcc(CC_E, slow_ret);
            self.asm.mov_r_mem(RAX, R_CTX, OFF_CTX_TOP);
            self.asm.cmp_r_mem(RAX, R_CTX, OFF_CTX_FRAME_FLOOR);
            self.asm.jcc(CC_NE, slow_ret);
            self.asm.lea_mem(RCX, R_SP, -VAL_SIZE);
            self.asm.mov_rr(R10, R_REGS);
            self.asm.bind(cb_drop_loop);
            self.asm.cmp_r_r(R10, RCX);
            self.asm.jcc(CC_AE, cb_drop_done);
            self.asm.cmp_m8_imm(R10, 0, VALUE_TAG_ARRAY_ITER);
            self.asm.jcc(CC_A, cb_drop_noncopy);
            self.asm.add_ri(R10, VAL_SIZE);
            self.asm.jmp(cb_drop_loop);
            self.asm.bind(cb_drop_noncopy);
            self.asm.mov_rr(RDI, R10);
            self.asm.mov_rr(RSI, RCX);
            self.asm.call_abs(helper_drop_range as *const () as usize);
            self.asm.bind(cb_drop_done);
            self.asm.movdqu_load(XMM0, R_SP, -VAL_SIZE);
            self.asm.movdqu_store(R_CTX, OFF_RUN_CALLBACK_RET, XMM0);
            self.asm.mov_rr(R_SP, R_REGS);
            self.asm.mov_ri32(RAX, STATUS_CALLBACK_DONE);
            self.asm.jmp(self.epilogue);
        }

        self.asm.bind(slow_ret);
        self.asm.mov_mem_r(R_CTX, OFF_CTX_SP, R_SP);
        self.asm.mov_rr(RDI, R_CTX);
        // esi already holds next_pc from the return site
        self.asm.call_abs(helper_return as *const () as usize);
        self.asm.cmp_r32_imm(RAX, STATUS_DISPATCH_NEXT as i32);
        self.asm.jcc(CC_E, self.dispatch_next);
        self.asm.jmp(self.epilogue);

        self.asm.bind(fast_ret);
        if self.has_handlers || self.has_iters {
            self.asm.mov_r32_mem(RAX, R_CTX, OFF_CTX_FAST_DEPTH);
            self.asm.sub_ri(RAX, 1);
            self.asm.mov_r_mem(R11, R_CTX, OFF_CTX_FAST_FRAMES);
            self.asm.shl_ri(RAX, 7);
            self.asm.add_rr(R11, RAX);
            if self.has_handlers {
                self.asm.mov_r32_mem(RCX, R_CTX, OFF_CTX_HANDLER_LEN);
                self.asm.cmp_r32_mem(RCX, R11, OFF_FF_HANDLER_BASE);
                self.asm.jcc(CC_NE, slow_ret);
                self.asm.cmp_m8_imm(R11, OFF_FF_PENDING_COUNT, 0);
                self.asm.jcc(CC_NE, slow_ret);
            }
            if self.has_iters {
                self.asm.mov_r32_mem(RCX, R_CTX, OFF_CTX_ITER_LEN);
                self.asm.cmp_r32_mem(RCX, R11, OFF_FF_ITER_BASE);
                self.asm.jcc(CC_NE, slow_ret);
            }
        }
        self.asm.lea_mem(RCX, R_SP, -VAL_SIZE);
        self.asm.mov_rr(R10, R_REGS);
        self.asm.bind(fast_drop_loop);
        self.asm.cmp_r_r(R10, RCX);
        self.asm.jcc(CC_AE, fast_drop_done);
        self.asm.cmp_m8_imm(R10, 0, VALUE_TAG_ARRAY_ITER);
        self.asm.jcc(CC_A, fast_drop_noncopy);
        self.asm.add_ri(R10, VAL_SIZE);
        self.asm.jmp(fast_drop_loop);
        self.asm.bind(fast_drop_noncopy);
        self.asm.mov_rr(RDI, R10);
        self.asm.mov_rr(RSI, RCX);
        self.asm.call_abs(helper_drop_range as *const () as usize);
        self.asm.bind(fast_drop_done);
        self.asm.mov_r32_mem(RAX, R_CTX, OFF_CTX_FAST_DEPTH);
        self.asm.sub_ri(RAX, 1);
        self.asm.mov_mem32_r(R_CTX, OFF_CTX_FAST_DEPTH, RAX);
        self.asm.mov_r_mem(R11, R_CTX, OFF_CTX_FAST_FRAMES);
        self.asm.shl_ri(RAX, 7);
        self.asm.add_rr(R11, RAX);
        self.asm.test_m8_imm(R11, OFF_FF_FLAGS, FF_FLAG_CONSTRUCT);
        self.asm.jcc(CC_NE, fast_construct);
        self.asm
            .cmp_m8_imm(R11, OFF_FF_CALLEE_THIS, VALUE_TAG_ARRAY_ITER);
        self.asm.jcc(CC_A, fast_drop_this);
        self.asm.bind(fast_this_done);
        if self.code.fast_call == 2 {
            self.asm.cmp_m64_imm(R11, OFF_FF_OWNED_SCOPE_RAW, 0);
            self.asm.jcc(CC_NE, fast_free_scope);
            self.asm.bind(fast_free_scope_done);
        }
        self.asm.movzx_r_m8(RCX, R11, OFF_FF_SCOPE_RESTORE);
        self.asm.test_r32(RCX, RCX);
        self.asm.jcc(CC_NE, fast_restore_scope);
        self.asm.bind(fast_scope_done);
        self.asm.mov_r_mem(RDX, R11, OFF_FF_CALLER_RET_BASE);
        self.asm.movdqu_load(XMM0, R_SP, -VAL_SIZE);
        self.asm.movdqu_store(RDX, 0, XMM0);
        self.asm.lea_mem(R_SP, RDX, VAL_SIZE);
        self.asm.mov_r_mem(R_REGS, R11, OFF_FF_CALLER_REGS);
        self.asm.mov_mem_r(R_CTX, OFF_CTX_REGS, R_REGS);
        self.asm.mov_r_mem(RAX, R11, OFF_FF_CALLER_THIS_PTR);
        self.asm.mov_mem_r(R_CTX, OFF_CTX_THIS_PTR, RAX);
        self.asm.movzx_r_m16(RCX, R11, OFF_FF_CALLER_MAX_PUSHES);
        self.asm.mov_mem_r(R_CTX, OFF_CTX_MAX_PUSHES, RCX);
        self.asm.shl_ri(RCX, 4);
        self.asm.mov_r_mem(RAX, R_CTX, OFF_CTX_STACK_END);
        self.asm.sub_rr(RAX, RCX);
        self.asm.mov_mem_r(R_CTX, OFF_CTX_STACK_SAFE_LIMIT, RAX);
        self.asm.mov_r_mem(RAX, R11, OFF_FF_CALLER_RET_TARGET);
        self.asm.jmp_r(RAX);

        self.asm.bind(fast_drop_this);
        self.asm.mov_rr(RDI, R11);
        self.asm.call_abs(helper_drop_this as *const () as usize);
        let reload_ff = self.asm.label();
        self.asm.bind(reload_ff);
        self.asm.mov_rr(R11, RAX);
        self.asm.jmp(fast_this_done);

        self.asm.bind(fast_construct);
        self.asm.lea_mem(RDI, R_SP, -VAL_SIZE);
        self.asm.mov_rr(RSI, R11);
        self.asm
            .call_abs(helper_construct_return as *const () as usize);
        self.asm.jmp(reload_ff);

        if self.code.fast_call == 2 {
            self.asm.bind(fast_free_scope);
            self.asm
                .test_m8_imm(R11, OFF_FF_FLAGS, FF_FLAG_SCOPE_ESCAPED);
            self.asm.jcc(CC_NE, fast_free_scope_clear);
            self.asm.mov_rr(RDI, R_HEAP);
            self.asm.mov_r_mem(RSI, R11, OFF_FF_OWNED_SCOPE_RAW);
            self.asm
                .call_abs(helper_free_fast_scope as *const () as usize);
            self.asm.mov_r32_mem(RAX, R_CTX, OFF_CTX_FAST_DEPTH);
            self.asm.mov_r_mem(R11, R_CTX, OFF_CTX_FAST_FRAMES);
            self.asm.shl_ri(RAX, 7);
            self.asm.add_rr(R11, RAX);
            self.asm.bind(fast_free_scope_clear);
            self.asm.mov_m32_imm(R11, OFF_FF_OWNED_SCOPE_RAW, 0);
            self.asm.mov_m32_imm(R11, OFF_FF_OWNED_SCOPE_RAW + 4, 0);
            self.asm.mov_m8_imm(R11, OFF_FF_FLAGS, 0);
            self.asm.jmp(fast_free_scope_done);
        }

        self.asm.bind(fast_restore_scope);
        self.asm.cmp_r8_imm(RCX, 2);
        self.asm.jcc(CC_A, fast_restore_deep);
        self.asm.mov_r_mem(RAX, R11, OFF_FF_SAVED_SCOPE_PTR0);
        self.asm.mov_mem_r(R_CTX, OFF_CTX_SCOPE_PTRS, RAX);
        self.asm.mov_r_mem(RAX, R11, OFF_FF_SAVED_SCOPE_LEN0);
        self.asm.mov_mem_r(R_CTX, OFF_CTX_SCOPE_LENS, RAX);
        self.asm.cmp_r8_imm(RCX, 1);
        self.asm.jcc(CC_E, fast_restore_meta);
        self.asm.mov_r_mem(RAX, R11, OFF_FF_SAVED_SCOPE_PTR1);
        self.asm.mov_mem_r(R_CTX, OFF_CTX_SCOPE_PTRS + 8, RAX);
        self.asm.mov_r_mem(RAX, R11, OFF_FF_SAVED_SCOPE_LEN1);
        self.asm.mov_mem_r(R_CTX, OFF_CTX_SCOPE_LENS + 8, RAX);
        self.asm.bind(fast_restore_meta);
        self.asm.mov_r_mem(RAX, R11, OFF_FF_SAVED_CACHED_SCOPE_RAW);
        self.asm.mov_mem_r(R_CTX, OFF_CTX_CACHED_SCOPE_RAW, RAX);
        self.asm
            .movzx_r_m8(RAX, R11, OFF_FF_SAVED_CACHED_SCOPE_DEPTH);
        self.asm.mov_m8_r(R_CTX, OFF_CTX_CACHED_SCOPE_DEPTH, RAX);
        self.asm.jmp(fast_scope_done);

        self.asm.bind(fast_restore_deep);
        self.asm.mov_rr(RDI, R_CTX);
        self.asm
            .call_abs(helper_pop_deep_scope as *const () as usize);
        self.asm.mov_r32_mem(RAX, R_CTX, OFF_CTX_FAST_DEPTH);
        self.asm.mov_r_mem(R11, R_CTX, OFF_CTX_FAST_FRAMES);
        self.asm.shl_ri(RAX, 7);
        self.asm.add_rr(R11, RAX);
        self.asm.jmp(fast_scope_done);

        if !self.call_ics.is_empty() {
            // shared fast-frame commit tail across all call sites in this function
            self.asm.bind(self.call_commit_tail);
            self.asm.mov_mem_r(RDI, OFF_FF_CALLER_REGS, R_REGS);
            self.asm.mov_r_mem(RAX, R_CTX, OFF_CTX_THIS_PTR);
            self.asm.mov_mem_r(RDI, OFF_FF_CALLER_THIS_PTR, RAX);
            self.asm.mov_mem_r(RDI, OFF_FF_CALLEE_REGS, R10);
            self.asm.mov_r32_mem(RAX, R_CTX, OFF_CTX_MAX_PUSHES);
            self.asm.mov_mem16_r(RDI, OFF_FF_CALLER_MAX_PUSHES, RAX);
            self.asm.mov_m8_r(RDI, OFF_FF_SCOPE_RESTORE, RSI);
            self.asm.mov_m32_imm(RDI, OFF_FF_OWNED_SCOPE_RAW, 0);
            self.asm.mov_m32_imm(RDI, OFF_FF_OWNED_SCOPE_RAW + 4, 0);
            self.asm.mov_m8_imm(RDI, OFF_FF_PENDING_COUNT, 0);
            self.asm.movzx_r_m16(RAX, R9, OFF_CALL_IC_REG_COUNT);
            self.asm.mov_mem16_r(RDI, OFF_FF_CALLEE_REG_COUNT, RAX);
            self.asm.mov_r32_mem(RAX, R_CTX, OFF_CTX_CHAIN_LEN);
            self.asm.mov_mem32_r(RDI, OFF_FF_CHAIN_BASE, RAX);
            self.asm.mov_r32_mem(RAX, R_CTX, OFF_CTX_ITER_LEN);
            self.asm.mov_mem32_r(RDI, OFF_FF_ITER_BASE, RAX);
            self.asm.mov_r32_mem(RAX, R_CTX, OFF_CTX_HANDLER_LEN);
            self.asm.mov_mem32_r(RDI, OFF_FF_HANDLER_BASE, RAX);

            let scope_commit_done = self.asm.label();
            self.asm.test_r32(RSI, RSI);
            self.asm.jcc(CC_E, scope_commit_done);
            self.asm.mov_r_mem(RAX, R_CTX, OFF_CTX_SCOPE_PTRS);
            self.asm.mov_mem_r(RDI, OFF_FF_SAVED_SCOPE_PTR0, RAX);
            self.asm.mov_r_mem(RAX, R_CTX, OFF_CTX_SCOPE_LENS);
            self.asm.mov_mem_r(RDI, OFF_FF_SAVED_SCOPE_LEN0, RAX);
            self.asm.mov_r_mem(RAX, R_CTX, OFF_CTX_CACHED_SCOPE_RAW);
            self.asm.mov_mem_r(RDI, OFF_FF_SAVED_CACHED_SCOPE_RAW, RAX);
            self.asm.movzx_r_m8(RAX, R_CTX, OFF_CTX_CACHED_SCOPE_DEPTH);
            self.asm.mov_m8_r(RDI, OFF_FF_SAVED_CACHED_SCOPE_DEPTH, RAX);
            self.asm.mov_r_mem(RAX, R9, OFF_CALL_IC_SCOPE_PTR0);
            self.asm.mov_mem_r(R_CTX, OFF_CTX_SCOPE_PTRS, RAX);
            self.asm.mov_r_mem(RAX, R9, OFF_CALL_IC_SCOPE_LEN0);
            self.asm.mov_mem_r(R_CTX, OFF_CTX_SCOPE_LENS, RAX);
            self.asm.mov_r_mem(RAX, R9, OFF_CALL_IC_SCOPE_RAW);
            self.asm.mov_mem_r(R_CTX, OFF_CTX_CACHED_SCOPE_RAW, RAX);
            self.asm.mov_m8_r(R_CTX, OFF_CTX_CACHED_SCOPE_DEPTH, RSI);
            self.asm.cmp_r8_imm(RSI, 1);
            self.asm.jcc(CC_E, scope_commit_done);
            self.asm.mov_r_mem(RAX, R_CTX, OFF_CTX_SCOPE_PTRS + 8);
            self.asm.mov_mem_r(RDI, OFF_FF_SAVED_SCOPE_PTR1, RAX);
            self.asm.mov_r_mem(RAX, R_CTX, OFF_CTX_SCOPE_LENS + 8);
            self.asm.mov_mem_r(RDI, OFF_FF_SAVED_SCOPE_LEN1, RAX);
            self.asm.mov_r_mem(RAX, R9, OFF_CALL_IC_SCOPE_PTR1);
            self.asm.mov_mem_r(R_CTX, OFF_CTX_SCOPE_PTRS + 8, RAX);
            self.asm.mov_r_mem(RAX, R9, OFF_CALL_IC_SCOPE_LEN1);
            self.asm.mov_mem_r(R_CTX, OFF_CTX_SCOPE_LENS + 8, RAX);
            self.asm.bind(scope_commit_done);

            // off_ff_callee_this == 0 so rdi points directly to callee_this
            self.asm.mov_mem_r(R_CTX, OFF_CTX_THIS_PTR, RDI);
            self.asm.mov_r_mem(RAX, R_CTX, OFF_CTX_STACK_END);
            self.asm.sub_rr(RAX, RDX);
            self.asm.mov_mem_r(R_CTX, OFF_CTX_STACK_SAFE_LIMIT, RAX);
            self.asm.shr_ri(RDX, 4);
            self.asm.mov_mem_r(R_CTX, OFF_CTX_MAX_PUSHES, RDX);

            let fill_loop = self.asm.label();
            let fill_done = self.asm.label();
            self.asm.cmp_r_r(R_SP, R11);
            self.asm.jcc(CC_AE, fill_done);
            self.asm.bind(fill_loop);
            self.asm.mov_m8_imm(R_SP, 0, VALUE_TAG_UNDEFINED);
            self.asm.add_ri(R_SP, VAL_SIZE);
            self.asm.cmp_r_r(R_SP, R11);
            self.asm.jcc(CC_B, fill_loop);
            self.asm.bind(fill_done);

            self.asm.mov_rr(R_REGS, R10);
            self.asm.mov_mem_r(R_CTX, OFF_CTX_REGS, R_REGS);
            self.asm.mov_rr(R_SP, R11);
            self.asm.mov_r_mem(RAX, R9, OFF_CALL_IC_TARGET_PTR);
            self.asm.jmp_r(RAX);

            // shared leaf/native, scoped-js, and slow call tails across all call sites in this function
            self.asm.bind(self.call_native_tail);
            let check_generic_native = self.asm.label();
            let do_scoped_ic = self.asm.label();
            let leaf_miss = self.asm.label();
            let do_helper_native = self.asm.label();
            self.asm.cmp_m8_imm(R9, OFF_CALL_IC_KIND, CALL_IC_LEAF_FN);
            self.asm.jcc(CC_A, do_scoped_ic);
            self.asm.jcc(CC_NE, check_generic_native);
            self.asm.mov_mem_r(RSP, 0, R8);
            self.asm.mov_mem_r(RSP, 8, R9);
            self.asm.mov_mem_r(RSP, 16, RSI);
            self.asm.mov_mem_r(RSP, 24, RDX);
            self.asm.mov_mem_r(RSP, 32, RCX);
            self.asm.mov_mem_r(R_CTX, OFF_CTX_SP, R_SP);
            self.asm.mov_rr(RDI, R_CTX);
            self.asm.mov_r_mem(RCX, R9, OFF_CALL_IC_SCOPE_RAW);
            self.asm.mov_r_mem(RAX, R9, OFF_CALL_IC_TARGET_PTR);
            self.asm.call_r(RAX);
            self.asm.test_r32(RAX, RAX);
            self.asm.jcc(CC_E, leaf_miss);
            self.asm.mov_r_mem(R_SP, R_CTX, OFF_CTX_SP);
            self.asm.mov_r_mem(RAX, RSP, 0);
            self.asm.jmp_r(RAX);

            self.asm.bind(leaf_miss);
            self.asm.mov_r_mem(R8, RSP, 0);
            self.asm.mov_r_mem(R9, RSP, 8);
            self.asm.mov_r_mem(RSI, RSP, 16);
            self.asm.mov_r_mem(RDX, RSP, 24);
            self.asm.mov_r_mem(RCX, RSP, 32);
            self.asm.jmp(do_helper_native);

            self.asm.bind(do_scoped_ic);
            self.asm.mov_mem_r(RSP, 0, R8);
            self.asm.mov_mem_r(R_CTX, OFF_CTX_SP, R_SP);
            self.asm.mov_rr(RDI, R_CTX);
            self.asm
                .call_abs(helper_call_scoped_ic as *const () as usize);
            self.emit_check_helper_status();
            self.asm.mov_r_mem(RAX, RSP, 0);
            self.asm.jmp_r(RAX);

            self.asm.bind(check_generic_native);
            self.asm.mov_mem_r(RSP, 0, R8);
            self.asm.mov_mem_r(R_CTX, OFF_CTX_SP, R_SP);
            self.asm.bind(do_helper_native);
            self.asm.mov_rr(RDI, R_CTX);
            self.asm.mov_r_mem(R9, R9, OFF_CALL_IC_SCOPE_RAW);
            self.asm.call_abs(helper_call_native as *const () as usize);
            self.emit_check_helper_status();
            self.asm.mov_r_mem(RAX, RSP, 0);
            self.asm.jmp_r(RAX);

            self.asm.bind(self.call_slow_tail);
            self.asm.mov_mem_r(RSP, 0, R8);
            self.asm.mov_mem_r(R_CTX, OFF_CTX_SP, R_SP);
            self.asm.mov_rr(RDI, R_CTX);
            self.asm.call_abs(helper_call as *const () as usize);
            self.emit_check_helper_status();
            self.asm.mov_r_mem(RAX, RSP, 0);
            self.asm.jmp_r(RAX);
        }

        if self.has_tail_calls {
            self.emit_tail_call_tails();
        }

        // direct JIT-to-JIT tail jump: reloads sp/regs and jumps to next_target
        self.asm.bind(self.dispatch_next);
        self.asm.mov_r_mem(R_SP, R_CTX, OFF_CTX_SP);
        self.asm.mov_r_mem(R_REGS, R_CTX, OFF_CTX_REGS);
        self.asm.mov_r_mem(RAX, R_CTX, OFF_CTX_NEXT_TARGET);
        self.asm.jmp_r(RAX);

        self.asm.bind(self.epilogue);
        self.asm.mov_mem_r(R_CTX, OFF_CTX_SP, R_SP);
        self.asm.add_ri(RSP, 56);
        self.asm.pop(R15);
        self.asm.pop(R14);
        self.asm.pop(R13);
        self.asm.pop(R12);
        self.asm.pop(RBX);
        self.asm.pop(RBP);
        self.asm.ret();
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn emit_tail_call_tails(&mut self) {
        // shared inline fast-frame reuse tail for Op::TailCallMethod
        // inputs: RDI=ff, R9=ic, RSI=scope_switch(0..=2), R10=new_regs, R11=new_sp, RDX=max_pushes*16, RCX=count
        let drop_loop = self.asm.label();
        let drop_noncopy = self.asm.label();
        let drop_done = self.asm.label();
        let drop_old_this = self.asm.label();
        let old_this_done = self.asm.label();
        let load_stack_this = self.asm.label();
        let this_stored = self.asm.label();
        let copy_loop = self.asm.label();
        let copy_done = self.asm.label();
        let fill_loop = self.asm.label();
        let fill_done = self.asm.label();
        let scope_done = self.asm.label();
        let switch2 = self.asm.label();
        let install1 = self.asm.label();
        let save_only1 = self.asm.label();
        let install2 = self.asm.label();

        self.asm.bind(self.tail_call_commit_tail);
        self.asm.mov_rr(R8, RCX);
        self.asm.shl_ri(R8, 4);
        self.asm.mov_rr(RAX, R_SP);
        self.asm.sub_rr(RAX, R8);
        self.asm.lea_mem(R8, RAX, -2 * VAL_SIZE);
        self.asm.mov_rr(RAX, R_REGS);
        self.asm.bind(drop_loop);
        self.asm.cmp_r_r(RAX, R8);
        self.asm.jcc(CC_AE, drop_done);
        self.asm.cmp_m8_imm(RAX, 0, VALUE_TAG_ARRAY_ITER);
        self.asm.jcc(CC_A, drop_noncopy);
        self.asm.add_ri(RAX, VAL_SIZE);
        self.asm.jmp(drop_loop);

        self.asm.bind(drop_done);
        self.asm
            .cmp_m8_imm(RDI, OFF_FF_CALLEE_THIS, VALUE_TAG_ARRAY_ITER);
        self.asm.jcc(CC_A, drop_old_this);
        self.asm.bind(old_this_done);

        self.asm
            .test_m8_imm(R9, OFF_CALL_IC_FLAGS, CALL_IC_FLAG_BOUND_THIS);
        self.asm.jcc(CC_E, load_stack_this);
        self.asm.movdqu_load(XMM0, R9, OFF_CALL_IC_BOUND_THIS);
        self.asm.movdqu_store(RDI, OFF_FF_CALLEE_THIS, XMM0);
        self.asm.jmp(this_stored);
        self.asm.bind(load_stack_this);
        self.asm.movdqu_load(XMM0, R8, 0);
        self.asm.movdqu_store(RDI, OFF_FF_CALLEE_THIS, XMM0);
        self.asm.bind(this_stored);

        // store callee handle at caller_return_base (new_regs - VAL_SIZE) for materialization
        self.asm.movdqu_load(XMM0, R8, VAL_SIZE);
        self.asm.movdqu_store(R10, -VAL_SIZE, XMM0);

        self.asm.add_ri(R8, 2 * VAL_SIZE);
        self.asm.mov_rr(RAX, R10);
        self.asm.test_r32(RCX, RCX);
        self.asm.jcc(CC_E, copy_done);
        self.asm.bind(copy_loop);
        self.asm.movdqu_load(XMM0, R8, 0);
        self.asm.movdqu_store(RAX, 0, XMM0);
        self.asm.add_ri(R8, VAL_SIZE);
        self.asm.add_ri(RAX, VAL_SIZE);
        self.asm.sub_ri(RCX, 1);
        self.asm.jcc(CC_NE, copy_loop);
        self.asm.bind(copy_done);

        self.asm.cmp_r_r(RAX, R11);
        self.asm.jcc(CC_AE, fill_done);
        self.asm.bind(fill_loop);
        self.asm.mov_m8_imm(RAX, 0, VALUE_TAG_UNDEFINED);
        self.asm.add_ri(RAX, VAL_SIZE);
        self.asm.cmp_r_r(RAX, R11);
        self.asm.jcc(CC_B, fill_loop);
        self.asm.bind(fill_done);

        if self.code.fast_call == 2 {
            let scope_clear_only = self.asm.label();
            let owned_freed = self.asm.label();
            self.asm.cmp_m64_imm(RDI, OFF_FF_OWNED_SCOPE_RAW, 0);
            self.asm.jcc(CC_E, owned_freed);
            self.asm
                .test_m8_imm(RDI, OFF_FF_FLAGS, FF_FLAG_SCOPE_ESCAPED);
            self.asm.jcc(CC_NE, scope_clear_only);
            self.asm.mov_mem_r(RSP, SCRATCH_VAL, RDI);
            self.asm.mov_mem_r(RSP, SCRATCH_VAL + 8, R9);
            self.asm.mov_mem_r(RSP, SCRATCH_TMP, RSI);
            self.asm.mov_mem_r(RSP, SCRATCH_TMP + 8, R11);
            self.asm.mov_mem_r(RSP, SCRATCH_SAVE0, RDX);
            self.asm.mov_mem_r(RSP, SCRATCH_SAVE1, R10);
            self.asm.mov_r_mem(RSI, RDI, OFF_FF_OWNED_SCOPE_RAW);
            self.asm.mov_rr(RDI, R_HEAP);
            self.asm
                .call_abs(helper_free_fast_scope as *const () as usize);
            self.asm.mov_r_mem(RDI, RSP, SCRATCH_VAL);
            self.asm.mov_r_mem(R9, RSP, SCRATCH_VAL + 8);
            self.asm.mov_r_mem(RSI, RSP, SCRATCH_TMP);
            self.asm.mov_r_mem(R11, RSP, SCRATCH_TMP + 8);
            self.asm.mov_r_mem(RDX, RSP, SCRATCH_SAVE0);
            self.asm.mov_r_mem(R10, RSP, SCRATCH_SAVE1);
            self.asm.bind(scope_clear_only);
            self.asm.mov_m32_imm(RDI, OFF_FF_OWNED_SCOPE_RAW, 0);
            self.asm.mov_m32_imm(RDI, OFF_FF_OWNED_SCOPE_RAW + 4, 0);
            self.asm.mov_m8_imm(RDI, OFF_FF_FLAGS, 0);
            self.asm.bind(owned_freed);
        }

        self.asm.test_r32(RSI, RSI);
        self.asm.jcc(CC_E, scope_done);
        self.asm.movzx_r_m8(RCX, RDI, OFF_FF_SCOPE_RESTORE);
        self.asm.cmp_r8_imm(RSI, 1);
        self.asm.jcc(CC_NE, switch2);
        self.asm.test_r32(RCX, RCX);
        self.asm.jcc(CC_NE, install1);
        self.asm.mov_r_mem(RAX, R_CTX, OFF_CTX_SCOPE_PTRS);
        self.asm.mov_mem_r(RDI, OFF_FF_SAVED_SCOPE_PTR0, RAX);
        self.asm.mov_r_mem(RAX, R_CTX, OFF_CTX_SCOPE_LENS);
        self.asm.mov_mem_r(RDI, OFF_FF_SAVED_SCOPE_LEN0, RAX);
        self.asm.mov_r_mem(RAX, R_CTX, OFF_CTX_CACHED_SCOPE_RAW);
        self.asm.mov_mem_r(RDI, OFF_FF_SAVED_CACHED_SCOPE_RAW, RAX);
        self.asm.movzx_r_m8(RAX, R_CTX, OFF_CTX_CACHED_SCOPE_DEPTH);
        self.asm.mov_m8_r(RDI, OFF_FF_SAVED_CACHED_SCOPE_DEPTH, RAX);
        self.asm.mov_m8_imm(RDI, OFF_FF_SCOPE_RESTORE, 1);
        self.asm.bind(install1);
        self.asm.mov_r_mem(RAX, R9, OFF_CALL_IC_SCOPE_PTR0);
        self.asm.mov_mem_r(R_CTX, OFF_CTX_SCOPE_PTRS, RAX);
        self.asm.mov_r_mem(RAX, R9, OFF_CALL_IC_SCOPE_LEN0);
        self.asm.mov_mem_r(R_CTX, OFF_CTX_SCOPE_LENS, RAX);
        self.asm.mov_r_mem(RAX, R9, OFF_CALL_IC_SCOPE_RAW);
        self.asm.mov_mem_r(R_CTX, OFF_CTX_CACHED_SCOPE_RAW, RAX);
        self.asm.mov_m8_imm(R_CTX, OFF_CTX_CACHED_SCOPE_DEPTH, 1);
        self.asm.jmp(scope_done);

        self.asm.bind(switch2);
        self.asm.cmp_r8_imm(RCX, 2);
        self.asm.jcc(CC_AE, install2);
        self.asm.test_r32(RCX, RCX);
        self.asm.jcc(CC_NE, save_only1);
        self.asm.mov_r_mem(RAX, R_CTX, OFF_CTX_SCOPE_PTRS);
        self.asm.mov_mem_r(RDI, OFF_FF_SAVED_SCOPE_PTR0, RAX);
        self.asm.mov_r_mem(RAX, R_CTX, OFF_CTX_SCOPE_LENS);
        self.asm.mov_mem_r(RDI, OFF_FF_SAVED_SCOPE_LEN0, RAX);
        self.asm.mov_r_mem(RAX, R_CTX, OFF_CTX_CACHED_SCOPE_RAW);
        self.asm.mov_mem_r(RDI, OFF_FF_SAVED_CACHED_SCOPE_RAW, RAX);
        self.asm.movzx_r_m8(RAX, R_CTX, OFF_CTX_CACHED_SCOPE_DEPTH);
        self.asm.mov_m8_r(RDI, OFF_FF_SAVED_CACHED_SCOPE_DEPTH, RAX);
        self.asm.bind(save_only1);
        self.asm.mov_r_mem(RAX, R_CTX, OFF_CTX_SCOPE_PTRS + 8);
        self.asm.mov_mem_r(RDI, OFF_FF_SAVED_SCOPE_PTR1, RAX);
        self.asm.mov_r_mem(RAX, R_CTX, OFF_CTX_SCOPE_LENS + 8);
        self.asm.mov_mem_r(RDI, OFF_FF_SAVED_SCOPE_LEN1, RAX);
        self.asm.mov_m8_imm(RDI, OFF_FF_SCOPE_RESTORE, 2);
        self.asm.bind(install2);
        self.asm.mov_r_mem(RAX, R9, OFF_CALL_IC_SCOPE_PTR0);
        self.asm.mov_mem_r(R_CTX, OFF_CTX_SCOPE_PTRS, RAX);
        self.asm.mov_r_mem(RAX, R9, OFF_CALL_IC_SCOPE_LEN0);
        self.asm.mov_mem_r(R_CTX, OFF_CTX_SCOPE_LENS, RAX);
        self.asm.mov_r_mem(RAX, R9, OFF_CALL_IC_SCOPE_PTR1);
        self.asm.mov_mem_r(R_CTX, OFF_CTX_SCOPE_PTRS + 8, RAX);
        self.asm.mov_r_mem(RAX, R9, OFF_CALL_IC_SCOPE_LEN1);
        self.asm.mov_mem_r(R_CTX, OFF_CTX_SCOPE_LENS + 8, RAX);
        self.asm.mov_r_mem(RAX, R9, OFF_CALL_IC_SCOPE_RAW);
        self.asm.mov_mem_r(R_CTX, OFF_CTX_CACHED_SCOPE_RAW, RAX);
        self.asm.mov_m8_imm(R_CTX, OFF_CTX_CACHED_SCOPE_DEPTH, 2);
        self.asm.bind(scope_done);

        self.asm.mov_mem_r(RDI, OFF_FF_CALLEE_REGS, R10);
        self.asm.movzx_r_m16(RAX, R9, OFF_CALL_IC_REG_COUNT);
        self.asm.mov_mem16_r(RDI, OFF_FF_CALLEE_REG_COUNT, RAX);
        self.asm.mov_mem_r(R_CTX, OFF_CTX_THIS_PTR, RDI);
        self.asm.mov_r_mem(RAX, R_CTX, OFF_CTX_STACK_END);
        self.asm.sub_rr(RAX, RDX);
        self.asm.mov_mem_r(R_CTX, OFF_CTX_STACK_SAFE_LIMIT, RAX);
        self.asm.shr_ri(RDX, 4);
        self.asm.mov_mem_r(R_CTX, OFF_CTX_MAX_PUSHES, RDX);
        self.asm.mov_rr(R_REGS, R10);
        self.asm.mov_mem_r(R_CTX, OFF_CTX_REGS, R_REGS);
        self.asm.mov_rr(R_SP, R11);
        self.asm.mov_r_mem(RAX, R9, OFF_CALL_IC_TARGET_PTR);
        self.asm.jmp_r(RAX);

        self.asm.bind(drop_noncopy);
        self.asm.mov_mem_r(RSP, SCRATCH_VAL, RDI);
        self.asm.mov_mem_r(RSP, SCRATCH_VAL + 8, R9);
        self.asm.mov_mem_r(RSP, SCRATCH_TMP, RSI);
        self.asm.mov_mem_r(RSP, SCRATCH_TMP + 8, R11);
        self.asm.mov_mem_r(RSP, SCRATCH_SAVE0, RDX);
        self.asm.mov_mem_r(RSP, SCRATCH_SAVE1, RCX);
        self.asm.mov_mem_r(RSP, SCRATCH_SAVE2, R8);
        self.asm.mov_rr(RDI, RAX);
        self.asm.mov_rr(RSI, R8);
        self.asm.call_abs(helper_drop_range as *const () as usize);
        self.asm.mov_r_mem(RDI, RSP, SCRATCH_VAL);
        self.asm.mov_r_mem(R9, RSP, SCRATCH_VAL + 8);
        self.asm.mov_r_mem(RSI, RSP, SCRATCH_TMP);
        self.asm.mov_r_mem(R11, RSP, SCRATCH_TMP + 8);
        self.asm.mov_r_mem(RDX, RSP, SCRATCH_SAVE0);
        self.asm.mov_r_mem(RCX, RSP, SCRATCH_SAVE1);
        self.asm.mov_r_mem(R8, RSP, SCRATCH_SAVE2);
        self.asm.mov_r_mem(R10, RDI, OFF_FF_CALLER_RET_BASE);
        self.asm.add_ri(R10, VAL_SIZE);
        self.asm.jmp(drop_done);

        self.asm.bind(drop_old_this);
        self.asm.mov_mem_r(RSP, SCRATCH_VAL, RDI);
        self.asm.mov_mem_r(RSP, SCRATCH_VAL + 8, R9);
        self.asm.mov_mem_r(RSP, SCRATCH_TMP, RSI);
        self.asm.mov_mem_r(RSP, SCRATCH_TMP + 8, R11);
        self.asm.mov_mem_r(RSP, SCRATCH_SAVE0, RDX);
        self.asm.mov_mem_r(RSP, SCRATCH_SAVE1, RCX);
        self.asm.mov_mem_r(RSP, SCRATCH_SAVE2, R8);
        self.asm
            .call_abs(helper_drop_in_place as *const () as usize);
        self.asm.mov_r_mem(RDI, RSP, SCRATCH_VAL);
        self.asm.mov_r_mem(R9, RSP, SCRATCH_VAL + 8);
        self.asm.mov_r_mem(RSI, RSP, SCRATCH_TMP);
        self.asm.mov_r_mem(R11, RSP, SCRATCH_TMP + 8);
        self.asm.mov_r_mem(RDX, RSP, SCRATCH_SAVE0);
        self.asm.mov_r_mem(RCX, RSP, SCRATCH_SAVE1);
        self.asm.mov_r_mem(R8, RSP, SCRATCH_SAVE2);
        self.asm.mov_r_mem(R10, RDI, OFF_FF_CALLER_RET_BASE);
        self.asm.add_ri(R10, VAL_SIZE);
        self.asm.jmp(old_this_done);

        // shared leaf-native and scoped-ic tail call path (only reached when fast_depth > 0)
        // inputs: R9=matched CallIc, RSI=count, RDX=op_pc, RCX=next_label, R8=call_ic_pair_ptr
        let do_scoped_ic = self.asm.label();
        let leaf_miss = self.asm.label();
        self.asm.bind(self.tail_call_leaf_tail);
        self.asm.cmp_m8_imm(R9, OFF_CALL_IC_KIND, CALL_IC_LEAF_FN);
        self.asm.jcc(CC_A, do_scoped_ic);
        self.asm.jcc(CC_NE, self.tail_call_slow_tail);
        self.asm.mov_mem_r(RSP, 0, RSI);
        self.asm.mov_mem_r(RSP, 8, RDX);
        self.asm.mov_mem_r(RSP, 16, RCX);
        self.asm.mov_mem_r(RSP, 24, R8);
        self.asm.mov_mem_r(R_CTX, OFF_CTX_SP, R_SP);
        self.asm.mov_rr(RDI, R_CTX);
        self.asm.mov_ri32(RDX, 1);
        self.asm.mov_r_mem(RCX, R9, OFF_CALL_IC_SCOPE_RAW);
        self.asm.mov_r_mem(RAX, R9, OFF_CALL_IC_TARGET_PTR);
        self.asm.call_r(RAX);
        self.asm.test_r32(RAX, RAX);
        self.asm.jcc(CC_E, leaf_miss);
        self.asm.mov_r_mem(R_SP, R_CTX, OFF_CTX_SP);
        self.asm.jmp(self.return_entry);

        self.asm.bind(do_scoped_ic);
        self.asm.mov_mem_r(RSP, 0, RCX);
        self.asm.mov_mem_r(R_CTX, OFF_CTX_SP, R_SP);
        self.asm.mov_rr(RDI, R_CTX);
        self.asm
            .call_abs(helper_tail_call_scoped_ic as *const () as usize);
        self.emit_check_helper_status();
        self.asm.mov_r_mem(RAX, RSP, 0);
        self.asm.jmp_r(RAX);

        self.asm.bind(leaf_miss);
        self.asm.mov_r_mem(RSI, RSP, 0);
        self.asm.mov_r_mem(RDX, RSP, 8);
        self.asm.mov_r_mem(RCX, RSP, 16);
        self.asm.mov_r_mem(R8, RSP, 24);

        self.asm.bind(self.tail_call_slow_tail);
        self.asm.mov_mem_r(RSP, 0, RCX);
        self.asm.mov_mem_r(R_CTX, OFF_CTX_SP, R_SP);
        self.asm.mov_rr(RDI, R_CTX);
        self.asm.call_abs(helper_tail_call as *const () as usize);
        self.emit_check_helper_status();
        self.asm.mov_r_mem(RAX, RSP, 0);
        self.asm.jmp_r(RAX);
    }

    // checks status in EAX after a full-sync helper: 0 -> reload & continue, 4 -> tail-jump, else -> epilogue
    fn emit_check_helper_status(&mut self) {
        let cont = self.asm.label();
        self.asm.test_r32(RAX, RAX);
        self.asm.jcc(CC_E, cont);
        self.asm.cmp_r32_imm(RAX, STATUS_DISPATCH_NEXT as i32);
        self.asm.jcc(CC_E, self.dispatch_next);
        self.asm.jmp(self.epilogue);
        self.asm.bind(cont);
        self.asm.mov_r_mem(R_SP, R_CTX, OFF_CTX_SP);
        self.asm.mov_r_mem(R_REGS, R_CTX, OFF_CTX_REGS);
    }

    // loads cached scope slots pointer for depth < SCOPE_CACHE_DEPTH into dst_reg, or jumps to miss
    fn emit_load_scope_ptr(&mut self, depth: u16, index: u16, dst: u8, miss: usize) {
        let ptr_off = OFF_CTX_SCOPE_PTRS + (depth as i32) * 8;
        let len_off = OFF_CTX_SCOPE_LENS + (depth as i32) * 8;
        self.asm.mov_r_mem(dst, R_CTX, ptr_off);
        self.asm.test_rr(dst, dst);
        self.asm.jcc(CC_E, miss);
        self.asm.mov_ri32(RDX, index as u32);
        self.asm.cmp_r_mem(RDX, R_CTX, len_off);
        self.asm.jcc(CC_AE, miss);
    }

    // clones a Value already copied into [base + disp]; tag must already be in AL
    fn emit_clone_value(&mut self, base: u8, disp: i32) {
        let done = self.asm.label();
        let jsstr = self.asm.label();
        let slow = self.asm.label();
        self.asm.cmp_r8_imm(RAX, VALUE_TAG_ARRAY_ITER);
        self.asm.jcc(CC_BE, done);
        self.asm.cmp_r8_imm(RAX, VALUE_TAG_STRING);
        self.asm.jcc(CC_E, jsstr);
        self.asm.cmp_r8_imm(RAX, VALUE_TAG_SYMBOL);
        self.asm.jcc(CC_NE, slow);
        self.asm.bind(jsstr);
        self.asm.mov_r_mem(RCX, base, disp + 8);
        self.asm.add_m32_imm(RCX, 0, 1);
        self.asm.jmp(done);
        self.asm.bind(slow);
        self.asm.lea_mem(RDI, base, disp);
        self.asm
            .call_abs(helper_clone_in_place as *const () as usize);
        self.asm.bind(done);
    }

    // drops a Value located at [base + disp]; tag must already be in AL
    fn emit_drop_value(&mut self, base: u8, disp: i32) {
        let done = self.asm.label();
        let jsstr = self.asm.label();
        let slow = self.asm.label();
        self.asm.cmp_r8_imm(RAX, VALUE_TAG_ARRAY_ITER);
        self.asm.jcc(CC_BE, done);
        self.asm.cmp_r8_imm(RAX, VALUE_TAG_STRING);
        self.asm.jcc(CC_E, jsstr);
        self.asm.cmp_r8_imm(RAX, VALUE_TAG_SYMBOL);
        self.asm.jcc(CC_NE, slow);
        self.asm.bind(jsstr);
        self.asm.mov_r_mem(RCX, base, disp + 8);
        self.asm.sub_m32_imm(RCX, 0, 1);
        self.asm.jcc(CC_NE, done);
        self.asm.add_m32_imm(RCX, 0, 1);
        self.asm.bind(slow);
        self.asm.lea_mem(RDI, base, disp);
        self.asm
            .call_abs(helper_drop_in_place as *const () as usize);
        self.asm.bind(done);
    }

    fn emit_truthy_branch(&mut self, base: u8, disp: i32, if_true: usize, if_false: usize) {
        let check_num = self.asm.label();
        let check_obj_arr = self.asm.label();
        let check_other = self.asm.label();
        self.asm.movzx_r_m8(RAX, base, disp);
        // undefined(0), null(1), uninitialized(2) are all falsy
        self.asm.cmp_r8_imm(RAX, VALUE_TAG_UNINITIALIZED);
        self.asm.jcc(CC_BE, if_false);
        self.asm.cmp_r8_imm(RAX, VALUE_TAG_BOOL);
        self.asm.jcc(CC_NE, check_num);
        self.asm.cmp_m8_imm(base, disp + 8, 0);
        self.asm.jcc(CC_NE, if_true);
        self.asm.jmp(if_false);

        self.asm.bind(check_num);
        self.asm.cmp_r8_imm(RAX, VALUE_TAG_NUMBER);
        self.asm.jcc(CC_NE, check_obj_arr);
        self.asm.movsd_load(XMM0, base, disp + 8);
        self.asm.xorpd(XMM1, XMM1);
        self.asm.ucomisd(XMM0, XMM1);
        self.asm.jcc(CC_P, if_false);
        self.asm.jcc(CC_E, if_false);
        self.asm.jmp(if_true);

        self.asm.bind(check_obj_arr);
        // object(5) and array(6) are always truthy (al > 4 already)
        self.asm.cmp_r8_imm(RAX, VALUE_TAG_ARRAY);
        self.asm.jcc(CC_BE, if_true);
        self.asm.cmp_r8_imm(RAX, VALUE_TAG_STRING);
        self.asm.jcc(CC_NE, check_other);
        self.asm.mov_r_mem(RCX, base, disp + 8);
        self.asm.cmp_m64_imm(RCX, 8, 0);
        self.asm.jcc(CC_NE, if_true);
        self.asm.jmp(if_false);

        self.asm.bind(check_other);
        self.asm.cmp_r8_imm(RAX, VALUE_TAG_ELEMENT);
        self.asm.jcc(CC_E, if_true);
        self.asm.lea_mem(RDI, base, disp);
        self.asm.call_abs(helper_truthy_slow as *const () as usize);
        self.asm.test_r32(RAX, RAX);
        self.asm.jcc(CC_NE, if_true);
        self.asm.jmp(if_false);
    }

    // pops top of vm_stack, dropping only non-Copy variants, and branches on JS truthiness
    #[cfg_attr(debug_assertions, inline(never))]
    fn emit_truthy_branch_pop(&mut self, if_true: usize, if_false: usize) {
        let check_num = self.asm.label();
        let check_obj_arr = self.asm.label();
        let check_other = self.asm.label();
        let str_false = self.asm.label();
        let slow_truthy = self.asm.label();
        self.asm.sub_ri(R_SP, VAL_SIZE);
        self.asm.movzx_r_m8(RAX, R_SP, 0);
        // undefined(0), null(1), uninitialized(2) are falsy and copy
        self.asm.cmp_r8_imm(RAX, VALUE_TAG_UNINITIALIZED);
        self.asm.jcc(CC_BE, if_false);
        self.asm.cmp_r8_imm(RAX, VALUE_TAG_BOOL);
        self.asm.jcc(CC_NE, check_num);
        self.asm.cmp_m8_imm(R_SP, 8, 0);
        self.asm.jcc(CC_NE, if_true);
        self.asm.jmp(if_false);

        self.asm.bind(check_num);
        self.asm.cmp_r8_imm(RAX, VALUE_TAG_NUMBER);
        self.asm.jcc(CC_NE, check_obj_arr);
        self.asm.movsd_load(XMM0, R_SP, 8);
        self.asm.xorpd(XMM1, XMM1);
        self.asm.ucomisd(XMM0, XMM1);
        self.asm.jcc(CC_P, if_false);
        self.asm.jcc(CC_E, if_false);
        self.asm.jmp(if_true);

        self.asm.bind(check_obj_arr);
        // object(5) and array(6) are truthy and copy
        self.asm.cmp_r8_imm(RAX, VALUE_TAG_ARRAY);
        self.asm.jcc(CC_BE, if_true);
        self.asm.cmp_r8_imm(RAX, VALUE_TAG_STRING);
        self.asm.jcc(CC_NE, check_other);
        self.asm.mov_r_mem(RCX, R_SP, 8);
        self.asm.cmp_m64_imm(RCX, 8, 0);
        self.asm.jcc(CC_E, str_false);
        self.emit_drop_string(R_SP, 0);
        self.asm.jmp(if_true);
        self.asm.bind(str_false);
        self.emit_drop_string(R_SP, 0);
        self.asm.jmp(if_false);

        self.asm.bind(check_other);
        self.asm.cmp_r8_imm(RAX, VALUE_TAG_ELEMENT);
        self.asm.jcc(CC_NE, slow_truthy);
        self.emit_drop_value(R_SP, 0);
        self.asm.jmp(if_true);

        self.asm.bind(slow_truthy);
        self.asm.mov_rr(RDI, R_SP);
        self.asm.call_abs(helper_truthy_slow as *const () as usize);
        self.asm.mov_m8_r(RSP, SCRATCH_TMP, RAX);
        self.asm.movzx_r_m8(RAX, R_SP, 0);
        self.emit_drop_value(R_SP, 0);
        self.asm.cmp_m8_imm(RSP, SCRATCH_TMP, 0);
        self.asm.jcc(CC_NE, if_true);
        self.asm.jmp(if_false);
    }

    fn emit_object_entry_lookup(&mut self, require_mut: bool, miss: usize) {
        self.asm.mov_rr(RAX, RCX);
        self.asm.shr_ri(RAX, 48);
        self.asm.cmp_r16_mem(RAX, R_HEAP, OFF_HEAP_ID);
        self.asm.jcc(CC_NE, miss);
        self.asm.mov_rr(RAX, RCX);
        self.asm.and_r32_imm(RAX, 0x00FF_FFFF);
        self.asm.mov_rr(RDX, RAX);
        self.asm.shr_r32_ri(RDX, 10);
        self.asm.and_r32_imm(RAX, 0x3FF);
        self.asm.mov_r_mem(R8, R_HEAP, OFF_HEAP_OBJ_CHUNKS);
        self.asm.mov_r_sib(R8, R8, RDX, 3, 0);
        const { assert!(ENTRY_OBJ_SIZE == 64) };
        self.asm.shl_ri(RAX, 6);
        self.asm.add_rr(R8, RAX);
        self.asm.cmp_m32_imm(R8, OFF_ENTRY_BORROW, 0);
        if require_mut {
            self.asm.jcc(CC_NE, miss);
        } else {
            self.asm.jcc(CC_L, miss);
        }
    }

    // overwrites [dst_base + dst_disp] with [src_base + src_disp], skipping scratch spill and
    // drop when the overwritten value is Copy; old tag must already be in AL
    fn emit_overwrite_slot(
        &mut self,
        dst_base: u8,
        dst_disp: i32,
        src_base: u8,
        src_disp: i32,
        clone_src: bool,
    ) {
        let non_copy = self.asm.label();
        let done = self.asm.label();
        self.asm.cmp_r8_imm(RAX, VALUE_TAG_ARRAY_ITER);
        self.asm.jcc(CC_A, non_copy);
        self.asm.movdqu_load(XMM1, src_base, src_disp);
        self.asm.movdqu_store(dst_base, dst_disp, XMM1);
        if clone_src {
            self.asm.movzx_r_m8(RAX, dst_base, dst_disp);
            self.emit_clone_value(dst_base, dst_disp);
        }
        self.asm.jmp(done);

        self.asm.bind(non_copy);
        self.asm.movdqu_load(XMM0, dst_base, dst_disp);
        self.asm.movdqu_store(RSP, SCRATCH_VAL, XMM0);
        self.asm.movdqu_load(XMM1, src_base, src_disp);
        self.asm.movdqu_store(dst_base, dst_disp, XMM1);
        if clone_src {
            self.asm.movzx_r_m8(RAX, dst_base, dst_disp);
            self.emit_clone_value(dst_base, dst_disp);
        }
        self.asm.movzx_r_m8(RAX, RSP, SCRATCH_VAL);
        self.emit_drop_value(RSP, SCRATCH_VAL);
        self.asm.bind(done);
    }

    fn emit_array_entry_lookup(&mut self, require_mut: bool, miss: usize) {
        self.asm.mov_rr(RAX, RCX);
        self.asm.shr_ri(RAX, 48);
        self.asm.cmp_r16_mem(RAX, R_HEAP, OFF_HEAP_ID);
        self.asm.jcc(CC_NE, miss);
        self.asm.mov_rr(RAX, RCX);
        self.asm.and_r32_imm(RAX, 0x00FF_FFFF);
        self.asm.mov_rr(RDX, RAX);
        self.asm.shr_r32_ri(RDX, 10);
        self.asm.and_r32_imm(RAX, 0x3FF);
        self.asm.mov_r_mem(R8, R_HEAP, OFF_HEAP_ARR_CHUNKS);
        self.asm.mov_r_sib(R8, R8, RDX, 3, 0);
        const { assert!(ENTRY_ARR_SIZE == 40) };
        const { assert!(std::mem::size_of::<Option<Box<ArrayExtra>>>() == 8) };
        self.asm.lea_sib(RAX, RAX, RAX, 2, 0);
        self.asm.shl_ri(RAX, 3);
        self.asm.add_rr(R8, RAX);
        self.asm.cmp_m32_imm(R8, OFF_ARR_ENTRY_BORROW, 0);
        if require_mut {
            self.asm.jcc(CC_NE, miss);
        } else {
            self.asm.jcc(CC_L, miss);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_mono_ic_get(
        &mut self,
        ic_ptr: *const PropIc,
        recv_base: u8,
        recv_disp: i32,
        out_base: u8,
        out_disp: i32,
        miss: usize,
        getter_slow: usize,
    ) {
        let replace_in_place = recv_base == out_base && recv_disp == out_disp;
        let matched = self.asm.label();
        let poly_probe = self.asm.label();
        let check_proto = self.asm.label();
        let check_missing = self.asm.label();
        let check_getter = self.asm.label();
        let missing_proto = self.asm.label();
        let emit_undef = self.asm.label();
        let check_array = self.asm.label();
        let check_string = self.asm.label();
        let array_matched = self.asm.label();
        let array_len = self.asm.label();
        let string_matched = self.asm.label();
        let string_len = self.asm.label();
        let load_proto_method = self.asm.label();
        let done = self.asm.label();

        self.asm.movzx_r_m8(RAX, recv_base, recv_disp);
        self.asm.cmp_r8_imm(RAX, VALUE_TAG_OBJECT);
        self.asm.jcc(CC_NE, check_array);
        self.asm.mov_r_mem(RCX, recv_base, recv_disp + 8);
        self.emit_object_entry_lookup(false, miss);
        self.asm.mov_r32_mem(RAX, R8, OFF_OBJ_SHAPE_ID);
        self.asm.test_r32(RAX, RAX);
        self.asm.jcc(CC_E, miss);
        self.asm.mov_ri64(R9, ic_ptr as u64);
        // fall through on monomorphic entry[0] hit; probe entries[1..MONO_COUNT] out of line
        self.asm.cmp_r32_mem(RAX, R9, OFF_MONO_SHAPE_ID);
        self.asm.jcc(CC_NE, poly_probe);

        self.asm.bind(matched);
        self.asm.cmp_m8_imm(R9, OFF_MONO_KIND, MONO_OWN_DATA);
        self.asm.jcc(CC_NE, check_proto);
        self.asm.test_m8_imm(R8, OFF_OBJ_JIT_FLAGS, JIT_FLAG_PROXY);
        self.asm.jcc(CC_NE, miss);
        self.asm.movzx_r_m16(RDX, R9, OFF_MONO_INDEX);
        self.asm.shl_ri(RDX, 4);
        self.asm.mov_r_mem(R10, R8, OFF_OBJ_PROPS_PTR);
        self.asm.add_rr(R10, RDX);
        self.asm.movzx_r_m8(RAX, R10, 0);
        // binding(67), constbinding(68), and accessor(>=69) all sit at >= value_tag_binding
        self.asm.cmp_r8_imm(RAX, VALUE_TAG_BINDING);
        self.asm.jcc(CC_AE, miss);
        self.asm.movdqu_load(XMM0, R10, 0);
        self.asm.movdqu_store(out_base, out_disp, XMM0);
        self.emit_clone_value(out_base, out_disp);
        self.asm.jmp(done);

        self.asm.bind(poly_probe);
        for i in 1..MONO_COUNT {
            self.asm.add_ri(R9, MONO_ENTRY_SIZE);
            self.asm.cmp_r32_mem(RAX, R9, OFF_MONO_SHAPE_ID);
            if i + 1 < MONO_COUNT {
                self.asm.jcc(CC_E, matched);
            } else {
                self.asm.jcc(CC_E, matched);
                self.asm.jmp(miss);
            }
        }

        // 1-level prototype data property hit
        self.asm.bind(check_proto);
        self.asm
            .test_m8_imm(R8, OFF_OBJ_JIT_FLAGS, JIT_FLAG_PROXY | JIT_FLAG_NO_PROTO_IC);
        self.asm.jcc(CC_NE, miss);
        self.asm.cmp_m8_imm(R9, OFF_MONO_KIND, MONO_PROTO_DATA);
        self.asm.jcc(CC_NE, check_missing);
        self.asm.mov_r_mem(RCX, R8, OFF_OBJ_PROTOTYPE);
        self.asm.test_rr(RCX, RCX);
        self.asm.jcc(CC_E, miss);
        self.emit_object_entry_lookup(false, miss);
        self.asm.mov_r32_mem(RAX, R9, OFF_MONO_PROTO_SHAPE_ID);
        self.asm.cmp_r32_mem(RAX, R8, OFF_OBJ_SHAPE_ID);
        self.asm.jcc(CC_NE, miss);
        self.asm.test_m8_imm(R8, OFF_OBJ_JIT_FLAGS, JIT_FLAG_PROXY);
        self.asm.jcc(CC_NE, miss);
        self.asm.movzx_r_m16(RDX, R9, OFF_MONO_INDEX);
        self.asm.shl_ri(RDX, 4);
        self.asm.mov_r_mem(R10, R8, OFF_OBJ_PROPS_PTR);
        self.asm.add_rr(R10, RDX);
        self.asm.movzx_r_m8(RAX, R10, 0);
        self.asm.cmp_r8_imm(RAX, VALUE_TAG_BINDING);
        self.asm.jcc(CC_AE, miss);
        self.asm.movdqu_load(XMM0, R10, 0);
        self.asm.movdqu_store(out_base, out_disp, XMM0);
        self.emit_clone_value(out_base, out_disp);
        self.asm.jmp(done);

        // 0-level or 1-level missing property hit -> Value::Undefined
        self.asm.bind(check_missing);
        self.asm.cmp_m8_imm(R9, OFF_MONO_KIND, MONO_MISSING);
        self.asm.jcc(CC_NE, check_getter);
        self.asm.mov_r32_mem(RAX, R9, OFF_MONO_PROTO_SHAPE_ID);
        self.asm.mov_r_mem(RCX, R8, OFF_OBJ_PROTOTYPE);
        self.asm.test_r32(RAX, RAX);
        self.asm.jcc(CC_NE, missing_proto);
        self.asm.test_rr(RCX, RCX);
        self.asm.jcc(CC_NE, miss);
        self.asm.jmp(emit_undef);

        self.asm.bind(missing_proto);
        self.asm.test_rr(RCX, RCX);
        self.asm.jcc(CC_E, miss);
        self.emit_object_entry_lookup(false, miss);
        self.asm.mov_r32_mem(RAX, R9, OFF_MONO_PROTO_SHAPE_ID);
        self.asm.cmp_r32_mem(RAX, R8, OFF_OBJ_SHAPE_ID);
        self.asm.jcc(CC_NE, miss);
        self.asm
            .test_m8_imm(R8, OFF_OBJ_JIT_FLAGS, JIT_FLAG_PROXY | JIT_FLAG_NO_PROTO_IC);
        self.asm.jcc(CC_NE, miss);
        self.asm.cmp_m64_imm(R8, OFF_OBJ_PROTOTYPE, 0);
        self.asm.jcc(CC_NE, miss);

        self.asm.bind(emit_undef);
        self.asm.mov_m8_imm(out_base, out_disp, VALUE_TAG_UNDEFINED);
        self.asm.jmp(done);

        // dispatch matched getter directly via zero-sync helper_ic_getter (R9 = MonoEntry)
        self.asm.bind(check_getter);
        self.asm.cmp_m8_imm(R9, OFF_MONO_KIND, MONO_OWN_GETTER);
        self.asm.jcc(CC_E, getter_slow);
        self.asm.cmp_m8_imm(R9, OFF_MONO_KIND, MONO_PROTO_GETTER);
        self.asm.jcc(CC_E, getter_slow);
        self.asm.jmp(miss);

        // inline Array.prototype method and .length IC for arrays
        self.asm.bind(check_array);
        self.asm.cmp_r8_imm(RAX, VALUE_TAG_ARRAY);
        self.asm.jcc(CC_NE, check_string);
        self.asm.mov_ri64(R9, ic_ptr as u64);
        self.asm.cmp_m8_imm(R9, OFF_MONO_KIND, MONO_ARRAY_LENGTH);
        self.asm.jcc(CC_E, array_len);
        self.asm.cmp_m8_imm(R9, OFF_MONO_KIND, MONO_ARRAY_METHOD);
        self.asm.jcc(CC_E, array_matched);
        self.asm.add_ri(R9, MONO_ENTRY_SIZE);
        self.asm.cmp_m8_imm(R9, OFF_MONO_KIND, MONO_ARRAY_LENGTH);
        self.asm.jcc(CC_E, array_len);
        self.asm.cmp_m8_imm(R9, OFF_MONO_KIND, MONO_ARRAY_METHOD);
        self.asm.jcc(CC_NE, miss);

        self.asm.bind(array_len);
        let array_len_slow = self.asm.label();
        self.asm.mov_r_mem(RCX, recv_base, recv_disp + 8);
        self.emit_array_entry_lookup(false, array_len_slow);
        self.asm.cmp_m64_imm(R8, OFF_ARR_EXTRA, 0);
        self.asm.jcc(CC_NE, array_len_slow);
        self.asm.mov_r32_mem(RAX, R8, OFF_ARR_LEN);
        self.asm.cvtsi2sd_r64(XMM0, RAX);
        self.asm.mov_m8_imm(out_base, out_disp, VALUE_TAG_NUMBER);
        self.asm.movsd_store(out_base, out_disp + 8, XMM0);
        self.asm.jmp(done);

        self.asm.bind(array_len_slow);
        self.asm.mov_rr(RDI, R_HEAP);
        self.asm.lea_mem(RSI, recv_base, recv_disp);
        self.asm.lea_mem(RDX, out_base, out_disp);
        self.asm
            .call_abs(helper_array_len_leaf as *const () as usize);
        self.asm.test_r32(RAX, RAX);
        self.asm.jcc(CC_E, miss);
        self.asm.jmp(done);

        self.asm.bind(array_matched);
        self.asm.mov_r_mem(RCX, recv_base, recv_disp + 8);
        self.emit_array_entry_lookup(false, miss);
        self.asm.cmp_m64_imm(R8, OFF_ARR_EXTRA, 0);
        self.asm.jcc(CC_NE, miss);
        self.asm.movzx_r_m16(RAX, R8, OFF_ARR_REALM);
        self.asm.cmp_r32_mem(RAX, R_CTX, OFF_CTX_REALM);
        self.asm.jcc(CC_NE, miss);
        self.asm.mov_r_mem(RCX, R_CTX, OFF_CTX_ARRAY_PROTO);
        self.asm.jmp(load_proto_method);

        // inline String.prototype method and .length IC
        self.asm.bind(check_string);
        self.asm.cmp_r8_imm(RAX, VALUE_TAG_STRING);
        self.asm.jcc(CC_NE, miss);
        self.asm.mov_ri64(R9, ic_ptr as u64);
        self.asm.cmp_m8_imm(R9, OFF_MONO_KIND, MONO_STRING_METHOD);
        self.asm.jcc(CC_E, string_matched);
        self.asm.cmp_m8_imm(R9, OFF_MONO_KIND, MONO_STRING_LENGTH);
        self.asm.jcc(CC_E, string_len);
        self.asm.add_ri(R9, MONO_ENTRY_SIZE);
        self.asm.cmp_m8_imm(R9, OFF_MONO_KIND, MONO_STRING_METHOD);
        self.asm.jcc(CC_E, string_matched);
        self.asm.cmp_m8_imm(R9, OFF_MONO_KIND, MONO_STRING_LENGTH);
        self.asm.jcc(CC_NE, miss);

        self.asm.bind(string_len);
        let string_len_slow = self.asm.label();
        self.asm.mov_r_mem(RDX, recv_base, recv_disp + 8);
        // ascii_yes (1) at header offset +4 means byte len == utf-16 len
        self.asm.cmp_m32_imm(RDX, 4, 1);
        self.asm.jcc(CC_NE, string_len_slow);
        self.asm.mov_r_mem(RAX, RDX, 8);
        if replace_in_place {
            let str_len_drop_slow = self.asm.label();
            self.asm.sub_m32_imm(RDX, 0, 1);
            self.asm.jcc(CC_E, str_len_drop_slow);
            self.asm.cvtsi2sd_r64(XMM0, RAX);
            self.asm.mov_m8_imm(out_base, out_disp, VALUE_TAG_NUMBER);
            self.asm.movsd_store(out_base, out_disp + 8, XMM0);
            self.asm.jmp(done);
            self.asm.bind(str_len_drop_slow);
            self.asm.add_m32_imm(RDX, 0, 1);
        } else {
            self.asm.cvtsi2sd_r64(XMM0, RAX);
            self.asm.mov_m8_imm(out_base, out_disp, VALUE_TAG_NUMBER);
            self.asm.movsd_store(out_base, out_disp + 8, XMM0);
            self.asm.jmp(done);
        }
        self.asm.bind(string_len_slow);
        self.asm.lea_mem(RDI, recv_base, recv_disp);
        self.asm.lea_mem(RSI, out_base, out_disp);
        self.asm.mov_ri32(RDX, u32::from(replace_in_place));
        self.asm.call_abs(helper_str_len_leaf as *const () as usize);
        self.asm.test_r32(RAX, RAX);
        self.asm.jcc(CC_E, miss);
        self.asm.jmp(done);

        self.asm.bind(string_matched);
        self.asm.mov_r_mem(RCX, R_CTX, OFF_CTX_STRING_PROTO);

        self.asm.bind(load_proto_method);
        self.emit_object_entry_lookup(false, miss);
        self.asm.mov_r32_mem(RAX, R9, OFF_MONO_PROTO_SHAPE_ID);
        self.asm.cmp_r32_mem(RAX, R8, OFF_OBJ_SHAPE_ID);
        self.asm.jcc(CC_NE, miss);
        self.asm.test_m8_imm(R8, OFF_OBJ_JIT_FLAGS, JIT_FLAG_PROXY);
        self.asm.jcc(CC_NE, miss);
        self.asm.movzx_r_m16(RDX, R9, OFF_MONO_INDEX);
        self.asm.shl_ri(RDX, 4);
        self.asm.mov_r_mem(R10, R8, OFF_OBJ_PROPS_PTR);
        self.asm.add_rr(R10, RDX);
        self.asm.movzx_r_m8(RAX, R10, 0);
        self.asm.cmp_r8_imm(RAX, VALUE_TAG_BINDING);
        self.asm.jcc(CC_AE, miss);
        if replace_in_place {
            // drop non-Copy String receiver when replacing in place on vm_stack
            self.asm.movzx_r_m8(RAX, recv_base, recv_disp);
            self.emit_overwrite_slot(out_base, out_disp, R10, 0, true);
        } else {
            self.asm.movdqu_load(XMM0, R10, 0);
            self.asm.movdqu_store(out_base, out_disp, XMM0);
            self.emit_clone_value(out_base, out_disp);
        }
        self.asm.bind(done);
    }

    fn emit_write_barrier(&mut self, helper: usize) {
        let barrier_done = self.asm.label();
        self.asm.movzx_r_m8(RAX, R8, 3);
        self.asm.and_r32_imm(RAX, 0x18);
        self.asm.cmp_r8_imm(RAX, 0x08);
        self.asm.jcc(CC_NE, barrier_done);
        self.asm.mov_rr(RDI, R_HEAP);
        self.asm.mov_rr(RSI, R8);
        self.asm.call_abs(helper);
        self.asm.bind(barrier_done);
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_mono_ic_set(
        &mut self,
        ic_ptr: *const PropIc,
        obj_base: u8,
        obj_disp: i32,
        val_base: u8,
        val_disp: i32,
        pop_both: bool,
        miss: usize,
    ) {
        let matched = self.asm.label();
        let poly_probe = self.asm.label();
        self.asm.cmp_m8_imm(obj_base, obj_disp, VALUE_TAG_OBJECT);
        self.asm.jcc(CC_NE, miss);
        self.asm.mov_r_mem(RCX, obj_base, obj_disp + 8);
        self.emit_object_entry_lookup(true, miss);
        self.asm
            .test_m8_imm(R8, OFF_OBJ_JIT_FLAGS, JIT_FLAG_ORDINARY);
        self.asm.jcc(CC_E, miss);
        // reject both SHARED_PRIMITIVE_CAP (u32::MAX - 1) and SHARED_CAP (u32::MAX)
        self.asm
            .cmp_m32_imm(R8, OFF_OBJ_PROPS_CAP, SHARED_PRIMITIVE_CAP as i32);
        self.asm.jcc(CC_AE, miss);
        self.asm.mov_r32_mem(RAX, R8, OFF_OBJ_SHAPE_ID);
        self.asm.test_r32(RAX, RAX);
        self.asm.jcc(CC_E, miss);
        self.asm.mov_ri64(R9, ic_ptr as u64);
        self.asm.cmp_r32_mem(RAX, R9, OFF_MONO_SHAPE_ID);
        self.asm.jcc(CC_NE, poly_probe);

        self.asm.bind(matched);
        self.asm.cmp_m8_imm(R9, OFF_MONO_KIND, MONO_OWN_DATA);
        self.asm.jcc(CC_NE, miss);
        self.asm.cmp_m8_imm(R9, OFF_MONO_WRITABLE, 1);
        self.asm.jcc(CC_NE, miss);
        self.asm.movzx_r_m16(RDX, R9, OFF_MONO_INDEX);
        self.asm.shl_ri(RDX, 4);
        self.asm.mov_r_mem(R10, R8, OFF_OBJ_PROPS_PTR);
        self.asm.add_rr(R10, RDX);
        self.asm.movzx_r_m8(RAX, R10, 0);
        self.asm.cmp_r8_imm(RAX, VALUE_TAG_BINDING);
        self.asm.jcc(CC_AE, miss);
        let non_copy = self.asm.label();
        let done = self.asm.label();
        self.asm.cmp_r8_imm(RAX, VALUE_TAG_ARRAY_ITER);
        self.asm.jcc(CC_A, non_copy);
        self.asm.movdqu_load(XMM1, val_base, val_disp);
        self.asm.movdqu_store(R10, 0, XMM1);
        if !pop_both {
            self.asm.movdqu_store(obj_base, obj_disp, XMM1);
        }
        self.emit_write_barrier(helper_dirty_object as *const () as usize);
        if pop_both {
            self.asm.sub_ri(R_SP, 2 * VAL_SIZE);
        } else {
            self.asm.movzx_r_m8(RAX, obj_base, obj_disp);
            self.emit_clone_value(obj_base, obj_disp);
            self.asm.sub_ri(R_SP, VAL_SIZE);
        }
        self.asm.jmp(done);

        self.asm.bind(poly_probe);
        for i in 1..MONO_COUNT {
            self.asm.add_ri(R9, MONO_ENTRY_SIZE);
            self.asm.cmp_r32_mem(RAX, R9, OFF_MONO_SHAPE_ID);
            if i + 1 < MONO_COUNT {
                self.asm.jcc(CC_E, matched);
            } else {
                self.asm.jcc(CC_E, matched);
                self.asm.jmp(miss);
            }
        }

        self.asm.bind(non_copy);
        self.asm.movdqu_load(XMM0, R10, 0);
        self.asm.movdqu_store(RSP, SCRATCH_VAL, XMM0);
        self.asm.movdqu_load(XMM1, val_base, val_disp);
        self.asm.movdqu_store(R10, 0, XMM1);
        if !pop_both {
            self.asm.movdqu_store(obj_base, obj_disp, XMM1);
        }
        self.emit_write_barrier(helper_dirty_object as *const () as usize);
        if pop_both {
            self.asm.sub_ri(R_SP, 2 * VAL_SIZE);
        } else {
            self.asm.movzx_r_m8(RAX, obj_base, obj_disp);
            self.emit_clone_value(obj_base, obj_disp);
            self.asm.sub_ri(R_SP, VAL_SIZE);
        }
        self.asm.movzx_r_m8(RAX, RSP, SCRATCH_VAL);
        self.emit_drop_value(RSP, SCRATCH_VAL);
        self.asm.bind(done);
    }

    fn emit_equality_check(
        &mut self,
        op: BinaryOperator,
        lbase: u8,
        ldisp: i32,
        rbase: u8,
        rdisp: i32,
        slow: usize,
    ) {
        let strict = matches!(
            op,
            BinaryOperator::StrictEqual | BinaryOperator::StrictNotEqual
        );
        let invert = matches!(
            op,
            BinaryOperator::StrictNotEqual | BinaryOperator::NotEqual
        );
        let ret_true = self.asm.label();
        let ret_false = self.asm.label();
        let done = self.asm.label();

        self.asm.movzx_r_m8(RAX, lbase, ldisp);
        self.asm.movzx_r_m8(RCX, rbase, rdisp);
        let same_tag = self.asm.label();
        self.asm.cmp_r32_r32(RAX, RCX);
        self.asm.jcc(CC_E, same_tag);

        if strict {
            self.asm.jmp(ret_false);
        } else {
            let check_r_nullish = self.asm.label();
            // undefined(0) and null(1) are contiguous
            self.asm.cmp_r8_imm(RAX, VALUE_TAG_NULL);
            self.asm.jcc(CC_A, check_r_nullish);
            self.asm.cmp_r8_imm(RCX, VALUE_TAG_NULL);
            self.asm.jcc(CC_BE, ret_true);
            self.asm.jmp(ret_false);

            self.asm.bind(check_r_nullish);
            self.asm.cmp_r8_imm(RCX, VALUE_TAG_NULL);
            self.asm.jcc(CC_BE, ret_false);
            self.asm.jmp(slow);
        }

        self.asm.bind(same_tag);
        self.asm.cmp_r8_imm(RAX, VALUE_TAG_NULL);
        self.asm.jcc(CC_BE, ret_true);

        let not_bool = self.asm.label();
        self.asm.cmp_r8_imm(RAX, VALUE_TAG_BOOL);
        self.asm.jcc(CC_NE, not_bool);
        self.asm.movzx_r_m8(RDX, lbase, ldisp + 8);
        self.asm.movzx_r_m8(R8, rbase, rdisp + 8);
        self.asm.cmp_r32_r32(RDX, R8);
        self.asm.jcc(CC_E, ret_true);
        self.asm.jmp(ret_false);

        self.asm.bind(not_bool);
        let not_num = self.asm.label();
        self.asm.cmp_r8_imm(RAX, VALUE_TAG_NUMBER);
        self.asm.jcc(CC_NE, not_num);
        self.asm.movsd_load(XMM0, lbase, ldisp + 8);
        self.asm.movsd_load(XMM1, rbase, rdisp + 8);
        self.asm.ucomisd(XMM0, XMM1);
        self.asm.jcc(CC_P, ret_false);
        self.asm.jcc(CC_E, ret_true);
        self.asm.jmp(ret_false);

        self.asm.bind(not_num);
        let check_str = self.asm.label();
        // object(5) and array(6) are contiguous right above number(4)
        self.asm.cmp_r8_imm(RAX, VALUE_TAG_ARRAY);
        self.asm.jcc(CC_A, check_str);
        self.asm.mov_r_mem(RDX, lbase, ldisp + 8);
        self.asm.cmp_r_mem(RDX, rbase, rdisp + 8);
        self.asm.jcc(CC_E, ret_true);
        self.asm.jmp(ret_false);

        self.asm.bind(check_str);
        self.asm.cmp_r8_imm(RAX, VALUE_TAG_STRING);
        self.asm.jcc(CC_NE, slow);
        self.asm.mov_r_mem(RDX, lbase, ldisp + 8);
        self.asm.cmp_r_mem(RDX, rbase, rdisp + 8);
        self.asm.jcc(CC_E, ret_true);
        self.asm.mov_r_mem(R8, RDX, 8);
        self.asm.mov_r_mem(R9, rbase, rdisp + 8);
        self.asm.cmp_r_mem(R8, R9, 8);
        self.asm.jcc(CC_NE, ret_false);
        self.asm.test_rr(R8, R8);
        self.asm.jcc(CC_E, ret_true);
        let call_str_eq = self.asm.label();
        self.asm
            .cmp_m32_imm(RDX, 4, super::jsstr::HAS_SURROGATE as i32);
        self.asm.jcc(CC_E, call_str_eq);
        self.asm
            .cmp_m32_imm(R9, 4, super::jsstr::HAS_SURROGATE as i32);
        self.asm.jcc(CC_E, call_str_eq);
        let len_lt_8 = self.asm.label();
        let len_lt_4 = self.asm.label();
        self.asm.cmp_r_imm(R8, 16);
        self.asm.jcc(CC_A, call_str_eq);
        self.asm.cmp_r_imm(R8, 8);
        self.asm.jcc(CC_B, len_lt_8);
        // 8..=16 bytes: compare two overlapping 8-byte spans with no uninitialized reads
        self.asm.mov_r_mem(RAX, RDX, 16);
        self.asm.cmp_r_mem(RAX, R9, 16);
        self.asm.jcc(CC_NE, ret_false);
        self.asm.add_rr(RDX, R8);
        self.asm.add_rr(R9, R8);
        self.asm.mov_r_mem(RAX, RDX, 8);
        self.asm.cmp_r_mem(RAX, R9, 8);
        self.asm.jcc(CC_E, ret_true);
        self.asm.jmp(ret_false);

        self.asm.bind(len_lt_8);
        self.asm.cmp_r_imm(R8, 4);
        self.asm.jcc(CC_B, len_lt_4);
        // 4..=7 bytes: compare two overlapping 4-byte spans with no uninitialized reads
        self.asm.mov_r32_mem(RAX, RDX, 16);
        self.asm.cmp_r32_mem(RAX, R9, 16);
        self.asm.jcc(CC_NE, ret_false);
        self.asm.add_rr(RDX, R8);
        self.asm.add_rr(R9, R8);
        self.asm.mov_r32_mem(RAX, RDX, 12);
        self.asm.cmp_r32_mem(RAX, R9, 12);
        self.asm.jcc(CC_E, ret_true);
        self.asm.jmp(ret_false);

        self.asm.bind(len_lt_4);
        self.asm.movzx_r_m8(RAX, RDX, 16);
        self.asm.movzx_r_m8(RCX, R9, 16);
        self.asm.cmp_r32_r32(RAX, RCX);
        self.asm.jcc(CC_NE, ret_false);
        self.asm.cmp_r_imm(R8, 1);
        self.asm.jcc(CC_E, ret_true);
        self.asm.add_rr(RDX, R8);
        self.asm.add_rr(R9, R8);
        self.asm.movzx_r_m8(RAX, RDX, 15);
        self.asm.movzx_r_m8(RCX, R9, 15);
        self.asm.cmp_r32_r32(RAX, RCX);
        self.asm.jcc(CC_NE, ret_false);
        self.asm.cmp_r_imm(R8, 2);
        self.asm.jcc(CC_E, ret_true);
        self.asm.movzx_r_m8(RAX, RDX, 14);
        self.asm.movzx_r_m8(RCX, R9, 14);
        self.asm.cmp_r32_r32(RAX, RCX);
        self.asm.jcc(CC_E, ret_true);
        self.asm.jmp(ret_false);

        self.asm.bind(call_str_eq);
        self.asm.lea_mem(RDI, lbase, ldisp);
        self.asm.lea_mem(RSI, rbase, rdisp);
        self.asm.call_abs(helper_str_eq as *const () as usize);
        self.asm.test_r32(RAX, RAX);
        self.asm.jcc(CC_NE, ret_true);
        self.asm.jmp(ret_false);

        self.asm.bind(ret_true);
        self.asm.mov_ri32(RAX, u32::from(!invert));
        self.asm.jmp(done);
        self.asm.bind(ret_false);
        self.asm.mov_ri32(RAX, u32::from(invert));
        self.asm.bind(done);
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_numeric_binary(
        &mut self,
        op: BinaryOperator,
        lbase: u8,
        ldisp: i32,
        rbase: u8,
        rdisp: i32,
        obase: u8,
        odisp: i32,
        slow: usize,
    ) -> bool {
        match op {
            BinaryOperator::Add
            | BinaryOperator::Subtract
            | BinaryOperator::Multiply
            | BinaryOperator::Divide
            | BinaryOperator::Remainder => {
                self.asm.cmp_m8_imm(lbase, ldisp, VALUE_TAG_NUMBER);
                self.asm.jcc(CC_NE, slow);
                self.asm.cmp_m8_imm(rbase, rdisp, VALUE_TAG_NUMBER);
                self.asm.jcc(CC_NE, slow);
                self.asm.movsd_load(XMM0, lbase, ldisp + 8);
                self.asm.movsd_load(XMM1, rbase, rdisp + 8);
                match op {
                    BinaryOperator::Add => self.asm.addsd(XMM0, XMM1),
                    BinaryOperator::Subtract => self.asm.subsd(XMM0, XMM1),
                    BinaryOperator::Multiply => self.asm.mulsd(XMM0, XMM1),
                    BinaryOperator::Divide => self.asm.divsd(XMM0, XMM1),
                    BinaryOperator::Remainder => {
                        self.asm.call_abs(helper_rem_f64 as *const () as usize);
                    }
                    _ => unreachable!(),
                }
                self.asm.mov_m8_imm(obase, odisp, VALUE_TAG_NUMBER);
                self.asm.movsd_store(obase, odisp + 8, XMM0);
                true
            }
            BinaryOperator::Less
            | BinaryOperator::LessEqual
            | BinaryOperator::Greater
            | BinaryOperator::GreaterEqual => {
                self.asm.cmp_m8_imm(lbase, ldisp, VALUE_TAG_NUMBER);
                self.asm.jcc(CC_NE, slow);
                self.asm.cmp_m8_imm(rbase, rdisp, VALUE_TAG_NUMBER);
                self.asm.jcc(CC_NE, slow);
                self.asm.movsd_load(XMM0, lbase, ldisp + 8);
                self.asm.movsd_load(XMM1, rbase, rdisp + 8);
                let cc = match op {
                    BinaryOperator::Greater => {
                        self.asm.ucomisd(XMM0, XMM1);
                        CC_A
                    }
                    BinaryOperator::GreaterEqual => {
                        self.asm.ucomisd(XMM0, XMM1);
                        CC_AE
                    }
                    BinaryOperator::Less => {
                        self.asm.ucomisd(XMM1, XMM0);
                        CC_A
                    }
                    BinaryOperator::LessEqual => {
                        self.asm.ucomisd(XMM1, XMM0);
                        CC_AE
                    }
                    _ => unreachable!(),
                };
                let is_true = self.asm.label();
                let done = self.asm.label();
                self.asm.jcc(cc, is_true);
                self.asm.mov_m8_imm(obase, odisp, VALUE_TAG_BOOL);
                self.asm.mov_m8_imm(obase, odisp + 8, 0);
                self.asm.jmp(done);
                self.asm.bind(is_true);
                self.asm.mov_m8_imm(obase, odisp, VALUE_TAG_BOOL);
                self.asm.mov_m8_imm(obase, odisp + 8, 1);
                self.asm.bind(done);
                true
            }
            BinaryOperator::BitAnd
            | BinaryOperator::BitOr
            | BinaryOperator::BitXor
            | BinaryOperator::ShiftLeft
            | BinaryOperator::ShiftRight
            | BinaryOperator::ShiftRightUnsigned => {
                self.asm.cmp_m8_imm(lbase, ldisp, VALUE_TAG_NUMBER);
                self.asm.jcc(CC_NE, slow);
                self.asm.cmp_m8_imm(rbase, rdisp, VALUE_TAG_NUMBER);
                self.asm.jcc(CC_NE, slow);
                // a 64-bit truncation keeps the low 32 bits ToInt32 wants for any number under
                // 2^63, so sums that wrap past 2^31 stay here; the rest read as 1 << 63
                self.asm.mov_ri64(R11, 1 << 63);
                self.asm.movsd_load(XMM0, lbase, ldisp + 8);
                self.asm.cvttsd2si_r64(RAX, XMM0);
                self.asm.cmp_r_r(RAX, R11);
                self.asm.jcc(CC_E, slow);
                self.asm.movsd_load(XMM1, rbase, rdisp + 8);
                self.asm.cvttsd2si_r64(RCX, XMM1);
                self.asm.cmp_r_r(RCX, R11);
                self.asm.jcc(CC_E, slow);
                match op {
                    BinaryOperator::BitAnd => {
                        self.asm.and_r32_rr(RAX, RCX);
                        self.asm.cvtsi2sd_r32(XMM0, RAX);
                    }
                    BinaryOperator::BitOr => {
                        self.asm.or_r32_rr(RAX, RCX);
                        self.asm.cvtsi2sd_r32(XMM0, RAX);
                    }
                    BinaryOperator::BitXor => {
                        self.asm.xor_r32_rr(RAX, RCX);
                        self.asm.cvtsi2sd_r32(XMM0, RAX);
                    }
                    BinaryOperator::ShiftLeft => {
                        self.asm.shl_r32_cl(RAX);
                        self.asm.cvtsi2sd_r32(XMM0, RAX);
                    }
                    BinaryOperator::ShiftRight => {
                        self.asm.sar_r32_cl(RAX);
                        self.asm.cvtsi2sd_r32(XMM0, RAX);
                    }
                    BinaryOperator::ShiftRightUnsigned => {
                        self.asm.shr_r32_cl(RAX);
                        self.asm.cvtsi2sd_r64(XMM0, RAX);
                    }
                    _ => unreachable!(),
                }
                self.asm.mov_m8_imm(obase, odisp, VALUE_TAG_NUMBER);
                self.asm.movsd_store(obase, odisp + 8, XMM0);
                true
            }
            _ => false,
        }
    }

    fn emit_safepoint_inline(&mut self, op_pc: usize, check_headroom: bool) {
        self.emit_safepoint_inner(op_pc, check_headroom, None);
    }

    fn emit_safepoint_inner(
        &mut self,
        op_pc: usize,
        check_headroom: bool,
        osr_target: Option<u32>,
    ) {
        let block_ops = (op_pc + 1).saturating_sub(self.block_start).max(1) as i32;
        self.asm.add_m64_imm(R_CTX, OFF_CTX_STEPS, block_ops);
        self.asm.mov_r_mem(RAX, R_CTX, OFF_CTX_STEPS);
        self.asm.cmp_r_mem(RAX, R_CTX, OFF_CTX_SAFEPOINT);
        let sp_stub = self.asm.label();
        let after_sp = self.asm.label();
        self.asm.jcc(CC_AE, sp_stub);
        self.asm.bind(after_sp);
        self.stubs.push(Stub::Safepoint {
            label: sp_stub,
            cont: after_sp,
            osr_target,
        });
        if check_headroom {
            self.asm.cmp_r_mem(R_SP, R_CTX, OFF_CTX_STACK_SAFE_LIMIT);
            let hr_stub = self.asm.label();
            let after_hr = self.asm.label();
            self.asm.jcc(CC_A, hr_stub);
            self.asm.bind(after_hr);
            self.stubs.push(Stub::ReserveHeadroom {
                label: hr_stub,
                cont: after_hr,
            });
        }
    }

    fn emit_step_op_call(&mut self, op_pc: usize, refresh_scopes: bool) {
        self.asm.mov_mem_r(R_CTX, OFF_CTX_SP, R_SP);
        self.asm.mov_rr(RDI, R_CTX);
        self.asm.mov_ri32(RSI, op_pc as u32);
        self.asm.mov_ri32(RDX, u32::from(refresh_scopes));
        self.asm.call_abs(helper_step_op as *const () as usize);
        self.emit_check_helper_status();
    }

    fn defer_step_op(&mut self, op_pc: usize, refresh_scopes: bool, cont: usize) -> usize {
        let lbl = self.asm.label();
        self.stubs.push(Stub::StepOp {
            label: lbl,
            op_pc,
            refresh_scopes,
            cont,
        });
        lbl
    }

    // drops a Value::String located at [base + disp] without rechecking its tag
    fn emit_drop_string(&mut self, base: u8, disp: i32) {
        let done = self.asm.label();
        self.asm.mov_r_mem(RCX, base, disp + 8);
        self.asm.sub_m32_imm(RCX, 0, 1);
        self.asm.jcc(CC_NE, done);
        self.asm.add_m32_imm(RCX, 0, 1);
        self.asm.lea_mem(RDI, base, disp);
        self.asm
            .call_abs(helper_drop_in_place as *const () as usize);
        self.asm.bind(done);
    }

    // compares [R_SP - VAL_SIZE] strictly against a constant string without pushing it
    fn emit_const_str_eq(
        &mut self,
        index: u32,
        invert: bool,
        branch: Option<(bool, usize)>,
        fallthrough: usize,
    ) {
        let text = &self.code.names[index as usize];
        let raw_ptr = text.as_raw_ptr() as u64;
        let bytes = text.as_bytes();
        let len = bytes.len();
        let not_str = self.asm.label();
        let matched = self.asm.label();
        let not_matched = self.asm.label();
        let not_matched_dropped = self.asm.label();

        self.asm.movzx_r_m8(RAX, R_SP, -VAL_SIZE);
        self.asm.cmp_r8_imm(RAX, VALUE_TAG_STRING);
        self.asm.jcc(CC_NE, not_str);

        self.asm.mov_r_mem(RDX, R_SP, -VAL_SIZE + 8);
        self.asm.mov_r_mem(R8, RDX, 8);
        match len {
            0 => {
                self.asm.test_rr(R8, R8);
                self.asm.jcc(CC_E, matched);
                self.asm.jmp(not_matched);
            }
            1 => {
                self.asm.cmp_r_imm(R8, 1);
                self.asm.jcc(CC_NE, not_matched);
                self.asm.cmp_m8_imm(RDX, 16, bytes[0]);
                self.asm.jcc(CC_E, matched);
                self.asm.jmp(not_matched);
            }
            2 => {
                let w = u16::from_le_bytes([bytes[0], bytes[1]]) as i32;
                self.asm.cmp_r_imm(R8, 2);
                self.asm.jcc(CC_NE, not_matched);
                self.asm.movzx_r_m16(RAX, RDX, 16);
                self.asm.cmp_r32_imm(RAX, w);
                self.asm.jcc(CC_E, matched);
                self.asm.jmp(not_matched);
            }
            3 => {
                let w = u16::from_le_bytes([bytes[0], bytes[1]]) as i32;
                self.asm.cmp_r_imm(R8, 3);
                self.asm.jcc(CC_NE, not_matched);
                self.asm.movzx_r_m16(RAX, RDX, 16);
                self.asm.cmp_r32_imm(RAX, w);
                self.asm.jcc(CC_NE, not_matched);
                self.asm.cmp_m8_imm(RDX, 18, bytes[2]);
                self.asm.jcc(CC_E, matched);
                self.asm.jmp(not_matched);
            }
            4 => {
                let d = i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                self.asm.cmp_r_imm(R8, 4);
                self.asm.jcc(CC_NE, not_matched);
                self.asm.cmp_m32_imm(RDX, 16, d);
                self.asm.jcc(CC_E, matched);
                self.asm.jmp(not_matched);
            }
            5..=7 => {
                let d0 = i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                let tail = len - 4;
                let d1 = i32::from_le_bytes([
                    bytes[tail],
                    bytes[tail + 1],
                    bytes[tail + 2],
                    bytes[tail + 3],
                ]);
                self.asm.cmp_r_imm(R8, len as i32);
                self.asm.jcc(CC_NE, not_matched);
                self.asm.cmp_m32_imm(RDX, 16, d0);
                self.asm.jcc(CC_NE, not_matched);
                self.asm.cmp_m32_imm(RDX, 16 + tail as i32, d1);
                self.asm.jcc(CC_E, matched);
                self.asm.jmp(not_matched);
            }
            8 => {
                let q = u64::from_le_bytes(bytes[..8].try_into().expect("8 bytes"));
                self.asm.cmp_r_imm(R8, 8);
                self.asm.jcc(CC_NE, not_matched);
                self.asm.mov_ri64(RAX, q);
                self.asm.cmp_r_mem(RAX, RDX, 16);
                self.asm.jcc(CC_E, matched);
                self.asm.jmp(not_matched);
            }
            9..=16 => {
                let q0 = u64::from_le_bytes(bytes[..8].try_into().expect("8 bytes"));
                let tail = len - 8;
                let q1 = u64::from_le_bytes(bytes[tail..tail + 8].try_into().expect("8 bytes"));
                self.asm.cmp_r_imm(R8, len as i32);
                self.asm.jcc(CC_NE, not_matched);
                self.asm.mov_ri64(RAX, q0);
                self.asm.cmp_r_mem(RAX, RDX, 16);
                self.asm.jcc(CC_NE, not_matched);
                self.asm.mov_ri64(RAX, q1);
                self.asm.cmp_r_mem(RAX, RDX, 16 + tail as i32);
                self.asm.jcc(CC_E, matched);
                self.asm.jmp(not_matched);
            }
            _ => {
                self.asm.mov_ri64(RAX, raw_ptr);
                self.asm.cmp_r_r(RDX, RAX);
                self.asm.jcc(CC_E, matched);
                self.asm.cmp_r_imm(R8, len as i32);
                self.asm.jcc(CC_NE, not_matched);
                self.asm.mov_rr(RDI, RDX);
                self.asm.mov_rr(RSI, RAX);
                self.asm.call_abs(helper_str_eq_raw as *const () as usize);
                self.asm.test_r32(RAX, RAX);
                self.asm.jcc(CC_NE, matched);
                self.asm.jmp(not_matched);
            }
        }

        self.asm.bind(not_str);
        // AL still holds the non-string lhs tag
        self.emit_drop_value(R_SP, -VAL_SIZE);
        self.asm.jmp(not_matched_dropped);

        self.asm.bind(matched);
        self.emit_drop_string(R_SP, -VAL_SIZE);
        if let Some((jump_on_true, target)) = branch {
            self.asm.sub_ri(R_SP, VAL_SIZE);
            let res_true = !invert;
            if res_true == jump_on_true {
                self.asm.jmp(self.pc_labels[target]);
            } else {
                self.asm.jmp(self.pc_labels[fallthrough]);
            }
        } else {
            self.asm.mov_m8_imm(R_SP, -VAL_SIZE, VALUE_TAG_BOOL);
            self.asm.mov_m8_imm(R_SP, -VAL_SIZE + 8, u8::from(!invert));
            self.asm.jmp(self.pc_labels[fallthrough]);
        }

        self.asm.bind(not_matched);
        self.emit_drop_string(R_SP, -VAL_SIZE);
        self.asm.bind(not_matched_dropped);
        if let Some((jump_on_true, target)) = branch {
            self.asm.sub_ri(R_SP, VAL_SIZE);
            let res_true = invert;
            if res_true == jump_on_true {
                self.asm.jmp(self.pc_labels[target]);
            }
        } else {
            self.asm.mov_m8_imm(R_SP, -VAL_SIZE, VALUE_TAG_BOOL);
            self.asm.mov_m8_imm(R_SP, -VAL_SIZE + 8, u8::from(invert));
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn emit_this_get_prop(&mut self, op_pc: usize, name: u32, ic: u32, end_pc: usize) {
        let ic_ptr = &self.code.ics[ic as usize] as *const PropIc;
        let miss = self.asm.label();
        let getter_slow = self.asm.label();
        self.stubs.push(Stub::ThisGetPropSlow {
            label: miss,
            getter_slow,
            op_pc,
            name,
            ic,
            ic_ptr,
            cont: self.pc_labels[end_pc],
        });
        self.asm.mov_r_mem(R11, R_CTX, OFF_CTX_THIS_PTR);
        self.emit_mono_ic_get(ic_ptr, R11, 0, R_SP, 0, miss, getter_slow);
        self.asm.add_ri(R_SP, VAL_SIZE);
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn emit_const_num_bin(
        &mut self,
        op_pc: usize,
        value: f64,
        bin_op: BinaryOperator,
        end_pc: usize,
    ) {
        let slow = self.asm.label();
        let bits = value.to_bits();
        self.stubs.push(Stub::NumConstBinSlow {
            label: slow,
            op_pc: op_pc + 1,
            value_bits: bits,
            cont: self.pc_labels[end_pc],
        });
        self.asm.cmp_m8_imm(R_SP, -VAL_SIZE, VALUE_TAG_NUMBER);
        self.asm.jcc(CC_NE, slow);
        self.asm.movsd_load(XMM0, R_SP, -VAL_SIZE + 8);
        self.asm.mov_ri64(RAX, bits);
        self.asm.movq_xmm_r(XMM1, RAX);
        match bin_op {
            BinaryOperator::Add => self.asm.addsd(XMM0, XMM1),
            BinaryOperator::Subtract => self.asm.subsd(XMM0, XMM1),
            BinaryOperator::Multiply => self.asm.mulsd(XMM0, XMM1),
            BinaryOperator::Divide => self.asm.divsd(XMM0, XMM1),
            _ => unreachable!(),
        }
        self.asm.movsd_store(R_SP, -VAL_SIZE + 8, XMM0);
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn emit_const_num_cmp_jump(
        &mut self,
        op_pc: usize,
        value: f64,
        cmp_op: BinaryOperator,
        target: usize,
        end_pc: usize,
    ) {
        let cmp_pc = op_pc + 1;
        let end_label = self.pc_labels[end_pc];
        let bits = value.to_bits();
        match cmp_op {
            BinaryOperator::Less
            | BinaryOperator::LessEqual
            | BinaryOperator::Greater
            | BinaryOperator::GreaterEqual => {
                let slow = self.asm.label();
                self.stubs.push(Stub::NumConstBinSlow {
                    label: slow,
                    op_pc: cmp_pc,
                    value_bits: bits,
                    cont: end_label,
                });
                self.asm.cmp_m8_imm(R_SP, -VAL_SIZE, VALUE_TAG_NUMBER);
                self.asm.jcc(CC_NE, slow);
                self.asm.movsd_load(XMM0, R_SP, -VAL_SIZE + 8);
                self.asm.mov_ri64(RAX, bits);
                self.asm.movq_xmm_r(XMM1, RAX);
                self.asm.sub_ri(R_SP, VAL_SIZE);
                let cc_true = match cmp_op {
                    BinaryOperator::Greater => {
                        self.asm.ucomisd(XMM0, XMM1);
                        CC_A
                    }
                    BinaryOperator::GreaterEqual => {
                        self.asm.ucomisd(XMM0, XMM1);
                        CC_AE
                    }
                    BinaryOperator::Less => {
                        self.asm.ucomisd(XMM1, XMM0);
                        CC_A
                    }
                    BinaryOperator::LessEqual => {
                        self.asm.ucomisd(XMM1, XMM0);
                        CC_AE
                    }
                    _ => unreachable!(),
                };
                self.asm.jcc(cc_true, end_label);
                if target <= cmp_pc {
                    self.emit_safepoint_inline(cmp_pc, true);
                }
                self.asm.jmp(self.pc_labels[target]);
            }
            BinaryOperator::StrictEqual | BinaryOperator::StrictNotEqual => {
                let not_num = self.asm.label();
                let take_jump = self.asm.label();
                self.asm.movzx_r_m8(RAX, R_SP, -VAL_SIZE);
                self.asm.cmp_r8_imm(RAX, VALUE_TAG_NUMBER);
                self.asm.jcc(CC_NE, not_num);
                self.asm.movsd_load(XMM0, R_SP, -VAL_SIZE + 8);
                self.asm.mov_ri64(RAX, bits);
                self.asm.movq_xmm_r(XMM1, RAX);
                self.asm.sub_ri(R_SP, VAL_SIZE);
                self.asm.ucomisd(XMM0, XMM1);
                if matches!(cmp_op, BinaryOperator::StrictEqual) {
                    self.asm.jcc(CC_P, take_jump);
                    self.asm.jcc(CC_E, end_label);
                    self.asm.jmp(take_jump);
                } else {
                    self.asm.jcc(CC_P, end_label);
                    self.asm.jcc(CC_NE, end_label);
                    self.asm.jmp(take_jump);
                }
                self.asm.bind(not_num);
                self.asm.sub_ri(R_SP, VAL_SIZE);
                // al still holds the non-number lhs tag
                self.emit_drop_value(R_SP, 0);
                if matches!(cmp_op, BinaryOperator::StrictNotEqual) {
                    self.asm.jmp(end_label);
                }
                self.asm.bind(take_jump);
                if target <= cmp_pc {
                    self.emit_safepoint_inline(cmp_pc, true);
                }
                self.asm.jmp(self.pc_labels[target]);
            }
            _ => unreachable!(),
        }
    }

    fn emit_all(&mut self) {
        self.emit_prologue();
        let ops_len = self.code.ops.len();
        let is_target = compute_is_target(self.code);
        let mut op_pc = 0usize;
        let mut active_loop_end: Option<usize> = None;
        while op_pc < ops_len {
            if active_loop_end.is_none() && is_target[op_pc] {
                if let Some(plan) =
                    super::jit_opt::match_prop_sum_loop(self.code, op_pc, &is_target)
                {
                    let baseline_head = self.asm.label();
                    let entry_label = self.pc_labels[op_pc];
                    let exit_label = self.pc_labels[plan.exit_pc];
                    let epilogue = self.epilogue;
                    super::jit_opt::emit_prop_sum_loop(
                        &mut self.asm,
                        &plan,
                        entry_label,
                        baseline_head,
                        exit_label,
                        epilogue,
                    );
                    self.asm.bind(baseline_head);
                    self.block_start = op_pc;
                    active_loop_end = Some(plan.backedge_pc);
                } else if let Some(plan) =
                    super::jit_opt::match_array_sum_loop(self.code, op_pc, &is_target)
                {
                    let baseline_head = self.asm.label();
                    let entry_label = self.pc_labels[op_pc];
                    let exit_label = self.pc_labels[plan.exit_pc];
                    let epilogue = self.epilogue;
                    super::jit_opt::emit_array_sum_loop(
                        &mut self.asm,
                        &plan,
                        entry_label,
                        baseline_head,
                        exit_label,
                        epilogue,
                    );
                    self.asm.bind(baseline_head);
                    self.block_start = op_pc;
                    active_loop_end = Some(plan.backedge_pc);
                } else if let Some(plan) =
                    super::jit_opt::match_array_fill_loop(self.code, op_pc, &is_target)
                {
                    let baseline_head = self.asm.label();
                    let entry_label = self.pc_labels[op_pc];
                    let exit_label = self.pc_labels[plan.exit_pc];
                    let epilogue = self.epilogue;
                    super::jit_opt::emit_array_fill_loop(
                        &mut self.asm,
                        &plan,
                        entry_label,
                        baseline_head,
                        exit_label,
                        epilogue,
                    );
                    self.asm.bind(baseline_head);
                    self.block_start = op_pc;
                    active_loop_end = Some(plan.backedge_pc);
                } else if let Some(plan) =
                    super::jit_loop::match_numeric_for_loop(self.code, op_pc, &is_target)
                {
                    let baseline_head = self.asm.label();
                    let entry_label = self.pc_labels[op_pc];
                    let exit_label = self.pc_labels[plan.exit_pc];
                    let epilogue = self.epilogue;
                    super::jit_loop::emit_numeric_for_loop(
                        &mut self.asm,
                        &plan,
                        entry_label,
                        baseline_head,
                        exit_label,
                        epilogue,
                    );
                    self.asm.bind(baseline_head);
                    self.block_start = op_pc;
                    active_loop_end = Some(plan.backedge_pc);
                } else {
                    self.asm.bind(self.pc_labels[op_pc]);
                    self.block_start = op_pc;
                }
            } else {
                self.asm.bind(self.pc_labels[op_pc]);
                if is_target[op_pc] {
                    self.block_start = op_pc;
                }
            }
            if active_loop_end == Some(op_pc) {
                active_loop_end = None;
            }
            let op = self.code.ops[op_pc];
            if let Op::String(index) = op {
                // elide zero-interpolation TemplateConcat(1) and fuse constant string equality
                let has_tc1 = op_pc + 1 < ops_len
                    && !is_target[op_pc + 1]
                    && matches!(self.code.ops[op_pc + 1], Op::TemplateConcat(1));
                let after_str = op_pc + 1 + usize::from(has_tc1);
                if after_str < ops_len
                    && !is_target[after_str]
                    && self.code.names[index as usize].is_ascii_fast()
                    && let Op::Binary(
                        bin_op @ (BinaryOperator::StrictEqual | BinaryOperator::StrictNotEqual),
                    ) = self.code.ops[after_str]
                {
                    let invert = matches!(bin_op, BinaryOperator::StrictNotEqual);
                    let next_after_bin = after_str + 1;
                    let branch = if next_after_bin < ops_len && !is_target[next_after_bin] {
                        match self.code.ops[next_after_bin] {
                            Op::JumpIfFalse(t) if (t as usize) > next_after_bin => {
                                Some((false, t as usize))
                            }
                            Op::JumpIfTrue(t) if (t as usize) > next_after_bin => {
                                Some((true, t as usize))
                            }
                            _ => None,
                        }
                    } else {
                        None
                    };
                    let end_pc = next_after_bin + usize::from(branch.is_some());
                    self.emit_const_str_eq(index, invert, branch, end_pc);
                    // leave interior fused pc_labels unbound so OSR cannot enter mid-sequence
                    op_pc = end_pc;
                    continue;
                }
                if has_tc1 {
                    self.emit_op(op_pc, op);
                    op_pc += 2;
                    continue;
                }
            } else if matches!(op, Op::This)
                && op_pc + 1 < ops_len
                && !is_target[op_pc + 1]
                && let Op::GetProp { name, ic } = self.code.ops[op_pc + 1]
            {
                self.emit_this_get_prop(op_pc, name, ic, op_pc + 2);
                op_pc += 2;
                continue;
            } else if let Op::Number(value) = op
                && op_pc + 1 < ops_len
                && !is_target[op_pc + 1]
            {
                match self.code.ops[op_pc + 1] {
                    Op::Binary(
                        bin_op @ (BinaryOperator::Add
                        | BinaryOperator::Subtract
                        | BinaryOperator::Multiply
                        | BinaryOperator::Divide),
                    ) => {
                        self.emit_const_num_bin(op_pc, value, bin_op, op_pc + 2);
                        op_pc += 2;
                        continue;
                    }
                    Op::JumpIfNotCompare {
                        op:
                            cmp_op @ (BinaryOperator::Less
                            | BinaryOperator::LessEqual
                            | BinaryOperator::Greater
                            | BinaryOperator::GreaterEqual
                            | BinaryOperator::StrictEqual
                            | BinaryOperator::StrictNotEqual),
                        target,
                    } => {
                        self.emit_const_num_cmp_jump(
                            op_pc,
                            value,
                            cmp_op,
                            target as usize,
                            op_pc + 2,
                        );
                        op_pc += 2;
                        continue;
                    }
                    _ => {}
                }
            }
            if let Op::GetRegProp { reg, name, ic } = op {
                let mut end_pc = op_pc + 1;
                let mut run = vec![(op_pc, name, ic)];
                while end_pc < ops_len
                    && !is_target[end_pc]
                    && let Op::GetRegProp {
                        reg: next_reg,
                        name: next_name,
                        ic: next_ic,
                    } = self.code.ops[end_pc]
                    && next_reg == reg
                {
                    run.push((end_pc, next_name, next_ic));
                    end_pc += 1;
                }
                if run.len() >= 2 {
                    self.emit_fused_reg_props(reg, &run, end_pc);
                    op_pc = end_pc;
                    continue;
                }
            }
            self.emit_op(op_pc, op);
            op_pc += 1;
        }
        self.asm.bind(self.pc_labels[ops_len]);
        self.emit_epilogue();
        self.emit_stubs();
    }

    fn emit_fused_reg_props(&mut self, reg: u16, ops: &[(usize, u32, u32)], end_pc: usize) {
        let off = reg as i32 * VAL_SIZE;
        let len = ops.len();
        let misses: Vec<usize> = (0..len).map(|_| self.asm.label()).collect();
        let getters: Vec<usize> = (0..len).map(|_| self.asm.label()).collect();
        let full_slows: Vec<usize> = (0..len).map(|_| self.asm.label()).collect();
        let reloads: Vec<Option<usize>> = (0..len)
            .map(|i| (i > 0).then(|| self.asm.label()))
            .collect();
        let prop_bodies: Vec<usize> = (0..len).map(|_| self.asm.label()).collect();
        let poly_probes: Vec<usize> = (0..len).map(|_| self.asm.label()).collect();
        let matched: Vec<usize> = (0..len).map(|_| self.asm.label()).collect();
        let not_data: Vec<usize> = (0..len).map(|_| self.asm.label()).collect();
        let clone_slows: Vec<Option<usize>> = (0..len)
            .map(|i| (i + 1 < len).then(|| self.asm.label()))
            .collect();
        let end_label = self.pc_labels[end_pc];

        for (i, &(op_pc, name, ic)) in ops.iter().enumerate() {
            let ic_ptr = &self.code.ics[ic as usize] as *const PropIc;
            let cont = if i + 1 < len {
                reloads[i + 1].expect("interior reload label")
            } else {
                end_label
            };
            self.stubs.push(Stub::GetPropSlow {
                label: misses[i],
                getter_slow: getters[i],
                full_slow: full_slows[i],
                op_pc,
                name,
                ic,
                mode: 1,
                ic_ptr,
                recv_reg_or_local: Some((true, 0, reg)),
                cont,
            });
        }

        // validate receiver once: R8 = entry ptr, R10 = props_ptr, R11d = shape_id != 0
        self.asm.cmp_m8_imm(R_REGS, off, VALUE_TAG_OBJECT);
        self.asm.jcc(CC_NE, misses[0]);
        self.asm.mov_r_mem(RCX, R_REGS, off + 8);
        self.emit_object_entry_lookup(false, misses[0]);
        self.asm.mov_r32_mem(R11, R8, OFF_OBJ_SHAPE_ID);
        self.asm.test_r32(R11, R11);
        self.asm.jcc(CC_E, misses[0]);
        self.asm.test_m8_imm(R8, OFF_OBJ_JIT_FLAGS, JIT_FLAG_PROXY);
        self.asm.jcc(CC_NE, misses[0]);
        self.asm.mov_r_mem(R10, R8, OFF_OBJ_PROPS_PTR);

        for (i, &(_, _, ic)) in ops.iter().enumerate() {
            let ic_ptr = &self.code.ics[ic as usize] as *const PropIc;
            self.asm.bind(prop_bodies[i]);
            self.asm.mov_ri64(R9, ic_ptr as u64);
            self.asm.cmp_r32_mem(R11, R9, OFF_MONO_SHAPE_ID);
            self.asm.jcc(CC_NE, poly_probes[i]);

            self.asm.bind(matched[i]);
            self.asm.cmp_m8_imm(R9, OFF_MONO_KIND, MONO_OWN_DATA);
            self.asm.jcc(CC_NE, not_data[i]);
            // add into RDX so R10 stays props_ptr for subsequent reads in the run
            self.asm.movzx_r_m16(RDX, R9, OFF_MONO_INDEX);
            self.asm.shl_ri(RDX, 4);
            self.asm.add_rr(RDX, R10);
            self.asm.movzx_r_m8(RAX, RDX, 0);
            self.asm.cmp_r8_imm(RAX, VALUE_TAG_BINDING);
            self.asm.jcc(CC_AE, misses[i]);
            self.asm.movdqu_load(XMM0, RDX, 0);
            self.asm.movdqu_store(R_SP, 0, XMM0);
            if let Some(clone_slow) = clone_slows[i] {
                let jsstr = self.asm.label();
                let clone_done = self.asm.label();
                self.asm.cmp_r8_imm(RAX, VALUE_TAG_ARRAY_ITER);
                self.asm.jcc(CC_BE, clone_done);
                self.asm.cmp_r8_imm(RAX, VALUE_TAG_STRING);
                self.asm.jcc(CC_E, jsstr);
                self.asm.cmp_r8_imm(RAX, VALUE_TAG_SYMBOL);
                self.asm.jcc(CC_NE, clone_slow);
                self.asm.bind(jsstr);
                self.asm.mov_r_mem(RCX, R_SP, 8);
                self.asm.add_m32_imm(RCX, 0, 1);
                self.asm.bind(clone_done);
                self.asm.add_ri(R_SP, VAL_SIZE);
            } else {
                self.emit_clone_value(R_SP, 0);
                self.asm.add_ri(R_SP, VAL_SIZE);
            }
        }
        self.asm.jmp(end_label);

        // out-of-line cold paths: poly IC probes, getters, non-jsstr clones, and reloads
        for i in 0..len {
            self.asm.bind(poly_probes[i]);
            for k in 1..MONO_COUNT {
                self.asm.add_ri(R9, MONO_ENTRY_SIZE);
                self.asm.cmp_r32_mem(R11, R9, OFF_MONO_SHAPE_ID);
                self.asm.jcc(CC_E, matched[i]);
                if k + 1 == MONO_COUNT {
                    self.asm.jmp(misses[i]);
                }
            }
            self.asm.bind(not_data[i]);
            self.asm.cmp_m8_imm(R9, OFF_MONO_KIND, MONO_OWN_GETTER);
            self.asm.jcc(CC_E, getters[i]);
            self.asm.jmp(misses[i]);
            if let Some(clone_slow) = clone_slows[i] {
                self.asm.bind(clone_slow);
                self.asm.mov_mem_r(RSP, SCRATCH_SAVE0, R8);
                self.asm.mov_mem_r(RSP, SCRATCH_SAVE1, R10);
                self.asm.mov_mem_r(RSP, SCRATCH_SAVE2, R11);
                self.asm.lea_mem(RDI, R_SP, 0);
                self.asm
                    .call_abs(helper_clone_in_place as *const () as usize);
                self.asm.mov_r_mem(R8, RSP, SCRATCH_SAVE0);
                self.asm.mov_r_mem(R10, RSP, SCRATCH_SAVE1);
                self.asm.mov_r_mem(R11, RSP, SCRATCH_SAVE2);
                self.asm.add_ri(R_SP, VAL_SIZE);
                self.asm.jmp(prop_bodies[i + 1]);
            }
            if let Some(reload) = reloads[i] {
                self.asm.bind(reload);
                self.asm.cmp_m8_imm(R_REGS, off, VALUE_TAG_OBJECT);
                self.asm.jcc(CC_NE, misses[i]);
                self.asm.mov_r_mem(RCX, R_REGS, off + 8);
                self.emit_object_entry_lookup(false, misses[i]);
                self.asm.mov_r32_mem(R11, R8, OFF_OBJ_SHAPE_ID);
                self.asm.test_r32(R11, R11);
                self.asm.jcc(CC_E, misses[i]);
                self.asm.test_m8_imm(R8, OFF_OBJ_JIT_FLAGS, JIT_FLAG_PROXY);
                self.asm.jcc(CC_NE, misses[i]);
                self.asm.mov_r_mem(R10, R8, OFF_OBJ_PROPS_PTR);
                self.asm.jmp(prop_bodies[i]);
            }
        }
    }

    fn emit_op(&mut self, op_pc: usize, op: Op) {
        let next_pc = op_pc + 1;
        let next_label = self.pc_labels[next_pc];
        let code_ptr = self.code as *const Code as u64;
        match op {
            Op::Nop => {}
            Op::Undefined => {
                self.asm.mov_m8_imm(R_SP, 0, VALUE_TAG_UNDEFINED);
                self.asm.add_ri(R_SP, VAL_SIZE);
            }
            Op::Uninitialized => {
                self.asm.mov_m8_imm(R_SP, 0, VALUE_TAG_UNINITIALIZED);
                self.asm.add_ri(R_SP, VAL_SIZE);
            }
            Op::Null => {
                self.asm.mov_m8_imm(R_SP, 0, VALUE_TAG_NULL);
                self.asm.add_ri(R_SP, VAL_SIZE);
            }
            Op::True => {
                self.asm.mov_m8_imm(R_SP, 0, VALUE_TAG_BOOL);
                self.asm.mov_m8_imm(R_SP, 8, 1);
                self.asm.add_ri(R_SP, VAL_SIZE);
            }
            Op::False => {
                self.asm.mov_m8_imm(R_SP, 0, VALUE_TAG_BOOL);
                self.asm.mov_m8_imm(R_SP, 8, 0);
                self.asm.add_ri(R_SP, VAL_SIZE);
            }
            Op::Number(value) => {
                self.asm.mov_m8_imm(R_SP, 0, VALUE_TAG_NUMBER);
                self.asm.mov_ri64(RAX, value.to_bits());
                self.asm.mov_mem_r(R_SP, 8, RAX);
                self.asm.add_ri(R_SP, VAL_SIZE);
            }
            Op::String(index) => {
                let raw_ptr = self.code.names[index as usize].as_raw_ptr() as u64;
                self.asm.mov_m8_imm(R_SP, 0, VALUE_TAG_STRING);
                self.asm.mov_ri64(RAX, raw_ptr);
                self.asm.mov_mem_r(R_SP, 8, RAX);
                self.asm.add_m32_imm(RAX, 0, 1);
                self.asm.add_ri(R_SP, VAL_SIZE);
            }
            Op::GlobalThis => {
                if self.realm == 0 {
                    self.asm.mov_m8_imm(R_SP, 0, Value::Window.tag());
                } else {
                    self.asm.mov_rr(RDI, R_RT);
                    self.asm.mov_rr(RSI, R_SP);
                    self.asm
                        .call_abs(helper_global_this_leaf as *const () as usize);
                }
                self.asm.add_ri(R_SP, VAL_SIZE);
            }
            Op::Pop => {
                self.asm.sub_ri(R_SP, VAL_SIZE);
                self.asm.movzx_r_m8(RAX, R_SP, 0);
                self.emit_drop_value(R_SP, 0);
            }
            Op::Dup => {
                self.asm.movdqu_load(XMM0, R_SP, -VAL_SIZE);
                self.asm.movdqu_store(R_SP, 0, XMM0);
                self.asm.movzx_r_m8(RAX, R_SP, 0);
                self.asm.add_ri(R_SP, VAL_SIZE);
                self.emit_clone_value(R_SP, -VAL_SIZE);
            }
            Op::Dup2 => {
                self.asm.movdqu_load(XMM0, R_SP, -2 * VAL_SIZE);
                self.asm.movdqu_load(XMM1, R_SP, -VAL_SIZE);
                self.asm.movdqu_store(R_SP, 0, XMM0);
                self.asm.movdqu_store(R_SP, VAL_SIZE, XMM1);
                self.asm.add_ri(R_SP, 2 * VAL_SIZE);
                self.asm.movzx_r_m8(RAX, R_SP, -2 * VAL_SIZE);
                self.emit_clone_value(R_SP, -2 * VAL_SIZE);
                self.asm.movzx_r_m8(RAX, R_SP, -VAL_SIZE);
                self.emit_clone_value(R_SP, -VAL_SIZE);
            }
            Op::Swap => {
                self.asm.movdqu_load(XMM0, R_SP, -2 * VAL_SIZE);
                self.asm.movdqu_load(XMM1, R_SP, -VAL_SIZE);
                self.asm.movdqu_store(R_SP, -2 * VAL_SIZE, XMM1);
                self.asm.movdqu_store(R_SP, -VAL_SIZE, XMM0);
            }
            Op::Dup3 => {
                self.asm.movdqu_load(XMM0, R_SP, -3 * VAL_SIZE);
                self.asm.movdqu_load(XMM1, R_SP, -2 * VAL_SIZE);
                self.asm.movdqu_load(XMM2, R_SP, -VAL_SIZE);
                self.asm.movdqu_store(R_SP, 0, XMM0);
                self.asm.movdqu_store(R_SP, VAL_SIZE, XMM1);
                self.asm.movdqu_store(R_SP, 2 * VAL_SIZE, XMM2);
                self.asm.add_ri(R_SP, 3 * VAL_SIZE);
                self.asm.movzx_r_m8(RAX, R_SP, -3 * VAL_SIZE);
                self.emit_clone_value(R_SP, -3 * VAL_SIZE);
                self.asm.movzx_r_m8(RAX, R_SP, -2 * VAL_SIZE);
                self.emit_clone_value(R_SP, -2 * VAL_SIZE);
                self.asm.movzx_r_m8(RAX, R_SP, -VAL_SIZE);
                self.emit_clone_value(R_SP, -VAL_SIZE);
            }
            Op::RotateDown3 => {
                self.asm.movdqu_load(XMM0, R_SP, -3 * VAL_SIZE);
                self.asm.movdqu_load(XMM1, R_SP, -2 * VAL_SIZE);
                self.asm.movdqu_load(XMM2, R_SP, -VAL_SIZE);
                self.asm.movdqu_store(R_SP, -3 * VAL_SIZE, XMM2);
                self.asm.movdqu_store(R_SP, -2 * VAL_SIZE, XMM0);
                self.asm.movdqu_store(R_SP, -VAL_SIZE, XMM1);
            }
            Op::RotateDown4 => {
                self.asm.movdqu_load(XMM0, R_SP, -4 * VAL_SIZE);
                self.asm.movdqu_load(XMM1, R_SP, -3 * VAL_SIZE);
                self.asm.movdqu_load(XMM2, R_SP, -2 * VAL_SIZE);
                self.asm.movdqu_load(XMM3, R_SP, -VAL_SIZE);
                self.asm.movdqu_store(R_SP, -4 * VAL_SIZE, XMM3);
                self.asm.movdqu_store(R_SP, -3 * VAL_SIZE, XMM0);
                self.asm.movdqu_store(R_SP, -2 * VAL_SIZE, XMM1);
                self.asm.movdqu_store(R_SP, -VAL_SIZE, XMM2);
            }
            Op::RotateDown5 => {
                self.asm.movdqu_load(XMM0, R_SP, -5 * VAL_SIZE);
                self.asm.movdqu_load(XMM1, R_SP, -4 * VAL_SIZE);
                self.asm.movdqu_load(XMM2, R_SP, -3 * VAL_SIZE);
                self.asm.movdqu_load(XMM3, R_SP, -2 * VAL_SIZE);
                self.asm.movdqu_load(XMM4, R_SP, -VAL_SIZE);
                self.asm.movdqu_store(R_SP, -5 * VAL_SIZE, XMM4);
                self.asm.movdqu_store(R_SP, -4 * VAL_SIZE, XMM0);
                self.asm.movdqu_store(R_SP, -3 * VAL_SIZE, XMM1);
                self.asm.movdqu_store(R_SP, -2 * VAL_SIZE, XMM2);
                self.asm.movdqu_store(R_SP, -VAL_SIZE, XMM3);
            }
            Op::RotateUp3 => {
                self.asm.movdqu_load(XMM0, R_SP, -3 * VAL_SIZE);
                self.asm.movdqu_load(XMM1, R_SP, -2 * VAL_SIZE);
                self.asm.movdqu_load(XMM2, R_SP, -VAL_SIZE);
                self.asm.movdqu_store(R_SP, -3 * VAL_SIZE, XMM1);
                self.asm.movdqu_store(R_SP, -2 * VAL_SIZE, XMM2);
                self.asm.movdqu_store(R_SP, -VAL_SIZE, XMM0);
            }
            Op::RotateUp4 => {
                self.asm.movdqu_load(XMM0, R_SP, -4 * VAL_SIZE);
                self.asm.movdqu_load(XMM1, R_SP, -3 * VAL_SIZE);
                self.asm.movdqu_load(XMM2, R_SP, -2 * VAL_SIZE);
                self.asm.movdqu_load(XMM3, R_SP, -VAL_SIZE);
                self.asm.movdqu_store(R_SP, -4 * VAL_SIZE, XMM1);
                self.asm.movdqu_store(R_SP, -3 * VAL_SIZE, XMM2);
                self.asm.movdqu_store(R_SP, -2 * VAL_SIZE, XMM3);
                self.asm.movdqu_store(R_SP, -VAL_SIZE, XMM0);
            }
            Op::GetReg { reg, name } => {
                let off = reg as i32 * VAL_SIZE;
                let tdz = self.asm.label();
                self.stubs.push(Stub::TdzReg {
                    label: tdz,
                    name_or_reg: name,
                    from_layout: 0,
                    next_pc,
                });
                self.asm.movzx_r_m8(RAX, R_REGS, off);
                self.asm.cmp_r8_imm(RAX, VALUE_TAG_UNINITIALIZED);
                self.asm.jcc(CC_E, tdz);
                self.asm.movdqu_load(XMM0, R_REGS, off);
                self.asm.movdqu_store(R_SP, 0, XMM0);
                self.asm.add_ri(R_SP, VAL_SIZE);
                self.emit_clone_value(R_SP, -VAL_SIZE);
            }
            Op::SetReg { reg, name } => {
                let off = reg as i32 * VAL_SIZE;
                let tdz = self.asm.label();
                self.stubs.push(Stub::TdzReg {
                    label: tdz,
                    name_or_reg: name,
                    from_layout: 0,
                    next_pc,
                });
                self.asm.movzx_r_m8(RAX, R_REGS, off);
                self.asm.cmp_r8_imm(RAX, VALUE_TAG_UNINITIALIZED);
                self.asm.jcc(CC_E, tdz);
                self.emit_overwrite_slot(R_REGS, off, R_SP, -VAL_SIZE, true);
            }
            Op::SetRegPop { reg } => {
                let off = reg as i32 * VAL_SIZE;
                let tdz = self.asm.label();
                self.stubs.push(Stub::TdzReg {
                    label: tdz,
                    name_or_reg: reg as u32,
                    from_layout: 1,
                    next_pc,
                });
                self.asm.movzx_r_m8(RAX, R_REGS, off);
                self.asm.cmp_r8_imm(RAX, VALUE_TAG_UNINITIALIZED);
                self.asm.jcc(CC_E, tdz);
                self.asm.sub_ri(R_SP, VAL_SIZE);
                self.emit_overwrite_slot(R_REGS, off, R_SP, 0, false);
            }
            Op::InitReg(reg) => {
                let off = reg as i32 * VAL_SIZE;
                self.asm.movzx_r_m8(RAX, R_REGS, off);
                self.asm.sub_ri(R_SP, VAL_SIZE);
                self.emit_overwrite_slot(R_REGS, off, R_SP, 0, false);
            }
            Op::UpdateReg {
                reg,
                increment,
                prefix,
                ..
            } => {
                let off = reg as i32 * VAL_SIZE;
                let slow = self.defer_step_op(op_pc, false, next_label);
                self.asm.cmp_m8_imm(R_REGS, off, VALUE_TAG_NUMBER);
                self.asm.jcc(CC_NE, slow);
                self.asm.movsd_load(XMM0, R_REGS, off + 8);
                let delta = if increment { 1.0f64 } else { -1.0f64 };
                self.asm.mov_ri64(RAX, delta.to_bits());
                self.asm.movq_xmm_r(XMM1, RAX);
                if prefix {
                    self.asm.addsd(XMM0, XMM1);
                    self.asm.movsd_store(R_REGS, off + 8, XMM0);
                    self.asm.mov_m8_imm(R_SP, 0, VALUE_TAG_NUMBER);
                    self.asm.movsd_store(R_SP, 8, XMM0);
                } else {
                    self.asm.mov_m8_imm(R_SP, 0, VALUE_TAG_NUMBER);
                    self.asm.movsd_store(R_SP, 8, XMM0);
                    self.asm.addsd(XMM0, XMM1);
                    self.asm.movsd_store(R_REGS, off + 8, XMM0);
                }
                self.asm.add_ri(R_SP, VAL_SIZE);
            }
            Op::UpdateRegPop { reg, increment } => {
                let off = reg as i32 * VAL_SIZE;
                let slow = self.defer_step_op(op_pc, false, next_label);
                self.asm.cmp_m8_imm(R_REGS, off, VALUE_TAG_NUMBER);
                self.asm.jcc(CC_NE, slow);
                self.asm.movsd_load(XMM0, R_REGS, off + 8);
                let delta = if increment { 1.0f64 } else { -1.0f64 };
                self.asm.mov_ri64(RAX, delta.to_bits());
                self.asm.movq_xmm_r(XMM1, RAX);
                self.asm.addsd(XMM0, XMM1);
                self.asm.movsd_store(R_REGS, off + 8, XMM0);
            }
            Op::UninitRegs { index, count } if count <= 8 => {
                for i in 0..count {
                    let off = (index as i32 + i as i32) * VAL_SIZE;
                    self.asm.movzx_r_m8(RAX, R_REGS, off);
                    self.asm.movdqu_load(XMM0, R_REGS, off);
                    self.asm.movdqu_store(RSP, SCRATCH_VAL, XMM0);
                    self.asm.mov_m8_imm(R_REGS, off, VALUE_TAG_UNINITIALIZED);
                    self.emit_drop_value(RSP, SCRATCH_VAL);
                }
            }
            Op::GetLocal { depth, index, .. } if (depth as usize) < SCOPE_CACHE_DEPTH => {
                let slow = self.defer_step_op(op_pc, false, next_label);
                let binding = self.asm.label();
                let done = self.asm.label();
                let off = index as i32 * VAL_SIZE;
                self.emit_load_scope_ptr(depth, index, R10, slow);
                self.asm.movzx_r_m8(RAX, R10, off);
                self.asm.cmp_r8_imm(RAX, VALUE_TAG_UNINITIALIZED);
                self.asm.jcc(CC_E, slow);
                self.asm.cmp_r8_imm(RAX, VALUE_TAG_BINDING);
                self.asm.jcc(CC_AE, binding);
                self.asm.movdqu_load(XMM0, R10, off);
                self.asm.movdqu_store(R_SP, 0, XMM0);
                self.asm.add_ri(R_SP, VAL_SIZE);
                self.emit_clone_value(R_SP, -VAL_SIZE);
                self.asm.jmp(done);
                // zero-sync leaf read for ES module Binding/ConstBinding
                self.asm.bind(binding);
                self.asm.lea_mem(RDI, R10, off);
                self.asm.mov_rr(RSI, R_SP);
                self.asm.call_abs(helper_read_binding as *const () as usize);
                self.asm.test_r32(RAX, RAX);
                self.asm.jcc(CC_E, slow);
                self.asm.add_ri(R_SP, VAL_SIZE);
                self.asm.bind(done);
            }
            Op::GetLocal { depth, index, .. } => {
                let slow = self.defer_step_op(op_pc, false, next_label);
                self.asm.mov_rr(RDI, R_CTX);
                self.asm.mov_ri32(RSI, depth as u32);
                self.asm.mov_ri32(RDX, index as u32);
                self.asm.mov_rr(RCX, R_SP);
                self.asm
                    .call_abs(helper_get_local_deep as *const () as usize);
                self.asm.test_r32(RAX, RAX);
                self.asm.jcc(CC_E, slow);
                self.asm.add_ri(R_SP, VAL_SIZE);
            }
            Op::SetLocal { depth, index, .. } if (depth as usize) < SCOPE_CACHE_DEPTH => {
                let slow = self.defer_step_op(op_pc, false, next_label);
                let off = index as i32 * VAL_SIZE;
                self.emit_load_scope_ptr(depth, index, R10, slow);
                self.asm.movzx_r_m8(RAX, R10, off);
                self.asm.cmp_r8_imm(RAX, VALUE_TAG_UNINITIALIZED);
                self.asm.jcc(CC_E, slow);
                self.asm.cmp_r8_imm(RAX, VALUE_TAG_BINDING);
                self.asm.jcc(CC_AE, slow);
                self.emit_overwrite_slot(R10, off, R_SP, -VAL_SIZE, true);
            }
            Op::SetLocal { depth, index, .. } => {
                let slow = self.defer_step_op(op_pc, false, next_label);
                self.asm.mov_rr(RDI, R_CTX);
                self.asm.mov_ri32(RSI, depth as u32);
                self.asm.mov_ri32(RDX, index as u32);
                self.asm.lea_mem(RCX, R_SP, -VAL_SIZE);
                self.asm.mov_ri32(R8, 0);
                self.asm
                    .call_abs(helper_set_local_deep as *const () as usize);
                self.asm.test_r32(RAX, RAX);
                self.asm.jcc(CC_E, slow);
            }
            Op::SetLocalPop { depth, index } if (depth as usize) < SCOPE_CACHE_DEPTH => {
                let slow = self.defer_step_op(op_pc, false, next_label);
                let off = index as i32 * VAL_SIZE;
                self.emit_load_scope_ptr(depth, index, R10, slow);
                self.asm.movzx_r_m8(RAX, R10, off);
                self.asm.cmp_r8_imm(RAX, VALUE_TAG_UNINITIALIZED);
                self.asm.jcc(CC_E, slow);
                self.asm.cmp_r8_imm(RAX, VALUE_TAG_BINDING);
                self.asm.jcc(CC_AE, slow);
                self.asm.sub_ri(R_SP, VAL_SIZE);
                self.emit_overwrite_slot(R10, off, R_SP, 0, false);
            }
            Op::SetLocalPop { depth, index } => {
                let slow = self.defer_step_op(op_pc, false, next_label);
                self.asm.mov_rr(RDI, R_CTX);
                self.asm.mov_ri32(RSI, depth as u32);
                self.asm.mov_ri32(RDX, index as u32);
                self.asm.lea_mem(RCX, R_SP, -VAL_SIZE);
                self.asm.mov_ri32(R8, 1);
                self.asm
                    .call_abs(helper_set_local_deep as *const () as usize);
                self.asm.test_r32(RAX, RAX);
                self.asm.jcc(CC_E, slow);
                // helper already moved the top stack value into the scope slot
                self.asm.sub_ri(R_SP, VAL_SIZE);
            }
            Op::InitLocal { depth, index } if (depth as usize) < SCOPE_CACHE_DEPTH => {
                let slow = self.defer_step_op(op_pc, false, next_label);
                let off = index as i32 * VAL_SIZE;
                self.emit_load_scope_ptr(depth, index, R10, slow);
                self.asm.movzx_r_m8(RAX, R10, off);
                self.asm.cmp_r8_imm(RAX, VALUE_TAG_BINDING);
                self.asm.jcc(CC_AE, slow);
                self.asm.sub_ri(R_SP, VAL_SIZE);
                self.emit_overwrite_slot(R10, off, R_SP, 0, false);
            }
            Op::InitThisSlot(slot) => {
                let slow = self.defer_step_op(op_pc, false, next_label);
                self.asm.mov_rr(RDI, R_RT);
                self.asm.mov_rr(RSI, R_CTX);
                self.asm.mov_ri32(RDX, slot as u32);
                self.asm
                    .call_abs(helper_init_this_slot as *const () as usize);
                self.asm.test_r32(RAX, RAX);
                self.asm.jcc(CC_E, slow);
            }
            Op::InitSelfSlot(slot) => {
                let slow = self.defer_step_op(op_pc, false, next_label);
                self.emit_load_scope_ptr(0, slot, R10, slow);
                self.asm.mov_rr(RDI, R_CTX);
                self.asm.lea_mem(RSI, R10, slot as i32 * VAL_SIZE);
                self.asm.mov_rr(RDX, R_REGS);
                self.asm
                    .call_abs(helper_running_function as *const () as usize);
            }
            Op::InitSelfReg(reg) => {
                self.asm.mov_rr(RDI, R_CTX);
                self.asm.lea_mem(RSI, R_REGS, reg as i32 * VAL_SIZE);
                self.asm.mov_rr(RDX, R_REGS);
                self.asm
                    .call_abs(helper_running_function as *const () as usize);
            }
            Op::UpdateLocal {
                depth,
                index,
                increment,
                prefix,
                ..
            } if (depth as usize) < SCOPE_CACHE_DEPTH => {
                let slow = self.defer_step_op(op_pc, false, next_label);
                let off = index as i32 * VAL_SIZE;
                self.emit_load_scope_ptr(depth, index, R10, slow);
                self.asm.cmp_m8_imm(R10, off, VALUE_TAG_NUMBER);
                self.asm.jcc(CC_NE, slow);
                self.asm.movsd_load(XMM0, R10, off + 8);
                let delta = if increment { 1.0f64 } else { -1.0f64 };
                self.asm.mov_ri64(RAX, delta.to_bits());
                self.asm.movq_xmm_r(XMM1, RAX);
                if prefix {
                    self.asm.addsd(XMM0, XMM1);
                    self.asm.movsd_store(R10, off + 8, XMM0);
                    self.asm.mov_m8_imm(R_SP, 0, VALUE_TAG_NUMBER);
                    self.asm.movsd_store(R_SP, 8, XMM0);
                } else {
                    self.asm.mov_m8_imm(R_SP, 0, VALUE_TAG_NUMBER);
                    self.asm.movsd_store(R_SP, 8, XMM0);
                    self.asm.addsd(XMM0, XMM1);
                    self.asm.movsd_store(R10, off + 8, XMM0);
                }
                self.asm.add_ri(R_SP, VAL_SIZE);
            }
            Op::UpdateLocalPop {
                depth,
                index,
                increment,
            } if (depth as usize) < SCOPE_CACHE_DEPTH => {
                let slow = self.defer_step_op(op_pc, false, next_label);
                let off = index as i32 * VAL_SIZE;
                self.emit_load_scope_ptr(depth, index, R10, slow);
                self.asm.cmp_m8_imm(R10, off, VALUE_TAG_NUMBER);
                self.asm.jcc(CC_NE, slow);
                self.asm.movsd_load(XMM0, R10, off + 8);
                let delta = if increment { 1.0f64 } else { -1.0f64 };
                self.asm.mov_ri64(RAX, delta.to_bits());
                self.asm.movq_xmm_r(XMM1, RAX);
                self.asm.addsd(XMM0, XMM1);
                self.asm.movsd_store(R10, off + 8, XMM0);
            }
            Op::GetGlobal(name) => {
                let global_ic_ptr = self.global_ics[self.global_ic_next].get();
                self.global_ic_next += 1;
                let miss = self.asm.label();
                self.stubs.push(Stub::GetGlobalSlow {
                    label: miss,
                    op_pc,
                    name,
                    global_ic_ptr,
                    cont: next_label,
                });
                self.asm.mov_ri64(R9, global_ic_ptr as u64);
                self.asm.mov_r_mem(RAX, R_CTX, OFF_CTX_GLOBAL_VER_PTR);
                self.asm.mov_r_mem(RAX, RAX, 0);
                self.asm.cmp_r_mem(RAX, R9, OFF_GLOBAL_IC_VER);
                self.asm.jcc(CC_NE, miss);
                self.asm.movdqu_load(XMM0, R9, OFF_GLOBAL_IC_VAL);
                self.asm.movdqu_store(R_SP, 0, XMM0);
                self.asm.add_ri(R_SP, VAL_SIZE);
            }
            Op::SetGlobal(name) => {
                // fold fallback into the helper to avoid duplicating a StepOp stub per global write
                self.asm.mov_mem_r(R_CTX, OFF_CTX_SP, R_SP);
                self.asm.mov_rr(RDI, R_CTX);
                self.asm.mov_ri64(RSI, code_ptr);
                self.asm.mov_ri32(RDX, name);
                self.asm.mov_ri32(RCX, op_pc as u32);
                self.asm
                    .call_abs(helper_set_global_or_step as *const () as usize);
                self.emit_check_helper_status();
            }
            Op::InitGlobal(name) => {
                self.asm.mov_mem_r(R_CTX, OFF_CTX_SP, R_SP);
                self.asm.mov_rr(RDI, R_CTX);
                self.asm.mov_ri64(RSI, code_ptr);
                self.asm.mov_ri32(RDX, name);
                self.asm.mov_ri32(RCX, op_pc as u32);
                self.asm
                    .call_abs(helper_init_global_or_step as *const () as usize);
                self.emit_check_helper_status();
            }
            Op::This => {
                let slow = self.defer_step_op(op_pc, false, next_label);
                self.asm.mov_r_mem(R10, R_CTX, OFF_CTX_THIS_PTR);
                self.asm.movzx_r_m8(RAX, R10, 0);
                self.asm.cmp_r8_imm(RAX, VALUE_TAG_UNINITIALIZED);
                self.asm.jcc(CC_E, slow);
                self.asm.movdqu_load(XMM0, R10, 0);
                self.asm.movdqu_store(R_SP, 0, XMM0);
                self.asm.add_ri(R_SP, VAL_SIZE);
                self.emit_clone_value(R_SP, -VAL_SIZE);
            }
            Op::TypeOf => {
                let slow = self.asm.label();
                let not_undef = self.asm.label();
                let not_num = self.asm.label();
                let not_bool = self.asm.label();
                let is_obj = self.asm.label();
                let is_str = self.asm.label();
                let is_sym = self.asm.label();
                let write_hdr = self.asm.label();
                self.stubs.push(Stub::TypeofSlow {
                    label: slow,
                    cont: next_label,
                });
                self.asm.movzx_r_m8(RAX, R_SP, -VAL_SIZE);
                self.asm.cmp_r8_imm(RAX, VALUE_TAG_UNDEFINED);
                self.asm.jcc(CC_NE, not_undef);
                self.asm.mov_r_mem(RCX, R_CTX, OFF_CTX_TYPEOF_HEADERS);
                self.asm.jmp(write_hdr);

                self.asm.bind(not_undef);
                self.asm.cmp_r8_imm(RAX, VALUE_TAG_STRING);
                self.asm.jcc(CC_E, is_str);
                self.asm.cmp_r8_imm(RAX, VALUE_TAG_NUMBER);
                self.asm.jcc(CC_NE, not_num);
                self.asm.mov_r_mem(RCX, R_CTX, OFF_CTX_TYPEOF_HEADERS + 24);
                self.asm.jmp(write_hdr);

                self.asm.bind(not_num);
                self.asm.cmp_r8_imm(RAX, VALUE_TAG_BOOL);
                self.asm.jcc(CC_NE, not_bool);
                self.asm.mov_r_mem(RCX, R_CTX, OFF_CTX_TYPEOF_HEADERS + 16);
                self.asm.jmp(write_hdr);

                self.asm.bind(not_bool);
                self.asm.cmp_r8_imm(RAX, VALUE_TAG_NULL);
                self.asm.jcc(CC_E, is_obj);
                self.asm.cmp_r8_imm(RAX, VALUE_TAG_ARRAY);
                self.asm.jcc(CC_E, is_obj);
                self.asm.cmp_r8_imm(RAX, VALUE_TAG_SYMBOL);
                self.asm.jcc(CC_E, is_sym);
                self.asm.jmp(slow);

                self.asm.bind(is_obj);
                self.asm.mov_r_mem(RCX, R_CTX, OFF_CTX_TYPEOF_HEADERS + 8);
                self.asm.jmp(write_hdr);

                self.asm.bind(is_str);
                self.emit_drop_string(R_SP, -VAL_SIZE);
                self.asm.mov_r_mem(RCX, R_CTX, OFF_CTX_TYPEOF_HEADERS + 32);
                self.asm.jmp(write_hdr);

                self.asm.bind(is_sym);
                self.emit_drop_string(R_SP, -VAL_SIZE);
                self.asm.mov_r_mem(RCX, R_CTX, OFF_CTX_TYPEOF_HEADERS + 40);

                self.asm.bind(write_hdr);
                self.asm.mov_m8_imm(R_SP, -VAL_SIZE, VALUE_TAG_STRING);
                self.asm.add_m32_imm(RCX, 0, 1);
                self.asm.mov_mem_r(R_SP, -8, RCX);
            }
            Op::TypeofGlobal(name) => {
                let global_ic_ptr = self.global_ics[self.global_ic_next].get();
                self.global_ic_next += 1;
                let miss = self.asm.label();
                let not_undef = self.asm.label();
                let not_num = self.asm.label();
                let not_bool = self.asm.label();
                let is_obj = self.asm.label();
                let write_hdr = self.asm.label();
                self.stubs.push(Stub::TypeofGlobalSlow {
                    label: miss,
                    op_pc,
                    name,
                    global_ic_ptr,
                    cont: next_label,
                });
                self.asm.mov_ri64(R9, global_ic_ptr as u64);
                self.asm.mov_r_mem(RAX, R_CTX, OFF_CTX_GLOBAL_VER_PTR);
                self.asm.mov_r_mem(RAX, RAX, 0);
                self.asm.cmp_r_mem(RAX, R9, OFF_GLOBAL_IC_VER);
                self.asm.jcc(CC_NE, miss);
                self.asm.movzx_r_m8(RAX, R9, OFF_GLOBAL_IC_VAL);
                self.asm.cmp_r8_imm(RAX, VALUE_TAG_UNDEFINED);
                self.asm.jcc(CC_NE, not_undef);
                self.asm.mov_r_mem(RCX, R_CTX, OFF_CTX_TYPEOF_HEADERS);
                self.asm.jmp(write_hdr);

                self.asm.bind(not_undef);
                self.asm.cmp_r8_imm(RAX, VALUE_TAG_NUMBER);
                self.asm.jcc(CC_NE, not_num);
                self.asm.mov_r_mem(RCX, R_CTX, OFF_CTX_TYPEOF_HEADERS + 24);
                self.asm.jmp(write_hdr);

                self.asm.bind(not_num);
                self.asm.cmp_r8_imm(RAX, VALUE_TAG_BOOL);
                self.asm.jcc(CC_NE, not_bool);
                self.asm.mov_r_mem(RCX, R_CTX, OFF_CTX_TYPEOF_HEADERS + 16);
                self.asm.jmp(write_hdr);

                self.asm.bind(not_bool);
                self.asm.cmp_r8_imm(RAX, VALUE_TAG_NULL);
                self.asm.jcc(CC_E, is_obj);
                self.asm.cmp_r8_imm(RAX, VALUE_TAG_ARRAY);
                self.asm.jcc(CC_NE, miss);

                self.asm.bind(is_obj);
                self.asm.mov_r_mem(RCX, R_CTX, OFF_CTX_TYPEOF_HEADERS + 8);

                self.asm.bind(write_hdr);
                self.asm.mov_m8_imm(R_SP, 0, VALUE_TAG_STRING);
                self.asm.add_m32_imm(RCX, 0, 1);
                self.asm.mov_mem_r(R_SP, 8, RCX);
                self.asm.add_ri(R_SP, VAL_SIZE);
            }
            Op::NewObject => {
                self.asm.mov_rr(RDI, R_RT);
                self.asm.mov_rr(RSI, R_HEAP);
                self.asm.mov_rr(RDX, R_SP);
                self.asm.call_abs(helper_new_object as *const () as usize);
                self.asm.add_ri(R_SP, VAL_SIZE);
            }
            Op::MakeObject(template) => {
                let (keys, cell) = &self.code.object_shapes[template as usize];
                let shape = cell
                    .get_or_init(|| {
                        let names: Vec<&str> = keys.iter().map(|name| &**name).collect();
                        super::object::Shape::from_keys(&names)
                    })
                    .clone();
                let shape_ptr = Rc::as_ptr(&shape) as u64;
                let count = shape.len() as i32;
                self.shapes.push(shape);
                let bytes = count * VAL_SIZE;
                self.asm.mov_rr(RDI, R_RT);
                self.asm.mov_rr(RSI, R_HEAP);
                self.asm.mov_ri64(RDX, shape_ptr);
                self.asm.lea_mem(RCX, R_SP, -bytes);
                let helper = if count <= 4 {
                    helper_make_object4 as *const () as usize
                } else {
                    helper_make_object_pre as *const () as usize
                };
                self.asm.call_abs(helper);
                if count != 1 {
                    self.asm.add_ri(R_SP, VAL_SIZE - bytes);
                }
            }
            Op::NewArray => {
                self.asm.mov_rr(RDI, R_HEAP);
                self.asm.mov_rr(RSI, R_SP);
                self.asm.call_abs(helper_new_array as *const () as usize);
                self.asm.add_ri(R_SP, VAL_SIZE);
            }
            Op::MakeArray(count) => {
                let bytes = count as i32 * VAL_SIZE;
                self.asm.mov_rr(RDI, R_HEAP);
                self.asm.lea_mem(RSI, R_SP, -bytes);
                self.asm.mov_ri32(RDX, count as u32);
                self.asm.lea_mem(RCX, R_SP, -bytes);
                self.asm.call_abs(helper_make_array as *const () as usize);
                if count != 1 {
                    self.asm.add_ri(R_SP, VAL_SIZE - bytes);
                }
            }
            Op::ArrayPush => {
                self.asm.sub_ri(R_SP, VAL_SIZE);
                self.asm.mov_rr(RDI, R_HEAP);
                self.asm.lea_mem(RSI, R_SP, -VAL_SIZE);
                self.asm.mov_rr(RDX, R_SP);
                self.asm.call_abs(helper_array_push as *const () as usize);
            }
            Op::ArraySpread(_) | Op::ArgumentSpread(_) => {
                let slow = self.defer_step_op(op_pc, false, next_label);
                self.asm.cmp_m8_imm(R_SP, -VAL_SIZE, VALUE_TAG_ARRAY);
                self.asm.jcc(CC_NE, slow);
                self.asm.mov_rr(RDI, R_RT);
                self.asm.mov_rr(RSI, R_HEAP);
                self.asm.lea_mem(RDX, R_SP, -2 * VAL_SIZE);
                self.asm.lea_mem(RCX, R_SP, -VAL_SIZE);
                self.asm
                    .call_abs(helper_array_spread_leaf as *const () as usize);
                self.asm.test_r32(RAX, RAX);
                self.asm.jcc(CC_E, slow);
                // src is Copy Value::Array on fast path
                self.asm.sub_ri(R_SP, VAL_SIZE);
            }
            Op::DefineField(name) => {
                self.asm.sub_ri(R_SP, VAL_SIZE);
                self.asm.mov_rr(RDI, R_HEAP);
                self.asm.mov_ri64(RSI, code_ptr);
                self.asm.mov_ri32(RDX, name);
                self.asm.lea_mem(RCX, R_SP, -VAL_SIZE);
                self.asm.mov_rr(R8, R_SP);
                self.asm.call_abs(helper_define_field as *const () as usize);
            }
            Op::DefineAccessor {
                getter,
                computed: false,
                name,
            } => {
                let slow = self.defer_step_op(op_pc, false, next_label);
                self.asm.mov_rr(RDI, R_HEAP);
                self.asm.mov_ri64(RSI, code_ptr);
                self.asm.mov_ri32(RDX, name);
                self.asm.mov_ri32(RCX, u32::from(getter));
                self.asm.lea_mem(R8, R_SP, -2 * VAL_SIZE);
                self.asm.lea_mem(R9, R_SP, -VAL_SIZE);
                self.asm
                    .call_abs(helper_define_accessor_leaf as *const () as usize);
                self.asm.test_r32(RAX, RAX);
                self.asm.jcc(CC_E, slow);
                // function is Copy Value::Object on fast path
                self.asm.sub_ri(R_SP, VAL_SIZE);
            }
            Op::DefineLiteralMethod {
                computed: false,
                name,
            } => {
                let slow = self.defer_step_op(op_pc, false, next_label);
                self.asm.mov_rr(RDI, R_HEAP);
                self.asm.mov_ri64(RSI, code_ptr);
                self.asm.mov_ri32(RDX, name);
                self.asm.lea_mem(RCX, R_SP, -2 * VAL_SIZE);
                self.asm.lea_mem(R8, R_SP, -VAL_SIZE);
                self.asm
                    .call_abs(helper_define_literal_method_leaf as *const () as usize);
                self.asm.test_r32(RAX, RAX);
                self.asm.jcc(CC_E, slow);
                // function is Copy Value::Object on fast path
                self.asm.sub_ri(R_SP, VAL_SIZE);
            }
            Op::Closure(index) => {
                self.asm.mov_rr(RDI, R_CTX);
                self.asm.mov_ri32(RSI, index);
                self.asm.mov_rr(RDX, R_SP);
                self.asm.call_abs(helper_closure as *const () as usize);
                self.asm.add_ri(R_SP, VAL_SIZE);
            }
            Op::SplitRegexPop {
                pattern,
                flags,
                cache,
            } => {
                let slow = self.defer_step_op(op_pc, false, next_label);
                self.asm.cmp_m8_imm(R_SP, -VAL_SIZE, VALUE_TAG_STRING);
                self.asm.jcc(CC_NE, slow);
                let pat_flags = u64::from(pattern) | (u64::from(flags) << 32);
                self.asm.mov_rr(RDI, R_RT);
                self.asm.mov_rr(RSI, R_HEAP);
                self.asm.mov_ri64(RDX, code_ptr);
                self.asm.lea_mem(RCX, R_SP, -VAL_SIZE);
                self.asm.mov_ri64(R8, pat_flags);
                self.asm.mov_ri32(R9, cache as u32);
                self.asm
                    .call_abs(helper_split_regex_pop_leaf as *const () as usize);
                self.asm.test_r32(RAX, RAX);
                self.asm.jcc(CC_E, slow);
            }
            Op::GetIndex => {
                let slow_leaf = self.asm.label();
                self.stubs.push(Stub::GetIndexLeaf {
                    label: slow_leaf,
                    op_pc,
                    reg_pair: None,
                    cont: next_label,
                });
                self.asm.cmp_m8_imm(R_SP, -2 * VAL_SIZE, VALUE_TAG_ARRAY);
                self.asm.jcc(CC_NE, slow_leaf);
                self.asm.cmp_m8_imm(R_SP, -VAL_SIZE, VALUE_TAG_NUMBER);
                self.asm.jcc(CC_NE, slow_leaf);
                self.asm.movsd_load(XMM0, R_SP, -VAL_SIZE + 8);
                self.asm.cvttsd2si_r32(RAX, XMM0);
                self.asm.test_r32(RAX, RAX);
                self.asm.jcc(CC_S, slow_leaf);
                self.asm.cvtsi2sd_r32(XMM1, RAX);
                self.asm.ucomisd(XMM0, XMM1);
                self.asm.jcc(CC_P, slow_leaf);
                self.asm.jcc(CC_NE, slow_leaf);
                self.asm.mov_rr(R9, RAX);
                self.asm.mov_r_mem(RCX, R_SP, -2 * VAL_SIZE + 8);
                self.emit_array_entry_lookup(false, slow_leaf);
                self.asm.cmp_r32_mem(R9, R8, OFF_ARR_LEN);
                self.asm.jcc(CC_AE, slow_leaf);
                self.asm.mov_r_mem(R10, R8, OFF_ARR_PTR);
                self.asm.shl_ri(R9, 4);
                self.asm.add_rr(R10, R9);
                self.asm.movzx_r_m8(RAX, R10, 0);
                self.asm.cmp_r8_imm(RAX, VALUE_TAG_UNINITIALIZED);
                self.asm.jcc(CC_E, slow_leaf);
                self.asm.movdqu_load(XMM0, R10, 0);
                self.asm.movdqu_store(R_SP, -2 * VAL_SIZE, XMM0);
                self.emit_clone_value(R_SP, -2 * VAL_SIZE);
                self.asm.sub_ri(R_SP, VAL_SIZE);
            }
            Op::GetRegIndex { array, index } => {
                let slow_leaf = self.asm.label();
                self.stubs.push(Stub::GetIndexLeaf {
                    label: slow_leaf,
                    op_pc,
                    reg_pair: Some((array, index)),
                    cont: next_label,
                });
                let aoff = array as i32 * VAL_SIZE;
                let ioff = index as i32 * VAL_SIZE;
                self.asm.cmp_m8_imm(R_REGS, aoff, VALUE_TAG_ARRAY);
                self.asm.jcc(CC_NE, slow_leaf);
                self.asm.cmp_m8_imm(R_REGS, ioff, VALUE_TAG_NUMBER);
                self.asm.jcc(CC_NE, slow_leaf);
                self.asm.movsd_load(XMM0, R_REGS, ioff + 8);
                self.asm.cvttsd2si_r32(RAX, XMM0);
                self.asm.test_r32(RAX, RAX);
                self.asm.jcc(CC_S, slow_leaf);
                self.asm.cvtsi2sd_r32(XMM1, RAX);
                self.asm.ucomisd(XMM0, XMM1);
                self.asm.jcc(CC_P, slow_leaf);
                self.asm.jcc(CC_NE, slow_leaf);
                self.asm.mov_rr(R9, RAX);
                self.asm.mov_r_mem(RCX, R_REGS, aoff + 8);
                self.emit_array_entry_lookup(false, slow_leaf);
                self.asm.cmp_r32_mem(R9, R8, OFF_ARR_LEN);
                self.asm.jcc(CC_AE, slow_leaf);
                self.asm.mov_r_mem(R10, R8, OFF_ARR_PTR);
                self.asm.shl_ri(R9, 4);
                self.asm.add_rr(R10, R9);
                self.asm.movzx_r_m8(RAX, R10, 0);
                self.asm.cmp_r8_imm(RAX, VALUE_TAG_UNINITIALIZED);
                self.asm.jcc(CC_E, slow_leaf);
                self.asm.movdqu_load(XMM0, R10, 0);
                self.asm.movdqu_store(R_SP, 0, XMM0);
                self.emit_clone_value(R_SP, 0);
                self.asm.add_ri(R_SP, VAL_SIZE);
            }
            Op::SetIndex | Op::SetIndexPop => {
                let pop_all = matches!(op, Op::SetIndexPop);
                let slow_leaf = self.asm.label();
                self.stubs.push(Stub::SetIndexLeaf {
                    label: slow_leaf,
                    op_pc,
                    pop_all,
                    cont: next_label,
                });
                self.asm.cmp_m8_imm(R_SP, -3 * VAL_SIZE, VALUE_TAG_ARRAY);
                self.asm.jcc(CC_NE, slow_leaf);
                self.asm.cmp_m8_imm(R_SP, -2 * VAL_SIZE, VALUE_TAG_NUMBER);
                self.asm.jcc(CC_NE, slow_leaf);
                self.asm.movsd_load(XMM0, R_SP, -2 * VAL_SIZE + 8);
                self.asm.cvttsd2si_r32(RAX, XMM0);
                self.asm.test_r32(RAX, RAX);
                self.asm.jcc(CC_S, slow_leaf);
                self.asm.cvtsi2sd_r32(XMM1, RAX);
                self.asm.ucomisd(XMM0, XMM1);
                self.asm.jcc(CC_P, slow_leaf);
                self.asm.jcc(CC_NE, slow_leaf);
                self.asm.mov_rr(R9, RAX);
                self.asm.mov_r_mem(RCX, R_SP, -3 * VAL_SIZE + 8);
                self.emit_array_entry_lookup(true, slow_leaf);
                self.asm.cmp_m64_imm(R8, OFF_ARR_EXTRA, 0);
                self.asm.jcc(CC_NE, slow_leaf);
                self.asm.cmp_r32_mem(R9, R8, OFF_ARR_LEN);
                self.asm.jcc(CC_AE, slow_leaf);
                self.asm.mov_r_mem(R10, R8, OFF_ARR_PTR);
                self.asm.shl_ri(R9, 4);
                self.asm.add_rr(R10, R9);
                self.asm.movzx_r_m8(RAX, R10, 0);
                self.asm.cmp_r8_imm(RAX, VALUE_TAG_UNINITIALIZED);
                self.asm.jcc(CC_E, slow_leaf);
                let non_copy = self.asm.label();
                let done = self.asm.label();
                self.asm.cmp_r8_imm(RAX, VALUE_TAG_ARRAY_ITER);
                self.asm.jcc(CC_A, non_copy);
                self.asm.movdqu_load(XMM1, R_SP, -VAL_SIZE);
                self.asm.movdqu_store(R10, 0, XMM1);
                if !pop_all {
                    self.asm.movdqu_store(R_SP, -3 * VAL_SIZE, XMM1);
                }
                self.emit_write_barrier(helper_dirty_array as *const () as usize);
                if pop_all {
                    self.asm.sub_ri(R_SP, 3 * VAL_SIZE);
                } else {
                    self.asm.movzx_r_m8(RAX, R_SP, -3 * VAL_SIZE);
                    self.emit_clone_value(R_SP, -3 * VAL_SIZE);
                    self.asm.sub_ri(R_SP, 2 * VAL_SIZE);
                }
                self.asm.jmp(done);
                self.asm.bind(non_copy);
                self.asm.movdqu_load(XMM0, R10, 0);
                self.asm.movdqu_store(RSP, SCRATCH_VAL, XMM0);
                self.asm.movdqu_load(XMM1, R_SP, -VAL_SIZE);
                self.asm.movdqu_store(R10, 0, XMM1);
                if !pop_all {
                    self.asm.movdqu_store(R_SP, -3 * VAL_SIZE, XMM1);
                }
                self.emit_write_barrier(helper_dirty_array as *const () as usize);
                if pop_all {
                    self.asm.sub_ri(R_SP, 3 * VAL_SIZE);
                } else {
                    self.asm.movzx_r_m8(RAX, R_SP, -3 * VAL_SIZE);
                    self.emit_clone_value(R_SP, -3 * VAL_SIZE);
                    self.asm.sub_ri(R_SP, 2 * VAL_SIZE);
                }
                self.asm.movzx_r_m8(RAX, RSP, SCRATCH_VAL);
                self.emit_drop_value(RSP, SCRATCH_VAL);
                self.asm.bind(done);
            }
            Op::PushHandler { catch, finally } => {
                // compute current stack_len = (R_SP - stack_ptr) / 16
                self.asm
                    .mov_r_mem(RAX, R_CTX, offset_of!(JitCtx, stack_ptr) as i32);
                self.asm.mov_rr(RSI, R_SP);
                self.asm.sub_rr(RSI, RAX);
                self.asm.shr_ri(RSI, 4);
                self.asm.mov_rr(RDI, R_CTX);
                self.asm.mov_ri32(RDX, catch);
                self.asm.mov_ri32(RCX, finally);
                self.asm.call_abs(helper_push_handler as *const () as usize);
            }
            Op::PopHandler => {
                self.asm.mov_rr(RDI, R_CTX);
                self.asm.call_abs(helper_pop_handler as *const () as usize);
            }
            Op::CompletionNormal => {
                self.asm.mov_rr(RDI, R_CTX);
                self.asm
                    .call_abs(helper_completion_normal as *const () as usize);
            }
            Op::ChainStart => {
                self.asm
                    .mov_r_mem(RAX, R_CTX, offset_of!(JitCtx, stack_ptr) as i32);
                self.asm.mov_rr(RSI, R_SP);
                self.asm.sub_rr(RSI, RAX);
                self.asm.shr_ri(RSI, 4);
                self.asm.mov_rr(RDI, R_CTX);
                self.asm.call_abs(helper_chain_start as *const () as usize);
            }
            Op::ChainEnd => {
                self.asm.mov_rr(RDI, R_CTX);
                self.asm.call_abs(helper_chain_end as *const () as usize);
            }
            Op::JumpIfNullishChain(target) => {
                let slow = self.asm.label();
                self.stubs.push(Stub::NullishChain {
                    label: slow,
                    target: target as usize,
                    op_pc,
                });
                self.asm.movzx_r_m8(RAX, R_SP, -VAL_SIZE);
                self.asm.cmp_r8_imm(RAX, VALUE_TAG_NULL);
                self.asm.jcc(CC_BE, slow);
            }
            Op::ArgumentsIterator => {
                self.asm.mov_rr(RDI, R_CTX);
                self.asm.lea_mem(RSI, R_SP, -VAL_SIZE);
                self.asm.call_abs(helper_args_iter as *const () as usize);
            }
            Op::GetIterator(_) => {
                let slow = self.defer_step_op(op_pc, false, next_label);
                self.asm.cmp_m8_imm(R_SP, -VAL_SIZE, VALUE_TAG_ARRAY);
                self.asm.jcc(CC_NE, slow);
                self.asm.mov_rr(RDI, R_CTX);
                self.asm.lea_mem(RSI, R_SP, -VAL_SIZE);
                self.asm
                    .call_abs(helper_get_iter_leaf as *const () as usize);
                self.asm.test_r32(RAX, RAX);
                self.asm.jcc(CC_E, slow);
            }
            Op::IterValue => {
                let slow = self.defer_step_op(op_pc, false, next_label);
                let mark_exhausted = self.asm.label();
                let push_undef = self.asm.label();
                let done = self.asm.label();
                self.asm.cmp_m8_imm(R_SP, -VAL_SIZE, VALUE_TAG_ARRAY_ITER);
                self.asm.jcc(CC_NE, slow);
                self.asm.mov_r32_mem(R11, R_SP, -VAL_SIZE + 8);
                self.asm.shl_ri(R11, 4);
                self.asm.mov_r_mem(RAX, R_CTX, OFF_CTX_ITERS_PTR);
                self.asm.add_rr(R11, RAX);
                self.asm.mov_r32_mem(R9, R11, 8);
                self.asm.cmp_r32_imm(R9, -1);
                self.asm.jcc(CC_E, push_undef);
                self.asm.mov_r_mem(RCX, R11, 0);
                self.emit_array_entry_lookup(false, slow);
                self.asm.cmp_r32_mem(R9, R8, OFF_ARR_LEN);
                self.asm.jcc(CC_AE, mark_exhausted);
                self.asm.mov_r_mem(R10, R8, OFF_ARR_PTR);
                self.asm.mov_rr(RAX, R9);
                self.asm.shl_ri(RAX, 4);
                self.asm.add_rr(R10, RAX);
                self.asm.add_ri(R9, 1);
                self.asm.mov_mem32_r(R11, 8, R9);
                self.asm.movzx_r_m8(RAX, R10, 0);
                self.asm.cmp_r8_imm(RAX, VALUE_TAG_UNINITIALIZED);
                self.asm.jcc(CC_E, push_undef);
                self.asm.movdqu_load(XMM0, R10, 0);
                self.asm.movdqu_store(R_SP, 0, XMM0);
                self.emit_clone_value(R_SP, 0);
                self.asm.add_ri(R_SP, VAL_SIZE);
                self.asm.jmp(done);
                self.asm.bind(mark_exhausted);
                self.asm.mov_m32_imm(R11, 8, -1);
                self.asm.bind(push_undef);
                self.asm.mov_m8_imm(R_SP, 0, VALUE_TAG_UNDEFINED);
                self.asm.add_ri(R_SP, VAL_SIZE);
                self.asm.bind(done);
            }
            Op::IterStep(target) => {
                let target = target as usize;
                let slow = self.defer_step_op(op_pc, false, next_label);
                let mark_done = self.asm.label();
                let done_iter = self.asm.label();
                let push_undef = self.asm.label();
                self.asm.cmp_m8_imm(R_SP, -VAL_SIZE, VALUE_TAG_ARRAY_ITER);
                self.asm.jcc(CC_NE, slow);
                self.asm.mov_r32_mem(R11, R_SP, -VAL_SIZE + 8);
                self.asm.shl_ri(R11, 4);
                self.asm.mov_r_mem(RAX, R_CTX, OFF_CTX_ITERS_PTR);
                self.asm.add_rr(R11, RAX);
                self.asm.mov_r32_mem(R9, R11, 8);
                self.asm.cmp_r32_imm(R9, -1);
                self.asm.jcc(CC_E, done_iter);
                self.asm.mov_r_mem(RCX, R11, 0);
                self.emit_array_entry_lookup(false, slow);
                self.asm.cmp_r32_mem(R9, R8, OFF_ARR_LEN);
                self.asm.jcc(CC_AE, mark_done);
                self.asm.mov_r_mem(R10, R8, OFF_ARR_PTR);
                self.asm.mov_rr(RAX, R9);
                self.asm.shl_ri(RAX, 4);
                self.asm.add_rr(R10, RAX);
                self.asm.add_ri(R9, 1);
                self.asm.mov_mem32_r(R11, 8, R9);
                self.asm.movzx_r_m8(RAX, R10, 0);
                self.asm.cmp_r8_imm(RAX, VALUE_TAG_UNINITIALIZED);
                self.asm.jcc(CC_E, push_undef);
                self.asm.movdqu_load(XMM0, R10, 0);
                self.asm.movdqu_store(R_SP, 0, XMM0);
                self.emit_clone_value(R_SP, 0);
                self.asm.add_ri(R_SP, VAL_SIZE);
                self.asm.jmp(next_label);
                self.asm.bind(push_undef);
                self.asm.mov_m8_imm(R_SP, 0, VALUE_TAG_UNDEFINED);
                self.asm.add_ri(R_SP, VAL_SIZE);
                self.asm.jmp(next_label);
                self.asm.bind(mark_done);
                self.asm.mov_m32_imm(R11, 8, -1);
                self.asm.bind(done_iter);
                if target <= op_pc {
                    self.emit_safepoint_inline(op_pc, true);
                }
                self.asm.jmp(self.pc_labels[target]);
            }
            Op::IterRest => {
                let slow = self.defer_step_op(op_pc, false, next_label);
                self.asm.cmp_m8_imm(R_SP, -VAL_SIZE, VALUE_TAG_ARRAY_ITER);
                self.asm.jcc(CC_NE, slow);
                self.asm.mov_rr(RDI, R_RT);
                self.asm.mov_rr(RSI, R_HEAP);
                self.asm.lea_mem(RDX, R_SP, -VAL_SIZE);
                self.asm.mov_rr(RCX, R_SP);
                self.asm
                    .call_abs(helper_iter_rest_leaf as *const () as usize);
                self.asm.test_r32(RAX, RAX);
                self.asm.jcc(CC_E, slow);
                self.asm.add_ri(R_SP, VAL_SIZE);
            }
            Op::IterClose => {
                let slow = self.defer_step_op(op_pc, false, next_label);
                self.asm.cmp_m8_imm(R_SP, -VAL_SIZE, VALUE_TAG_ARRAY_ITER);
                self.asm.jcc(CC_NE, slow);
                self.asm.mov_rr(RDI, R_CTX);
                self.asm.lea_mem(RSI, R_SP, -VAL_SIZE);
                self.asm
                    .call_abs(helper_iter_close_leaf as *const () as usize);
                self.asm.sub_ri(R_SP, VAL_SIZE);
            }
            Op::ForInPrepare => {
                let slow = self.defer_step_op(op_pc, false, next_label);
                self.asm.cmp_m8_imm(R_SP, -VAL_SIZE, VALUE_TAG_OBJECT);
                self.asm.jcc(CC_NE, slow);
                self.asm.mov_rr(RDI, R_RT);
                self.asm.mov_rr(RSI, R_HEAP);
                self.asm.lea_mem(RDX, R_SP, -VAL_SIZE);
                self.asm
                    .call_abs(helper_for_in_prepare_leaf as *const () as usize);
                self.asm.test_r32(RAX, RAX);
                self.asm.jcc(CC_E, slow);
            }
            Op::ForInNext(target) => {
                let target = target as usize;
                let slow = self.defer_step_op(op_pc, false, next_label);
                let done_iter = self.asm.label();
                self.asm.mov_rr(RDI, R_HEAP);
                self.asm.lea_mem(RSI, R_SP, -VAL_SIZE);
                self.asm.mov_rr(RDX, R_SP);
                self.asm
                    .call_abs(helper_for_in_next_leaf as *const () as usize);
                self.asm.test_r32(RAX, RAX);
                self.asm.jcc(CC_E, slow);
                self.asm.cmp_r32_imm(RAX, 2);
                self.asm.jcc(CC_E, done_iter);
                self.asm.add_ri(R_SP, VAL_SIZE);
                self.asm.jmp(next_label);
                self.asm.bind(done_iter);
                if target <= op_pc {
                    self.emit_safepoint_inline(op_pc, true);
                }
                self.asm.jmp(self.pc_labels[target]);
            }
            Op::PushScope(block) => {
                self.asm.mov_rr(RDI, R_CTX);
                self.asm.mov_ri32(RSI, block as u32);
                self.asm.mov_ri32(RDX, 0);
                self.asm.call_abs(helper_push_scope as *const () as usize);
            }
            Op::PushVarScope(block) => {
                self.asm.mov_rr(RDI, R_CTX);
                self.asm.mov_ri32(RSI, block as u32);
                self.asm.mov_ri32(RDX, 1);
                self.asm.call_abs(helper_push_scope as *const () as usize);
            }
            Op::PopScope => {
                self.asm.mov_rr(RDI, R_CTX);
                self.asm.call_abs(helper_pop_scope as *const () as usize);
            }
            Op::CloneScope => {
                self.asm.mov_rr(RDI, R_CTX);
                self.asm.call_abs(helper_clone_scope as *const () as usize);
            }
            Op::Uninitialize { index, count } => {
                if count > 0 {
                    let slow = self.asm.label();
                    self.stubs.push(Stub::UninitSlow {
                        label: slow,
                        op_pc,
                        index,
                        count,
                        cont: next_label,
                    });
                    let end = (index as u32) + (count as u32);
                    self.asm.mov_r_mem(R10, R_CTX, OFF_CTX_SCOPE_PTRS);
                    self.asm.test_rr(R10, R10);
                    self.asm.jcc(CC_E, slow);
                    self.asm.mov_ri32(RAX, end);
                    self.asm.cmp_r_mem(RAX, R_CTX, OFF_CTX_SCOPE_LENS);
                    self.asm.jcc(CC_A, slow);
                    if count <= 4 {
                        for i in 0..count {
                            let off = (index as i32 + i as i32) * VAL_SIZE;
                            self.asm.cmp_m8_imm(R10, off, VALUE_TAG_ARRAY_ITER);
                            self.asm.jcc(CC_A, slow);
                            self.asm.mov_m8_imm(R10, off, VALUE_TAG_UNINITIALIZED);
                        }
                    } else {
                        let loop_lbl = self.asm.label();
                        self.asm.lea_mem(R10, R10, index as i32 * VAL_SIZE);
                        self.asm.lea_mem(RCX, R10, count as i32 * VAL_SIZE);
                        self.asm.bind(loop_lbl);
                        self.asm.cmp_m8_imm(R10, 0, VALUE_TAG_ARRAY_ITER);
                        self.asm.jcc(CC_A, slow);
                        self.asm.mov_m8_imm(R10, 0, VALUE_TAG_UNINITIALIZED);
                        self.asm.add_ri(R10, VAL_SIZE);
                        self.asm.cmp_r_r(R10, RCX);
                        self.asm.jcc(CC_B, loop_lbl);
                    }
                }
            }
            Op::EndFinally => {
                let slow = self.defer_step_op(op_pc, true, next_label);
                self.asm.mov_rr(RDI, R_CTX);
                self.asm
                    .call_abs(helper_end_finally_normal as *const () as usize);
                self.asm.test_r32(RAX, RAX);
                self.asm.jcc(CC_E, slow);
            }
            Op::Exit {
                target,
                handlers,
                scopes,
            } => {
                let target = target as usize;
                if !self.has_handlers && !self.has_push_scope && handlers == 0 && scopes == 0 {
                    if target <= op_pc {
                        self.emit_safepoint_inline(op_pc, true);
                    }
                    self.asm.jmp(self.pc_labels[target]);
                } else {
                    let slow = self.defer_step_op(op_pc, true, next_label);
                    self.asm.mov_rr(RDI, R_CTX);
                    self.asm.mov_ri32(RSI, handlers as u32);
                    self.asm.mov_ri32(RDX, scopes as u32);
                    self.asm
                        .call_abs(helper_exit_no_finally as *const () as usize);
                    self.asm.test_r32(RAX, RAX);
                    self.asm.jcc(CC_E, slow);
                    if target <= op_pc {
                        self.emit_safepoint_inline(op_pc, true);
                    }
                    self.asm.jmp(self.pc_labels[target]);
                }
            }
            Op::TemplateConcat(count) => {
                if count == 1 {
                    self.asm.cmp_m8_imm(R_SP, -VAL_SIZE, VALUE_TAG_STRING);
                    self.asm.jcc(CC_E, next_label);
                }
                let slow = self.defer_step_op(op_pc, false, next_label);
                let bytes = count as i32 * VAL_SIZE;
                self.asm.lea_mem(RDI, R_SP, -bytes);
                self.asm.mov_ri32(RSI, count as u32);
                self.asm.lea_mem(RDX, R_SP, -bytes);
                self.asm
                    .call_abs(helper_template_concat as *const () as usize);
                self.asm.test_r32(RAX, RAX);
                self.asm.jcc(CC_E, slow);
                if count != 1 {
                    self.asm.add_ri(R_SP, VAL_SIZE - bytes);
                }
            }
            Op::RequireCoercible => {
                let err_stub = self.asm.label();
                self.stubs.push(Stub::RequireCoercibleErr {
                    label: err_stub,
                    next_pc,
                });
                self.asm.movzx_r_m8(RAX, R_SP, -VAL_SIZE);
                self.asm.cmp_r8_imm(RAX, VALUE_TAG_NULL);
                self.asm.jcc(CC_BE, err_stub);
            }
            Op::ToPropertyKey => {
                let slow = self.defer_step_op(op_pc, false, next_label);
                self.asm.cmp_m8_imm(R_SP, -VAL_SIZE, VALUE_TAG_STRING);
                self.asm.jcc(CC_NE, slow);
            }
            Op::ToIndexKey => {
                let done = self.asm.label();
                let slow = self.defer_step_op(op_pc, false, next_label);
                self.asm.movzx_r_m8(RAX, R_SP, -2 * VAL_SIZE);
                self.asm.cmp_r8_imm(RAX, VALUE_TAG_NULL);
                self.asm.jcc(CC_BE, slow);
                self.asm.movzx_r_m8(RAX, R_SP, -VAL_SIZE);
                self.asm.cmp_r8_imm(RAX, VALUE_TAG_STRING);
                self.asm.jcc(CC_E, done);
                self.asm.cmp_r8_imm(RAX, VALUE_TAG_NUMBER);
                self.asm.jcc(CC_NE, slow);
                self.asm.movsd_load(XMM0, R_SP, -VAL_SIZE + 8);
                self.asm.cvttsd2si_r32(RAX, XMM0);
                self.asm.test_r32(RAX, RAX);
                self.asm.jcc(CC_S, slow);
                self.asm.cvtsi2sd_r32(XMM1, RAX);
                self.asm.ucomisd(XMM0, XMM1);
                self.asm.jcc(CC_P, slow);
                self.asm.jcc(CC_NE, slow);
                self.asm.bind(done);
            }
            Op::Not => {
                let is_true = self.asm.label();
                let is_false = self.asm.label();
                let done = self.asm.label();
                self.emit_truthy_branch(R_SP, -VAL_SIZE, is_true, is_false);
                self.asm.bind(is_true);
                self.asm.movzx_r_m8(RAX, R_SP, -VAL_SIZE);
                self.emit_drop_value(R_SP, -VAL_SIZE);
                self.asm.mov_m8_imm(R_SP, -VAL_SIZE, VALUE_TAG_BOOL);
                self.asm.mov_m8_imm(R_SP, -VAL_SIZE + 8, 0);
                self.asm.jmp(done);
                self.asm.bind(is_false);
                self.asm.movzx_r_m8(RAX, R_SP, -VAL_SIZE);
                self.emit_drop_value(R_SP, -VAL_SIZE);
                self.asm.mov_m8_imm(R_SP, -VAL_SIZE, VALUE_TAG_BOOL);
                self.asm.mov_m8_imm(R_SP, -VAL_SIZE + 8, 1);
                self.asm.bind(done);
            }
            Op::Negate => {
                let slow = self.defer_step_op(op_pc, false, next_label);
                self.asm.cmp_m8_imm(R_SP, -VAL_SIZE, VALUE_TAG_NUMBER);
                self.asm.jcc(CC_NE, slow);
                self.asm.xor_m8_imm(R_SP, -VAL_SIZE + 15, 0x80);
            }
            Op::BitNot => {
                let slow = self.defer_step_op(op_pc, false, next_label);
                self.asm.cmp_m8_imm(R_SP, -VAL_SIZE, VALUE_TAG_NUMBER);
                self.asm.jcc(CC_NE, slow);
                self.asm.mov_ri64(R11, 1 << 63);
                self.asm.movsd_load(XMM0, R_SP, -VAL_SIZE + 8);
                self.asm.cvttsd2si_r64(RAX, XMM0);
                self.asm.cmp_r_r(RAX, R11);
                self.asm.jcc(CC_E, slow);
                self.asm.mov_ri32(RCX, u32::MAX);
                self.asm.xor_r32_rr(RAX, RCX);
                self.asm.cvtsi2sd_r32(XMM0, RAX);
                self.asm.movsd_store(R_SP, -VAL_SIZE + 8, XMM0);
            }
            Op::Plus => {
                let slow = self.defer_step_op(op_pc, false, next_label);
                self.asm.cmp_m8_imm(R_SP, -VAL_SIZE, VALUE_TAG_NUMBER);
                self.asm.jcc(CC_NE, slow);
            }
            Op::Increment | Op::Decrement => {
                let slow = self.defer_step_op(op_pc, false, next_label);
                self.asm.cmp_m8_imm(R_SP, -VAL_SIZE, VALUE_TAG_NUMBER);
                self.asm.jcc(CC_NE, slow);
                self.asm.movsd_load(XMM0, R_SP, -VAL_SIZE + 8);
                let delta = if matches!(op, Op::Increment) {
                    1.0f64
                } else {
                    -1.0f64
                };
                self.asm.mov_ri64(RAX, delta.to_bits());
                self.asm.movq_xmm_r(XMM1, RAX);
                self.asm.addsd(XMM0, XMM1);
                self.asm.movsd_store(R_SP, -VAL_SIZE + 8, XMM0);
            }
            Op::Binary(operator) => {
                let slow = self.defer_step_op(op_pc, false, next_label);
                if matches!(
                    operator,
                    BinaryOperator::StrictEqual
                        | BinaryOperator::StrictNotEqual
                        | BinaryOperator::Equal
                        | BinaryOperator::NotEqual
                ) {
                    self.emit_equality_check(operator, R_SP, -2 * VAL_SIZE, R_SP, -VAL_SIZE, slow);
                    let drop_slow = self.asm.label();
                    let drop_done = self.asm.label();
                    // (tag_l | tag_r) <= 7 iff both operands are Copy (VALUE_TAG_ARRAY_ITER == 7)
                    self.asm.movzx_r_m8(RCX, R_SP, -VAL_SIZE);
                    self.asm.movzx_r_m8(RDX, R_SP, -2 * VAL_SIZE);
                    self.asm.or_r32_rr(RCX, RDX);
                    self.asm.cmp_r8_imm(RCX, VALUE_TAG_ARRAY_ITER);
                    self.asm.jcc(CC_A, drop_slow);
                    self.asm.sub_ri(R_SP, VAL_SIZE);
                    self.asm.mov_m8_imm(R_SP, -VAL_SIZE, VALUE_TAG_BOOL);
                    self.asm.mov_m8_r(R_SP, -VAL_SIZE + 8, RAX);
                    self.asm.jmp(drop_done);
                    self.asm.bind(drop_slow);
                    self.asm.mov_m8_r(RSP, SCRATCH_TMP, RAX);
                    self.asm.movzx_r_m8(RAX, R_SP, -VAL_SIZE);
                    self.emit_drop_value(R_SP, -VAL_SIZE);
                    self.asm.movzx_r_m8(RAX, R_SP, -2 * VAL_SIZE);
                    self.emit_drop_value(R_SP, -2 * VAL_SIZE);
                    self.asm.sub_ri(R_SP, VAL_SIZE);
                    self.asm.mov_m8_imm(R_SP, -VAL_SIZE, VALUE_TAG_BOOL);
                    self.asm.movzx_r_m8(RAX, RSP, SCRATCH_TMP);
                    self.asm.mov_m8_r(R_SP, -VAL_SIZE + 8, RAX);
                    self.asm.bind(drop_done);
                } else if matches!(operator, BinaryOperator::Add) {
                    let check_str = self.asm.label();
                    self.emit_numeric_binary(
                        operator,
                        R_SP,
                        -2 * VAL_SIZE,
                        R_SP,
                        -VAL_SIZE,
                        R_SP,
                        -2 * VAL_SIZE,
                        check_str,
                    );
                    self.asm.sub_ri(R_SP, VAL_SIZE);
                    self.asm.jmp(next_label);
                    self.asm.bind(check_str);
                    self.asm.lea_mem(RDI, R_SP, -2 * VAL_SIZE);
                    self.asm.lea_mem(RSI, R_SP, -VAL_SIZE);
                    self.asm.lea_mem(RDX, R_SP, -2 * VAL_SIZE);
                    self.asm.mov_ri32(RCX, 1);
                    if let Some(Op::SetReg { reg, .. } | Op::SetRegPop { reg }) =
                        self.code.ops.get(next_pc).copied()
                    {
                        self.asm.lea_mem(R8, R_REGS, reg as i32 * VAL_SIZE);
                    } else {
                        self.asm.xor_r32_rr(R8, R8);
                    }
                    self.asm
                        .call_abs(helper_add_str_or_num as *const () as usize);
                    self.asm.test_r32(RAX, RAX);
                    self.asm.jcc(CC_E, slow);
                    self.asm.sub_ri(R_SP, VAL_SIZE);
                } else if matches!(operator, BinaryOperator::In) {
                    self.asm.mov_rr(RDI, R_RT);
                    self.asm.mov_rr(RSI, R_HEAP);
                    self.asm.lea_mem(RDX, R_SP, -2 * VAL_SIZE);
                    self.asm.lea_mem(RCX, R_SP, -VAL_SIZE);
                    self.asm.call_abs(helper_in_leaf as *const () as usize);
                    self.asm.test_r32(RAX, RAX);
                    self.asm.jcc(CC_E, slow);
                    self.asm.sub_ri(RAX, 1);
                    self.asm.mov_m8_r(RSP, SCRATCH_TMP, RAX);
                    self.asm.movzx_r_m8(RAX, R_SP, -VAL_SIZE);
                    self.emit_drop_value(R_SP, -VAL_SIZE);
                    self.asm.movzx_r_m8(RAX, R_SP, -2 * VAL_SIZE);
                    self.emit_drop_value(R_SP, -2 * VAL_SIZE);
                    self.asm.sub_ri(R_SP, VAL_SIZE);
                    self.asm.mov_m8_imm(R_SP, -VAL_SIZE, VALUE_TAG_BOOL);
                    self.asm.movzx_r_m8(RAX, RSP, SCRATCH_TMP);
                    self.asm.mov_m8_r(R_SP, -VAL_SIZE + 8, RAX);
                } else if matches!(operator, BinaryOperator::InstanceOf) {
                    self.asm.mov_rr(RDI, R_HEAP);
                    self.asm.lea_mem(RSI, R_SP, -2 * VAL_SIZE);
                    self.asm.lea_mem(RDX, R_SP, -VAL_SIZE);
                    self.asm
                        .call_abs(helper_instanceof_leaf as *const () as usize);
                    self.asm.test_r32(RAX, RAX);
                    self.asm.jcc(CC_E, slow);
                    self.asm.sub_ri(RAX, 1);
                    self.asm.mov_m8_r(RSP, SCRATCH_TMP, RAX);
                    self.asm.movzx_r_m8(RAX, R_SP, -VAL_SIZE);
                    self.emit_drop_value(R_SP, -VAL_SIZE);
                    self.asm.movzx_r_m8(RAX, R_SP, -2 * VAL_SIZE);
                    self.emit_drop_value(R_SP, -2 * VAL_SIZE);
                    self.asm.sub_ri(R_SP, VAL_SIZE);
                    self.asm.mov_m8_imm(R_SP, -VAL_SIZE, VALUE_TAG_BOOL);
                    self.asm.movzx_r_m8(RAX, RSP, SCRATCH_TMP);
                    self.asm.mov_m8_r(R_SP, -VAL_SIZE + 8, RAX);
                } else if self.emit_numeric_binary(
                    operator,
                    R_SP,
                    -2 * VAL_SIZE,
                    R_SP,
                    -VAL_SIZE,
                    R_SP,
                    -2 * VAL_SIZE,
                    slow,
                ) {
                    self.asm.sub_ri(R_SP, VAL_SIZE);
                } else {
                    self.emit_step_op_call(op_pc, false);
                }
            }
            Op::BinaryRegs {
                left,
                right,
                op: operator,
            } => {
                let slow = self.defer_step_op(op_pc, false, next_label);
                let loff = left as i32 * VAL_SIZE;
                let roff = right as i32 * VAL_SIZE;
                self.asm.cmp_m8_imm(R_REGS, loff, VALUE_TAG_UNINITIALIZED);
                self.asm.jcc(CC_E, slow);
                self.asm.cmp_m8_imm(R_REGS, roff, VALUE_TAG_UNINITIALIZED);
                self.asm.jcc(CC_E, slow);
                if matches!(
                    operator,
                    BinaryOperator::StrictEqual
                        | BinaryOperator::StrictNotEqual
                        | BinaryOperator::Equal
                        | BinaryOperator::NotEqual
                ) {
                    self.emit_equality_check(operator, R_REGS, loff, R_REGS, roff, slow);
                    self.asm.mov_m8_imm(R_SP, 0, VALUE_TAG_BOOL);
                    self.asm.mov_m8_r(R_SP, 8, RAX);
                    self.asm.add_ri(R_SP, VAL_SIZE);
                } else if matches!(operator, BinaryOperator::Add) {
                    let check_str = self.asm.label();
                    self.emit_numeric_binary(
                        operator, R_REGS, loff, R_REGS, roff, R_SP, 0, check_str,
                    );
                    self.asm.add_ri(R_SP, VAL_SIZE);
                    self.asm.jmp(next_label);
                    self.asm.bind(check_str);
                    self.asm.lea_mem(RDI, R_REGS, loff);
                    self.asm.lea_mem(RSI, R_REGS, roff);
                    self.asm.mov_rr(RDX, R_SP);
                    self.asm.mov_ri32(RCX, 0);
                    self.asm.xor_r32_rr(R8, R8);
                    self.asm
                        .call_abs(helper_add_str_or_num as *const () as usize);
                    self.asm.test_r32(RAX, RAX);
                    self.asm.jcc(CC_E, slow);
                    self.asm.add_ri(R_SP, VAL_SIZE);
                } else if matches!(operator, BinaryOperator::In) {
                    self.asm.mov_rr(RDI, R_RT);
                    self.asm.mov_rr(RSI, R_HEAP);
                    self.asm.lea_mem(RDX, R_REGS, loff);
                    self.asm.lea_mem(RCX, R_REGS, roff);
                    self.asm.call_abs(helper_in_leaf as *const () as usize);
                    self.asm.test_r32(RAX, RAX);
                    self.asm.jcc(CC_E, slow);
                    self.asm.sub_ri(RAX, 1);
                    self.asm.mov_m8_imm(R_SP, 0, VALUE_TAG_BOOL);
                    self.asm.mov_m8_r(R_SP, 8, RAX);
                    self.asm.add_ri(R_SP, VAL_SIZE);
                } else if matches!(operator, BinaryOperator::InstanceOf) {
                    self.asm.mov_rr(RDI, R_HEAP);
                    self.asm.lea_mem(RSI, R_REGS, loff);
                    self.asm.lea_mem(RDX, R_REGS, roff);
                    self.asm
                        .call_abs(helper_instanceof_leaf as *const () as usize);
                    self.asm.test_r32(RAX, RAX);
                    self.asm.jcc(CC_E, slow);
                    self.asm.sub_ri(RAX, 1);
                    self.asm.mov_m8_imm(R_SP, 0, VALUE_TAG_BOOL);
                    self.asm.mov_m8_r(R_SP, 8, RAX);
                    self.asm.add_ri(R_SP, VAL_SIZE);
                } else if self
                    .emit_numeric_binary(operator, R_REGS, loff, R_REGS, roff, R_SP, 0, slow)
                {
                    self.asm.add_ri(R_SP, VAL_SIZE);
                } else {
                    self.emit_step_op_call(op_pc, false);
                }
            }
            Op::Jump(target) => {
                let target = target as usize;
                if target <= op_pc {
                    let osr_target = self.code.jit_code.get().is_none().then_some(target as u32);
                    self.emit_safepoint_inner(op_pc, true, osr_target);
                }
                self.asm.jmp(self.pc_labels[target]);
            }
            Op::JumpIfFalse(target) | Op::JumpIfTrue(target) => {
                let jump_on_true = matches!(op, Op::JumpIfTrue(_));
                let target = target as usize;
                let take = if target <= op_pc {
                    self.asm.label()
                } else {
                    self.pc_labels[target]
                };
                if jump_on_true {
                    self.emit_truthy_branch_pop(take, next_label);
                } else {
                    self.emit_truthy_branch_pop(next_label, take);
                }
                if target <= op_pc {
                    self.asm.bind(take);
                    self.emit_safepoint_inline(op_pc, true);
                    self.asm.jmp(self.pc_labels[target]);
                }
            }
            Op::JumpIfFalseKeep(target) | Op::JumpIfTrueKeep(target) => {
                let jump_on_true = matches!(op, Op::JumpIfTrueKeep(_));
                let target = target as usize;
                let take = self.asm.label();
                if jump_on_true {
                    self.emit_truthy_branch(R_SP, -VAL_SIZE, take, next_label);
                } else {
                    self.emit_truthy_branch(R_SP, -VAL_SIZE, next_label, take);
                }
                self.asm.bind(take);
                if target <= op_pc {
                    self.emit_safepoint_inline(op_pc, true);
                }
                self.asm.jmp(self.pc_labels[target]);
            }
            Op::JumpIfNotNullishKeep(target) => {
                let target = target as usize;
                self.asm.movzx_r_m8(RAX, R_SP, -VAL_SIZE);
                self.asm.cmp_r8_imm(RAX, VALUE_TAG_NULL);
                self.asm.jcc(CC_BE, next_label);
                if target <= op_pc {
                    self.emit_safepoint_inline(op_pc, true);
                }
                self.asm.jmp(self.pc_labels[target]);
            }
            Op::JumpIfNotUndefined(target) => {
                let target = target as usize;
                self.asm.cmp_m8_imm(R_SP, -VAL_SIZE, VALUE_TAG_UNDEFINED);
                self.asm.jcc(CC_E, next_label);
                if target <= op_pc {
                    self.emit_safepoint_inline(op_pc, true);
                }
                self.asm.jmp(self.pc_labels[target]);
            }
            Op::JumpIfRegFalse { reg, target } | Op::JumpIfRegTrue { reg, target } => {
                let jump_on_true = matches!(op, Op::JumpIfRegTrue { .. });
                let target = target as usize;
                let off = reg as i32 * VAL_SIZE;
                let tdz = self.asm.label();
                self.stubs.push(Stub::TdzReg {
                    label: tdz,
                    name_or_reg: reg as u32,
                    from_layout: 1,
                    next_pc,
                });
                self.asm.cmp_m8_imm(R_REGS, off, VALUE_TAG_UNINITIALIZED);
                self.asm.jcc(CC_E, tdz);
                let take = self.asm.label();
                if jump_on_true {
                    self.emit_truthy_branch(R_REGS, off, take, next_label);
                } else {
                    self.emit_truthy_branch(R_REGS, off, next_label, take);
                }
                self.asm.bind(take);
                if target <= op_pc {
                    self.emit_safepoint_inline(op_pc, true);
                }
                self.asm.jmp(self.pc_labels[target]);
            }
            Op::JumpIfNotCompare {
                op: operator,
                target,
            } => {
                let target = target as usize;
                let slow = self.defer_step_op(op_pc, false, next_label);
                match operator {
                    BinaryOperator::Less
                    | BinaryOperator::LessEqual
                    | BinaryOperator::Greater
                    | BinaryOperator::GreaterEqual => {
                        self.asm.cmp_m8_imm(R_SP, -2 * VAL_SIZE, VALUE_TAG_NUMBER);
                        self.asm.jcc(CC_NE, slow);
                        self.asm.cmp_m8_imm(R_SP, -VAL_SIZE, VALUE_TAG_NUMBER);
                        self.asm.jcc(CC_NE, slow);
                        self.asm.movsd_load(XMM0, R_SP, -2 * VAL_SIZE + 8);
                        self.asm.movsd_load(XMM1, R_SP, -VAL_SIZE + 8);
                        self.asm.sub_ri(R_SP, 2 * VAL_SIZE);
                        let cc_true = match operator {
                            BinaryOperator::Greater => {
                                self.asm.ucomisd(XMM0, XMM1);
                                CC_A
                            }
                            BinaryOperator::GreaterEqual => {
                                self.asm.ucomisd(XMM0, XMM1);
                                CC_AE
                            }
                            BinaryOperator::Less => {
                                self.asm.ucomisd(XMM1, XMM0);
                                CC_A
                            }
                            BinaryOperator::LessEqual => {
                                self.asm.ucomisd(XMM1, XMM0);
                                CC_AE
                            }
                            _ => unreachable!(),
                        };
                        self.asm.jcc(cc_true, next_label);
                        if target <= op_pc {
                            self.emit_safepoint_inline(op_pc, true);
                        }
                        self.asm.jmp(self.pc_labels[target]);
                    }
                    BinaryOperator::StrictEqual
                    | BinaryOperator::StrictNotEqual
                    | BinaryOperator::Equal
                    | BinaryOperator::NotEqual => {
                        self.emit_equality_check(
                            operator,
                            R_SP,
                            -2 * VAL_SIZE,
                            R_SP,
                            -VAL_SIZE,
                            slow,
                        );
                        let drop_slow = self.asm.label();
                        let check_res = self.asm.label();
                        self.asm.movzx_r_m8(RCX, R_SP, -VAL_SIZE);
                        self.asm.movzx_r_m8(RDX, R_SP, -2 * VAL_SIZE);
                        self.asm.or_r32_rr(RCX, RDX);
                        self.asm.cmp_r8_imm(RCX, VALUE_TAG_ARRAY_ITER);
                        self.asm.jcc(CC_A, drop_slow);
                        self.asm.sub_ri(R_SP, 2 * VAL_SIZE);
                        self.asm.jmp(check_res);
                        self.asm.bind(drop_slow);
                        self.asm.mov_m8_r(RSP, SCRATCH_TMP, RAX);
                        self.asm.movzx_r_m8(RAX, R_SP, -VAL_SIZE);
                        self.emit_drop_value(R_SP, -VAL_SIZE);
                        self.asm.movzx_r_m8(RAX, R_SP, -2 * VAL_SIZE);
                        self.emit_drop_value(R_SP, -2 * VAL_SIZE);
                        self.asm.sub_ri(R_SP, 2 * VAL_SIZE);
                        self.asm.movzx_r_m8(RAX, RSP, SCRATCH_TMP);
                        self.asm.bind(check_res);
                        self.asm.test_r32(RAX, RAX);
                        self.asm.jcc(CC_NE, next_label);
                        if target <= op_pc {
                            self.emit_safepoint_inline(op_pc, true);
                        }
                        self.asm.jmp(self.pc_labels[target]);
                    }
                    _ => {
                        self.emit_step_op_call(op_pc, false);
                    }
                }
            }
            Op::JumpIfNotCompareRegs {
                left,
                right,
                op: operator,
                target,
            } => {
                let target = target as usize;
                let loff = left as i32 * VAL_SIZE;
                let roff = right as i32 * VAL_SIZE;
                let slow = self.defer_step_op(op_pc, false, next_label);
                self.asm.cmp_m8_imm(R_REGS, loff, VALUE_TAG_UNINITIALIZED);
                self.asm.jcc(CC_E, slow);
                self.asm.cmp_m8_imm(R_REGS, roff, VALUE_TAG_UNINITIALIZED);
                self.asm.jcc(CC_E, slow);
                match operator {
                    BinaryOperator::Less
                    | BinaryOperator::LessEqual
                    | BinaryOperator::Greater
                    | BinaryOperator::GreaterEqual => {
                        self.asm.cmp_m8_imm(R_REGS, loff, VALUE_TAG_NUMBER);
                        self.asm.jcc(CC_NE, slow);
                        self.asm.cmp_m8_imm(R_REGS, roff, VALUE_TAG_NUMBER);
                        self.asm.jcc(CC_NE, slow);
                        self.asm.movsd_load(XMM0, R_REGS, loff + 8);
                        self.asm.movsd_load(XMM1, R_REGS, roff + 8);
                        let cc_true = match operator {
                            BinaryOperator::Greater => {
                                self.asm.ucomisd(XMM0, XMM1);
                                CC_A
                            }
                            BinaryOperator::GreaterEqual => {
                                self.asm.ucomisd(XMM0, XMM1);
                                CC_AE
                            }
                            BinaryOperator::Less => {
                                self.asm.ucomisd(XMM1, XMM0);
                                CC_A
                            }
                            BinaryOperator::LessEqual => {
                                self.asm.ucomisd(XMM1, XMM0);
                                CC_AE
                            }
                            _ => unreachable!(),
                        };
                        self.asm.jcc(cc_true, next_label);
                        if target <= op_pc {
                            self.emit_safepoint_inline(op_pc, true);
                        }
                        self.asm.jmp(self.pc_labels[target]);
                    }
                    BinaryOperator::StrictEqual
                    | BinaryOperator::StrictNotEqual
                    | BinaryOperator::Equal
                    | BinaryOperator::NotEqual => {
                        self.emit_equality_check(operator, R_REGS, loff, R_REGS, roff, slow);
                        self.asm.test_r32(RAX, RAX);
                        self.asm.jcc(CC_NE, next_label);
                        if target <= op_pc {
                            self.emit_safepoint_inline(op_pc, true);
                        }
                        self.asm.jmp(self.pc_labels[target]);
                    }
                    _ => {
                        self.emit_step_op_call(op_pc, false);
                    }
                }
            }
            Op::GetProp { name, ic } => {
                let ic_ptr = &self.code.ics[ic as usize] as *const PropIc;
                let miss = self.asm.label();
                let getter_slow = self.asm.label();
                let full_slow = self.asm.label();
                self.stubs.push(Stub::GetPropSlow {
                    label: miss,
                    getter_slow,
                    full_slow,
                    op_pc,
                    name,
                    ic,
                    mode: 0,
                    ic_ptr,
                    recv_reg_or_local: None,
                    cont: next_label,
                });
                self.emit_mono_ic_get(ic_ptr, R_SP, -VAL_SIZE, R_SP, -VAL_SIZE, miss, getter_slow);
            }
            Op::GetRegProp { reg, name, ic } => {
                let off = reg as i32 * VAL_SIZE;
                let ic_ptr = &self.code.ics[ic as usize] as *const PropIc;
                let miss = self.asm.label();
                let getter_slow = self.asm.label();
                let full_slow = self.asm.label();
                self.stubs.push(Stub::GetPropSlow {
                    label: miss,
                    getter_slow,
                    full_slow,
                    op_pc,
                    name,
                    ic,
                    mode: 1,
                    ic_ptr,
                    recv_reg_or_local: Some((true, 0, reg)),
                    cont: next_label,
                });
                self.emit_mono_ic_get(ic_ptr, R_REGS, off, R_SP, 0, miss, getter_slow);
                self.asm.add_ri(R_SP, VAL_SIZE);
            }
            Op::GetRegMethod { reg, name, ic } => {
                let off = reg as i32 * VAL_SIZE;
                let ic_ptr = &self.code.ics[ic as usize] as *const PropIc;
                let miss = self.asm.label();
                let getter_slow = self.asm.label();
                let full_slow = self.asm.label();
                self.stubs.push(Stub::GetPropSlow {
                    label: miss,
                    getter_slow,
                    full_slow,
                    op_pc,
                    name,
                    ic,
                    mode: 2,
                    ic_ptr,
                    recv_reg_or_local: Some((true, 0, reg)),
                    cont: next_label,
                });
                self.emit_mono_ic_get(ic_ptr, R_REGS, off, R_SP, VAL_SIZE, miss, getter_slow);
                self.asm.movdqu_load(XMM0, R_REGS, off);
                self.asm.movdqu_store(R_SP, 0, XMM0);
                self.asm.movzx_r_m8(RAX, R_SP, 0);
                self.emit_clone_value(R_SP, 0);
                self.asm.add_ri(R_SP, 2 * VAL_SIZE);
            }
            Op::GetLocalProp {
                depth,
                index,
                name,
                ic,
            } if (depth as usize) < SCOPE_CACHE_DEPTH => {
                let ic_ptr = &self.code.ics[ic as usize] as *const PropIc;
                let miss = self.asm.label();
                let getter_slow = self.asm.label();
                let full_slow = self.asm.label();
                self.stubs.push(Stub::GetPropSlow {
                    label: miss,
                    getter_slow,
                    full_slow,
                    op_pc,
                    name,
                    ic,
                    mode: 3,
                    ic_ptr,
                    recv_reg_or_local: Some((false, depth, index)),
                    cont: next_label,
                });
                let off = index as i32 * VAL_SIZE;
                self.emit_load_scope_ptr(depth, index, R11, miss);
                self.emit_mono_ic_get(ic_ptr, R11, off, R_SP, 0, miss, getter_slow);
                self.asm.add_ri(R_SP, VAL_SIZE);
            }
            Op::GetLocalProp {
                depth,
                index,
                name,
                ic,
            } => {
                let slow = self.defer_step_op(op_pc, false, next_label);
                let ic_ptr = &self.code.ics[ic as usize] as *const PropIc;
                let key_ptr = &self.code.names[name as usize] as *const JsStr as u64;
                let depth_index = (depth as u32) | ((index as u32) << 16);
                self.asm.mov_rr(RDI, R_CTX);
                self.asm.mov_ri32(RSI, depth_index);
                self.asm.mov_ri64(RDX, ic_ptr as u64);
                self.asm.mov_rr(RCX, R_SP);
                self.asm.mov_ri64(R8, key_ptr);
                self.asm
                    .call_abs(helper_get_local_prop_deep as *const () as usize);
                self.asm.test_r32(RAX, RAX);
                self.asm.jcc(CC_E, slow);
                self.asm.add_ri(R_SP, VAL_SIZE);
            }
            Op::GetLocalMethod {
                depth,
                index,
                name,
                ic,
            } if (depth as usize) < SCOPE_CACHE_DEPTH => {
                let ic_ptr = &self.code.ics[ic as usize] as *const PropIc;
                let miss = self.asm.label();
                let getter_slow = self.asm.label();
                let full_slow = self.asm.label();
                self.stubs.push(Stub::GetPropSlow {
                    label: miss,
                    getter_slow,
                    full_slow,
                    op_pc,
                    name,
                    ic,
                    mode: 4,
                    ic_ptr,
                    recv_reg_or_local: Some((false, depth, index)),
                    cont: next_label,
                });
                let off = index as i32 * VAL_SIZE;
                self.emit_load_scope_ptr(depth, index, R11, miss);
                self.emit_mono_ic_get(ic_ptr, R11, off, R_SP, VAL_SIZE, miss, getter_slow);
                let ptr_off = OFF_CTX_SCOPE_PTRS + (depth as i32) * 8;
                self.asm.mov_r_mem(R11, R_CTX, ptr_off);
                self.asm.movdqu_load(XMM0, R11, off);
                self.asm.movdqu_store(R_SP, 0, XMM0);
                self.asm.movzx_r_m8(RAX, R_SP, 0);
                self.emit_clone_value(R_SP, 0);
                self.asm.add_ri(R_SP, 2 * VAL_SIZE);
            }
            Op::SetProp { name, ic } => {
                let ic_ptr = &self.code.ics[ic as usize] as *const PropIc;
                let miss = self.asm.label();
                self.stubs.push(Stub::SetPropSlow {
                    label: miss,
                    next_pc,
                    name,
                    ic,
                    pop: 0,
                    ic_ptr,
                    cont: next_label,
                });
                self.emit_mono_ic_set(ic_ptr, R_SP, -2 * VAL_SIZE, R_SP, -VAL_SIZE, false, miss);
            }
            Op::SetPropPop { name, ic } => {
                let ic_ptr = &self.code.ics[ic as usize] as *const PropIc;
                let miss = self.asm.label();
                self.stubs.push(Stub::SetPropSlow {
                    label: miss,
                    next_pc,
                    name,
                    ic,
                    pop: 1,
                    ic_ptr,
                    cont: next_label,
                });
                self.emit_mono_ic_set(ic_ptr, R_SP, -2 * VAL_SIZE, R_SP, -VAL_SIZE, true, miss);
            }
            Op::Regex { pattern, flags } => {
                let slow = self.defer_step_op(op_pc, false, next_label);
                self.asm.mov_rr(RDI, R_RT);
                self.asm.mov_ri64(RSI, code_ptr);
                self.asm.mov_ri32(RDX, pattern);
                self.asm.mov_ri32(RCX, flags);
                self.asm.mov_rr(R8, R_SP);
                self.asm
                    .call_abs(helper_new_regexp_leaf as *const () as usize);
                self.asm.test_r32(RAX, RAX);
                self.asm.jcc(CC_E, slow);
                self.asm.add_ri(R_SP, VAL_SIZE);
            }
            Op::Call(count) | Op::CallMethod(count) => {
                self.emit_call_op(
                    op_pc,
                    next_pc,
                    next_label,
                    count as u32,
                    matches!(op, Op::CallMethod(_)),
                );
            }
            Op::TailCallMethod(count) => {
                self.emit_tail_call_op(op_pc, next_pc, next_label, count as u32);
            }
            Op::New(count) => {
                self.emit_new_op(op_pc, next_pc, next_label, count as u32);
            }
            Op::Return => {
                self.asm.mov_ri32(RSI, next_pc as u32);
                self.asm.jmp(self.return_entry);
            }
            _ => {
                self.emit_step_op_call(op_pc, false);
            }
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn emit_call_op(
        &mut self,
        op_pc: usize,
        next_pc: usize,
        next_label: usize,
        count: u32,
        is_method: bool,
    ) {
        let call_ic_ptr = self.call_ics[self.call_ic_next].get();
        self.call_ic_next += 1;
        let check_native = self.asm.label();
        let slow_call = self.asm.label();
        let ic_hit = self.asm.label();
        self.stubs.push(Stub::CallSlow {
            check_native,
            slow_call,
            count,
            method: u32::from(is_method),
            next_pc,
            call_ic_ptr,
            cont: next_label,
        });
        self.emit_safepoint_inline(op_pc, false);
        let callee_off = -((count as i32 + 1) * VAL_SIZE);
        self.asm.cmp_m8_imm(R_SP, callee_off, VALUE_TAG_OBJECT);
        self.asm.jcc(CC_NE, slow_call);
        self.asm.mov_ri64(R9, call_ic_ptr as u64);
        self.asm.mov_r_mem(RCX, R_SP, callee_off + 8);
        self.asm.cmp_r_mem(RCX, R9, OFF_CALL_IC_HANDLE);
        self.asm.jcc(CC_E, ic_hit);
        self.asm.add_ri(R9, CALL_IC_SIZE);
        self.asm.cmp_r_mem(RCX, R9, OFF_CALL_IC_HANDLE);
        self.asm.jcc(CC_E, ic_hit);
        self.asm.add_ri(R9, CALL_IC_SIZE);
        self.asm.cmp_r_mem(RCX, R9, OFF_CALL_IC_HANDLE);
        self.asm.jcc(CC_E, ic_hit);
        self.asm.add_ri(R9, CALL_IC_SIZE);
        self.asm.cmp_r_mem(RCX, R9, OFF_CALL_IC_HANDLE);
        self.asm.jcc(CC_NE, slow_call);
        self.asm.bind(ic_hit);
        self.asm.cmp_m8_imm(R9, OFF_CALL_IC_KIND, CALL_IC_FAST_JS);
        self.asm.jcc(CC_NE, check_native);

        // pure x86-64 inline fast-frame call (zero rust call, zero rc clone)
        let scope_ok = self.asm.label();
        let check_scope_switch = self.asm.label();
        self.asm.mov_r32_mem(RAX, R_CTX, OFF_CTX_FAST_DEPTH);
        self.asm.cmp_r32_mem(RAX, R_CTX, OFF_CTX_FAST_LIMIT);
        self.asm.jcc(CC_AE, slow_call);
        self.asm.mov_ri32(RSI, 0);
        self.asm.movzx_r_m8(RDX, R9, OFF_CALL_IC_MAX_SCOPE_DEPTH);
        self.asm.test_r32(RDX, RDX);
        self.asm.jcc(CC_E, scope_ok);
        self.asm.cmp_r8_mem(RDX, R_CTX, OFF_CTX_CACHED_SCOPE_DEPTH);
        self.asm.jcc(CC_A, check_scope_switch);
        self.asm.mov_r_mem(RCX, R9, OFF_CALL_IC_SCOPE_RAW);
        self.asm.cmp_r_mem(RCX, R_CTX, OFF_CTX_CACHED_SCOPE_RAW);
        self.asm.jcc(CC_E, scope_ok);
        self.asm.bind(check_scope_switch);
        self.asm.cmp_r8_imm(RDX, 2);
        self.asm.jcc(CC_A, slow_call);
        self.asm.cmp_m64_imm(R9, OFF_CALL_IC_SCOPE_PTR0, 0);
        self.asm.jcc(CC_E, slow_call);
        self.asm.mov_rr(RSI, RDX);
        self.asm.bind(scope_ok);

        self.asm.movzx_r_m16(R8, R9, OFF_CALL_IC_REG_COUNT);
        self.asm.shl_ri(R8, 4);
        self.asm.lea_mem(R10, R_SP, -(count as i32 * VAL_SIZE));
        self.asm.lea_sib(R11, R10, R8, 0, 0);
        self.asm.movzx_r_m16(RDX, R9, OFF_CALL_IC_MAX_PUSHES);
        self.asm.shl_ri(RDX, 4);
        self.asm.lea_sib(RCX, R11, RDX, 0, 0);
        self.asm.cmp_r_mem(RCX, R_CTX, OFF_CTX_STACK_END);
        self.asm.jcc(CC_A, slow_call);

        let this_off = -((count as i32 + 2) * VAL_SIZE);
        if is_method {
            let check_bound_recv = self.asm.label();
            let this_ready = self.asm.label();
            self.asm
                .test_m8_imm(R9, OFF_CALL_IC_FLAGS, CALL_IC_FLAG_BOUND_THIS);
            self.asm.jcc(CC_NE, check_bound_recv);
            self.asm
                .test_m8_imm(R9, OFF_CALL_IC_FLAGS, CALL_IC_FLAG_STRICT);
            self.asm.jcc(CC_NE, this_ready);
            self.asm.movzx_r_m8(RCX, R_SP, this_off);
            self.asm.cmp_r8_imm(RCX, VALUE_TAG_NULL);
            self.asm.jcc(CC_BE, slow_call);
            self.asm.jmp(this_ready);
            self.asm.bind(check_bound_recv);
            self.asm.cmp_m8_imm(R_SP, this_off, VALUE_TAG_ARRAY_ITER);
            self.asm.jcc(CC_A, slow_call);
            self.asm.bind(this_ready);
        }

        // commit point: push 128-byte fast frame onto ctx.fast_frames
        self.asm.mov_r_mem(RDI, R_CTX, OFF_CTX_FAST_FRAMES);
        self.asm.mov_rr(RCX, RAX);
        self.asm.shl_ri(RCX, 7);
        self.asm.add_rr(RDI, RCX);
        self.asm.add_ri(RAX, 1);
        self.asm.mov_mem32_r(R_CTX, OFF_CTX_FAST_DEPTH, RAX);
        if is_method {
            let load_stack_this = self.asm.label();
            let this_stored = self.asm.label();
            self.asm
                .test_m8_imm(R9, OFF_CALL_IC_FLAGS, CALL_IC_FLAG_BOUND_THIS);
            self.asm.jcc(CC_E, load_stack_this);
            self.asm.movdqu_load(XMM0, R9, OFF_CALL_IC_BOUND_THIS);
            self.asm.movdqu_store(RDI, OFF_FF_CALLEE_THIS, XMM0);
            self.asm.jmp(this_stored);
            self.asm.bind(load_stack_this);
            self.asm.movdqu_load(XMM0, R_SP, this_off);
            self.asm.movdqu_store(RDI, OFF_FF_CALLEE_THIS, XMM0);
            self.asm.bind(this_stored);
            self.asm.mov_m8_imm(R_SP, this_off, VALUE_TAG_UNDEFINED);
            self.asm.lea_mem(RCX, R_SP, this_off);
        } else {
            let load_undef_this = self.asm.label();
            let this_stored = self.asm.label();
            self.asm
                .test_m8_imm(R9, OFF_CALL_IC_FLAGS, CALL_IC_FLAG_BOUND_THIS);
            self.asm.jcc(CC_E, load_undef_this);
            self.asm.movdqu_load(XMM0, R9, OFF_CALL_IC_BOUND_THIS);
            self.asm.movdqu_store(RDI, OFF_FF_CALLEE_THIS, XMM0);
            self.asm.jmp(this_stored);
            self.asm.bind(load_undef_this);
            self.asm
                .mov_m8_imm(RDI, OFF_FF_CALLEE_THIS, VALUE_TAG_UNDEFINED);
            self.asm.bind(this_stored);
            self.asm.lea_mem(RCX, R_SP, callee_off);
        }
        self.asm.mov_mem_r(RDI, OFF_FF_CALLER_RET_BASE, RCX);
        self.asm.lea_rip_label(RAX, next_label);
        self.asm.mov_mem_r(RDI, OFF_FF_CALLER_RET_TARGET, RAX);
        self.asm
            .mov_m32_imm(RDI, OFF_FF_CALLER_NEXT_PC, next_pc as i32);
        self.asm.mov_m8_imm(RDI, OFF_FF_FLAGS, 0);
        self.asm.jmp(self.call_commit_tail);
        self.block_start = next_pc;
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn emit_new_op(&mut self, op_pc: usize, next_pc: usize, next_label: usize, count: u32) {
        let call_ic_ptr = self.call_ics[self.call_ic_next].get();
        self.call_ic_next += 1;
        let slow_new = self.asm.label();
        let full_slow = self.asm.label();
        let ic_hit = self.asm.label();
        self.stubs.push(Stub::NewSlow {
            slow_new,
            full_slow,
            op_pc,
            count,
            next_pc,
            call_ic_ptr,
            cont: next_label,
        });
        self.emit_safepoint_inline(op_pc, false);
        let callee_off = -((count as i32 + 1) * VAL_SIZE);
        self.asm.cmp_m8_imm(R_SP, callee_off, VALUE_TAG_OBJECT);
        self.asm.jcc(CC_NE, full_slow);
        self.asm.mov_ri64(R9, call_ic_ptr as u64);
        self.asm.mov_r_mem(RCX, R_SP, callee_off + 8);
        self.asm.cmp_r_mem(RCX, R9, OFF_CALL_IC_HANDLE);
        self.asm.jcc(CC_E, ic_hit);
        self.asm.add_ri(R9, CALL_IC_SIZE);
        self.asm.cmp_r_mem(RCX, R9, OFF_CALL_IC_HANDLE);
        self.asm.jcc(CC_E, ic_hit);
        self.asm.add_ri(R9, CALL_IC_SIZE);
        self.asm.cmp_r_mem(RCX, R9, OFF_CALL_IC_HANDLE);
        self.asm.jcc(CC_E, ic_hit);
        self.asm.add_ri(R9, CALL_IC_SIZE);
        self.asm.cmp_r_mem(RCX, R9, OFF_CALL_IC_HANDLE);
        self.asm.jcc(CC_NE, slow_new);
        self.asm.bind(ic_hit);
        self.asm.cmp_m8_imm(R9, OFF_CALL_IC_KIND, CALL_IC_NEW_JS);
        self.asm.jcc(CC_NE, slow_new);

        let scope_ok = self.asm.label();
        let check_scope_switch = self.asm.label();
        self.asm.mov_r32_mem(RAX, R_CTX, OFF_CTX_FAST_DEPTH);
        self.asm.cmp_r32_mem(RAX, R_CTX, OFF_CTX_FAST_LIMIT);
        self.asm.jcc(CC_AE, full_slow);
        self.asm.mov_ri32(RSI, 0);
        self.asm.movzx_r_m8(RDX, R9, OFF_CALL_IC_MAX_SCOPE_DEPTH);
        self.asm.test_r32(RDX, RDX);
        self.asm.jcc(CC_E, scope_ok);
        self.asm.cmp_r8_mem(RDX, R_CTX, OFF_CTX_CACHED_SCOPE_DEPTH);
        self.asm.jcc(CC_A, check_scope_switch);
        self.asm.mov_r_mem(RCX, R9, OFF_CALL_IC_SCOPE_RAW);
        self.asm.cmp_r_mem(RCX, R_CTX, OFF_CTX_CACHED_SCOPE_RAW);
        self.asm.jcc(CC_E, scope_ok);
        self.asm.bind(check_scope_switch);
        self.asm.cmp_r8_imm(RDX, 2);
        self.asm.jcc(CC_A, slow_new);
        self.asm.cmp_m64_imm(R9, OFF_CALL_IC_SCOPE_PTR0, 0);
        self.asm.jcc(CC_E, slow_new);
        self.asm.mov_rr(RSI, RDX);
        self.asm.bind(scope_ok);

        self.asm.movzx_r_m16(R8, R9, OFF_CALL_IC_REG_COUNT);
        self.asm.shl_ri(R8, 4);
        self.asm.lea_mem(R10, R_SP, -(count as i32 * VAL_SIZE));
        self.asm.lea_sib(R11, R10, R8, 0, 0);
        self.asm.movzx_r_m16(RDX, R9, OFF_CALL_IC_MAX_PUSHES);
        self.asm.shl_ri(RDX, 4);
        self.asm.lea_sib(RCX, R11, RDX, 0, 0);
        self.asm.cmp_r_mem(RCX, R_CTX, OFF_CTX_STACK_END);
        self.asm.jcc(CC_A, full_slow);

        // validate constructor shape and read its "prototype" data slot before allocating
        self.asm.mov_r_mem(RCX, R_SP, callee_off + 8);
        self.emit_object_entry_lookup(false, slow_new);
        self.asm.mov_r_mem(RAX, R9, OFF_CALL_IC_BOUND_THIS);
        self.asm.cmp_r32_mem(RAX, R8, OFF_OBJ_SHAPE_ID);
        self.asm.jcc(CC_NE, slow_new);
        self.asm.shr_ri(RAX, 32);
        self.asm.shl_ri(RAX, 4);
        self.asm.mov_r_mem(RDX, R8, OFF_OBJ_PROPS_PTR);
        self.asm.add_rr(RDX, RAX);
        self.asm.cmp_m8_imm(RDX, 0, VALUE_TAG_OBJECT);
        self.asm.jcc(CC_NE, slow_new);

        // allocate instance straight into the next fast frame's callee_this slot
        self.asm.mov_mem_r(RSP, SCRATCH_VAL, R9);
        self.asm.mov_mem_r(RSP, SCRATCH_VAL + 8, RSI);
        self.asm.mov_mem_r(RSP, SCRATCH_TMP, R10);
        self.asm.mov_mem_r(RSP, SCRATCH_TMP + 8, R11);
        self.asm.mov_r32_mem(RAX, R_CTX, OFF_CTX_FAST_DEPTH);
        self.asm.mov_r_mem(R8, R_CTX, OFF_CTX_FAST_FRAMES);
        self.asm.shl_ri(RAX, 7);
        self.asm.add_rr(R8, RAX);
        self.asm.mov_rr(RDI, R_HEAP);
        self.asm.mov_rr(RSI, RDX);
        self.asm.mov_rr(RDX, R8);
        self.asm
            .call_abs(helper_new_object_with_proto as *const () as usize);
        self.asm.mov_r_mem(R9, RSP, SCRATCH_VAL);
        self.asm.mov_r_mem(RSI, RSP, SCRATCH_VAL + 8);
        self.asm.mov_r_mem(R10, RSP, SCRATCH_TMP);
        self.asm.mov_r_mem(R11, RSP, SCRATCH_TMP + 8);

        self.asm.mov_r32_mem(RAX, R_CTX, OFF_CTX_FAST_DEPTH);
        self.asm.mov_r_mem(RDI, R_CTX, OFF_CTX_FAST_FRAMES);
        self.asm.mov_rr(RCX, RAX);
        self.asm.shl_ri(RCX, 7);
        self.asm.add_rr(RDI, RCX);
        self.asm.add_ri(RAX, 1);
        self.asm.mov_mem32_r(R_CTX, OFF_CTX_FAST_DEPTH, RAX);
        self.asm.mov_m8_imm(RDI, OFF_FF_FLAGS, FF_FLAG_CONSTRUCT);
        self.asm.movzx_r_m16(RDX, R9, OFF_CALL_IC_MAX_PUSHES);
        self.asm.shl_ri(RDX, 4);
        self.asm.lea_mem(RCX, R_SP, callee_off);
        self.asm.mov_mem_r(RDI, OFF_FF_CALLER_RET_BASE, RCX);
        self.asm.lea_rip_label(RAX, next_label);
        self.asm.mov_mem_r(RDI, OFF_FF_CALLER_RET_TARGET, RAX);
        self.asm
            .mov_m32_imm(RDI, OFF_FF_CALLER_NEXT_PC, next_pc as i32);
        self.asm.jmp(self.call_commit_tail);
        self.block_start = next_pc;
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn emit_tail_call_op(&mut self, op_pc: usize, next_pc: usize, next_label: usize, count: u32) {
        let call_ic_ptr = self.call_ics[self.call_ic_next].get();
        self.call_ic_next += 1;
        let check_leaf = self.asm.label();
        let slow_tail = self.asm.label();
        let ic_hit = self.asm.label();
        self.stubs.push(Stub::TailCallSlow {
            check_leaf,
            slow_tail,
            count,
            op_pc,
            call_ic_ptr,
            cont: next_label,
        });
        self.emit_safepoint_inline(op_pc, false);
        self.asm.cmp_m32_imm(R_CTX, OFF_CTX_FAST_DEPTH, 0);
        self.asm.jcc(CC_E, slow_tail);
        self.asm.mov_r32_mem(RAX, R_CTX, OFF_CTX_FAST_DEPTH);
        self.asm.sub_ri(RAX, 1);
        self.asm.mov_r_mem(RDI, R_CTX, OFF_CTX_FAST_FRAMES);
        self.asm.shl_ri(RAX, 7);
        self.asm.add_rr(RDI, RAX);
        self.asm.test_m8_imm(RDI, OFF_FF_FLAGS, FF_FLAG_CONSTRUCT);
        self.asm.jcc(CC_NE, slow_tail);
        let callee_off = -((count as i32 + 1) * VAL_SIZE);
        self.asm.cmp_m8_imm(R_SP, callee_off, VALUE_TAG_OBJECT);
        self.asm.jcc(CC_NE, slow_tail);
        self.asm.mov_ri64(R9, call_ic_ptr as u64);
        self.asm.mov_r_mem(RCX, R_SP, callee_off + 8);
        self.asm.cmp_r_mem(RCX, R9, OFF_CALL_IC_HANDLE);
        self.asm.jcc(CC_E, ic_hit);
        self.asm.add_ri(R9, CALL_IC_SIZE);
        self.asm.cmp_r_mem(RCX, R9, OFF_CALL_IC_HANDLE);
        self.asm.jcc(CC_E, ic_hit);
        self.asm.add_ri(R9, CALL_IC_SIZE);
        self.asm.cmp_r_mem(RCX, R9, OFF_CALL_IC_HANDLE);
        self.asm.jcc(CC_E, ic_hit);
        self.asm.add_ri(R9, CALL_IC_SIZE);
        self.asm.cmp_r_mem(RCX, R9, OFF_CALL_IC_HANDLE);
        self.asm.jcc(CC_NE, slow_tail);
        self.asm.bind(ic_hit);
        self.asm.cmp_m8_imm(R9, OFF_CALL_IC_KIND, CALL_IC_FAST_JS);
        self.asm.jcc(CC_NE, check_leaf);

        let scope_ok = self.asm.label();
        let check_scope_switch = self.asm.label();
        self.asm.mov_ri32(RSI, 0);
        self.asm.movzx_r_m8(RDX, R9, OFF_CALL_IC_MAX_SCOPE_DEPTH);
        self.asm.test_r32(RDX, RDX);
        self.asm.jcc(CC_E, scope_ok);
        self.asm.cmp_r8_mem(RDX, R_CTX, OFF_CTX_CACHED_SCOPE_DEPTH);
        self.asm.jcc(CC_A, check_scope_switch);
        self.asm.mov_r_mem(RCX, R9, OFF_CALL_IC_SCOPE_RAW);
        self.asm.cmp_r_mem(RCX, R_CTX, OFF_CTX_CACHED_SCOPE_RAW);
        self.asm.jcc(CC_E, scope_ok);
        self.asm.bind(check_scope_switch);
        self.asm.cmp_r8_imm(RDX, 2);
        self.asm.jcc(CC_A, slow_tail);
        self.asm.cmp_m64_imm(R9, OFF_CALL_IC_SCOPE_PTR0, 0);
        self.asm.jcc(CC_E, slow_tail);
        self.asm.mov_rr(RSI, RDX);
        self.asm.bind(scope_ok);

        self.asm.mov_r32_mem(RAX, R_CTX, OFF_CTX_FAST_DEPTH);
        self.asm.sub_ri(RAX, 1);
        self.asm.mov_r_mem(RDI, R_CTX, OFF_CTX_FAST_FRAMES);
        self.asm.shl_ri(RAX, 7);
        self.asm.add_rr(RDI, RAX);
        if self.code.fast_call != 2 {
            self.asm.cmp_m64_imm(RDI, OFF_FF_OWNED_SCOPE_RAW, 0);
            self.asm.jcc(CC_NE, slow_tail);
        }
        if self.has_handlers {
            self.asm.mov_r32_mem(RCX, R_CTX, OFF_CTX_HANDLER_LEN);
            self.asm.cmp_r32_mem(RCX, RDI, OFF_FF_HANDLER_BASE);
            self.asm.jcc(CC_NE, slow_tail);
            self.asm.cmp_m8_imm(RDI, OFF_FF_PENDING_COUNT, 0);
            self.asm.jcc(CC_NE, slow_tail);
        }
        if self.has_iters {
            self.asm.mov_r32_mem(RCX, R_CTX, OFF_CTX_ITER_LEN);
            self.asm.cmp_r32_mem(RCX, RDI, OFF_FF_ITER_BASE);
            self.asm.jcc(CC_NE, slow_tail);
        }

        self.asm.mov_r_mem(R10, RDI, OFF_FF_CALLER_RET_BASE);
        self.asm.add_ri(R10, VAL_SIZE);
        self.asm.movzx_r_m16(R8, R9, OFF_CALL_IC_REG_COUNT);
        self.asm.shl_ri(R8, 4);
        self.asm.lea_sib(R11, R10, R8, 0, 0);
        self.asm.movzx_r_m16(RDX, R9, OFF_CALL_IC_MAX_PUSHES);
        self.asm.shl_ri(RDX, 4);
        self.asm.lea_sib(RCX, R11, RDX, 0, 0);
        self.asm.cmp_r_mem(RCX, R_CTX, OFF_CTX_STACK_END);
        self.asm.jcc(CC_A, slow_tail);

        let this_off = -((count as i32 + 2) * VAL_SIZE);
        let check_bound_recv = self.asm.label();
        let this_ready = self.asm.label();
        self.asm
            .test_m8_imm(R9, OFF_CALL_IC_FLAGS, CALL_IC_FLAG_BOUND_THIS);
        self.asm.jcc(CC_NE, check_bound_recv);
        self.asm
            .test_m8_imm(R9, OFF_CALL_IC_FLAGS, CALL_IC_FLAG_STRICT);
        self.asm.jcc(CC_NE, this_ready);
        self.asm.movzx_r_m8(RCX, R_SP, this_off);
        self.asm.cmp_r8_imm(RCX, VALUE_TAG_NULL);
        self.asm.jcc(CC_BE, slow_tail);
        self.asm.jmp(this_ready);
        self.asm.bind(check_bound_recv);
        self.asm.cmp_m8_imm(R_SP, this_off, VALUE_TAG_ARRAY_ITER);
        self.asm.jcc(CC_A, slow_tail);
        self.asm.bind(this_ready);

        self.asm.mov_ri32(RCX, count);
        self.asm.jmp(self.tail_call_commit_tail);
        self.block_start = next_pc;
    }

    fn emit_stubs(&mut self) {
        let stubs = std::mem::take(&mut self.stubs);
        for stub in stubs {
            match stub {
                Stub::StepOp {
                    label,
                    op_pc,
                    refresh_scopes,
                    cont,
                } => {
                    self.asm.bind(label);
                    self.emit_step_op_call(op_pc, refresh_scopes);
                    self.asm.jmp(cont);
                }
                Stub::TdzReg {
                    label,
                    name_or_reg,
                    from_layout,
                    next_pc,
                } => {
                    self.asm.bind(label);
                    self.asm.mov_mem_r(R_CTX, OFF_CTX_SP, R_SP);
                    self.asm.mov_rr(RDI, R_CTX);
                    self.asm.mov_ri32(RSI, name_or_reg);
                    self.asm.mov_ri32(RDX, from_layout);
                    self.asm.mov_ri32(RCX, next_pc as u32);
                    self.asm.call_abs(helper_tdz_reg as *const () as usize);
                    self.asm.jmp(self.epilogue);
                }
                Stub::RequireCoercibleErr { label, next_pc } => {
                    self.asm.bind(label);
                    self.asm.mov_mem_r(R_CTX, OFF_CTX_SP, R_SP);
                    self.asm.mov_rr(RDI, R_CTX);
                    self.asm.mov_ri32(RSI, next_pc as u32);
                    self.asm
                        .call_abs(helper_require_coercible_err as *const () as usize);
                    self.asm.jmp(self.epilogue);
                }
                Stub::Safepoint {
                    label,
                    cont,
                    osr_target,
                } => {
                    self.asm.bind(label);
                    self.asm.mov_mem_r(R_CTX, OFF_CTX_SP, R_SP);
                    self.asm.mov_rr(RDI, R_CTX);
                    if let Some(target_pc) = osr_target {
                        self.asm.mov_ri32(RSI, target_pc);
                        self.asm
                            .call_abs(helper_safepoint_osr as *const () as usize);
                    } else {
                        self.asm.call_abs(helper_safepoint as *const () as usize);
                    }
                    self.asm.test_r32(RAX, RAX);
                    self.asm.jcc(CC_NE, self.epilogue);
                    self.asm.mov_r_mem(R_SP, R_CTX, OFF_CTX_SP);
                    self.asm.mov_r_mem(R_REGS, R_CTX, OFF_CTX_REGS);
                    self.asm.jmp(cont);
                }
                Stub::ReserveHeadroom { label, cont } => {
                    self.asm.bind(label);
                    self.asm.mov_mem_r(R_CTX, OFF_CTX_SP, R_SP);
                    self.asm.mov_rr(RDI, R_CTX);
                    self.asm
                        .call_abs(helper_reserve_headroom as *const () as usize);
                    self.asm.mov_r_mem(R_SP, R_CTX, OFF_CTX_SP);
                    self.asm.mov_r_mem(R_REGS, R_CTX, OFF_CTX_REGS);
                    self.asm.jmp(cont);
                }
                Stub::NullishChain {
                    label,
                    target,
                    op_pc,
                } => {
                    self.asm.bind(label);
                    self.asm.mov_mem_r(R_CTX, OFF_CTX_SP, R_SP);
                    self.asm.mov_rr(RDI, R_CTX);
                    self.asm
                        .call_abs(helper_nullish_chain as *const () as usize);
                    self.asm.mov_r_mem(R_SP, R_CTX, OFF_CTX_SP);
                    if target <= op_pc {
                        self.emit_safepoint_inline(op_pc, true);
                    }
                    self.asm.jmp(self.pc_labels[target]);
                }
                Stub::GetIndexLeaf {
                    label,
                    op_pc,
                    reg_pair,
                    cont,
                } => {
                    self.asm.bind(label);
                    let full_slow = self.asm.label();
                    if let Some((array, index)) = reg_pair {
                        let aoff = array as i32 * VAL_SIZE;
                        let ioff = index as i32 * VAL_SIZE;
                        self.asm.cmp_m8_imm(R_REGS, aoff, VALUE_TAG_UNINITIALIZED);
                        self.asm.jcc(CC_E, full_slow);
                        self.asm.cmp_m8_imm(R_REGS, ioff, VALUE_TAG_UNINITIALIZED);
                        self.asm.jcc(CC_E, full_slow);
                        self.asm.mov_mem_r(R_CTX, OFF_CTX_SP, R_SP);
                        self.asm.mov_rr(RDI, R_CTX);
                        self.asm.lea_mem(RSI, R_REGS, aoff);
                        self.asm.lea_mem(RDX, R_REGS, ioff);
                        self.asm.mov_rr(RCX, R_SP);
                        self.asm.mov_ri32(R8, (op_pc + 1) as u32);
                        self.asm.lea_rip_label(R9, cont);
                        self.asm
                            .call_abs(helper_get_index_push as *const () as usize);
                        self.asm.cmp_r32_imm(RAX, STATUS_DISPATCH_NEXT as i32);
                        self.asm.jcc(CC_E, self.dispatch_next);
                        self.asm.test_r32(RAX, RAX);
                        self.asm.jcc(CC_E, full_slow);
                        self.asm.add_ri(R_SP, VAL_SIZE);
                        self.asm.jmp(cont);
                    } else {
                        self.asm.mov_mem_r(R_CTX, OFF_CTX_SP, R_SP);
                        self.asm.mov_rr(RDI, R_CTX);
                        self.asm.lea_mem(RSI, R_SP, -2 * VAL_SIZE);
                        self.asm.lea_mem(RDX, R_SP, -VAL_SIZE);
                        self.asm.mov_ri32(RCX, (op_pc + 1) as u32);
                        self.asm.lea_rip_label(R8, cont);
                        self.asm
                            .call_abs(helper_get_index_replace as *const () as usize);
                        self.asm.cmp_r32_imm(RAX, STATUS_DISPATCH_NEXT as i32);
                        self.asm.jcc(CC_E, self.dispatch_next);
                        self.asm.test_r32(RAX, RAX);
                        self.asm.jcc(CC_E, full_slow);
                        self.asm.sub_ri(R_SP, VAL_SIZE);
                        self.asm.jmp(cont);
                    }
                    self.asm.bind(full_slow);
                    self.emit_step_op_call(op_pc, false);
                    self.asm.jmp(cont);
                }
                Stub::SetIndexLeaf {
                    label,
                    op_pc,
                    pop_all,
                    cont,
                } => {
                    self.asm.bind(label);
                    let full_slow = self.asm.label();
                    self.asm.mov_rr(RDI, R_RT);
                    self.asm.mov_rr(RSI, R_HEAP);
                    self.asm.lea_mem(RDX, R_SP, -3 * VAL_SIZE);
                    self.asm.lea_mem(RCX, R_SP, -2 * VAL_SIZE);
                    self.asm.lea_mem(R8, R_SP, -VAL_SIZE);
                    self.asm.mov_ri32(R9, u32::from(pop_all));
                    self.asm
                        .call_abs(helper_set_index_leaf as *const () as usize);
                    self.asm.test_r32(RAX, RAX);
                    self.asm.jcc(CC_E, full_slow);
                    self.asm
                        .sub_ri(R_SP, if pop_all { 3 * VAL_SIZE } else { 2 * VAL_SIZE });
                    self.asm.jmp(cont);
                    self.asm.bind(full_slow);
                    self.emit_step_op_call(op_pc, false);
                    self.asm.jmp(cont);
                }
                Stub::TypeofSlow { label, cont } => {
                    self.asm.bind(label);
                    self.asm.mov_rr(RDI, R_RT);
                    self.asm.lea_mem(RSI, R_SP, -VAL_SIZE);
                    self.asm.call_abs(helper_typeof_leaf as *const () as usize);
                    self.asm.jmp(cont);
                }
                Stub::UninitSlow {
                    label,
                    op_pc,
                    index,
                    count,
                    cont,
                } => {
                    self.asm.bind(label);
                    let full_slow = self.asm.label();
                    self.asm.mov_rr(RDI, R_CTX);
                    self.asm.mov_ri32(RSI, index as u32);
                    self.asm.mov_ri32(RDX, count as u32);
                    self.asm.call_abs(helper_uninitialize as *const () as usize);
                    self.asm.test_r32(RAX, RAX);
                    self.asm.jcc(CC_E, full_slow);
                    self.asm.jmp(cont);
                    self.asm.bind(full_slow);
                    self.emit_step_op_call(op_pc, false);
                    self.asm.jmp(cont);
                }
                Stub::CallSlow {
                    check_native,
                    slow_call,
                    count,
                    method,
                    next_pc,
                    call_ic_ptr,
                    cont,
                } => {
                    self.asm.bind(check_native);
                    self.asm.cmp_m8_imm(R9, OFF_CALL_IC_KIND, CALL_IC_NATIVE);
                    self.asm.jcc(CC_B, slow_call);
                    self.asm.mov_ri32(RSI, count);
                    self.asm.mov_ri32(RDX, method);
                    self.asm.mov_ri32(RCX, next_pc as u32);
                    self.asm.lea_rip_label(R8, cont);
                    self.asm.jmp(self.call_native_tail);

                    self.asm.bind(slow_call);
                    self.asm.mov_ri32(RSI, count);
                    self.asm.mov_ri32(RDX, method);
                    self.asm.mov_ri32(RCX, next_pc as u32);
                    self.asm.lea_rip_label(R8, cont);
                    self.asm.mov_ri64(R9, call_ic_ptr as u64);
                    self.asm.jmp(self.call_slow_tail);
                }
                Stub::NewSlow {
                    slow_new,
                    full_slow,
                    op_pc,
                    count,
                    next_pc,
                    call_ic_ptr,
                    cont,
                } => {
                    self.asm.bind(slow_new);
                    self.asm.mov_mem_r(R_CTX, OFF_CTX_SP, R_SP);
                    self.asm.mov_rr(RDI, R_CTX);
                    self.asm.mov_ri32(RSI, count);
                    self.asm.mov_ri32(RDX, next_pc as u32);
                    self.asm.lea_rip_label(RCX, cont);
                    self.asm.mov_ri64(R8, call_ic_ptr as u64);
                    self.asm.call_abs(helper_new as *const () as usize);
                    self.asm.cmp_r32_imm(RAX, STATUS_DISPATCH_NEXT as i32);
                    self.asm.jcc(CC_E, self.dispatch_next);
                    self.asm.bind(full_slow);
                    self.emit_step_op_call(op_pc, false);
                    self.asm.jmp(cont);
                }
                Stub::TailCallSlow {
                    check_leaf,
                    slow_tail,
                    count,
                    op_pc,
                    call_ic_ptr,
                    cont,
                } => {
                    self.asm.bind(check_leaf);
                    self.asm.mov_ri32(RSI, count);
                    self.asm.mov_ri32(RDX, op_pc as u32);
                    self.asm.lea_rip_label(RCX, cont);
                    self.asm.mov_ri64(R8, call_ic_ptr as u64);
                    self.asm.jmp(self.tail_call_leaf_tail);

                    self.asm.bind(slow_tail);
                    self.asm.mov_ri32(RSI, count);
                    self.asm.mov_ri32(RDX, op_pc as u32);
                    self.asm.lea_rip_label(RCX, cont);
                    self.asm.mov_ri64(R8, call_ic_ptr as u64);
                    self.asm.jmp(self.tail_call_slow_tail);
                }
                Stub::GetGlobalSlow {
                    label,
                    op_pc,
                    name,
                    global_ic_ptr,
                    cont,
                } => {
                    self.asm.bind(label);
                    let full_slow = self.asm.label();
                    self.asm.mov_rr(RDI, R_RT);
                    self.asm.mov_ri64(RSI, self.code as *const Code as u64);
                    self.asm.mov_ri32(RDX, name);
                    self.asm.mov_rr(RCX, R_SP);
                    self.asm.mov_ri64(R8, global_ic_ptr as u64);
                    self.asm
                        .call_abs(helper_get_global_leaf as *const () as usize);
                    self.asm.test_r32(RAX, RAX);
                    self.asm.jcc(CC_E, full_slow);
                    self.asm.add_ri(R_SP, VAL_SIZE);
                    self.asm.jmp(cont);
                    self.asm.bind(full_slow);
                    self.emit_step_op_call(op_pc, false);
                    self.asm.jmp(cont);
                }
                Stub::TypeofGlobalSlow {
                    label,
                    op_pc,
                    name,
                    global_ic_ptr,
                    cont,
                } => {
                    self.asm.bind(label);
                    let full_slow = self.asm.label();
                    self.asm.mov_rr(RDI, R_RT);
                    self.asm.mov_ri64(RSI, self.code as *const Code as u64);
                    self.asm.mov_ri32(RDX, name);
                    self.asm.mov_rr(RCX, R_SP);
                    self.asm.mov_ri64(R8, global_ic_ptr as u64);
                    self.asm
                        .call_abs(helper_get_global_leaf as *const () as usize);
                    self.asm.test_r32(RAX, RAX);
                    self.asm.jcc(CC_E, full_slow);
                    self.asm.mov_rr(RDI, R_RT);
                    self.asm.mov_rr(RSI, R_SP);
                    self.asm.call_abs(helper_typeof_leaf as *const () as usize);
                    self.asm.add_ri(R_SP, VAL_SIZE);
                    self.asm.jmp(cont);
                    self.asm.bind(full_slow);
                    self.emit_step_op_call(op_pc, false);
                    self.asm.jmp(cont);
                }
                Stub::ThisGetPropSlow {
                    label,
                    getter_slow,
                    op_pc,
                    name,
                    ic,
                    ic_ptr,
                    cont,
                } => {
                    let uninit_this = self.asm.label();
                    let full_slow = self.asm.label();
                    let key_ptr = &self.code.names[name as usize] as *const JsStr as u64;
                    self.asm.bind(getter_slow);
                    self.asm.mov_mem_r(R_CTX, OFF_CTX_SP, R_SP);
                    self.asm.mov_rr(RSI, R9);
                    self.asm.mov_r_mem(RDX, R_CTX, OFF_CTX_THIS_PTR);
                    self.asm.mov_rr(RDI, R_CTX);
                    self.asm.mov_ri32(RCX, 1);
                    self.asm.mov_ri32(R8, (op_pc + 2) as u32);
                    self.asm.lea_rip_label(R9, cont);
                    self.asm.call_abs(helper_ic_getter as *const () as usize);
                    self.asm.cmp_r32_imm(RAX, STATUS_DISPATCH_NEXT as i32);
                    self.asm.jcc(CC_E, self.dispatch_next);

                    self.asm.bind(label);
                    self.asm.mov_r_mem(R10, R_CTX, OFF_CTX_THIS_PTR);
                    self.asm.movzx_r_m8(RAX, R10, 0);
                    self.asm.cmp_r8_imm(RAX, VALUE_TAG_UNINITIALIZED);
                    self.asm.jcc(CC_E, uninit_this);
                    self.asm.movdqu_load(XMM0, R10, 0);
                    self.asm.movdqu_store(R_SP, 0, XMM0);
                    self.asm.add_ri(R_SP, VAL_SIZE);
                    self.emit_clone_value(R_SP, -VAL_SIZE);
                    self.asm.mov_rr(RDI, R_RT);
                    self.asm.mov_rr(RSI, R_HEAP);
                    self.asm.mov_ri64(RDX, ic_ptr as u64);
                    self.asm.lea_mem(RCX, R_SP, -VAL_SIZE);
                    self.asm.mov_ri64(R8, key_ptr);
                    self.asm
                        .call_abs(helper_ic_get_leaf_replace as *const () as usize);
                    self.asm.test_r32(RAX, RAX);
                    self.asm.jcc(CC_NE, cont);

                    self.asm.bind(full_slow);
                    self.asm.mov_mem_r(R_CTX, OFF_CTX_SP, R_SP);
                    self.asm.mov_rr(RDI, R_CTX);
                    self.asm.mov_ri32(RSI, (op_pc + 1) as u32);
                    self.asm.mov_ri32(RDX, name);
                    self.asm.mov_ri32(RCX, ic);
                    self.asm.mov_ri32(R8, 0);
                    self.asm.lea_rip_label(R9, cont);
                    self.asm
                        .call_abs(helper_get_prop_slow as *const () as usize);
                    self.emit_check_helper_status();
                    self.asm.jmp(cont);

                    self.asm.bind(uninit_this);
                    self.emit_step_op_call(op_pc, false);
                    self.asm.jmp(cont);
                }
                Stub::NumConstBinSlow {
                    label,
                    op_pc,
                    value_bits,
                    cont,
                } => {
                    self.asm.bind(label);
                    self.asm.mov_m8_imm(R_SP, 0, VALUE_TAG_NUMBER);
                    self.asm.mov_ri64(RAX, value_bits);
                    self.asm.mov_mem_r(R_SP, 8, RAX);
                    self.asm.add_ri(R_SP, VAL_SIZE);
                    self.emit_step_op_call(op_pc, false);
                    self.asm.jmp(cont);
                }
                Stub::GetPropSlow {
                    label,
                    getter_slow,
                    full_slow,
                    op_pc,
                    name,
                    ic,
                    mode,
                    ic_ptr,
                    recv_reg_or_local,
                    cont,
                } => {
                    self.asm.bind(label);
                    let key_ptr = &self.code.names[name as usize] as *const JsStr as u64;
                    // try zero-sync pic + megamorphic/proto leaf first
                    match (mode, recv_reg_or_local) {
                        (0, None) => {
                            self.asm.mov_rr(RDI, R_RT);
                            self.asm.mov_rr(RSI, R_HEAP);
                            self.asm.mov_ri64(RDX, ic_ptr as u64);
                            self.asm.lea_mem(RCX, R_SP, -VAL_SIZE);
                            self.asm.mov_ri64(R8, key_ptr);
                            self.asm
                                .call_abs(helper_ic_get_leaf_replace as *const () as usize);
                            self.asm.test_r32(RAX, RAX);
                            self.asm.jcc(CC_NE, cont);
                            self.asm.jmp(full_slow);
                        }
                        (1 | 2, Some((true, _, reg))) => {
                            let off = reg as i32 * VAL_SIZE;
                            self.asm.cmp_m8_imm(R_REGS, off, VALUE_TAG_UNINITIALIZED);
                            self.asm.jcc(CC_E, full_slow);
                            self.asm.mov_rr(RDI, R_RT);
                            self.asm.mov_rr(RSI, R_HEAP);
                            self.asm.mov_ri64(RDX, ic_ptr as u64);
                            self.asm.lea_mem(RCX, R_REGS, off);
                            self.asm.mov_rr(R8, R_SP);
                            self.asm.mov_ri64(R9, key_ptr);
                            let helper = if mode == 1 {
                                helper_ic_get_leaf_push as *const () as usize
                            } else {
                                helper_ic_get_leaf_method as *const () as usize
                            };
                            self.asm.call_abs(helper);
                            self.asm.test_r32(RAX, RAX);
                            self.asm.jcc(CC_E, full_slow);
                            self.asm
                                .add_ri(R_SP, if mode == 1 { VAL_SIZE } else { 2 * VAL_SIZE });
                            self.asm.jmp(cont);
                        }
                        (3 | 4, Some((false, depth, index))) => {
                            let off = index as i32 * VAL_SIZE;
                            self.emit_load_scope_ptr(depth, index, R10, full_slow);
                            self.asm.movzx_r_m8(RAX, R10, off);
                            self.asm.cmp_r8_imm(RAX, VALUE_TAG_UNINITIALIZED);
                            self.asm.jcc(CC_E, full_slow);
                            self.asm.cmp_r8_imm(RAX, VALUE_TAG_BINDING);
                            self.asm.jcc(CC_AE, full_slow);
                            self.asm.mov_rr(RDI, R_RT);
                            self.asm.mov_rr(RSI, R_HEAP);
                            self.asm.mov_ri64(RDX, ic_ptr as u64);
                            self.asm.lea_mem(RCX, R10, off);
                            self.asm.mov_rr(R8, R_SP);
                            self.asm.mov_ri64(R9, key_ptr);
                            let helper = if mode == 3 {
                                helper_ic_get_leaf_push as *const () as usize
                            } else {
                                helper_ic_get_leaf_method as *const () as usize
                            };
                            self.asm.call_abs(helper);
                            self.asm.test_r32(RAX, RAX);
                            self.asm.jcc(CC_E, full_slow);
                            self.asm
                                .add_ri(R_SP, if mode == 3 { VAL_SIZE } else { 2 * VAL_SIZE });
                            self.asm.jmp(cont);
                        }
                        _ => {}
                    }
                    // direct zero-sync getter dispatch when MonoIc matched an own or proto getter
                    self.asm.bind(getter_slow);
                    self.asm.mov_mem_r(R_CTX, OFF_CTX_SP, R_SP);
                    self.asm.mov_rr(RSI, R9);
                    match (mode, recv_reg_or_local) {
                        (0, None) => {
                            self.asm.lea_mem(RDX, R_SP, -VAL_SIZE);
                        }
                        (1 | 2, Some((true, _, reg))) => {
                            self.asm.lea_mem(RDX, R_REGS, reg as i32 * VAL_SIZE);
                        }
                        (3 | 4, Some((false, depth, index))) => {
                            self.emit_load_scope_ptr(depth, index, R10, full_slow);
                            self.asm.lea_mem(RDX, R10, index as i32 * VAL_SIZE);
                        }
                        _ => unreachable!(),
                    }
                    self.asm.mov_rr(RDI, R_CTX);
                    self.asm.mov_ri32(RCX, mode);
                    self.asm.mov_ri32(R8, (op_pc + 1) as u32);
                    self.asm.lea_rip_label(R9, cont);
                    self.asm.call_abs(helper_ic_getter as *const () as usize);
                    self.asm.cmp_r32_imm(RAX, STATUS_DISPATCH_NEXT as i32);
                    self.asm.jcc(CC_E, self.dispatch_next);

                    self.asm.bind(full_slow);
                    self.asm.mov_mem_r(R_CTX, OFF_CTX_SP, R_SP);
                    self.asm.mov_rr(RDI, R_CTX);
                    self.asm.mov_ri32(RSI, op_pc as u32);
                    self.asm.mov_ri32(RDX, name);
                    self.asm.mov_ri32(RCX, ic);
                    self.asm.mov_ri32(R8, mode);
                    self.asm.lea_rip_label(R9, cont);
                    self.asm
                        .call_abs(helper_get_prop_slow as *const () as usize);
                    self.emit_check_helper_status();
                    self.asm.jmp(cont);
                }
                Stub::SetPropSlow {
                    label,
                    next_pc,
                    name,
                    ic,
                    pop,
                    ic_ptr,
                    cont,
                } => {
                    self.asm.bind(label);
                    let full_slow = self.asm.label();
                    // try zero-sync PIC set leaf first (polymorphic OwnData + OwnAdd)
                    self.asm.mov_rr(RDI, R_HEAP);
                    self.asm.mov_ri64(RSI, ic_ptr as u64);
                    self.asm.lea_mem(RDX, R_SP, -2 * VAL_SIZE);
                    self.asm.lea_mem(RCX, R_SP, -VAL_SIZE);
                    self.asm.mov_ri32(R8, pop);
                    self.asm.call_abs(helper_ic_set_leaf as *const () as usize);
                    self.asm.test_r32(RAX, RAX);
                    self.asm.jcc(CC_E, full_slow);
                    self.asm
                        .sub_ri(R_SP, if pop != 0 { 2 * VAL_SIZE } else { VAL_SIZE });
                    self.asm.jmp(cont);

                    self.asm.bind(full_slow);
                    self.asm.mov_mem_r(R_CTX, OFF_CTX_SP, R_SP);
                    self.asm.mov_rr(RDI, R_CTX);
                    self.asm.mov_ri32(RSI, next_pc as u32);
                    self.asm.mov_ri32(RDX, name);
                    self.asm.mov_ri32(RCX, ic);
                    self.asm.mov_ri32(R8, pop);
                    self.asm
                        .call_abs(helper_set_prop_slow as *const () as usize);
                    self.emit_check_helper_status();
                    self.asm.jmp(cont);
                }
            }
        }
    }

    fn finish(mut self, heap: &Heap) -> Option<JitCode> {
        self.asm.patch_labels();
        let pc_offsets: Box<[u32]> = self
            .pc_labels
            .iter()
            .map(|&lbl| self.asm.labels[lbl].map_or(u32::MAX, |off| off as u32))
            .collect();
        let (slab, ptr) = unsafe { (&mut *heap.jit_pool_ptr()).alloc(&self.asm.code)? };
        Some(JitCode {
            _slab: slab,
            _call_ics: self.call_ics,
            _global_ics: self.global_ics,
            _shapes: self.shapes.into_boxed_slice(),
            ptr,
            pc_offsets,
        })
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run_jit_frame(
    rt: &mut ScriptRuntime,
    jit: &JitCode,
    target: *const u8,
    heap_ptr: *const Heap,
    top: usize,
    frame_floor: usize,
    sampling: bool,
    safepoint_at: &mut u64,
) -> JitOutcome {
    let (reg_base, max_pushes, max_scope_depth) = {
        let frame = unsafe { rt.frames.get_unchecked(top) };
        (
            frame.reg_base,
            frame.code.max_pushes as usize,
            frame.code.max_scope_depth,
        )
    };
    let cap = rt.vm_stack.capacity();
    let len = rt.vm_stack.len();
    if cap - len < max_pushes {
        rt.vm_stack.reserve(max_pushes);
    }
    let stack_ptr = rt.vm_stack.as_mut_ptr();
    let cap = rt.vm_stack.capacity();
    let this_ptr = unsafe { &rt.frames.get_unchecked(top).this as *const Value };
    let fast_frames = ensure_fast_frames_ptr(rt);
    let fast_limit = compute_fast_limit(rt);
    let global_ver_ptr = global_version_ptr(rt);
    let mut run = JitRun {
        ctx: JitCtx {
            rt: rt as *mut ScriptRuntime,
            heap: heap_ptr,
            stack_ptr,
            stack_end: unsafe { stack_ptr.add(cap) },
            stack_safe_limit: unsafe { stack_ptr.add(cap.saturating_sub(max_pushes)) },
            sp: unsafe { stack_ptr.add(rt.vm_stack.len()) },
            regs: unsafe { stack_ptr.add(reg_base) },
            this_ptr,
            next_target: std::ptr::null(),
            array_proto: rt.intrinsics.array_prototype.id() as u64,
            string_proto: rt.intrinsics.string_prototype.id() as u64,
            global_version_ptr: global_ver_ptr,
            realm: u32::from(rt.active_realm),
            scope_ptrs: [std::ptr::null_mut(); SCOPE_CACHE_DEPTH],
            scope_lens: [0; SCOPE_CACHE_DEPTH],
            cached_scope_raw: 0,
            steps: rt.steps,
            safepoint_at: *safepoint_at,
            reg_base,
            top,
            frame_floor,
            max_pushes,
            fast_frames,
            iters_ptr: rt.vm_iters.as_mut_ptr(),
            typeof_headers: typeof_headers(),
            fast_depth: 0,
            fast_limit,
            chain_len: rt.vm_chains.len() as u32,
            handler_len: rt.vm_handlers.len() as u32,
            iter_len: rt.vm_iters.len() as u32,
            cached_scope_depth: 0,
            sampling: u8::from(sampling),
            callback_reuse: 0,
        },
        error: None,
        result: None,
        callback_ret: Value::Undefined,
        prev_code: None,
        deep_scope_saves: Vec::new(),
    };
    if max_scope_depth > 0 {
        unsafe { refresh_scope_cache(&mut run.ctx, rt) };
    }
    let entry = jit.entry();
    let unwound = Unwound(rt);
    let status = entry(&mut run, target);
    std::mem::forget(unwound);
    debug_assert_eq!(run.ctx.fast_depth, 0);
    *safepoint_at = run.ctx.safepoint_at;
    rt.steps = run.ctx.steps;
    match status {
        STATUS_FRAME_CHANGED => JitOutcome::FrameChanged,
        STATUS_DONE => JitOutcome::Done(run.result.expect("jit done result")),
        STATUS_ERR => JitOutcome::Error(run.error.expect("jit error")),
        _ => unreachable!("unexpected jit exit status"),
    }
}

// reusable JIT invocation session for native higher-order loops (Array.prototype.map/filter/sort/etc)
pub(super) struct JitCallbackSession<'a> {
    rt: &'a mut ScriptRuntime,
    _heap_guard: super::heap::HeapGuard,
    entry: extern "sysv64-unwind" fn(*mut JitRun, *const u8) -> u32,
    target: *const u8,
    closure: &'a Rc<Closure>,
    callee: Value,
    this: Value,
    reg_count: usize,
    param_count: usize,
    max_pushes: usize,
    max_scope_depth: u8,
    scope_raw: u64,
    mirror_base: usize,
    frame_floor: usize,
    stack_floor: usize,
    handler_floor: usize,
    chain_floor: usize,
    pending_floor: usize,
    iter_floor: usize,
    sampling: bool,
    frame_live: bool,
    warm: bool,
    run: JitRun,
}

impl<'a> JitCallbackSession<'a> {
    pub(super) fn with_session<R>(
        rt: &'a mut ScriptRuntime,
        closure: &'a Rc<Closure>,
        callee: Value,
        receiver: Value,
        expected_calls: usize,
        body: impl FnOnce(&mut JitCallbackSession<'_>) -> Result<R, ScriptError>,
    ) -> Option<Result<R, ScriptError>> {
        let code = &closure.code;
        let foreign = matches!(&callee, Value::Object(object)
            if object.borrow().realm != rt.active_realm);
        if foreign || code.fast_call != 1 {
            return None;
        }
        let marker = 0u8;
        let here = std::hint::black_box(&marker) as *const u8 as usize;
        let heap_guard = super::heap::enter(rt.heap_id);
        let heap_ptr = super::heap::heap_ptr(rt.heap_id);
        let jit = if let Some(cached) = code.jit_code.get_cached() {
            cached?
        } else {
            let bump = (expected_calls.min(JIT_THRESHOLD as usize) as u32).max(1);
            let hits = code.jit_hits.get().saturating_add(bump);
            code.jit_hits.set(hits);
            if expected_calls >= 4 || hits >= JIT_THRESHOLD {
                let compiled = compile(unsafe { &*heap_ptr }, code);
                code.jit_code.set(compiled);
                code.jit_code.get()?
            } else {
                return None;
            }
        };
        if !rt.jit_callback_enter(here) {
            return None;
        }
        let entry = jit.entry();
        let target = jit.target(code.entry);
        let this = if code.uses_lexical_this {
            closure.lexical_this().unwrap_or(Value::Undefined)
        } else if code.strict_or_arrow || !matches!(receiver, Value::Undefined | Value::Null) {
            receiver
        } else {
            rt.global_this_value()
        };
        let reg_count = code.registers as usize;
        let param_count = code.param_slots.len();
        let max_pushes = code.max_pushes as usize;
        let max_scope_depth = code.max_scope_depth;
        let scope_raw = scope_raw(&closure.scope);
        let mirror_base = rt.debugger.mirror.len();
        let frame_floor = rt.frames.len();
        let stack_floor = rt.vm_stack.len();
        let handler_floor = rt.vm_handlers.len();
        let chain_floor = rt.vm_chains.len();
        let pending_floor = rt.vm_pending.len();
        let iter_floor = rt.vm_iters.len();
        let sampling = crate::profile::enabled();
        let safepoint_at = rt.jit_callback_safepoint(sampling);
        let needed_stack = 1 + reg_count + max_pushes;
        if rt.vm_stack.capacity() - stack_floor < needed_stack {
            rt.vm_stack.reserve(needed_stack);
        }
        if rt.frames.capacity() <= frame_floor {
            reserve_frame_slot(&mut rt.frames);
        }
        let fast_frames = ensure_fast_frames_ptr(rt);
        let global_ver_ptr = global_version_ptr(rt);
        let stack_ptr = rt.vm_stack.as_mut_ptr();
        let cap = rt.vm_stack.capacity();
        let mut run = JitRun {
            ctx: JitCtx {
                rt: std::ptr::null_mut(),
                heap: heap_ptr,
                stack_ptr,
                stack_end: unsafe { stack_ptr.add(cap) },
                stack_safe_limit: unsafe { stack_ptr.add(cap.saturating_sub(max_pushes)) },
                sp: unsafe { stack_ptr.add(stack_floor) },
                regs: unsafe { stack_ptr.add(stack_floor + 1) },
                this_ptr: std::ptr::null(),
                next_target: std::ptr::null(),
                array_proto: rt.intrinsics.array_prototype.id() as u64,
                string_proto: rt.intrinsics.string_prototype.id() as u64,
                global_version_ptr: global_ver_ptr,
                realm: u32::from(rt.active_realm),
                scope_ptrs: [std::ptr::null_mut(); SCOPE_CACHE_DEPTH],
                scope_lens: [0; SCOPE_CACHE_DEPTH],
                cached_scope_raw: 0,
                steps: rt.steps,
                safepoint_at,
                reg_base: stack_floor + 1,
                top: frame_floor,
                frame_floor,
                max_pushes,
                fast_frames,
                iters_ptr: rt.vm_iters.as_mut_ptr(),
                typeof_headers: typeof_headers(),
                fast_depth: 0,
                fast_limit: 0,
                chain_len: chain_floor as u32,
                handler_len: handler_floor as u32,
                iter_len: iter_floor as u32,
                cached_scope_depth: 0,
                sampling: u8::from(sampling),
                callback_reuse: 1,
            },
            error: None,
            result: None,
            callback_ret: Value::Undefined,
            prev_code: None,
            deep_scope_saves: Vec::new(),
        };
        if max_scope_depth > 0 && scope_raw != 0 {
            let heap = unsafe { &*heap_ptr };
            let limit = (max_scope_depth as usize).min(SCOPE_CACHE_DEPTH);
            unsafe {
                let mut cur = closure.scope.clone();
                let mut i = 0usize;
                let mut ok = true;
                while i < limit {
                    let Some(sr) = cur.as_ref() else {
                        break;
                    };
                    let Some((ptr, len, parent)) = heap.scope_slots_fast(sr) else {
                        ok = false;
                        break;
                    };
                    *run.ctx.scope_ptrs.get_unchecked_mut(i) = ptr;
                    *run.ctx.scope_lens.get_unchecked_mut(i) = len;
                    cur = parent;
                    i += 1;
                }
                if ok {
                    while i < limit {
                        *run.ctx.scope_ptrs.get_unchecked_mut(i) = std::ptr::null_mut();
                        *run.ctx.scope_lens.get_unchecked_mut(i) = 0;
                        i += 1;
                    }
                    run.ctx.cached_scope_raw = scope_raw;
                    run.ctx.cached_scope_depth = limit as u8;
                }
            }
        }
        let mut session = Self {
            rt,
            _heap_guard: heap_guard,
            entry,
            target,
            closure,
            callee,
            this,
            reg_count,
            param_count,
            max_pushes,
            max_scope_depth,
            scope_raw,
            mirror_base,
            frame_floor,
            stack_floor,
            handler_floor,
            chain_floor,
            pending_floor,
            iter_floor,
            sampling,
            frame_live: false,
            warm: false,
            run,
        };
        session.push_reusable_frame();
        Some(body(&mut session))
    }

    #[inline(always)]
    pub(super) fn param_count(&self) -> usize {
        self.param_count
    }

    #[inline(always)]
    pub(super) fn heap_ptr(&self) -> *const Heap {
        self.run.ctx.heap
    }

    #[cfg_attr(not(debug_assertions), inline)]
    #[cfg_attr(debug_assertions, inline(never))]
    fn push_reusable_frame(&mut self) {
        let needed = 1 + self.reg_count + self.max_pushes;
        if self.rt.vm_stack.capacity() - self.stack_floor < needed {
            self.rt.vm_stack.reserve(needed);
        }
        if self.rt.frames.capacity() <= self.frame_floor {
            reserve_frame_slot(&mut self.rt.frames);
        }
        unsafe {
            let stack_ptr = self.rt.vm_stack.as_mut_ptr();
            let cap = self.rt.vm_stack.capacity();
            stack_ptr.add(self.stack_floor).write(self.callee.clone());
            self.rt.vm_stack.set_len(self.stack_floor + 1);
            let new_len = self.stack_floor + 1 + self.reg_count;
            let frame_slot = self.rt.frames.as_mut_ptr().add(self.frame_floor);
            frame_slot.write(Frame {
                code: self.closure.code.clone(),
                closure: Some(self.closure.clone()),
                pc: self.closure.code.entry,
                reg_base: self.stack_floor + 1,
                stack_base: new_len,
                return_base: self.stack_floor,
                return_target: std::ptr::null(),
                handler_base: self.handler_floor as u32,
                chain_base: self.chain_floor as u32,
                pending_base: self.pending_floor as u32,
                iter_base: self.iter_floor as u32,
                scope: self.closure.scope.clone(),
                this: self.this.clone(),
                function: Value::Undefined,
                scopes: 0,
                escaped_scopes: 0,
                flags: FLAG_USES_REGS | FLAG_CALLEE_ON_STACK | FLAG_CALLBACK_REUSE,
                extra: None,
            });
            self.rt.frames.set_len(self.frame_floor + 1);
            let fast_limit = compute_fast_limit(self.rt);
            let rt_ptr = self.rt as *mut ScriptRuntime;
            let ctx = &mut self.run.ctx;
            ctx.rt = rt_ptr;
            ctx.stack_ptr = stack_ptr;
            ctx.stack_end = stack_ptr.add(cap);
            ctx.stack_safe_limit = stack_ptr.add(cap.saturating_sub(self.max_pushes));
            ctx.regs = stack_ptr.add(self.stack_floor + 1);
            ctx.top = self.frame_floor;
            ctx.reg_base = self.stack_floor + 1;
            ctx.max_pushes = self.max_pushes;
            ctx.this_ptr = &(*frame_slot).this as *const Value;
            ctx.next_target = std::ptr::null();
            ctx.fast_depth = 0;
            ctx.fast_limit = fast_limit;
            ctx.iters_ptr = self.rt.vm_iters.as_mut_ptr();
            ctx.chain_len = self.chain_floor as u32;
            ctx.handler_len = self.handler_floor as u32;
            ctx.iter_len = self.iter_floor as u32;
            ctx.callback_reuse = 1;
        }
        self.frame_live = true;
        self.warm = true;
    }

    #[cfg_attr(not(debug_assertions), inline)]
    #[cfg_attr(debug_assertions, inline(never))]
    fn pop_reusable_frame(&mut self) {
        self.warm = false;
        if self.frame_live {
            self.frame_live = false;
            self.rt.frames.truncate(self.frame_floor);
            // safety: callee at stack_floor is Copy Value::Object; registers were dropped by return
            unsafe { self.rt.vm_stack.set_len(self.stack_floor) };
        }
    }

    #[cold]
    #[inline(never)]
    fn resync_after_external(&mut self) {
        self.warm = false;
        let needed = 1 + self.reg_count + self.max_pushes;
        if self.rt.vm_stack.capacity() - self.stack_floor < needed {
            self.rt.vm_stack.reserve(needed);
        }
        let stack_ptr = self.rt.vm_stack.as_mut_ptr();
        let cap = self.rt.vm_stack.capacity();
        self.run.ctx.stack_ptr = stack_ptr;
        self.run.ctx.stack_end = unsafe { stack_ptr.add(cap) };
        self.run.ctx.stack_safe_limit =
            unsafe { stack_ptr.add(cap.saturating_sub(self.max_pushes)) };
        self.run.ctx.regs = unsafe { stack_ptr.add(self.stack_floor + 1) };
        self.run.ctx.global_version_ptr = global_version_ptr(self.rt);
        self.run.ctx.iters_ptr = self.rt.vm_iters.as_mut_ptr();
        self.run.ctx.chain_len = self.rt.vm_chains.len() as u32;
        self.run.ctx.handler_len = self.rt.vm_handlers.len() as u32;
        self.run.ctx.iter_len = self.rt.vm_iters.len() as u32;
        self.run.ctx.steps = self.rt.steps;
        self.run.ctx.safepoint_at = self.rt.jit_callback_safepoint(self.sampling);
        self.run.ctx.cached_scope_raw = 0;
        self.run.ctx.cached_scope_depth = 0;
    }

    #[cold]
    #[inline(never)]
    pub(super) fn with_runtime<R>(&mut self, f: impl FnOnce(&mut ScriptRuntime) -> R) -> R {
        self.pop_reusable_frame();
        self.rt.steps = self.run.ctx.steps;
        let out = f(self.rt);
        self.resync_after_external();
        out
    }

    #[cold]
    #[inline(never)]
    fn hit_safepoint_cold(&mut self) -> Result<(), ScriptError> {
        self.pop_reusable_frame();
        self.rt.steps = self.run.ctx.steps;
        match self.rt.jit_hit_safepoint(self.sampling) {
            Ok(next) => {
                self.run.ctx.safepoint_at = next;
                self.resync_after_external();
                Ok(())
            }
            Err(err) => {
                self.run.ctx.steps = self.rt.steps;
                Err(err)
            }
        }
    }

    #[cold]
    #[inline(never)]
    fn finish_slow_call(&mut self, status: u32) -> Result<Value, ScriptError> {
        self.frame_live = false;
        self.warm = false;
        self.rt.steps = self.run.ctx.steps;
        if status == STATUS_DONE {
            let res = match self.run.result.take().expect("jit done result") {
                RunResult::Return(value) => Ok(value),
                _ => Err(runtime_error("a plain call cannot suspend")),
            };
            self.resync_after_external();
            return res;
        }
        // clear callback reuse before handing the live frame back to the VM loop
        if let Some(frame) = self.rt.frames.get_mut(self.frame_floor) {
            frame.flags &= !FLAG_CALLBACK_REUSE;
        }
        let err = match status {
            STATUS_FRAME_CHANGED => None,
            STATUS_ERR => Some(self.run.error.take().expect("jit error")),
            _ => unreachable!("unexpected jit exit status"),
        };
        let res = self.rt.jit_callback_finish_slow(
            self.frame_floor,
            self.stack_floor,
            self.handler_floor,
            self.chain_floor,
            self.pending_floor,
            self.iter_floor,
            err,
        );
        self.resync_after_external();
        res
    }

    #[cold]
    #[inline(never)]
    fn prepare_cold(&mut self) -> Result<(), ScriptError> {
        if self.run.ctx.steps >= self.run.ctx.safepoint_at {
            self.hit_safepoint_cold()?;
        }
        if !self.frame_live {
            self.push_reusable_frame();
        }
        let need_bytes = (self.stack_floor + 1 + self.reg_count + self.max_pushes)
            * std::mem::size_of::<Value>();
        if (self.run.ctx.stack_end as usize - self.run.ctx.stack_ptr as usize) < need_bytes {
            self.pop_reusable_frame();
            self.push_reusable_frame();
        }
        self.warm = true;
        Ok(())
    }

    #[inline(always)]
    unsafe fn enter_and_run(&mut self, keep: usize) -> Result<Value, ScriptError> {
        unsafe {
            let regs = self.run.ctx.regs;
            fill_undefined_fast(regs.add(keep), self.reg_count - keep);
            let ctx = &mut self.run.ctx;
            ctx.sp = regs.add(self.reg_count);
            if self.max_scope_depth > 0
                && (self.scope_raw == 0
                    || ctx.cached_scope_raw != self.scope_raw
                    || ctx.cached_scope_depth < self.max_scope_depth)
            {
                let heap = &*ctx.heap;
                fill_scope_cache_fast(
                    ctx,
                    self.rt,
                    heap,
                    &self.closure.scope,
                    self.max_scope_depth,
                );
            }
            let unwound = Unwound(self.rt);
            let status = (self.entry)(&mut self.run, self.target);
            std::mem::forget(unwound);
            debug_assert_eq!(self.run.ctx.fast_depth, 0);
            if status == STATUS_CALLBACK_DONE {
                return Ok(std::mem::replace(
                    &mut self.run.callback_ret,
                    Value::Undefined,
                ));
            }
            self.finish_slow_call(status)
        }
    }

    #[inline(always)]
    fn ensure_ready(&mut self) -> Result<(), ScriptError> {
        // the native loop holds what earlier calls returned, out of sight of the tracer
        self.rt
            .raise_young_floor(unsafe { &*self.run.ctx.heap }.birth_floor());
        if !self.warm || self.run.ctx.steps >= self.run.ctx.safepoint_at {
            self.prepare_cold()?;
        }
        Ok(())
    }

    #[inline(always)]
    pub(super) fn call0(&mut self) -> Result<Value, ScriptError> {
        self.ensure_ready()?;
        unsafe { self.enter_and_run(0) }
    }

    #[inline(always)]
    pub(super) fn call1(&mut self, a0: Value) -> Result<Value, ScriptError> {
        self.ensure_ready()?;
        unsafe {
            let keep = self.param_count.min(1);
            if keep == 1 {
                self.run.ctx.regs.write(a0);
            } else {
                a0.fast_drop();
            }
            self.enter_and_run(keep)
        }
    }

    #[inline(always)]
    pub(super) fn call2(&mut self, a0: Value, a1: Value) -> Result<Value, ScriptError> {
        self.ensure_ready()?;
        unsafe {
            let keep = self.param_count.min(2);
            let args = self.run.ctx.regs;
            if keep >= 1 {
                args.write(a0);
            } else {
                a0.fast_drop();
            }
            if keep >= 2 {
                args.add(1).write(a1);
            } else {
                a1.fast_drop();
            }
            self.enter_and_run(keep)
        }
    }

    #[inline(always)]
    pub(super) fn call3(&mut self, a0: Value, a1: Value, a2: Value) -> Result<Value, ScriptError> {
        self.ensure_ready()?;
        unsafe {
            let keep = self.param_count.min(3);
            let args = self.run.ctx.regs;
            if keep >= 1 {
                args.write(a0);
            } else {
                a0.fast_drop();
            }
            if keep >= 2 {
                args.add(1).write(a1);
            } else {
                a1.fast_drop();
            }
            if keep >= 3 {
                args.add(2).write(a2);
            } else {
                a2.fast_drop();
            }
            self.enter_and_run(keep)
        }
    }

    #[inline(always)]
    pub(super) fn call4(
        &mut self,
        a0: Value,
        a1: Value,
        a2: Value,
        a3: Value,
    ) -> Result<Value, ScriptError> {
        self.ensure_ready()?;
        unsafe {
            let keep = self.param_count.min(4);
            let args = self.run.ctx.regs;
            if keep >= 1 {
                args.write(a0);
            } else {
                a0.fast_drop();
            }
            if keep >= 2 {
                args.add(1).write(a1);
            } else {
                a1.fast_drop();
            }
            if keep >= 3 {
                args.add(2).write(a2);
            } else {
                a2.fast_drop();
            }
            if keep >= 4 {
                args.add(3).write(a3);
            } else {
                a3.fast_drop();
            }
            self.enter_and_run(keep)
        }
    }
}

impl Drop for JitCallbackSession<'_> {
    fn drop(&mut self) {
        self.pop_reusable_frame();
        self.rt.steps = self.run.ctx.steps;
        self.rt.jit_callback_exit(self.mirror_base);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_js(source: &str) -> Result<String, ScriptError> {
        let document = crate::dom::Document::parse("<p id='out'></p>").expect("doc");
        let document = Rc::new(RefCell::new(document));
        let mut rt = ScriptRuntime::new(document.clone());
        rt.execute(source)?;
        let out = document.borrow().find_element_by_id("out").unwrap();
        Ok(document
            .borrow()
            .element_text_content(out)
            .unwrap_or_default())
    }

    #[test]
    fn jit_handles_hot_loops_bitwise_strings_and_polymorphic_ics() {
        let out = run_js(
            r#"
            function hotArith(n) {
                let s = 0;
                for (let i = 0; i < n; i++) {
                    s += ((i * 3) ^ (i >>> 1)) - ((i & 7) << 2);
                }
                return s;
            }
            function hotStr(a, b) {
                const c = a + "-" + b;
                const t = `${a}:${b}:${c.length}`;
                return (c === a + "-" + b) ? t : "bad";
            }
            const proto = { tag: "P", mul(x) { return x * 2; } };
            function makeA(v) { const o = Object.create(proto); o.x = v; return o; }
            function makeB(v) { const o = Object.create(proto); o.y = 1; o.x = v; return o; }
            function readPoly(o) {
                return o.x + (o.missing === undefined ? 1 : 0) + o.mul(3) + (o.tag === "P" ? 10 : 0);
            }
            let acc = 0;
            for (let i = 0; i < 40; i++) {
                acc += hotArith(20);
                const o = (i & 1) ? makeB(i) : makeA(i);
                acc += readPoly(o);
                if (hotStr("abc", String(i)) !== "abc:" + i + ":" + (4 + String(i).length)) {
                    throw new Error("str mismatch");
                }
            }
            document.getElementById("out").textContent = String(acc);
            "#,
        )
        .expect("jit script");
        let expected: i64 = (0..40)
            .map(|i| {
                let arith: i64 = (0..20).map(|j| ((j * 3) ^ (j >> 1)) - ((j & 7) << 2)).sum();
                arith + i + 1 + 6 + 10
            })
            .sum();
        assert_eq!(out, expected.to_string());
    }

    #[test]
    fn jit_reads_code_units_and_points_of_non_ascii_strings() {
        let out = run_js(
            r#"
            function reads(s) {
                const r = [];
                for (let i = -1; i <= s.length; i++) r.push(s.charCodeAt(i), s.codePointAt(i));
                return r.join();
            }
            const long = "a\u00e9\u{1f600}" + "x".repeat(70), short = "\u00e9\u{1f600}";
            const first = [reads(long), reads(short)];
            let same = true;
            for (let i = 0; i < 200; i++) same = same && reads(long) === first[0] && reads(short) === first[1];
            document.getElementById("out").textContent = same + " " + first[0].split(",").slice(0, 12).join() + " " + first[1];
            "#,
        )
        .expect("jit script");
        assert_eq!(
            out,
            "true NaN,,97,97,233,233,55357,128512,56832,56832,120,120 NaN,,233,233,55357,128512,56832,56832,NaN,"
        );
    }

    #[test]
    fn jit_handles_closures_block_scopes_bound_calls_and_try_finally() {
        let out = run_js(
            r#"
            function outer(base) {
                let fns = [];
                for (let i = 0; i < 30; i++) {
                    let captured = base + i;
                    fns.push(() => {
                        try {
                            if (i === 5) return captured * 10;
                            return captured;
                        } finally {
                            captured += 1;
                        }
                    });
                }
                let sum = 0;
                for (const f of fns) sum += f();
                return sum;
            }
            function add(a, b, c) { return this.k + a + b + c; }
            const bound = add.bind({ k: 100 }, 10);
            let total = 0;
            for (let r = 0; r < 25; r++) {
                total += outer(r) + bound(r, 2);
            }
            document.getElementById("out").textContent = String(total);
            "#,
        )
        .expect("jit closures");
        let expected: i64 = (0..25)
            .map(|r| {
                let outer_sum: i64 = (0..30)
                    .map(|i| if i == 5 { (r + i) * 10 } else { r + i })
                    .sum();
                outer_sum + 100 + 10 + r + 2
            })
            .sum();
        assert_eq!(out, expected.to_string());
    }

    #[test]
    fn jit_enforces_stack_limit_and_regex_repeat_split() {
        let out = run_js(
            r#"
            function rec(n) { return rec(n + 1); }
            let caught = "";
            try { rec(0); } catch (e) { caught = e.name; }
            const parts = "  alpha   beta\t\ngamma  ".split(/\s+/).join("|");
            const lim = "a   b   c".split(/\s+/, 2).join("|");
            const empty = "".split(/\s+/).length;
            document.getElementById("out").textContent = caught + ":" + parts + ":" + lim + ":" + empty;
            "#,
        )
        .expect("jit stack and split");
        assert_eq!(out, "RangeError:|alpha|beta|gamma|:a|b:1");
    }

    #[test]
    fn jit_preserves_this_slot_and_bound_getters() {
        let out = run_js(
            r#"
            class Q {
                constructor(e) {
                    this.anchor = e;
                }
                getA() {
                    return (() => this.anchor)();
                }
            }
            let sum = 0;
            for (let i = 0; i < 50; i++) {
                const v = new Q(i).getA();
                if (v !== i) throw new Error(i + ":" + v);
                sum += v;
            }
            // exercise InitArgumentsSlot, InitNewTargetSlot, and InitHomeSlot under JIT
            function argCapture() {
                return (() => arguments.length + arguments[0])();
            }
            function NewTargetBox(x) {
                this.ok = (() => new.target === NewTargetBox ? x : -1)();
            }
            const superBase = { tag() { return 5; } };
            const superChild = {
                __proto__: superBase,
                read() {
                    return (() => super.tag())();
                }
            };
            let initSum = 0;
            for (let i = 0; i < 30; i++) {
                initSum += argCapture(i, 9) + new NewTargetBox(i).ok + superChild.read();
            }
            class Boxed {
                constructor(n) {
                    this.n = n;
                    this.read = () => this.n;
                }
                nested(a, b) {
                    const f = () => () => this.n + a + b;
                    return f()();
                }
                withEval(k) {
                    eval("");
                    return (() => this.n + k)();
                }
            }
            let dsum = 0;
            for (let i = 0; i < 30; i++) {
                const b = new Boxed(i);
                dsum += b.read() + b.nested(1, 2) + b.withEval(1);
            }
            function readBound(bias) {
                return this.base + bias;
            }
            function readBound0() {
                return this.base;
            }
            const ctx = { base: 7 };
            const b0 = readBound0.bind(ctx);
            const host = {};
            Object.defineProperty(host, "v", { get: readBound.bind(ctx, 3) });
            Object.defineProperty(host, "s", { get: String.prototype.toUpperCase.bind("ok") });
            function readHost(o) {
                return o.v + (o.s === "OK" ? 1 : 0) + b0();
            }
            let gsum = 0;
            for (let i = 0; i < 40; i++) {
                gsum += readHost(host) + host.v;
            }
            // exercise 4-shape polymorphic ICs, Array/String method ICs, and ASCII char-class splits
            function read4(o) { return o.k; }
            const shapes = [
                { k: 1 },
                { a: 0, k: 2 },
                { a: 0, b: 0, k: 3 },
                { a: 0, b: 0, c: 0, k: 4 },
            ];
            let psum = 0;
            function splitLast(p) { return p.split(/[\\/]/).pop(); }
            function splitCollapse(p) { return p.split(/[\\/]+/).join("|"); }
            for (let i = 0; i < 40; i++) {
                psum += read4(shapes[i & 3]);
                if (splitLast("C:\\Users\\demo/app.exe") !== "app.exe") throw new Error("split");
                if (splitCollapse("a///b\\\\c") !== "a|b|c") throw new Error("split+");
            }
            document.getElementById("out").textContent =
                sum + ":" + initSum + ":" + dsum + ":" + gsum + ":" + psum;
            "#,
        )
        .expect("jit this slot and bound getters");
        let sum: i64 = (0..50).sum();
        let init_sum: i64 = (0..30).map(|i| (2 + i) + i + 5).sum();
        let dsum: i64 = (0..30).map(|i| i + (i + 3) + (i + 1)).sum();
        let gsum: i64 = 40 * ((10 + 1 + 7) + 10);
        let psum: i64 = (0..40).map(|i| (i & 3) + 1).sum();
        assert_eq!(out, format!("{sum}:{init_sum}:{dsum}:{gsum}:{psum}"));
    }

    #[test]
    fn jit_pool_shares_wx_slabs_across_many_functions() {
        let document = crate::dom::Document::parse("<p id='out'></p>").expect("doc");
        let document = Rc::new(RefCell::new(document));
        let mut rt = ScriptRuntime::new(document.clone());
        let mut src = String::from("let acc = 0;\n");
        for i in 0..24 {
            src.push_str(&format!("function f{i}(x) {{ return x + {i}; }}\n"));
        }
        src.push_str("for (let r = 0; r < 24; r++) {");
        for i in 0..24 {
            src.push_str(&format!(" acc += f{i}(r);"));
        }
        src.push_str(" }\ndocument.getElementById('out').textContent = String(acc);");
        rt.execute(&src).expect("pool script");
        let slabs =
            unsafe { (*(*super::super::heap::heap_ptr(rt.heap_id)).jit_pool_ptr()).slab_count() };
        assert_eq!(
            slabs, 1,
            "24 small functions should share one 64 KiB W^X slab"
        );
        let out = document.borrow().find_element_by_id("out").unwrap();
        let text = document.borrow().element_text_content(out).unwrap();
        let expected: i64 = (0..24).flat_map(|r| (0..24).map(move |i| r + i)).sum();
        assert_eq!(text, expected.to_string());
    }

    #[test]
    fn jit_uses_regs_with_grandparent_capturing_closures() {
        let out = run_js(
            r#"
            function makeSuite(seed) {
                let factor = seed;
                function scale(v) { return v * factor; }
                function middle(a, b) {
                    const pick = o => scale(o.v);
                    const bump = o => o.v + 1;
                    return pick(a) + bump(b);
                }
                function mutateThroughNested(x) {
                    const run = () => () => { factor += 1; return scale(x); };
                    return run()();
                }
                function realCapture(k) {
                    let local = k * 2;
                    const read = () => local + factor;
                    local += 3;
                    return read();
                }
                let total = 0;
                for (let i = 0; i < 40; i++) {
                    total += middle({ v: i }, { v: i + 1 }) + realCapture(i);
                }
                total += mutateThroughNested(5);
                return total;
            }
            document.getElementById("out").textContent = String(makeSuite(3));
            "#,
        )
        .expect("grandparent capture script");
        let mut expected: i64 = 0;
        let factor = 3i64;
        for i in 0..40i64 {
            expected += (i * factor + (i + 1 + 1)) + ((i * 2 + 3) + factor);
        }
        expected += 5 * (factor + 1);
        assert_eq!(out, expected.to_string());

        // confirm the middle function kept uses_regs = true despite its child capturing x
        let src = "function outer() { let x = 1; function mid(a) { const f = y => x + y; return f(a); } return mid; }";
        let parsed = super::super::parser::parse_script(src).expect("parse");
        let compiled = super::super::compiler::Compiler::new(src)
            .compile_script(&parsed)
            .expect("compile");
        let outer = &compiled.children[0];
        let mid = &outer.children[0];
        assert!(mid.uses_regs, "mid should stay register-only");
        assert_eq!(mid.fast_call, 1);

        // confirm `split(/[\\/]/).pop()` actually fused into Op::SplitRegexPop
        let split_src = "function leaf(e) { return e.split(/[\\\\/]/).pop(); }";
        let split_parsed = super::super::parser::parse_script(split_src).expect("parse");
        let split_compiled = super::super::compiler::Compiler::new(split_src)
            .compile_script(&split_parsed)
            .expect("compile");
        assert!(
            split_compiled.children[0]
                .ops
                .iter()
                .any(|op| matches!(op, Op::SplitRegexPop { .. })),
            "e.split(/[\\\\/]/).pop() should fuse into Op::SplitRegexPop"
        );
    }

    #[test]
    fn jit_split_regex_pop_fast_path_and_fallbacks() {
        {
            let doc = Rc::new(RefCell::new(
                crate::dom::Document::parse("<p id='out'></p>").expect("doc"),
            ));
            let rt = ScriptRuntime::new(doc);
            let _guard = super::super::heap::enter(rt.heap_id);
            let heap = unsafe { &*super::super::heap::heap_ptr(rt.heap_id) };
            let intr = &rt.intrinsics;
            assert!(
                intr.string_prototype.borrow().string_split_intact_fast(
                    heap,
                    intr.string_proto_shape,
                    intr.string_split_slot,
                    intr.string_split_fn,
                ),
                "string_split_intact_fast should hit on unmodified prototype"
            );
            assert!(
                intr.regexp_prototype.borrow().regexp_split_intact_fast(
                    heap,
                    intr.regexp_proto_shape,
                    intr.regexp_split_slot,
                    intr.regexp_split_fn,
                ),
                "regexp_split_intact_fast should hit on unmodified prototype"
            );
            assert!(
                intr.array_prototype.borrow().array_pop_intact_fast(
                    heap,
                    intr.array_proto_shape,
                    intr.array_pop_slot,
                    intr.array_pop_fn,
                ),
                "array_pop_intact_fast should hit on unmodified prototype"
            );
        }
        let out = run_js(
            r#"
            function leaf1(s) { return s.split(/[\\/]/).pop(); }
            function leaf2(s) { return s.split(/[\\/]+/).pop(); }
            let checks = 0;
            for (let i = 0; i < 40; i++) {
                if (leaf1("C:\\Users\\demo/app.exe") !== "app.exe") throw new Error("p1");
                if (leaf1("plain") !== "plain") throw new Error("p2");
                if (leaf1("") !== "") throw new Error("p3");
                if (leaf1("a/b/") !== "") throw new Error("p4");
                if (leaf2("a///b\\\\c") !== "c") throw new Error("p5");
                if (leaf2("///") !== "") throw new Error("p6");
                if (leaf1("caf\u00e9/na\u00efve") !== "na\u00efve") throw new Error("unicode");
                if (leaf1({ split() { return ["a", "obj"]; } }) !== "obj") throw new Error("obj");
                checks++;
            }
            let threw = "";
            try { leaf1(null); } catch (e) { threw = e.name; }

            const origPop = Array.prototype.pop;
            Array.prototype.pop = function() { return "pop:" + this.length; };
            const rPop = leaf1("a/b/c");
            Array.prototype.pop = origPop;

            const origSplit = String.prototype.split;
            String.prototype.split = function() { return ["s", "custom"]; };
            const rSplit = leaf1("a/b/c");
            String.prototype.split = origSplit;

            const origSym = RegExp.prototype[Symbol.split];
            RegExp.prototype[Symbol.split] = function() { return ["sym", "ok"]; };
            const rSym = leaf1("a/b/c");
            RegExp.prototype[Symbol.split] = origSym;

            const rAfter = leaf1("x/y/z");
            document.getElementById("out").textContent =
                [checks, threw, rPop, rSplit, rSym, rAfter].join("|");
            "#,
        )
        .expect("split regex pop");
        assert_eq!(out, "40|TypeError|pop:3|custom|ok|z");
    }

    #[test]
    fn methods_of_strings_and_arrays_stay_quick_and_true_once_a_page_adds_many() {
        let document = crate::dom::Document::parse("<p id='out'></p>").expect("doc");
        let document = Rc::new(RefCell::new(document));
        let mut rt = ScriptRuntime::new(document.clone());
        rt.execute(
            r#"
            for (let i = 0; i < 90; i++) {
                const added = { value: () => i, configurable: true, writable: true };
                Object.defineProperty(String.prototype, "added" + i, added);
                Object.defineProperty(Array.prototype, "added" + i, added);
            }
            const seen = [];
            function read(text, list) { return text.charAt(1) + text.length + list.at(0) + list.length + text.added70(); }
            function hot() {
                let last = "";
                for (let i = 0; i < 300; i++) last = read("abc", [7, 8]);
                seen.push(last);
            }
            hot();
            const { charAt } = String.prototype;
            const { at } = Array.prototype;
            String.prototype.charAt = () => "x";
            hot();
            Array.prototype.at = () => "y";
            hot();
            String.prototype.later = 1;
            delete String.prototype.added3;
            Array.prototype.later = 1;
            delete Array.prototype.added3;
            hot();
            Object.defineProperty(String.prototype, "charAt", { get() { return () => "g" + this.length; }, configurable: true });
            hot();
            delete Array.prototype.at;
            try { hot(); } catch (error) { seen.push(error.name); }
            Array.prototype.at = at;
            Object.defineProperty(String.prototype, "charAt", { value: charAt, configurable: true, writable: true });
            hot();
            seen.push(typeof "abc".nothing, "abc"[1], typeof "abc"[5], "".length);
            document.getElementById("out").textContent = seen.join("|");
            "#,
        )
        .expect("script");
        let out = document.borrow().find_element_by_id("out").unwrap();
        assert_eq!(
            document.borrow().element_text_content(out).unwrap(),
            "b37270|x37270|x3y270|x3y270|g33y270|TypeError|b37270|undefined|b|undefined|0"
        );
        for prototype in [
            &rt.intrinsics.string_prototype,
            &rt.intrinsics.array_prototype,
        ] {
            assert_ne!(
                prototype.borrow().shape_id(),
                0,
                "compiled code can go by it"
            );
        }
    }

    #[test]
    fn jit_direct_getters_length_ics_and_array_callbacks() {
        let out = run_js(
            r#"
            const proto = {
                get regGet() { return this.x * 2; },
                get scopeGet() {
                    if (this.x >= 0) { let b = 1; return this.x + b; }
                    return 0;
                },
                get fnGet() { return k => this.x + k; }
            };
            function make(x) {
                const o = Object.create(proto);
                o.x = x;
                Object.defineProperty(o, "own", { get() { return this.x + 10; } });
                return o;
            }
            function readGetters(o) {
                let local = o;
                const keep = () => local;
                return o.regGet + o.scopeGet + o.own + o.fnGet(5) + local.regGet + (keep() === o ? 0 : 1);
            }
            function readLengths(a, s) {
                a.push(s.length);
                const popped = a.pop();
                return a.length + popped + (Array.isArray(a) ? 1 : 0) + (Array.isArray(s) ? 10 : 0);
            }
            let sum = 0;
            const arr = [1, 2, 3];
            for (let i = 0; i < 40; i++) {
                const o = make(i);
                sum += readGetters(o) + readLengths(arr, i & 1 ? "a\u{1F600}b" : "abcd");
            }
            const emptyMap = [].map(x => x + 1).length;
            const emptySome = [].some(() => true);
            const emptyEvery = [].every(() => false);
            const shrink = [1, 2, 3, 4];
            const seen = [];
            shrink.forEach(v => { seen.push(v); shrink.pop(); });
            const reduced = [10, 20, 30].reduce((a, b) => a + b, 0);
            document.getElementById("out").textContent =
                [sum, emptyMap, emptySome, emptyEvery, seen.join(","), reduced].join("|");
            "#,
        )
        .expect("getters, lengths, callbacks");
        let expected_sum: i64 = (0..40)
            .map(|i| (2 * i + (i + 1) + (i + 10) + (i + 5) + 2 * i) + (3 + 4 + 1))
            .sum();
        assert_eq!(out, format!("{expected_sum}|0|false|true|1,2|60"));
    }

    #[test]
    fn jit_scope_cache_and_this_ptr_across_nested_calls() {
        let out = run_js(
            r#"
            function makeEnv(base) {
                let outerVal = base;
                function scopedLeaf(x) {
                    let y = x + 1;
                    const c = () => y;
                    return c() + outerVal;
                }
                function earlyReturn(flag, x) {
                    let local = x + 2;
                    const keep = () => local;
                    if (flag) {
                        let inner = keep() + outerVal;
                        return inner;
                    }
                    return outerVal;
                }
                function withBlockClobber(otherFn, k) {
                    let sum = 0;
                    if (k >= 0) {
                        let blk = k * 3;
                        const readBlk = () => blk;
                        sum += otherFn(k) + readBlk() + outerVal;
                    }
                    // outerVal read after PopScope must still hit the refreshed scope chain
                    sum += outerVal + scopedLeaf(k) + earlyReturn(k % 2 === 0, k);
                    return sum;
                }
                return { scopedLeaf, withBlockClobber };
            }
            const envA = makeEnv(100);
            const envB = makeEnv(200);
            let total = 0;
            for (let i = 0; i < 40; i++) {
                total += envA.withBlockClobber(envB.scopedLeaf, i);
            }
            // exercise this_ptr across deep recursion that reallocates rt.frames
            const box = {
                tag: 7,
                walk(n) {
                    if (n === 0) return this.tag;
                    return this.tag + this.walk(n - 1);
                },
            };
            const boxB = { tag: 3, walk: box.walk };
            const boundWalk = box.walk.bind(boxB);
            let deep = 0;
            for (let i = 0; i < 20; i++) {
                deep += box.walk(80) + boundWalk(40);
            }
            document.getElementById("out").textContent = total + "|" + deep;
            "#,
        )
        .expect("scope cache and this_ptr");
        let expected_total: i64 = (0..40i64)
            .map(|i| {
                let other = (i + 1) + 200;
                let blk = i * 3;
                let leaf = (i + 1) + 100;
                let early = if i % 2 == 0 { (i + 2) + 100 } else { 100 };
                other + blk + 100 + 100 + leaf + early
            })
            .sum();
        let expected_deep: i64 = 20 * (81 * 7 + 41 * 3);
        assert_eq!(out, format!("{expected_total}|{expected_deep}"));
    }

    #[test]
    fn jit_hoists_non_capturing_blocks_and_lexical_this_arrows() {
        // verify a SolidJS-like signal getter with blocks and a cold `() => ge(this)` stays register-only
        let se_src = r#"
            function mod() {
                let g = 0, h = 0;
                function ge(x) { return x.v; }
                function P(fn) { return fn(); }
                function se() {
                    let e = g;
                    if (this.flag) {
                        let e = g;
                        g = 1;
                        let r = P(() => ge(this));
                        g = e;
                        return r;
                    }
                    if (h) {
                        let e = this.obs;
                        if (e) { let t = e.length; return t; }
                    }
                    return this.v;
                }
                return se;
            }
        "#;
        let parsed = super::super::parser::parse_script(se_src).expect("parse se");
        let compiled = super::super::compiler::Compiler::new(se_src)
            .compile_script(&parsed)
            .expect("compile se");
        let mod_code = &compiled.children[0];
        let se_code = mod_code
            .children
            .iter()
            .find(|c| &*c.name == "se")
            .expect("se code");
        assert!(se_code.uses_regs, "se should stay register-only");
        assert_eq!(se_code.fast_call, 1);
        assert_eq!(se_code.max_scope_depth, 1);

        // derived constructors must keep this_slot rather than capturing pre-super lexical this
        let derived_src = "class B {} class D extends B { constructor() { const f = () => this; super(); return f; } }";
        let derived_parsed =
            super::super::parser::parse_script(derived_src).expect("parse derived");
        let derived_compiled = super::super::compiler::Compiler::new(derived_src)
            .compile_script(&derived_parsed)
            .expect("compile derived");
        let derived_ctor = &derived_compiled.classes[1].constructor;
        assert!(
            !derived_ctor.children[0].uses_lexical_this,
            "arrow inside derived constructor must not use lexical_this"
        );

        let out = run_js(
            r#"
            function makeSignal() {
                let ran = 0;
                function ge(x) { ran++; return x.v * 10; }
                function P(fn) { return fn(); }
                function se() {
                    let e = ran;
                    if (this.flag) {
                        let e = ran;
                        let r = P(() => ge(this));
                        ran = e + 1;
                        return r;
                    }
                    if (this.v > 0) {
                        let t = this.v + 1;
                        return t + e * 0;
                    }
                    return this.v;
                }
                const objA = { flag: false, v: 5 };
                const objB = { flag: true, v: 7 };
                const readA = se.bind(objA);
                const readB = se.bind(objB);
                let total = 0;
                for (let i = 0; i < 40; i++) {
                    total += readA() + (i === 35 ? readB() : 0);
                }
                // arrow bound to lexical this ignores call/bind receiver and works as getter
                const holder = {
                    tag: 99,
                    makeArrow() { return () => () => this.tag; },
                    makeEvalArrow() { return () => eval("this.tag"); },
                };
                const arr = holder.makeArrow();
                const inner = arr.call({ tag: 1 });
                const gObj = {};
                Object.defineProperty(gObj, "k", { get: inner });
                const evalRes = holder.makeEvalArrow().call({ tag: 2 });

                // non-derived constructor arrows capture lexical this cleanly
                class Box {
                    constructor(x) {
                        this.x = x + 3;
                        const getX = () => this.x;
                        this.captured = getX();
                    }
                }
                let subSum = 0;
                for (let i = 0; i < 30; i++) subSum += new Box(i).captured;

                // exercise fast string methods and template concat (including -0 and >256 bytes)
                const longStr = "x".repeat(300);
                let strScore = 0;
                for (let i = 0; i < 40; i++) {
                    const a = "AppName";
                    const b = "appname";
                    if (a.toLowerCase() !== b) throw new Error("lower");
                    if (b.toLowerCase() !== b) throw new Error("lower2");
                    if (!b.includes("name") || b.includes("zzz")) throw new Error("inc");
                    if (a.localeCompare("Beta") >= 0) throw new Error("loc");
                    const t1 = `${-0}:${i}:${1.5}:${true}:${null}:${undefined}`;
                    if (t1 !== "0:" + i + ":1.5:true:null:undefined") throw new Error("t1");
                    const t2 = `p:${longStr}:${i}`;
                    if (t2.length !== 303 + String(i).length) throw new Error("t2");
                    strScore++;
                }
                return [total, ran, inner.call({ tag: 0 }), gObj.k, evalRes, subSum, strScore].join("|");
            }
            document.getElementById("out").textContent = makeSignal();
            "#,
        )
        .expect("hoist and lexical this");
        let expected_sub: i64 = (0..30).map(|i| i + 3).sum();
        assert_eq!(out, format!("{}|1|99|99|99|{expected_sub}|40", 40 * 6 + 70));
    }

    #[test]
    fn jit_callback_session_array_methods_edges_and_exceptions() {
        let out = run_js(
            r#"
            const nums = [5, 1, 8, 3, 2, 9, 4, 7, 6, 0];
            let factor = 3;
            const mapped = nums.map(x => x * factor);
            const filtered = mapped.filter((v, i) => v >= 12 && i % 2 === 0);
            const sum = filtered.reduce((acc, v, i, arr) => acc + v + i + arr.length, 0);
            const right = [1, 2, 3, 4, 5].reduceRight((a, b) => a * 10 + b);
            let fe = 0;
            nums.forEach(function(v, i) { fe += v + i + this.bias; }, { bias: 2 });
            const has8 = nums.some(x => x === 8);
            const allPos = nums.every(x => x >= 0);
            const found = nums.find(x => x > 6);
            const foundIdx = nums.findIndex(x => x > 6);

            // sort and toSorted with JIT comparator and valueOf fallback
            const sorted = nums.slice().sort((a, b) => a - b);
            const toSortedObj = [3, 1, 2, 5, 4].toSorted((a, b) => ({ valueOf() { return b - a; } }));

            // in-callback try/catch recovery
            const safe = [1, 2, 3, 4, 5, 6].map(x => {
                try {
                    if (x % 2 === 0) throw x * 10;
                    return x;
                } catch (e) {
                    return e + 1;
                }
            });

            // uncaught throw cleans stack/frame floors cleanly
            let caught = "";
            try {
                [1, 2, 3, 4, 5, 6].forEach(x => {
                    if (x === 4) throw new Error("boom4");
                });
            } catch (e) {
                caught = e.message;
            }

            // nested array callbacks inside JIT loop
            const nested = [1, 2, 3, 4, 5].map(x =>
                [10, 20, 30, 40].filter(y => y >= x * 8).reduce((a, b) => a + b, x)
            );

            // sparse hole getter + shrinking mid-iteration
            const sparse = [1, , 3, 4, 5];
            let getterHits = 0;
            Object.defineProperty(sparse, 1, {
                get() { getterHits++; return 20; },
                enumerable: true,
                configurable: true,
            });
            const sparseMapped = sparse.map(x => x + 1);
            const shrink = [10, 20, 30, 40, 50];
            const shrunkSeen = [];
            shrink.forEach(x => { shrunkSeen.push(x); if (shrink.length > 3) shrink.pop(); });

            // callback calling uncompiled callee (STATUS_FRAME_CHANGED)
            function coldHelper(v) { return v + 100; }
            const mixed = [1, 2, 3, 4, 5].map(x => (x === 3 ? coldHelper(x) : x));

            document.getElementById("out").textContent = [
                sum,
                right,
                fe,
                has8,
                allPos,
                found,
                foundIdx,
                sorted.join(","),
                toSortedObj.join(","),
                safe.join(","),
                caught,
                nested.join(","),
                sparseMapped.join(","),
                getterHits,
                shrunkSeen.join(","),
                mixed.join(","),
            ].join("|");
            "#,
        )
        .expect("jit callback session");
        // mapped = [15, 3, 24, 9, 6, 27, 12, 21, 18, 0]
        // filtered (v >= 12 && even i): i=0(15), i=2(24), i=6(12), i=8(18) -> [15, 24, 12, 18] (len 4)
        // sum = (15+0+4) + (24+1+4) + (12+2+4) + (18+3+4) = 19 + 29 + 18 + 25 = 91
        // fe = sum(0..10)*2 + 10*2 = 90 + 20 = 110
        assert_eq!(
            out,
            "91|54321|110|true|true|8|2|0,1,2,3,4,5,6,7,8,9|5,4,3,2,1|1,21,3,41,5,61|boom4|101,92,73,44,45|2,21,4,5,6|1|10,20,30|1,2,103,4,5"
        );
    }

    #[test]
    fn jit_inline_empty_array_collections_and_deep_scopes() {
        let out = run_js(
            r#"
            function makeDeep(a) {
                let b = a + 1;
                return function mid(c) {
                    let d = c + 2;
                    return function inner(e) {
                        let f = e + 3;
                        const read = () => a + b + c + d + e + f;
                        return [1, 2, 3, 4].reduce((acc, x) => acc + x + a + b + d + f, read());
                    };
                };
            }
            const deepFn = makeDeep(1)(10);
            let deepSum = 0;
            const m = new Map();
            const s = new Set();
            let emptyScore = 0;
            for (let i = 0; i < 40; i++) {
                deepSum += deepFn(i);
                m.set("k" + i, i * 2);
                s.add(i);
                if (m.has("k" + i) && m.get("k" + i) === i * 2 && s.has(i)) emptyScore++;
                if (i % 2 === 0) {
                    if (!m.delete("k" + i) || !s.delete(i)) throw new Error("del");
                }
                const empty = [];
                if (empty.map(x => x).length !== 0) throw new Error("emap");
                if (empty.filter(x => x).length !== 0) throw new Error("efilt");
                if (empty.some(() => true) !== false) throw new Error("esome");
                if (empty.every(() => false) !== true) throw new Error("eevery");
                if (empty.find(() => true) !== undefined) throw new Error("efind");
                if (empty.findIndex(() => true) !== -1) throw new Error("efidx");
                empty.forEach(() => { throw new Error("efe"); });
            }
            const sizesBefore = m.size + ":" + s.size;
            m.clear();
            s.clear();
            const sizesAfter = m.size + ":" + s.size;
            let badEmptyThrew = false;
            try { [].map(123); } catch (e) { badEmptyThrew = e instanceof TypeError; }
            document.getElementById("out").textContent =
                [deepSum, emptyScore, sizesBefore, sizesAfter, badEmptyThrew].join("|");
            "#,
        )
        .expect("inline empty array, collections, deep scopes");
        // a=1, b=2, c=10, d=12, f=i+3
        // read() = 1+2+10+12+i+(i+3) = 28 + 2*i
        // reduce adds sum(1..=4)=10 + 4*(1+2+12+i+3) = 10 + 4*(18+i) = 82 + 4*i
        // per i: 110 + 6*i; sum over 0..40 = 40*110 + 6*780 = 4400 + 4680 = 9080
        assert_eq!(out, "9080|40|20:20|0:0|true");
    }

    #[test]
    fn jit_const_and_short_string_eq_template_concat1_and_reusable_callbacks() {
        let out = run_js(
            r#"
            const cases = [
                "", "a", "ab", "abc", "abcd", "block", "online", "abcdefg",
                "outbound", "permanent", "0123456789ab", "0123456789abcdef",
                "0123456789abcdefg", "abcdefghijklmnopqrstuvwxyz0123456789"
            ];
            function checkConst(s) {
                let hits = 0;
                if (s === ``) hits += 1;
                if (s === `a`) hits += 2;
                if (s === `ab`) hits += 4;
                if (s === `abc`) hits += 8;
                if (s === `abcd`) hits += 16;
                if (s === `block`) hits += 32;
                if (s === `online`) hits += 64;
                if (s === `abcdefg`) hits += 128;
                if (s === `outbound`) hits += 256;
                if (s === `permanent`) hits += 512;
                if (s === `0123456789ab`) hits += 1024;
                if (s === `0123456789abcdef`) hits += 2048;
                if (s === `0123456789abcdefg`) hits += 4096;
                if (s === `abcdefghijklmnopqrstuvwxyz0123456789`) hits += 8192;
                const notBlock = s !== `block`;
                return hits + (notBlock ? 0 : 100000);
            }
            function checkDyn(a, b) {
                return (a === b ? 1 : 0) + (a !== b ? 10 : 0);
            }
            let mask = 0;
            let dynOk = 0;
            let tplOk = 0;
            for (let round = 0; round < 30; round++) {
                mask = 0;
                for (let i = 0; i < cases.length; i++) {
                    const fresh = cases[i].slice(0) + "";
                    const v = checkConst(fresh);
                    mask += v;
                    if (checkDyn(fresh, cases[i]) !== 1) throw new Error("dyn eq " + i);
                    if (cases[i].length > 0) {
                        const mid = cases[i].length >> 1;
                        const mutated = cases[i].slice(0, mid) + "Z" + cases[i].slice(mid + 1);
                        if (checkDyn(fresh, mutated) !== 10) throw new Error("dyn ne " + i);
                        if (checkConst(mutated) !== 0) throw new Error("const ne " + i);
                    }
                    dynOk++;
                }
                if (checkConst(null) !== 0 || checkConst(123) !== 0 || checkConst({}) !== 0) {
                    throw new Error("non-string const");
                }
                const obj = { toString() { return "custom"; } };
                if (`${"str"}` === "str" && `${42}` === "42" && `${obj}` === "custom") tplOk++;
            }
            // reusable callback frame with finally (helper_return_slow) and normal returns
            let finCount = 0;
            const finMapped = [1, 2, 3, 4, 5, 6].map(x => {
                if (x === 3) {
                    try { return x * 10; } finally { finCount++; }
                }
                return x + 1;
            });
            // recursive OSR entry cannot land mid-fusion after Op::String before Binary(StrictEqual)
            function osrStrCheck(v, depth) {
                let kind = typeof v;
                if (depth > 0) osrStrCheck("warm", depth - 1);
                if (kind === `string` || kind === `number`) return "scalar:" + kind;
                return "other:" + kind;
            }
            const osrRes = osrStrCheck({}, 24);
            document.getElementById("out").textContent =
                [mask, dynOk, tplOk, finCount, finMapped.join(","), osrRes].join("|");
            "#,
        )
        .expect("const/short string eq and reusable callback");
        let expected_mask = (1 << 14) - 1 + 100_000;
        assert_eq!(
            out,
            format!("{expected_mask}|420|30|1|2,3,30,5,6,7|other:object")
        );
    }

    #[test]
    fn jit_inline_call_ic_fast_frames_array_index_and_materialization() {
        let out = run_js(
            r#"
            "use strict";
            // deep fast-frame recursion crossing the 64-frame shadow limit
            function recSum(n) {
                if (n <= 0) return 0;
                return n + recSum(n - 1);
            }
            // materialization via try/catch, closure, pushscope, iterator, throw, and non-copy string this
            function makeAdder(base) {
                return (x) => base + x;
            }
            function matTrigger(depth, mode) {
                const s = "prefix_" + depth;
                if (depth > 0) return matTrigger(depth - 1, mode);
                if (mode === 0) {
                    try { throw new Error("boom:" + s); } catch (e) { return e.message; }
                }
                if (mode === 1) {
                    const fn = makeAdder(depth + 10);
                    return fn(5) + ":" + s;
                }
                if (mode === 2) {
                    let sum = 0;
                    for (const v of [1, 2, 3, 4]) {
                        let inner = v * 2;
                        sum += inner;
                    }
                    return sum + ":" + s;
                }
                throw new Error("unwind:" + s);
            }
            // non-copy string this on fast-frame return and tail call
            const strBox = {
                tailLeaf(a, b) { return String(this) + ":" + (a + b); },
                tailHop(n, acc) {
                    const keep = "k" + n;
                    if (n <= 0) return this.tailLeaf(acc, keep.length);
                    return this.tailHop(n - 1, acc + n);
                },
            };
            function callStrThis(s, x) { return this + ":" + s + ":" + x; }
            const boundObj = { v: 7 };
            function readBound(delta) { return this.v + delta; }
            const boundRead = readBound.bind(boundObj);
            const boundTail = {
                hop(n, acc) {
                    if (n <= 0) return boundRead(acc);
                    return this.hop(n - 1, acc + 1);
                },
            };
            // getter fast frames + polymorphic call site + lexical this arrow
            const lexHost = {
                tag: 42,
                makeArrow() { return (x) => this.tag + x; },
            };
            const lexArrow = lexHost.makeArrow();
            const getters = [];
            for (let i = 0; i < 6; i++) {
                const obj = { base: i * 10 };
                Object.defineProperty(obj, "val", {
                    get() { return this.base + 3; },
                });
                getters.push(obj);
            }
            const polyFns = [
                (x) => x + 1,
                (x) => x * 2,
                boundRead,
                lexArrow,
            ];
            function callPoly(fn, x) { return fn(x); }

            // inline array length, getindex, getregindex, uninitialize, megamorphic getprop + proto + accessor
            const arr = [10, 20, 30, 40, 50];
            const el = document.getElementById("out");
            el.customProp = 123;
            const protoBase = { shared: 99 };
            const shapes = [];
            for (let i = 0; i < 12; i++) {
                const o = Object.create(protoBase);
                o["k" + i] = i;
                o.v = i * 3;
                shapes.push(o);
            }
            const accObj = {};
            Object.defineProperty(accObj, "v", { get() { return 777; } });
            shapes.push(accObj);

            let recTotal = 0;
            let boundTotal = 0;
            let tailTotal = 0;
            let getTotal = 0;
            let polyTotal = 0;
            let arrTotal = 0;
            let megaTotal = 0;
            let strThisLast = "";
            for (let round = 0; round < 35; round++) {
                recTotal = recSum(80);
                boundTotal += boundRead(round) + boundTail.hop(6, 0);
                const tRes = strBox.tailHop(5, 0);
                if (tRes !== "[object Object]:17") throw new Error("tailHop:" + tRes);
                tailTotal++;
                for (let j = 0; j < getters.length; j++) getTotal += getters[j].val;
                for (let j = 0; j < polyFns.length; j++) polyTotal += callPoly(polyFns[j], 4);
                strThisLast = callStrThis.call("hello_" + round, "w", round);
                let localSum = 0;
                for (let i = 0; i < arr.length; i++) {
                    localSum += arr[i] + [1, 2, 3, 4, 5][i];
                }
                arrTotal = localSum;
                let ms = el.customProp;
                for (let i = 0; i < shapes.length; i++) {
                    ms += shapes[i].v + (shapes[i].shared || 0);
                }
                megaTotal = ms;
            }
            // materialization modes after jit warmup
            const m0 = matTrigger(10, 0);
            const m1 = matTrigger(10, 1);
            const m2 = matTrigger(10, 2);
            let m3 = "";
            try { matTrigger(10, 3); } catch (e) { m3 = e.message; }
            // callback session nesting across fast frames
            const cbOut = [1, 2, 3, 4].map(x => [10, 20].reduce((a, b) => a + b + boundRead(x), 0));
            // native leaf tail call inside fast frame
            function tailMath(x) { return Math.abs(x); }
            let tm = 0;
            for (let i = 0; i < 30; i++) tm += tailMath(-i);

            document.getElementById("out").textContent = [
                recTotal,
                boundTotal,
                tailTotal,
                getTotal,
                polyTotal,
                arrTotal,
                megaTotal,
                strThisLast,
                m0,
                m1,
                m2,
                m3,
                cbOut.join(","),
                tm,
            ].join("|");
            "#,
        )
        .expect("inline call ic fast frames and materialization");
        // rec_total = 80*81/2 = 3240
        // bound_total = sum_{r=0..35} ((7+r) + (7+6)) = 35*20 + 35*34/2 = 700 + 595 = 1295
        // get_total = 35 * sum_{i=0..6}(i*10 + 3) = 35 * (150 + 18) = 5880
        // poly_total = 35 * (5 + 8 + 11 + 46) = 35 * 70 = 2450
        // arr_total = 150 + 15 = 165
        // mega_total = 123 + sum_{i=0..12}(i*3 + 99) + 777 = 123 + 198 + 1188 + 777 = 2286
        // cb_out: for x in 1..=4: (10 + (7+x)) + (20 + (7+x)) = 44 + 2*x -> 46,48,50,52
        // tm = sum_{0..30} i = 435
        assert_eq!(
            out,
            "3240|1295|35|5880|2450|165|2286|hello_34:w:34|boom:prefix_0|15:prefix_0|20:prefix_0|unwind:prefix_0|46,48,50,52|435"
        );
    }

    #[test]
    fn jit_cross_scope_fast_frames_zero_mat_closures_and_leaf_dom() {
        let out = run_js(
            r#"
            "use strict";
            let modFactor = 3;
            function createSignal(initial) {
                let value = initial;
                const read = () => value;
                const write = (v) => { value = v; return value; };
                return [read, write];
            }
            function makeComponent(base) {
                const [count, setCount] = createSignal(base);
                // depth-2 closure capturing both component scope and module scope
                const scaled = (k) => count() * modFactor + base + k;
                // depth-1 closure creating child closures without losing fast frames
                const makePair = (n) => {
                    const f = (x) => count() + x;
                    return f(n) + scaled(1);
                };
                return { count, setCount, scaled, makePair };
            }
            const c1 = makeComponent(2);
            const c2 = makeComponent(5);
            const readers = [c1.count, c2.count];
            const scalers = [c1.scaled, c2.scaled];
            const el = document.getElementById("out");
            const child = document.createElement("span");
            const txt = document.createTextNode("hi");
            child.appendChild(txt);
            el.appendChild(child);
            const firstChildGet = Object.getOwnPropertyDescriptor(Node.prototype, "firstChild").get;
            const dataGet = Object.getOwnPropertyDescriptor(CharacterData.prototype, "data").get;

            let sum = 0;
            let domSum = 0;
            for (let i = 0; i < 40; i++) {
                c1.setCount(i);
                c2.setCount(i + 1);
                // monomorphic depth-1 call ic scope switch + nested depth-2 + closure alloc
                sum += c1.count() + c2.count() + c1.scaled(2) + c2.makePair(3);
                // polymorphic cross-scope calls through helper_call fast-frame path
                sum += readers[i & 1]() + scalers[i & 1](1);
                // function.prototype.call targeting cross-scope closure
                sum += c1.scaled.call(null, 4);
                // leaf dom methods/getters inside fast frames
                child.setAttribute("data-i", String(i));
                if (child.getAttribute("data-i") === String(i)) domSum += 1;
                const fc = firstChildGet.call(child);
                if (fc === txt && dataGet.call(fc) === "hi") domSum += 2;
                child.removeAttribute("data-i");
                if (child.getAttribute("data-i") === null) domSum += 4;
            }
            // materialization mid-nested cross-scope fast frames
            let matErr = "";
            function boomInScope(n) {
                if (n <= 0) throw new Error("nested:" + c1.count() + ":" + c2.scaled(0));
                return c1.count() + boomInScope(n - 1);
            }
            try { boomInScope(5); } catch (e) { matErr = e.message; }
            el.textContent = sum + "|" + domSum + "|" + matErr + "|" + c1.count() + ":" + c2.count();
            "#,
        )
        .expect("cross-scope fast frames and leaf dom");
        let mut expected = 0i64;
        for i in 0..40i64 {
            let c1 = i;
            let c2 = i + 1;
            let c1_scaled_2 = c1 * 3 + 2 + 2;
            let c2_make_pair_3 = (c2 + 3) + (c2 * 3 + 5 + 1);
            let poly_read = if (i & 1) == 0 { c1 } else { c2 };
            let poly_scale = if (i & 1) == 0 {
                c1 * 3 + 2 + 1
            } else {
                c2 * 3 + 5 + 1
            };
            let call_scaled = c1 * 3 + 2 + 4;
            expected +=
                c1 + c2 + c1_scaled_2 + c2_make_pair_3 + poly_read + poly_scale + call_scaled;
        }
        assert_eq!(out, format!("{expected}|280|nested:39:125|39:40"));
    }

    #[test]
    fn jit_global_ic_poly_call_tail_fusion_and_destructuring_params() {
        // verify non-computed destructuring + const default params stay register-only fast_call == 1
        let param_src =
            "function f({ a, b = 2 } = { a: 1 }, [c, d = 3] = [4]) { return a + b + c + d; }";
        let parsed = super::super::parser::parse_script(param_src).expect("parse params");
        let compiled = super::super::compiler::Compiler::new(param_src)
            .compile_script(&parsed)
            .expect("compile params");
        let f_code = &compiled.children[0];
        assert!(
            f_code.uses_regs,
            "destructuring params should stay register-only"
        );
        assert_eq!(f_code.fast_call, 1);

        let out = run_js(
            r#"
            "use strict";
            var gNum = 10;
            function readG() { return gNum + (document ? 1 : 0) + (window ? 2 : 0); }
            let gSum = 0;
            for (let i = 0; i < 30; i++) gSum += readG();
            gNum = 25;
            gSum += readG();
            globalThis.gNum = 40;
            gSum += readG();

            // 2-entry polymorphic call ic + depth-2 scope switch + inline tail calls
            function makeD2(a) {
                let outer = a;
                return function mid(b) {
                    let midv = b;
                    const leaf = {
                        evalD2(x) { return outer + midv + x; },
                        hop(n, acc) {
                            const tag = "s" + n;
                            if (n <= 0) return this.evalD2(acc + tag.length);
                            return this.hop(n - 1, acc + n);
                        },
                        tailLeaf(s) { return s.slice(1, 3); },
                    };
                    return leaf;
                };
            }
            const d2A = makeD2(10)(1);
            const d2B = makeD2(20)(2);
            const pairFns = [(x) => x + 1, (x) => x * 3];
            function callPair(f, x) { return f(x); }
            let polySum = 0;
            let tailSum = 0;
            let leafTailOk = 0;
            for (let i = 0; i < 40; i++) {
                polySum += callPair(pairFns[i & 1], i);
                tailSum += (i & 1 ? d2B : d2A).hop(4, 0);
                if (d2A.tailLeaf("abcd") === "bc") leafTailOk++;
            }

            // this.prop fusion (own, proto, getter, derived ctor tdz)
            const tProto = { p: 5, get g() { return this.x * 2; } };
            const tObj = Object.create(tProto);
            tObj.x = 7;
            tObj.readAll = function() { return this.x + this.p + this.g; };
            let thisSum = 0;
            for (let i = 0; i < 30; i++) thisSum += tObj.readAll();
            class Base {}
            class Derived extends Base {
                constructor() {
                    const _ = this.x;
                    super();
                }
            }
            let derivedTdz = "";
            try { new Derived(); } catch (e) { derivedTdz = e.name; }

            // number constant binary & compare-jump fusion (numeric, NaN, -0, string fallback)
            function numFuse(x) {
                let r = (x + 2) * 3 - 4;
                r = r / 2;
                let tag = 0;
                if (x === 0) tag += 1;
                if (x !== 5) tag += 2;
                if (x < 10) tag += 4;
                if (x >= 0) tag += 8;
                return typeof r === "number" ? r + tag : String(r) + ":" + tag;
            }
            let numSum = 0;
            for (let i = 0; i < 30; i++) numSum += numFuse(i);
            const negZero = numFuse(-0);
            const nanRes = numFuse(NaN);
            const strFallback = numFuse("ab");

            // inline ASCII str.length + non-ASCII fallback + array append set-index
            function strLenTest(s) {
                const fresh = s + "!";
                return s.length + fresh.length;
            }
            const appended = [];
            let lenSum = 0;
            for (let i = 0; i < 30; i++) {
                lenSum += strLenTest(i & 1 ? "a\u{1F600}" : "hello");
                appended[appended.length] = i;
            }

            // fast destructuring & const default params
            function unpack({ a, b = 2 } = { a: 1 }, [c, d = 3] = [4]) {
                return a + b + c + d;
            }
            let unpackSum = 0;
            for (let i = 0; i < 30; i++) {
                unpackSum += unpack() + unpack({ a: i }, [i, i + 1]);
            }

            document.getElementById("out").textContent = [
                gSum,
                polySum,
                tailSum,
                leafTailOk,
                thisSum,
                derivedTdz,
                numSum,
                negZero,
                Number.isNaN(nanRes),
                strFallback,
                lenSum,
                appended.length,
                unpackSum,
            ].join("|");
            "#,
        )
        .expect("wave 11 jit features");
        // gSum = 30*(10+3) + (25+3) + (40+3) = 390 + 28 + 43 = 461
        // polySum = sum_{i=0..40} (even: i+1, odd: i*3)
        let poly_sum: i64 = (0..40)
            .map(|i| if i & 1 == 0 { i + 1 } else { i * 3 })
            .sum();
        // hop(4, 0): acc = 4+3+2+1 = 10, tag="s0" len=2 -> acc+2 = 12; A: 10+1+12=23, B: 20+2+12=34 -> 20*(23+34)=1140
        // thisSum = 30 * (7 + 5 + 14) = 780
        // numFuse(x): r = ((x+2)*3 - 4)/2 = (3x+2)/2 = 1.5*x + 1
        let num_sum: f64 = (0..30)
            .map(|i| {
                let x = i as f64;
                let r = ((x + 2.0) * 3.0 - 4.0) / 2.0;
                let mut tag = 0.0;
                if i == 0 {
                    tag += 1.0;
                }
                if i != 5 {
                    tag += 2.0;
                }
                if i < 10 {
                    tag += 4.0;
                }
                if i >= 0 {
                    tag += 8.0;
                }
                r + tag
            })
            .sum();
        // negZero: r=1, tag=1+2+4+8=15 -> 16
        // strFallback: ("ab"+2)="ab2", *3=NaN -> typeof NaN === "number" so NaN
        // lenSum: 15*(5+6) + 15*(3+4) = 165 + 105 = 270
        // unpackSum: 30*(1+2+4+3) + sum_{i=0..30}(i+2+i+i+1) = 300 + sum_{i=0..30}(3i+3) = 300 + 3*435 + 90 = 1695
        assert_eq!(
            out,
            format!("461|{poly_sum}|1140|40|780|ReferenceError|{num_sum}|16|true|NaN|270|30|1695")
        );
    }

    #[test]
    fn jit_deep_scope_switch_finally_and_array_iter_fast_paths() {
        let out = run_js(
            r#"
            function makeDeep(base) {
                let d2 = base;
                return function mid() {
                    let d1 = base + 1;
                    return function leaf() {
                        let d0 = base + 2;
                        return function read(x) {
                            return d2 + d1 + d0 + x;
                        };
                    };
                };
            }
            const deepC = makeDeep(1000)()();
            function makeMid(cb) {
                let m = 5;
                return function runMid(v) {
                    return m + cb(v);
                };
            }
            const switch1ThenDeep = makeMid(deepC);
            function makeCallerA() {
                let a2 = 100;
                return function l1() {
                    let a1 = 20;
                    return function l0() {
                        let a0 = 3;
                        return function callAll(i) {
                            const midRes = switch1ThenDeep(i);
                            return a2 + a1 + a0 + midRes;
                        };
                    };
                };
            }
            const callerA = makeCallerA()()();
            let deepSum = 0;
            for (let i = 0; i < 40; i++) deepSum += callerA(i);

            function scopedIc(x) {
                let captured = x + 1;
                const inner = () => captured;
                return inner() + captured;
            }
            const boundScoped = scopedIc.bind(null);
            let scopedSum = 0;
            for (let i = 0; i < 40; i++) scopedSum += scopedIc(i) + boundScoped(i);

            let finCount = 0;
            function withFinally(v) {
                try {
                    if (v === 15) throw new Error("boom");
                    return v + 1;
                } finally {
                    finCount++;
                }
            }
            let finSum = 0;
            let caught = 0;
            for (let i = 0; i < 30; i++) {
                try { finSum += withFinally(i); } catch { caught++; }
            }

            function iterHot(arr) {
                const [a, b, c] = arr;
                let s = (a ?? 0) + (b ?? 0) + (c ?? 0);
                for (const item of arr) s += item ?? 0;
                return s;
            }
            let iterSum = 0;
            for (let i = 0; i < 35; i++) {
                iterSum += iterHot(i === 34 ? [1, , 3] : [i, i + 1]);
            }

            const bag = {};
            for (let i = 0; i < 30; i++) bag["k" + i] = i;
            let setterHits = 0;
            Object.defineProperty(Object.prototype, "trapProp", {
                set(v) { setterHits += v; },
                configurable: true,
            });
            const bag2 = {};
            for (let i = 0; i < 30; i++) bag2["trapProp"] = 2;
            delete Object.prototype.trapProp;

            document.getElementById("out").textContent = [
                deepSum,
                scopedSum,
                finCount,
                finSum,
                caught,
                iterSum,
                bag.k29,
                setterHits,
            ].join("|");
            "#,
        )
        .expect("phase 3 jit regression test");
        // deep_sum: 40*(123 + 5 + 3003) + sum(0..40) = 126020
        // scoped_sum: sum_{i=0..40}(4*(i+1)) = 3280
        // fin_sum: sum_{i=0..30}(i+1) - 16 = 449
        // iter_sum: sum_{i=0..34}(4*i+2) + 8 = 2320
        assert_eq!(out, "126020|3280|30|449|1|2320|29|60");
    }

    #[test]
    fn jit_wave13_fast_params_rest_leaves_regex_and_dom() {
        // verify compiler classification for rest params, safe non-const defaults, and uses_home
        let cls_src = r#"
            var outerVal = 5;
            function fastRest(a, ...rest) { return a + rest.length; }
            function safeDef(a, b = outerVal + a) { return a + b; }
            function badShadow(a = outerVal) { var outerVal = 99; return a + outerVal; }
            function badTdz(a = b, b = 1) { return a + b; }
            function badClosure(a = () => 1) { return a(); }
            const lit = { m() { return 1; }, get g() { return 2; }, s() { return super.x; } };
        "#;
        let parsed = super::super::parser::parse_script(cls_src).expect("parse cls");
        let compiled = super::super::compiler::Compiler::new(cls_src)
            .compile_script(&parsed)
            .expect("compile cls");
        let by_name = |name: &str| {
            compiled
                .children
                .iter()
                .find(|c| c.name.as_str() == name)
                .unwrap_or_else(|| panic!("missing compiled fn {name}"))
        };
        let fast_rest = by_name("fastRest");
        assert_eq!(fast_rest.fast_call, 2);
        assert_eq!(fast_rest.rest_slot, Some(1));
        assert_eq!(by_name("safeDef").fast_call, 1);
        assert_eq!(by_name("badShadow").fast_call, 3);
        assert_eq!(by_name("badTdz").fast_call, 3);
        assert_eq!(by_name("badClosure").fast_call, 3);
        assert!(!by_name("m").uses_home);
        assert!(!by_name("get g").uses_home);
        assert!(by_name("s").uses_home);

        let out = run_js(
            r##"
            "use strict";
            let outerBase = 10;
            function restAcc(a, b = outerBase + a, ...rest) {
                let s = a + b;
                for (let i = 0; i < rest.length; i++) s += rest[i];
                return s;
            }
            function tailToRest(a, b, c) {
                return restAcc(a, b, c, c + 1);
            }
            const boundRest = restAcc.bind(null, 5);
            function captureRest(...xs) {
                return () => xs.length + (xs[0] ?? 0);
            }
            let restSum = 0;
            for (let i = 0; i < 35; i++) {
                restSum += restAcc(i) + restAcc(i, 1) + restAcc(i, 2, 3, 4);
                restSum += tailToRest(i, 1, 2) + boundRest(undefined, 1);
                restSum += captureRest(i, i + 1)();
            }

            // slow-path parameter scope isolation checks
            var shadowed = 7;
            function checkShadow(a = shadowed) {
                var shadowed = 100;
                return a * 1000 + shadowed;
            }
            function checkTdz(a = b, b = 1) { return a + b; }
            let tdzCaught = "";
            try { checkTdz(); } catch (e) { tdzCaught = e.name; }
            const shadowRes = checkShadow();

            // symbol in, element in, symbol index get/set, proxy fallback
            const symOwn = Symbol("own");
            const symProto = Symbol("proto");
            const symMiss = Symbol("miss");
            const proto = { [symProto]: 40 };
            const bag = Object.create(proto);
            bag[symOwn] = 1;
            const outEl = document.getElementById("out");
            outEl.expandoTag = 5;
            let proxyHas = 0;
            const px = new Proxy(bag, {
                has(t, k) {
                    proxyHas++;
                    return Reflect.has(t, k);
                },
            });
            let symSum = 0;
            for (let i = 0; i < 35; i++) {
                bag[symOwn] = i;
                symSum += bag[symOwn] + bag[symProto];
                if (symOwn in bag) symSum += 1;
                if (symProto in bag) symSum += 2;
                if (!(symMiss in bag)) symSum += 4;
                if ("expandoTag" in outEl) symSum += 8;
                if (symOwn in px) symSum += 16;
            }

            // define property leaf and fallbacks
            let defSum = 0;
            let defErrs = 0;
            for (let i = 0; i < 35; i++) {
                const o = {};
                Object.defineProperty(o, "a", { value: i, writable: true, configurable: true });
                Object.defineProperty(o, "a", { get() { return i * 2; }, configurable: true });
                defSum += o.a;
                Object.defineProperty(o, "a", { value: i + 3, writable: false, configurable: false });
                defSum += o.a;
                if (i === 34) {
                    try { Object.defineProperty(o, "a", { value: 999 }); } catch (e) { if (e instanceof TypeError) defErrs++; }
                    try { Object.defineProperty(o, "b", { value: 1, get() {} }); } catch (e) { if (e instanceof TypeError) defErrs++; }
                    const getterDesc = {};
                    Object.defineProperty(getterDesc, "value", { get() { return 77; } });
                    Object.defineProperty(o, "c", getterDesc);
                    defSum += o.c;
                }
            }

            // literal accessors, methods, names, super home, and spread leaves
            const superProto = { base: 50 };
            let litSum = 0;
            let litNames = "";
            for (let i = 0; i < 35; i++) {
                const o = {
                    _v: i,
                    get v() { return this._v; },
                    set v(x) { this._v = x * 2; },
                    bump(n) { return this._v + n; },
                    fromSuper() { return super.base + this._v; },
                };
                Object.setPrototypeOf(o, superProto);
                o.v = i + 1;
                litSum += o.v + o.bump(3) + o.fromSuper();
                if (i === 34) {
                    const d = Object.getOwnPropertyDescriptor(o, "v");
                    litNames = [d.get.name, d.set.name, o.bump.name].join(",");
                }
            }
            function spreadTake(a, b, c, d) { return (a ?? 0) + (b ?? 0) + (c ?? 0) + (d ?? 0); }
            let spreadSum = 0;
            for (let i = 0; i < 35; i++) {
                const src = i === 34 ? [1, , 3] : [i, i + 1];
                const joined = [0, ...src, 2];
                spreadSum += joined.length + (joined[2] ?? 0) + spreadTake(...src, 1, 2);
            }
            const customArr = [1, 2];
            customArr[Symbol.iterator] = function* () { yield 10; yield 20; };
            const customSpread = [...customArr].join(",");

            // string trim/toUpperCase/charAt/indexOf/includes + ascii regexp replace
            const rxGlobal = /[a-z]+/g;
            const rxUni = /[0-9]+/gu;
            const rxCap = /([a-z]+)-(\d+)/g;
            let strScore = 0;
            for (let i = 0; i < 35; i++) {
                const s = "  ab-12 cd-34  ";
                if (s.trim() === "ab-12 cd-34") strScore += 1;
                if ("hello!".toUpperCase() === "HELLO!") strScore += 1;
                if ("cafe\u00e9".toUpperCase() === "CAFE\u00c9") strScore += 1;
                if ("abcd".charAt(2) === "c" && "abcd".charAt(9) === "") strScore += 1;
                if ("abcde".indexOf("d") === 3 && "abcde".includes("c", 2)) strScore += 1;
                rxGlobal.lastIndex = 5;
                if ("a1b2".replace(rxGlobal, "X") === "X1X2" && rxGlobal.lastIndex === 0) strScore += 1;
                if ("a12b34".replace(rxUni, "#") === "a#b#") strScore += 1;
                if ("ab-12 cd-34".replace(rxCap, "$2:$1") === "12:ab 34:cd") strScore += 1;
            }

            // leaf_call_dom: cloneNode, importNode, appendChild, insertBefore, removeChild + fallbacks
            const host = document.createElement("div");
            const tpl = document.createElement("span");
            tpl.setAttribute("data-k", "v");
            tpl.appendChild(document.createTextNode("hi"));
            let domScore = 0;
            for (let i = 0; i < 35; i++) {
                const a = tpl.cloneNode(true);
                const b = document.importNode(tpl, false);
                host.appendChild(a);
                host.insertBefore(b, a);
                if (host.childNodes.length === 2 && host.firstChild === b && a.firstChild.data === "hi") {
                    domScore += 1;
                }
                host.removeChild(b);
                host.removeChild(a);
            }
            let hierErr = "";
            try { host.appendChild(host); } catch (e) { hierErr = e.name; }
            globalThis.__scriptRan = 0;
            const sc = document.createElement("script");
            sc.textContent = "globalThis.__scriptRan = 42;";
            document.body.appendChild(sc);

            outEl.textContent = [
                restSum,
                shadowRes,
                tdzCaught,
                proxyHas,
                symSum,
                defSum,
                defErrs,
                litSum,
                litNames,
                spreadSum,
                customSpread,
                strScore,
                domScore,
                hierErr,
                globalThis.__scriptRan,
            ].join("|");
            "##,
        )
        .expect("wave 13 jit optimizations");

        let mut rest_sum = 0i64;
        let mut sym_sum = 0i64;
        let mut def_sum = 77i64;
        let mut lit_sum = 0i64;
        let mut spread_sum = 0i64;
        for i in 0..35i64 {
            // restAcc(i)=2i+10, restAcc(i,1)=i+1, restAcc(i,2,3,4)=i+9
            // tailToRest(i,1,2)=i+1+2+3=i+6, boundRest(undefined,1)=5+15+1=21
            // captureRest(i,i+1)()=2+i
            rest_sum += (2 * i + 10) + (i + 1) + (i + 9) + (i + 6) + 21 + (2 + i);
            sym_sum += i + 40 + 1 + 2 + 4 + 8 + 16;
            def_sum += (i * 2) + (i + 3);
            let v = (i + 1) * 2;
            lit_sum += v + (v + 3) + (50 + v);
            if i == 34 {
                // joined=[0,1,undefined,3,2] len=5, joined[2]??0=0, spreadTake(1,undefined,3,1)=5
                spread_sum += 5 + 5;
            } else {
                // joined=[0,i,i+1,2] len=4, joined[2]=i+1, spreadTake(i,i+1,1,2)=2i+4
                spread_sum += 4 + (i + 1) + (2 * i + 4);
            }
        }
        assert_eq!(
            out,
            format!(
                "{rest_sum}|7100|ReferenceError|35|{sym_sum}|{def_sum}|2|{lit_sum}|get v,set v,bump|{spread_sum}|10,20|280|35|HierarchyRequestError|42"
            )
        );
    }

    #[test]
    fn jit_wave14_exit_nullish_forin_regex_index_fast_paths() {
        let out = run_js(
            r##"
            const outEl = document.getElementById("out");

            // get-index fast paths: out-of-bounds, hole + Array.prototype fallback, object[int], dom child indexing
            let idxSum = 0;
            const holeArr = [10, , 30];
            const numObj = { 0: 5, 3: 8, k: 2 };
            const wrap = document.createElement("div");
            wrap.appendChild(document.createElement("em"));
            for (let i = 0; i < 40; i++) {
                const a = [1, 2];
                idxSum += (a[5] ?? 9) + (holeArr[1] ?? 4) + numObj[3] + (wrap.children[0]?.tagName === "EM" ? 1 : 0);
            }
            Array.prototype[1] = 77;
            let protoHit = 0;
            for (let i = 0; i < 40; i++) {
                protoHit += holeArr[1];
            }
            delete Array.prototype[1];

            // jump-if-nullish-chain fast reset inside loops
            let optSum = 0;
            for (let i = 0; i < 40; i++) {
                const rec = i % 3 === 0 ? null : i % 3 === 1 ? { inner: { val: i } } : { inner: null };
                optSum += rec?.inner?.val ?? 1;
            }

            // exit fast paths: plain break/continue, try-catch without finally, try-finally, and block-scoped break
            let exitSum = 0;
            let finCount = 0;
            const closures = [];
            for (let i = 0; i < 40; i++) {
                let acc = 0;
                for (let j = 0; j < 6; j++) {
                    if (j === 1) continue;
                    if (j === 4) break;
                    acc += j;
                }
                try {
                    for (let j = 0; j < 4; j++) {
                        if (j === 2) break;
                        acc += 1;
                    }
                } catch (_e) {}
                try {
                    for (let j = 0; j < 3; j++) {
                        if (j === 1) break;
                    }
                } finally {
                    finCount += 1;
                }
                {
                    let captured = i;
                    if (i === 35) closures.push(() => captured);
                    if (i >= 36) break;
                }
                exitSum += acc;
            }

            // for-in-prepare shared shape cache + key order + mutations
            let forInKeys = "";
            let forInCount = 0;
            for (let i = 0; i < 40; i++) {
                const rec = { 2: "two", a: 1, b: 2 };
                for (const k in rec) {
                    if (i === 39) forInKeys += k;
                    forInCount += 1;
                }
            }

            // regex literal isolation + regexp ascii fast paths + Date.now + number_to_string + attr coercion
            let rxOk = 0;
            const seenRx = [];
            const box = document.createElement("p");
            const t0 = Date.now();
            for (let i = 0; i < 40; i++) {
                const rx = /^[a-z]+(\d+)$/g;
                if (i < 2) seenRx.push(rx);
                if (rx.test("foo12") && "ab7".search(/[0-9]+/) === 2) rxOk += 1;
                const m = "a1 b22 c3".match(/[a-z]\d+/g);
                if (m && m.length === 3 && m[1] === "b22") rxOk += 1;
                box.setAttribute("data-n", i - 20);
                if (box.getAttribute("data-n") === String(i - 20)) rxOk += 1;
            }
            const t1 = Date.now();
            const numStr = [
                String(-0),
                String(9007199254740991),
                String(-9007199254740991),
                String(1e20),
                String(1.5),
            ].join(",");
            const rxFresh = seenRx[0] !== seenRx[1] && t1 >= t0 && typeof t0 === "number";

            let dynGetterSum = 0;
            const dynBox = { x: 3, get dyn() { return this.x + 2; } };
            const add3 = function(a, b, c) { return this.x + a + b + c; }.bind(dynBox, 1, 2);
            const firstAbove = (arr) => {
                for (const v of arr) {
                    if (v > 1) return v;
                }
                return 0;
            };
            const sym = Symbol("k");
            const typeSeq = [undefined, null, true, 7, "ab", [1], sym, dynBox, add3, box];
            let typeofOk = 0;
            let assignSum = 0;
            let strJoin = "";
            for (let i = 0; i < 40; i++) {
                const dk = "dyn";
                dynGetterSum += dynBox[dk] + add3(i & 3) + firstAbove([0, 1, 2, 3]);
                const merged = Object.assign({ a: 1 }, { b: 2, a: i });
                assignSum += merged.a + merged.b;
                const ts = typeSeq.map((v) => typeof v).join(",");
                if (ts === "undefined,object,boolean,number,string,object,symbol,object,function,object") {
                    typeofOk += 1;
                }
                strJoin = ["x", "y", "z"].join("-") + "|" + "a-b-c".replace("-", ":").split(":").join("/");
            }

            const boundGetter = function(a, b) { return this.x + a + b; }.bind(dynBox, 1, 2);
            Object.defineProperty(dynBox, "boundDyn", { get: boundGetter });
            const boundSumTarget = function(a, b, c) { return this.x + a + b + c; };
            const boundZero = boundSumTarget.bind(dynBox);
            const boundTwo = boundSumTarget.bind(dynBox, 1, 2);
            const makeScoped = (base) => {
                let s = base;
                return function inner(step, delta) {
                    const read = () => s;
                    s += step;
                    return read() + delta;
                };
            };
            const boundScoped = makeScoped(10).bind(null, 2);
            const directScoped = makeScoped(0);
            const tailBoundFast = (k) => boundTwo(k);
            const tailBoundZero = (a, b, c) => boundZero(a, b, c);
            const tailBoundScoped = (d) => boundScoped(d);
            const tailScopedIc = (d) => directScoped(1, d);
            const tailCallJs = (k) => boundSumTarget.call(dynBox, 1, 2, k);
            const tailApplyJs = (k) => boundSumTarget.apply(dynBox, [1, 2, k]);
            const tailApplyHole = () => ((a, b) => (a === undefined ? 100 : -1) + b).apply(null, [, 7]);
            const tailCallBound = (k) => boundTwo.call(null, k);
            let tailPass3 = 0;
            const denseArr = [0, 0, 0, 0];
            for (let i = 0; i < 40; i++) {
                const bg = "boundDyn";
                denseArr[i & 3] = i;
                tailPass3 += dynBox.boundDyn
                    + dynBox[bg]
                    + tailBoundFast(i & 3)
                    + tailBoundZero(1, 2, i & 3)
                    + tailBoundScoped(1)
                    + tailScopedIc(1)
                    + tailCallJs(1)
                    + tailApplyJs(1)
                    + tailApplyHole()
                    + tailCallBound(i & 3)
                    + denseArr[i & 3];
            }

            const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
            svg.appendChild(document.createTextNode("hi"));
            svg.appendChild(document.createComment("c"));
            svg.setAttribute("class", "active");
            svg.setAttribute("class", "active");
            const inp = document.createElement("input");
            inp.setAttribute("value", "reset");
            const domPass3 = svg.namespaceURI + "|" + svg.tagName + "|" + svg.getAttribute("class") + "|" + inp.value;

            outEl.textContent = [
                idxSum,
                protoHit,
                optSum,
                exitSum,
                finCount,
                closures[0](),
                forInKeys,
                forInCount,
                rxOk,
                rxFresh,
                numStr,
                dynGetterSum,
                typeofOk,
                assignSum,
                strJoin,
                tailPass3,
                domPass3,
            ].join("|");
            "##,
        )
        .expect("wave 14 jit fast paths");

        let mut opt_sum = 0i64;
        for i in 0..40i64 {
            opt_sum += if i % 3 == 1 { i } else { 1 };
        }
        let mut dyn_sum = 0i64;
        let mut assign_sum = 0i64;
        let mut pass3_sum = 0i64;
        let mut bs = 10i64;
        let mut ds = 0i64;
        for i in 0..40i64 {
            dyn_sum += 5 + (3 + 1 + 2 + (i & 3)) + 2;
            assign_sum += i + 2;
            bs += 2;
            ds += 1;
            pass3_sum += 6
                + 6
                + (3 + 1 + 2 + (i & 3))
                + (3 + 1 + 2 + (i & 3))
                + (bs + 1)
                + (ds + 1)
                + (3 + 1 + 2 + 1)
                + (3 + 1 + 2 + 1)
                + 107
                + (3 + 1 + 2 + (i & 3))
                + i;
        }
        assert_eq!(
            out,
            format!(
                "{}|{}|{opt_sum}|{}{}|{}|40|{}|x-y-z|a/b-c|{pass3_sum}|http://www.w3.org/2000/svg|svg|active|reset",
                40 * (9 + 4 + 8 + 1),
                40 * 77,
                36 * (2 + 3 + 2),
                "|37|35|2ab|120|120|true|0,9007199254740991,-9007199254740991,100000000000000000000,1.5",
                dyn_sum,
                assign_sum
            )
        );
    }
    #[test]
    fn tail_calls_into_parameter_expressions_pack_their_arguments() {
        // each callee has parameter expressions, so it reads its arguments as an array; the
        // callers are strict so their returns are tail calls, and every call is made hot
        let callees = r#"
            "use strict";
            function withDefault(e, t = () => 1) { return e + t(); }
            function three(a, b, c = () => 1) { return a + b + c(); }
            function pattern({ a }, [b] = [2]) { return a * b; }
            const holder = { m(e, t = () => 1) { return e + t(); } };
            const bound = withDefault.bind(null);
            const boundOne = three.bind(null, 10);
        "#;
        let cases = [
            ("return withDefault(e);", "e + 1"),
            ("return withDefault(e, () => 5);", "e + 5"),
            ("return pattern({ a: e });", "e * 2"),
            ("return holder.m(e);", "e + 1"),
            ("return bound(e);", "e + 1"),
            ("return boundOne(e);", "e + 11"),
            ("return withDefault.call(null, e);", "e + 1"),
            ("return withDefault.apply(null, [e]);", "e + 1"),
        ];
        for (tail, expected) in cases {
            let out = run_js(&format!(
                r#"{callees}
                function via(e) {{ {tail} }}
                function drive(from) {{
                    let wrong = 0;
                    for (let e = from; e < from + 100; e++) if (via(e) !== {expected}) wrong++;
                    return wrong;
                }}
                let wrong = 0;
                for (let from = 0; from < 400; from += 100) wrong += drive(from);
                document.getElementById("out").textContent = String(wrong);
            "#
            ))
            .unwrap_or_else(|error| panic!("{tail} threw {error}"));
            assert_eq!(out, "0", "{tail}");
        }
    }
    #[test]
    fn a_panic_under_compiled_code_unwinds_to_whoever_entered_it() {
        struct Panicking;
        impl crate::navigation::ScriptDialogs for Panicking {
            fn alert(&self, _title: &str, message: &str) {
                panic!("alert {message}");
            }
            fn confirm(&self, _title: &str, _message: &str) -> bool {
                false
            }
            fn prompt(&self, _title: &str, _message: &str, _default: &str) -> Option<String> {
                None
            }
        }
        // the alert comes from a hot function, from a callback a native runs inside one, and
        // from a tail call, so the panic leaves helpers at different points of compiled code
        let direct = "function hot(i) { if (i === 3000) alert('direct'); return i; }";
        let nested = "function each(v) { if (v === 3000) alert('nested'); }
            function hot(i) { [i].forEach(each); return i; }";
        let tail = "'use strict'; function last(i) { return i === 3000 ? alert('tail') : i; }
            function hot(i) { return last(i); }";
        for (name, functions) in [("direct", direct), ("nested", nested), ("tail", tail)] {
            let document = crate::dom::Document::parse("<p id='out'></p>").expect("doc");
            let mut rt = ScriptRuntime::new(Rc::new(RefCell::new(document)));
            rt.set_script_dialogs(Some(Rc::new(Panicking)));
            let source = format!(
                "{functions}
                function drive() {{ let s = 0; for (let i = 0; i < 4000; i++) s += hot(i); return s; }}
                drive();"
            );
            let caught =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| rt.execute(&source)));
            let payload = caught.expect_err("the alert panics");
            assert_eq!(
                payload.downcast_ref::<String>().map(String::as_str),
                Some(format!("alert {name}").as_str())
            );
            assert!(rt.jit_unwound, "{name} did not run compiled");
            drop(rt);
            let out = run_js("document.getElementById('out').textContent = String(6 * 7);");
            assert_eq!(out.as_deref(), Ok("42"), "{name}");
        }
    }

    #[test]
    fn jit_compiles_remainder_and_bitnot_accurately() {
        let out = run_js(
            r#"
            function rem(a, b) { return a % b; }
            function bnot(a) { return ~a; }
            let r = 0;
            for (let i = 0; i < 64; i++) {
                r += rem(i * 7 + 3, 5) + bnot(i);
            }
            const edges = [
                rem(10, 3),
                rem(-7, 3),
                Number.isNaN(rem(5, 0)),
                Object.is(rem(-0, 1), -0),
                bnot(0),
                bnot(-1),
                bnot(42),
                bnot(2147483648),
                bnot(1e20),
            ];
            document.getElementById("out").textContent = r + "|" + edges.join(",");
            "#,
        )
        .unwrap();
        assert_eq!(out, "-1951|1,-1,true,true,-1,0,-43,2147483647,-1661992961");
    }

    #[test]
    fn jit_dense_set_index_and_array_slice_concat_leaves() {
        let out = run_js(
            r##"
            function writePop(a, i, v) { a[i] = v; }
            function writeVal(a, i, v) { return (a[i] = v); }
            function doSlice(a, s, e) { return a.slice(s, e); }
            function doSlice1(a, s) { return a.slice(s); }
            function doSlice0(a) { return a.slice(); }
            function doConcat(a, b, c) { return a.concat(b, c); }

            const dense = [1, 2, 3, 4];
            let retCheck = "";
            for (let i = 0; i < 64; i++) {
                const idx = i & 3;
                writePop(dense, idx, i);
                writePop(dense, idx, "s" + i);
                writePop(dense, idx, { k: i });
                writePop(dense, idx, dense[idx]);
                const r = writeVal(dense, idx, i & 1 ? "v" + i : i);
                if (i === 63) retCheck = String(r);
            }
            const denseSnap = dense.join(",");

            const hole = [1, , 3];
            const append = [10, 20];
            const oob = [1, 2];
            const neg = [1, 2];
            const flt = [1, 2];
            const frozen = Object.freeze([5, 6]);
            for (let i = 0; i < 32; i++) {
                writePop(hole, 1, 9);
                writePop(append, append.length, i);
                writePop(oob, 10, 7);
                writePop(neg, -1, 99);
                writePop(flt, 1.5, 42);
                writePop(frozen, 0, 88);
            }
            const fallbacks = [
                hole.join(","),
                append.length,
                oob.length + ":" + oob[10],
                neg[-1],
                flt[1.5],
                frozen[0],
            ].join("|");

            const base = [10, 20, 30, 40, 50];
            const sparse = [1, , 3];
            let sPos = "";
            let sNeg = "";
            let sOmit = "";
            let sOut = "";
            let sSparseHole = false;
            for (let i = 0; i < 64; i++) {
                sPos = doSlice(base, 1, 3).join(",");
                sNeg = doSlice(base, -3, -1).join(",");
                sOmit = doSlice0(base).join(",") + ";" + doSlice1(base, -2).join(",") + ";" + doSlice(base, undefined, 2).join(",");
                sOut = doSlice(base, 10, 20).join(",") + ";" + doSlice(base, 3, 1).join(",");
                sSparseHole = !(1 in doSlice(sparse, 0, 3));
            }

            const unspreadable = [7, 8];
            unspreadable[Symbol.isConcatSpreadable] = false;
            const spreadObj = { 0: "a", 1: "b", length: 2, [Symbol.isConcatSpreadable]: true };
            let cBasic = "";
            let cNested = "";
            let cOverride = "";
            let cSparseHole = false;
            for (let i = 0; i < 64; i++) {
                cBasic = doConcat([1, 2], [3, 4], "x").join(",");
                const nested = doConcat([1], [[2, 3]], null);
                cNested = nested.length + ":" + Array.isArray(nested[1]) + ":" + nested[1].join("-") + ":" + nested[2];
                const ov1 = doConcat([0], unspreadable, spreadObj);
                cOverride = ov1.length + ":" + Array.isArray(ov1[1]) + ":" + ov1[2] + ":" + ov1[3];
                cSparseHole = !(1 in doConcat(sparse, [4], 5));
            }

            let cProtoOverride = "";
            Array.prototype[Symbol.isConcatSpreadable] = false;
            try {
                for (let i = 0; i < 32; i++) {
                    const po = doConcat([1, 2], [3], 4);
                    cProtoOverride = po.length + ":" + Array.isArray(po[0]) + ":" + Array.isArray(po[1]) + ":" + po[2];
                }
            } finally {
                delete Array.prototype[Symbol.isConcatSpreadable];
            }

            document.getElementById("out").textContent = [
                retCheck,
                denseSnap,
                fallbacks,
                sPos,
                sNeg,
                sOmit,
                sOut,
                sSparseHole,
                cBasic,
                cNested,
                cOverride,
                cSparseHole,
                cProtoOverride,
            ].join("#");
            "##,
        )
        .unwrap();
        assert_eq!(
            out,
            "v63#60,v61,62,v63#1,9,3|34|11:7|99|42|5#20,30#30,40#10,20,30,40,50;40,50;10,20#;#true#1,2,3,4,x#3:true:2-3:null#4:true:a:b#true#3:true:true:4"
        );
    }

    #[test]
    fn jit_str_add_num_and_hole_array_store_match_spec() {
        let out = run_js(
            r#"
            function build(n) {
                const arr = new Array(n);
                for (let i = 0; i < n; i++) {
                    arr[i] = { id: i, tag: "item_" + (i & 7), rev: (-i) + "_" };
                }
                return arr[0].tag + "|" + arr[7].tag + "|" + arr[5].rev + "|" + (-0 + "z") + "|" + (0.5 + "f");
            }
            document.getElementById("out").textContent = build(64);
            "#,
        )
        .unwrap();
        assert_eq!(out, "item_0|item_7|-5_|0z|0.5f");
    }

    #[test]
    fn jit_fused_reg_props_handles_clones_misses_and_splits() {
        let out = run_js(
            r##"
            function read4(o) {
                const v = [o.a, o.b, o.c, o.d];
                return v[0] + "|" + v[1].k + "|" + v[2] + "|" + v[3];
            }
            function readSplit(o, flag) {
                let x = o.a;
                if (flag) return o.b + o.c;
                return x + o.b + o.c;
            }
            function readMutate(o) {
                return [o.g, o.x, o.y].join(",");
            }
            const base = { a: 1, b: { k: 2 }, c: "hi", d: 4 };
            const alt = { c: "yo", a: 5, d: 6, b: { k: 7 } };
            const proxy = new Proxy(base, { get(t, p) { return p === "a" ? 99 : t[p]; } });
            const mut = {
                x: 10,
                y: 20,
                get g() { this.x = 30; this.z = 40; return 5; },
            };

            let r1, r2, r3, r4, rSplit, rMut;
            for (let i = 0; i < 40; i++) {
                r1 = read4(base);
                r2 = read4(alt);
                r3 = read4(proxy);
                rSplit = readSplit({ a: 1, b: 2, c: 3 }, i & 1);
                rMut = readMutate(mut);
            }
            r4 = (() => {
                try { return read4(null); } catch (e) { return "null-err"; }
            })();
            const rNonObj = readSplit("abc", 0);
            document.getElementById("out").textContent = [
                r1, r2, r3, r4, rSplit, rMut, rNonObj,
            ].join("#");
            "##,
        )
        .unwrap();
        assert_eq!(out, "1|2|hi|4#5|7|yo|6#99|2|hi|4#null-err#5#5,30,20#NaN");
    }

    #[test]
    fn jit_make_object_pre_resolved_shapes_match_spec() {
        let out = run_js(
            r#"
            function makeAll(i, obj) {
                const o0 = {};
                const o1 = { a: i };
                const o2 = { a: i, b: obj };
                const o3 = { a: i, b: "s" + i, c: obj };
                const o4 = { a: i, b: i + 1, c: i + 2, d: obj };
                const o5 = { a: i, b: i + 1, c: "x", d: obj, e: i + 4 };
                return [
                    Object.keys(o0).length,
                    o1.a,
                    o2.b.v,
                    o3.b + ":" + o3.c.v,
                    o4.c + ":" + o4.d.v,
                    o5.c + ":" + o5.d.v + ":" + o5.e,
                ].join(",");
            }
            const ref = { v: 7 };
            let last = "";
            for (let i = 0; i < 40; i++) last = makeAll(i, ref);
            const first = (() => {
                const fn = new Function("i", "return { a: i, b: i + 1, c: i + 2, d: i + 3, e: i + 4 };");
                let s = 0;
                for (let i = 0; i < 32; i++) s += fn(i).e;
                return s;
            })();
            document.getElementById("out").textContent = last + "|" + first;
            "#,
        )
        .unwrap();
        assert_eq!(out, "0,39,7,s39:7,41:7,x:7:43|624");
    }

    #[test]
    fn half_a_pair_survives_adding_a_number() {
        let out = run_js(
            r#"
            function add(a, b) { return a + b; }
            const seen = new Set();
            for (let i = 0; i < 400; i++) {
                const after = add('\uD83D', i), before = add(i, '\uDE00');
                seen.add(after.charCodeAt(0) + ',' + before.charCodeAt(before.length - 1));
            }
            document.getElementById("out").textContent = [...seen].join("/");
            "#,
        )
        .unwrap();
        assert_eq!(out, "55357,56832");
    }

    #[test]
    fn jit_instanceof_and_typeof_global_fast_paths() {
        let out = run_js(
            r#"
            class Base {}
            class Sub extends Base {}
            class Other {}
            const custom = { [Symbol.hasInstance](x) { return x === 99; } };
            const proxyObj = new Proxy(new Base(), {});
            const proxyCtor = new Proxy(Base, {});
            function checkInst(v, c) { return v instanceof c; }
            function checkAll() {
                let s = 0;
                const b = new Base();
                const u = new Sub();
                for (let i = 0; i < 40; i++) {
                    if (checkInst(b, Base)) s += 1;
                    if (!checkInst(b, Sub)) s += 1;
                    if (!checkInst(b, Other)) s += 1;
                    if (checkInst(u, Base)) s += 1;
                    if (!checkInst(null, Base)) s += 1;
                    if (!checkInst(42, Base)) s += 1;
                    if (!checkInst("x", Base)) s += 1;
                    if (checkInst(99, custom)) s += 1;
                    if (!checkInst(1, custom)) s += 1;
                    if (checkInst(proxyObj, Base)) s += 1;
                    if (checkInst(b, proxyCtor)) s += 1;
                }
                let threw = false;
                try { checkInst(b, 123); } catch (e) { threw = e instanceof TypeError; }
                return s + ":" + threw;
            }

            var gNum = 42;
            var gStr = "hi";
            var gBool = true;
            var gUndef = undefined;
            var gNull = null;
            var gArr = [1];
            var gObj = {};
            function gFn() {}
            function checkTypes() {
                let out = "";
                for (let i = 0; i < 40; i++) {
                    out = [
                        typeof gNum,
                        typeof gStr,
                        typeof gBool,
                        typeof gUndef,
                        typeof gMissingName,
                        typeof gNull,
                        typeof gArr,
                        typeof gFn,
                        typeof gObj,
                    ].join(",");
                }
                return out;
            }
            function readTdz() { return typeof gTdz; }
            let tdzThrew = false;
            for (let i = 0; i < 40; i++) {
                try { readTdz(); } catch (e) { tdzThrew = e instanceof ReferenceError; }
            }
            let gTdz = 1;
            const afterTdz = readTdz();
            document.getElementById("out").textContent =
                checkAll() + "|" + checkTypes() + "|" + tdzThrew + "|" + afterTdz;
            "#,
        )
        .unwrap();
        assert_eq!(
            out,
            "440:true|number,string,boolean,undefined,undefined,object,object,function,object|true|number"
        );
    }

    #[test]
    fn jit_new_fast_path_construct_semantics() {
        let out = run_js(
            r#"
            function PrimCtor(x, mode) {
                this.x = x;
                if (mode === 0) return undefined;
                if (mode === 1) return null;
                if (mode === 2) return 42;
                if (mode === 3) return true;
                if (mode === 4) return "str-" + x;
                if (mode === 5) return Symbol("sym");
                if (mode === 6) return 12345678901234567890n;
            }
            const customObj = { kind: "obj" };
            const customArr = [1, 2];
            function ObjCtor(mode) {
                this.fallback = 9;
                if (mode === 0) return customObj;
                if (mode === 1) return customArr;
                if (mode === 2) return null;
                return undefined;
            }
            function TailCtor(x, retObj) {
                this.x = x;
                if (retObj) return this.getObj();
                return this.getPrim();
            }
            TailCtor.prototype.getPrim = function () { return "tail-" + this.x; };
            TailCtor.prototype.getObj = function () { return { wrapped: this.x }; };

            function MatCtor(x) {
                this.x = x;
                try { throw x; } catch (e) { this.caught = e; }
                return "ignored-" + x;
            }
            function MatArgCtor(x) {
                this.x = x;
                this.seen = Array.from([x, x + 1]).length;
                return 7;
            }

            function TwoArg(a, b) {
                this.a = a;
                this.b = b;
            }
            function ReassignProto(x) { this.x = x; }
            let protoCalls = 0;
            const getterProto = { fromGetter: true };
            function AccessorProtoBase(x) { this.x = x; }
            const AccessorProto = new Proxy(AccessorProtoBase, {
                get(target, prop, receiver) {
                    if (prop === "prototype") { protoCalls += 1; return getterProto; }
                    return Reflect.get(target, prop, receiver);
                }
            });
            function PrimProto(x) { this.x = x; }
            PrimProto.prototype = 42;

            function NormPoly(x) { this.tag = "n" + x; }
            class ClassPoly {
                extra = 5;
                constructor(x) { this.tag = "c" + x; }
            }
            const BoundPoly = NormPoly.bind(null, 9);
            function makePoly(Ctor, x) { return new Ctor(x); }

            let primOk = 0;
            let objOk = 0;
            let tailOk = 0;
            let matOk = 0;
            let argOk = 0;
            let protoOk = 0;
            let polyOk = 0;
            const newProto = { tag: "new" };
            for (let i = 0; i < 40; i++) {
                const p = new PrimCtor(i, i % 7);
                if (p instanceof PrimCtor && p.x === i) primOk += 1;

                const o = new ObjCtor(i % 4);
                if (i % 4 === 0 && o === customObj) objOk += 1;
                else if (i % 4 === 1 && o === customArr) objOk += 1;
                else if ((i % 4 === 2 || i % 4 === 3) && o instanceof ObjCtor && o.fallback === 9) objOk += 1;

                const tp = new TailCtor(i, false);
                const to = new TailCtor(i, true);
                if (tp instanceof TailCtor && tp.x === i && to.wrapped === i) tailOk += 1;

                const m1 = new MatCtor(i);
                const m2 = new MatArgCtor(i);
                if (m1 instanceof MatCtor && m1.x === i && m1.caught === i && m2 instanceof MatArgCtor && m2.seen === 2) matOk += 1;

                const few = new TwoArg(i);
                const excess = new TwoArg(i, i + 1, i + 2, i + 3);
                if (few.a === i && few.b === undefined && excess.a === i && excess.b === i + 1) argOk += 1;

                if (i === 20) ReassignProto.prototype = newProto;
                const rp = new ReassignProto(i);
                const ap = new AccessorProto(i);
                const pp = new PrimProto(i);
                if (
                    Object.getPrototypeOf(rp) === (i < 20 ? ReassignProto.prototype : newProto) &&
                    Object.getPrototypeOf(ap) === getterProto &&
                    Object.getPrototypeOf(pp) === Object.prototype
                ) protoOk += 1;

                const pNorm = makePoly(NormPoly, i);
                const pClass = makePoly(ClassPoly, i);
                const pBound = makePoly(BoundPoly, i);
                const pNative = makePoly(Array, 3);
                if (
                    pNorm.tag === "n" + i &&
                    pClass.tag === "c" + i && pClass.extra === 5 &&
                    pBound.tag === "n9" &&
                    Array.isArray(pNative) && pNative.length === 3
                ) polyOk += 1;
            }
            document.getElementById("out").textContent = [
                primOk, objOk, tailOk, matOk, argOk, protoOk, protoCalls, polyOk
            ].join(",");
            "#,
        )
        .unwrap();
        assert_eq!(out, "40,40,40,40,40,40,40,40");
    }

    #[test]
    fn jit_dup3_and_rotates_numbers_and_heap_values() {
        let out = run_js(
            r#"
            class Base {}
            Base.prototype.n = 5;
            class Sub extends Base {
                step(i, arr, obj, key, sKey, tag) {
                    const prevProp = obj.p++;
                    const prevIdx = arr[i]++;
                    const prevSuper = super[sKey]++;
                    super[sKey] &&= i + 1;
                    obj[key] &&= tag + i;
                    [obj[key]] = [tag + ":" + i];
                    [super[sKey]] = [tag + "s:" + i];
                    return prevProp + prevIdx + prevSuper;
                }
            }
            const sub = new Sub();
            let sum = 0;
            let lastObj = "";
            let lastSup = "";
            for (let i = 0; i < 40; i++) {
                const arr = [i, i + 1];
                const obj = { p: i, k: "v" };
                sum += sub.step(0, arr, obj, "k", "n", "t");
                lastObj = obj.k;
                lastSup = sub.n;
            }
            document.getElementById("out").textContent = [sum, lastObj, lastSup].join("|");
            "#,
        )
        .unwrap();
        let expected_sum: i64 = (0..40).map(|i| i + i + 5).sum();
        assert_eq!(out, format!("{expected_sum}|t:0|ts:0"));
    }

    #[test]
    fn jit_set_global_and_init_global_semantics() {
        let out = run_js(
            r#"
            var gVar = 1;
            let gLet = 2;
            const gConst = 3;
            function updateGlobals(n) {
                gVar = n;
                gLet = n + 10;
                return gVar + gLet;
            }
            let total = 0;
            for (let i = 0; i < 40; i++) {
                total += updateGlobals(i);
            }
            let refErr = "";
            function setUndeclaredStrict() {
                "use strict";
                noSuchGlobalVar = 1;
            }
            try {
                for (let i = 0; i < 20; i++) setUndeclaredStrict();
            } catch (e) {
                refErr = e.name;
            }
            let typeErr = "";
            function setConstGlobal() {
                gConst = 9;
            }
            try {
                for (let i = 0; i < 20; i++) setConstGlobal();
            } catch (e) {
                typeErr = e.name;
            }
            const topNonConfig = !Object.getOwnPropertyDescriptor(globalThis, "gVar").configurable;
            eval("var evalVar = 77;");
            const evalConfig = delete evalVar;
            const handlerFn = function () {};
            for (let i = 0; i < 20; i++) {
                onclick = handlerFn;
                onclick = 123;
            }
            const handlerAfterPrim = onclick === null;
            document.getElementById("out").textContent = [
                total, gVar, gLet, refErr, typeErr, topNonConfig, evalConfig, handlerAfterPrim
            ].join("|");
            "#,
        )
        .unwrap();
        let expected_total: i64 = (0..40).map(|i| i + (i + 10)).sum();
        assert_eq!(
            out,
            format!("{expected_total}|39|49|ReferenceError|TypeError|true|true|true")
        );
    }

    #[test]
    fn jit_deep_scope_closures_tdz_const_and_bindings() {
        let out = run_js(
            r#"
            function makeDeep() {
                let d7 = 10;
                const d7Obj = { v: 3 };
                const d7Const = 5;
                return (() => {
                    let s1 = 1;
                    return (() => {
                        let s2 = 2;
                        return (() => {
                            let s3 = 3;
                            return (() => {
                                let s4 = 4;
                                return (() => {
                                    let s5 = 5;
                                    return (() => {
                                        let s6 = 6;
                                        return (() => {
                                            let s7 = 7;
                                            return (i) => {
                                                const before = d7;
                                                d7 = before + 1;
                                                const p = d7Obj.v;
                                                return before + p + d7Const + s1 + s2 + s3 + s4 + s5 + s6 + s7;
                                            };
                                        })();
                                    })();
                                })();
                            })();
                        })();
                    })();
                })();
            }
            const fn = makeDeep();
            let sum = 0;
            for (let i = 0; i < 40; i++) sum += fn(i);

            function makeConstDeep() {
                const c = 1;
                return (() => { let a = 1; return (() => { let b = 1; return (() => { let d = 1;
                return (() => { let e = 1; return (() => { let f = 1; return (() => { let g = 1;
                return (() => { let h = 1; return () => { c = 2; return a+b+d+e+f+g+h; }; })(); })(); })(); })(); })(); })(); })();
            }
            let constErr = "";
            try {
                const cf = makeConstDeep();
                for (let i = 0; i < 20; i++) cf();
            } catch (e) {
                constErr = e.name;
            }

            function makeTdzDeep() {
                const read = (() => { let a = 1; return (() => { let b = 1; return (() => { let d = 1;
                return (() => { let e = 1; return (() => { let f = 1; return (() => { let g = 1;
                return (() => { let h = 1; return () => late + a+b+d+e+f+g+h; })(); })(); })(); })(); })(); })(); })();
                let late = 9;
                return read;
            }
            let tdzName = "";
            try {
                const tf = (() => {
                    const r = (() => { let a = 1; return (() => { let b = 1; return (() => { let d = 1;
                    return (() => { let e = 1; return (() => { let f = 1; return (() => { let g = 1;
                    return (() => { let h = 1; return () => late + a+b+d+e+f+g+h; })(); })(); })(); })(); })(); })(); })();
                    r();
                    let late = 9;
                    return r;
                })();
            } catch (e) {
                tdzName = e.name;
            }
            const okLate = makeTdzDeep()();

            document.getElementById("out").textContent = [sum, constErr, tdzName, okLate].join("|");
            "#,
        )
        .unwrap();
        let expected_sum: i64 = (0..40).map(|i| (10 + i) + 3 + 5 + 28).sum();
        assert_eq!(out, format!("{expected_sum}|TypeError|ReferenceError|16"));

        let document = crate::dom::Document::parse("<p id='out'></p>").expect("doc");
        let document = Rc::new(RefCell::new(document));
        let mut rt = ScriptRuntime::new(document.clone());
        let url = crate::AppUrl::parse("https://app.ceri.invalid/deep_bindings.js").expect("url");
        rt.execute_module_source(
            r#"
            export let exportedLet = 2;
            export const exportedConst = 5;
            const reader = (() => { let s1 = 1; return (() => { let s2 = 1; return (() => { let s3 = 1;
            return (() => { let s4 = 1; return (() => { let s5 = 1; return (() => { let s6 = 1;
            return (() => { let s7 = 1; return () => exportedLet + exportedConst + s1+s2+s3+s4+s5+s6+s7; })(); })(); })(); })(); })(); })(); })();
            let total = 0;
            for (let i = 0; i < 40; i++) {
                exportedLet = i;
                total += reader();
            }
            document.getElementById("out").textContent = String(total);
            "#,
            url,
        )
        .expect("module bindings");
        let out_id = document.borrow().find_element_by_id("out").unwrap();
        let mod_out = document.borrow().element_text_content(out_id).unwrap();
        let expected_mod: i64 = (0..40).map(|i| i + 5 + 7).sum();
        assert_eq!(mod_out, expected_mod.to_string());
    }

    #[test]
    fn cached_concat_str_small_int_hits_and_handles_bounds() {
        let p = JsStr::new_ascii("item_");
        let a = cached_concat_str_small_int(&p, 7);
        let b = cached_concat_str_small_int(&p, 7);
        assert!(JsStr::ptr_eq(&a, &b));
        assert_eq!(&*a, "item_7");
        let other = JsStr::new_ascii("part_");
        let c = cached_concat_str_small_int(&other, 7);
        assert_eq!(&*c, "part_7");
        let edge = cached_concat_str_small_int(&JsStr::new_ascii("0123456789abcdef"), 63);
        assert_eq!(&*edge, "0123456789abcdef63");
        let out = run_js(
            r#"
            const arr = [];
            for (let i = 0; i < 80; i++) {
                arr.push("item_" + (i & 31));
            }
            arr.push("item_" + 64);
            arr.push("item_" + -1);
            arr.push("0123456789abcdefg" + 1);
            arr.push("é_" + 3);
            document.getElementById("out").textContent = [arr[7], arr[39], arr[80], arr[81], arr[82], arr[83]].join("|");
            "#,
        )
        .unwrap();
        assert_eq!(out, "item_7|item_7|item_64|item_-1|0123456789abcdefg1|é_3");
    }
}
