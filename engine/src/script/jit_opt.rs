// tier-2 inner-loop emitter for dense array property-sum loops:
// guards array, index, accumulator, and per-object shape/flags once,
// validates all property tags before mutating XMM0, and rolls back cleanly on deopt

use super::ast::BinaryOperator;
use super::compiler::{Code, Op};
use super::jit::{
    Asm, CC_A, CC_AE, CC_E, CC_GE, CC_L, CC_NE, CC_P, CC_S, ENTRY_ARR_SIZE, ENTRY_OBJ_SIZE,
    OFF_ARR_ENTRY_BORROW, OFF_ARR_EXTRA, OFF_ARR_LEN, OFF_ARR_PTR, OFF_CTX_REGS, OFF_CTX_SAFEPOINT,
    OFF_CTX_SP, OFF_CTX_STEPS, OFF_ENTRY_BORROW, OFF_HEAP_ARR_CHUNKS, OFF_HEAP_ID,
    OFF_HEAP_OBJ_CHUNKS, OFF_OBJ_JIT_FLAGS, OFF_OBJ_PROPS_PTR, OFF_OBJ_SHAPE_ID, R_CTX, R_HEAP,
    R_REGS, R_SP, R8, R9, R10, R11, RAX, RCX, RDI, RDX, RSI, VAL_SIZE, XMM0, XMM1, XMM2, XMM3,
    helper_copy_slot, helper_safepoint,
};
use super::object::JIT_FLAG_PROXY;
use super::{VALUE_TAG_ARRAY, VALUE_TAG_NUMBER, VALUE_TAG_OBJECT};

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

fn emit_array_loop_entry_guards(
    asm: &mut Asm,
    arr_off: i32,
    idx_off: i32,
    acc_off: i32,
    baseline_head: usize,
) {
    // entry guard: dense array with extra == null and len <= i32::MAX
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
    asm.jcc(CC_L, baseline_head);
    asm.cmp_m64_imm(RDX, OFF_ARR_EXTRA, 0);
    asm.jcc(CC_NE, baseline_head);
    asm.mov_r_mem(RSI, RDX, OFF_ARR_PTR);
    asm.mov_r32_mem(RDI, RDX, OFF_ARR_LEN);
    asm.cmp_r32_imm(RDI, i32::MAX);
    asm.jcc(CC_A, baseline_head);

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
}
