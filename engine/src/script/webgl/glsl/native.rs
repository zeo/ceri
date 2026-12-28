// machine code for x86-64: each run of steps between labels keeps the slots it works on in
// vector registers, writes back only those read later, and leaves the rest of the work, such as
// texture lookups, to calls

use super::code::{Function, Host, Program, Slots, Step, Word};
use super::exec::{Lanes, Machine};
use crate::script::jit::{
    Asm, CC_E, ExecSlab, R12, R13, R14, R15, RAX, RBP, RBX, RCX, RDI, RDX, RSI, RSP, SLAB_HEADER,
};
use std::mem::offset_of;
use std::sync::Arc;

pub(crate) struct Native {
    entry: *const u8,
    _slab: ExecSlab,
}

// safety: the code is never written after it is made, and all it touches is the machine it is
// given and work that may run on any thread
unsafe impl Send for Native {}
unsafe impl Sync for Native {}

type Entry = extern "sysv64-unwind" fn(*mut Lanes, *mut Machine);

const MOST_SLOTS: usize = i32::MAX as usize / size_of::<Lanes>();
const NO_MASK: usize = usize::MAX;
const MEMORY: u8 = RBX;
const MACHINE: u8 = R12;
// xmm0 and xmm1 are for one step's own use, the rest hold slots
const FIRST: usize = 2;
const REGISTERS: usize = 16;

extern "sysv64-unwind" fn call_host(machine: *mut Machine, host: *const Host, mask: usize) {
    // safety: compiled code passes the machine it was entered with and work its program keeps
    let (machine, host) = unsafe { (&mut *machine, &*host) };
    host.call(machine, (mask != NO_MASK).then_some(mask));
}

extern "sysv64-unwind" fn call_function(
    out: *mut Lanes,
    a: *const Lanes,
    b: *const Lanes,
    function: *const Function,
) {
    // safety: the pointers are to slots of the machine's memory and to a step of its program
    unsafe { *out = (*function).apply(&*a, &*b) };
}

impl Native {
    // none where the processor lacks an instruction it needs or gives no memory for code, or
    // where a slot is further into memory than an instruction can name
    pub(crate) fn new(program: &Program, outputs: &Slots) -> Option<Native> {
        if program.slots > MOST_SLOTS || !std::is_x86_feature_detected!("sse4.1") {
            return None;
        }
        let mut emitter = Emitter::new(program.labels);
        emitter.enter();
        let live = program.liveness(outputs);
        for block in program.blocks() {
            let mut after = live[block.start].clone();
            let mut again = std::collections::HashSet::new();
            // for each step, which of its operands and its result are wanted after it, and
            // which operands are read again in this block
            let uses: Vec<Uses> = program.steps[block.clone()]
                .iter()
                .rev()
                .map(|step| {
                    let mut uses = Uses::default();
                    let mut written = [usize::MAX; 1];
                    if let Step::Word(_, to, _) | Step::Call(_, to, _) = step {
                        uses.result = after.has(*to);
                        written[0] = *to;
                    }
                    let operands: &[usize] = match step {
                        Step::Word(word, _, from) => &from[..word.operands()],
                        Step::Unless(mask, _) => std::slice::from_ref(mask),
                        _ => &[],
                    };
                    for (index, slot) in operands.iter().enumerate() {
                        uses.live[index] = after.has(*slot) && !written.contains(slot);
                        uses.again[index] = again.contains(slot) && !written.contains(slot);
                    }
                    step.writes(|slot| {
                        after.remove(slot);
                        again.remove(&slot);
                    });
                    step.reads(|slot| after.insert(slot));
                    for slot in operands {
                        again.insert(*slot);
                    }
                    uses
                })
                .collect();
            for (step, uses) in program.steps[block].iter().zip(uses.iter().rev()) {
                emitter.step(step, uses);
            }
        }
        emitter.write_back();
        emitter.leave();
        emitter.asm.patch_labels();
        let slab =
            ExecSlab::new((SLAB_HEADER + emitter.asm.code.len() + 16).next_multiple_of(4096))?;
        let entry = slab.alloc_slice(&emitter.asm.code)?;
        Some(Native { entry, _slab: slab })
    }

    pub(crate) fn run(&self, machine: &mut Machine) {
        // safety: the entry starts a function of this type, in memory that lives as long as self
        let entry: Entry = unsafe { std::mem::transmute(self.entry) };
        let machine: *mut Machine = machine;
        // safety: the machine is borrowed for the whole call, and nothing resizes its memory
        entry(unsafe { (*machine).memory.as_mut_ptr() }, machine);
    }
}

#[derive(Default)]
struct Uses {
    live: [bool; 3],
    again: [bool; 3],
    result: bool,
}

#[derive(Clone, Copy)]
enum Place {
    Register(u8),
    Slot(usize),
}

#[derive(Clone, Default)]
struct Held {
    // the slots whose value the register has, with whether memory is behind
    slots: Vec<(usize, bool)>,
    used: u64,
}

struct Emitter {
    asm: Asm,
    held: [Held; REGISTERS],
    // the registers the step being written needs to keep
    pinned: u16,
    clock: u64,
}

// where a slot is from the start of memory. instructions take this as a signed word, so one
// too far would name memory before the machine's
fn at(slot: usize) -> i32 {
    assert!(slot < MOST_SLOTS, "a program's slots are within reach");
    (slot * size_of::<Lanes>()) as i32
}

impl Emitter {
    fn new(labels: usize) -> Emitter {
        let mut asm = Asm::new(4096);
        (0..labels).for_each(|_| {
            asm.label();
        });
        Emitter {
            asm,
            held: Default::default(),
            pinned: 0,
            clock: 0,
        }
    }

    // the frame every compiled function has, which the slab tells the unwinder about
    fn enter(&mut self) {
        self.asm.push(RBP);
        self.asm.mov_rr(RBP, RSP);
        for register in [RBX, R12, R13, R14, R15] {
            self.asm.push(register);
        }
        self.asm.sub_ri(RSP, 56);
        self.asm.mov_rr(MEMORY, RDI);
        self.asm.mov_rr(MACHINE, RSI);
    }

    fn leave(&mut self) {
        self.asm.add_ri(RSP, 56);
        for register in [R15, R14, R13, R12, RBX, RBP] {
            self.asm.pop(register);
        }
        self.asm.ret();
    }

    fn vector(&mut self, prefix: Option<u8>, opcode: &[u8], register: u8, place: Place) {
        if let Some(prefix) = prefix {
            self.asm.emit(prefix);
        }
        let base = match place {
            Place::Register(other) => other,
            Place::Slot(_) => MEMORY,
        };
        self.asm.rex_if(0, register, 0, base);
        self.asm.emit(0x0F);
        opcode.iter().for_each(|&byte| self.asm.emit(byte));
        match place {
            Place::Register(other) => self.asm.modrm(3, register, other),
            Place::Slot(slot) => self.asm.emit_mem(register, MEMORY, at(slot)),
        }
    }

    fn load(&mut self, register: u8, place: Place) {
        if !matches!(place, Place::Register(from) if from == register) {
            self.vector(None, &[0x28], register, place);
        }
    }

    fn store(&mut self, slot: usize, register: u8) {
        self.vector(None, &[0x29], register, Place::Slot(slot));
    }

    fn find(&self, slot: usize) -> Option<u8> {
        self.held
            .iter()
            .position(|held| held.slots.iter().any(|(found, _)| *found == slot))
            .map(|register| register as u8)
    }

    fn touch(&mut self, register: u8) {
        self.clock += 1;
        self.held[usize::from(register)].used = self.clock;
        self.pinned |= 1 << register;
    }

    // an empty register, taken from the slots used longest ago when all are full
    fn take(&mut self) -> u8 {
        let register = (FIRST..REGISTERS)
            .filter(|register| self.pinned >> register & 1 == 0)
            .min_by_key(|&register| {
                let held = &self.held[register];
                (!held.slots.is_empty(), held.used)
            })
            .expect("a step pins fewer registers than there are");
        for (slot, behind) in std::mem::take(&mut self.held[register].slots) {
            if behind {
                self.store(slot, register as u8);
            }
        }
        self.touch(register as u8);
        register as u8
    }

    // where a step can read a slot: in a register when it is there or is read again soon
    fn operand(&mut self, slot: usize, again: bool) -> Place {
        if let Some(register) = self.find(slot) {
            self.touch(register);
            return Place::Register(register);
        }
        if !again {
            return Place::Slot(slot);
        }
        Place::Register(self.register(slot))
    }

    fn register(&mut self, slot: usize) -> u8 {
        if let Some(register) = self.find(slot) {
            self.touch(register);
            return register;
        }
        let register = self.take();
        self.load(register, Place::Slot(slot));
        self.held[usize::from(register)].slots.push((slot, false));
        register
    }

    fn forget(&mut self, slot: usize) {
        for held in &mut self.held {
            held.slots.retain(|(found, _)| *found != slot);
        }
    }

    // a register holding an operand's value that the step may write over
    fn over(&mut self, slot: usize, place: Place, live: bool) -> u8 {
        if let Place::Register(register) = place
            && !live
            && self.held[usize::from(register)]
                .slots
                .iter()
                .all(|(found, _)| *found == slot)
        {
            return register;
        }
        let register = self.take();
        self.load(register, place);
        register
    }

    // memory catches up with the registers, which keep their values
    fn write_back(&mut self) {
        for register in FIRST..REGISTERS {
            let mut slots = std::mem::take(&mut self.held[register].slots);
            for (slot, behind) in &mut slots {
                if std::mem::take(behind) {
                    self.store(*slot, register as u8);
                }
            }
            self.held[register].slots = slots;
        }
    }

    fn clear(&mut self) {
        self.held = Default::default();
    }

    fn step(&mut self, step: &Step, uses: &Uses) {
        self.pinned = 0;
        match step {
            Step::Word(word, to, from) => self.word(*word, *to, *from, uses),
            Step::Call(function, to, from) => {
                self.write_back();
                self.asm.lea_mem(RDI, MEMORY, at(*to));
                self.asm.lea_mem(RSI, MEMORY, at(from[0]));
                self.asm.lea_mem(RDX, MEMORY, at(from[1]));
                self.asm.mov_ri64(RCX, std::ptr::from_ref(function) as u64);
                self.asm.call_abs(call_function as *const () as usize);
                self.clear();
            }
            Step::Host(host, mask) => {
                self.write_back();
                self.asm.mov_rr(RDI, MACHINE);
                self.asm.mov_ri64(RSI, Arc::as_ptr(host) as u64);
                self.asm.mov_ri64(RDX, mask.unwrap_or(NO_MASK) as u64);
                self.asm.call_abs(call_host as *const () as usize);
                self.clear();
            }
            Step::Label(label) => {
                self.write_back();
                self.clear();
                self.asm.bind(*label);
            }
            Step::Jump(label) => {
                self.write_back();
                self.asm.jmp(*label);
            }
            Step::Unless(mask, label) => {
                let register = self.register(*mask);
                self.vector(None, &[0x50], RAX, Place::Register(register));
                if !uses.live[0] {
                    self.forget(*mask);
                }
                self.write_back();
                self.asm.test_r32(RAX, RAX);
                self.asm.jcc(CC_E, *label);
            }
            Step::Turn(label) => {
                self.write_back();
                let budget = offset_of!(Machine, budget) as i32;
                self.asm.cmp_m64_imm(MACHINE, budget, 0);
                self.asm.jcc(CC_E, *label);
                self.asm.add_m64_imm(MACHINE, budget, -1);
            }
        }
    }

    fn word(&mut self, word: Word, to: usize, from: [usize; 3], uses: &Uses) {
        let register = match word {
            Word::Copy => self.register(from[0]),
            Word::Sqrt
            | Word::Floor
            | Word::Ceil
            | Word::Trunc
            | Word::FromInt
            | Word::Spread(_) => {
                let source = self.operand(from[0], uses.again[0]);
                let register = match source {
                    Place::Register(_) => self.over_unloaded(from[0], source, uses.live[0]),
                    Place::Slot(_) => self.take(),
                };
                let (prefix, opcode, last): (_, &[u8], _) = match word {
                    Word::Sqrt => (None, &[0x51], None),
                    Word::Floor => (Some(0x66), &[0x3A, 0x08], Some(9)),
                    Word::Ceil => (Some(0x66), &[0x3A, 0x08], Some(10)),
                    Word::Trunc => (Some(0x66), &[0x3A, 0x08], Some(11)),
                    Word::Spread(lane) => (Some(0x66), &[0x70], Some(lane * 0b0101_0101)),
                    _ => (None, &[0x5B], None),
                };
                self.vector(prefix, opcode, register, source);
                last.into_iter().for_each(|byte| self.asm.emit(byte));
                register
            }
            Word::ToInt => {
                let source = Place::Register(self.register(from[0]));
                let register = self.take();
                self.vector(Some(0xF3), &[0x5B], register, source);
                // past the largest int all bits flip, from the smallest to the largest
                self.load(0, Place::Slot(from[1]));
                self.vector(None, &[0xC2], 0, source);
                self.asm.emit(2);
                self.vector(None, &[0x57], register, Place::Register(0));
                // and what is not a number is zero
                self.load(0, source);
                self.vector(None, &[0xC2], 0, Place::Register(0));
                self.asm.emit(7);
                self.vector(None, &[0x54], register, Place::Register(0));
                register
            }
            Word::Choose => {
                let mask = self.operand(from[0], uses.again[0]);
                self.load(0, mask);
                let chosen = self.operand(from[1], uses.again[1]);
                let other = self.operand(from[2], uses.again[2]);
                let shared = from[2] == from[1] || from[2] == from[0] && uses.live[0];
                let register = self.over(from[2], other, uses.live[2] || shared);
                self.vector(Some(0x66), &[0x38, 0x14], register, chosen);
                register
            }
            _ => self.binary(word, from, uses),
        };
        for (index, slot) in from[..word.operands()].iter().enumerate() {
            if !uses.live[index] {
                self.forget(*slot);
            }
        }
        self.forget(to);
        if uses.result {
            self.held[usize::from(register)].slots.push((to, true));
        }
    }

    // like `over`, for a step that writes its whole result without reading the register first
    fn over_unloaded(&mut self, slot: usize, place: Place, live: bool) -> u8 {
        match place {
            Place::Register(register)
                if !live
                    && self.held[usize::from(register)]
                        .slots
                        .iter()
                        .all(|(found, _)| *found == slot) =>
            {
                register
            }
            _ => self.take(),
        }
    }

    fn binary(&mut self, word: Word, from: [usize; 3], uses: &Uses) -> u8 {
        let either = matches!(
            word,
            Word::Add
                | Word::Mul
                | Word::Equal
                | Word::IntAdd
                | Word::IntMul
                | Word::IntEqual
                | Word::And
                | Word::Or
                | Word::Xor
        );
        // the instruction for less compares the other way around
        let swap = word == Word::IntLess
            || either && self.find(from[0]).is_none_or(|_| uses.live[0]) && {
                self.find(from[1]).is_some() && !uses.live[1]
            };
        let (first, second) = if swap { (1, 0) } else { (0, 1) };
        let left = self.operand(from[first], uses.again[first]);
        let right = self.operand(from[second], uses.again[second]);
        let register = self.over(from[first], left, uses.live[first]);
        // both operands may be the one value the register has
        let (prefix, opcode, last): (_, &[u8], _) = match word {
            Word::Add => (None, &[0x58], None),
            Word::Mul => (None, &[0x59], None),
            Word::Sub => (None, &[0x5C], None),
            Word::Min => (None, &[0x5D], None),
            Word::Div => (None, &[0x5E], None),
            Word::Max => (None, &[0x5F], None),
            Word::Equal => (None, &[0xC2], Some(0)),
            Word::Less => (None, &[0xC2], Some(1)),
            Word::LessEqual => (None, &[0xC2], Some(2)),
            Word::And => (None, &[0x54], None),
            Word::Without => (None, &[0x55], None),
            Word::Or => (None, &[0x56], None),
            Word::Xor => (None, &[0x57], None),
            Word::IntAdd => (Some(0x66), &[0xFE], None),
            Word::IntSub => (Some(0x66), &[0xFA], None),
            Word::IntMul => (Some(0x66), &[0x38, 0x40], None),
            Word::IntLess => (Some(0x66), &[0x66], None),
            Word::IntEqual => (Some(0x66), &[0x76], None),
            _ => unreachable!("not a step of two operands"),
        };
        self.vector(prefix, opcode, register, right);
        last.into_iter().for_each(|byte| self.asm.emit(byte));
        register
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slots_an_instruction_cannot_name_are_left_to_the_interpreter() {
        assert_eq!(at(MOST_SLOTS - 1), i32::MAX - 31);
        // twice as far as a signed word reaches, where the offset would wrap to zero
        let far = 1 << 28;
        let program = Program {
            once: Vec::new(),
            steps: vec![Step::Word(Word::Copy, far, [0, 0, 0])],
            labels: 0,
            slots: far + 1,
            discarded: None,
        };
        assert!(Native::new(&program, &Slots::new(far + 1)).is_none());
    }
}
