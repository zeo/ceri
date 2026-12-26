// tier-2 inner-loop emitter for dense array property-sum loops:
// guards array, index, accumulator, and per-object shape/flags once,
// validates all property tags before mutating XMM0, and rolls back cleanly on deopt

use super::ast::BinaryOperator;
use super::compiler::{Code, Op};
use super::jit::{
    Asm, CC_A, CC_AE, CC_B, CC_E, CC_GE, CC_L, CC_NE, CC_P, CC_S, ENTRY_ARR_SIZE, ENTRY_OBJ_SIZE,
    OFF_ARR_ENTRY_BORROW, OFF_ARR_EXTRA, OFF_ARR_LEN, OFF_ARR_PTR, OFF_CTX_REGS, OFF_CTX_SAFEPOINT,
    OFF_CTX_SP, OFF_CTX_STEPS, OFF_ENTRY_BORROW, OFF_HEAP_ARR_CHUNKS, OFF_HEAP_ID,
    OFF_HEAP_OBJ_CHUNKS, OFF_OBJ_JIT_FLAGS, OFF_OBJ_PROPS_PTR, OFF_OBJ_SHAPE_ID, R_CTX, R_HEAP,
    R_REGS, R_RT, R_SP, R8, R9, R10, R11, RAX, RCX, RDI, RDX, RSI, VAL_SIZE, XMM0, XMM1, XMM2,
    XMM3, helper_copy_slot, helper_is_native_math_sqrt, helper_safepoint,
};
use super::object::JIT_FLAG_PROXY;
use super::{
    VALUE_TAG_ARRAY, VALUE_TAG_ARRAY_ITER, VALUE_TAG_NUMBER, VALUE_TAG_OBJECT,
    VALUE_TAG_UNINITIALIZED,
};

const MAX_PROPS: usize = 6;
const MAX_SLOT_IDX: usize = 256;
const MAX_RPN_DEPTH: usize = 3;
const EXPR_XMMS: [u8; MAX_RPN_DEPTH] = [XMM1, XMM2, XMM3];

#[derive(Clone, Copy)]
enum RpnOp {
    Prop(u16),
    Add,
}

pub(super) struct PropSumLoopPlan {
    pub(super) backedge_pc: usize,
    pub(super) exit_pc: usize,
    arr_reg: u16,
    idx_reg: u16,
    obj_reg: u16,
    acc_reg: u16,
    shape_id: u32,
    rpn: Vec<RpnOp>,
    unique_slots: Vec<u16>,
    body_ops: i32,
}

fn skip_nops(ops: &[Op], is_target: &[bool], mut pc: usize, limit: usize) -> Option<usize> {
    while pc < limit && matches!(ops[pc], Op::Nop) {
        if is_target[pc] {
            return None;
        }
        pc += 1;
    }
    (pc < limit).then_some(pc)
}

fn match_set_reg_pop(
    ops: &[Op],
    is_target: &[bool],
    pc: usize,
    limit: usize,
) -> Option<(u16, usize)> {
    let pc = skip_nops(ops, is_target, pc, limit)?;
    if is_target[pc] {
        return None;
    }
    match ops[pc] {
        Op::SetRegPop { reg } => Some((reg, pc + 1)),
        Op::SetReg { reg, .. }
            if pc + 1 < limit && !is_target[pc + 1] && matches!(ops[pc + 1], Op::Pop) =>
        {
            Some((reg, pc + 2))
        }
        _ => None,
    }
}

pub(super) struct ArraySumLoopPlan {
    pub(super) backedge_pc: usize,
    pub(super) exit_pc: usize,
    arr_reg: u16,
    idx_reg: u16,
    acc_reg: u16,
    is_sub: bool,
    body_ops: i32,
}

fn match_array_for_head(
    code: &Code,
    head_pc: usize,
    is_target: &[bool],
) -> Option<(u16, u16, usize)> {
    if !code.uses_regs || head_pc + 2 >= code.ops.len() || !is_target[head_pc] {
        return None;
    }
    if is_target[head_pc + 1] || is_target[head_pc + 2] {
        return None;
    }
    let ops = &code.ops;
    let (idx_reg, arr_reg, len_ic, exit_pc) =
        match (ops[head_pc], ops[head_pc + 1], ops[head_pc + 2]) {
            (
                Op::GetReg { reg: idx_reg, .. },
                Op::GetRegProp {
                    reg: arr_reg,
                    ic: len_ic,
                    ..
                },
                Op::JumpIfNotCompare {
                    op: BinaryOperator::Less,
                    target,
                },
            ) => (idx_reg, arr_reg, len_ic, target as usize),
            _ => return None,
        };
    if arr_reg == idx_reg || exit_pc <= head_pc + 2 || exit_pc > ops.len() {
        return None;
    }
    if !code.ics[len_ic as usize].is_array_length() {
        return None;
    }
    Some((idx_reg, arr_reg, exit_pc))
}

fn match_inc_backedge(
    ops: &[Op],
    is_target: &[bool],
    pc: usize,
    head_pc: usize,
    exit_pc: usize,
    idx_reg: u16,
) -> Option<usize> {
    let pc = skip_nops(ops, is_target, pc, exit_pc)?;
    if is_target[pc] {
        return None;
    }
    let pc = match ops[pc] {
        Op::UpdateRegPop {
            reg,
            increment: true,
        } if reg == idx_reg => pc + 1,
        Op::UpdateReg {
            reg,
            increment: true,
            ..
        } if reg == idx_reg
            && pc + 1 < exit_pc
            && !is_target[pc + 1]
            && matches!(ops[pc + 1], Op::Pop) =>
        {
            pc + 2
        }
        _ => return None,
    };
    let backedge_pc = skip_nops(ops, is_target, pc, exit_pc)?;
    if is_target[backedge_pc] || backedge_pc + 1 != exit_pc {
        return None;
    }
    let Op::Jump(target) = ops[backedge_pc] else {
        return None;
    };
    (target as usize == head_pc).then_some(backedge_pc)
}

fn emit_dense_array_guard(
    asm: &mut Asm,
    arr_off: i32,
    out_ptr: u8,
    out_len: u8,
    require_mut: bool,
    baseline_head: usize,
) {
    debug_assert_ne!(out_ptr, out_len);
    asm.cmp_m8_imm(R_REGS, arr_off, VALUE_TAG_ARRAY);
    asm.jcc(CC_NE, baseline_head);
    asm.mov_r_mem(RCX, R_REGS, arr_off + 8);
    asm.mov_rr(RAX, RCX);
    asm.shr_ri(RAX, 48);
    asm.cmp_r16_mem(RAX, R_HEAP, OFF_HEAP_ID);
    asm.jcc(CC_NE, baseline_head);
    asm.mov_rr(RAX, RCX);
    asm.and_r32_imm(RAX, 0x00FF_FFFF);
    asm.mov_rr(RDX, RAX);
    asm.shr_r32_ri(RDX, 10);
    asm.and_r32_imm(RAX, 0x3FF);
    asm.mov_r_mem(R11, R_HEAP, OFF_HEAP_ARR_CHUNKS);
    asm.mov_r_sib(RDX, R11, RDX, 3, 0);
    const { assert!(ENTRY_ARR_SIZE == 40) };
    asm.lea_sib(RAX, RAX, RAX, 2, 0);
    asm.shl_ri(RAX, 3);
    asm.add_rr(RDX, RAX);
    asm.cmp_m32_imm(RDX, OFF_ARR_ENTRY_BORROW, 0);
    asm.jcc(if require_mut { CC_NE } else { CC_L }, baseline_head);
    asm.cmp_m64_imm(RDX, OFF_ARR_EXTRA, 0);
    asm.jcc(CC_NE, baseline_head);
    asm.mov_r_mem(out_ptr, RDX, OFF_ARR_PTR);
    asm.mov_r32_mem(out_len, RDX, OFF_ARR_LEN);
    asm.cmp_r32_imm(out_len, i32::MAX);
    asm.jcc(CC_A, baseline_head);
}

fn emit_idx_guard(asm: &mut Asm, idx_off: i32, baseline_head: usize) {
    // entry guard: j is an exact non-negative, non-negative-zero i32
    asm.cmp_m8_imm(R_REGS, idx_off, VALUE_TAG_NUMBER);
    asm.jcc(CC_NE, baseline_head);
    asm.mov_r_mem(RAX, R_REGS, idx_off + 8);
    asm.mov_ri64(RDX, 0x8000_0000_0000_0000);
    asm.cmp_r_r(RAX, RDX);
    asm.jcc(CC_E, baseline_head);
    asm.movsd_load(XMM0, R_REGS, idx_off + 8);
    asm.cvttsd2si_r32(R8, XMM0);
    asm.test_r32(R8, R8);
    asm.jcc(CC_S, baseline_head);
    asm.cvtsi2sd_r32(XMM1, R8);
    asm.ucomisd(XMM0, XMM1);
    asm.jcc(CC_P, baseline_head);
    asm.jcc(CC_NE, baseline_head);
}

fn emit_array_loop_entry_guards(
    asm: &mut Asm,
    arr_off: i32,
    idx_off: i32,
    acc_off: i32,
    baseline_head: usize,
) {
    emit_dense_array_guard(asm, arr_off, RSI, RDI, false, baseline_head);
    emit_idx_guard(asm, idx_off, baseline_head);

    // entry guard: acc is a number (negative, float, -0.0, NaN, and Inf all stay in f64)
    asm.cmp_m8_imm(R_REGS, acc_off, VALUE_TAG_NUMBER);
    asm.jcc(CC_NE, baseline_head);
    asm.movsd_load(XMM0, R_REGS, acc_off + 8);
}

pub(super) fn match_array_sum_loop(
    code: &Code,
    head_pc: usize,
    is_target: &[bool],
) -> Option<ArraySumLoopPlan> {
    let (idx_reg, arr_reg, exit_pc) = match_array_for_head(code, head_pc, is_target)?;
    let ops = &code.ops;

    let pc = skip_nops(ops, is_target, head_pc + 3, exit_pc)?;
    if is_target[pc] {
        return None;
    }
    let Op::GetReg { reg: acc_reg, .. } = ops[pc] else {
        return None;
    };
    if acc_reg == arr_reg || acc_reg == idx_reg {
        return None;
    }

    let pc = skip_nops(ops, is_target, pc + 1, exit_pc)?;
    if is_target[pc] {
        return None;
    }
    let Op::GetRegIndex { array, index } = ops[pc] else {
        return None;
    };
    if array != arr_reg || index != idx_reg {
        return None;
    }

    let pc = skip_nops(ops, is_target, pc + 1, exit_pc)?;
    if is_target[pc] {
        return None;
    }
    let is_sub = match ops[pc] {
        Op::Binary(BinaryOperator::Add) => false,
        Op::Binary(BinaryOperator::Subtract) => true,
        _ => return None,
    };

    let (stored_reg, pc) = match_set_reg_pop(ops, is_target, pc + 1, exit_pc)?;
    if stored_reg != acc_reg {
        return None;
    }

    let backedge_pc = match_inc_backedge(ops, is_target, pc, head_pc, exit_pc, idx_reg)?;
    let body_ops = i32::try_from((backedge_pc + 1).saturating_sub(head_pc).max(1)).ok()?;
    Some(ArraySumLoopPlan {
        backedge_pc,
        exit_pc,
        arr_reg,
        idx_reg,
        acc_reg,
        is_sub,
        body_ops,
    })
}

pub(super) fn match_prop_sum_loop(
    code: &Code,
    head_pc: usize,
    is_target: &[bool],
) -> Option<PropSumLoopPlan> {
    let (idx_reg, arr_reg, exit_pc) = match_array_for_head(code, head_pc, is_target)?;
    let ops = &code.ops;

    let pc = skip_nops(ops, is_target, head_pc + 3, exit_pc)?;
    if is_target[pc] {
        return None;
    }
    let Op::GetRegIndex { array, index } = ops[pc] else {
        return None;
    };
    if array != arr_reg || index != idx_reg {
        return None;
    }
    let (obj_reg, pc) = match_set_reg_pop(ops, is_target, pc + 1, exit_pc)?;
    if obj_reg == arr_reg || obj_reg == idx_reg {
        return None;
    }

    let pc = skip_nops(ops, is_target, pc, exit_pc)?;
    if is_target[pc] {
        return None;
    }
    let Op::GetReg { reg: acc_reg, .. } = ops[pc] else {
        return None;
    };
    if acc_reg == arr_reg || acc_reg == idx_reg || acc_reg == obj_reg {
        return None;
    }

    let mut pc = pc + 1;
    let mut rpn = Vec::new();
    let mut unique_slots = Vec::new();
    let mut shape_id = 0u32;
    let mut prop_count = 0usize;
    let mut rhs_depth = 0usize;
    let after_add = loop {
        pc = skip_nops(ops, is_target, pc, exit_pc)?;
        if is_target[pc] {
            return None;
        }
        match ops[pc] {
            Op::GetRegProp { reg, ic, .. } if reg == obj_reg => {
                let (sid, slot_idx) = code.ics[ic as usize].mono_own_data0()?;
                if sid == 0 || (slot_idx as usize) >= MAX_SLOT_IDX {
                    return None;
                }
                if shape_id == 0 {
                    shape_id = sid;
                } else if shape_id != sid {
                    return None;
                }
                prop_count += 1;
                if prop_count > MAX_PROPS {
                    return None;
                }
                if !unique_slots.contains(&slot_idx) {
                    unique_slots.push(slot_idx);
                }
                rpn.push(RpnOp::Prop(slot_idx));
                rhs_depth += 1;
                if rhs_depth > MAX_RPN_DEPTH {
                    return None;
                }
                pc += 1;
            }
            Op::Binary(BinaryOperator::Add) => {
                if rhs_depth >= 2 {
                    rpn.push(RpnOp::Add);
                    rhs_depth -= 1;
                    pc += 1;
                } else if rhs_depth == 1 {
                    break pc + 1;
                } else {
                    return None;
                }
            }
            _ => return None,
        }
    };
    if prop_count == 0 {
        return None;
    }

    let (stored_reg, pc) = match_set_reg_pop(ops, is_target, after_add, exit_pc)?;
    if stored_reg != acc_reg {
        return None;
    }

    let backedge_pc = match_inc_backedge(ops, is_target, pc, head_pc, exit_pc, idx_reg)?;

    let body_ops = i32::try_from((backedge_pc + 1).saturating_sub(head_pc).max(1)).ok()?;
    Some(PropSumLoopPlan {
        backedge_pc,
        exit_pc,
        arr_reg,
        idx_reg,
        obj_reg,
        acc_reg,
        shape_id,
        rpn,
        unique_slots,
        body_ops,
    })
}

pub(super) fn emit_prop_sum_loop(
    asm: &mut Asm,
    plan: &PropSumLoopPlan,
    entry_label: usize,
    baseline_head: usize,
    exit_label: usize,
    epilogue: usize,
) {
    let arr_off = plan.arr_reg as i32 * VAL_SIZE;
    let idx_off = plan.idx_reg as i32 * VAL_SIZE;
    let obj_off = plan.obj_reg as i32 * VAL_SIZE;
    let acc_off = plan.acc_reg as i32 * VAL_SIZE;

    let loop_head = asm.label();
    let exit_box = asm.label();
    let deopt_box = asm.label();
    let safepoint_stub = asm.label();

    let emit_box_and_last_obj = |asm: &mut Asm| {
        let skip_obj = asm.label();
        let done = asm.label();
        // R_REGS[idx_reg] still holds entry start_j; skip obj write if zero iterations ran
        asm.movsd_load(XMM1, R_REGS, idx_off + 8);
        asm.cvttsd2si_r32(RAX, XMM1);
        asm.cmp_r32_r32(R8, RAX);
        asm.jcc(CC_E, skip_obj);
        asm.lea_mem(RCX, R8, -1);
        asm.shl_ri(RCX, 4);
        asm.add_rr(RCX, RSI);
        asm.cvtsi2sd_r32(XMM1, R8);
        asm.mov_m8_imm(R_REGS, idx_off, VALUE_TAG_NUMBER);
        asm.movsd_store(R_REGS, idx_off + 8, XMM1);
        asm.mov_m8_imm(R_REGS, acc_off, VALUE_TAG_NUMBER);
        asm.movsd_store(R_REGS, acc_off + 8, XMM0);
        asm.mov_mem_r(R_CTX, OFF_CTX_STEPS, R9);
        asm.lea_mem(RDI, R_REGS, obj_off);
        asm.mov_rr(RSI, RCX);
        asm.call_abs(helper_copy_slot as *const () as usize);
        asm.jmp(done);

        asm.bind(skip_obj);
        asm.cvtsi2sd_r32(XMM1, R8);
        asm.mov_m8_imm(R_REGS, idx_off, VALUE_TAG_NUMBER);
        asm.movsd_store(R_REGS, idx_off + 8, XMM1);
        asm.mov_m8_imm(R_REGS, acc_off, VALUE_TAG_NUMBER);
        asm.movsd_store(R_REGS, acc_off + 8, XMM0);
        asm.mov_mem_r(R_CTX, OFF_CTX_STEPS, R9);
        asm.bind(done);
    };

    asm.bind(entry_label);
    emit_array_loop_entry_guards(asm, arr_off, idx_off, acc_off, baseline_head);

    asm.mov_r_mem(R9, R_CTX, OFF_CTX_STEPS);
    asm.mov_r_mem(R10, R_CTX, OFF_CTX_SAFEPOINT);
    asm.mov_r_mem(R11, R_HEAP, OFF_HEAP_OBJ_CHUNKS);

    asm.align16();
    asm.bind(loop_head);
    asm.cmp_r32_r32(R8, RDI);
    asm.jcc(CC_GE, exit_box);

    // load arr[j] and validate object entry, shape, and non-proxy flag
    asm.mov_rr(RAX, R8);
    asm.shl_ri(RAX, 4);
    asm.add_rr(RAX, RSI);
    asm.cmp_m8_imm(RAX, 0, VALUE_TAG_OBJECT);
    asm.jcc(CC_NE, deopt_box);
    asm.mov_r_mem(RCX, RAX, 8);
    asm.mov_rr(RAX, RCX);
    asm.shr_ri(RAX, 48);
    asm.cmp_r16_mem(RAX, R_HEAP, OFF_HEAP_ID);
    asm.jcc(CC_NE, deopt_box);
    asm.mov_rr(RAX, RCX);
    asm.and_r32_imm(RAX, 0x00FF_FFFF);
    asm.mov_rr(RDX, RAX);
    asm.shr_r32_ri(RDX, 10);
    asm.and_r32_imm(RAX, 0x3FF);
    asm.mov_r_sib(RDX, R11, RDX, 3, 0);
    const { assert!(ENTRY_OBJ_SIZE == 64) };
    asm.shl_ri(RAX, 6);
    asm.add_rr(RDX, RAX);
    asm.cmp_m32_imm(RDX, OFF_ENTRY_BORROW, 0);
    asm.jcc(CC_L, deopt_box);
    asm.mov_ri32(RAX, plan.shape_id);
    asm.cmp_r32_mem(RAX, RDX, OFF_OBJ_SHAPE_ID);
    asm.jcc(CC_NE, deopt_box);
    asm.test_m8_imm(RDX, OFF_OBJ_JIT_FLAGS, JIT_FLAG_PROXY);
    asm.jcc(CC_NE, deopt_box);
    asm.mov_r_mem(RDX, RDX, OFF_OBJ_PROPS_PTR);

    // verify every referenced slot is a number before touching XMM0
    for &slot_idx in &plan.unique_slots {
        asm.cmp_m8_imm(RDX, slot_idx as i32 * VAL_SIZE, VALUE_TAG_NUMBER);
        asm.jcc(CC_NE, deopt_box);
    }

    // evaluate rhs in exact RPN order on XMM1..XMM3
    let mut sp = 0usize;
    for &op in &plan.rpn {
        match op {
            RpnOp::Prop(slot_idx) => {
                asm.movsd_load(EXPR_XMMS[sp], RDX, slot_idx as i32 * VAL_SIZE + 8);
                sp += 1;
            }
            RpnOp::Add => {
                sp -= 1;
                asm.addsd(EXPR_XMMS[sp - 1], EXPR_XMMS[sp]);
            }
        }
    }
    debug_assert_eq!(sp, 1);
    asm.addsd(XMM0, XMM1);

    asm.add_r32_imm(R8, 1);
    asm.add_ri(R9, plan.body_ops);
    asm.cmp_r_r(R9, R10);
    asm.jcc(CC_AE, safepoint_stub);
    asm.jmp(loop_head);

    asm.bind(exit_box);
    emit_box_and_last_obj(asm);
    asm.jmp(exit_label);

    asm.bind(deopt_box);
    emit_box_and_last_obj(asm);
    asm.jmp(baseline_head);

    asm.bind(safepoint_stub);
    emit_box_and_last_obj(asm);
    asm.mov_mem_r(R_CTX, OFF_CTX_SP, R_SP);
    asm.mov_rr(RDI, R_CTX);
    asm.call_abs(helper_safepoint as *const () as usize);
    asm.test_r32(RAX, RAX);
    asm.jcc(CC_NE, epilogue);
    asm.mov_r_mem(R_SP, R_CTX, OFF_CTX_SP);
    asm.mov_r_mem(R_REGS, R_CTX, OFF_CTX_REGS);
    asm.jmp(entry_label);
}

pub(super) fn emit_array_sum_loop(
    asm: &mut Asm,
    plan: &ArraySumLoopPlan,
    entry_label: usize,
    baseline_head: usize,
    exit_label: usize,
    epilogue: usize,
) {
    let arr_off = plan.arr_reg as i32 * VAL_SIZE;
    let idx_off = plan.idx_reg as i32 * VAL_SIZE;
    let acc_off = plan.acc_reg as i32 * VAL_SIZE;

    let loop_head = asm.label();
    let exit_box = asm.label();
    let deopt_box = asm.label();
    let safepoint_stub = asm.label();

    let emit_box = |asm: &mut Asm| {
        asm.cvtsi2sd_r32(XMM1, R8);
        asm.mov_m8_imm(R_REGS, idx_off, VALUE_TAG_NUMBER);
        asm.movsd_store(R_REGS, idx_off + 8, XMM1);
        asm.mov_m8_imm(R_REGS, acc_off, VALUE_TAG_NUMBER);
        asm.movsd_store(R_REGS, acc_off + 8, XMM0);
        asm.mov_mem_r(R_CTX, OFF_CTX_STEPS, R9);
    };

    asm.bind(entry_label);
    emit_array_loop_entry_guards(asm, arr_off, idx_off, acc_off, baseline_head);

    asm.mov_r_mem(R9, R_CTX, OFF_CTX_STEPS);
    asm.mov_r_mem(R10, R_CTX, OFF_CTX_SAFEPOINT);

    asm.align16();
    asm.bind(loop_head);
    asm.cmp_r32_r32(R8, RDI);
    asm.jcc(CC_GE, exit_box);

    // check element tag before modifying XMM0 so deopt preserves exact acc
    asm.mov_rr(RAX, R8);
    asm.shl_ri(RAX, 4);
    asm.add_rr(RAX, RSI);
    asm.cmp_m8_imm(RAX, 0, VALUE_TAG_NUMBER);
    asm.jcc(CC_NE, deopt_box);
    asm.movsd_load(XMM1, RAX, 8);
    if plan.is_sub {
        asm.subsd(XMM0, XMM1);
    } else {
        asm.addsd(XMM0, XMM1);
    }

    asm.add_r32_imm(R8, 1);
    asm.add_ri(R9, plan.body_ops);
    asm.cmp_r_r(R9, R10);
    asm.jcc(CC_AE, safepoint_stub);
    asm.jmp(loop_head);

    asm.bind(exit_box);
    emit_box(asm);
    asm.jmp(exit_label);

    asm.bind(deopt_box);
    emit_box(asm);
    asm.jmp(baseline_head);

    asm.bind(safepoint_stub);
    emit_box(asm);
    asm.mov_mem_r(R_CTX, OFF_CTX_SP, R_SP);
    asm.mov_rr(RDI, R_CTX);
    asm.call_abs(helper_safepoint as *const () as usize);
    asm.test_r32(RAX, RAX);
    asm.jcc(CC_NE, epilogue);
    asm.mov_r_mem(R_SP, R_CTX, OFF_CTX_SP);
    asm.mov_r_mem(R_REGS, R_CTX, OFF_CTX_REGS);
    asm.jmp(entry_label);
}

const MAX_FILL_RPN: usize = 8;
const MAX_FILL_DEPTH: usize = 4;
const FILL_XMMS: [u8; MAX_FILL_DEPTH] = [XMM0, XMM1, XMM2, XMM3];

#[derive(Clone, Copy)]
enum FillOp {
    Const(f64),
    Idx,
    Elem(u8),
    Bin(BinaryOperator),
    Sqrt,
}

#[derive(Clone, Copy)]
enum PendingCall {
    Method(usize),
    Plain(usize),
}

impl PendingCall {
    fn arg_base(self) -> usize {
        match self {
            Self::Method(base) | Self::Plain(base) => base,
        }
    }
}

pub(super) struct ArrayFillLoopPlan {
    pub(super) backedge_pc: usize,
    pub(super) exit_pc: usize,
    bound_arr: u16,
    dst_arr: u16,
    src_a: Option<u16>,
    src_b: Option<u16>,
    idx_reg: u16,
    uses_sqrt: bool,
    rpn: Vec<FillOp>,
    body_ops: i32,
}

pub(super) fn match_array_fill_loop(
    code: &Code,
    head_pc: usize,
    is_target: &[bool],
) -> Option<ArrayFillLoopPlan> {
    let (idx_reg, bound_arr, exit_pc) = match_array_for_head(code, head_pc, is_target)?;
    let ops = &code.ops;

    let pc = skip_nops(ops, is_target, head_pc + 3, exit_pc)?;
    if is_target[pc] {
        return None;
    }
    let Op::GetReg { reg: dst_arr, .. } = ops[pc] else {
        return None;
    };
    if dst_arr == idx_reg {
        return None;
    }

    let pc = skip_nops(ops, is_target, pc + 1, exit_pc)?;
    if is_target[pc] {
        return None;
    }
    let Op::GetReg { reg: r, .. } = ops[pc] else {
        return None;
    };
    if r != idx_reg {
        return None;
    }

    let mut rpn = Vec::with_capacity(MAX_FILL_RPN);
    let mut call_stack: Vec<PendingCall> = Vec::new();
    let mut src_a: Option<u16> = None;
    let mut src_b: Option<u16> = None;
    let mut uses_sqrt = false;
    let mut depth = 0usize;
    let mut pc = pc + 1;
    let after_set = loop {
        pc = skip_nops(ops, is_target, pc, exit_pc)?;
        if is_target[pc] {
            return None;
        }
        match ops[pc] {
            Op::SetIndexPop if depth == 1 && call_stack.is_empty() && !rpn.is_empty() => {
                break pc + 1;
            }
            Op::SetIndex
                if depth == 1
                    && call_stack.is_empty()
                    && !rpn.is_empty()
                    && pc + 1 < exit_pc
                    && !is_target[pc + 1]
                    && matches!(ops[pc + 1], Op::Pop) =>
            {
                break pc + 2;
            }
            Op::Number(c) => {
                if rpn.len() >= MAX_FILL_RPN || depth >= MAX_FILL_DEPTH {
                    return None;
                }
                rpn.push(FillOp::Const(c));
                depth += 1;
                pc += 1;
            }
            Op::GetReg { reg, .. } if reg == idx_reg => {
                if rpn.len() >= MAX_FILL_RPN || depth >= MAX_FILL_DEPTH {
                    return None;
                }
                rpn.push(FillOp::Idx);
                depth += 1;
                pc += 1;
            }
            Op::GetRegIndex { array, index } if index == idx_reg && array != idx_reg => {
                if rpn.len() >= MAX_FILL_RPN || depth >= MAX_FILL_DEPTH {
                    return None;
                }
                let slot = if src_a == Some(array) {
                    0
                } else if src_b == Some(array) {
                    1
                } else if src_a.is_none() {
                    src_a = Some(array);
                    0
                } else if src_b.is_none() {
                    src_b = Some(array);
                    1
                } else {
                    return None;
                };
                rpn.push(FillOp::Elem(slot));
                depth += 1;
                pc += 1;
            }
            Op::Binary(
                op @ (BinaryOperator::Add
                | BinaryOperator::Subtract
                | BinaryOperator::Multiply
                | BinaryOperator::Divide),
            ) => {
                let min_depth = call_stack.last().map(|c| c.arg_base() + 2).unwrap_or(2);
                if depth < min_depth || rpn.len() >= MAX_FILL_RPN {
                    return None;
                }
                rpn.push(FillOp::Bin(op));
                depth -= 1;
                pc += 1;
            }
            Op::GetGlobal(math_idx) if matches!(code.names.get(math_idx as usize), Some(n) if &**n == "Math") =>
            {
                let p1 = skip_nops(ops, is_target, pc + 1, exit_pc)?;
                if is_target[p1] {
                    return None;
                }
                let (kind, p_prop) = if matches!(ops[p1], Op::Dup) {
                    let p2 = skip_nops(ops, is_target, p1 + 1, exit_pc)?;
                    if is_target[p2] {
                        return None;
                    }
                    (PendingCall::Method(depth), p2)
                } else {
                    (PendingCall::Plain(depth), p1)
                };
                let Op::GetProp { name: sqrt_idx, .. } = ops[p_prop] else {
                    return None;
                };
                if !matches!(code.names.get(sqrt_idx as usize), Some(n) if &**n == "sqrt") {
                    return None;
                }
                if call_stack.len() >= 2 {
                    return None;
                }
                uses_sqrt = true;
                call_stack.push(kind);
                pc = p_prop + 1;
            }
            Op::CallMethod(1) => {
                let Some(PendingCall::Method(base)) = call_stack.pop() else {
                    return None;
                };
                if depth != base + 1 || rpn.len() >= MAX_FILL_RPN {
                    return None;
                }
                rpn.push(FillOp::Sqrt);
                pc += 1;
            }
            Op::Call(1) => {
                let Some(PendingCall::Plain(base)) = call_stack.pop() else {
                    return None;
                };
                if depth != base + 1 || rpn.len() >= MAX_FILL_RPN {
                    return None;
                }
                rpn.push(FillOp::Sqrt);
                pc += 1;
            }
            _ => return None,
        }
    };

    let backedge_pc = match_inc_backedge(ops, is_target, after_set, head_pc, exit_pc, idx_reg)?;
    let body_ops = i32::try_from((backedge_pc + 1).saturating_sub(head_pc).max(1)).ok()?;
    Some(ArrayFillLoopPlan {
        backedge_pc,
        exit_pc,
        bound_arr,
        dst_arr,
        src_a,
        src_b,
        idx_reg,
        uses_sqrt,
        rpn,
        body_ops,
    })
}

pub(super) fn emit_array_fill_loop(
    asm: &mut Asm,
    plan: &ArrayFillLoopPlan,
    entry_label: usize,
    baseline_head: usize,
    exit_label: usize,
    epilogue: usize,
) {
    let bound_off = plan.bound_arr as i32 * VAL_SIZE;
    let dst_off = plan.dst_arr as i32 * VAL_SIZE;
    let idx_off = plan.idx_reg as i32 * VAL_SIZE;

    let need_a_ptr = plan.src_a.filter(|&r| r != plan.dst_arr);
    let need_b_ptr = plan
        .src_b
        .filter(|&r| r != plan.dst_arr && Some(r) != need_a_ptr);
    let src_a_base = plan
        .src_a
        .map(|r| if r == plan.dst_arr { RSI } else { R11 });
    let src_b_base = plan.src_b.map(|r| {
        if r == plan.dst_arr {
            RSI
        } else if Some(r) == need_a_ptr {
            R11
        } else {
            RCX
        }
    });
    // if dst is also a source array, the element read already proves dst[i] is a number
    let dst_checked = plan.src_a == Some(plan.dst_arr) || plan.src_b == Some(plan.dst_arr);

    let loop_head = asm.label();
    let exit_box = asm.label();
    let deopt_box = asm.label();
    let safepoint_stub = asm.label();

    let emit_box = |asm: &mut Asm| {
        asm.cvtsi2sd_r32(XMM1, R8);
        asm.mov_m8_imm(R_REGS, idx_off, VALUE_TAG_NUMBER);
        asm.movsd_store(R_REGS, idx_off + 8, XMM1);
        asm.mov_mem_r(R_CTX, OFF_CTX_STEPS, R9);
    };

    asm.bind(entry_label);
    if plan.uses_sqrt {
        asm.mov_rr(RDI, R_RT);
        asm.call_abs(helper_is_native_math_sqrt as *const () as usize);
        asm.test_r32(RAX, RAX);
        asm.jcc(CC_E, baseline_head);
    }

    // guard bound_arr first so RDI holds loop_len for subsequent length checks
    emit_dense_array_guard(
        asm,
        bound_off,
        R9,
        RDI,
        plan.bound_arr == plan.dst_arr,
        baseline_head,
    );
    if plan.dst_arr == plan.bound_arr {
        asm.mov_rr(RSI, R9);
    } else {
        emit_dense_array_guard(asm, dst_off, RSI, RAX, true, baseline_head);
        asm.cmp_r32_r32(RAX, RDI);
        asm.jcc(CC_B, baseline_head);
    }
    if let Some(a_reg) = need_a_ptr {
        if a_reg == plan.bound_arr {
            asm.mov_rr(R10, R9);
        } else {
            emit_dense_array_guard(asm, a_reg as i32 * VAL_SIZE, R10, RAX, false, baseline_head);
            asm.cmp_r32_r32(RAX, RDI);
            asm.jcc(CC_B, baseline_head);
        }
    }
    if let Some(b_reg) = need_b_ptr {
        if b_reg == plan.bound_arr {
            asm.mov_rr(R8, R9);
        } else {
            emit_dense_array_guard(asm, b_reg as i32 * VAL_SIZE, R8, RAX, false, baseline_head);
            asm.cmp_r32_r32(RAX, RDI);
            asm.jcc(CC_B, baseline_head);
        }
    }
    if need_a_ptr.is_some() {
        asm.mov_rr(R11, R10);
    }
    if need_b_ptr.is_some() {
        asm.mov_rr(RCX, R8);
    }

    emit_idx_guard(asm, idx_off, baseline_head);
    asm.mov_r_mem(R9, R_CTX, OFF_CTX_STEPS);
    asm.mov_r_mem(R10, R_CTX, OFF_CTX_SAFEPOINT);

    asm.align16();
    asm.bind(loop_head);
    asm.cmp_r32_r32(R8, RDI);
    asm.jcc(CC_GE, exit_box);

    let mut sp = 0usize;
    for &op in &plan.rpn {
        match op {
            FillOp::Const(c) => {
                asm.mov_ri64(RAX, c.to_bits());
                asm.movq_xmm_r(FILL_XMMS[sp], RAX);
                sp += 1;
            }
            FillOp::Idx => {
                asm.cvtsi2sd_r32(FILL_XMMS[sp], R8);
                sp += 1;
            }
            FillOp::Elem(slot) => {
                let base = if slot == 0 {
                    src_a_base.expect("src_a base")
                } else {
                    src_b_base.expect("src_b base")
                };
                asm.mov_rr(RAX, R8);
                asm.shl_ri(RAX, 4);
                asm.add_rr(RAX, base);
                asm.cmp_m8_imm(RAX, 0, VALUE_TAG_NUMBER);
                asm.jcc(CC_NE, deopt_box);
                asm.movsd_load(FILL_XMMS[sp], RAX, 8);
                sp += 1;
            }
            FillOp::Bin(bin_op) => {
                sp -= 1;
                let dst = FILL_XMMS[sp - 1];
                let src = FILL_XMMS[sp];
                match bin_op {
                    BinaryOperator::Add => asm.addsd(dst, src),
                    BinaryOperator::Subtract => asm.subsd(dst, src),
                    BinaryOperator::Multiply => asm.mulsd(dst, src),
                    BinaryOperator::Divide => asm.divsd(dst, src),
                    _ => unreachable!(),
                }
            }
            FillOp::Sqrt => {
                let top = FILL_XMMS[sp - 1];
                asm.sqrtsd(top, top);
            }
        }
    }
    debug_assert_eq!(sp, 1);

    asm.mov_rr(RDX, R8);
    asm.shl_ri(RDX, 4);
    asm.add_rr(RDX, RSI);
    if !dst_checked {
        // only overwrite existing non-hole non-heap slots so no drop or write barrier is needed
        asm.movzx_r_m8(RAX, RDX, 0);
        asm.cmp_r8_imm(RAX, VALUE_TAG_UNINITIALIZED);
        asm.jcc(CC_E, deopt_box);
        asm.cmp_r8_imm(RAX, VALUE_TAG_ARRAY_ITER);
        asm.jcc(CC_A, deopt_box);
    }
    asm.mov_m8_imm(RDX, 0, VALUE_TAG_NUMBER);
    asm.movsd_store(RDX, 8, XMM0);

    asm.add_r32_imm(R8, 1);
    asm.add_ri(R9, plan.body_ops);
    asm.cmp_r_r(R9, R10);
    asm.jcc(CC_AE, safepoint_stub);
    asm.jmp(loop_head);

    asm.bind(exit_box);
    emit_box(asm);
    asm.jmp(exit_label);

    asm.bind(deopt_box);
    emit_box(asm);
    asm.jmp(baseline_head);

    asm.bind(safepoint_stub);
    emit_box(asm);
    asm.mov_mem_r(R_CTX, OFF_CTX_SP, R_SP);
    asm.mov_rr(RDI, R_CTX);
    asm.call_abs(helper_safepoint as *const () as usize);
    asm.test_r32(RAX, RAX);
    asm.jcc(CC_NE, epilogue);
    asm.mov_r_mem(R_SP, R_CTX, OFF_CTX_SP);
    asm.mov_r_mem(R_REGS, R_CTX, OFF_CTX_REGS);
    asm.jmp(entry_label);
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    fn run_js(script: &str) -> Result<String, String> {
        let document = crate::dom::Document::parse("<p id='out'></p>").expect("doc");
        let mut rt = super::super::ScriptRuntime::new(Rc::new(RefCell::new(document)));
        rt.execute(script).map_err(|e| e.to_string())?;
        rt.execute("document.getElementById('out').textContent")
            .map_err(|e| e.to_string())?;
        Ok(rt
            .document
            .borrow()
            .find_element_by_id("out")
            .map(|id| rt.document.borrow().text_content(id))
            .unwrap_or_default())
    }

    #[test]
    fn prop_sum_loop_happy_path_and_float_edge_cases() {
        let out = run_js(
            r#"
            function sum2(arr, acc) {
                var o;
                for (var j = 0; j < arr.length; j++) {
                    o = arr[j];
                    acc += o.x + o.y;
                }
                return [acc, o === arr[arr.length - 1]];
            }
            function sumEmpty(arr, sentinel) {
                var acc = 0;
                var o = sentinel;
                for (var j = 0; j < arr.length; j++) {
                    o = arr[j];
                    acc += o.x;
                }
                return [acc, o === sentinel];
            }
            function sumNonAssoc(arr, acc) {
                var o;
                for (var j = 0; j < arr.length; j++) {
                    o = arr[j];
                    acc += (o.a + o.b) + (o.c + o.d);
                }
                return acc;
            }
            function sum6(arr) {
                var acc = 0;
                var o;
                for (var j = 0; j < arr.length; j++) {
                    o = arr[j];
                    acc += o.a + o.b + o.c + o.d + o.e + o.f;
                }
                return acc;
            }
            const pts = [];
            for (let i = 0; i < 64; i++) pts.push({ x: i, y: -i * 0.5 });
            const negZeroArr = [{ x: -0, y: -0 }, { x: -0, y: -0 }];
            const nanArr = [{ x: 1, y: NaN }, { x: 2, y: 3 }];
            const naArr = [];
            for (let i = 0; i < 32; i++) naArr.push({ a: 1e16, b: -1e16, c: 1, d: 2 });
            const sixArr = [];
            for (let i = 0; i < 32; i++) sixArr.push({ a: 1, b: 2, c: 3, d: 4, e: 5, f: i });
            const sentinel = { tag: "keep" };

            let r1, rEmpty, rNegZero, rNan, rNa, r6;
            for (let k = 0; k < 40; k++) {
                r1 = sum2(pts, 0);
                sumEmpty([{ x: 1 }], sentinel);
                rEmpty = sumEmpty([], sentinel);
                rNegZero = sum2(negZeroArr, -0);
                rNan = sum2(nanArr, 0);
                rNa = sumNonAssoc(naArr, 0);
                r6 = sum6(sixArr);
            }
            document.getElementById("out").textContent = [
                r1[0],
                r1[1],
                rEmpty[0],
                rEmpty[1],
                1 / rNegZero[0],
                Number.isNaN(rNan[0]),
                rNa,
                r6,
            ].join("|");
            "#,
        )
        .unwrap();
        assert_eq!(out, "1008|true|0|true|-Infinity|true|96|976");
    }

    #[test]
    fn prop_sum_loop_deopts_and_rejects_guards_cleanly() {
        let out = run_js(
            r#"
            function sum(arr, j, acc) {
                var o = null;
                for (; j < arr.length; j++) {
                    o = arr[j];
                    acc += o.x + o.y;
                }
                return String(acc) + ":" + (o === arr[arr.length - 1]);
            }
            const base = [];
            for (let i = 0; i < 40; i++) base.push({ x: 1, y: 2 });
            for (let k = 0; k < 40; k++) sum(base, 0, 0);

            const holeSparse = [{ x: 1, y: 2 }, , { x: 3, y: 4 }];
            const shaped = base.slice();
            shaped[15] = { y: 2, x: 1 };
            const withNull = base.slice();
            withNull[10] = null;
            const withProxy = base.slice();
            withProxy[12] = new Proxy({ x: 1, y: 2 }, { get(t, p) { return t[p] + 10; } });
            const withGetter = base.slice();
            withGetter[8] = { x: 1, get y() { return 50; } };
            const withStr = base.slice();
            withStr[5] = { x: 1, y: "Z" };
            const withExtra = base.slice();
            withExtra.extra = 1;
            const arrayLike = { 0: { x: 1, y: 2 }, length: 1 };

            const rHole = (() => {
                try { return sum(holeSparse, 0, 0); } catch (e) { return "err"; }
            })();
            const rShape = sum(shaped, 0, 0);
            const rNull = (() => {
                try { return sum(withNull, 0, 0); } catch (e) { return "err"; }
            })();
            const rProxy = sum(withProxy, 0, 0);
            const rGetter = sum(withGetter, 0, 0);
            const rStr = sum(withStr, 0, 0);
            const rExtra = sum(withExtra, 0, 0);
            const rLike = sum(arrayLike, 0, 0);
            const rNegJ = (() => {
                try { return sum(base, -1, 0); } catch (e) { return "err"; }
            })();
            const rFloatJ = (() => {
                try { return sum(base, 38.5, 0); } catch (e) { return "err"; }
            })();
            const rStrAcc = sum([{ x: 1, y: 2 }], 0, "p:");

            document.getElementById("out").textContent = [
                rHole, rShape, rNull, rProxy, rGetter, rStr,
                rExtra, rLike, rNegJ, rFloatJ, rStrAcc,
            ].join("|");
            "#,
        )
        .unwrap();
        assert_eq!(
            out,
            format!(
                "err|120:true|err|140:true|168:true|151Z{}:true|120:true|3:true|err|err|p:3:true",
                "3".repeat(34)
            )
        );
    }

    #[test]
    fn prop_sum_loop_fires_safepoint_in_long_loop() {
        let out = run_js(
            r#"
            function sumLong(arr) {
                var acc = 0;
                var o;
                for (var j = 0; j < arr.length; j++) {
                    o = arr[j];
                    acc += o.x + o.y;
                }
                return [acc, o === arr[arr.length - 1]];
            }
            const arr = [];
            for (let i = 0; i < 40000; i++) arr.push({ x: 1, y: 2 });
            let r;
            for (let k = 0; k < 20; k++) r = sumLong(arr);
            document.getElementById("out").textContent = r[0] + ":" + r[1];
            "#,
        )
        .unwrap();
        assert_eq!(out, "120000:true");
    }

    #[test]
    fn prop_sum_loop_upgrades_via_tier2_osr_after_earlier_loop() {
        let out = run_js(
            r#"
            function benchLike() {
                var acc = 0;
                var items = new Array(2000);
                for (var i = 0; i < 2000; i++) {
                    items[i] = { id: i, x: i * 1.5, y: i & 255, tag: "item_" + (i & 31) };
                }
                for (var pass = 0; pass < 10; pass++) {
                    for (var j = 0; j < items.length; j++) {
                        var o = items[j];
                        acc += o.x + o.y + o.id;
                    }
                }
                return Math.round(acc);
            }
            document.getElementById("out").textContent = String(benchLike());
            "#,
        )
        .unwrap();
        let expected: i64 = 10 * (0..2000i64).map(|i| i + (i & 255)).sum::<i64>()
            + (10.0 * (0..2000).map(|i| i as f64 * 1.5).sum::<f64>()).round() as i64;
        assert_eq!(out, expected.to_string());
    }

    #[test]
    fn array_sum_loop_happy_path_and_float_edge_cases() {
        let out = run_js(
            r#"
            function sumAdd(arr, acc) {
                for (var j = 0; j < arr.length; j++) {
                    acc += arr[j];
                }
                return acc;
            }
            function sumSub(arr, acc) {
                for (var j = 0; j < arr.length; j++) {
                    acc -= arr[j];
                }
                return acc;
            }
            const ints = [];
            const floats = [];
            for (let i = 0; i < 64; i++) {
                ints.push(i);
                floats.push(i * 0.5);
            }
            const negZero = [-0, -0, -0];
            const withNan = [1, NaN, 3];
            let rAdd, rSub, rFloat, rNegZero, rNan, rEmpty;
            for (let k = 0; k < 40; k++) {
                rAdd = sumAdd(ints, 0);
                rSub = sumSub(ints, 100);
                rFloat = sumAdd(floats, 0.5);
                rNegZero = sumAdd(negZero, -0);
                rNan = sumAdd(withNan, 0);
                rEmpty = sumAdd([], 42);
            }
            document.getElementById("out").textContent = [
                rAdd, rSub, rFloat, 1 / rNegZero, Number.isNaN(rNan), rEmpty
            ].join("|");
            "#,
        )
        .unwrap();
        assert_eq!(out, "2016|-1916|1008.5|-Infinity|true|42");
    }

    #[test]
    fn array_sum_loop_deopts_and_rejects_guards_cleanly() {
        let out = run_js(
            r#"
            function sum(arr, j, acc) {
                for (; j < arr.length; j++) {
                    acc += arr[j];
                }
                return String(acc);
            }
            const base = [];
            for (let i = 0; i < 40; i++) base.push(2);
            for (let k = 0; k < 40; k++) sum(base, 0, 0);

            const hole = [1, , 3];
            const withStr = [1, 2, "Z", 4];
            const withExtra = base.slice();
            withExtra.extra = 1;
            const arrayLike = { 0: 5, 1: 6, length: 2 };

            const rHole = sum(hole, 0, 0);
            const rStr = sum(withStr, 0, 0);
            const rExtra = sum(withExtra, 0, 0);
            const rLike = sum(arrayLike, 0, 0);
            const rNegJ = sum(base, -1, 0);
            const rFloatJ = sum(base, 38.5, 0);
            const rStrAcc = sum([1, 2], 0, "p:");

            document.getElementById("out").textContent = [
                rHole, rStr, rExtra, rLike, rNegJ, rFloatJ, rStrAcc
            ].join("|");
            "#,
        )
        .unwrap();
        assert_eq!(out, "NaN|3Z4|80|11|NaN|NaN|p:12");
    }

    #[test]
    fn array_sum_loop_fires_safepoint_in_long_loop() {
        let out = run_js(
            r#"
            function sumLong(arr) {
                var acc = 0;
                for (var j = 0; j < arr.length; j++) {
                    acc += arr[j];
                }
                return acc;
            }
            const arr = [];
            for (let i = 0; i < 40000; i++) arr.push(3);
            let r;
            for (let k = 0; k < 20; k++) r = sumLong(arr);
            document.getElementById("out").textContent = String(r);
            "#,
        )
        .unwrap();
        assert_eq!(out, "120000");
    }

    #[test]
    fn array_sum_loop_upgrades_via_tier2_osr_after_earlier_loop() {
        let out = run_js(
            r#"
            function benchLike() {
                var acc = 0;
                var items = new Array(2000);
                for (var i = 0; i < 2000; i++) {
                    items[i] = i * 1.5;
                }
                for (var pass = 0; pass < 10; pass++) {
                    for (var j = 0; j < items.length; j++) {
                        acc += items[j];
                    }
                }
                return Math.round(acc);
            }
            document.getElementById("out").textContent = String(benchLike());
            "#,
        )
        .unwrap();
        let expected = (10.0 * (0..2000).map(|i| i as f64 * 1.5).sum::<f64>()).round() as i64;
        assert_eq!(out, expected.to_string());
    }

    #[test]
    fn array_fill_loop_happy_path_and_aliasing() {
        let out = run_js(
            r#"
            function fillConst(a) {
                for (var i = 0; i < a.length; i++) a[i] = 7;
            }
            function fillIdx(a) {
                for (var i = 0; i < a.length; i++) a[i] = i;
            }
            function fillLinear(a) {
                for (var i = 0; i < a.length; i++) a[i] = i * 2.5 + 1;
            }
            function incInPlace(a) {
                for (var i = 0; i < a.length; i++) a[i] = a[i] + 1;
            }
            function addArrays(out, a, b) {
                for (var i = 0; i < out.length; i++) out[i] = a[i] + b[i];
            }
            const a = new Array(32).fill(0);
            const b = new Array(32).fill(0);
            const c = new Array(32).fill(0);
            const out = new Array(32).fill(0);
            const edge = [-0, NaN, Infinity, -Infinity];
            for (let k = 0; k < 40; k++) {
                fillConst(a);
                fillIdx(b);
                fillLinear(c);
                incInPlace(c);
                addArrays(out, a, c);
            }
            const edgeOut = [0, 0, 0, 0];
            for (let k = 0; k < 40; k++) {
                addArrays(edgeOut, edge, [-0, 1, 2, Infinity]);
            }
            document.getElementById("out").textContent = [
                a[0], a[31],
                b[0], b[31],
                c[0], c[4],
                out[0], out[4],
                1 / edgeOut[0],
                Number.isNaN(edgeOut[1]),
                edgeOut[2],
                Number.isNaN(edgeOut[3]),
            ].join("|");
            "#,
        )
        .unwrap();
        assert_eq!(out, "7|7|0|31|2|12|9|19|-Infinity|true|Infinity|true");
    }

    #[test]
    fn array_fill_loop_deopts_on_holes_heap_elems_extra_and_bounds() {
        let out = run_js(
            r#"
            function fillConst(a) {
                for (var i = 0; i < a.length; i++) a[i] = 5;
                return a;
            }
            function addArrays(out, a, b) {
                for (var i = 0; i < out.length; i++) out[i] = a[i] + b[i];
                return out;
            }
            const warm = new Array(40).fill(0);
            const warmA = new Array(40).fill(1);
            const warmB = new Array(40).fill(2);
            for (let k = 0; k < 40; k++) {
                fillConst(warm);
                addArrays(warm, warmA, warmB);
            }

            const hole = new Array(20);
            fillConst(hole);

            const dstHeap = [0, 1, "x", 3];
            fillConst(dstHeap);

            const srcHeapOut = [0, 0, 0, 0];
            addArrays(srcHeapOut, [1, "s", 3, 4], [10, 20, 30, 40]);

            const withExtra = [0, 1, 2, 3];
            withExtra.extra = 9;
            fillConst(withExtra);

            const shortOut = [0, 0, 0, 0];
            addArrays(shortOut, [10, 20], [1, 2, 3, 4]);

            document.getElementById("out").textContent = [
                hole[0], hole[19],
                dstHeap[0], dstHeap[2], dstHeap[3],
                srcHeapOut[0], srcHeapOut[1], srcHeapOut[3],
                withExtra[0], withExtra.extra,
                shortOut[0], shortOut[1], Number.isNaN(shortOut[2]), Number.isNaN(shortOut[3]),
            ].join("|");
            "#,
        )
        .unwrap();
        assert_eq!(out, "5|5|5|5|5|11|s20|44|5|9|11|22|true|true");
    }

    #[test]
    fn array_fill_loop_math_sqrt_and_patched_guard() {
        let out = run_js(
            r#"
            function fillSqrt(out, src) {
                for (var i = 0; i < out.length; i++) {
                    out[i] = Math.sqrt(src[i]);
                }
            }
            const src = [0, -0, 4, 9, -1, NaN, Infinity, -Infinity];
            const out = new Array(src.length).fill(0);
            for (let k = 0; k < 40; k++) {
                fillSqrt(out, src);
            }
            const baseline = [
                out[0],
                1 / out[1],
                out[2],
                out[3],
                Number.isNaN(out[4]),
                Number.isNaN(out[5]),
                out[6],
                Number.isNaN(out[7]),
            ].join(",");

            const origSqrt = Math.sqrt;
            Math.sqrt = function (x) { return x + 100; };
            fillSqrt(out, [1, 2, 3, 4, 5, 6, 7, 8]);
            const patched = out[0] + "," + out[3];
            Math.sqrt = origSqrt;

            const origMath = Math;
            Math = { sqrt: function (x) { return x * 10; } };
            fillSqrt(out, [1, 2, 3, 4, 5, 6, 7, 8]);
            const shadowed = out[0] + "," + out[3];
            Math = origMath;

            fillSqrt(out, [16, 25, 36, 49, 64, 81, 100, 121]);
            const restored = out[0] + "," + out[7];

            document.getElementById("out").textContent = [
                baseline, patched, shadowed, restored
            ].join("|");
            "#,
        )
        .unwrap();
        assert_eq!(
            out,
            "0,-Infinity,2,3,true,true,Infinity,true|101,104|10,40|4,11"
        );
    }

    #[test]
    fn array_fill_loop_safepoint_and_tier2_osr() {
        let out = run_js(
            r#"
            function fillLong(a) {
                for (var i = 0; i < a.length; i++) a[i] = i + 1;
                return a[0] + ":" + a[a.length - 1];
            }
            const big = new Array(40000).fill(0);
            let rLong;
            for (let k = 0; k < 20; k++) rLong = fillLong(big);

            function osrFill() {
                var a = new Array(2000).fill(0);
                var b = new Array(2000).fill(0);
                for (var i = 0; i < a.length; i++) a[i] = i * 2;
                for (var pass = 0; pass < 10; pass++) {
                    for (var j = 0; j < b.length; j++) {
                        b[j] = a[j] + 1;
                    }
                }
                return b[0] + ":" + b[1999];
            }
            document.getElementById("out").textContent = rLong + "|" + osrFill();
            "#,
        )
        .unwrap();
        assert_eq!(out, "1:40000|1:3999");
    }
}
