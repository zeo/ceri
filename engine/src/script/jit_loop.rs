// register-resident unboxed i32 inner-loop emitter for hot pure-numeric bytecode loops:
// guards entry types once, keeps loop-carried locals in x86-64 GPRs with zero memory traffic,
// and re-boxes back to R_REGS on loop exit, safepoint, or signed i32 overflow

use super::VALUE_TAG_NUMBER;
use super::ast::BinaryOperator;
use super::compiler::{Code, Op};
use super::jit::{
    Asm, CC_AE, CC_E, CC_G, CC_GE, CC_L, CC_LE, CC_NE, CC_O, CC_P, OFF_CTX_REGS, OFF_CTX_SAFEPOINT,
    OFF_CTX_SP, OFF_CTX_STEPS, R_CTX, R_REGS, R_SP, R8, R9, R10, R11, RAX, RCX, RDI, RDX, RSI,
    VAL_SIZE, XMM0, XMM1, helper_safepoint,
};

const MAX_LOOP_REGS: usize = 4;
const LOOP_GPR_POOL: [u8; MAX_LOOP_REGS] = [RSI, RDI, R8, R11];
// hold the parts of an expression still to be used; RCX is left out, since shifts need it
const SCRATCH: [u8; 2] = [RAX, RDX];

#[derive(Clone, Copy)]
enum ValSrc {
    Reg(u16),
    Imm(i32),
}

#[derive(Clone, Copy)]
enum LoopCmp {
    Less,
    LessEqual,
    Greater,
    GreaterEqual,
    NotEqual,
}

impl LoopCmp {
    fn from_bin(op: BinaryOperator) -> Option<Self> {
        match op {
            BinaryOperator::Less => Some(Self::Less),
            BinaryOperator::LessEqual => Some(Self::LessEqual),
            BinaryOperator::Greater => Some(Self::Greater),
            BinaryOperator::GreaterEqual => Some(Self::GreaterEqual),
            BinaryOperator::StrictNotEqual | BinaryOperator::NotEqual => Some(Self::NotEqual),
            _ => None,
        }
    }

    fn invert_exit_cc(self) -> u8 {
        match self {
            Self::Less => CC_GE,
            Self::LessEqual => CC_G,
            Self::Greater => CC_LE,
            Self::GreaterEqual => CC_L,
            Self::NotEqual => CC_E,
        }
    }
}

#[derive(Clone, Copy)]
enum ExprOp {
    PushReg(u16),
    PushImm(i32),
    Binary(BinaryOperator),
}

enum Stmt {
    Assign { reg: u16, ops: Vec<ExprOp> },
    Update { reg: u16, increment: bool },
}

pub(super) struct LoopPlan {
    pub(super) backedge_pc: usize,
    pub(super) exit_pc: usize,
    lhs: ValSrc,
    rhs: ValSrc,
    cmp: LoopCmp,
    stmts: Vec<Stmt>,
    regs: Vec<u16>,
    body_ops: i32,
}

fn exact_i32(value: f64) -> Option<i32> {
    if value.to_bits() == 0x8000_0000_0000_0000 || !value.is_finite() {
        return None;
    }
    let truncated = value as i32;
    if (truncated as f64) == value {
        Some(truncated)
    } else {
        None
    }
}

fn is_supported_bin(op: BinaryOperator) -> bool {
    matches!(
        op,
        BinaryOperator::Add
            | BinaryOperator::Subtract
            | BinaryOperator::Multiply
            | BinaryOperator::BitAnd
            | BinaryOperator::BitOr
            | BinaryOperator::BitXor
            | BinaryOperator::ShiftLeft
            | BinaryOperator::ShiftRight
    )
}

// whether the results an expression holds at once fit the scratch registers
fn fits_scratch(ops: &[ExprOp]) -> bool {
    let mut computed = Vec::new();
    let mut held = 0;
    for op in ops {
        let is_computed = match op {
            ExprOp::PushReg(_) | ExprOp::PushImm(_) => false,
            ExprOp::Binary(_) => {
                let right = computed.pop() == Some(true);
                let left = computed.pop() == Some(true);
                held += usize::from(!left);
                if held > SCRATCH.len() {
                    return false;
                }
                held -= usize::from(right);
                true
            }
        };
        computed.push(is_computed);
    }
    true
}

pub(super) fn match_numeric_for_loop(
    code: &Code,
    head_pc: usize,
    is_target: &[bool],
) -> Option<LoopPlan> {
    if !code.uses_regs || head_pc >= code.ops.len() || !is_target[head_pc] {
        return None;
    }
    // locate the unique single-entry backedge jumping to head_pc with no inner targets
    let (lhs, rhs, cmp, exit_pc, mut pc) = match code.ops[head_pc] {
        Op::JumpIfNotCompareRegs {
            left,
            right,
            op,
            target,
        } => {
            let cmp = LoopCmp::from_bin(op)?;
            (
                ValSrc::Reg(left),
                ValSrc::Reg(right),
                cmp,
                target as usize,
                head_pc + 1,
            )
        }
        Op::GetReg { reg, .. } => {
            if head_pc + 2 >= code.ops.len() {
                return None;
            }
            match (code.ops[head_pc + 1], code.ops[head_pc + 2]) {
                (Op::Number(n), Op::JumpIfNotCompare { op, target })
                    if !is_target[head_pc + 1] && !is_target[head_pc + 2] =>
                {
                    let imm = exact_i32(n)?;
                    let cmp = LoopCmp::from_bin(op)?;
                    (
                        ValSrc::Reg(reg),
                        ValSrc::Imm(imm),
                        cmp,
                        target as usize,
                        head_pc + 3,
                    )
                }
                _ => return None,
            }
        }
        _ => return None,
    };

    if exit_pc <= head_pc || exit_pc > code.ops.len() {
        return None;
    }

    let mut stmts = Vec::new();
    let mut expr = Vec::new();
    let mut regs = Vec::new();
    let mut track_reg = |reg: u16| -> bool {
        if !regs.contains(&reg) {
            if regs.len() >= MAX_LOOP_REGS {
                return false;
            }
            regs.push(reg);
        }
        true
    };
    if let ValSrc::Reg(r) = lhs
        && !track_reg(r)
    {
        return None;
    }
    if let ValSrc::Reg(r) = rhs
        && !track_reg(r)
    {
        return None;
    }

    let mut stack_depth: usize = 0;
    let mut backedge_pc = None;
    while pc < exit_pc && pc < code.ops.len() {
        // reject nested loops or external jumps into the middle of the body
        if is_target[pc] && pc != head_pc {
            return None;
        }
        match code.ops[pc] {
            Op::Nop => {}
            Op::GetReg { reg, .. } => {
                if !track_reg(reg) {
                    return None;
                }
                expr.push(ExprOp::PushReg(reg));
                stack_depth += 1;
            }
            Op::Number(n) => {
                let imm = exact_i32(n)?;
                expr.push(ExprOp::PushImm(imm));
                stack_depth += 1;
            }
            Op::Binary(op) if is_supported_bin(op) && stack_depth >= 2 => {
                expr.push(ExprOp::Binary(op));
                stack_depth -= 1;
            }
            Op::BinaryRegs { left, right, op } if is_supported_bin(op) => {
                if !track_reg(left) || !track_reg(right) {
                    return None;
                }
                expr.push(ExprOp::PushReg(left));
                expr.push(ExprOp::PushReg(right));
                expr.push(ExprOp::Binary(op));
                stack_depth += 1;
            }
            Op::SetRegPop { reg } if stack_depth == 1 => {
                if !track_reg(reg) {
                    return None;
                }
                stmts.push(Stmt::Assign {
                    reg,
                    ops: std::mem::take(&mut expr),
                });
                stack_depth = 0;
            }
            Op::SetReg { reg, .. }
                if stack_depth == 1
                    && pc + 1 < exit_pc
                    && !is_target[pc + 1]
                    && matches!(code.ops[pc + 1], Op::Pop) =>
            {
                if !track_reg(reg) {
                    return None;
                }
                stmts.push(Stmt::Assign {
                    reg,
                    ops: std::mem::take(&mut expr),
                });
                stack_depth = 0;
                pc += 1;
            }
            Op::UpdateRegPop { reg, increment } if stack_depth == 0 => {
                if !track_reg(reg) {
                    return None;
                }
                stmts.push(Stmt::Update { reg, increment });
            }
            Op::UpdateReg { reg, increment, .. }
                if stack_depth == 0
                    && pc + 1 < exit_pc
                    && !is_target[pc + 1]
                    && matches!(code.ops[pc + 1], Op::Pop) =>
            {
                if !track_reg(reg) {
                    return None;
                }
                stmts.push(Stmt::Update { reg, increment });
                pc += 1;
            }
            Op::Jump(target)
                if target as usize == head_pc && stack_depth == 0 && !stmts.is_empty() =>
            {
                if pc + 1 != exit_pc {
                    return None;
                }
                backedge_pc = Some(pc);
                break;
            }
            _ => return None,
        }
        pc += 1;
    }

    let backedge_pc = backedge_pc?;
    // keep rollback trivially atomic: at most one trailing update after assigns
    let mut saw_update = false;
    for stmt in &stmts {
        match stmt {
            Stmt::Update { .. } => {
                if saw_update {
                    return None;
                }
                saw_update = true;
            }
            Stmt::Assign { .. } if saw_update => return None,
            Stmt::Assign { .. } => {}
        }
    }
    if stmts
        .iter()
        .filter(|s| matches!(s, Stmt::Assign { .. }))
        .count()
        > 1
    {
        return None;
    }
    if let [Stmt::Assign { reg, ops }, rest @ ..] = stmts.as_slice()
        && (!fits_scratch(ops)
            || matches!(rest, [Stmt::Update { reg: updated, .. }] if updated == reg))
    {
        return None;
    }
    let body_ops = i32::try_from((backedge_pc + 1).saturating_sub(head_pc).max(1)).ok()?;
    Some(LoopPlan {
        backedge_pc,
        exit_pc,
        lhs,
        rhs,
        cmp,
        stmts,
        regs,
        body_ops,
    })
}

#[derive(Clone, Copy)]
enum EvalVal {
    Gpr(u8),
    Imm(i32),
}

// returns true when the loop's fast path was emitted; caller then binds baseline_head and emits
// the normal fallback sequence for [plan.head_pc..=plan.backedge_pc]
pub(super) fn emit_numeric_for_loop(
    asm: &mut Asm,
    plan: &LoopPlan,
    entry_label: usize,
    baseline_head: usize,
    exit_label: usize,
    epilogue: usize,
) {
    let reg_gpr = |reg: u16| -> u8 {
        let idx = plan
            .regs
            .iter()
            .position(|&r| r == reg)
            .expect("tracked reg");
        LOOP_GPR_POOL[idx]
    };
    let box_all = |asm: &mut Asm| {
        for (idx, &reg) in plan.regs.iter().enumerate() {
            let gpr = LOOP_GPR_POOL[idx];
            let off = reg as i32 * VAL_SIZE;
            asm.cvtsi2sd_r32(XMM0, gpr);
            asm.mov_m8_imm(R_REGS, off, VALUE_TAG_NUMBER);
            asm.movsd_store(R_REGS, off + 8, XMM0);
        }
    };

    let loop_head = asm.label();
    let exit_box = asm.label();
    let deopt_box = asm.label();
    let safepoint_stub = asm.label();

    // entry guard: verify every loop-carried slot holds an exact non-negative-zero i32 number
    asm.bind(entry_label);
    asm.mov_ri64(RDX, 0x8000_0000_0000_0000);
    for (idx, &reg) in plan.regs.iter().enumerate() {
        let gpr = LOOP_GPR_POOL[idx];
        let off = reg as i32 * VAL_SIZE;
        asm.cmp_m8_imm(R_REGS, off, VALUE_TAG_NUMBER);
        asm.jcc(CC_NE, baseline_head);
        asm.mov_r_mem(RAX, R_REGS, off + 8);
        asm.cmp_r_r(RAX, RDX);
        asm.jcc(CC_E, baseline_head);
        asm.movsd_load(XMM0, R_REGS, off + 8);
        asm.cvttsd2si_r32(gpr, XMM0);
        asm.cvtsi2sd_r32(XMM1, gpr);
        asm.ucomisd(XMM0, XMM1);
        asm.jcc(CC_P, baseline_head);
        asm.jcc(CC_NE, baseline_head);
    }

    asm.mov_r_mem(R9, R_CTX, OFF_CTX_STEPS);
    asm.mov_r_mem(R10, R_CTX, OFF_CTX_SAFEPOINT);

    // align the hot loop header to 16 bytes for clean uOp cache fetch
    asm.align16();
    asm.bind(loop_head);

    // loop exit test
    match (plan.lhs, plan.rhs) {
        (ValSrc::Reg(l), ValSrc::Reg(r)) => {
            asm.cmp_r32_r32(reg_gpr(l), reg_gpr(r));
        }
        (ValSrc::Reg(l), ValSrc::Imm(imm)) => {
            asm.cmp_r32_imm(reg_gpr(l), imm);
        }
        _ => unreachable!(),
    }
    asm.jcc(plan.cmp.invert_exit_cc(), exit_box);

    // an update that would overflow leaves before anything else in the iteration is written
    for stmt in &plan.stmts {
        if let Stmt::Update { reg, increment } = stmt {
            let gpr = reg_gpr(*reg);
            let proven_safe = match (plan.cmp, plan.lhs, plan.rhs) {
                (LoopCmp::Less, ValSrc::Reg(l), ValSrc::Imm(_)) => *increment && l == *reg,
                (LoopCmp::Greater, ValSrc::Reg(l), ValSrc::Imm(_)) => !*increment && l == *reg,
                _ => false,
            };
            if !proven_safe {
                asm.cmp_r32_imm(gpr, if *increment { i32::MAX } else { i32::MIN });
                asm.jcc(CC_E, deopt_box);
            }
        }
    }

    // evaluate each statement atomically: deopt_box sees exact pre-iteration loop registers
    for stmt in &plan.stmts {
        match stmt {
            Stmt::Update { reg, increment } => {
                let gpr = reg_gpr(*reg);
                if *increment {
                    asm.add_r32_imm(gpr, 1);
                } else {
                    asm.sub_r32_imm(gpr, 1);
                }
            }
            Stmt::Assign { reg, ops } => {
                let dst = reg_gpr(*reg);
                let mut stack: Vec<EvalVal> = Vec::new();
                let mut free = SCRATCH.to_vec();
                for op in ops {
                    match *op {
                        ExprOp::PushReg(r) => stack.push(EvalVal::Gpr(reg_gpr(r))),
                        ExprOp::PushImm(imm) => stack.push(EvalVal::Imm(imm)),
                        ExprOp::Binary(bin) => {
                            let right = stack.pop().expect("rhs");
                            let left = stack.pop().expect("lhs");
                            let target = match left {
                                EvalVal::Gpr(g) if SCRATCH.contains(&g) => g,
                                _ => {
                                    let t = free.pop().expect("checked by fits_scratch");
                                    match left {
                                        EvalVal::Gpr(g) => asm.mov_r32_r32(t, g),
                                        EvalVal::Imm(i) => asm.mov_ri32(t, i as u32),
                                    }
                                    t
                                }
                            };
                            match (bin, right) {
                                (BinaryOperator::Add, EvalVal::Gpr(g)) => {
                                    asm.add_r32_rr(target, g);
                                    asm.jcc(CC_O, deopt_box);
                                }
                                (BinaryOperator::Add, EvalVal::Imm(i)) => {
                                    asm.add_r32_imm(target, i);
                                    asm.jcc(CC_O, deopt_box);
                                }
                                (BinaryOperator::Subtract, EvalVal::Gpr(g)) => {
                                    asm.sub_r32_rr(target, g);
                                    asm.jcc(CC_O, deopt_box);
                                }
                                (BinaryOperator::Subtract, EvalVal::Imm(i)) => {
                                    asm.sub_r32_imm(target, i);
                                    asm.jcc(CC_O, deopt_box);
                                }
                                (BinaryOperator::Multiply, EvalVal::Imm(i)) => {
                                    asm.imul_r32_rri(target, target, i);
                                    asm.jcc(CC_O, deopt_box);
                                    if i <= 0 {
                                        asm.test_r32(target, target);
                                        asm.jcc(CC_E, deopt_box);
                                    }
                                }
                                (BinaryOperator::Multiply, EvalVal::Gpr(g)) => {
                                    asm.imul_r32_rr(target, g);
                                    asm.jcc(CC_O, deopt_box);
                                    asm.test_r32(target, target);
                                    asm.jcc(CC_E, deopt_box);
                                }
                                (BinaryOperator::BitAnd, EvalVal::Imm(i)) => {
                                    asm.and_r32_imm(target, i);
                                }
                                (BinaryOperator::BitAnd, EvalVal::Gpr(g)) => {
                                    asm.and_r32_rr(target, g);
                                }
                                (BinaryOperator::BitOr, EvalVal::Imm(i)) => {
                                    asm.or_r32_imm(target, i);
                                }
                                (BinaryOperator::BitOr, EvalVal::Gpr(g)) => {
                                    asm.or_r32_rr(target, g);
                                }
                                (BinaryOperator::BitXor, EvalVal::Imm(i)) => {
                                    asm.xor_r32_imm(target, i);
                                }
                                (BinaryOperator::BitXor, EvalVal::Gpr(g)) => {
                                    asm.xor_r32_rr(target, g);
                                }
                                (BinaryOperator::ShiftLeft, EvalVal::Imm(i)) => {
                                    asm.shl_r32_ri(target, (i as u8) & 31);
                                }
                                (BinaryOperator::ShiftRight, EvalVal::Imm(i)) => {
                                    asm.sar_r32_ri(target, (i as u8) & 31);
                                }
                                (BinaryOperator::ShiftLeft, EvalVal::Gpr(g)) => {
                                    asm.mov_r32_r32(RCX, g);
                                    asm.shl_r32_cl(target);
                                }
                                (BinaryOperator::ShiftRight, EvalVal::Gpr(g)) => {
                                    asm.mov_r32_r32(RCX, g);
                                    asm.sar_r32_cl(target);
                                }
                                _ => unreachable!(),
                            }
                            if let EvalVal::Gpr(g) = right
                                && SCRATCH.contains(&g)
                            {
                                free.push(g);
                            }
                            stack.push(EvalVal::Gpr(target));
                        }
                    }
                }
                match stack.pop().expect("assign result") {
                    EvalVal::Gpr(g) if g != dst => asm.mov_r32_r32(dst, g),
                    EvalVal::Imm(i) => asm.mov_ri32(dst, i as u32),
                    EvalVal::Gpr(_) => {}
                }
            }
        }
    }

    // match baseline steps counting: add body_ops only on taken backedge
    asm.add_ri(R9, plan.body_ops);
    asm.cmp_r_r(R9, R10);
    asm.jcc(CC_AE, safepoint_stub);
    asm.jmp(loop_head);

    // cold normal exit: re-box live GPRs and update ctx.steps
    asm.bind(exit_box);
    box_all(asm);
    asm.mov_mem_r(R_CTX, OFF_CTX_STEPS, R9);
    asm.jmp(exit_label);

    // cold deopt stub: commit current GPRs and fall through to baseline head
    asm.bind(deopt_box);
    box_all(asm);
    asm.mov_mem_r(R_CTX, OFF_CTX_STEPS, R9);
    asm.jmp(baseline_head);

    // cold safepoint stub: invoke helper_safepoint and re-enter entry_guard on success
    asm.bind(safepoint_stub);
    box_all(asm);
    asm.mov_mem_r(R_CTX, OFF_CTX_STEPS, R9);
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
    fn numeric_for_loop_matches_spec_and_deopts_on_overflow() {
        let out = run_js(
            r#"
            function hot() {
                var sum = 0;
                for (var i = 0; i < 200000; i++) {
                    sum += (i * 3 + 7) & 0x3ff;
                }
                return sum;
            }
            function overflow() {
                var sum = 2147483000;
                for (var i = 0; i < 100; i++) {
                    sum += 100;
                }
                return sum;
            }
            function negZero(s) {
                for (var i = 0; i < 10; i++) {
                    s += i;
                }
                return s;
            }
            function namedExpr(n) {
                const fact = function f(k) { return k <= 1 ? 1 : k * f(k - 1); };
                let total = 0;
                for (let i = 0; i < 40; i++) total += fact(n);
                return total;
            }
            document.getElementById("out").textContent = [
                hot(),
                overflow(),
                negZero(-0),
                namedExpr(6),
            ].join("|");
            "#,
        )
        .unwrap();
        assert_eq!(out, "102291680|2147493000|45|28800");
    }

    #[test]
    fn nested_expressions_and_limits_match_the_interpreter() {
        let out = run_js(
            r#"
            const loops = [
                (k) => { let s = 0; for (let i = 0; i < 50; i++) { s = (i * 3) + (i << k) } return s },
                () => { let s = 0; for (let i = 0; i < 50; i++) { s = (i * 2) + ((i * 3) + ((i * 5) + (i * 7))) } return s },
                () => { let s = 0; for (let i = 0; i < 50; i++) { s = (i * 2) - ((i * 3) - ((i * 5) - (i * 7))) } return s },
                () => { let s = 0, i = -2147483640; for (; i >= -2147483648; i--) { s += 1 } return s + ":" + i },
                () => { let s = 0, n = 2147483647, i = 2147483640; for (; i <= n; i++) { s += 1 } return s + ":" + i },
                () => { let s = 5; for (let i = -3; i < 0; i++) { s = i * 0 } return 1 / s },
            ];
            const run = (loop) => { let last; for (let i = 0; i < 30; i++) last = loop(2); return last };
            document.getElementById("out").textContent = loops.map(run).join("|");
            "#,
        )
        .unwrap();
        assert_eq!(out, "343|833|-147|9:-2147483649|8:2147483648|-Infinity");
    }
}
