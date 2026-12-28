// what a shader compiles to: a tree of operations on slots, laid out flat with the lane masks
// of its control flow as slots of their own, so that one list of simple steps can run in the
// interpreter here or be turned into machine code

use super::exec::{ALL, LANES, Lanes, Machine};
use std::sync::Arc;

// one operation on all four lanes of a slot; comparisons give a mask of whole words
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Word {
    Copy,
    Add,
    Sub,
    Mul,
    Div,
    // the second operand where the first is not a number
    Min,
    Max,
    Sqrt,
    Floor,
    Ceil,
    Trunc,
    Less,
    LessEqual,
    Equal,
    IntAdd,
    IntSub,
    IntMul,
    IntLess,
    IntEqual,
    And,
    Or,
    Xor,
    // the second operand without the bits of the first
    Without,
    // the second operand where the first, a mask, is set, else the third
    Choose,
    FromInt,
    // toward zero and held to the range of an int; the second operand is 2^31
    ToInt,
    // one lane spread over all four
    Spread(u8),
}

impl Word {
    pub(crate) fn operands(self) -> usize {
        match self {
            Word::Copy
            | Word::Sqrt
            | Word::Floor
            | Word::Ceil
            | Word::Trunc
            | Word::FromInt
            | Word::Spread(_) => 1,
            Word::Choose => 3,
            _ => 2,
        }
    }

    fn apply(self, [a, b, c]: [Lanes; 3]) -> Lanes {
        let floats = |f: fn(f32, f32) -> f32| {
            Lanes(std::array::from_fn(|lane| {
                f(f32::from_bits(a.0[lane]), f32::from_bits(b.0[lane])).to_bits()
            }))
        };
        let tests = |f: fn(f32, f32) -> bool| {
            Lanes(std::array::from_fn(|lane| {
                mask_word(f(f32::from_bits(a.0[lane]), f32::from_bits(b.0[lane])))
            }))
        };
        let words =
            |f: fn(u32, u32) -> u32| Lanes(std::array::from_fn(|lane| f(a.0[lane], b.0[lane])));
        match self {
            Word::Copy => a,
            Word::Add => floats(|x, y| x + y),
            Word::Sub => floats(|x, y| x - y),
            Word::Mul => floats(|x, y| x * y),
            Word::Div => floats(|x, y| x / y),
            Word::Min => floats(|x, y| if x < y { x } else { y }),
            Word::Max => floats(|x, y| if x > y { x } else { y }),
            Word::Sqrt => floats(|x, _| x.sqrt()),
            Word::Floor => floats(|x, _| x.floor()),
            Word::Ceil => floats(|x, _| x.ceil()),
            Word::Trunc => floats(|x, _| x.trunc()),
            Word::Less => tests(|x, y| x < y),
            Word::LessEqual => tests(|x, y| x <= y),
            Word::Equal => tests(|x, y| x == y),
            Word::IntAdd => words(u32::wrapping_add),
            Word::IntSub => words(u32::wrapping_sub),
            Word::IntMul => words(u32::wrapping_mul),
            Word::IntLess => words(|x, y| mask_word((x as i32) < y as i32)),
            Word::IntEqual => words(|x, y| mask_word(x == y)),
            Word::And => words(|x, y| x & y),
            Word::Or => words(|x, y| x | y),
            Word::Xor => words(|x, y| x ^ y),
            Word::Without => words(|x, y| !x & y),
            Word::Choose => Lanes(std::array::from_fn(|lane| {
                if a.0[lane] != 0 { b.0[lane] } else { c.0[lane] }
            })),
            Word::FromInt => words(|x, _| (x as i32 as f32).to_bits()),
            Word::ToInt => words(|x, _| f32::from_bits(x) as i32 as u32),
            Word::Spread(lane) => Lanes([a.0[usize::from(lane)]; LANES]),
        }
    }
}

fn mask_word(set: bool) -> u32 {
    if set { u32::MAX } else { 0 }
}

// a function of floats the processor has no instruction for, called for each lane
#[derive(Clone, Copy, Debug)]
pub(crate) enum Function {
    One(fn(f32) -> f32),
    Two(fn(f32, f32) -> f32),
}

impl Function {
    pub(crate) fn apply(self, a: &Lanes, b: &Lanes) -> Lanes {
        Lanes(std::array::from_fn(|lane| {
            let (a, b) = (f32::from_bits(a.0[lane]), f32::from_bits(b.0[lane]));
            match self {
                Function::One(f) => f(a),
                Function::Two(f) => f(a, b),
            }
            .to_bits()
        }))
    }
}

type Body = dyn Fn(&mut Machine, u8) + Send + Sync;

// work done by the engine itself, such as a texture lookup, given the lanes that are live;
// it names the slots it reads and those it always writes, as starts and lengths
pub(crate) struct Host {
    pub(crate) run: Box<Body>,
    pub(crate) reads: Vec<(usize, usize)>,
    pub(crate) writes: Vec<(usize, usize)>,
}

pub(crate) enum Op {
    Word(Word, usize, [usize; 3]),
    Call(Function, usize, [usize; 2]),
    Host(Arc<Host>),
    // every one in turn, as the parts of an expression run
    All(Vec<Op>),
    // the statements of a block, until no lane is left
    Steps(Vec<Op>),
    // slots copied for the live lanes only
    Store {
        from: usize,
        to: usize,
        count: usize,
    },
    // the test's slot holds a bool
    If {
        test: usize,
        then: Option<Box<Op>>,
        otherwise: Option<Box<Op>>,
    },
    Loop {
        test: Option<(usize, Option<Box<Op>>)>,
        step: Option<Box<Op>>,
        body: Option<Box<Op>>,
        test_after: bool,
    },
    Switch {
        selector: usize,
        // the slot of each case's value, none for the default, and the first body it runs
        labels: Vec<(Option<usize>, usize)>,
        bodies: Vec<Option<Op>>,
    },
    // a call of one of the shader's functions, by its place among them
    User(usize),
    Break,
    Continue,
    Discard,
    // the value's slots, where the function keeps its result, and how many there are
    Return {
        from: usize,
        to: usize,
        count: usize,
    },
}

// operations one after another, none when there are none
pub(crate) fn all(ops: impl IntoIterator<Item = Option<Op>>) -> Option<Op> {
    let mut ops: Vec<Op> = ops.into_iter().flatten().collect();
    match ops.len() {
        0 | 1 => ops.pop(),
        _ => Some(Op::All(ops)),
    }
}

// the ways control leaves a piece of code other than by running to its end
#[derive(Clone, Copy, Default)]
struct Leaves {
    breaks: bool,
    continues: bool,
    returns: bool,
    discards: bool,
}

impl Leaves {
    fn any(self) -> bool {
        self.breaks || self.continues || self.returns || self.discards
    }

    fn with(self, other: Leaves) -> Leaves {
        Leaves {
            breaks: self.breaks || other.breaks,
            continues: self.continues || other.continues,
            returns: self.returns || other.returns,
            discards: self.discards || other.discards,
        }
    }
}

// the bodies of a shader's functions and whether calling each may discard
#[derive(Default)]
pub(crate) struct Functions {
    bodies: Vec<Option<Op>>,
    discards: Vec<bool>,
}

impl Functions {
    // `order` names every function after those it calls
    pub(crate) fn new(bodies: Vec<Option<Op>>, order: &[usize]) -> Functions {
        let mut functions = Functions {
            discards: vec![false; bodies.len()],
            bodies,
        };
        for &index in order {
            functions.discards[index] = functions.leaves(&functions.bodies[index]).discards;
        }
        functions
    }

    fn leaves<'a>(&self, ops: impl IntoIterator<Item = &'a Op>) -> Leaves {
        ops.into_iter()
            .fold(Leaves::default(), |found, op| found.with(op.leaves(self)))
    }
}

impl Op {
    fn leaves(&self, functions: &Functions) -> Leaves {
        match self {
            Op::Word(..) | Op::Call(..) | Op::Host(_) | Op::Store { .. } => Leaves::default(),
            Op::All(ops) | Op::Steps(ops) => functions.leaves(ops),
            Op::If {
                then, otherwise, ..
            } => functions.leaves(then.as_deref().into_iter().chain(otherwise.as_deref())),
            Op::Loop {
                test, step, body, ..
            } => {
                let test = test.as_ref().and_then(|(_, code)| code.as_deref());
                Leaves {
                    breaks: false,
                    continues: false,
                    ..functions.leaves(
                        test.into_iter()
                            .chain(step.as_deref())
                            .chain(body.as_deref()),
                    )
                }
            }
            Op::Switch { bodies, .. } => Leaves {
                breaks: false,
                ..functions.leaves(bodies.iter().flatten())
            },
            Op::User(function) => Leaves {
                discards: functions.discards[*function],
                ..Leaves::default()
            },
            Op::Break => Leaves {
                breaks: true,
                ..Leaves::default()
            },
            Op::Continue => Leaves {
                continues: true,
                ..Leaves::default()
            },
            Op::Discard => Leaves {
                discards: true,
                ..Leaves::default()
            },
            Op::Return { .. } => Leaves {
                returns: true,
                ..Leaves::default()
            },
        }
    }

    // whether lanes that did not ask for this could run it unseen, for less than a branch costs
    fn is_light(&self, budget: &mut usize) -> bool {
        match self {
            Op::Word(..) => {
                *budget = budget.saturating_sub(1);
                *budget > 0
            }
            Op::All(ops) => ops.iter().all(|op| op.is_light(budget)),
            _ => false,
        }
    }
}

const LIGHT: usize = 24;

pub(crate) enum Step {
    Word(Word, usize, [usize; 3]),
    Call(Function, usize, [usize; 2]),
    // with the slot of the live lanes' mask, or none when all are
    Host(Arc<Host>, Option<usize>),
    Label(usize),
    Jump(usize),
    // jumps when no lane of a mask is set
    Unless(usize, usize),
    // counts a turn of a loop, and jumps when a runaway shader has had enough of them
    Turn(usize),
}

impl Step {
    pub(crate) fn reads(&self, mut each: impl FnMut(usize)) {
        match self {
            Step::Word(word, _, from) => from[..word.operands()].iter().for_each(|&at| each(at)),
            Step::Call(function, _, from) => {
                each(from[0]);
                if matches!(function, Function::Two(_)) {
                    each(from[1]);
                }
            }
            Step::Host(host, mask) => {
                mask.iter().for_each(|&at| each(at));
                for &(start, count) in &host.reads {
                    (start..start + count).for_each(&mut each);
                }
            }
            Step::Unless(mask, _) => each(*mask),
            Step::Label(_) | Step::Jump(_) | Step::Turn(_) => {}
        }
    }

    pub(crate) fn writes(&self, mut each: impl FnMut(usize)) {
        match self {
            Step::Word(_, to, _) | Step::Call(_, to, _) => each(*to),
            Step::Host(host, _) => {
                for &(start, count) in &host.writes {
                    (start..start + count).for_each(&mut each);
                }
            }
            _ => {}
        }
    }

    pub(crate) fn is_pure(&self) -> bool {
        matches!(self, Step::Word(..) | Step::Call(..))
    }
}

pub(crate) struct Program {
    // steps that come out the same for every run while the uniforms stand, run once before
    pub(crate) once: Vec<Step>,
    pub(crate) steps: Vec<Step>,
    pub(crate) labels: usize,
    // the slots in all, with those the program adds to the shader's own
    pub(crate) slots: usize,
    // where the mask of the discarded lanes ends up, for a shader that discards
    pub(crate) discarded: Option<usize>,
}

struct Lowering<'a> {
    functions: &'a Functions,
    // how many operations the one being laid out is inside
    depth: usize,
    too_deep: bool,
    steps: Vec<Step>,
    slots: usize,
    labels: usize,
    ones: usize,
    zero: usize,
    discarded: Option<usize>,
    // where the innermost loop or switch gathers the lanes that break, the innermost loop those
    // that continue, and the function being laid out those that return
    broken: Option<usize>,
    continued: Option<usize>,
    returned: Option<usize>,
}

// more steps than any real shader takes, which only functions calling functions could reach
pub(crate) const MOST_STEPS: usize = 1 << 20;
// functions that call functions nest further than the shader's text does
const MOST_DEPTH: usize = 4096;
// the memory liveness may take, in bits: a set of all the slots for each block
const MOST_LIVENESS: usize = 1 << 31;

// lays a shader out flat, or gives nothing for one whose calls multiply out of hand. the slot
// `ones` holds all bits set and `zero` none
pub(crate) fn lower(
    op: &Op,
    functions: &Functions,
    slots: usize,
    ones: usize,
    zero: usize,
) -> Option<Program> {
    let mut lowering = Lowering {
        functions,
        depth: 0,
        too_deep: false,
        steps: Vec::new(),
        slots,
        labels: 0,
        ones,
        zero,
        discarded: None,
        broken: None,
        continued: None,
        returned: None,
    };
    let mut live = None;
    if op.leaves(functions).discards {
        let slot = lowering.slot();
        lowering.copy(zero, slot);
        lowering.discarded = Some(slot);
        live = Some(lowering.variable(ones));
    }
    lowering.op(op, live);
    if lowering.too_deep || lowering.steps.len() >= MOST_STEPS {
        return None;
    }
    let program = Program {
        once: Vec::new(),
        steps: lowering.steps,
        labels: lowering.labels,
        slots: lowering.slots,
        discarded: lowering.discarded,
    };
    (program.blocks().len().saturating_mul(program.slots) <= MOST_LIVENESS).then_some(program)
}

impl Lowering<'_> {
    fn slot(&mut self) -> usize {
        self.slots += 1;
        self.slots - 1
    }

    fn label(&mut self) -> usize {
        self.labels += 1;
        self.labels - 1
    }

    fn copy(&mut self, from: usize, to: usize) {
        self.steps.push(Step::Word(Word::Copy, to, [from, 0, 0]));
    }

    fn variable(&mut self, from: usize) -> usize {
        let slot = self.slot();
        self.copy(from, slot);
        slot
    }

    fn word(&mut self, word: Word, a: usize, b: usize) -> usize {
        let out = self.slot();
        self.steps.push(Step::Word(word, out, [a, b, 0]));
        out
    }

    // sends the live lanes to where a break, continue, return or discard gathers them
    fn leave(&mut self, live: Option<usize>, to: Option<usize>) {
        let live = live.expect("lanes leave only where a mask is kept");
        if let Some(to) = to {
            self.steps.push(Step::Word(Word::Or, to, [to, live, 0]));
        }
        self.copy(self.zero, live);
    }

    // `live` is the slot of the live lanes' mask, which the lanes that leave are taken out of;
    // none means every lane is live and none can leave
    fn op(&mut self, op: &Op, live: Option<usize>) {
        if self.steps.len() >= MOST_STEPS {
            return;
        }
        if self.depth == MOST_DEPTH {
            self.too_deep = true;
            return;
        }
        self.depth += 1;
        match op {
            Op::Word(word, to, from) => self.steps.push(Step::Word(*word, *to, *from)),
            Op::Call(function, to, from) => self.steps.push(Step::Call(*function, *to, *from)),
            Op::Host(host) => self.steps.push(Step::Host(host.clone(), live)),
            Op::All(ops) => ops.iter().for_each(|op| self.op(op, live)),
            Op::Steps(ops) => self.steps_of(ops, live),
            Op::Store { from, to, count } => {
                for index in 0..*count {
                    let (from, to) = (from + index, to + index);
                    match live {
                        Some(live) => {
                            self.steps
                                .push(Step::Word(Word::Choose, to, [live, from, to]));
                        }
                        None => self.copy(from, to),
                    }
                }
            }
            Op::If {
                test,
                then,
                otherwise,
            } => self.branch(*test, then.as_deref(), otherwise.as_deref(), live),
            Op::Loop {
                test,
                step,
                body,
                test_after,
            } => self.repeat(test, step.as_deref(), body.as_deref(), *test_after, live),
            Op::Switch {
                selector,
                labels,
                bodies,
            } => self.switch(*selector, labels, bodies, live),
            Op::User(function) => {
                let functions = self.functions;
                if let Some(body) = &functions.bodies[*function] {
                    self.user(body, live);
                }
            }
            Op::Break => self.leave(live, self.broken),
            Op::Continue => self.leave(live, self.continued),
            Op::Discard => self.leave(live, self.discarded),
            Op::Return { from, to, count } => {
                let store = Op::Store {
                    from: *from,
                    to: *to,
                    count: *count,
                };
                self.op(&store, live);
                self.leave(live, self.returned);
            }
        }
        self.depth -= 1;
    }

    fn steps_of(&mut self, ops: &[Op], live: Option<usize>) {
        let end = self.label();
        for (index, op) in ops.iter().enumerate() {
            self.op(op, live);
            if matches!(op, Op::Break | Op::Continue | Op::Discard) {
                break;
            }
            if let Some(live) = live
                && index + 1 < ops.len()
                && op.leaves(self.functions).any()
            {
                self.steps.push(Step::Unless(live, end));
            }
        }
        self.steps.push(Step::Label(end));
    }

    // a mask of the lanes whose bool is false
    fn failing(&mut self, test: usize) -> usize {
        self.word(Word::IntEqual, test, self.zero)
    }

    fn branch(
        &mut self,
        test: usize,
        then: Option<&Op>,
        otherwise: Option<&Op>,
        live: Option<usize>,
    ) {
        let leaving = self
            .functions
            .leaves(then.into_iter().chain(otherwise))
            .any();
        let failing = self.failing(test);
        let from = live.unwrap_or(self.ones);
        let chosen = self.word(Word::Without, failing, from);
        let passed = self.word(Word::And, failing, from);
        for (side, mask) in [(then, chosen), (otherwise, passed)] {
            if let Some(side) = side {
                let mut budget = LIGHT;
                let end = self.label();
                if !side.is_light(&mut budget) {
                    self.steps.push(Step::Unless(mask, end));
                }
                self.op(side, Some(mask));
                self.steps.push(Step::Label(end));
            }
        }
        if let Some(live) = live.filter(|_| leaving) {
            self.steps
                .push(Step::Word(Word::Or, live, [chosen, passed, 0]));
        }
    }

    fn repeat(
        &mut self,
        test: &Option<(usize, Option<Box<Op>>)>,
        step: Option<&Op>,
        body: Option<&Op>,
        test_after: bool,
        live: Option<usize>,
    ) {
        let inside = self.functions.leaves(body);
        // the lanes that come out of the loop, needed only when others never do
        let out = (inside.returns || inside.discards).then(|| self.variable(self.zero));
        let active = self.variable(live.unwrap_or(self.ones));
        let continued = inside.continues.then(|| self.slot());
        let saved = (self.broken, self.continued);
        (self.broken, self.continued) = (out, continued);
        let (top, start, end) = (self.label(), self.label(), self.label());
        if test_after {
            self.steps.push(Step::Jump(start));
        }
        self.steps.push(Step::Label(top));
        if let Some((test, code)) = test {
            if let Some(code) = code {
                self.op(code, Some(active));
            }
            let failing = self.failing(*test);
            if let Some(out) = out {
                let done = self.word(Word::And, failing, active);
                self.steps.push(Step::Word(Word::Or, out, [out, done, 0]));
            }
            self.steps
                .push(Step::Word(Word::Without, active, [failing, active, 0]));
        }
        self.steps.push(Step::Unless(active, end));
        self.steps.push(Step::Label(start));
        self.steps.push(Step::Turn(end));
        if let Some(continued) = continued {
            self.copy(self.zero, continued);
        }
        if let Some(body) = body {
            self.op(body, Some(active));
        }
        if let Some(continued) = continued {
            self.steps
                .push(Step::Word(Word::Or, active, [active, continued, 0]));
        }
        if inside.any() {
            self.steps.push(Step::Unless(active, end));
        }
        if let Some(step) = step {
            self.op(step, Some(active));
        }
        self.steps.push(Step::Jump(top));
        self.steps.push(Step::Label(end));
        if let Some(out) = out {
            // lanes still turning when a runaway shader is stopped
            self.steps.push(Step::Word(Word::Or, out, [out, active, 0]));
        }
        (self.broken, self.continued) = saved;
        if let (Some(live), Some(out)) = (live, out) {
            self.copy(out, live);
        }
    }

    fn switch(
        &mut self,
        selector: usize,
        labels: &[(Option<usize>, usize)],
        bodies: &[Option<Op>],
        live: Option<usize>,
    ) {
        let from = live.unwrap_or(self.ones);
        // the lanes that enter at each body, and those no case takes
        let mut entering = Vec::new();
        let mut rest = self.variable(from);
        for (value, start) in labels {
            if let Some(value) = value {
                let equal = self.word(Word::IntEqual, selector, *value);
                let taken = self.word(Word::And, equal, rest);
                rest = self.word(Word::Without, equal, rest);
                entering.push((*start, taken));
            }
        }
        for (value, start) in labels {
            if value.is_none() {
                entering.push((*start, rest));
            }
        }
        let inside = self.functions.leaves(bodies.iter().flatten());
        // lanes that no case takes, that break, or that run off the end stay live
        let others = (inside.continues || inside.returns || inside.discards).then(|| {
            let taken = labels.iter().any(|(value, _)| value.is_none());
            self.variable(if taken { self.zero } else { rest })
        });
        let saved = std::mem::replace(&mut self.broken, others);
        let active = self.variable(self.zero);
        for (index, body) in bodies.iter().enumerate() {
            for (_, taken) in entering.iter().filter(|(start, _)| *start == index) {
                self.steps
                    .push(Step::Word(Word::Or, active, [active, *taken, 0]));
            }
            if let Some(body) = body {
                let end = self.label();
                self.steps.push(Step::Unless(active, end));
                self.op(body, Some(active));
                self.steps.push(Step::Label(end));
            }
        }
        self.broken = saved;
        if let (Some(live), Some(others)) = (live, others) {
            // a case after the last statement enters no body
            for (_, taken) in entering.iter().filter(|(start, _)| *start == bodies.len()) {
                self.steps
                    .push(Step::Word(Word::Or, active, [active, *taken, 0]));
            }
            self.steps
                .push(Step::Word(Word::Or, live, [active, others, 0]));
        }
    }

    // a user function's body, laid out where it is called
    fn user(&mut self, body: &Op, live: Option<usize>) {
        let saved = (self.broken, self.continued, self.returned);
        // a return that only ends the function lets every lane through
        let ops = match body {
            Op::Steps(ops) => ops.as_slice(),
            op => std::slice::from_ref(op),
        };
        let (last, before) = match ops {
            [before @ .., last] => (Some(last), before),
            [] => (None, ops),
        };
        let (mut before, mut tail) = (before, Vec::new());
        if let Some(last) = last {
            match last {
                Op::Return { .. } => tail.push(last),
                Op::All(parts) if matches!(parts.last(), Some(Op::Return { .. })) => {
                    tail.extend(parts)
                }
                _ => before = ops,
            }
        }
        let early = self.functions.leaves(before);
        if early.returns {
            let returned = self.variable(self.zero);
            self.returned = Some(returned);
            let running = self.variable(live.unwrap_or(self.ones));
            self.steps_of(ops, Some(running));
            if let Some(live) = live {
                self.steps
                    .push(Step::Word(Word::Or, live, [running, returned, 0]));
            }
        } else {
            self.steps_of(before, live);
            for op in tail {
                match op {
                    // no lane has returned before, so the result needs no mask
                    Op::Return { from, to, count } => {
                        (0..*count).for_each(|index| self.copy(from + index, to + index));
                    }
                    op => self.op(op, live),
                }
            }
        }
        (self.broken, self.continued, self.returned) = saved;
    }
}

impl Program {
    // drops the steps whose results nothing reads, and moves out those that depend on nothing
    // but constants and uniforms. `outputs` are read after a
    // run and `varying` set before each
    pub(crate) fn settle(&mut self, outputs: &Slots, varying: &Slots) {
        let mut written = vec![0_u32; self.slots];
        for step in &self.steps {
            step.writes(|slot| written[slot] = written[slot].saturating_add(1));
        }
        // a slot with one writer that is worked out from settled slots is settled as well
        let mut settled: Vec<bool> = (0..self.slots)
            .map(|slot| written[slot] == 0 && !varying.has(slot))
            .collect();
        let mut rest = Vec::with_capacity(self.steps.len());
        for step in std::mem::take(&mut self.steps) {
            let mut alone = step.is_pure();
            step.writes(|slot| alone &= written[slot] == 1 && !varying.has(slot));
            step.reads(|slot| alone &= settled[slot]);
            if alone {
                step.writes(|slot| settled[slot] = true);
                self.once.push(step);
            } else {
                rest.push(step);
            }
        }
        self.steps = rest;
        let live = self.liveness(outputs);
        let mut keep = vec![true; self.steps.len()];
        for block in self.blocks() {
            let mut needed = live[block.start].clone();
            for index in block.clone().rev() {
                let step = &self.steps[index];
                if step.is_pure() {
                    let mut wanted = false;
                    step.writes(|slot| wanted |= needed.has(slot));
                    if !wanted {
                        keep[index] = false;
                        continue;
                    }
                }
                step.writes(|slot| needed.remove(slot));
                step.reads(|slot| needed.insert(slot));
            }
        }
        let mut keep = keep.into_iter();
        self.steps.retain(|_| keep.next().unwrap_or(true));
    }

    // runs of steps entered only at the start and left only at the end
    pub(crate) fn blocks(&self) -> Vec<std::ops::Range<usize>> {
        let mut blocks = Vec::new();
        let mut start = 0;
        for (index, step) in self.steps.iter().enumerate() {
            match step {
                Step::Label(_) if index > start => {
                    blocks.push(start..index);
                    start = index;
                }
                Step::Jump(_) | Step::Unless(..) | Step::Turn(_) => {
                    blocks.push(start..index + 1);
                    start = index + 1;
                }
                _ => {}
            }
        }
        if start < self.steps.len() {
            blocks.push(start..self.steps.len());
        }
        blocks
    }

    // the slots still wanted where each block ends, by the block's first step
    pub(crate) fn liveness(&self, outputs: &Slots) -> Vec<Slots> {
        let blocks = self.blocks();
        let mut starts = vec![usize::MAX; self.labels];
        for (index, block) in blocks.iter().enumerate() {
            if let Step::Label(label) = self.steps[block.start] {
                starts[label] = index;
            }
        }
        let mut last = Slots::new(self.slots);
        (0..self.slots)
            .filter(|&slot| outputs.has(slot) || Some(slot) == self.discarded)
            .for_each(|slot| last.insert(slot));
        let mut entry = vec![Slots::new(self.slots); blocks.len() + 1];
        entry[blocks.len()] = last;
        // what each block reads before it writes, and what it writes
        let effects: Vec<(Slots, Slots)> = blocks
            .iter()
            .map(|block| {
                let (mut reads, mut writes) = (Slots::new(self.slots), Slots::new(self.slots));
                for step in &self.steps[block.clone()] {
                    step.reads(|slot| {
                        if !writes.has(slot) {
                            reads.insert(slot);
                        }
                    });
                    step.writes(|slot| writes.insert(slot));
                }
                (reads, writes)
            })
            .collect();
        let leaving = |entry: &[Slots], index: usize| -> Slots {
            match self.steps[blocks[index].end - 1] {
                Step::Jump(label) => entry[starts[label]].clone(),
                Step::Unless(_, label) | Step::Turn(label) => {
                    let mut both = entry[index + 1].clone();
                    both.join(&entry[starts[label]]);
                    both
                }
                _ => entry[index + 1].clone(),
            }
        };
        loop {
            let mut changed = false;
            for index in (0..blocks.len()).rev() {
                let mut wanted = leaving(&entry, index);
                let (reads, writes) = &effects[index];
                wanted.leave_out(writes);
                wanted.join(reads);
                if wanted.0 != entry[index].0 {
                    entry[index] = wanted;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        let mut live = vec![Slots(Vec::new()); self.steps.len()];
        for (index, block) in blocks.iter().enumerate() {
            live[block.start] = leaving(&entry, index);
        }
        live
    }

    pub(crate) fn run(&self, machine: &mut Machine) {
        let mut starts = vec![0; self.labels];
        for (index, step) in self.steps.iter().enumerate() {
            if let Step::Label(label) = step {
                starts[*label] = index;
            }
        }
        let mut at = 0;
        while let Some(step) = self.steps.get(at) {
            at += 1;
            match step {
                Step::Jump(label) => at = starts[*label],
                Step::Unless(mask, label) => {
                    if machine.memory[*mask].0 == [0; LANES] {
                        at = starts[*label];
                    }
                }
                Step::Turn(label) => {
                    if machine.budget == 0 {
                        at = starts[*label];
                    } else {
                        machine.budget -= 1;
                    }
                }
                step => step.run(machine),
            }
        }
    }

    pub(crate) fn run_once(&self, machine: &mut Machine) {
        for step in &self.once {
            step.run(machine);
        }
    }
}

impl Step {
    fn run(&self, machine: &mut Machine) {
        match self {
            Step::Word(word, to, from) => {
                machine.memory[*to] = word.apply(from.map(|slot| machine.memory[slot]));
            }
            Step::Call(function, to, from) => {
                let [a, b] = from.map(|slot| machine.memory[slot]);
                machine.memory[*to] = function.apply(&a, &b);
            }
            Step::Host(host, mask) => host.call(machine, *mask),
            Step::Label(_) | Step::Jump(_) | Step::Unless(..) | Step::Turn(_) => {}
        }
    }
}

impl Host {
    pub(crate) fn call(&self, machine: &mut Machine, mask: Option<usize>) {
        let mask = mask.map_or(ALL, |slot| machine.lanes_set(slot));
        (self.run)(machine, mask);
    }
}

// a set of slots
#[derive(Clone)]
pub(crate) struct Slots(Vec<u64>);

impl Slots {
    pub(crate) fn new(slots: usize) -> Slots {
        Slots(vec![0; slots.div_ceil(64)])
    }

    pub(crate) fn has(&self, slot: usize) -> bool {
        self.0[slot / 64] >> (slot % 64) & 1 != 0
    }

    pub(crate) fn insert(&mut self, slot: usize) {
        self.0[slot / 64] |= 1 << (slot % 64);
    }

    pub(crate) fn remove(&mut self, slot: usize) {
        self.0[slot / 64] &= !(1 << (slot % 64));
    }

    fn join(&mut self, other: &Slots) {
        for (word, other) in self.0.iter_mut().zip(&other.0) {
            *word |= other;
        }
    }

    fn leave_out(&mut self, other: &Slots) {
        for (word, other) in self.0.iter_mut().zip(&other.0) {
            *word &= !other;
        }
    }
}
