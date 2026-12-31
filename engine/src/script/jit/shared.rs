// machine code every compiled function shares. each code slab starts with one copy of it, so
// functions reach it with near jumps and a page keeps its hot paths in a few cache lines.
//
// routines are either jumped to, or called when they finish without leaving compiled code. the
// unwinder expects one fixed stack depth, so a called routine takes its return address off the
// stack before it calls into rust.

use super::*;

#[derive(Clone, Copy)]
#[repr(usize)]
pub(super) enum Shared {
    Enter,
    Epilogue,
    DispatchNext,
    Return,
    ReturnChecked,
    ReturnScoped,
    Call,
    CallMethod,
    New,
    CallNative,
    CallSlow,
    NewSlow,
    TailCall,
    TailCallScoped,
    TailCallLeaf,
    TailCallSlow,
    StepOp,
    StepOpScopes,
    Safepoint,
    Headroom,
    UninitializedName,
    UninitializedReg,
    Clone,
    Drop,
    DropPair,
    Truthy,
    TruthyPop,
    StrictEqual,
    StrictEqualPop,
    LooseEqual,
    LooseEqualPop,
    ReadBinding,
    GetReplace,
    GetPush,
    GetMethod,
    GetReplaceMiss,
    GetPushMiss,
    GetMethodMiss,
    GetThisMiss,
    GetReplaceSlow,
    GetPushSlow,
    GetMethodSlow,
    SetKeep,
    SetPop,
    SetKeepMiss,
    SetPopMiss,
}

pub(super) const SHARED_COUNT: usize = Shared::SetPopMiss as usize + 1;

pub(super) struct SharedCode {
    pub(super) code: Vec<u8>,
    pub(super) offsets: [u32; SHARED_COUNT],
}

thread_local! {
    pub(super) static SHARED_CODE: Rc<SharedCode> = Rc::new(shared_code());
}

// what a property access needs once its inline cache misses
#[repr(C)]
pub(super) struct PropSite {
    pub(super) cache: *const PropIc,
    pub(super) key: *const JsStr,
    pub(super) op_pc: u32,
    pub(super) name: u32,
    pub(super) ic: u32,
}

const OFF_SITE_CACHE: i32 = offset_of!(PropSite, cache) as i32;
const OFF_SITE_KEY: i32 = offset_of!(PropSite, key) as i32;
const OFF_SITE_OP_PC: i32 = offset_of!(PropSite, op_pc) as i32;
const OFF_SITE_NAME: i32 = offset_of!(PropSite, name) as i32;
const OFF_SITE_IC: i32 = offset_of!(PropSite, ic) as i32;

// slots of JitCtx::saves. clone and drop use the first two, so their callers use the others
const SAVE_RETURN: i32 = OFF_CTX_SAVES;
const SAVE_R10: i32 = OFF_CTX_SAVES + 8;
const SAVE_OUTER_RETURN: i32 = OFF_CTX_SAVES + 16;
const SAVE_OUTER: i32 = OFF_CTX_SAVES + 24;

#[derive(Clone, Copy, PartialEq)]
enum Get {
    // the value takes the place of the receiver on top of the stack
    Replace,
    // the value is pushed
    Push,
    // the receiver is pushed, and the value on top of it
    Method,
}

fn shared_code() -> SharedCode {
    let mut asm = Asm::with_shared(16_384);
    asm.shared_entry();
    asm.shared_returns();
    asm.shared_calls();
    asm.shared_tail_calls();
    asm.shared_steps();
    asm.shared_values();
    asm.shared_truthiness();
    for (pop, strict) in [(false, true), (true, true), (false, false), (true, false)] {
        asm.shared_equality(pop, strict);
    }
    for mode in [Get::Replace, Get::Push, Get::Method] {
        asm.shared_get(mode);
        asm.shared_get_miss(mode);
    }
    asm.shared_get_this_miss();
    for pop in [false, true] {
        asm.shared_set(pop);
        asm.shared_set_miss(pop);
    }
    asm.finish();
    let offsets = std::array::from_fn(|index| {
        asm.labels[index].expect("every shared routine is bound") as u32
    });
    SharedCode {
        code: asm.code,
        offsets,
    }
}

impl Asm {
    // the labels of the shared routines come first, and stay unbound outside the shared code
    pub(super) fn with_shared(capacity: usize) -> Self {
        let mut asm = Self::new(capacity);
        asm.labels.resize(SHARED_COUNT, None);
        asm
    }

    pub(super) fn jmp_shared(&mut self, routine: Shared) {
        self.jmp(routine as usize);
    }

    pub(super) fn jcc_shared(&mut self, cc: u8, routine: Shared) {
        self.jcc(cc, routine as usize);
    }

    pub(super) fn call_shared(&mut self, routine: Shared) {
        self.emit(0xE8);
        self.fixups.push((self.code.len(), routine as usize));
        self.emit_i32(0);
    }

    fn enter(&mut self, routine: Shared) {
        while !self.code.len().is_multiple_of(16) {
            self.emit(0xCC);
        }
        self.bind(routine as usize);
    }

    fn save_return(&mut self, slot: i32) {
        self.pop(R11);
        self.mov_mem_r(R_CTX, slot, R11);
    }

    fn restore_return(&mut self, slot: i32) {
        self.mov_r_mem(R11, R_CTX, slot);
        self.push(R11);
    }

    // returns with the carry flag clear, which tells the caller the routine did its work
    fn ret_done(&mut self) {
        self.emit(0xF8);
        self.ret();
    }

    fn ret_missed(&mut self) {
        self.emit(0xF9);
        self.ret();
    }

    // checks status in EAX after a full-sync helper: 0 -> reload & continue, 4 -> tail-jump, else -> epilogue
    pub(super) fn check_helper_status(&mut self) {
        let cont = self.label();
        self.test_r32(RAX, RAX);
        self.jcc(CC_E, cont);
        self.cmp_r32_imm(RAX, STATUS_DISPATCH_NEXT as i32);
        self.jcc_shared(CC_E, Shared::DispatchNext);
        self.jmp_shared(Shared::Epilogue);
        self.bind(cont);
        self.mov_r_mem(R_SP, R_CTX, OFF_CTX_SP);
        self.mov_r_mem(R_REGS, R_CTX, OFF_CTX_REGS);
    }

    // loads cached scope slots pointer for depth < SCOPE_CACHE_DEPTH into dst, or jumps to miss
    pub(super) fn load_scope_ptr(&mut self, depth: u16, index: u16, dst: u8, miss: usize) {
        // an uncached scope has no slots, so the length says it all
        self.cmp_m64_imm(
            R_CTX,
            OFF_CTX_SCOPE_LENS + depth as i32 * 8,
            i32::from(index),
        );
        self.jcc(CC_BE, miss);
        self.mov_r_mem(dst, R_CTX, OFF_CTX_SCOPE_PTRS + depth as i32 * 8);
    }

    // clones a Value already copied into [base + disp]; tag must already be in AL. keeps R10
    pub(super) fn clone_value(&mut self, base: u8, disp: i32) {
        let done = self.label();
        self.cmp_r8_imm(RAX, VALUE_TAG_ARRAY_ITER);
        self.jcc(CC_BE, done);
        self.lea_mem(RDI, base, disp);
        self.call_shared(Shared::Clone);
        self.bind(done);
    }

    // drops a Value located at [base + disp]; tag must already be in AL. keeps R10
    pub(super) fn drop_value(&mut self, base: u8, disp: i32) {
        let done = self.label();
        self.cmp_r8_imm(RAX, VALUE_TAG_ARRAY_ITER);
        self.jcc(CC_BE, done);
        self.lea_mem(RDI, base, disp);
        self.call_shared(Shared::Drop);
        self.bind(done);
    }

    pub(super) fn drop_string(&mut self, base: u8, disp: i32) {
        self.mov_ri32(RAX, u32::from(VALUE_TAG_STRING));
        self.lea_mem(RDI, base, disp);
        self.call_shared(Shared::Drop);
    }

    // overwrites [dst_base + dst_disp] with [src_base + src_disp]; old tag must already be in AL
    // and R10 is the only base register outside the pinned ones that is kept
    pub(super) fn overwrite_slot(
        &mut self,
        dst_base: u8,
        dst_disp: i32,
        src_base: u8,
        src_disp: i32,
        clone_src: bool,
    ) {
        self.drop_value(dst_base, dst_disp);
        self.copy_value(dst_base, dst_disp, src_base, src_disp);
        if clone_src {
            self.clone_value(dst_base, dst_disp);
        }
    }

    // RCX holds a handle; leaves its entry in R8 and clobbers RAX and RDX
    pub(super) fn object_entry_lookup(&mut self, require_mut: bool, miss: usize) {
        self.mov_rr(RAX, RCX);
        self.shr_ri(RAX, 48);
        self.cmp_r16_mem(RAX, R_HEAP, OFF_HEAP_ID);
        self.jcc(CC_NE, miss);
        self.mov_rr(RAX, RCX);
        self.and_r32_imm(RAX, 0x00FF_FFFF);
        self.mov_rr(RDX, RAX);
        self.shr_r32_ri(RDX, 10);
        self.and_r32_imm(RAX, 0x3FF);
        self.mov_r_mem(R8, R_HEAP, OFF_HEAP_OBJ_CHUNKS);
        self.mov_r_sib(R8, R8, RDX, 3, 0);
        const { assert!(ENTRY_OBJ_SIZE == 64) };
        self.shl_ri(RAX, 6);
        self.add_rr(R8, RAX);
        self.cmp_m32_imm(R8, OFF_ENTRY_BORROW, 0);
        self.jcc(if require_mut { CC_NE } else { CC_L }, miss);
    }

    // the same for an array
    pub(super) fn array_entry_lookup(&mut self, require_mut: bool, miss: usize) {
        self.mov_rr(RAX, RCX);
        self.shr_ri(RAX, 48);
        self.cmp_r16_mem(RAX, R_HEAP, OFF_HEAP_ID);
        self.jcc(CC_NE, miss);
        self.mov_rr(RAX, RCX);
        self.and_r32_imm(RAX, 0x00FF_FFFF);
        self.mov_rr(RDX, RAX);
        self.shr_r32_ri(RDX, 10);
        self.and_r32_imm(RAX, 0x3FF);
        self.mov_r_mem(R8, R_HEAP, OFF_HEAP_ARR_CHUNKS);
        self.mov_r_sib(R8, R8, RDX, 3, 0);
        const { assert!(ENTRY_ARR_SIZE == 40) };
        const { assert!(std::mem::size_of::<Option<Box<ArrayExtra>>>() == 8) };
        self.lea_sib(RAX, RAX, RAX, 2, 0);
        self.shl_ri(RAX, 3);
        self.add_rr(R8, RAX);
        self.cmp_m32_imm(R8, OFF_ARR_ENTRY_BORROW, 0);
        self.jcc(if require_mut { CC_NE } else { CC_L }, miss);
    }

    // R8 holds an entry about to be written: an old one not yet marked dirty goes to miss, whose
    // helper marks it. clobbers RAX
    pub(super) fn needs_marking(&mut self, miss: usize) {
        self.movzx_r_m8(RAX, R8, 3);
        self.and_r32_imm(RAX, ((META_OLD | META_DIRTY) >> 24) as i32);
        self.cmp_r8_imm(RAX, (META_OLD >> 24) as u8);
        self.jcc(CC_E, miss);
    }

    fn shared_entry(&mut self) {
        self.enter(Shared::Enter);
        self.push(RBP);
        self.mov_rr(RBP, RSP);
        self.push(RBX);
        self.push(R12);
        self.push(R13);
        self.push(R14);
        self.push(R15);
        self.sub_ri(RSP, 56);
        self.mov_rr(R_CTX, RDI);
        self.mov_r_mem(R_RT, R_CTX, OFF_CTX_RT);
        self.mov_r_mem(R_HEAP, R_CTX, OFF_CTX_HEAP);
        self.mov_r_mem(R_SP, R_CTX, OFF_CTX_SP);
        self.mov_r_mem(R_REGS, R_CTX, OFF_CTX_REGS);
        self.jmp_r(RSI);

        // direct JIT-to-JIT tail jump: reloads sp/regs and jumps to next_target
        self.enter(Shared::DispatchNext);
        self.mov_r_mem(R_SP, R_CTX, OFF_CTX_SP);
        self.mov_r_mem(R_REGS, R_CTX, OFF_CTX_REGS);
        self.mov_r_mem(RAX, R_CTX, OFF_CTX_NEXT_TARGET);
        self.jmp_r(RAX);

        self.enter(Shared::Epilogue);
        self.mov_mem_r(R_CTX, OFF_CTX_SP, R_SP);
        self.add_ri(RSP, 56);
        self.pop(R15);
        self.pop(R14);
        self.pop(R13);
        self.pop(R12);
        self.pop(RBX);
        self.pop(RBP);
        self.ret();
    }

    // fast-frame return, then callback-reuse return, else helper_return. ESI holds the next pc.
    // `Return` is for functions that leave nothing to undo, and `ReturnScoped` for those that
    // start by pushing a scope of their own
    fn shared_returns(&mut self) {
        for routine in [Shared::Return, Shared::ReturnChecked, Shared::ReturnScoped] {
            let fast_ret = self.label();
            let slow_ret = self.label();
            let fast_drop_loop = self.label();
            let fast_drop_noncopy = self.label();
            let fast_drop_done = self.label();
            let fast_drop_this = self.label();
            let fast_construct = self.label();
            let fast_this_done = self.label();
            let fast_free_scope = self.label();
            let fast_free_scope_clear = self.label();
            let fast_free_scope_done = self.label();
            let fast_restore_scope = self.label();
            let fast_restore_deep = self.label();
            let fast_restore_meta = self.label();
            let fast_scope_done = self.label();

            self.enter(routine);
            self.cmp_m32_imm(R_CTX, OFF_CTX_FAST_DEPTH, 0);
            self.jcc(CC_NE, fast_ret);
            if matches!(routine, Shared::Return) {
                let cb_drop_loop = self.label();
                let cb_drop_noncopy = self.label();
                let cb_drop_done = self.label();
                self.cmp_m8_imm(R_CTX, OFF_CTX_CALLBACK_REUSE, 0);
                self.jcc(CC_E, slow_ret);
                self.mov_r_mem(RAX, R_CTX, OFF_CTX_TOP);
                self.cmp_r_mem(RAX, R_CTX, OFF_CTX_FRAME_FLOOR);
                self.jcc(CC_NE, slow_ret);
                self.lea_mem(RCX, R_SP, -VAL_SIZE);
                self.mov_rr(R10, R_REGS);
                self.bind(cb_drop_loop);
                self.cmp_r_r(R10, RCX);
                self.jcc(CC_AE, cb_drop_done);
                self.cmp_m8_imm(R10, 0, VALUE_TAG_ARRAY_ITER);
                self.jcc(CC_A, cb_drop_noncopy);
                self.add_ri(R10, VAL_SIZE);
                self.jmp(cb_drop_loop);
                self.bind(cb_drop_noncopy);
                self.mov_rr(RDI, R10);
                self.mov_rr(RSI, RCX);
                self.call_helper(helper_drop_range as *const () as usize);
                self.bind(cb_drop_done);
                self.copy_value(R_CTX, OFF_RUN_CALLBACK_RET, R_SP, -VAL_SIZE);
                self.mov_rr(R_SP, R_REGS);
                self.mov_ri32(RAX, STATUS_CALLBACK_DONE);
                self.jmp_shared(Shared::Epilogue);
            }

            self.bind(slow_ret);
            self.mov_mem_r(R_CTX, OFF_CTX_SP, R_SP);
            self.mov_rr(RDI, R_CTX);
            // esi already holds next_pc from the return site
            self.call_helper(helper_return as *const () as usize);
            self.cmp_r32_imm(RAX, STATUS_DISPATCH_NEXT as i32);
            self.jcc_shared(CC_E, Shared::DispatchNext);
            self.jmp_shared(Shared::Epilogue);

            self.bind(fast_ret);
            if !matches!(routine, Shared::Return) {
                self.mov_r32_mem(RAX, R_CTX, OFF_CTX_FAST_DEPTH);
                self.sub_ri(RAX, 1);
                self.mov_r_mem(R11, R_CTX, OFF_CTX_FAST_FRAMES);
                self.shl_ri(RAX, 7);
                self.add_rr(R11, RAX);
                self.mov_r32_mem(RCX, R_CTX, OFF_CTX_HANDLER_LEN);
                self.cmp_r32_mem(RCX, R11, OFF_FF_HANDLER_BASE);
                self.jcc(CC_NE, slow_ret);
                self.cmp_m8_imm(R11, OFF_FF_PENDING_COUNT, 0);
                self.jcc(CC_NE, slow_ret);
                self.mov_r32_mem(RCX, R_CTX, OFF_CTX_ITER_LEN);
                self.cmp_r32_mem(RCX, R11, OFF_FF_ITER_BASE);
                self.jcc(CC_NE, slow_ret);
            }
            self.lea_mem(RCX, R_SP, -VAL_SIZE);
            self.mov_rr(R10, R_REGS);
            self.bind(fast_drop_loop);
            self.cmp_r_r(R10, RCX);
            self.jcc(CC_AE, fast_drop_done);
            self.cmp_m8_imm(R10, 0, VALUE_TAG_ARRAY_ITER);
            self.jcc(CC_A, fast_drop_noncopy);
            self.add_ri(R10, VAL_SIZE);
            self.jmp(fast_drop_loop);
            self.bind(fast_drop_noncopy);
            self.mov_rr(RDI, R10);
            self.mov_rr(RSI, RCX);
            self.call_helper(helper_drop_range as *const () as usize);
            self.bind(fast_drop_done);
            self.mov_r32_mem(RAX, R_CTX, OFF_CTX_FAST_DEPTH);
            self.sub_ri(RAX, 1);
            self.mov_mem32_r(R_CTX, OFF_CTX_FAST_DEPTH, RAX);
            self.mov_r_mem(R11, R_CTX, OFF_CTX_FAST_FRAMES);
            self.shl_ri(RAX, 7);
            self.add_rr(R11, RAX);
            self.test_m8_imm(R11, OFF_FF_FLAGS, FF_FLAG_CONSTRUCT);
            self.jcc(CC_NE, fast_construct);
            self.cmp_m8_imm(R11, OFF_FF_CALLEE_THIS, VALUE_TAG_ARRAY_ITER);
            self.jcc(CC_A, fast_drop_this);
            self.bind(fast_this_done);
            if matches!(routine, Shared::ReturnScoped) {
                self.cmp_m64_imm(R11, OFF_FF_OWNED_SCOPE_RAW, 0);
                self.jcc(CC_NE, fast_free_scope);
                self.bind(fast_free_scope_done);
            }
            self.movzx_r_m8(RCX, R11, OFF_FF_SCOPE_RESTORE);
            self.test_r32(RCX, RCX);
            self.jcc(CC_NE, fast_restore_scope);
            self.bind(fast_scope_done);
            self.mov_r_mem(RDX, R11, OFF_FF_CALLER_RET_BASE);
            self.copy_value(RDX, 0, R_SP, -VAL_SIZE);
            self.lea_mem(R_SP, RDX, VAL_SIZE);
            self.mov_r_mem(R_REGS, R11, OFF_FF_CALLER_REGS);
            self.mov_mem_r(R_CTX, OFF_CTX_REGS, R_REGS);
            self.mov_r_mem(RAX, R11, OFF_FF_CALLER_THIS_PTR);
            self.mov_mem_r(R_CTX, OFF_CTX_THIS_PTR, RAX);
            self.movzx_r_m16(RCX, R11, OFF_FF_CALLER_MAX_PUSHES);
            self.mov_mem_r(R_CTX, OFF_CTX_MAX_PUSHES, RCX);
            self.shl_ri(RCX, 4);
            self.mov_r_mem(RAX, R_CTX, OFF_CTX_STACK_END);
            self.sub_rr(RAX, RCX);
            self.mov_mem_r(R_CTX, OFF_CTX_STACK_SAFE_LIMIT, RAX);
            self.mov_r_mem(RAX, R11, OFF_FF_CALLER_RET_TARGET);
            self.jmp_r(RAX);

            // both helpers hand the frame back
            self.bind(fast_drop_this);
            self.mov_rr(RDI, R11);
            self.call_helper(helper_drop_this as *const () as usize);
            self.mov_rr(R11, RAX);
            self.jmp(fast_this_done);

            self.bind(fast_construct);
            self.lea_mem(RDI, R_SP, -VAL_SIZE);
            self.mov_rr(RSI, R11);
            self.call_helper(helper_construct_return as *const () as usize);
            self.mov_rr(R11, RAX);
            self.jmp(fast_this_done);

            if matches!(routine, Shared::ReturnScoped) {
                self.bind(fast_free_scope);
                self.test_m8_imm(R11, OFF_FF_FLAGS, FF_FLAG_SCOPE_ESCAPED);
                self.jcc(CC_NE, fast_free_scope_clear);
                self.mov_rr(RDI, R_HEAP);
                self.mov_r_mem(RSI, R11, OFF_FF_OWNED_SCOPE_RAW);
                self.call_helper(helper_free_fast_scope as *const () as usize);
                self.mov_r32_mem(RAX, R_CTX, OFF_CTX_FAST_DEPTH);
                self.mov_r_mem(R11, R_CTX, OFF_CTX_FAST_FRAMES);
                self.shl_ri(RAX, 7);
                self.add_rr(R11, RAX);
                self.bind(fast_free_scope_clear);
                self.mov_m32_imm(R11, OFF_FF_OWNED_SCOPE_RAW, 0);
                self.mov_m32_imm(R11, OFF_FF_OWNED_SCOPE_RAW + 4, 0);
                self.mov_m8_imm(R11, OFF_FF_FLAGS, 0);
                self.jmp(fast_free_scope_done);
            }

            self.bind(fast_restore_scope);
            self.cmp_r8_imm(RCX, 2);
            self.jcc(CC_A, fast_restore_deep);
            self.mov_r_mem(RAX, R11, OFF_FF_SAVED_SCOPE_PTR0);
            self.mov_mem_r(R_CTX, OFF_CTX_SCOPE_PTRS, RAX);
            self.mov_r_mem(RAX, R11, OFF_FF_SAVED_SCOPE_LEN0);
            self.mov_mem_r(R_CTX, OFF_CTX_SCOPE_LENS, RAX);
            self.cmp_r8_imm(RCX, 1);
            self.jcc(CC_E, fast_restore_meta);
            self.mov_r_mem(RAX, R11, OFF_FF_SAVED_SCOPE_PTR1);
            self.mov_mem_r(R_CTX, OFF_CTX_SCOPE_PTRS + 8, RAX);
            self.mov_r_mem(RAX, R11, OFF_FF_SAVED_SCOPE_LEN1);
            self.mov_mem_r(R_CTX, OFF_CTX_SCOPE_LENS + 8, RAX);
            self.bind(fast_restore_meta);
            self.mov_r_mem(RAX, R11, OFF_FF_SAVED_CACHED_SCOPE_RAW);
            self.mov_mem_r(R_CTX, OFF_CTX_CACHED_SCOPE_RAW, RAX);
            self.movzx_r_m8(RAX, R11, OFF_FF_SAVED_CACHED_SCOPE_DEPTH);
            self.mov_m8_r(R_CTX, OFF_CTX_CACHED_SCOPE_DEPTH, RAX);
            self.jmp(fast_scope_done);

            self.bind(fast_restore_deep);
            self.mov_rr(RDI, R_CTX);
            self.call_helper(helper_pop_deep_scope as *const () as usize);
            self.mov_r32_mem(RAX, R_CTX, OFF_CTX_FAST_DEPTH);
            self.mov_r_mem(R11, R_CTX, OFF_CTX_FAST_FRAMES);
            self.shl_ri(RAX, 7);
            self.add_rr(R11, RAX);
            self.jmp(fast_scope_done);
        }
    }

    // ESI is the count, ECX the next pc, R8 the address to go on at and R9 the CallIcPair
    fn shared_calls(&mut self) {
        for routine in [Shared::Call, Shared::CallMethod, Shared::New] {
            let method = matches!(routine, Shared::CallMethod);
            let construct = matches!(routine, Shared::New);
            let start = self.label();
            let safepoint = self.label();
            let slow = self.label();
            let hit = self.label();
            let native = self.label();
            let scope_ok = self.label();
            let switch_scope = self.label();
            self.enter(routine);
            self.mov_r_mem(RAX, R_CTX, OFF_CTX_STEPS);
            self.cmp_r_mem(RAX, R_CTX, OFF_CTX_SAFEPOINT);
            self.jcc(CC_AE, safepoint);
            self.bind(start);
            self.mov_mem_r(RSP, SCRATCH_SAVE1, R9);
            // R10 is the first argument, which becomes the callee's first register
            self.mov_rr(RAX, RSI);
            self.shl_ri(RAX, 4);
            self.mov_rr(R10, R_SP);
            self.sub_rr(R10, RAX);
            self.cmp_m8_imm(R10, -VAL_SIZE, VALUE_TAG_OBJECT);
            self.jcc(CC_NE, slow);
            self.mov_r_mem(RAX, R10, 8 - VAL_SIZE);
            self.cmp_r_mem(RAX, R9, OFF_CALL_IC_HANDLE);
            self.jcc(CC_E, hit);
            for _ in 1..CALL_IC_ENTRIES {
                self.add_ri(R9, CALL_IC_SIZE);
                self.cmp_r_mem(RAX, R9, OFF_CALL_IC_HANDLE);
                self.jcc(CC_E, hit);
            }

            self.bind(slow);
            self.mov_r_mem(R9, RSP, SCRATCH_SAVE1);
            if construct {
                self.jmp_shared(Shared::NewSlow);
            } else {
                self.mov_ri32(RDX, u32::from(method));
                self.jmp_shared(Shared::CallSlow);

                self.bind(native);
                // an empty entry sorts below every kind of native one
                self.jcc(CC_B, slow);
                self.mov_ri32(RDX, u32::from(method));
                self.jmp_shared(Shared::CallNative);
            }

            self.bind(safepoint);
            for (slot, reg) in [RSI, RCX, R8, R9].into_iter().enumerate() {
                self.mov_mem_r(RSP, slot as i32 * 8, reg);
            }
            self.mov_mem_r(R_CTX, OFF_CTX_SP, R_SP);
            self.mov_rr(RDI, R_CTX);
            self.call_helper(helper_safepoint as *const () as usize);
            self.test_r32(RAX, RAX);
            self.jcc_shared(CC_NE, Shared::Epilogue);
            self.mov_r_mem(R_SP, R_CTX, OFF_CTX_SP);
            self.mov_r_mem(R_REGS, R_CTX, OFF_CTX_REGS);
            for (slot, reg) in [RSI, RCX, R8, R9].into_iter().enumerate() {
                self.mov_r_mem(reg, RSP, slot as i32 * 8);
            }
            self.jmp(start);

            // pure x86-64 fast-frame call (zero rust call, zero rc clone)
            self.bind(hit);
            if construct {
                self.cmp_m8_imm(R9, OFF_CALL_IC_KIND, CALL_IC_NEW_JS);
                self.jcc(CC_NE, slow);
            } else {
                self.cmp_m8_imm(R9, OFF_CALL_IC_KIND, CALL_IC_FAST_JS);
                self.jcc(CC_NE, native);
            }
            self.mov_r32_mem(RAX, R_CTX, OFF_CTX_FAST_DEPTH);
            self.cmp_r32_mem(RAX, R_CTX, OFF_CTX_FAST_LIMIT);
            self.jcc(CC_AE, slow);
            // RDI counts the scopes to switch
            self.xor_r32_rr(RDI, RDI);
            self.movzx_r_m8(RDX, R9, OFF_CALL_IC_MAX_SCOPE_DEPTH);
            self.test_r32(RDX, RDX);
            self.jcc(CC_E, scope_ok);
            self.cmp_r8_mem(RDX, R_CTX, OFF_CTX_CACHED_SCOPE_DEPTH);
            self.jcc(CC_A, switch_scope);
            self.mov_r_mem(R11, R9, OFF_CALL_IC_SCOPE_RAW);
            self.cmp_r_mem(R11, R_CTX, OFF_CTX_CACHED_SCOPE_RAW);
            self.jcc(CC_E, scope_ok);
            self.bind(switch_scope);
            self.cmp_r8_imm(RDX, 2);
            self.jcc(CC_A, slow);
            self.cmp_m64_imm(R9, OFF_CALL_IC_SCOPE_PTR0, 0);
            self.jcc(CC_E, slow);
            self.mov_rr(RDI, RDX);
            self.bind(scope_ok);

            self.movzx_r_m16(R11, R9, OFF_CALL_IC_REG_COUNT);
            self.shl_ri(R11, 4);
            self.add_rr(R11, R10);
            self.movzx_r_m16(RDX, R9, OFF_CALL_IC_MAX_PUSHES);
            self.shl_ri(RDX, 4);
            self.lea_sib(RAX, R11, RDX, 0, 0);
            self.cmp_r_mem(RAX, R_CTX, OFF_CTX_STACK_END);
            self.jcc(CC_A, slow);

            let this_at = -2 * VAL_SIZE;
            if method {
                let bound = self.label();
                let ready = self.label();
                self.test_m8_imm(R9, OFF_CALL_IC_FLAGS, CALL_IC_FLAG_BOUND_THIS);
                self.jcc(CC_NE, bound);
                self.test_m8_imm(R9, OFF_CALL_IC_FLAGS, CALL_IC_FLAG_STRICT);
                self.jcc(CC_NE, ready);
                self.cmp_m8_imm(R10, this_at, VALUE_TAG_NULL);
                self.jcc(CC_BE, slow);
                self.jmp(ready);
                self.bind(bound);
                self.cmp_m8_imm(R10, this_at, VALUE_TAG_ARRAY_ITER);
                self.jcc(CC_A, slow);
                self.bind(ready);
            }

            if construct {
                // checks the constructor's shape and that its prototype is an object, then makes
                // the instance straight in the next frame's this
                let changed = self.label();
                let made = self.label();
                self.mov_mem_r(RSP, 0, RCX);
                self.mov_mem_r(RSP, 8, R8);
                self.mov_r_mem(RCX, R10, 8 - VAL_SIZE);
                self.object_entry_lookup(false, changed);
                self.mov_r_mem(RAX, R9, OFF_CALL_IC_BOUND_THIS);
                self.cmp_r32_mem(RAX, R8, OFF_OBJ_SHAPE_ID);
                self.jcc(CC_NE, changed);
                self.shr_ri(RAX, 32);
                self.shl_ri(RAX, 4);
                self.mov_r_mem(R8, R8, OFF_OBJ_PROPS_PTR);
                self.add_rr(R8, RAX);
                self.cmp_m8_imm(R8, 0, VALUE_TAG_OBJECT);
                self.jcc(CC_NE, changed);
                for (slot, reg) in [(2, RDI), (3, R9), (4, R10), (6, R11)] {
                    self.mov_mem_r(RSP, slot * 8, reg);
                }
                self.mov_r32_mem(RDX, R_CTX, OFF_CTX_FAST_DEPTH);
                self.shl_ri(RDX, 7);
                self.mov_r_mem(RAX, R_CTX, OFF_CTX_FAST_FRAMES);
                self.add_rr(RDX, RAX);
                self.mov_rr(RDI, R_HEAP);
                self.mov_rr(RSI, R8);
                self.call_helper(helper_new_object_with_proto as *const () as usize);
                for (slot, reg) in [(0, RCX), (1, R8), (2, RDI), (3, R9), (4, R10), (6, R11)] {
                    self.mov_r_mem(reg, RSP, slot * 8);
                }
                self.movzx_r_m16(RDX, R9, OFF_CALL_IC_MAX_PUSHES);
                self.shl_ri(RDX, 4);
                self.jmp(made);

                self.bind(changed);
                self.mov_r_mem(RCX, RSP, 0);
                self.mov_r_mem(R8, RSP, 8);
                self.jmp(slow);
                self.bind(made);
            }

            // commit point: push 128-byte fast frame onto ctx.fast_frames
            self.mov_rr(RSI, RDI);
            self.mov_r32_mem(RAX, R_CTX, OFF_CTX_FAST_DEPTH);
            self.mov_rr(RDI, RAX);
            self.add_ri(RAX, 1);
            self.mov_mem32_r(R_CTX, OFF_CTX_FAST_DEPTH, RAX);
            self.shl_ri(RDI, 7);
            self.mov_r_mem(RAX, R_CTX, OFF_CTX_FAST_FRAMES);
            self.add_rr(RDI, RAX);
            if !construct {
                let unbound = self.label();
                let this_stored = self.label();
                self.test_m8_imm(R9, OFF_CALL_IC_FLAGS, CALL_IC_FLAG_BOUND_THIS);
                self.jcc(CC_E, unbound);
                self.copy_value(RDI, OFF_FF_CALLEE_THIS, R9, OFF_CALL_IC_BOUND_THIS);
                self.jmp(this_stored);
                self.bind(unbound);
                if method {
                    self.copy_value(RDI, OFF_FF_CALLEE_THIS, R10, this_at);
                } else {
                    self.mov_m8_imm(RDI, OFF_FF_CALLEE_THIS, VALUE_TAG_UNDEFINED);
                }
                self.bind(this_stored);
            }
            if method {
                self.mov_m8_imm(R10, this_at, VALUE_TAG_UNDEFINED);
            }
            self.lea_mem(RAX, R10, if method { this_at } else { -VAL_SIZE });
            self.mov_mem_r(RDI, OFF_FF_CALLER_RET_BASE, RAX);
            self.mov_mem_r(RDI, OFF_FF_CALLER_RET_TARGET, R8);
            self.mov_mem32_r(RDI, OFF_FF_CALLER_NEXT_PC, RCX);
            self.mov_mem_r(RDI, OFF_FF_CALLER_REGS, R_REGS);
            self.mov_r_mem(RAX, R_CTX, OFF_CTX_THIS_PTR);
            self.mov_mem_r(RDI, OFF_FF_CALLER_THIS_PTR, RAX);
            self.mov_mem_r(RDI, OFF_FF_CALLEE_REGS, R10);
            self.mov_r32_mem(RAX, R_CTX, OFF_CTX_MAX_PUSHES);
            self.mov_mem16_r(RDI, OFF_FF_CALLER_MAX_PUSHES, RAX);
            self.mov_m8_r(RDI, OFF_FF_SCOPE_RESTORE, RSI);
            self.mov_m32_imm(RDI, OFF_FF_OWNED_SCOPE_RAW, 0);
            self.mov_m32_imm(RDI, OFF_FF_OWNED_SCOPE_RAW + 4, 0);
            self.mov_m8_imm(
                RDI,
                OFF_FF_FLAGS,
                if construct { FF_FLAG_CONSTRUCT } else { 0 },
            );
            self.mov_m8_imm(RDI, OFF_FF_PENDING_COUNT, 0);
            self.movzx_r_m16(RAX, R9, OFF_CALL_IC_REG_COUNT);
            self.mov_mem16_r(RDI, OFF_FF_CALLEE_REG_COUNT, RAX);
            self.mov_r32_mem(RAX, R_CTX, OFF_CTX_CHAIN_LEN);
            self.mov_mem32_r(RDI, OFF_FF_CHAIN_BASE, RAX);
            self.mov_r32_mem(RAX, R_CTX, OFF_CTX_ITER_LEN);
            self.mov_mem32_r(RDI, OFF_FF_ITER_BASE, RAX);
            self.mov_r32_mem(RAX, R_CTX, OFF_CTX_HANDLER_LEN);
            self.mov_mem32_r(RDI, OFF_FF_HANDLER_BASE, RAX);

            let scope_commit_done = self.label();
            self.test_r32(RSI, RSI);
            self.jcc(CC_E, scope_commit_done);
            self.mov_r_mem(RAX, R_CTX, OFF_CTX_SCOPE_PTRS);
            self.mov_mem_r(RDI, OFF_FF_SAVED_SCOPE_PTR0, RAX);
            self.mov_r_mem(RAX, R_CTX, OFF_CTX_SCOPE_LENS);
            self.mov_mem_r(RDI, OFF_FF_SAVED_SCOPE_LEN0, RAX);
            self.mov_r_mem(RAX, R_CTX, OFF_CTX_CACHED_SCOPE_RAW);
            self.mov_mem_r(RDI, OFF_FF_SAVED_CACHED_SCOPE_RAW, RAX);
            self.movzx_r_m8(RAX, R_CTX, OFF_CTX_CACHED_SCOPE_DEPTH);
            self.mov_m8_r(RDI, OFF_FF_SAVED_CACHED_SCOPE_DEPTH, RAX);
            self.mov_r_mem(RAX, R9, OFF_CALL_IC_SCOPE_PTR0);
            self.mov_mem_r(R_CTX, OFF_CTX_SCOPE_PTRS, RAX);
            self.mov_r_mem(RAX, R9, OFF_CALL_IC_SCOPE_LEN0);
            self.mov_mem_r(R_CTX, OFF_CTX_SCOPE_LENS, RAX);
            self.mov_r_mem(RAX, R9, OFF_CALL_IC_SCOPE_RAW);
            self.mov_mem_r(R_CTX, OFF_CTX_CACHED_SCOPE_RAW, RAX);
            self.mov_m8_r(R_CTX, OFF_CTX_CACHED_SCOPE_DEPTH, RSI);
            self.cmp_r8_imm(RSI, 1);
            self.jcc(CC_E, scope_commit_done);
            self.mov_r_mem(RAX, R_CTX, OFF_CTX_SCOPE_PTRS + 8);
            self.mov_mem_r(RDI, OFF_FF_SAVED_SCOPE_PTR1, RAX);
            self.mov_r_mem(RAX, R_CTX, OFF_CTX_SCOPE_LENS + 8);
            self.mov_mem_r(RDI, OFF_FF_SAVED_SCOPE_LEN1, RAX);
            self.mov_r_mem(RAX, R9, OFF_CALL_IC_SCOPE_PTR1);
            self.mov_mem_r(R_CTX, OFF_CTX_SCOPE_PTRS + 8, RAX);
            self.mov_r_mem(RAX, R9, OFF_CALL_IC_SCOPE_LEN1);
            self.mov_mem_r(R_CTX, OFF_CTX_SCOPE_LENS + 8, RAX);
            self.bind(scope_commit_done);

            // off_ff_callee_this == 0 so rdi points directly to callee_this
            self.mov_mem_r(R_CTX, OFF_CTX_THIS_PTR, RDI);
            self.mov_r_mem(RAX, R_CTX, OFF_CTX_STACK_END);
            self.sub_rr(RAX, RDX);
            self.mov_mem_r(R_CTX, OFF_CTX_STACK_SAFE_LIMIT, RAX);
            self.shr_ri(RDX, 4);
            self.mov_mem_r(R_CTX, OFF_CTX_MAX_PUSHES, RDX);

            let fill_loop = self.label();
            let fill_done = self.label();
            self.cmp_r_r(R_SP, R11);
            self.jcc(CC_AE, fill_done);
            self.bind(fill_loop);
            self.mov_m8_imm(R_SP, 0, VALUE_TAG_UNDEFINED);
            self.add_ri(R_SP, VAL_SIZE);
            self.cmp_r_r(R_SP, R11);
            self.jcc(CC_B, fill_loop);
            self.bind(fill_done);

            self.mov_rr(R_REGS, R10);
            self.mov_mem_r(R_CTX, OFF_CTX_REGS, R_REGS);
            self.mov_rr(R_SP, R11);
            self.mov_r_mem(RAX, R9, OFF_CALL_IC_TARGET_PTR);
            self.jmp_r(RAX);
        }

        // ESI is the count, EDX whether it is a method, ECX the next pc, R8 the address to go on
        // at and R9 the matched CallIc
        self.enter(Shared::CallNative);
        let check_generic_native = self.label();
        let do_scoped_ic = self.label();
        let leaf_miss = self.label();
        let do_helper_native = self.label();
        self.cmp_m8_imm(R9, OFF_CALL_IC_KIND, CALL_IC_LEAF_FN);
        self.jcc(CC_A, do_scoped_ic);
        self.jcc(CC_NE, check_generic_native);
        self.mov_mem_r(RSP, 0, R8);
        self.mov_mem_r(RSP, 8, R9);
        self.mov_mem_r(RSP, 16, RSI);
        self.mov_mem_r(RSP, 24, RDX);
        self.mov_mem_r(RSP, 32, RCX);
        self.mov_mem_r(R_CTX, OFF_CTX_SP, R_SP);
        self.mov_rr(RDI, R_CTX);
        self.mov_r_mem(RCX, R9, OFF_CALL_IC_SCOPE_RAW);
        self.mov_r_mem(RAX, R9, OFF_CALL_IC_TARGET_PTR);
        self.call_r(RAX);
        self.test_r32(RAX, RAX);
        self.jcc(CC_E, leaf_miss);
        self.mov_r_mem(R_SP, R_CTX, OFF_CTX_SP);
        self.mov_r_mem(RAX, RSP, 0);
        self.jmp_r(RAX);

        self.bind(leaf_miss);
        self.mov_r_mem(R8, RSP, 0);
        self.mov_r_mem(R9, RSP, 8);
        self.mov_r_mem(RSI, RSP, 16);
        self.mov_r_mem(RDX, RSP, 24);
        self.mov_r_mem(RCX, RSP, 32);
        self.jmp(do_helper_native);

        self.bind(do_scoped_ic);
        self.mov_mem_r(RSP, 0, R8);
        self.mov_mem_r(R_CTX, OFF_CTX_SP, R_SP);
        self.mov_rr(RDI, R_CTX);
        self.call_helper(helper_call_scoped_ic as *const () as usize);
        self.check_helper_status();
        self.mov_r_mem(RAX, RSP, 0);
        self.jmp_r(RAX);

        self.bind(check_generic_native);
        self.mov_mem_r(RSP, 0, R8);
        self.mov_mem_r(R_CTX, OFF_CTX_SP, R_SP);
        self.bind(do_helper_native);
        self.mov_rr(RDI, R_CTX);
        self.mov_r_mem(R9, R9, OFF_CALL_IC_SCOPE_RAW);
        self.call_helper(helper_call_native as *const () as usize);
        self.check_helper_status();
        self.mov_r_mem(RAX, RSP, 0);
        self.jmp_r(RAX);

        self.enter(Shared::CallSlow);
        self.mov_mem_r(RSP, 0, R8);
        self.mov_mem_r(R_CTX, OFF_CTX_SP, R_SP);
        self.mov_rr(RDI, R_CTX);
        self.call_helper(helper_call as *const () as usize);
        self.check_helper_status();
        self.mov_r_mem(RAX, RSP, 0);
        self.jmp_r(RAX);

        self.enter(Shared::NewSlow);
        self.mov_mem_r(RSP, 0, R8);
        self.mov_mem_r(RSP, 8, RCX);
        self.mov_mem_r(R_CTX, OFF_CTX_SP, R_SP);
        self.mov_rr(RDI, R_CTX);
        self.mov_rr(RDX, RCX);
        self.mov_rr(RCX, R8);
        self.mov_rr(R8, R9);
        self.call_helper(helper_new as *const () as usize);
        self.cmp_r32_imm(RAX, STATUS_DISPATCH_NEXT as i32);
        self.jcc_shared(CC_E, Shared::DispatchNext);
        self.mov_r_mem(R11, RSP, 0);
        self.mov_r_mem(RSI, RSP, 8);
        self.sub_ri(RSI, 1);
        self.jmp_shared(Shared::StepOp);
    }

    // ESI is the count, EDX the pc, RCX the address to go on at and R8 the CallIcPair. the frame
    // is reused in place; `own_scope` frees the scope the running function pushed for itself
    fn shared_tail_calls(&mut self) {
        for (routine, own_scope) in [(Shared::TailCall, false), (Shared::TailCallScoped, true)] {
            self.shared_tail_call(routine, own_scope);
        }

        // shared leaf-native and scoped-ic tail call path (only reached when fast_depth > 0)
        // inputs: R9=matched CallIc, RSI=count, RDX=op_pc, RCX=next_label, R8=call_ic_pair_ptr
        let do_scoped_ic = self.label();
        let leaf_miss = self.label();
        self.enter(Shared::TailCallLeaf);
        self.cmp_m8_imm(R9, OFF_CALL_IC_KIND, CALL_IC_LEAF_FN);
        self.jcc(CC_A, do_scoped_ic);
        self.jcc_shared(CC_NE, Shared::TailCallSlow);
        self.mov_mem_r(RSP, 0, RSI);
        self.mov_mem_r(RSP, 8, RDX);
        self.mov_mem_r(RSP, 16, RCX);
        self.mov_mem_r(RSP, 24, R8);
        self.mov_mem_r(R_CTX, OFF_CTX_SP, R_SP);
        self.mov_rr(RDI, R_CTX);
        self.mov_ri32(RDX, 1);
        self.mov_r_mem(RCX, R9, OFF_CALL_IC_SCOPE_RAW);
        self.mov_r_mem(RAX, R9, OFF_CALL_IC_TARGET_PTR);
        self.call_r(RAX);
        self.test_r32(RAX, RAX);
        self.jcc(CC_E, leaf_miss);
        self.mov_r_mem(R_SP, R_CTX, OFF_CTX_SP);
        self.mov_r_mem(RSI, RSP, 8);
        self.add_ri(RSI, 1);
        self.jmp_shared(Shared::ReturnChecked);

        self.bind(do_scoped_ic);
        self.mov_mem_r(RSP, 0, RCX);
        self.mov_mem_r(R_CTX, OFF_CTX_SP, R_SP);
        self.mov_rr(RDI, R_CTX);
        self.call_helper(helper_tail_call_scoped_ic as *const () as usize);
        self.check_helper_status();
        self.mov_r_mem(RAX, RSP, 0);
        self.jmp_r(RAX);

        self.bind(leaf_miss);
        self.mov_r_mem(RSI, RSP, 0);
        self.mov_r_mem(RDX, RSP, 8);
        self.mov_r_mem(RCX, RSP, 16);
        self.mov_r_mem(R8, RSP, 24);

        self.bind(Shared::TailCallSlow as usize);
        self.mov_mem_r(RSP, 0, RCX);
        self.mov_mem_r(R_CTX, OFF_CTX_SP, R_SP);
        self.mov_rr(RDI, R_CTX);
        self.call_helper(helper_tail_call as *const () as usize);
        self.check_helper_status();
        self.mov_r_mem(RAX, RSP, 0);
        self.jmp_r(RAX);
    }

    fn shared_tail_call(&mut self, routine: Shared, own_scope: bool) {
        let drop_loop = self.label();
        let drop_noncopy = self.label();
        let drop_done = self.label();
        let drop_old_this = self.label();
        let old_this_done = self.label();
        let load_stack_this = self.label();
        let this_stored = self.label();
        let copy_loop = self.label();
        let copy_done = self.label();
        let fill_loop = self.label();
        let fill_done = self.label();
        let scope_done = self.label();
        let switch2 = self.label();
        let install1 = self.label();
        let save_only1 = self.label();
        let install2 = self.label();
        let slow = self.label();
        let hit = self.label();
        let leaf = self.label();
        let scope_ok = self.label();
        let switch_scope = self.label();
        let inputs = [RSI, RDX, RCX, R8];
        self.enter(routine);
        for (slot, reg) in inputs.into_iter().enumerate() {
            self.mov_mem_r(RSP, slot as i32 * 8, reg);
        }
        self.cmp_m32_imm(R_CTX, OFF_CTX_FAST_DEPTH, 0);
        self.jcc(CC_E, slow);
        self.mov_rr(RAX, RSI);
        self.shl_ri(RAX, 4);
        self.mov_rr(R10, R_SP);
        self.sub_rr(R10, RAX);
        self.cmp_m8_imm(R10, -VAL_SIZE, VALUE_TAG_OBJECT);
        self.jcc(CC_NE, slow);
        self.mov_rr(R9, R8);
        self.mov_r_mem(RAX, R10, 8 - VAL_SIZE);
        self.cmp_r_mem(RAX, R9, OFF_CALL_IC_HANDLE);
        self.jcc(CC_E, hit);
        for _ in 1..CALL_IC_ENTRIES {
            self.add_ri(R9, CALL_IC_SIZE);
            self.cmp_r_mem(RAX, R9, OFF_CALL_IC_HANDLE);
            self.jcc(CC_E, hit);
        }
        self.bind(slow);
        for (slot, reg) in inputs.into_iter().enumerate() {
            self.mov_r_mem(reg, RSP, slot as i32 * 8);
        }
        self.jmp_shared(Shared::TailCallSlow);
        self.bind(leaf);
        self.jmp_shared(Shared::TailCallLeaf);

        self.bind(hit);
        self.cmp_m8_imm(R9, OFF_CALL_IC_KIND, CALL_IC_FAST_JS);
        self.jcc(CC_NE, leaf);
        self.xor_r32_rr(RSI, RSI);
        self.movzx_r_m8(RDX, R9, OFF_CALL_IC_MAX_SCOPE_DEPTH);
        self.test_r32(RDX, RDX);
        self.jcc(CC_E, scope_ok);
        self.cmp_r8_mem(RDX, R_CTX, OFF_CTX_CACHED_SCOPE_DEPTH);
        self.jcc(CC_A, switch_scope);
        self.mov_r_mem(RCX, R9, OFF_CALL_IC_SCOPE_RAW);
        self.cmp_r_mem(RCX, R_CTX, OFF_CTX_CACHED_SCOPE_RAW);
        self.jcc(CC_E, scope_ok);
        self.bind(switch_scope);
        self.cmp_r8_imm(RDX, 2);
        self.jcc(CC_A, slow);
        self.cmp_m64_imm(R9, OFF_CALL_IC_SCOPE_PTR0, 0);
        self.jcc(CC_E, slow);
        self.mov_rr(RSI, RDX);
        self.bind(scope_ok);

        self.mov_r32_mem(RDI, R_CTX, OFF_CTX_FAST_DEPTH);
        self.sub_ri(RDI, 1);
        self.shl_ri(RDI, 7);
        self.mov_r_mem(RAX, R_CTX, OFF_CTX_FAST_FRAMES);
        self.add_rr(RDI, RAX);
        self.test_m8_imm(RDI, OFF_FF_FLAGS, FF_FLAG_CONSTRUCT);
        self.jcc(CC_NE, slow);
        if !own_scope {
            self.cmp_m64_imm(RDI, OFF_FF_OWNED_SCOPE_RAW, 0);
            self.jcc(CC_NE, slow);
        }
        self.mov_r32_mem(RAX, R_CTX, OFF_CTX_HANDLER_LEN);
        self.cmp_r32_mem(RAX, RDI, OFF_FF_HANDLER_BASE);
        self.jcc(CC_NE, slow);
        self.cmp_m8_imm(RDI, OFF_FF_PENDING_COUNT, 0);
        self.jcc(CC_NE, slow);
        self.mov_r32_mem(RAX, R_CTX, OFF_CTX_ITER_LEN);
        self.cmp_r32_mem(RAX, RDI, OFF_FF_ITER_BASE);
        self.jcc(CC_NE, slow);

        let this_at = -2 * VAL_SIZE;
        let bound = self.label();
        let ready = self.label();
        self.test_m8_imm(R9, OFF_CALL_IC_FLAGS, CALL_IC_FLAG_BOUND_THIS);
        self.jcc(CC_NE, bound);
        self.test_m8_imm(R9, OFF_CALL_IC_FLAGS, CALL_IC_FLAG_STRICT);
        self.jcc(CC_NE, ready);
        self.cmp_m8_imm(R10, this_at, VALUE_TAG_NULL);
        self.jcc(CC_BE, slow);
        self.jmp(ready);
        self.bind(bound);
        self.cmp_m8_imm(R10, this_at, VALUE_TAG_ARRAY_ITER);
        self.jcc(CC_A, slow);
        self.bind(ready);

        // R10 becomes the callee's registers, R11 its stack and RDX the bytes it may push
        self.mov_r_mem(R10, RDI, OFF_FF_CALLER_RET_BASE);
        self.add_ri(R10, VAL_SIZE);
        self.movzx_r_m16(R11, R9, OFF_CALL_IC_REG_COUNT);
        self.shl_ri(R11, 4);
        self.add_rr(R11, R10);
        self.movzx_r_m16(RDX, R9, OFF_CALL_IC_MAX_PUSHES);
        self.shl_ri(RDX, 4);
        self.lea_sib(RAX, R11, RDX, 0, 0);
        self.cmp_r_mem(RAX, R_CTX, OFF_CTX_STACK_END);
        self.jcc(CC_A, slow);
        self.mov_r_mem(RCX, RSP, 0);

        self.mov_rr(R8, RCX);
        self.shl_ri(R8, 4);
        self.mov_rr(RAX, R_SP);
        self.sub_rr(RAX, R8);
        self.lea_mem(R8, RAX, -2 * VAL_SIZE);
        self.mov_rr(RAX, R_REGS);
        self.bind(drop_loop);
        self.cmp_r_r(RAX, R8);
        self.jcc(CC_AE, drop_done);
        self.cmp_m8_imm(RAX, 0, VALUE_TAG_ARRAY_ITER);
        self.jcc(CC_A, drop_noncopy);
        self.add_ri(RAX, VAL_SIZE);
        self.jmp(drop_loop);

        self.bind(drop_done);
        self.cmp_m8_imm(RDI, OFF_FF_CALLEE_THIS, VALUE_TAG_ARRAY_ITER);
        self.jcc(CC_A, drop_old_this);
        self.bind(old_this_done);

        self.test_m8_imm(R9, OFF_CALL_IC_FLAGS, CALL_IC_FLAG_BOUND_THIS);
        self.jcc(CC_E, load_stack_this);
        self.copy_value(RDI, OFF_FF_CALLEE_THIS, R9, OFF_CALL_IC_BOUND_THIS);
        self.jmp(this_stored);
        self.bind(load_stack_this);
        self.copy_value(RDI, OFF_FF_CALLEE_THIS, R8, 0);
        self.bind(this_stored);

        // store callee handle at caller_return_base (new_regs - VAL_SIZE) for materialization
        self.copy_value(R10, -VAL_SIZE, R8, VAL_SIZE);

        self.add_ri(R8, 2 * VAL_SIZE);
        self.mov_rr(RAX, R10);
        self.test_r32(RCX, RCX);
        self.jcc(CC_E, copy_done);
        self.bind(copy_loop);
        // the old registers are done with, so their pointer can hold each tag
        self.movzx_r_m8(R_REGS, R8, 0);
        self.movsd_load(XMM0, R8, 8);
        self.mov_m8_r(RAX, 0, R_REGS);
        self.movsd_store(RAX, 8, XMM0);
        self.add_ri(R8, VAL_SIZE);
        self.add_ri(RAX, VAL_SIZE);
        self.sub_ri(RCX, 1);
        self.jcc(CC_NE, copy_loop);
        self.bind(copy_done);

        self.cmp_r_r(RAX, R11);
        self.jcc(CC_AE, fill_done);
        self.bind(fill_loop);
        self.mov_m8_imm(RAX, 0, VALUE_TAG_UNDEFINED);
        self.add_ri(RAX, VAL_SIZE);
        self.cmp_r_r(RAX, R11);
        self.jcc(CC_B, fill_loop);
        self.bind(fill_done);

        if own_scope {
            let scope_clear_only = self.label();
            let owned_freed = self.label();
            self.cmp_m64_imm(RDI, OFF_FF_OWNED_SCOPE_RAW, 0);
            self.jcc(CC_E, owned_freed);
            self.test_m8_imm(RDI, OFF_FF_FLAGS, FF_FLAG_SCOPE_ESCAPED);
            self.jcc(CC_NE, scope_clear_only);
            self.mov_mem_r(RSP, SCRATCH_VAL, RDI);
            self.mov_mem_r(RSP, SCRATCH_VAL + 8, R9);
            self.mov_mem_r(RSP, SCRATCH_TMP, RSI);
            self.mov_mem_r(RSP, SCRATCH_TMP + 8, R11);
            self.mov_mem_r(RSP, SCRATCH_SAVE0, RDX);
            self.mov_mem_r(RSP, SCRATCH_SAVE1, R10);
            self.mov_r_mem(RSI, RDI, OFF_FF_OWNED_SCOPE_RAW);
            self.mov_rr(RDI, R_HEAP);
            self.call_helper(helper_free_fast_scope as *const () as usize);
            self.mov_r_mem(RDI, RSP, SCRATCH_VAL);
            self.mov_r_mem(R9, RSP, SCRATCH_VAL + 8);
            self.mov_r_mem(RSI, RSP, SCRATCH_TMP);
            self.mov_r_mem(R11, RSP, SCRATCH_TMP + 8);
            self.mov_r_mem(RDX, RSP, SCRATCH_SAVE0);
            self.mov_r_mem(R10, RSP, SCRATCH_SAVE1);
            self.bind(scope_clear_only);
            self.mov_m32_imm(RDI, OFF_FF_OWNED_SCOPE_RAW, 0);
            self.mov_m32_imm(RDI, OFF_FF_OWNED_SCOPE_RAW + 4, 0);
            self.mov_m8_imm(RDI, OFF_FF_FLAGS, 0);
            self.bind(owned_freed);
        }

        self.test_r32(RSI, RSI);
        self.jcc(CC_E, scope_done);
        self.movzx_r_m8(RCX, RDI, OFF_FF_SCOPE_RESTORE);
        self.cmp_r8_imm(RSI, 1);
        self.jcc(CC_NE, switch2);
        self.test_r32(RCX, RCX);
        self.jcc(CC_NE, install1);
        self.mov_r_mem(RAX, R_CTX, OFF_CTX_SCOPE_PTRS);
        self.mov_mem_r(RDI, OFF_FF_SAVED_SCOPE_PTR0, RAX);
        self.mov_r_mem(RAX, R_CTX, OFF_CTX_SCOPE_LENS);
        self.mov_mem_r(RDI, OFF_FF_SAVED_SCOPE_LEN0, RAX);
        self.mov_r_mem(RAX, R_CTX, OFF_CTX_CACHED_SCOPE_RAW);
        self.mov_mem_r(RDI, OFF_FF_SAVED_CACHED_SCOPE_RAW, RAX);
        self.movzx_r_m8(RAX, R_CTX, OFF_CTX_CACHED_SCOPE_DEPTH);
        self.mov_m8_r(RDI, OFF_FF_SAVED_CACHED_SCOPE_DEPTH, RAX);
        self.mov_m8_imm(RDI, OFF_FF_SCOPE_RESTORE, 1);
        self.bind(install1);
        self.mov_r_mem(RAX, R9, OFF_CALL_IC_SCOPE_PTR0);
        self.mov_mem_r(R_CTX, OFF_CTX_SCOPE_PTRS, RAX);
        self.mov_r_mem(RAX, R9, OFF_CALL_IC_SCOPE_LEN0);
        self.mov_mem_r(R_CTX, OFF_CTX_SCOPE_LENS, RAX);
        self.mov_r_mem(RAX, R9, OFF_CALL_IC_SCOPE_RAW);
        self.mov_mem_r(R_CTX, OFF_CTX_CACHED_SCOPE_RAW, RAX);
        self.mov_m8_imm(R_CTX, OFF_CTX_CACHED_SCOPE_DEPTH, 1);
        self.jmp(scope_done);

        self.bind(switch2);
        self.cmp_r8_imm(RCX, 2);
        self.jcc(CC_AE, install2);
        self.test_r32(RCX, RCX);
        self.jcc(CC_NE, save_only1);
        self.mov_r_mem(RAX, R_CTX, OFF_CTX_SCOPE_PTRS);
        self.mov_mem_r(RDI, OFF_FF_SAVED_SCOPE_PTR0, RAX);
        self.mov_r_mem(RAX, R_CTX, OFF_CTX_SCOPE_LENS);
        self.mov_mem_r(RDI, OFF_FF_SAVED_SCOPE_LEN0, RAX);
        self.mov_r_mem(RAX, R_CTX, OFF_CTX_CACHED_SCOPE_RAW);
        self.mov_mem_r(RDI, OFF_FF_SAVED_CACHED_SCOPE_RAW, RAX);
        self.movzx_r_m8(RAX, R_CTX, OFF_CTX_CACHED_SCOPE_DEPTH);
        self.mov_m8_r(RDI, OFF_FF_SAVED_CACHED_SCOPE_DEPTH, RAX);
        self.bind(save_only1);
        self.mov_r_mem(RAX, R_CTX, OFF_CTX_SCOPE_PTRS + 8);
        self.mov_mem_r(RDI, OFF_FF_SAVED_SCOPE_PTR1, RAX);
        self.mov_r_mem(RAX, R_CTX, OFF_CTX_SCOPE_LENS + 8);
        self.mov_mem_r(RDI, OFF_FF_SAVED_SCOPE_LEN1, RAX);
        self.mov_m8_imm(RDI, OFF_FF_SCOPE_RESTORE, 2);
        self.bind(install2);
        self.mov_r_mem(RAX, R9, OFF_CALL_IC_SCOPE_PTR0);
        self.mov_mem_r(R_CTX, OFF_CTX_SCOPE_PTRS, RAX);
        self.mov_r_mem(RAX, R9, OFF_CALL_IC_SCOPE_LEN0);
        self.mov_mem_r(R_CTX, OFF_CTX_SCOPE_LENS, RAX);
        self.mov_r_mem(RAX, R9, OFF_CALL_IC_SCOPE_PTR1);
        self.mov_mem_r(R_CTX, OFF_CTX_SCOPE_PTRS + 8, RAX);
        self.mov_r_mem(RAX, R9, OFF_CALL_IC_SCOPE_LEN1);
        self.mov_mem_r(R_CTX, OFF_CTX_SCOPE_LENS + 8, RAX);
        self.mov_r_mem(RAX, R9, OFF_CALL_IC_SCOPE_RAW);
        self.mov_mem_r(R_CTX, OFF_CTX_CACHED_SCOPE_RAW, RAX);
        self.mov_m8_imm(R_CTX, OFF_CTX_CACHED_SCOPE_DEPTH, 2);
        self.bind(scope_done);

        self.mov_mem_r(RDI, OFF_FF_CALLEE_REGS, R10);
        self.movzx_r_m16(RAX, R9, OFF_CALL_IC_REG_COUNT);
        self.mov_mem16_r(RDI, OFF_FF_CALLEE_REG_COUNT, RAX);
        self.mov_mem_r(R_CTX, OFF_CTX_THIS_PTR, RDI);
        self.mov_r_mem(RAX, R_CTX, OFF_CTX_STACK_END);
        self.sub_rr(RAX, RDX);
        self.mov_mem_r(R_CTX, OFF_CTX_STACK_SAFE_LIMIT, RAX);
        self.shr_ri(RDX, 4);
        self.mov_mem_r(R_CTX, OFF_CTX_MAX_PUSHES, RDX);
        self.mov_rr(R_REGS, R10);
        self.mov_mem_r(R_CTX, OFF_CTX_REGS, R_REGS);
        self.mov_rr(R_SP, R11);
        self.mov_r_mem(RAX, R9, OFF_CALL_IC_TARGET_PTR);
        self.jmp_r(RAX);

        self.bind(drop_noncopy);
        self.mov_mem_r(RSP, SCRATCH_VAL, RDI);
        self.mov_mem_r(RSP, SCRATCH_VAL + 8, R9);
        self.mov_mem_r(RSP, SCRATCH_TMP, RSI);
        self.mov_mem_r(RSP, SCRATCH_TMP + 8, R11);
        self.mov_mem_r(RSP, SCRATCH_SAVE0, RDX);
        self.mov_mem_r(RSP, SCRATCH_SAVE1, RCX);
        self.mov_mem_r(RSP, SCRATCH_SAVE2, R8);
        self.mov_rr(RDI, RAX);
        self.mov_rr(RSI, R8);
        self.call_helper(helper_drop_range as *const () as usize);
        self.mov_r_mem(RDI, RSP, SCRATCH_VAL);
        self.mov_r_mem(R9, RSP, SCRATCH_VAL + 8);
        self.mov_r_mem(RSI, RSP, SCRATCH_TMP);
        self.mov_r_mem(R11, RSP, SCRATCH_TMP + 8);
        self.mov_r_mem(RDX, RSP, SCRATCH_SAVE0);
        self.mov_r_mem(RCX, RSP, SCRATCH_SAVE1);
        self.mov_r_mem(R8, RSP, SCRATCH_SAVE2);
        self.mov_r_mem(R10, RDI, OFF_FF_CALLER_RET_BASE);
        self.add_ri(R10, VAL_SIZE);
        self.jmp(drop_done);

        self.bind(drop_old_this);
        self.mov_mem_r(RSP, SCRATCH_VAL, RDI);
        self.mov_mem_r(RSP, SCRATCH_VAL + 8, R9);
        self.mov_mem_r(RSP, SCRATCH_TMP, RSI);
        self.mov_mem_r(RSP, SCRATCH_TMP + 8, R11);
        self.mov_mem_r(RSP, SCRATCH_SAVE0, RDX);
        self.mov_mem_r(RSP, SCRATCH_SAVE1, RCX);
        self.mov_mem_r(RSP, SCRATCH_SAVE2, R8);
        self.call_helper(helper_drop_in_place as *const () as usize);
        self.mov_r_mem(RDI, RSP, SCRATCH_VAL);
        self.mov_r_mem(R9, RSP, SCRATCH_VAL + 8);
        self.mov_r_mem(RSI, RSP, SCRATCH_TMP);
        self.mov_r_mem(R11, RSP, SCRATCH_TMP + 8);
        self.mov_r_mem(RDX, RSP, SCRATCH_SAVE0);
        self.mov_r_mem(RCX, RSP, SCRATCH_SAVE1);
        self.mov_r_mem(R8, RSP, SCRATCH_SAVE2);
        self.mov_r_mem(R10, RDI, OFF_FF_CALLER_RET_BASE);
        self.add_ri(R10, VAL_SIZE);
        self.jmp(old_this_done);
    }

    // each takes the pc in ESI and the address to go on at in R11
    fn shared_steps(&mut self) {
        for (routine, refresh_scopes) in [(Shared::StepOp, 0), (Shared::StepOpScopes, 1)] {
            self.enter(routine);
            self.mov_mem_r(RSP, SCRATCH_TMP, R11);
            self.mov_mem_r(R_CTX, OFF_CTX_SP, R_SP);
            self.mov_rr(RDI, R_CTX);
            self.mov_ri32(RDX, refresh_scopes);
            self.call_helper(helper_step_op as *const () as usize);
            self.check_helper_status();
            self.jmp_mem(RSP, SCRATCH_TMP);
        }

        self.enter(Shared::Safepoint);
        self.mov_mem_r(RSP, SCRATCH_TMP, R11);
        self.mov_mem_r(R_CTX, OFF_CTX_SP, R_SP);
        self.mov_rr(RDI, R_CTX);
        self.call_helper(helper_safepoint as *const () as usize);
        self.test_r32(RAX, RAX);
        self.jcc_shared(CC_NE, Shared::Epilogue);
        self.mov_r_mem(R_SP, R_CTX, OFF_CTX_SP);
        self.mov_r_mem(R_REGS, R_CTX, OFF_CTX_REGS);
        self.jmp_mem(RSP, SCRATCH_TMP);

        self.enter(Shared::Headroom);
        self.mov_mem_r(RSP, SCRATCH_TMP, R11);
        self.mov_mem_r(R_CTX, OFF_CTX_SP, R_SP);
        self.mov_rr(RDI, R_CTX);
        self.call_helper(helper_reserve_headroom as *const () as usize);
        self.mov_r_mem(R_SP, R_CTX, OFF_CTX_SP);
        self.mov_r_mem(R_REGS, R_CTX, OFF_CTX_REGS);
        self.jmp_mem(RSP, SCRATCH_TMP);

        // ESI names what was read too early and ECX is the next pc
        for (routine, from_layout) in [
            (Shared::UninitializedName, 0),
            (Shared::UninitializedReg, 1),
        ] {
            self.enter(routine);
            self.mov_mem_r(R_CTX, OFF_CTX_SP, R_SP);
            self.mov_rr(RDI, R_CTX);
            self.mov_ri32(RDX, from_layout);
            self.call_helper(helper_tdz_reg as *const () as usize);
            self.jmp_shared(Shared::Epilogue);
        }

        // pushes what the module binding at RDI holds, or leaves the read to the interpreter
        self.enter(Shared::ReadBinding);
        let empty = self.label();
        self.mov_mem_r(RSP, SCRATCH_TMP, R11);
        self.mov_mem_r(RSP, SCRATCH_TMP + 8, RSI);
        self.mov_rr(RSI, R_SP);
        self.call_helper(helper_read_binding as *const () as usize);
        self.test_r32(RAX, RAX);
        self.jcc(CC_E, empty);
        self.add_ri(R_SP, VAL_SIZE);
        self.jmp_mem(RSP, SCRATCH_TMP);
        self.bind(empty);
        self.mov_r_mem(R11, RSP, SCRATCH_TMP);
        self.mov_r_mem(RSI, RSP, SCRATCH_TMP + 8);
        self.jmp_shared(Shared::StepOp);
    }

    fn shared_values(&mut self) {
        let clone_in_place = helper_clone_in_place as *const () as usize;
        let drop_in_place = helper_drop_in_place as *const () as usize;
        for (routine, helper) in [
            (Shared::Clone, clone_in_place),
            (Shared::Drop, drop_in_place),
        ] {
            let counted = self.label();
            let slow = self.label();
            // RDI points at the value and AL holds its tag, above the ones that are only bits
            self.enter(routine);
            self.cmp_r8_imm(RAX, VALUE_TAG_STRING);
            self.jcc(CC_E, counted);
            self.cmp_r8_imm(RAX, VALUE_TAG_SYMBOL);
            self.jcc(CC_NE, slow);
            self.bind(counted);
            self.mov_r_mem(RCX, RDI, 8);
            if matches!(routine, Shared::Clone) {
                self.add_m32_imm(RCX, 0, 1);
                self.ret_done();
            } else {
                let last = self.label();
                self.sub_m32_imm(RCX, 0, 1);
                self.jcc(CC_E, last);
                self.ret_done();
                self.bind(last);
                self.add_m32_imm(RCX, 0, 1);
            }
            self.bind(slow);
            self.save_return(SAVE_RETURN);
            self.mov_mem_r(R_CTX, SAVE_R10, R10);
            self.call_helper(helper);
            self.mov_r_mem(R10, R_CTX, SAVE_R10);
            self.restore_return(SAVE_RETURN);
            self.ret_done();
        }

        // drops the two values on top of the stack and keeps RAX
        self.enter(Shared::DropPair);
        let counted = self.label();
        self.movzx_r_m8(RCX, R_SP, -VAL_SIZE);
        self.movzx_r_m8(RDX, R_SP, -2 * VAL_SIZE);
        self.or_r32_rr(RCX, RDX);
        // (tag_l | tag_r) <= 7 iff both operands are Copy (VALUE_TAG_ARRAY_ITER == 7)
        self.cmp_r8_imm(RCX, VALUE_TAG_ARRAY_ITER);
        self.jcc(CC_A, counted);
        self.sub_ri(R_SP, 2 * VAL_SIZE);
        self.ret_done();
        self.bind(counted);
        self.save_return(SAVE_OUTER_RETURN);
        self.mov_mem_r(R_CTX, SAVE_OUTER, RAX);
        for disp in [-VAL_SIZE, -2 * VAL_SIZE] {
            self.movzx_r_m8(RAX, R_SP, disp);
            self.drop_value(R_SP, disp);
        }
        self.sub_ri(R_SP, 2 * VAL_SIZE);
        self.mov_r_mem(RAX, R_CTX, SAVE_OUTER);
        self.restore_return(SAVE_OUTER_RETURN);
        self.ret_done();
    }

    // sets the zero flag when the value is falsy: the one at RDI, or the top one it then drops
    fn shared_truthiness(&mut self) {
        for pop in [false, true] {
            let truthy = self.label();
            let falsy = self.label();
            let number = self.label();
            let above = self.label();
            let rare = self.label();
            self.enter(if pop {
                Shared::TruthyPop
            } else {
                Shared::Truthy
            });
            if pop {
                self.sub_ri(R_SP, VAL_SIZE);
                self.mov_rr(RDI, R_SP);
            }
            self.movzx_r_m8(RAX, RDI, 0);
            self.cmp_r8_imm(RAX, VALUE_TAG_NUMBER);
            self.jcc(CC_E, number);
            self.jcc(CC_A, above);
            // undefined(0), null(1), uninitialized(2) are falsy
            self.cmp_r8_imm(RAX, VALUE_TAG_BOOL);
            self.jcc(CC_NE, falsy);
            self.cmp_m8_imm(RDI, 8, 0);
            self.ret();

            self.bind(number);
            self.movsd_load(XMM0, RDI, 8);
            self.xorpd(XMM1, XMM1);
            self.ucomisd(XMM0, XMM1);
            self.jcc(CC_P, falsy);
            self.ret();

            self.bind(above);
            // object(5) and array(6) are always truthy
            self.cmp_r8_imm(RAX, VALUE_TAG_ARRAY);
            self.jcc(CC_BE, truthy);
            self.cmp_r8_imm(RAX, VALUE_TAG_STRING);
            self.jcc(CC_NE, rare);
            self.mov_r_mem(RCX, RDI, 8);
            if pop {
                let last = self.label();
                self.sub_m32_imm(RCX, 0, 1);
                self.jcc(CC_E, last);
                self.cmp_m64_imm(RCX, 8, 0);
                self.ret();
                self.bind(last);
                self.add_m32_imm(RCX, 0, 1);
            } else {
                self.cmp_m64_imm(RCX, 8, 0);
                self.ret();
            }

            self.bind(rare);
            self.save_return(SAVE_OUTER_RETURN);
            self.call_helper(helper_truthy_slow as *const () as usize);
            if pop {
                self.mov_mem_r(R_CTX, SAVE_OUTER, RAX);
                self.movzx_r_m8(RAX, R_SP, 0);
                self.drop_value(R_SP, 0);
                self.mov_r_mem(RAX, R_CTX, SAVE_OUTER);
            }
            self.restore_return(SAVE_OUTER_RETURN);
            self.test_r32(RAX, RAX);
            self.ret();

            self.bind(truthy);
            self.test_rr(RSP, RSP);
            self.ret();
            self.bind(falsy);
            self.xor_r32_rr(RAX, RAX);
            self.ret();
        }
    }

    // compares the values RDI and RSI point at and leaves 1 or 0 in EAX. `pop` compares the top
    // two of the stack instead and drops them. the carry flag is set when it can't tell
    fn shared_equality(&mut self, pop: bool, strict: bool) {
        self.enter(match (strict, pop) {
            (true, false) => Shared::StrictEqual,
            (true, true) => Shared::StrictEqualPop,
            (false, false) => Shared::LooseEqual,
            (false, true) => Shared::LooseEqualPop,
        });
        if pop {
            self.lea_mem(RDI, R_SP, -2 * VAL_SIZE);
            self.lea_mem(RSI, R_SP, -VAL_SIZE);
        }
        let slow = self.label();
        let ret_true = self.label();
        let ret_false = self.label();

        self.movzx_r_m8(RAX, RDI, 0);
        self.movzx_r_m8(RCX, RSI, 0);
        let same_tag = self.label();
        self.cmp_r32_r32(RAX, RCX);
        self.jcc(CC_E, same_tag);

        if strict {
            self.jmp(ret_false);
        } else {
            let check_r_nullish = self.label();
            // undefined(0) and null(1) are contiguous
            self.cmp_r8_imm(RAX, VALUE_TAG_NULL);
            self.jcc(CC_A, check_r_nullish);
            self.cmp_r8_imm(RCX, VALUE_TAG_NULL);
            self.jcc(CC_BE, ret_true);
            // document.all is a list that equals both
            self.cmp_r8_imm(RCX, VALUE_TAG_NODE_LIST);
            self.jcc(CC_E, slow);
            self.jmp(ret_false);

            self.bind(check_r_nullish);
            self.cmp_r8_imm(RAX, VALUE_TAG_NODE_LIST);
            self.jcc(CC_E, slow);
            self.cmp_r8_imm(RCX, VALUE_TAG_NULL);
            self.jcc(CC_BE, ret_false);
            self.jmp(slow);
        }

        self.bind(same_tag);
        self.cmp_r8_imm(RAX, VALUE_TAG_NULL);
        self.jcc(CC_BE, ret_true);

        let not_bool = self.label();
        self.cmp_r8_imm(RAX, VALUE_TAG_BOOL);
        self.jcc(CC_NE, not_bool);
        self.movzx_r_m8(RDX, RDI, 8);
        self.movzx_r_m8(R8, RSI, 8);
        self.cmp_r32_r32(RDX, R8);
        self.jcc(CC_E, ret_true);
        self.jmp(ret_false);

        self.bind(not_bool);
        let not_num = self.label();
        self.cmp_r8_imm(RAX, VALUE_TAG_NUMBER);
        self.jcc(CC_NE, not_num);
        self.movsd_load(XMM0, RDI, 8);
        self.movsd_load(XMM1, RSI, 8);
        self.ucomisd(XMM0, XMM1);
        self.jcc(CC_P, ret_false);
        self.jcc(CC_E, ret_true);
        self.jmp(ret_false);

        self.bind(not_num);
        let check_str = self.label();
        // object(5) and array(6) are contiguous right above number(4)
        self.cmp_r8_imm(RAX, VALUE_TAG_ARRAY);
        self.jcc(CC_A, check_str);
        self.mov_r_mem(RDX, RDI, 8);
        self.cmp_r_mem(RDX, RSI, 8);
        self.jcc(CC_E, ret_true);
        self.jmp(ret_false);

        self.bind(check_str);
        self.cmp_r8_imm(RAX, VALUE_TAG_STRING);
        self.jcc(CC_NE, slow);
        self.mov_r_mem(RDX, RDI, 8);
        self.cmp_r_mem(RDX, RSI, 8);
        self.jcc(CC_E, ret_true);
        self.mov_r_mem(R8, RDX, 8);
        self.mov_r_mem(R9, RSI, 8);
        self.cmp_r_mem(R8, R9, 8);
        self.jcc(CC_NE, ret_false);
        self.test_rr(R8, R8);
        self.jcc(CC_E, ret_true);
        let call_str_eq = self.label();
        self.cmp_m32_imm(RDX, 4, super::jsstr::HAS_SURROGATE as i32);
        self.jcc(CC_E, call_str_eq);
        self.cmp_m32_imm(R9, 4, super::jsstr::HAS_SURROGATE as i32);
        self.jcc(CC_E, call_str_eq);
        let len_lt_8 = self.label();
        let len_lt_4 = self.label();
        self.cmp_r_imm(R8, 16);
        self.jcc(CC_A, call_str_eq);
        self.cmp_r_imm(R8, 8);
        self.jcc(CC_B, len_lt_8);
        // 8..=16 bytes: compare two overlapping 8-byte spans with no uninitialized reads
        self.mov_r_mem(RAX, RDX, 16);
        self.cmp_r_mem(RAX, R9, 16);
        self.jcc(CC_NE, ret_false);
        self.add_rr(RDX, R8);
        self.add_rr(R9, R8);
        self.mov_r_mem(RAX, RDX, 8);
        self.cmp_r_mem(RAX, R9, 8);
        self.jcc(CC_E, ret_true);
        self.jmp(ret_false);

        self.bind(len_lt_8);
        self.cmp_r_imm(R8, 4);
        self.jcc(CC_B, len_lt_4);
        // 4..=7 bytes: compare two overlapping 4-byte spans with no uninitialized reads
        self.mov_r32_mem(RAX, RDX, 16);
        self.cmp_r32_mem(RAX, R9, 16);
        self.jcc(CC_NE, ret_false);
        self.add_rr(RDX, R8);
        self.add_rr(R9, R8);
        self.mov_r32_mem(RAX, RDX, 12);
        self.cmp_r32_mem(RAX, R9, 12);
        self.jcc(CC_E, ret_true);
        self.jmp(ret_false);

        self.bind(len_lt_4);
        self.movzx_r_m8(RAX, RDX, 16);
        self.movzx_r_m8(RCX, R9, 16);
        self.cmp_r32_r32(RAX, RCX);
        self.jcc(CC_NE, ret_false);
        self.cmp_r_imm(R8, 1);
        self.jcc(CC_E, ret_true);
        self.add_rr(RDX, R8);
        self.add_rr(R9, R8);
        self.movzx_r_m8(RAX, RDX, 15);
        self.movzx_r_m8(RCX, R9, 15);
        self.cmp_r32_r32(RAX, RCX);
        self.jcc(CC_NE, ret_false);
        self.cmp_r_imm(R8, 2);
        self.jcc(CC_E, ret_true);
        self.movzx_r_m8(RAX, RDX, 14);
        self.movzx_r_m8(RCX, R9, 14);
        self.cmp_r32_r32(RAX, RCX);
        self.jcc(CC_E, ret_true);
        self.jmp(ret_false);

        self.bind(call_str_eq);
        self.save_return(SAVE_OUTER_RETURN);
        self.call_helper(helper_str_eq as *const () as usize);
        self.restore_return(SAVE_OUTER_RETURN);
        self.test_r32(RAX, RAX);
        self.jcc(CC_NE, ret_true);
        self.jmp(ret_false);
        for (label, equal) in [(ret_true, 1), (ret_false, 0)] {
            self.bind(label);
            self.mov_ri32(RAX, equal);
            if pop {
                self.jmp_shared(Shared::DropPair);
            } else {
                self.ret_done();
            }
        }
        self.bind(slow);
        self.ret_missed();
    }

    // R9 is the inline cache, and RSI points at the receiver unless the value replaces it. the
    // carry flag is set on a miss, with EAX 1 when R9 is an entry for a getter
    fn shared_get(&mut self, mode: Get) {
        let out = match mode {
            Get::Replace => -VAL_SIZE,
            Get::Push => 0,
            Get::Method => VAL_SIZE,
        };
        let miss = self.label();
        let getter = self.label();
        let matched = self.label();
        let other_entries = self.label();
        let check_proto = self.label();
        let check_missing = self.label();
        let check_getter = self.label();
        let missing_proto = self.label();
        let emit_undefined = self.label();
        let check_array = self.label();
        let check_string = self.label();
        let array_method = self.label();
        let array_len = self.label();
        let array_len_slow = self.label();
        let string_method = self.label();
        let string_len = self.label();
        let string_len_slow = self.label();
        let proto_method = self.label();
        let load_slot = self.label();
        let store = self.label();
        // the value at `out` is one that is only bits
        let stored = self.label();

        self.enter(match mode {
            Get::Replace => Shared::GetReplace,
            Get::Push => Shared::GetPush,
            Get::Method => Shared::GetMethod,
        });
        if mode == Get::Replace {
            self.lea_mem(RSI, R_SP, -VAL_SIZE);
        }
        self.movzx_r_m8(RAX, RSI, 0);
        self.cmp_r8_imm(RAX, VALUE_TAG_OBJECT);
        self.jcc(CC_NE, check_array);
        self.mov_r_mem(RCX, RSI, 8);
        self.object_entry_lookup(false, miss);
        self.mov_r32_mem(RAX, R8, OFF_OBJ_SHAPE_ID);
        self.test_r32(RAX, RAX);
        self.jcc(CC_E, miss);
        self.cmp_r32_mem(RAX, R9, OFF_MONO_SHAPE_ID);
        self.jcc(CC_NE, other_entries);

        self.bind(matched);
        self.cmp_m8_imm(R9, OFF_MONO_KIND, MONO_OWN_DATA);
        self.jcc(CC_NE, check_proto);
        self.test_m8_imm(R8, OFF_OBJ_JIT_FLAGS, JIT_FLAG_PROXY);
        self.jcc(CC_NE, miss);
        self.bind(load_slot);
        self.movzx_r_m16(RDX, R9, OFF_MONO_INDEX);
        self.shl_ri(RDX, 4);
        self.mov_r_mem(R10, R8, OFF_OBJ_PROPS_PTR);
        self.add_rr(R10, RDX);
        self.movzx_r_m8(RAX, R10, 0);
        // binding(67), constbinding(68), and accessor(>=69) all sit at >= value_tag_binding
        self.cmp_r8_imm(RAX, VALUE_TAG_BINDING);
        self.jcc(CC_AE, miss);
        self.bind(store);
        self.copy_tagged(R_SP, out, R10, 0);
        self.cmp_r8_imm(RAX, VALUE_TAG_ARRAY_ITER);
        match mode {
            Get::Replace => {
                let clone = self.label();
                self.jcc(CC_A, clone);
                self.bind(stored);
                self.ret_done();
                self.bind(clone);
                self.mov_rr(RDI, RSI);
                self.jmp_shared(Shared::Clone);
            }
            Get::Push => {
                let clone = self.label();
                self.jcc(CC_A, clone);
                self.bind(stored);
                self.add_ri(R_SP, VAL_SIZE);
                self.ret_done();
                self.bind(clone);
                self.mov_rr(RDI, R_SP);
                self.add_ri(R_SP, VAL_SIZE);
                self.jmp_shared(Shared::Clone);
            }
            Get::Method => {
                let clone_value = self.label();
                let clone_receiver = self.label();
                self.jcc(CC_A, clone_value);
                self.bind(stored);
                self.copy_value(R_SP, 0, RSI, 0);
                self.add_ri(R_SP, 2 * VAL_SIZE);
                self.cmp_r8_imm(RAX, VALUE_TAG_ARRAY_ITER);
                self.jcc(CC_A, clone_receiver);
                self.ret_done();
                self.bind(clone_receiver);
                self.lea_mem(RDI, R_SP, -2 * VAL_SIZE);
                self.jmp_shared(Shared::Clone);
                self.bind(clone_value);
                self.save_return(SAVE_OUTER_RETURN);
                self.mov_mem_r(R_CTX, SAVE_OUTER, RSI);
                self.lea_mem(RDI, R_SP, out);
                self.call_shared(Shared::Clone);
                self.mov_r_mem(RSI, R_CTX, SAVE_OUTER);
                self.restore_return(SAVE_OUTER_RETURN);
                self.jmp(stored);
            }
        }

        self.bind(miss);
        self.xor_r32_rr(RAX, RAX);
        self.ret_missed();
        self.bind(getter);
        self.mov_ri32(RAX, 1);
        self.ret_missed();

        self.bind(other_entries);
        for _ in 1..MONO_COUNT {
            self.add_ri(R9, MONO_ENTRY_SIZE);
            self.cmp_r32_mem(RAX, R9, OFF_MONO_SHAPE_ID);
            self.jcc(CC_E, matched);
        }
        self.jmp(miss);

        // 1-level prototype data property hit
        self.bind(check_proto);
        self.test_m8_imm(R8, OFF_OBJ_JIT_FLAGS, JIT_FLAG_PROXY | JIT_FLAG_NO_PROTO_IC);
        self.jcc(CC_NE, miss);
        self.cmp_m8_imm(R9, OFF_MONO_KIND, MONO_PROTO_DATA);
        self.jcc(CC_NE, check_missing);
        self.mov_r_mem(RCX, R8, OFF_OBJ_PROTOTYPE);
        self.test_rr(RCX, RCX);
        self.jcc(CC_E, miss);
        self.object_entry_lookup(false, miss);
        self.mov_r32_mem(RAX, R9, OFF_MONO_PROTO_SHAPE_ID);
        self.cmp_r32_mem(RAX, R8, OFF_OBJ_SHAPE_ID);
        self.jcc(CC_NE, miss);
        self.test_m8_imm(R8, OFF_OBJ_JIT_FLAGS, JIT_FLAG_PROXY);
        self.jcc(CC_E, load_slot);
        self.jmp(miss);

        // 0-level or 1-level missing property hit -> Value::Undefined
        self.bind(check_missing);
        self.cmp_m8_imm(R9, OFF_MONO_KIND, MONO_MISSING);
        self.jcc(CC_NE, check_getter);
        self.mov_r32_mem(RAX, R9, OFF_MONO_PROTO_SHAPE_ID);
        self.mov_r_mem(RCX, R8, OFF_OBJ_PROTOTYPE);
        self.test_r32(RAX, RAX);
        self.jcc(CC_NE, missing_proto);
        self.test_rr(RCX, RCX);
        self.jcc(CC_NE, miss);
        self.bind(emit_undefined);
        self.mov_m8_imm(R_SP, out, VALUE_TAG_UNDEFINED);
        self.jmp(stored);

        self.bind(missing_proto);
        self.test_rr(RCX, RCX);
        self.jcc(CC_E, miss);
        self.object_entry_lookup(false, miss);
        self.mov_r32_mem(RAX, R9, OFF_MONO_PROTO_SHAPE_ID);
        self.cmp_r32_mem(RAX, R8, OFF_OBJ_SHAPE_ID);
        self.jcc(CC_NE, miss);
        self.test_m8_imm(R8, OFF_OBJ_JIT_FLAGS, JIT_FLAG_PROXY | JIT_FLAG_NO_PROTO_IC);
        self.jcc(CC_NE, miss);
        self.cmp_m64_imm(R8, OFF_OBJ_PROTOTYPE, 0);
        self.jcc(CC_E, emit_undefined);
        self.jmp(miss);

        self.bind(check_getter);
        self.cmp_m8_imm(R9, OFF_MONO_KIND, MONO_OWN_GETTER);
        self.jcc(CC_E, getter);
        self.cmp_m8_imm(R9, OFF_MONO_KIND, MONO_PROTO_GETTER);
        self.jcc(CC_E, getter);
        self.jmp(miss);

        // Array.prototype methods and .length
        self.bind(check_array);
        self.cmp_r8_imm(RAX, VALUE_TAG_ARRAY);
        self.jcc(CC_NE, check_string);
        self.cmp_m8_imm(R9, OFF_MONO_KIND, MONO_ARRAY_LENGTH);
        self.jcc(CC_E, array_len);
        self.cmp_m8_imm(R9, OFF_MONO_KIND, MONO_ARRAY_METHOD);
        self.jcc(CC_E, array_method);
        self.add_ri(R9, MONO_ENTRY_SIZE);
        self.cmp_m8_imm(R9, OFF_MONO_KIND, MONO_ARRAY_LENGTH);
        self.jcc(CC_E, array_len);
        self.cmp_m8_imm(R9, OFF_MONO_KIND, MONO_ARRAY_METHOD);
        self.jcc(CC_E, array_method);
        self.jmp(miss);

        self.bind(array_len);
        self.mov_r_mem(RCX, RSI, 8);
        self.array_entry_lookup(false, array_len_slow);
        self.cmp_m64_imm(R8, OFF_ARR_EXTRA, 0);
        self.jcc(CC_NE, array_len_slow);
        self.mov_r32_mem(RAX, R8, OFF_ARR_LEN);
        self.cvtsi2sd_r64(XMM0, RAX);
        self.mov_m8_imm(R_SP, out, VALUE_TAG_NUMBER);
        self.movsd_store(R_SP, out + 8, XMM0);
        self.jmp(stored);

        self.bind(array_len_slow);
        self.save_return(SAVE_OUTER_RETURN);
        self.mov_mem_r(R_CTX, SAVE_OUTER, RSI);
        self.mov_rr(RDI, R_HEAP);
        self.lea_mem(RDX, R_SP, out);
        self.call_helper(helper_array_len_leaf as *const () as usize);
        self.mov_r_mem(RSI, R_CTX, SAVE_OUTER);
        self.restore_return(SAVE_OUTER_RETURN);
        self.test_r32(RAX, RAX);
        self.jcc(CC_NE, stored);
        self.jmp(miss);

        self.bind(array_method);
        self.mov_r_mem(RCX, RSI, 8);
        self.array_entry_lookup(false, miss);
        self.cmp_m64_imm(R8, OFF_ARR_EXTRA, 0);
        self.jcc(CC_NE, miss);
        self.movzx_r_m16(RAX, R8, OFF_ARR_REALM);
        self.cmp_r32_mem(RAX, R_CTX, OFF_CTX_REALM);
        self.jcc(CC_NE, miss);
        self.mov_r_mem(RCX, R_CTX, OFF_CTX_ARRAY_PROTO);
        self.jmp(proto_method);

        // String.prototype methods and .length
        self.bind(check_string);
        self.cmp_r8_imm(RAX, VALUE_TAG_STRING);
        self.jcc(CC_NE, miss);
        self.cmp_m8_imm(R9, OFF_MONO_KIND, MONO_STRING_METHOD);
        self.jcc(CC_E, string_method);
        self.cmp_m8_imm(R9, OFF_MONO_KIND, MONO_STRING_LENGTH);
        self.jcc(CC_E, string_len);
        self.add_ri(R9, MONO_ENTRY_SIZE);
        self.cmp_m8_imm(R9, OFF_MONO_KIND, MONO_STRING_METHOD);
        self.jcc(CC_E, string_method);
        self.cmp_m8_imm(R9, OFF_MONO_KIND, MONO_STRING_LENGTH);
        self.jcc(CC_NE, miss);

        self.bind(string_len);
        self.mov_r_mem(RDX, RSI, 8);
        // ascii_yes (1) at header offset +4 means byte len == utf-16 len
        self.cmp_m32_imm(RDX, 4, 1);
        self.jcc(CC_NE, string_len_slow);
        self.mov_r_mem(RAX, RDX, 8);
        let last = self.label();
        if mode == Get::Replace {
            self.sub_m32_imm(RDX, 0, 1);
            self.jcc(CC_E, last);
        }
        self.cvtsi2sd_r64(XMM0, RAX);
        self.mov_m8_imm(R_SP, out, VALUE_TAG_NUMBER);
        self.movsd_store(R_SP, out + 8, XMM0);
        self.jmp(stored);
        self.bind(last);
        self.add_m32_imm(RDX, 0, 1);
        self.bind(string_len_slow);
        self.save_return(SAVE_OUTER_RETURN);
        self.mov_mem_r(R_CTX, SAVE_OUTER, RSI);
        self.mov_rr(RDI, RSI);
        self.lea_mem(RSI, R_SP, out);
        self.mov_ri32(RDX, u32::from(mode == Get::Replace));
        self.call_helper(helper_str_len_leaf as *const () as usize);
        self.mov_r_mem(RSI, R_CTX, SAVE_OUTER);
        self.restore_return(SAVE_OUTER_RETURN);
        self.test_r32(RAX, RAX);
        self.jcc(CC_NE, stored);
        self.jmp(miss);

        self.bind(string_method);
        self.mov_r_mem(RCX, R_CTX, OFF_CTX_STRING_PROTO);

        self.bind(proto_method);
        self.object_entry_lookup(false, miss);
        self.mov_r32_mem(RAX, R9, OFF_MONO_PROTO_SHAPE_ID);
        self.cmp_r32_mem(RAX, R8, OFF_OBJ_SHAPE_ID);
        self.jcc(CC_NE, miss);
        self.test_m8_imm(R8, OFF_OBJ_JIT_FLAGS, JIT_FLAG_PROXY);
        self.jcc(CC_NE, miss);
        if mode != Get::Replace {
            self.jmp(load_slot);
            return;
        }
        self.movzx_r_m16(RDX, R9, OFF_MONO_INDEX);
        self.shl_ri(RDX, 4);
        self.mov_r_mem(R10, R8, OFF_OBJ_PROPS_PTR);
        self.add_rr(R10, RDX);
        self.cmp_m8_imm(R10, 0, VALUE_TAG_BINDING);
        self.jcc(CC_AE, miss);
        // the receiver may be a string, which the method replaces
        self.save_return(SAVE_OUTER_RETURN);
        self.movzx_r_m8(RAX, R_SP, -VAL_SIZE);
        self.drop_value(R_SP, -VAL_SIZE);
        self.restore_return(SAVE_OUTER_RETURN);
        self.lea_mem(RSI, R_SP, -VAL_SIZE);
        self.movzx_r_m8(RAX, R10, 0);
        self.jmp(store);
    }

    fn save_site(&mut self) {
        self.mov_mem_r(RSP, SCRATCH_TMP, R11);
        self.mov_mem_r(RSP, SCRATCH_TMP + 8, R8);
    }

    // R8 is the site and R11 the address to go on at. at the miss entry EAX, R9 and RSI are as
    // the inline cache left them
    fn shared_get_miss(&mut self, mode: Get) {
        let (miss, slow, number, helper) = match mode {
            Get::Replace => (
                Shared::GetReplaceMiss,
                Shared::GetReplaceSlow,
                0,
                helper_ic_get_leaf_replace as *const () as usize,
            ),
            Get::Push => (
                Shared::GetPushMiss,
                Shared::GetPushSlow,
                1,
                helper_ic_get_leaf_push as *const () as usize,
            ),
            Get::Method => (
                Shared::GetMethodMiss,
                Shared::GetMethodSlow,
                2,
                helper_ic_get_leaf_method as *const () as usize,
            ),
        };
        let full = self.label();
        let getter = self.label();
        self.enter(miss);
        self.save_site();
        self.test_r32(RAX, RAX);
        self.jcc(CC_NE, getter);
        self.movzx_r_m8(RAX, RSI, 0);
        self.cmp_r8_imm(RAX, VALUE_TAG_UNINITIALIZED);
        self.jcc(CC_E, full);
        self.cmp_r8_imm(RAX, VALUE_TAG_BINDING);
        self.jcc(CC_AE, full);
        self.mov_rr(RCX, RSI);
        self.mov_rr(RDI, R_RT);
        self.mov_rr(RSI, R_HEAP);
        self.mov_r_mem(RDX, R8, OFF_SITE_CACHE);
        if mode == Get::Replace {
            self.mov_r_mem(R8, R8, OFF_SITE_KEY);
        } else {
            self.mov_r_mem(R9, R8, OFF_SITE_KEY);
            self.mov_rr(R8, R_SP);
        }
        self.call_helper(helper);
        self.test_r32(RAX, RAX);
        self.jcc(CC_E, full);
        match mode {
            Get::Replace => {}
            Get::Push => self.add_ri(R_SP, VAL_SIZE),
            Get::Method => self.add_ri(R_SP, 2 * VAL_SIZE),
        }
        self.jmp_mem(RSP, SCRATCH_TMP);

        self.bind(getter);
        self.run_getter(RSI, number);
        self.jmp(full);

        self.enter(slow);
        self.save_site();
        self.bind(full);
        self.get_in_full(number);
    }

    // runs the getter R9 describes on the receiver at `receiver`, and falls through if it can't
    fn run_getter(&mut self, receiver: u8, number: u32) {
        self.mov_mem_r(R_CTX, OFF_CTX_SP, R_SP);
        self.mov_rr(RDX, receiver);
        self.mov_rr(RSI, R9);
        self.mov_rr(RDI, R_CTX);
        self.mov_ri32(RCX, number);
        self.mov_r32_mem(R8, R8, OFF_SITE_OP_PC);
        self.add_ri(R8, 1);
        self.mov_r_mem(R9, RSP, SCRATCH_TMP);
        self.call_helper(helper_ic_getter as *const () as usize);
        self.cmp_r32_imm(RAX, STATUS_DISPATCH_NEXT as i32);
        self.jcc_shared(CC_E, Shared::DispatchNext);
    }

    fn get_in_full(&mut self, number: u32) {
        self.mov_mem_r(R_CTX, OFF_CTX_SP, R_SP);
        self.mov_rr(RDI, R_CTX);
        self.mov_r_mem(R9, RSP, SCRATCH_TMP + 8);
        self.mov_r32_mem(RSI, R9, OFF_SITE_OP_PC);
        self.mov_r32_mem(RDX, R9, OFF_SITE_NAME);
        self.mov_r32_mem(RCX, R9, OFF_SITE_IC);
        self.mov_ri32(R8, number);
        self.mov_r_mem(R9, RSP, SCRATCH_TMP);
        self.call_helper(helper_get_prop_slow as *const () as usize);
        self.check_helper_status();
        self.jmp_mem(RSP, SCRATCH_TMP);
    }

    // a read from `this` is two ops, so the full path needs the receiver on the stack
    fn shared_get_this_miss(&mut self) {
        let getter = self.label();
        let data = self.label();
        let uninitialized = self.label();
        self.enter(Shared::GetThisMiss);
        self.save_site();
        self.test_r32(RAX, RAX);
        self.jcc(CC_NE, getter);
        self.bind(data);
        self.mov_r_mem(R10, R_CTX, OFF_CTX_THIS_PTR);
        self.movzx_r_m8(RAX, R10, 0);
        self.cmp_r8_imm(RAX, VALUE_TAG_UNINITIALIZED);
        self.jcc(CC_E, uninitialized);
        self.copy_tagged(R_SP, 0, R10, 0);
        self.add_ri(R_SP, VAL_SIZE);
        self.clone_value(R_SP, -VAL_SIZE);
        self.mov_r_mem(R8, RSP, SCRATCH_TMP + 8);
        self.mov_r_mem(R11, RSP, SCRATCH_TMP);
        self.xor_r32_rr(RAX, RAX);
        self.lea_mem(RSI, R_SP, -VAL_SIZE);
        self.jmp_shared(Shared::GetReplaceMiss);

        self.bind(getter);
        self.mov_r_mem(R10, R_CTX, OFF_CTX_THIS_PTR);
        self.run_getter(R10, 1);
        self.jmp(data);

        self.bind(uninitialized);
        self.mov_r_mem(R8, RSP, SCRATCH_TMP + 8);
        self.mov_r_mem(R11, RSP, SCRATCH_TMP);
        self.mov_r32_mem(RSI, R8, OFF_SITE_OP_PC);
        self.sub_ri(RSI, 1);
        self.jmp_shared(Shared::StepOp);
    }

    // stores the top value on the object below it through the inline cache in R9. the carry flag
    // is set on a miss
    fn shared_set(&mut self, pop: bool) {
        let (object, value) = (-2 * VAL_SIZE, -VAL_SIZE);
        let miss = self.label();
        let matched = self.label();
        let other_entries = self.label();
        let counted = self.label();
        let write = self.label();
        self.enter(if pop { Shared::SetPop } else { Shared::SetKeep });
        self.cmp_m8_imm(R_SP, object, VALUE_TAG_OBJECT);
        self.jcc(CC_NE, miss);
        self.mov_r_mem(RCX, R_SP, object + 8);
        self.object_entry_lookup(true, miss);
        self.test_m8_imm(R8, OFF_OBJ_JIT_FLAGS, JIT_FLAG_ORDINARY);
        self.jcc(CC_E, miss);
        // reject both SHARED_PRIMITIVE_CAP (u32::MAX - 1) and SHARED_CAP (u32::MAX)
        self.cmp_m32_imm(R8, OFF_OBJ_PROPS_CAP, SHARED_PRIMITIVE_CAP as i32);
        self.jcc(CC_AE, miss);
        self.needs_marking(miss);
        self.mov_r32_mem(RAX, R8, OFF_OBJ_SHAPE_ID);
        self.test_r32(RAX, RAX);
        self.jcc(CC_E, miss);
        self.cmp_r32_mem(RAX, R9, OFF_MONO_SHAPE_ID);
        self.jcc(CC_NE, other_entries);

        self.bind(matched);
        self.cmp_m8_imm(R9, OFF_MONO_KIND, MONO_OWN_DATA);
        self.jcc(CC_NE, miss);
        self.cmp_m8_imm(R9, OFF_MONO_WRITABLE, 1);
        self.jcc(CC_NE, miss);
        self.movzx_r_m16(RDX, R9, OFF_MONO_INDEX);
        self.shl_ri(RDX, 4);
        self.mov_r_mem(R10, R8, OFF_OBJ_PROPS_PTR);
        self.add_rr(R10, RDX);
        self.movzx_r_m8(RAX, R10, 0);
        self.cmp_r8_imm(RAX, VALUE_TAG_ARRAY_ITER);
        self.jcc(CC_A, counted);
        self.bind(write);
        self.copy_value(R10, 0, R_SP, value);
        if pop {
            self.sub_ri(R_SP, 2 * VAL_SIZE);
            self.ret_done();
        } else {
            let clone = self.label();
            self.copy_tagged(R_SP, object, R_SP, value);
            self.sub_ri(R_SP, VAL_SIZE);
            self.cmp_r8_imm(RAX, VALUE_TAG_ARRAY_ITER);
            self.jcc(CC_A, clone);
            self.ret_done();
            self.bind(clone);
            self.lea_mem(RDI, R_SP, -VAL_SIZE);
            self.jmp_shared(Shared::Clone);
        }

        self.bind(counted);
        self.cmp_r8_imm(RAX, VALUE_TAG_BINDING);
        self.jcc(CC_AE, miss);
        self.save_return(SAVE_OUTER_RETURN);
        self.mov_rr(RDI, R10);
        self.call_shared(Shared::Drop);
        self.restore_return(SAVE_OUTER_RETURN);
        self.jmp(write);

        self.bind(other_entries);
        for _ in 1..MONO_COUNT {
            self.add_ri(R9, MONO_ENTRY_SIZE);
            self.cmp_r32_mem(RAX, R9, OFF_MONO_SHAPE_ID);
            self.jcc(CC_E, matched);
        }
        self.bind(miss);
        self.ret_missed();
    }

    fn shared_set_miss(&mut self, pop: bool) {
        let full = self.label();
        self.enter(if pop {
            Shared::SetPopMiss
        } else {
            Shared::SetKeepMiss
        });
        self.save_site();
        self.mov_rr(RDI, R_HEAP);
        self.mov_r_mem(RSI, R8, OFF_SITE_CACHE);
        self.lea_mem(RDX, R_SP, -2 * VAL_SIZE);
        self.lea_mem(RCX, R_SP, -VAL_SIZE);
        self.mov_ri32(R8, u32::from(pop));
        self.call_helper(helper_ic_set_leaf as *const () as usize);
        self.test_r32(RAX, RAX);
        self.jcc(CC_E, full);
        self.sub_ri(R_SP, if pop { 2 * VAL_SIZE } else { VAL_SIZE });
        self.jmp_mem(RSP, SCRATCH_TMP);

        self.bind(full);
        self.mov_mem_r(R_CTX, OFF_CTX_SP, R_SP);
        self.mov_rr(RDI, R_CTX);
        self.mov_r_mem(R9, RSP, SCRATCH_TMP + 8);
        self.mov_r32_mem(RSI, R9, OFF_SITE_OP_PC);
        self.add_ri(RSI, 1);
        self.mov_r32_mem(RDX, R9, OFF_SITE_NAME);
        self.mov_r32_mem(RCX, R9, OFF_SITE_IC);
        self.mov_ri32(R8, u32::from(pop));
        self.call_helper(helper_set_prop_slow as *const () as usize);
        self.check_helper_status();
        self.jmp_mem(RSP, SCRATCH_TMP);
    }
}
