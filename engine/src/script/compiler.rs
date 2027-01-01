// lowers the syntax tree to bytecode for the stack machine in vm.rs; names resolve at
// compile time to (depth, slot) pairs on a chain of heap scopes, and anything that does not
// resolve falls back to the global environment by name

use super::ScriptError;
use super::ast::*;
use crate::hashing::HashMap;
use std::cell::Cell;
use std::rc::Rc;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Op {
    Nop,
    Undefined,
    Null,
    True,
    False,
    Number(f64),
    BigInt(u32),
    String(u32),
    Regex {
        pattern: u32,
        flags: u32,
    },
    TemplateObject(u32),
    Pop,
    Dup,
    Dup2,
    Dup3,
    Swap,
    // [a b c] -> [c a b]
    RotateDown3,
    // [a b c d] -> [d a b c]
    RotateDown4,
    // [a b c] -> [b c a]
    RotateUp3,
    // [a b c d] -> [b c d a]
    RotateUp4,
    // [a b c d e] -> [e a b c d]
    RotateDown5,
    // throws a TypeError when the value on top is null or undefined, leaving it there
    RequireCoercible,
    // [source excluded-keys] -> [copy of the remaining own enumerable properties]
    CopyRest,
    // the home object of the running method, for super lookups
    Home,
    GetLocal {
        depth: u16,
        index: u16,
        name: u32,
    },
    SetLocal {
        depth: u16,
        index: u16,
        name: u32,
    },
    InitLocal {
        depth: u16,
        index: u16,
    },
    // `x++`, `--x` and the like on a writable local, read, stepped and written in one op,
    // leaving the old value for a postfix and the new one for a prefix
    UpdateLocal {
        depth: u16,
        index: u16,
        name: u32,
        increment: bool,
        prefix: bool,
    },
    // locals of a non-capturing function live directly in the runtime stack frame
    GetReg {
        reg: u16,
        name: u32,
    },
    SetReg {
        reg: u16,
        name: u32,
    },
    InitReg(u16),
    UpdateReg {
        reg: u16,
        name: u32,
        increment: bool,
        prefix: bool,
    },
    UninitRegs {
        index: u16,
        count: u16,
    },
    GetGlobal(u32),
    SetGlobal(u32),
    InitGlobal(u32),
    // a name a sloppy direct eval may have shadowed: the with objects and eval-grown
    // bindings of the scopes nearer than depth answer first, then the binding at
    // (depth, index), or the global when depth is GLOBAL
    GetName {
        name: u32,
        depth: u16,
        index: u16,
    },
    // the fallback binding's kind decides whether a write to it may happen
    SetName {
        name: u32,
        depth: u16,
        index: u16,
        kind: BindingKind,
    },
    TypeofName {
        name: u32,
        depth: u16,
        index: u16,
    },
    DeleteName {
        name: u32,
        depth: u16,
    },
    // [] -> [this callee], this being the with object the callee was found on
    CalleeName {
        name: u32,
        depth: u16,
        index: u16,
    },
    // a script's lexical declaration, which a later eval's var may not take
    DeclareLexical(u32),
    // a top-level const of a classic script: a global binding that rejects assignment
    InitGlobalConst(u32),
    DeclareGlobal(u32),
    TypeofGlobal(u32),
    DeleteGlobal(u32),
    // a block scope with the layout at this index of the code's blocks
    PushScope(u16),
    // a function's variable environment, which parameter expressions move into a
    // scope of its own over the frame's
    PushVarScope(u16),
    PopScope,
    Debugger,
    CloneScope,
    This,
    GlobalThis,
    NewTarget,
    ImportMeta,
    // copies frame state into hidden slots of the function scope so arrows can read it
    InitThisSlot(u16),
    InitArgumentsSlot(u16),
    InitNewTargetSlot(u16),
    InitHomeSlot(u16),
    // binds a named function expression's own name, in the function scope or in a register
    InitSelfSlot(u16),
    InitSelfReg(u16),
    NewObject,
    // builds a plain object from a pre-compiled static key shape, popping N values
    MakeObject(u32),
    NewArray,
    // builds a dense array by popping N values
    MakeArray(u16),
    ArrayPush,
    ArrayHole,
    // the not-iterable message naming the spread expression, from the code's names
    ArraySpread(Option<u32>),
    // a spread call argument, with the name its source prints as
    ArgumentSpread(u32),
    DefineField(u32),
    DefineComputed(bool),
    DefineAccessor {
        getter: bool,
        computed: bool,
        name: u32,
    },
    ObjectSpread,
    SetPrototype,
    GetProp {
        name: u32,
        ic: u32,
    },
    GetIndex,
    SetProp {
        name: u32,
        ic: u32,
    },
    SetIndex,
    DeleteProp(u32),
    DeleteIndex,
    // [object] -> [object has]: whether a with object answers for the name
    WithHas(u32),
    // [object] -> [value]: GetBindingValue on a with object
    WithGet(u32),
    SuperBase,
    DeleteSuper,
    GetSuper(u32),
    GetSuperIndex,
    SetSuper(u32),
    SetSuperIndex,
    GetPrivate,
    SetPrivate,
    HasPrivate,
    NewPrivateName(u32),
    Call(u16),
    CallMethod(u16),
    CallSpread,
    CallMethodSpread,
    // a call of something named eval: a direct eval when it is the intrinsic one,
    // otherwise a plain call
    CallEval(u16),
    CallEvalSpread,
    TailCallMethod(u16),
    TailCallMethodSpread,
    TailCallEval(u16),
    TailCallEvalSpread,
    New(u16),
    NewSpread,
    SuperCall(u16),
    SuperCallSpread,
    Closure(u32),
    Class {
        template: u32,
        has_super: bool,
    },
    DefineMethod {
        is_static: bool,
        kind: u8,
        computed: bool,
        name: u32,
    },
    // object literal methods: [object (key) function] -> [object]
    DefineLiteralMethod {
        computed: bool,
        name: u32,
    },
    AddField {
        is_static: bool,
        private: bool,
        computed: bool,
        name: u32,
    },
    RunStaticInit,
    // applies a class or element decorator: [decorator target] -> [updated_target]
    ApplyDecorator {
        kind: u8,
        flags: u8,
        name: u32,
    },
    Binary(BinaryOperator),
    Negate,
    Plus,
    Not,
    BitNot,
    TypeOf,
    ToNumeric,
    ToPropertyKey,
    // puts slots of the innermost scope back in their temporal dead zone, as a block whose
    // bindings live there is entered
    Uninitialize {
        index: u16,
        count: u16,
    },
    // ToPropertyKey ahead of GetIndex or SetIndex, which take an array index as the number it is
    ToIndexKey,
    Increment,
    Decrement,
    TemplateConcat(u16),
    Jump(u32),
    JumpIfFalse(u32),
    JumpIfTrue(u32),
    JumpIfFalseKeep(u32),
    JumpIfTrueKeep(u32),
    JumpIfNotNullishKeep(u32),
    JumpIfNotUndefined(u32),
    ChainStart,
    JumpIfNullishChain(u32),
    ChainEnd,
    GetIterator(Option<u32>),
    Disposal(Disposal),
    // an iterator over the argument list, which no replaced array iterator can reach
    ArgumentsIterator,
    GetAsyncIterator,
    IterValue,
    IterRest,
    IterClose,
    IterClosePending,
    IterStep(u32),
    AsyncIterNext,
    IterResultUnpack(u32),
    ForInPrepare,
    ForInNext(u32),
    Throw,
    ThrowConstAssign(u32),
    PushHandler {
        catch: u32,
        finally: u32,
    },
    PopHandler,
    CompletionNormal,
    EndFinally,
    Exit {
        target: u32,
        handlers: u16,
        scopes: u16,
    },
    Return,
    // resolves a shadowable or with-scoped identifier once: [] -> [binding_ref, value]
    ResolveBinding {
        name: u32,
        depth: u16,
        index: u16,
    },
    // resolves an assignment target binding before rhs evaluation: [] -> [binding_ref]
    ResolveTarget {
        name: u32,
        depth: u16,
        index: u16,
    },
    // pushes Value::Uninitialized to place a function-local lexical binding in its tdz
    Uninitialized,
    // writes to a binding captured by resolve binding: [binding_ref, value] -> [value]
    PutBinding {
        name: u32,
        depth: u16,
        index: u16,
        kind: BindingKind,
    },
    Yield,
    // suspends a generator after synchronous parameter instantiation before entering the body
    SuspendGenerator,
    YieldDelegating,
    DelegateStep(u32),
    // async yield*: [iterator sent] -> [iterator promise] calling next, throw or return
    DelegateCall,
    // async yield*: [iterator result] -> [iterator value], or the final value at the target
    DelegateUnpack(u32),
    Await,
    DynamicImport(u8),
    // fused superinstructions emitted by the post-compile peephole pass
    GetRegProp {
        reg: u16,
        name: u32,
        ic: u32,
    },
    GetLocalProp {
        depth: u16,
        index: u16,
        name: u32,
        ic: u32,
    },
    GetRegMethod {
        reg: u16,
        name: u32,
        ic: u32,
    },
    GetLocalMethod {
        depth: u16,
        index: u16,
        name: u32,
        ic: u32,
    },
    SetRegPop {
        reg: u16,
    },
    SetLocalPop {
        depth: u16,
        index: u16,
    },
    SetPropPop {
        name: u32,
        ic: u32,
    },
    SetIndexPop,
    UpdateRegPop {
        reg: u16,
        increment: bool,
    },
    UpdateLocalPop {
        depth: u16,
        index: u16,
        increment: bool,
    },
    JumpIfRegFalse {
        reg: u16,
        target: u32,
    },
    JumpIfRegTrue {
        reg: u16,
        target: u32,
    },
    JumpIfNotCompare {
        op: BinaryOperator,
        target: u32,
    },
    JumpIfNotCompareRegs {
        left: u16,
        right: u16,
        op: BinaryOperator,
        target: u32,
    },
    BinaryRegs {
        left: u16,
        right: u16,
        op: BinaryOperator,
    },
    GetRegIndex {
        array: u16,
        index: u16,
    },
    // fused `str.split(/re/).pop()` skipping temporary regexp, array, and dead segment strings
    SplitRegexPop {
        pattern: u32,
        flags: u32,
        cache: u16,
    },
}

pub(super) const NO_TARGET: u32 = u32::MAX;
// the depth of a name op whose fallback is the global
pub(super) const GLOBAL: u16 = u16::MAX;

// method kinds carried by DefineMethod
pub(super) const METHOD: u8 = 0;
pub(super) const GETTER: u8 = 1;
pub(super) const SETTER: u8 = 2;
pub(super) const PRIVATE_METHOD: u8 = 3;
pub(super) const PRIVATE_GETTER: u8 = 4;
pub(super) const PRIVATE_SETTER: u8 = 5;

pub(super) type ObjectShapeEntry = (Rc<[Name]>, std::cell::OnceCell<Rc<super::object::Shape>>);

#[cfg(all(
    target_arch = "x86_64",
    any(target_os = "windows", target_os = "linux")
))]
pub(super) struct JitSlot {
    state: Cell<u8>,
    code: std::cell::UnsafeCell<Option<Box<super::jit::JitCode>>>,
    // keeps the tier-1 slab alive until turn reset so active callers cannot unwind into freed code
    prev: std::cell::UnsafeCell<Option<Box<super::jit::JitCode>>>,
}

#[cfg(all(
    target_arch = "x86_64",
    any(target_os = "windows", target_os = "linux")
))]
impl std::fmt::Debug for JitSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("JitSlot")
    }
}

#[cfg(all(
    target_arch = "x86_64",
    any(target_os = "windows", target_os = "linux")
))]
impl JitSlot {
    pub(super) fn new() -> Self {
        Self {
            state: Cell::new(0),
            code: std::cell::UnsafeCell::new(None),
            prev: std::cell::UnsafeCell::new(None),
        }
    }

    pub(super) fn get(&self) -> Option<&super::jit::JitCode> {
        if self.state.get() < 2 {
            return None;
        }
        // safety: written when state transitions to 2/3 and cleared only between turns
        unsafe { (*self.code.get()).as_deref() }
    }

    pub(super) fn is_tier1(&self) -> bool {
        self.state.get() == 2
    }

    pub(super) fn upgrade(&self, compiled: super::jit::JitCode) {
        debug_assert_eq!(self.state.get(), 2);
        // safety: single-threaded vm moves the old slab into prev so executing callers stay valid
        unsafe {
            let old = (*self.code.get()).replace(Box::new(compiled));
            *self.prev.get() = old;
        }
        self.state.set(3);
    }

    pub(super) fn get_cached(&self) -> Option<Option<&super::jit::JitCode>> {
        match self.state.get() {
            0 => None,
            1 => Some(None),
            _ => Some(unsafe { (*self.code.get()).as_deref() }),
        }
    }

    pub(super) fn set(&self, compiled: Option<super::jit::JitCode>) {
        // safety: initialized under single-threaded VM ownership when state == 0
        unsafe {
            *self.code.get() = compiled.map(Box::new);
        }
        self.state.set(if unsafe { (*self.code.get()).is_some() } {
            2
        } else {
            1
        });
    }

    pub(super) fn clear(&self) {
        self.state.set(0);
        // safety: only invoked between turns when no active VM/JIT frame borrows this code
        unsafe {
            *self.code.get() = None;
            *self.prev.get() = None;
        }
    }
}

#[derive(Debug)]
pub(super) struct Code {
    pub(super) ops: Rc<[Op]>,
    pub(super) names: Rc<[Name]>,
    pub(super) children: Vec<Rc<Code>>,
    pub(super) classes: Vec<Rc<ClassTemplate>>,
    pub(super) templates: Rc<[TemplateSite]>,
    // the function scope's slots, and each block scope's
    pub(super) layout: Rc<Layout>,
    pub(super) blocks: Rc<[Rc<Layout>]>,
    pub(super) param_slots: Rc<[Option<u16>]>,
    // simple identifier rest parameter slot, populated directly when simple_params is true
    pub(super) rest_slot: Option<u16>,
    pub(super) kind: FunctionKind,
    pub(super) is_async: bool,
    pub(super) is_generator: bool,
    pub(super) strict: bool,
    pub(super) name: Name,
    pub(super) length: u32,
    pub(super) source: Option<(Rc<str>, usize, usize)>,
    // the whole source this was compiled from, and where in it each statement's ops start, as
    // (op index, byte offset) pairs in op order
    pub(super) text: Rc<str>,
    pub(super) positions: Rc<[(u32, u32)]>,
    // how many debugger breakpoints sit in these ops
    pub(super) breakpoints: Cell<u32>,
    // a named function expression sees its own name in an enclosing one-slot scope
    pub(super) self_scope: Option<Rc<Layout>>,
    // simple parameter lists bind straight into slots; others run destructuring code
    pub(super) simple_params: bool,
    // whether the function makes an arguments object, which reads the call's arguments again
    pub(super) reads_arguments: bool,
    // slot storing the active derived constructor for inner arrow super() calls
    pub(super) ctor_slot: Option<u16>,
    // what a direct eval this code makes may use
    pub(super) eval_context: EvalContext,
    // per-site polymorphic inline caches for GetProp and SetProp
    pub(super) ics: Box<[super::object::PropIc]>,
    // lazily classified ascii splitters for fused SplitRegexPop sites
    pub(super) split_regex_cache: Box<[std::cell::OnceCell<Option<super::pattern::AsciiSplit>>]>,
    // static key lists for MakeObject literals, lazily materialized into shared Shapes
    pub(super) object_shapes: Box<[ObjectShapeEntry]>,
    // what each closure of this code starts as, when it has no prototype of its own
    pub(super) function_template: std::cell::OnceCell<super::object::ObjectTemplate>,
    // cached immutable Closure wrapper reused when no scope, home, or lexical this is captured,
    // held weakly because it owns this code
    pub(super) shared_closure: std::cell::RefCell<std::rc::Weak<super::vm::Closure>>,
    // where a run starts: past the prologue slots no arrow needed, which would only be stepped over
    pub(super) entry: usize,
    // conservative stack slots needed above current top for one forward pass without backward jumps
    pub(super) max_pushes: u32,
    // true when this function's own scope lives in flat stack registers instead of a heap Scope
    pub(super) uses_regs: bool,
    pub(super) registers: u16,
    // true when simple parameters map 1:1 to registers 0..param_slots.len()
    pub(super) linear_params: bool,
    // true when this function and its inner closures never read any enclosing function scope
    pub(super) captures_nothing: bool,
    // max lexical scope depth read by ops in this code (0 when no scope-chain ops exist)
    pub(super) max_scope_depth: u8,
    // 1 = register-only linear-param fast call, 2 = pooled-scope simple-param fast call, 0 = slow
    pub(super) fast_call: u8,
    // whether new may enter it by the first of those: a function that is not called for, or the
    // constructor of a class that extends nothing
    pub(super) fast_construct: bool,
    // true when strict mode or arrow function (no sloppy null/undefined this -> window coercion)
    pub(super) strict_or_arrow: bool,
    // true when this arrow captures lexical this on its Closure rather than via a parent scope slot
    pub(super) uses_lexical_this: bool,
    // true when this function or an inner arrow may read [[HomeObject]] via super or direct eval
    pub(super) uses_home: bool,
    // true for top-level script and module bodies
    pub(super) is_script: bool,
    pub(super) base: std::cell::OnceCell<super::ScriptBase>,
    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "windows", target_os = "linux")
    ))]
    pub(super) jit_hits: Cell<u32>,
    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "windows", target_os = "linux")
    ))]
    pub(super) jit_code: JitSlot,
}

impl Code {
    // the value of a function that does nothing but return a literal, as the initializers of
    // class fields often are
    pub(super) fn returned_literal(&self) -> Option<super::Value> {
        let [literal, Op::Return, ..] = self.ops.get(self.entry..)? else {
            return None;
        };
        Some(match literal {
            Op::Undefined => super::Value::Undefined,
            Op::Null => super::Value::Null,
            Op::True => super::Value::Bool(true),
            Op::False => super::Value::Bool(false),
            Op::Number(number) => super::Value::Number(*number),
            Op::String(index) => super::Value::String(self.names[*index as usize].clone()),
            _ => return None,
        })
    }

    pub(super) fn set_url(&self, url: &Rc<super::AppUrl>) {
        self.set_base(&super::ScriptBase::Address(url.clone()));
    }

    pub(super) fn set_base(&self, base: &super::ScriptBase) {
        if self.base.set(base.clone()).is_err() {
            return;
        }
        for child in &self.children {
            child.set_base(base);
        }
        for class in &self.classes {
            class.constructor.set_base(base);
        }
    }

    pub(super) fn fresh_copy(&self, text: &Rc<str>) -> Rc<Code> {
        Rc::new(Code {
            ops: self.ops.clone(),
            names: self.names.clone(),
            children: self
                .children
                .iter()
                .map(|child| child.fresh_copy(text))
                .collect(),
            classes: self
                .classes
                .iter()
                .map(|class| {
                    Rc::new(ClassTemplate {
                        constructor: class.constructor.fresh_copy(text),
                    })
                })
                .collect(),
            templates: self.templates.clone(),
            layout: self.layout.clone(),
            blocks: self.blocks.clone(),
            param_slots: self.param_slots.clone(),
            rest_slot: self.rest_slot,
            kind: self.kind,
            is_async: self.is_async,
            is_generator: self.is_generator,
            strict: self.strict,
            name: self.name.clone(),
            length: self.length,
            source: self
                .source
                .as_ref()
                .map(|(_, start, end)| (text.clone(), *start, *end)),
            text: text.clone(),
            positions: self.positions.clone(),
            breakpoints: Cell::new(0),
            self_scope: self.self_scope.clone(),
            simple_params: self.simple_params,
            reads_arguments: self.reads_arguments,
            ctor_slot: self.ctor_slot,
            eval_context: self.eval_context,
            ics: (0..self.ics.len())
                .map(|_| super::object::PropIc::default())
                .collect(),
            split_regex_cache: (0..self.split_regex_cache.len())
                .map(|_| std::cell::OnceCell::new())
                .collect(),
            object_shapes: self
                .object_shapes
                .iter()
                .map(|(keys, _)| (keys.clone(), std::cell::OnceCell::new()))
                .collect(),
            function_template: std::cell::OnceCell::new(),
            shared_closure: std::cell::RefCell::default(),
            entry: self.entry,
            max_pushes: self.max_pushes,
            uses_regs: self.uses_regs,
            registers: self.registers,
            linear_params: self.linear_params,
            captures_nothing: self.captures_nothing,
            max_scope_depth: self.max_scope_depth,
            fast_call: self.fast_call,
            fast_construct: self.fast_construct,
            strict_or_arrow: self.strict_or_arrow,
            uses_lexical_this: self.uses_lexical_this,
            uses_home: self.uses_home,
            is_script: self.is_script,
            base: std::cell::OnceCell::new(),
            #[cfg(all(
                target_arch = "x86_64",
                any(target_os = "windows", target_os = "linux")
            ))]
            jit_hits: Cell::new(0),
            #[cfg(all(
                target_arch = "x86_64",
                any(target_os = "windows", target_os = "linux")
            ))]
            jit_code: JitSlot::new(),
        })
    }
}

#[derive(Clone, Debug)]
pub(super) struct TemplateSite {
    pub(super) cooked: Vec<Option<Name>>,
    pub(super) raw: Vec<Name>,
}

#[derive(Debug)]
pub(super) struct ClassTemplate {
    pub(super) constructor: Rc<Code>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum BindingKind {
    Var,
    Let,
    Const,
    Function,
    Param,
    Class,
    Hidden,
    Import,
    // a named function expression's own name: immutable, but only strict code
    // is told so when it writes
    SelfName,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum ScopeRole {
    Block,
    // a function's variable environment
    Var,
    // a function's parameter environment when parameter expressions separate it from the body
    Param,
    // a catch clause's parameters
    Catch,
    // a with statement's object, in the one slot
    With,
}

// a scope's slots as compiled: what each is called and what kind of binding it
// holds, which a direct eval compiled later against the live scope reads back
#[derive(Debug)]
pub(super) struct Layout {
    pub(super) names: Box<[Name]>,
    pub(super) kinds: Box<[BindingKind]>,
    pub(super) role: ScopeRole,
    // a sloppy function's variable environment with an eval call in it, which a
    // direct eval may grow past these slots
    pub(super) grows: bool,
}

#[derive(Clone, Copy, Debug)]
struct Binding {
    index: u16,
    kind: BindingKind,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScopeKind {
    Function,
    Block,
    // a scope that exists at runtime in the parent chain but belongs to no function
    Outer,
}

struct ScopeInfo {
    kind: ScopeKind,
    bindings: HashMap<Name, Binding>,
    size: u16,
    materialized: bool,
    // the with object's hidden slot
    with_object: Option<Name>,
    // a materialized block's index in the function's blocks
    block: u16,
    role: ScopeRole,
    grows: bool,
    overflowed: bool,
    // where a materialized block's PushScope sits, and how many scopes were open around it
    start: usize,
    level: u16,
}

impl ScopeInfo {
    fn new(kind: ScopeKind, materialized: bool) -> Self {
        Self {
            kind,
            bindings: HashMap::default(),
            size: 0,
            materialized,
            with_object: None,
            block: 0,
            role: ScopeRole::Block,
            grows: false,
            overflowed: false,
            start: 0,
            level: 0,
        }
    }

    fn layout(&self) -> Rc<Layout> {
        let mut names = vec![Name::from(""); self.size as usize];
        let mut kinds = vec![BindingKind::Hidden; self.size as usize];
        for (name, binding) in &self.bindings {
            names[binding.index as usize] = name.clone();
            kinds[binding.index as usize] = binding.kind;
        }
        Rc::new(Layout {
            names: names.into(),
            kinds: kinds.into(),
            role: self.role,
            grows: self.grows,
        })
    }

    // a slot index is a u16, so a scope that would outgrow it is marked, and the
    // function holding it fails to compile rather than alias slots
    fn declare(&mut self, name: Name, kind: BindingKind) -> u16 {
        if let Some(existing) = self.bindings.get(&name) {
            return existing.index;
        }
        let index = self.size;
        let Some(size) = self.size.checked_add(1) else {
            self.overflowed = true;
            return 0;
        };
        self.size = size;
        self.bindings.insert(name, Binding { index, kind });
        index
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TargetKind {
    Loop,
    Switch,
    Block,
}

struct LoopTarget {
    labels: Vec<Name>,
    kind: TargetKind,
    breaks: Vec<usize>,
    continues: Vec<usize>,
    handlers: u16,
    scopes: u16,
    // a for-in or for-of loop's iterator sits on the stack under its body: whether leaving
    // closes it, and the exits to loops outside that pass out through it
    iterator: Option<bool>,
    outward: Vec<(usize, Option<Name>, bool)>,
}

struct FunctionState {
    ops: Vec<Op>,
    names: Vec<Name>,
    name_index: HashMap<Name, u32>,
    children: Vec<Rc<Code>>,
    classes: Vec<Rc<ClassTemplate>>,
    templates: Vec<TemplateSite>,
    object_shapes: Vec<Rc<[Name]>>,
    scopes: Vec<ScopeInfo>,
    blocks: Vec<Rc<Layout>>,
    positions: Vec<(u32, u32)>,
    is_arrow: bool,
    // global script code: top-level declarations live in the global environment
    is_global: bool,
    targets: Vec<LoopTarget>,
    handler_depth: u16,
    // scopes pushed at runtime since the function scope, for break and continue
    runtime_scopes: u16,
    this_slot: Option<u16>,
    arguments_slot: Option<u16>,
    new_target_slot: Option<u16>,
    home_slot: Option<u16>,
    ctor_slot: Option<u16>,
    // where a named function expression's own name lives, and whether anything reads it
    self_slot: Option<u16>,
    self_used: bool,
    temps: u16,
    // the slot console and eval scripts keep their statements' completion value in
    completion: Option<Name>,
    // body vars declare here when parameter expressions move them out of the
    // function scope, as the function instantiation steps give
    var_target: Option<usize>,
    // eval code, whose this, new.target and arguments are its caller's
    eval_code: bool,
    // the caller's variable environment a sloppy eval in a function declares in
    eval_target: Option<EvalTarget>,
    strict: bool,
    pending_labels: Vec<Name>,
    // async generators await yielded and returned values
    async_generator: bool,
    // strict non-async non-generator non-constructor functions allow proper tail calls
    tail_eligible: bool,
    // derived constructors initialize this via super(), so inner arrows must read a mutable slot
    is_derived_constructor: bool,
    // arrow captures lexical this directly on its Closure from the enclosing frame
    uses_lexical_this: bool,
    // a scope or the block list outgrew its u16 indexes
    overflowed: bool,
}

impl FunctionState {
    // a block nothing can capture keeps its bindings in hidden slots of the scope around it,
    // instead of a scope made and dropped each time it is entered: its ops are rewritten to
    // reach them there, one scope shallower, and its entry puts them back in their temporal
    // dead zone. false when something in it could hold or name its scope
    fn hoist_block(&mut self, block: &ScopeInfo) -> bool {
        if self.is_global || block.kind != ScopeKind::Block || block.overflowed {
            return false;
        }
        let mut captures = false;
        let mut scan_nested = 0u16;
        for op in &self.ops[block.start + 1..] {
            match op {
                Op::PushScope(_) | Op::PushVarScope(_) => scan_nested += 1,
                Op::PopScope => scan_nested = scan_nested.saturating_sub(1),
                Op::Closure(index) => {
                    if captures_scope_at(&self.children[*index as usize], scan_nested) {
                        captures = true;
                        break;
                    }
                }
                Op::Class { .. }
                | Op::CallEval(_)
                | Op::CallEvalSpread
                | Op::TailCallEval(_)
                | Op::TailCallEvalSpread
                | Op::CloneScope
                | Op::GetName { .. }
                | Op::SetName { .. }
                | Op::ResolveBinding { .. }
                | Op::ResolveTarget { .. }
                | Op::PutBinding { .. }
                | Op::DeleteName { .. }
                | Op::TypeofName { .. }
                | Op::CalleeName { .. }
                | Op::SuperCall(_)
                | Op::SuperCallSpread => {
                    captures = true;
                    break;
                }
                _ => {}
            }
        }
        let Some(host) = self
            .scopes
            .iter_mut()
            .rev()
            .find(|scope| scope.materialized)
        else {
            return false;
        };
        if captures || host.kind == ScopeKind::Outer || host.with_object.is_some() {
            return false;
        }
        let mut kinds = vec![BindingKind::Hidden; block.size as usize];
        for binding in block.bindings.values() {
            kinds[binding.index as usize] = binding.kind;
        }
        let first = host.size;
        for (slot, kind) in kinds.into_iter().enumerate() {
            host.declare(format!("%block {}:{slot}", block.start).into(), kind);
        }
        if host.overflowed {
            return false;
        }
        let moved = |index: u16| first + index;
        let mut nested = 0u16;
        for op in &mut self.ops[block.start + 1..] {
            match op {
                Op::PushScope(_) | Op::PushVarScope(_) => nested += 1,
                Op::PopScope => nested = nested.saturating_sub(1),
                Op::GetLocal { depth, index, .. }
                | Op::SetLocal { depth, index, .. }
                | Op::UpdateLocal { depth, index, .. }
                | Op::InitLocal { depth, index } => {
                    if *depth == nested {
                        *index = moved(*index);
                    } else if *depth > nested && *depth != GLOBAL {
                        *depth -= 1;
                    }
                }
                Op::Closure(index) => {
                    let child = &mut self.children[*index as usize];
                    if !child.captures_nothing {
                        let child_mut = Rc::get_mut(child).expect("compiled child code is unique");
                        shift_captured_depths(child_mut, nested);
                    }
                }
                // an inner block hoisted here already clears its slots in this one
                Op::Uninitialize { index, .. } if nested == 0 => *index = moved(*index),
                Op::Exit { scopes, .. } if *scopes > block.level => *scopes -= 1,
                _ => {}
            }
        }
        self.ops[block.start] = Op::Uninitialize {
            index: first,
            count: block.size,
        };
        true
    }

    fn new(is_arrow: bool, is_global: bool, strict: bool) -> Self {
        Self {
            ops: Vec::new(),
            names: Vec::new(),
            name_index: HashMap::default(),
            children: Vec::new(),
            classes: Vec::new(),
            templates: Vec::new(),
            object_shapes: Vec::new(),
            scopes: Vec::new(),
            blocks: Vec::new(),
            positions: Vec::new(),
            is_arrow,
            is_global,
            targets: Vec::new(),
            handler_depth: 0,
            runtime_scopes: 0,
            this_slot: None,
            arguments_slot: None,
            new_target_slot: None,
            home_slot: None,
            ctor_slot: None,
            self_slot: None,
            self_used: false,
            temps: 0,
            completion: None,
            var_target: None,
            eval_code: false,
            eval_target: None,
            strict,
            pending_labels: Vec::new(),
            async_generator: false,
            tail_eligible: false,
            is_derived_constructor: false,
            uses_lexical_this: false,
            overflowed: false,
        }
    }

    fn name(&mut self, name: &str) -> u32 {
        if let Some(index) = self.name_index.get(name) {
            return *index;
        }
        let index = self.names.len() as u32;
        let name: Name = name.into();
        self.names.push(name.clone());
        self.name_index.insert(name, index);
        index
    }

    fn name_js(&mut self, name: &Name) -> u32 {
        if !name.has_surrogates() {
            return self.name(name);
        }
        // keep surrogate strings out of name_index so borrow<str> lookups stay exact
        if let Some(pos) = self.names.iter().position(|existing| existing == name) {
            return pos as u32;
        }
        let index = self.names.len() as u32;
        self.names.push(name.clone());
        index
    }

    fn emit(&mut self, op: Op) -> usize {
        self.ops.push(op);
        self.ops.len() - 1
    }

    fn here(&self) -> u32 {
        self.ops.len() as u32
    }

    fn patch(&mut self, at: usize, target: u32) {
        self.ops[at] = match self.ops[at] {
            Op::Jump(_) => Op::Jump(target),
            Op::JumpIfFalse(_) => Op::JumpIfFalse(target),
            Op::JumpIfTrue(_) => Op::JumpIfTrue(target),
            Op::JumpIfFalseKeep(_) => Op::JumpIfFalseKeep(target),
            Op::JumpIfTrueKeep(_) => Op::JumpIfTrueKeep(target),
            Op::JumpIfNotNullishKeep(_) => Op::JumpIfNotNullishKeep(target),
            Op::JumpIfNotUndefined(_) => Op::JumpIfNotUndefined(target),
            Op::JumpIfNullishChain(_) => Op::JumpIfNullishChain(target),
            Op::IterStep(_) => Op::IterStep(target),
            Op::IterResultUnpack(_) => Op::IterResultUnpack(target),
            Op::ForInNext(_) => Op::ForInNext(target),
            Op::DelegateStep(_) => Op::DelegateStep(target),
            Op::DelegateUnpack(_) => Op::DelegateUnpack(target),
            Op::Exit {
                handlers, scopes, ..
            } => Op::Exit {
                target,
                handlers,
                scopes,
            },
            Op::PushHandler { catch, finally } => {
                if catch == NO_TARGET - 1 {
                    Op::PushHandler {
                        catch: target,
                        finally,
                    }
                } else {
                    Op::PushHandler {
                        catch,
                        finally: target,
                    }
                }
            }
            other => other,
        };
    }

    // the block a materialized scope's layout goes in
    fn next_block(&mut self) -> u16 {
        u16::try_from(self.blocks.len()).unwrap_or_else(|_| {
            self.overflowed = true;
            0
        })
    }

    fn check_limits(&self) -> Result<(), ScriptError> {
        if self.overflowed || self.scopes.iter().any(|scope| scope.overflowed) {
            return Err(error("too many bindings in one scope"));
        }
        Ok(())
    }

    fn function_scope_index(&self) -> usize {
        self.scopes
            .iter()
            .position(|scope| scope.kind == ScopeKind::Function)
            .unwrap_or(0)
    }
}

pub(super) struct Compiler {
    functions: Vec<FunctionState>,
    source: Rc<str>,
    // short-circuit jumps of the optional chain being compiled
    chain_jumps: Vec<usize>,
    // the not-iterable message for the pattern about to be compiled, from its initializer
    pattern_callsite: Option<u32>,
}

pub(super) type ModuleImportEntry = (Name, ImportKind, bool, Vec<(ImportBinding, u16)>);
type ModuleBodyDecls = (Vec<(u16, u32)>, Vec<u16>);

pub(super) struct ModuleCode {
    pub(super) code: Rc<Code>,
    pub(super) requested: Vec<(Name, ImportKind, bool)>,
    pub(super) imports: Vec<ModuleImportEntry>,
    pub(super) exports: Vec<(Name, u16)>,
    pub(super) reexports: Vec<(Name, ImportKind, Name, Name)>,
    pub(super) star_exports: Vec<(Name, ImportKind)>,
    pub(super) namespace_exports: Vec<(Name, ImportKind, Name)>,
    pub(super) source_exports: Vec<(Name, ImportKind, Name)>,
    pub(super) hoisted_functions: Vec<(u16, u32)>,
    pub(super) lexical_slots: Vec<u16>,
    pub(super) has_tla: bool,
}

impl ModuleCode {
    pub(super) fn fresh_copy(&self, text: &Rc<str>) -> Self {
        Self {
            code: self.code.fresh_copy(text),
            requested: self.requested.clone(),
            imports: self.imports.clone(),
            exports: self.exports.clone(),
            reexports: self.reexports.clone(),
            star_exports: self.star_exports.clone(),
            namespace_exports: self.namespace_exports.clone(),
            source_exports: self.source_exports.clone(),
            hoisted_functions: self.hoisted_functions.clone(),
            lexical_slots: self.lexical_slots.clone(),
            has_tla: self.has_tla,
        }
    }
}

// one of a direct eval caller's live scopes
pub(super) struct CallerScope {
    pub(super) layout: Rc<Layout>,
    // names earlier evals added past the layout
    pub(super) extra: Vec<Name>,
}

// compiled eval code and what instantiating it declares
pub(super) struct EvalCode {
    pub(super) code: Rc<Code>,
    // the var and function names a sloppy eval declares in its variable environment
    pub(super) declared: Vec<Name>,
    pub(super) functions: Vec<Name>,
    // the names a caller's variable environment grows by, in slot order
    pub(super) grown: Vec<Name>,
}

// where a sloppy eval in a function puts its vars and functions
struct EvalTarget {
    // the caller scope's position in the eval's scopes
    scope: usize,
    // the slots of the names earlier evals and this one added
    added: HashMap<Name, usize>,
    slots: usize,
    grown: Vec<Name>,
}

enum Folded {
    Number(f64),
    Bool(bool),
    String(String),
}

// the literal v8's parser folds an operation on literals into, which its errors then print
fn folded(expression: &Expr) -> Option<Folded> {
    use super::operations::{to_int32_number as int32, to_uint32_number as uint32};
    let number = |expression: &Expr| match folded(expression) {
        Some(Folded::Number(value)) => Some(value),
        _ => None,
    };
    Some(match expression {
        Expr::Number(value) => Folded::Number(*value),
        Expr::Bool(value) => Folded::Bool(*value),
        Expr::String(value) => Folded::String(value.to_string()),
        Expr::Unary {
            operator: UnaryOperator::Not,
            argument,
        } => Folded::Bool(match &**argument {
            Expr::Null => true,
            _ => match folded(argument)? {
                Folded::Number(value) => value == 0.0 || value.is_nan(),
                Folded::Bool(value) => !value,
                Folded::String(value) => value.is_empty(),
            },
        }),
        Expr::Unary { operator, argument } => {
            let value = number(argument)?;
            Folded::Number(match operator {
                UnaryOperator::Negative => -value,
                UnaryOperator::Positive => value,
                UnaryOperator::BitNot => f64::from(!int32(value)),
                _ => return None,
            })
        }
        Expr::Binary {
            operator,
            left,
            right,
        } => match (operator, folded(left)?, folded(right)?) {
            (BinaryOperator::Add, Folded::String(left), Folded::String(right)) => {
                Folded::String(left + &right)
            }
            (operator, Folded::Number(left), Folded::Number(right)) => {
                Folded::Number(match operator {
                    BinaryOperator::Add => left + right,
                    BinaryOperator::Subtract => left - right,
                    BinaryOperator::Multiply => left * right,
                    BinaryOperator::Divide => left / right,
                    BinaryOperator::Remainder => left % right,
                    BinaryOperator::BitAnd => f64::from(int32(left) & int32(right)),
                    BinaryOperator::BitOr => f64::from(int32(left) | int32(right)),
                    BinaryOperator::BitXor => f64::from(int32(left) ^ int32(right)),
                    BinaryOperator::ShiftLeft => f64::from(int32(left) << (uint32(right) & 31)),
                    BinaryOperator::ShiftRight => f64::from(int32(left) >> (uint32(right) & 31)),
                    BinaryOperator::ShiftRightUnsigned => {
                        f64::from(uint32(left) >> (uint32(right) & 31))
                    }
                    _ => return None,
                })
            }
            _ => return None,
        },
        _ => return None,
    })
}

// an expression as v8's call printer shows it in an error (src/ast/prettyprinter.cc)
fn callsite(expression: &Expr) -> String {
    const INTERMEDIATE: &str = "(intermediate value)";
    match folded(expression) {
        Some(Folded::Number(value)) => return super::number_to_string(value),
        Some(Folded::Bool(value)) => return value.to_string(),
        Some(Folded::String(value)) => return format!("\"{value}\""),
        None => {}
    }
    match expression {
        Expr::Identifier(name) => name.to_string(),
        Expr::This => "this".to_string(),
        Expr::Null => "null".to_string(),
        Expr::Template {
            quasis,
            expressions,
        } if expressions.is_empty() => format!("\"{}\"", quasis.concat()),
        Expr::Member {
            object, property, ..
        } => format!("{}.{property}", callsite(object)),
        Expr::Index { object, index, .. } => match &**index {
            Expr::String(key) => format!("{}.{key}", callsite(object)),
            key => format!("{}[{}]", callsite(object), callsite(key)),
        },
        Expr::Call { callee, .. } => callsite(callee),
        Expr::Array(elements) => {
            let elements = elements.iter().map(|element| match element {
                ArrayElement::Hole => String::new(),
                ArrayElement::Item(item) => callsite(item),
                ArrayElement::Spread(item) => format!("(...{})", callsite(item)),
            });
            format!("[{}]", elements.collect::<Vec<_>>().join(","))
        }
        Expr::Object(properties) => format!("{{{}}}", INTERMEDIATE.repeat(properties.len())),
        Expr::Unary { operator, argument } => {
            let token = match operator {
                UnaryOperator::Not => "!",
                UnaryOperator::Negative => "-",
                UnaryOperator::Positive => "+",
                UnaryOperator::BitNot => "~",
                UnaryOperator::TypeOf => "typeof ",
                UnaryOperator::Void => "void ",
                UnaryOperator::Delete => "delete ",
            };
            format!("({token}{})", callsite(argument))
        }
        Expr::Binary {
            operator,
            left,
            right,
        } => {
            let token = match operator {
                BinaryOperator::Add => "+",
                BinaryOperator::Subtract => "-",
                BinaryOperator::Multiply => "*",
                BinaryOperator::Divide => "/",
                BinaryOperator::Remainder => "%",
                BinaryOperator::Exponent => "**",
                BinaryOperator::ShiftLeft => "<<",
                BinaryOperator::ShiftRight => ">>",
                BinaryOperator::ShiftRightUnsigned => ">>>",
                BinaryOperator::BitAnd => "&",
                BinaryOperator::BitOr => "|",
                BinaryOperator::BitXor => "^",
                BinaryOperator::Equal => "==",
                BinaryOperator::NotEqual => "!=",
                BinaryOperator::StrictEqual => "===",
                BinaryOperator::StrictNotEqual => "!==",
                BinaryOperator::Less => "<",
                BinaryOperator::LessEqual => "<=",
                BinaryOperator::Greater => ">",
                BinaryOperator::GreaterEqual => ">=",
                BinaryOperator::InstanceOf => "instanceof",
                BinaryOperator::In => "in",
            };
            format!("({} {token} {})", callsite(left), callsite(right))
        }
        Expr::Logical {
            operator,
            left,
            right,
        } => {
            let token = match operator {
                LogicalOperator::And => "&&",
                LogicalOperator::Or => "||",
                LogicalOperator::Nullish => "??",
            };
            format!("({} {token} {})", callsite(left), callsite(right))
        }
        Expr::Sequence(expressions) => {
            let expressions = expressions.iter().map(callsite).collect::<Vec<_>>();
            format!("({})", expressions.join(" , "))
        }
        Expr::Conditional { .. } => INTERMEDIATE.repeat(3),
        Expr::Assign { target, .. } => match &**target {
            Pattern::Identifier(name) => name.to_string(),
            Pattern::Expression(target) => callsite(target),
            _ => INTERMEDIATE.to_string(),
        },
        _ => INTERMEDIATE.to_string(),
    }
}

fn error(message: impl Into<String>) -> ScriptError {
    ScriptError {
        offset: 0,
        message: message.into(),
        name: "SyntaxError".to_string(),
    }
}

// lexical declarations made directly in a statement list
pub(super) fn lexical_declarations(statements: &[Stmt]) -> Vec<(Name, BindingKind)> {
    let mut output = Vec::new();
    for statement in statements {
        match statement {
            Stmt::Declaration { kind, declarators } if *kind != DeclarationKind::Var => {
                let binding = if *kind == DeclarationKind::Const {
                    BindingKind::Const
                } else {
                    BindingKind::Let
                };
                let mut names = Vec::new();
                for declarator in declarators {
                    bound_names(&declarator.target, &mut names);
                }
                output.extend(names.into_iter().map(|name| (name, binding)));
            }
            Stmt::Class(class) => {
                if let Some(name) = &class.name {
                    output.push((name.clone(), BindingKind::Class));
                }
            }
            _ => {}
        }
    }
    output
}

pub(super) fn block_functions(statements: &[Stmt]) -> Vec<Rc<FunctionNode>> {
    statements
        .iter()
        .filter_map(|statement| match statement {
            Stmt::Function(function) => Some(function.clone()),
            _ => None,
        })
        .collect()
}

fn property_name(key: &PropertyKey) -> Option<&str> {
    match key {
        PropertyKey::Static(name) => Some(name),
        _ => None,
    }
}

fn module_using_kind(body: &[Stmt]) -> Option<bool> {
    let mut found = None;
    for statement in body {
        if let Stmt::Declaration { declarators, .. } = statement {
            for declarator in declarators {
                if let Some(Expr::Disposal(Disposal::Use { asynchronous }, _)) = &declarator.init {
                    found = Some(found.unwrap_or(false) || *asynchronous);
                }
            }
        }
    }
    found
}

impl Compiler {
    pub(super) fn new(source: &str) -> Self {
        Self {
            functions: Vec::new(),
            source: source.into(),
            chain_jumps: Vec::new(),
            pattern_callsite: None,
        }
    }

    fn state(&mut self) -> &mut FunctionState {
        self.functions
            .last_mut()
            .expect("a function is being compiled")
    }

    fn emit(&mut self, op: Op) -> usize {
        self.state().emit(op)
    }

    fn here(&mut self) -> u32 {
        self.state().here()
    }

    fn patch_here(&mut self, at: usize) {
        let here = self.here();
        self.state().patch(at, here);
    }

    fn name(&mut self, name: &str) -> u32 {
        self.state().name(name)
    }

    fn name_js(&mut self, name: &Name) -> u32 {
        self.state().name_js(name)
    }

    // v8's call printer names the iterated expression, and a call by its callee with both ways
    // the call can fail
    fn iterable_callsite(&mut self, expression: &Expr) -> u32 {
        let message = match expression {
            Expr::Call { callee, .. } => format!(
                "{} is not a function or its return value is not iterable",
                callsite(callee)
            ),
            other => format!("{} is not iterable", callsite(other)),
        };
        self.name(&message)
    }

    pub(super) fn compile_script(self, script: &Script) -> Result<Rc<Code>, ScriptError> {
        self.compile_global(script, false)
    }

    // a script that returns its last statement's value when that statement is an expression,
    // as a console shows it
    pub(super) fn compile_console_script(self, script: &Script) -> Result<Rc<Code>, ScriptError> {
        self.compile_global(script, true)
    }

    // eval code over its caller's live scopes, given innermost first: its lexical
    // declarations live in a scope of its own instantiated uninitialized, as do its
    // vars and functions when it is strict; a sloppy one's vars and functions belong
    // to the caller's variable environment, the innermost function scope or else
    // the global
    pub(super) fn compile_eval(
        mut self,
        script: &Script,
        caller: &[CallerScope],
        context: EvalContext,
    ) -> Result<EvalCode, ScriptError> {
        let target = caller
            .iter()
            .position(|scope| matches!(scope.layout.role, ScopeRole::Var | ScopeRole::Param))
            .map(|position| caller.len() - 1 - position);
        let mut state = FunctionState::new(false, target.is_none(), script.strict);
        state.eval_code = true;
        for (position, scope) in caller.iter().rev().enumerate() {
            let layout = &scope.layout;
            let mut info = ScopeInfo::new(ScopeKind::Block, true);
            info.size = (layout.names.len() + scope.extra.len()) as u16;
            info.role = layout.role;
            info.grows = layout.grows;
            if layout.role == ScopeRole::With {
                let object: Name = format!("%with{position}").into();
                info.bindings.insert(
                    object.clone(),
                    Binding {
                        index: 0,
                        kind: BindingKind::Hidden,
                    },
                );
                info.with_object = Some(object);
            }
            // the caller's own temporaries stay its own
            let names = layout.names.iter().zip(layout.kinds.iter().copied());
            for (index, (name, kind)) in names.enumerate() {
                if !name.is_empty() && !name.starts_with('%') {
                    let index = index as u16;
                    info.bindings.insert(name.clone(), Binding { index, kind });
                }
            }
            state.scopes.push(info);
        }
        if !script.strict
            && let Some(scope) = target
        {
            let caller = &caller[caller.len() - 1 - scope];
            let names = caller.layout.names.len();
            let added = caller
                .extra
                .iter()
                .enumerate()
                .filter(|(_, name)| !name.is_empty())
                .map(|(position, name)| (name.clone(), names + position))
                .collect();
            state.eval_target = Some(EvalTarget {
                scope,
                added,
                slots: names + caller.extra.len(),
                grown: Vec::new(),
            });
        }
        self.functions.push(state);
        for _ in 0..4 {
            self.emit(Op::Nop);
        }
        let mut vars = Vec::new();
        collect_var_names(&script.body, &mut vars);
        let functions = block_functions(&script.body);
        let function_names: Vec<Name> = functions
            .iter()
            .map(|function| function.name.clone().expect("declarations are named"))
            .collect();
        let mut declared = Vec::new();
        let scoped = self.declare_script(script, true, &vars, &function_names)?;
        if !script.strict {
            declared = vars.iter().chain(&function_names).cloned().collect();
            if self.state().eval_target.is_some() {
                for name in &declared {
                    self.eval_var_slot(name)?;
                }
            }
        }
        let own = self.state().scopes.len();
        self.state()
            .scopes
            .push(ScopeInfo::new(ScopeKind::Function, true));
        if !scoped.is_empty() {
            self.push_block_scope(&scoped);
        }
        self.initialize_script(script, true, &vars, &functions)?;
        let completion = self.alloc_temp();
        self.state().completion = Some(completion.clone());
        self.clear_completion()?;
        for statement in &script.body {
            self.compile_statement(statement)?;
        }
        if !scoped.is_empty() {
            self.pop_block_scope();
        }
        self.compile_get_name(&completion)?;
        self.emit(Op::Return);
        let mut state = self.functions.pop().expect("eval state");
        state.check_limits()?;
        let grown = state
            .eval_target
            .take()
            .map(|target| target.grown)
            .unwrap_or_default();
        let layout = state.scopes[own].layout();
        let mut code = self.finish(
            state,
            None,
            FunctionKind::Normal,
            false,
            false,
            "",
            0,
            None,
            true,
            Vec::new(),
            None,
        );
        code.layout = layout;
        code.eval_context = context;
        Ok(EvalCode {
            code: Rc::new(code),
            declared,
            functions: function_names,
            grown,
        })
    }

    // the slot a sloppy eval in a function declares a name in, among its caller's
    // variable environment's compiled bindings, earlier evals' or its own new ones
    fn eval_var_slot(&mut self, name: &Name) -> Result<(u16, u16), ScriptError> {
        let state = self.state();
        let target = state.eval_target.as_mut().expect("an eval in a function");
        let scope = &state.scopes[target.scope];
        let index = match scope.bindings.get(name) {
            Some(binding) if binding.kind != BindingKind::Hidden => binding.index as usize,
            _ => match target.added.get(name) {
                Some(index) => *index,
                None => {
                    let index = target.slots + target.grown.len();
                    target.grown.push(name.clone());
                    target.added.insert(name.clone(), index);
                    index
                }
            },
        };
        let index = u16::try_from(index)
            .ok()
            .filter(|index| *index != u16::MAX)
            .ok_or_else(|| error("too many bindings in one scope"))?;
        let depth = state.scopes[target.scope + 1..]
            .iter()
            .filter(|scope| scope.materialized)
            .count() as u16;
        Ok((depth, index))
    }

    // the declarations a script or eval binds before it runs: a sloppy one's vars become
    // globals unless an eval in a function takes them, and the scoped ones it returns
    // live in a scope of its own, with an eval's vars and functions when it is strict
    fn declare_script(
        &mut self,
        script: &Script,
        eval_code: bool,
        vars: &[Name],
        functions: &[Name],
    ) -> Result<Vec<(Name, BindingKind)>, ScriptError> {
        let lexicals = lexical_declarations(&script.body);
        if eval_code && script.strict {
            let mut declarations = lexicals;
            declarations.extend(vars.iter().map(|name| (name.clone(), BindingKind::Var)));
            declarations.extend(
                functions
                    .iter()
                    .map(|name| (name.clone(), BindingKind::Var)),
            );
            return Ok(declarations);
        }
        if !eval_code {
            for (name, _) in &lexicals {
                let index = self.name(name);
                self.emit(Op::DeclareLexical(index));
            }
        }
        if self.state().eval_target.is_none() {
            for name in vars {
                let index = self.name(name);
                self.emit(Op::DeclareGlobal(index));
            }
        }
        if eval_code {
            return Ok(lexicals);
        }
        Ok(Vec::new())
    }

    // a script's or eval's function declarations, initialized before its body runs
    fn initialize_script(
        &mut self,
        script: &Script,
        eval_code: bool,
        vars: &[Name],
        functions: &[Rc<FunctionNode>],
    ) -> Result<(), ScriptError> {
        if eval_code && script.strict {
            // the pushed scope holds the vars uninitialized, so they take undefined
            // before the body runs
            for name in vars {
                self.emit(Op::Undefined);
                self.compile_set_name(name, true)?;
                self.emit(Op::Pop);
            }
        }
        for function in functions {
            self.compile_function_value(function)?;
            let name = function.name.clone().expect("declarations are named");
            if eval_code && script.strict {
                self.compile_set_name(&name, true)?;
                self.emit(Op::Pop);
            } else if self.state().eval_target.is_some() {
                let (depth, index) = self.eval_var_slot(&name)?;
                self.emit(Op::InitLocal { depth, index });
            } else {
                let index = self.name(&name);
                self.emit(Op::InitGlobal(index));
                self.emit(Op::Pop);
            }
        }
        Ok(())
    }

    fn compile_global(
        mut self,
        script: &Script,
        completion: bool,
    ) -> Result<Rc<Code>, ScriptError> {
        self.functions
            .push(FunctionState::new(false, true, script.strict));
        let mut vars = Vec::new();
        collect_var_names(&script.body, &mut vars);
        let functions = block_functions(&script.body);
        let function_names: Vec<Name> = functions
            .iter()
            .map(|function| function.name.clone().expect("declarations are named"))
            .collect();
        self.declare_script(script, false, &vars, &function_names)?;
        // the VM creates this scope for the frame; it holds the script's temporaries
        self.state()
            .scopes
            .push(ScopeInfo::new(ScopeKind::Function, true));
        self.initialize_script(script, false, &vars, &functions)?;
        if completion {
            let slot = self.alloc_temp();
            self.state().completion = Some(slot);
            self.clear_completion()?;
        }
        for statement in &script.body {
            self.compile_statement(statement)?;
        }
        match self.state().completion.clone() {
            Some(slot) => self.compile_get_name(&slot)?,
            None => {
                self.emit(Op::Undefined);
            }
        }
        self.emit(Op::Return);
        let state = self.functions.pop().expect("script state");
        state.check_limits()?;
        let layout = state.scopes[0].layout();
        let mut code = self.finish(
            state,
            None,
            FunctionKind::Normal,
            false,
            false,
            "",
            0,
            None,
            true,
            Vec::new(),
            None,
        );
        code.layout = layout;
        Ok(Rc::new(code))
    }

    pub(super) fn compile_module(mut self, module: &Module) -> Result<ModuleCode, ScriptError> {
        let mut state = FunctionState::new(false, false, true);
        let mut scope = ScopeInfo::new(ScopeKind::Function, true);
        scope.role = ScopeRole::Var;
        state.scopes.push(scope);
        self.functions.push(state);
        for _ in 0..4 {
            self.emit(Op::Nop);
        }
        let mut requested = Vec::new();
        let mut imports = Vec::new();
        let mut exports = Vec::new();
        let mut reexports = Vec::new();
        let mut star_exports = Vec::new();
        let mut namespace_exports = Vec::new();
        let mut statements = Vec::new();
        for item in &module.items {
            match item {
                ModuleItem::Import(import) => {
                    requested.push((
                        import.specifier.clone(),
                        import.kind.clone(),
                        import.deferred,
                    ));
                    let mut bindings = Vec::new();
                    for binding in &import.bindings {
                        let local = match binding {
                            ImportBinding::Named { local, .. }
                            | ImportBinding::Namespace(local)
                            | ImportBinding::Source(local) => local.clone(),
                        };
                        let slot = self.declare(&local, BindingKind::Import);
                        bindings.push((binding.clone(), slot));
                    }
                    imports.push((
                        import.specifier.clone(),
                        import.kind.clone(),
                        import.deferred,
                        bindings,
                    ));
                }
                ModuleItem::Statement(statement) => statements.push(statement.clone()),
                ModuleItem::Export(export) => match export {
                    ExportDeclaration::Declaration(statement) => {
                        let mut names = Vec::new();
                        match statement {
                            Stmt::Declaration { declarators, .. } => {
                                for declarator in declarators {
                                    bound_names(&declarator.target, &mut names);
                                }
                            }
                            Stmt::Function(function) => names.extend(function.name.clone()),
                            Stmt::Class(class) => names.extend(class.name.clone()),
                            _ => {}
                        }
                        for name in names {
                            exports.push((name.clone(), name));
                        }
                        statements.push(statement.clone());
                    }
                    ExportDeclaration::Default { local, statement } => {
                        exports.push(("default".into(), local.clone()));
                        statements.push(statement.clone());
                    }
                    ExportDeclaration::Named {
                        bindings,
                        from,
                        kind,
                    } => match from {
                        Some(from) => {
                            requested.push((from.clone(), kind.clone(), false));
                            for (imported, exported) in bindings {
                                reexports.push((
                                    from.clone(),
                                    kind.clone(),
                                    imported.clone(),
                                    exported.clone(),
                                ));
                            }
                        }
                        None => {
                            for (local, exported) in bindings {
                                exports.push((exported.clone(), local.clone()));
                            }
                        }
                    },
                    ExportDeclaration::All { from, alias, kind } => {
                        requested.push((from.clone(), kind.clone(), false));
                        match alias {
                            Some(alias) => {
                                namespace_exports.push((from.clone(), kind.clone(), alias.clone()))
                            }
                            None => star_exports.push((from.clone(), kind.clone())),
                        }
                    }
                },
            }
        }
        let (hoisted_functions, lexical_slots) = self.declare_module_body(&statements)?;
        let mut export_slots = Vec::new();
        for (exported, local) in exports {
            let slot = match self.state().scopes[0].bindings.get(&local) {
                Some(binding) => binding.index,
                None => return Err(error(format!("module exports undeclared {local}"))),
            };
            export_slots.push((exported, slot));
        }
        if let Some(asynchronous) = module_using_kind(&statements) {
            let using_scope: Name = "%using".into();
            let using_error: Name = "%using_err".into();
            let slot = self.declare(&using_scope, BindingKind::Const);
            self.compile_expression(&Expr::Disposal(
                Disposal::Scope { asynchronous },
                Vec::new(),
            ))?;
            self.emit(Op::InitLocal {
                depth: 0,
                index: slot,
            });
            let end_stmt = |is_err: bool| {
                let mut args = vec![Expr::Identifier(using_scope.clone())];
                if is_err {
                    args.push(Expr::Identifier(using_error.clone()));
                }
                let end = Expr::Disposal(Disposal::End { error: is_err }, args);
                Stmt::Expression(if asynchronous {
                    Expr::Await(Box::new(end))
                } else {
                    end
                })
            };
            let handler = CatchClause {
                param: Some(Pattern::Identifier(using_error.clone())),
                body: vec![end_stmt(true)],
            };
            let finalizer = vec![end_stmt(false)];
            self.compile_try_inner(&statements, Some(&handler), Some(&finalizer), false)?;
        } else {
            for statement in &statements {
                self.compile_statement(statement)?;
            }
        }
        self.emit(Op::Undefined);
        self.emit(Op::Return);
        let state = self.functions.pop().expect("module state");
        state.check_limits()?;
        let code = Rc::new(self.finish(
            state,
            None,
            FunctionKind::Normal,
            true,
            false,
            "",
            0,
            None,
            true,
            Vec::new(),
            None,
        ));
        let has_tla = code.ops.iter().any(|op| matches!(op, Op::Await));
        Ok(ModuleCode {
            code,
            requested,
            imports,
            exports: export_slots,
            reexports,
            star_exports,
            namespace_exports,
            source_exports: Vec::new(),
            hoisted_functions,
            lexical_slots,
            has_tla,
        })
    }

    pub(super) fn compile_function(
        mut self,
        function: &FunctionNode,
    ) -> Result<Rc<Code>, ScriptError> {
        // a Function constructor body sees only the global scope
        self.functions.push(FunctionState::new(false, true, false));
        self.state()
            .scopes
            .push(ScopeInfo::new(ScopeKind::Block, false));
        let code = self.build_function(function)?;
        self.functions.pop();
        Ok(code)
    }

    // a function that sees the names of a paused frame's scopes, given outermost first in slot
    // order, as a closure over that frame's innermost scope does
    pub(super) fn compile_function_within(
        mut self,
        function: &FunctionNode,
        layers: &[Rc<Layout>],
    ) -> Result<Rc<Code>, ScriptError> {
        crate::host::between::pause();
        self.functions.push(FunctionState::new(false, true, false));
        for layout in layers {
            let mut scope = ScopeInfo::new(ScopeKind::Outer, true);
            for (slot, name) in layout.names.iter().enumerate() {
                let name = match name.is_empty() {
                    true => Name::from(format!("%slot{slot}").as_str()),
                    false => name.clone(),
                };
                scope.declare(name, BindingKind::Let);
            }
            self.state().scopes.push(scope);
        }
        let code = self.build_function(function)?;
        self.functions.pop();
        Ok(code)
    }

    #[allow(clippy::too_many_arguments)]
    fn finish(
        &self,
        state: FunctionState,
        source: Option<(usize, usize)>,
        kind: FunctionKind,
        is_async: bool,
        is_generator: bool,
        name: &str,
        length: u32,
        self_scope: Option<Rc<Layout>>,
        simple_params: bool,
        param_slots: Vec<Option<u16>>,
        rest_slot: Option<u16>,
    ) -> Code {
        let empty = || ScopeInfo::new(ScopeKind::Function, true).layout();
        let layout = match state.is_global {
            true => empty(),
            false => state
                .scopes
                .iter()
                .find(|scope| scope.kind == ScopeKind::Function)
                .map_or_else(empty, ScopeInfo::layout),
        };
        let mut ops = state.ops;
        // the prologue reserves four slots that only become real when an arrow needed them
        if ops.len() >= 4 && !state.is_global {
            if let Some(slot) = state.this_slot {
                ops[0] = Op::InitThisSlot(slot);
            }
            if let Some(slot) = state.arguments_slot {
                ops[1] = Op::InitArgumentsSlot(slot);
            }
            if let Some(slot) = state.new_target_slot {
                ops[2] = Op::InitNewTargetSlot(slot);
            }
            if let Some(slot) = state.home_slot {
                ops[3] = Op::InitHomeSlot(slot);
            }
            if let Some(slot) = state.self_slot
                && (state.self_used || state.children.iter().any(|child| !child.captures_nothing))
            {
                ops[4] = Op::InitSelfSlot(slot);
            }
        }
        let object_shapes = state
            .object_shapes
            .into_iter()
            .map(|keys| (keys, std::cell::OnceCell::new()))
            .collect();
        let entry = ops
            .iter()
            .take(4)
            .take_while(|op| matches!(op, Op::Nop))
            .count();
        let mut captures_nothing = !state.is_global && !state.eval_code && self_scope.is_none();
        if captures_nothing {
            let mut nested = 0u16;
            for op in &ops {
                match op {
                    Op::PushScope(_) | Op::PushVarScope(_) => nested += 1,
                    Op::PopScope => nested = nested.saturating_sub(1),
                    Op::GetLocal { depth, .. }
                    | Op::SetLocal { depth, .. }
                    | Op::InitLocal { depth, .. }
                    | Op::UpdateLocal { depth, .. }
                        if *depth > nested =>
                    {
                        captures_nothing = false;
                        break;
                    }
                    Op::Closure(index) if !state.children[*index as usize].captures_nothing => {
                        captures_nothing = false;
                        break;
                    }
                    Op::GetName { .. }
                    | Op::SetName { .. }
                    | Op::ResolveBinding { .. }
                    | Op::ResolveTarget { .. }
                    | Op::PutBinding { .. }
                    | Op::TypeofName { .. }
                    | Op::DeleteName { .. }
                    | Op::CalleeName { .. }
                    | Op::CallEval(_)
                    | Op::CallEvalSpread
                    | Op::TailCallEval(_)
                    | Op::TailCallEvalSpread
                    | Op::SuperCall(_)
                    | Op::SuperCallSpread
                    | Op::Class { .. } => {
                        captures_nothing = false;
                        break;
                    }
                    _ => {}
                }
            }
        }
        let mut uses_home = state.eval_code || state.home_slot.is_some();
        if !uses_home {
            for op in &ops {
                let needs = match op {
                    Op::SuperBase
                    | Op::GetSuper(_)
                    | Op::GetSuperIndex
                    | Op::SetSuper(_)
                    | Op::SetSuperIndex
                    | Op::SuperCall(_)
                    | Op::SuperCallSpread
                    | Op::InitHomeSlot(_)
                    | Op::CallEval(_)
                    | Op::CallEvalSpread
                    | Op::TailCallEval(_)
                    | Op::TailCallEvalSpread => true,
                    Op::Closure(index) => {
                        let child = &state.children[*index as usize];
                        child.kind == FunctionKind::Arrow && child.uses_home
                    }
                    _ => false,
                };
                if needs {
                    uses_home = true;
                    break;
                }
            }
        }
        let mut uses_regs = !state.is_global
            && !state.eval_code
            && !is_async
            && !is_generator
            && self_scope.is_none()
            && simple_params
            && rest_slot.is_none()
            && state.arguments_slot.is_none()
            && state.this_slot.is_none()
            && state.new_target_slot.is_none()
            && state.home_slot.is_none()
            && state.ctor_slot.is_none();
        if uses_regs {
            for op in &ops {
                let forbids = match op {
                    Op::PushScope(_)
                    | Op::PushVarScope(_)
                    | Op::PopScope
                    | Op::CloneScope
                    | Op::Class { .. }
                    | Op::CallEval(_)
                    | Op::CallEvalSpread
                    | Op::TailCallEval(_)
                    | Op::TailCallEvalSpread
                    | Op::GetName { .. }
                    | Op::SetName { .. }
                    | Op::ResolveBinding { .. }
                    | Op::ResolveTarget { .. }
                    | Op::PutBinding { .. }
                    | Op::TypeofName { .. }
                    | Op::DeleteName { .. }
                    | Op::CalleeName { .. }
                    | Op::SuperCall(_)
                    | Op::SuperCallSpread
                    | Op::InitThisSlot(_)
                    | Op::InitArgumentsSlot(_)
                    | Op::InitNewTargetSlot(_)
                    | Op::InitHomeSlot(_) => true,
                    Op::Exit { scopes, .. } if *scopes != 0 => true,
                    Op::Closure(index) => captures_scope_at(&state.children[*index as usize], 0),
                    _ => false,
                };
                if forbids {
                    uses_regs = false;
                    break;
                }
            }
        }
        let registers = if uses_regs {
            layout.names.len() as u16
        } else {
            0
        };
        let linear_params = uses_regs
            && param_slots
                .iter()
                .enumerate()
                .all(|(position, slot)| *slot == Some(position as u16));
        let mut children = state.children;
        if uses_regs {
            for op in &mut ops {
                match *op {
                    Op::GetLocal {
                        depth: 0,
                        index,
                        name,
                    } => *op = Op::GetReg { reg: index, name },
                    Op::GetLocal { depth, index, name } if depth != GLOBAL => {
                        *op = Op::GetLocal {
                            depth: depth - 1,
                            index,
                            name,
                        }
                    }
                    Op::SetLocal {
                        depth: 0,
                        index,
                        name,
                    } => *op = Op::SetReg { reg: index, name },
                    Op::SetLocal { depth, index, name } if depth != GLOBAL => {
                        *op = Op::SetLocal {
                            depth: depth - 1,
                            index,
                            name,
                        }
                    }
                    Op::InitLocal { depth: 0, index } => *op = Op::InitReg(index),
                    Op::InitLocal { depth, index } if depth != GLOBAL => {
                        *op = Op::InitLocal {
                            depth: depth - 1,
                            index,
                        }
                    }
                    Op::UpdateLocal {
                        depth: 0,
                        index,
                        name,
                        increment,
                        prefix,
                    } => {
                        *op = Op::UpdateReg {
                            reg: index,
                            name,
                            increment,
                            prefix,
                        }
                    }
                    Op::UpdateLocal {
                        depth,
                        index,
                        name,
                        increment,
                        prefix,
                    } if depth != GLOBAL => {
                        *op = Op::UpdateLocal {
                            depth: depth - 1,
                            index,
                            name,
                            increment,
                            prefix,
                        }
                    }
                    Op::Uninitialize { index, count } => {
                        *op = Op::UninitRegs { index, count };
                    }
                    Op::InitSelfSlot(slot) => *op = Op::InitSelfReg(slot),
                    _ => {}
                }
            }
            for child in &mut children {
                if !child.captures_nothing {
                    let child_mut = Rc::get_mut(child).expect("compiled child code is unique");
                    shift_captured_depths(child_mut, 0);
                }
            }
        }
        let mut positions = state.positions;
        fuse_ops(&mut ops, entry, &mut positions, &state.names);
        let mut ic_count = 0u32;
        let mut split_cache_count = 0u16;
        for op in &mut ops {
            match op {
                Op::GetProp { ic, .. }
                | Op::GetRegProp { ic, .. }
                | Op::GetLocalProp { ic, .. }
                | Op::GetRegMethod { ic, .. }
                | Op::GetLocalMethod { ic, .. }
                | Op::SetProp { ic, .. }
                | Op::SetPropPop { ic, .. } => {
                    *ic = ic_count;
                    ic_count += 1;
                }
                Op::SplitRegexPop { cache, .. } => {
                    *cache = split_cache_count;
                    split_cache_count = split_cache_count.saturating_add(1);
                }
                _ => {}
            }
        }
        let ics = (0..ic_count)
            .map(|_| super::object::PropIc::default())
            .collect();
        let split_regex_cache = (0..split_cache_count)
            .map(|_| std::cell::OnceCell::new())
            .collect();
        let max_pushes = compute_max_pushes(&ops);
        let max_scope_depth = compute_max_scope_depth(&ops);
        let plain_callable = state.arguments_slot.is_none()
            && self_scope.is_none()
            && !is_generator
            && !is_async
            && !matches!(
                kind,
                FunctionKind::ClassConstructor | FunctionKind::DerivedConstructor
            );
        let fast_call = if !plain_callable {
            0
        } else if uses_regs && linear_params {
            1
        } else if !uses_regs && simple_params {
            2
        } else if !uses_regs {
            3
        } else {
            0
        };
        let fast_construct = match kind {
            FunctionKind::Normal => fast_call == 1,
            FunctionKind::ClassConstructor => uses_regs && linear_params,
            _ => false,
        };
        let strict_or_arrow = state.strict || kind == FunctionKind::Arrow;
        let uses_lexical_this = state.uses_lexical_this;
        Code {
            ops: ops.into(),
            entry,
            max_pushes,
            uses_regs,
            registers,
            linear_params,
            captures_nothing,
            max_scope_depth,
            fast_call,
            fast_construct,
            strict_or_arrow,
            uses_lexical_this,
            uses_home,
            is_script: state.is_global,
            base: std::cell::OnceCell::new(),
            #[cfg(all(
                target_arch = "x86_64",
                any(target_os = "windows", target_os = "linux")
            ))]
            jit_hits: Cell::new(0),
            #[cfg(all(
                target_arch = "x86_64",
                any(target_os = "windows", target_os = "linux")
            ))]
            jit_code: JitSlot::new(),
            names: state.names.into(),
            children,
            classes: state.classes,
            templates: state.templates.into(),
            layout,
            blocks: state.blocks.into(),
            param_slots: param_slots.into(),
            rest_slot,
            kind,
            is_async,
            is_generator,
            strict: state.strict,
            name: name.into(),
            length,
            source: source.map(|(start, end)| (self.source.clone(), start, end)),
            text: self.source.clone(),
            positions: positions.into(),
            breakpoints: Cell::new(0),
            self_scope,
            simple_params,
            reads_arguments: state.arguments_slot.is_some(),
            ctor_slot: state.ctor_slot,
            eval_context: EvalContext::default(),
            ics,
            split_regex_cache,
            object_shapes,
            function_template: std::cell::OnceCell::new(),
            shared_closure: std::cell::RefCell::default(),
        }
    }

    // ---- scopes and names ----

    fn declare(&mut self, name: &Name, kind: BindingKind) -> u16 {
        let state = self.state();
        let scope = state.scopes.last_mut().expect("a scope is open");
        scope.declare(name.clone(), kind)
    }

    fn declare_in_function_scope(&mut self, name: &Name, kind: BindingKind) -> u16 {
        let state = self.state();
        let index = state.function_scope_index();
        state.scopes[index].declare(name.clone(), kind)
    }

    // the body's variable environment when parameter expressions give it a scope
    // of its own: materialized above the parameters, so the bindings the body
    // declares land over them and closures from the parameter list never see them
    fn push_var_environment(&mut self) {
        let mut scope = ScopeInfo::new(ScopeKind::Function, true);
        scope.role = ScopeRole::Var;
        let state = self.state();
        scope.block = state.next_block();
        let layout = scope.layout();
        state.blocks.push(layout);
        state.emit(Op::PushVarScope(scope.block));
        state.runtime_scopes += 1;
        state.scopes.push(scope);
        state.var_target = Some(state.scopes.len() - 1);
    }

    fn push_block_scope(&mut self, declarations: &[(Name, BindingKind)]) -> bool {
        let materialized = !declarations.is_empty();
        let mut scope = ScopeInfo::new(ScopeKind::Block, materialized);
        for (name, kind) in declarations {
            scope.declare(name.clone(), *kind);
        }
        if materialized {
            let state = self.state();
            scope.block = state.next_block();
            state.blocks.push(scope.layout());
            scope.start = state.ops.len();
            scope.level = state.runtime_scopes;
            state.emit(Op::PushScope(scope.block));
            state.runtime_scopes += 1;
        }
        self.state().scopes.push(scope);
        materialized
    }

    fn pop_block_scope(&mut self) {
        let state = self.state();
        let scope = state.scopes.pop().expect("a block scope is open");
        state.overflowed |= scope.overflowed;
        if scope.materialized && state.hoist_block(&scope) {
            state.runtime_scopes -= 1;
        } else if scope.materialized {
            // a block scope can grow after it was opened, as temporaries are added
            state.blocks[scope.block as usize] = scope.layout();
            state.emit(Op::PopScope);
            state.runtime_scopes -= 1;
        }
    }

    // finds a name from the innermost scope outward, across enclosing functions
    fn resolve(&mut self, name: &str) -> Option<(u16, u16, BindingKind)> {
        let mut depth = 0u16;
        for function_index in (0..self.functions.len()).rev() {
            let state = &self.functions[function_index];
            for scope in state.scopes.iter().rev() {
                if let Some(binding) = scope.bindings.get(name).copied() {
                    if binding.kind == BindingKind::SelfName {
                        self.functions[function_index].self_used = true;
                    }
                    return Some((depth, binding.index, binding.kind));
                }
                if scope.materialized {
                    depth += 1;
                }
            }
            if state.is_global {
                return None;
            }
        }
        None
    }

    // whether a direct eval may have shadowed the name: resolving it passes a
    // variable environment an eval can grow before it reaches the binding
    fn shadowable(&self, name: &str) -> bool {
        if name.starts_with('%') {
            return false;
        }
        for state in self.functions.iter().rev() {
            for scope in state.scopes.iter().rev() {
                if scope.bindings.contains_key(name) {
                    return false;
                }
                if scope.grows {
                    return true;
                }
            }
            if state.is_global {
                break;
            }
        }
        false
    }

    // where a name op falls back to when nothing nearer answers
    fn fallback(&mut self, name: &str) -> (u16, u16, BindingKind) {
        self.resolve(name).unwrap_or((GLOBAL, 0, BindingKind::Var))
    }

    // the with objects a name passes on its way out to where it is bound, innermost first
    fn with_objects(&self, name: &str) -> Vec<Name> {
        let mut objects = Vec::new();
        // the compiler's own temporaries are never properties of anything
        if name.starts_with('%') {
            return objects;
        }
        for state in self.functions.iter().rev() {
            for scope in state.scopes.iter().rev() {
                if scope.bindings.contains_key(name) {
                    return objects;
                }
                if let Some(object) = &scope.with_object {
                    objects.push(object.clone());
                }
            }
            if state.is_global {
                break;
            }
        }
        objects
    }

    // for each with object around a name: when the object has the name, emit `found` with
    // the object on the stack and skip to the end; otherwise fall through without it
    fn compile_with_lookups(
        &mut self,
        name: &str,
        objects: &[Name],
        mut found: impl FnMut(&mut Self, u32),
    ) -> Result<Vec<usize>, ScriptError> {
        let index = self.name(name);
        let mut ends = Vec::new();
        for object in objects {
            self.compile_get_name_direct(object)?;
            self.emit(Op::WithHas(index));
            let missing = self.emit(Op::JumpIfFalse(0));
            found(self, index);
            ends.push(self.emit(Op::Jump(0)));
            self.patch_here(missing);
            self.emit(Op::Pop);
        }
        Ok(ends)
    }

    fn compile_get_name(&mut self, name: &Name) -> Result<(), ScriptError> {
        if self.shadowable(name) {
            let (depth, index, _) = self.fallback(name);
            let name = self.name(name);
            self.emit(Op::GetName { name, depth, index });
            return Ok(());
        }
        let objects = self.with_objects(name);
        if objects.is_empty() {
            return self.compile_get_name_direct(name);
        }
        let ends = self.compile_with_lookups(name, &objects, |compiler, index| {
            compiler.emit(Op::WithGet(index));
        })?;
        self.compile_get_name_direct(name)?;
        for end in ends {
            self.patch_here(end);
        }
        Ok(())
    }

    fn compile_get_name_direct(&mut self, name: &Name) -> Result<(), ScriptError> {
        if &**name == "undefined" && self.resolve(name).is_none() {
            self.emit(Op::Undefined);
            return Ok(());
        }
        if &**name == "arguments"
            && self.resolve(name).is_none()
            && let Some((depth, index)) = self.lexical_slot(Lexical::Arguments)
        {
            let name_index = self.name(name);
            self.emit(Op::GetLocal {
                depth,
                index,
                name: name_index,
            });
            return Ok(());
        }
        let name_index = self.name(name);
        match self.resolve(name) {
            Some((depth, index, _)) => {
                self.emit(Op::GetLocal {
                    depth,
                    index,
                    name: name_index,
                });
            }
            None => {
                self.emit(Op::GetGlobal(name_index));
            }
        }
        Ok(())
    }

    // stores the value on top of the stack, leaving it there
    fn compile_set_name(&mut self, name: &Name, initialize: bool) -> Result<(), ScriptError> {
        if !initialize && self.shadowable(name) {
            let (depth, index, kind) = self.fallback(name);
            let name = self.name(name);
            self.emit(Op::SetName {
                name,
                depth,
                index,
                kind,
            });
            return Ok(());
        }
        let objects = if initialize {
            Vec::new()
        } else {
            self.with_objects(name)
        };
        if objects.is_empty() {
            return self.compile_set_name_direct(name, initialize);
        }
        let ends = self.compile_with_lookups(name, &objects, |compiler, index| {
            compiler.emit(Op::Swap);
            compiler.emit(Op::SetProp { name: index, ic: 0 });
        })?;
        self.compile_set_name_direct(name, initialize)?;
        for end in ends {
            self.patch_here(end);
        }
        Ok(())
    }

    fn compile_set_name_direct(
        &mut self,
        name: &Name,
        initialize: bool,
    ) -> Result<(), ScriptError> {
        let name_index = self.name(name);
        match self.resolve(name) {
            Some((depth, index, kind)) => {
                if initialize {
                    self.emit(Op::Dup);
                    self.emit(Op::InitLocal { depth, index });
                } else if matches!(kind, BindingKind::Const | BindingKind::Import)
                    || kind == BindingKind::SelfName && self.state().strict
                {
                    self.emit(Op::ThrowConstAssign(name_index));
                } else if kind == BindingKind::SelfName {
                    // a sloppy write to the name is dropped, leaving the value as the result
                } else {
                    self.emit(Op::SetLocal {
                        depth,
                        index,
                        name: name_index,
                    });
                }
            }
            None => {
                if initialize {
                    self.emit(Op::InitGlobal(name_index));
                } else {
                    self.emit(Op::SetGlobal(name_index));
                }
            }
        }
        Ok(())
    }

    fn clear_completion(&mut self) -> Result<(), ScriptError> {
        if let Some(slot) = self.state().completion.clone() {
            self.emit(Op::Undefined);
            self.compile_set_name(&slot, true)?;
            self.emit(Op::Pop);
        }
        Ok(())
    }

    fn alloc_temp(&mut self) -> Name {
        let name = self.temp_name();
        self.declare_in_function_scope(&name, BindingKind::Hidden);
        name
    }

    fn temp_name(&mut self) -> Name {
        let state = self.state();
        state.temps += 1;
        format!("%temp{}", state.temps).into()
    }

    // ---- hidden lexical state for arrow functions ----

    fn lexical_slot(&mut self, which: Lexical) -> Option<(u16, u16)> {
        // the innermost non-arrow function owns this, arguments, new.target and home
        let owner = (0..self.functions.len())
            .rev()
            .find(|index| !self.functions[*index].is_arrow)?;
        // eval code reads its caller's this and new.target from its own frame, and
        // its caller's arguments binding by name
        if self.functions[owner].is_global
            || self.functions[owner].eval_code && which == Lexical::Arguments
        {
            return None;
        }
        let name: Name = match which {
            Lexical::This => "%this",
            Lexical::Arguments => "%arguments",
            Lexical::NewTarget => "%newtarget",
            Lexical::Home => "%home",
            Lexical::Ctor => "%ctor",
        }
        .into();
        let state = &mut self.functions[owner];
        let scope_index = state.function_scope_index();
        let slot = state.scopes[scope_index].declare(name.clone(), BindingKind::Hidden);
        match which {
            Lexical::This => state.this_slot = Some(slot),
            Lexical::Arguments => state.arguments_slot = Some(slot),
            Lexical::NewTarget => state.new_target_slot = Some(slot),
            Lexical::Home => state.home_slot = Some(slot),
            Lexical::Ctor => state.ctor_slot = Some(slot),
        }
        self.resolve(&name).map(|(depth, index, _)| (depth, index))
    }

    fn in_arrow(&self) -> bool {
        self.functions.last().is_some_and(|state| state.is_arrow)
    }

    fn compile_lexical(&mut self, which: Lexical, direct: Op) {
        if self.in_arrow() {
            if which == Lexical::This
                && let Some(owner) = (0..self.functions.len())
                    .rev()
                    .find(|index| !self.functions[*index].is_arrow)
                && !self.functions[owner].is_global
                && !self.functions[owner].is_derived_constructor
                && !self.functions[owner].eval_code
            {
                // capture immutable this on the arrow closure so the owner can stay register-only
                for func in &mut self.functions[owner + 1..] {
                    func.uses_lexical_this = true;
                }
                self.emit(Op::This);
                return;
            }
            if let Some((depth, index)) = self.lexical_slot(which) {
                let name = self.name("this");
                self.emit(Op::GetLocal { depth, index, name });
                return;
            }
        }
        let top_level_arrow = self.in_arrow();
        if top_level_arrow && which == Lexical::This {
            self.emit(Op::GlobalThis);
            return;
        }
        self.emit(direct);
    }

    // ---- statements ----

    fn declare_module_body(&mut self, body: &[Stmt]) -> Result<ModuleBodyDecls, ScriptError> {
        let mut vars = Vec::new();
        collect_var_names(body, &mut vars);
        let functions = block_functions(body);
        let target = self.state().function_scope_index();
        for name in vars {
            self.state().scopes[target].declare(name, BindingKind::Var);
        }
        let mut lexical_slots = Vec::new();
        for (name, kind) in lexical_declarations(body) {
            let slot = self.declare(&name, kind);
            lexical_slots.push(slot);
        }
        let mut fn_slots = Vec::new();
        for function in &functions {
            let name = function.name.clone().expect("declarations are named");
            let slot = self.declare(&name, BindingKind::Function);
            fn_slots.push(slot);
        }
        let mut hoisted = Vec::new();
        for (function, slot) in functions.into_iter().zip(fn_slots) {
            let code = self.build_function(&function)?;
            let state = self.state();
            let child = state.children.len() as u32;
            state.children.push(code);
            hoisted.push((slot, child));
        }
        Ok((hoisted, lexical_slots))
    }

    fn declare_function_body(&mut self, body: &[Stmt]) -> Result<(), ScriptError> {
        let mut vars = Vec::new();
        collect_var_names(body, &mut vars);
        let functions = block_functions(body);
        let state = self.state();
        match state.var_target {
            // body vars sit in a variable environment of their own over the parameters,
            // and one named like a parameter binding, the arguments object included,
            // starts with its value unless a body function takes the name
            Some(target) => {
                let parameters = state.function_scope_index();
                for name in vars {
                    if state.scopes[target].bindings.contains_key(&name) {
                        continue;
                    }
                    let slot = state.scopes[target].declare(name.clone(), BindingKind::Var);
                    let shadowed = functions
                        .iter()
                        .any(|function| function.name.as_ref() == Some(&name));
                    if let Some(parameter) = state.scopes[parameters].bindings.get(&name).copied()
                        && !shadowed
                    {
                        let name = state.name(&name);
                        state.emit(Op::GetLocal {
                            depth: 1,
                            index: parameter.index,
                            name,
                        });
                        state.emit(Op::InitLocal {
                            depth: 0,
                            index: slot,
                        });
                    }
                }
            }
            None => {
                let target = state.function_scope_index();
                for name in vars {
                    state.scopes[target].declare(name, BindingKind::Var);
                }
            }
        }
        for (name, kind) in lexical_declarations(body) {
            self.declare(&name, kind);
            if let Some((depth, index, _)) = self.resolve(&name) {
                self.emit(Op::Uninitialized);
                self.emit(Op::InitLocal { depth, index });
            }
        }
        for function in &functions {
            let name = function.name.clone().expect("declarations are named");
            self.declare(&name, BindingKind::Function);
        }
        for function in functions {
            self.compile_function_value(&function)?;
            let name = function.name.clone().expect("declarations are named");
            self.compile_set_name(&name, true)?;
            self.emit(Op::Pop);
        }
        Ok(())
    }

    fn compile_statements(&mut self, statements: &[Stmt]) -> Result<(), ScriptError> {
        for statement in statements {
            self.compile_statement(statement)?;
        }
        Ok(())
    }

    fn compile_block(&mut self, body: &[Stmt]) -> Result<(), ScriptError> {
        let mut declarations = lexical_declarations(body);
        let functions = block_functions(body);
        for function in &functions {
            declarations.push((
                function.name.clone().expect("declarations are named"),
                BindingKind::Function,
            ));
        }
        self.push_block_scope(&declarations);
        for function in functions {
            self.compile_function_value(&function)?;
            let name = function.name.clone().expect("declarations are named");
            self.compile_set_name(&name, true)?;
            // sloppy code also gives the function a var binding in the enclosing function
            if !self.state().strict && self.state().eval_target.is_some() {
                let (depth, index) = self.eval_var_slot(&name)?;
                self.emit(Op::Dup);
                self.emit(Op::InitLocal { depth, index });
            } else if !self.state().strict && self.state().is_global {
                let name_index = self.name(&name);
                self.emit(Op::Dup);
                self.emit(Op::SetGlobal(name_index));
                self.emit(Op::Pop);
            } else if !self.state().strict
                && self
                    .state()
                    .scopes
                    .iter()
                    .any(|scope| scope.kind == ScopeKind::Function)
            {
                let function_scope = self
                    .state()
                    .var_target
                    .unwrap_or_else(|| self.state().function_scope_index());
                if !self.state().scopes[function_scope]
                    .bindings
                    .contains_key(&name)
                {
                    self.state().scopes[function_scope].declare(name.clone(), BindingKind::Var);
                }
                let index = self.state().scopes[function_scope].bindings[&name].index;
                let depth = self.state().scopes[function_scope + 1..]
                    .iter()
                    .filter(|scope| scope.materialized)
                    .count() as u16;
                let name_index = self.name(&name);
                self.emit(Op::Dup);
                self.emit(Op::SetLocal {
                    depth,
                    index,
                    name: name_index,
                });
                self.emit(Op::Pop);
            }
            self.emit(Op::Pop);
        }
        self.compile_statements(body)?;
        self.pop_block_scope();
        Ok(())
    }

    fn compile_statement(&mut self, statement: &Stmt) -> Result<(), ScriptError> {
        crate::host::between::pause();
        if let Stmt::Position(offset) = statement {
            let state = self.state();
            let at = state.here();
            // a statement that left no ops, such as a hoisted declaration, gives its place to
            // the next one
            match state.positions.last_mut() {
                Some(last) if last.0 == at => last.1 = *offset as u32,
                _ => state.positions.push((at, *offset as u32)),
            }
            return Ok(());
        }
        let labels = std::mem::take(&mut self.state().pending_labels);
        // these statements complete with undefined unless a statement inside gives a value
        if matches!(
            statement,
            Stmt::If { .. }
                | Stmt::With { .. }
                | Stmt::While { .. }
                | Stmt::DoWhile { .. }
                | Stmt::For { .. }
                | Stmt::ForIn { .. }
                | Stmt::ForOf { .. }
                | Stmt::Switch { .. }
        ) || matches!(
            statement,
            Stmt::Try { finalizer, .. } if !is_using_finalizer(finalizer.as_deref())
        ) {
            self.clear_completion()?;
        }
        match statement {
            Stmt::Empty | Stmt::Function(_) | Stmt::Position(_) => Ok(()),
            Stmt::Debugger => {
                self.emit(Op::Debugger);
                Ok(())
            }
            Stmt::Expression(expression) => {
                self.compile_expression(expression)?;
                if !is_disposal_end_expr(expression)
                    && let Some(slot) = self.state().completion.clone()
                {
                    self.compile_set_name(&slot, true)?;
                }
                self.emit(Op::Pop);
                Ok(())
            }
            Stmt::Block(body) => {
                if labels.is_empty() {
                    return self.compile_block(body);
                }
                self.push_target(labels, TargetKind::Block);
                self.compile_block(body)?;
                self.pop_target(None);
                Ok(())
            }
            Stmt::Declaration { kind, declarators } => {
                for declarator in declarators {
                    match &declarator.init {
                        Some(init) => {
                            if *kind == DeclarationKind::Var
                                && let Pattern::Identifier(name) = &declarator.target
                                && (self.shadowable(name) || !self.with_objects(name).is_empty())
                            {
                                let (depth, index, binding_kind) = self.fallback(name);
                                let name_idx = self.name(name);
                                self.emit(Op::ResolveTarget {
                                    name: name_idx,
                                    depth,
                                    index,
                                });
                                self.compile_named_expression(init, &declarator.target)?;
                                self.emit(Op::PutBinding {
                                    name: name_idx,
                                    depth,
                                    index,
                                    kind: binding_kind,
                                });
                                self.emit(Op::Pop);
                                continue;
                            }
                            self.compile_named_expression(init, &declarator.target)?;
                            // v8 finds the source of a destructured initializer only when the
                            // error's position is where it starts, as with a name or a literal
                            let starts = matches!(
                                init,
                                Expr::Identifier(_)
                                    | Expr::This
                                    | Expr::Null
                                    | Expr::Array(_)
                                    | Expr::Object(_)
                            ) || folded(init).is_some();
                            self.pattern_callsite = starts.then(|| self.iterable_callsite(init));
                            self.compile_binding(&declarator.target, *kind)?;
                        }
                        None if *kind == DeclarationKind::Let => {
                            self.emit(Op::Undefined);
                            self.compile_binding(&declarator.target, *kind)?;
                        }
                        None => {}
                    }
                }
                Ok(())
            }
            Stmt::Class(class) => {
                self.compile_class(class, None)?;
                let name = class.name.clone().expect("declarations are named");
                self.compile_set_name(&name, true)?;
                self.emit(Op::Pop);
                Ok(())
            }
            Stmt::If {
                test,
                consequent,
                alternate,
            } => {
                self.compile_expression(test)?;
                let skip = self.emit(Op::JumpIfFalse(0));
                self.compile_statement(consequent)?;
                match alternate {
                    Some(alternate) => {
                        let end = self.emit(Op::Jump(0));
                        self.patch_here(skip);
                        self.compile_statement(alternate)?;
                        self.patch_here(end);
                    }
                    None => self.patch_here(skip),
                }
                Ok(())
            }
            Stmt::With { object, body } => {
                // the object sits in the one slot of a scope that names inside the body
                // consult first, and that a direct eval inside finds on the chain
                self.compile_expression(object)?;
                self.emit(Op::RequireCoercible);
                let temp = self.temp_name();
                self.push_block_scope(&[(temp.clone(), BindingKind::Hidden)]);
                if let Some(scope) = self.state().scopes.last_mut() {
                    scope.role = ScopeRole::With;
                    scope.with_object = Some(temp.clone());
                }
                self.compile_set_name(&temp, true)?;
                self.emit(Op::Pop);
                self.compile_statement(body)?;
                self.pop_block_scope();
                Ok(())
            }
            Stmt::While { test, body } => {
                self.push_target(labels, TargetKind::Loop);
                let start = self.here();
                self.compile_expression(test)?;
                let exit = self.emit(Op::JumpIfFalse(0));
                self.compile_statement(body)?;
                self.emit(Op::Jump(start));
                self.patch_here(exit);
                self.pop_target(Some(start));
                Ok(())
            }
            Stmt::DoWhile { body, test } => {
                self.push_target(labels, TargetKind::Loop);
                let start = self.here();
                self.compile_statement(body)?;
                let continue_at = self.here();
                self.compile_expression(test)?;
                self.emit(Op::JumpIfTrue(start));
                self.pop_target(Some(continue_at));
                Ok(())
            }
            Stmt::For {
                init,
                test,
                update,
                body,
            } => self.compile_for(labels, init, test, update, body),
            Stmt::ForIn { left, right, body } => self.compile_for_in(labels, left, right, body),
            Stmt::ForOf {
                left,
                right,
                body,
                is_await,
            } => self.compile_for_of(labels, left, right, body, *is_await),
            Stmt::Switch {
                discriminant,
                cases,
            } => self.compile_switch(labels, discriminant, cases),
            Stmt::Break(label) => self.compile_exit(label.as_ref(), false),
            Stmt::Continue(label) => self.compile_exit(label.as_ref(), true),
            Stmt::Labeled { label, body } => {
                let mut labels = labels;
                labels.push(label.clone());
                match body.as_ref() {
                    Stmt::For { .. }
                    | Stmt::ForIn { .. }
                    | Stmt::ForOf { .. }
                    | Stmt::While { .. }
                    | Stmt::DoWhile { .. }
                    | Stmt::Switch { .. }
                    | Stmt::Labeled { .. } => {
                        self.state().pending_labels = labels;
                        self.compile_statement(body)
                    }
                    _ => {
                        self.push_target(labels, TargetKind::Block);
                        self.compile_statement(body)?;
                        self.pop_target(None);
                        Ok(())
                    }
                }
            }
            Stmt::Return(argument) => {
                let tail = self.state().tail_eligible
                    && self.state().handler_depth == 0
                    && self
                        .state()
                        .targets
                        .iter()
                        .all(|t| t.iterator != Some(true));
                match argument {
                    Some(argument) if tail => self.compile_tail_expression(argument)?,
                    Some(argument) => self.compile_expression(argument)?,
                    None => {
                        self.emit(Op::Undefined);
                    }
                }
                if self.state().async_generator && argument.is_some() {
                    self.emit(Op::Await);
                }
                self.emit(Op::Return);
                Ok(())
            }
            Stmt::Throw(argument) => {
                self.compile_expression(argument)?;
                self.emit(Op::Throw);
                Ok(())
            }
            Stmt::Try {
                block,
                handler,
                finalizer,
            } => self.compile_try(block, handler.as_ref(), finalizer.as_deref()),
        }
    }

    fn push_target(&mut self, labels: Vec<Name>, kind: TargetKind) {
        let state = self.state();
        let handlers = state.handler_depth;
        let scopes = state.runtime_scopes;
        state.targets.push(LoopTarget {
            labels,
            kind,
            breaks: Vec::new(),
            continues: Vec::new(),
            handlers,
            scopes,
            iterator: None,
            outward: Vec::new(),
        });
    }

    fn mark_iterator(&mut self, close: bool) {
        if let Some(target) = self.state().targets.last_mut() {
            target.iterator = Some(close);
        }
    }

    fn pop_target(&mut self, continue_at: Option<u32>) {
        let target = self.state().targets.pop().expect("a target is open");
        let here = self.here();
        for at in target.breaks {
            self.state().patch(at, here);
        }
        if let Some(continue_at) = continue_at {
            for at in target.continues {
                self.state().patch(at, continue_at);
            }
        }
    }

    fn compile_exit(&mut self, label: Option<&Name>, is_continue: bool) -> Result<(), ScriptError> {
        let state = self.state();
        let position = state.targets.iter().rposition(|target| match label {
            Some(label) => {
                target.labels.contains(label) && (!is_continue || target.kind == TargetKind::Loop)
            }
            None if is_continue => target.kind == TargetKind::Loop,
            None => target.kind != TargetKind::Block,
        });
        let Some(position) = position else {
            return Err(error(match label {
                Some(label) => format!("undefined label {label}"),
                None if is_continue => "continue outside a loop".to_string(),
                None => "break outside a loop or switch".to_string(),
            }));
        };
        // a loop in between whose iterator is on the stack is left first, at a landing that
        // closes it and goes on outward, after any finally blocks on the way have run
        if let Some(between) = (position + 1..state.targets.len())
            .rev()
            .find(|&inner| state.targets[inner].iterator.is_some())
        {
            let inner = &state.targets[between];
            let (handlers, scopes) = (inner.handlers, inner.scopes);
            let at = state.emit(Op::Exit {
                target: 0,
                handlers,
                scopes,
            });
            state.targets[between]
                .outward
                .push((at, label.cloned(), is_continue));
            return Ok(());
        }
        let target = &state.targets[position];
        let handlers = target.handlers;
        let scopes = target.scopes;
        let at = state.emit(Op::Exit {
            target: 0,
            handlers,
            scopes,
        });
        let target = &mut state.targets[position];
        if is_continue {
            target.continues.push(at);
        } else {
            target.breaks.push(at);
        }
        Ok(())
    }

    fn compile_for(
        &mut self,
        labels: Vec<Name>,
        init: &Option<ForInit>,
        test: &Option<Expr>,
        update: &Option<Expr>,
        body: &Stmt,
    ) -> Result<(), ScriptError> {
        let mut lexical = false;
        // a function made in the head keeps the first copy of the bindings too
        let head = self.here();
        match init {
            Some(ForInit::Declaration { kind, declarators }) if *kind != DeclarationKind::Var => {
                let binding = if *kind == DeclarationKind::Const {
                    BindingKind::Const
                } else {
                    BindingKind::Let
                };
                let mut names = Vec::new();
                for declarator in declarators {
                    bound_names(&declarator.target, &mut names);
                }
                let declarations: Vec<_> = names.into_iter().map(|name| (name, binding)).collect();
                lexical = self.push_block_scope(&declarations);
                self.compile_statement(&Stmt::Declaration {
                    kind: *kind,
                    declarators: declarators.clone(),
                })?;
            }
            Some(ForInit::Declaration { kind, declarators }) => {
                self.compile_statement(&Stmt::Declaration {
                    kind: *kind,
                    declarators: declarators.clone(),
                })?;
            }
            Some(ForInit::Expression(expression)) => {
                self.compile_expression(expression)?;
                self.emit(Op::Pop);
            }
            None => {}
        }
        self.push_target(labels, TargetKind::Loop);
        // the first iteration runs in its own copy so closures in the initializer stay isolated
        let init_clone = lexical.then(|| self.emit(Op::CloneScope));
        let start = self.here();
        let exit = match test {
            Some(test) => {
                self.compile_expression(test)?;
                Some(self.emit(Op::JumpIfFalse(0)))
            }
            None => None,
        };
        self.compile_statement(body)?;
        let continue_at = self.here();
        // each iteration gets its own copy of the loop bindings, so closures keep their value
        let clone = lexical.then(|| self.emit(Op::CloneScope));
        if let Some(update) = update {
            self.compile_expression(update)?;
            self.emit(Op::Pop);
        }
        // the copy only shows to a function made in the loop or code a direct eval runs there,
        // so a loop with neither keeps one scope and spares a copy per iteration
        if let Some(clone) = clone {
            let state = self.state();
            let mut captures = false;
            let mut scan_nested = 0u16;
            // skip the loop's own PushScope at head so nested depth starts at 0 for loop bindings
            for op in &state.ops[head as usize + 1..] {
                match op {
                    Op::PushScope(_) | Op::PushVarScope(_) => scan_nested += 1,
                    Op::PopScope => scan_nested = scan_nested.saturating_sub(1),
                    Op::Closure(index) => {
                        if captures_scope_at(&state.children[*index as usize], scan_nested) {
                            captures = true;
                            break;
                        }
                    }
                    Op::Class { .. }
                    | Op::CallEval(_)
                    | Op::CallEvalSpread
                    | Op::TailCallEval(_)
                    | Op::TailCallEvalSpread => {
                        captures = true;
                        break;
                    }
                    _ => {}
                }
            }
            if !captures {
                state.ops[clone] = Op::Nop;
                if let Some(init_clone) = init_clone {
                    state.ops[init_clone] = Op::Nop;
                }
            }
        }
        self.emit(Op::Jump(start));
        if let Some(exit) = exit {
            self.patch_here(exit);
        }
        self.pop_target(Some(continue_at));
        if lexical {
            self.pop_block_scope();
        }
        Ok(())
    }

    // binds the value on top of the stack to a for-in or for-of head, consuming it
    fn compile_for_head_binding(&mut self, left: &ForHead) -> Result<bool, ScriptError> {
        match left {
            ForHead::Declaration { kind, target } if *kind != DeclarationKind::Var => {
                let binding = if *kind == DeclarationKind::Const {
                    BindingKind::Const
                } else {
                    BindingKind::Let
                };
                let mut names = Vec::new();
                bound_names(target, &mut names);
                let declarations: Vec<_> = names.into_iter().map(|name| (name, binding)).collect();
                let pushed = self.push_block_scope(&declarations);
                self.compile_binding(target, *kind)?;
                Ok(pushed)
            }
            ForHead::Declaration { kind, target } => {
                self.compile_binding(target, *kind)?;
                Ok(false)
            }
            ForHead::Target(target) => {
                self.compile_assign_pattern(target)?;
                Ok(false)
            }
        }
    }

    fn for_head_tdz(left: &ForHead) -> Vec<(Name, BindingKind)> {
        let ForHead::Declaration { kind, target } = left else {
            return Vec::new();
        };
        if *kind == DeclarationKind::Var {
            return Vec::new();
        }
        let binding = if *kind == DeclarationKind::Const {
            BindingKind::Const
        } else {
            BindingKind::Let
        };
        let mut names = Vec::new();
        bound_names(target, &mut names);
        names.into_iter().map(|name| (name, binding)).collect()
    }

    fn compile_for_in(
        &mut self,
        labels: Vec<Name>,
        left: &ForHead,
        right: &Expr,
        body: &Stmt,
    ) -> Result<(), ScriptError> {
        let tdz = Self::for_head_tdz(left);
        let tdz_pushed = !tdz.is_empty() && self.push_block_scope(&tdz);
        self.compile_expression(right)?;
        if tdz_pushed {
            self.pop_block_scope();
        }
        self.emit(Op::ForInPrepare);
        self.push_target(labels, TargetKind::Loop);
        self.mark_iterator(false);
        // the key iterator stays on the stack under every iteration
        let start = self.here();
        let exit = self.emit(Op::ForInNext(0));
        // a continue lands at the loop head, outside the per-iteration scope
        let pushed = self.compile_for_head_binding(left)?;
        self.compile_statement(body)?;
        if pushed {
            self.pop_block_scope();
        }
        self.emit(Op::Jump(start));
        self.patch_here(exit);
        self.close_loop_with_iterator(start, false)
    }

    fn close_loop_with_iterator(
        &mut self,
        continue_at: u32,
        close: bool,
    ) -> Result<(), ScriptError> {
        // breaks land after the iterator is popped; they close it first when it is a real iterator
        let target = self.state().targets.pop().expect("loop target");
        let normal_exit = self.emit(Op::Jump(0));
        let break_landing = self.here();
        if close {
            self.emit(Op::PopHandler);
            self.emit(Op::IterClose);
        } else {
            self.emit(Op::Pop);
        }
        let end = self.emit(Op::Jump(0));
        let done_landing = self.here();
        self.state().patch(normal_exit, done_landing);
        self.emit(Op::Pop);
        self.patch_here(end);
        for at in target.breaks {
            self.state().patch(at, break_landing);
        }
        for at in target.continues {
            self.state().patch(at, continue_at);
        }
        if !target.outward.is_empty() {
            let skip_outward = self.emit(Op::Jump(0));
            for (at, label, is_continue) in target.outward {
                self.patch_here(at);
                if close {
                    self.emit(Op::PopHandler);
                    self.emit(Op::IterClose);
                } else {
                    self.emit(Op::Pop);
                }
                self.compile_exit(label.as_ref(), is_continue)?;
            }
            self.patch_here(skip_outward);
        }
        Ok(())
    }

    fn compile_for_of(
        &mut self,
        labels: Vec<Name>,
        left: &ForHead,
        right: &Expr,
        body: &Stmt,
        is_await: bool,
    ) -> Result<(), ScriptError> {
        let mut tdz = Self::for_head_tdz(left);
        if let ForHead::Declaration {
            target: Pattern::Identifier(name),
            ..
        } = left
            && &**name == "%usingvalue"
            && let Stmt::Block(stmts) = body
            && let Some(Stmt::Try { block, .. }) = stmts.get(1)
            && let Some(Stmt::Declaration { declarators, .. }) = block.first()
        {
            for declarator in declarators {
                let mut names = Vec::new();
                bound_names(&declarator.target, &mut names);
                for bound in names {
                    tdz.push((bound, BindingKind::Const));
                }
            }
        }
        let tdz_pushed = !tdz.is_empty() && self.push_block_scope(&tdz);
        self.compile_expression(right)?;
        if tdz_pushed {
            self.pop_block_scope();
        }
        let op = if is_await {
            Op::GetAsyncIterator
        } else {
            Op::GetIterator(Some(self.iterable_callsite(right)))
        };
        self.emit(op);
        let item_temp = self.alloc_temp();
        self.push_target(labels, TargetKind::Loop);
        self.mark_iterator(true);
        // breaks and continues from the body unwind down to the active iterator close handler
        if let Some(target) = self.state().targets.last_mut() {
            target.handlers += 1;
        }
        let start = self.here();
        let exit = if is_await {
            self.emit(Op::AsyncIterNext);
            self.emit(Op::Await);
            self.emit(Op::IterResultUnpack(0))
        } else {
            self.emit(Op::IterStep(0))
        };
        self.compile_set_name(&item_temp, true)?;
        self.emit(Op::Pop);
        // a throw or return from head binding or body closes the iterator
        let handler = self.emit(Op::PushHandler {
            catch: NO_TARGET,
            finally: 0,
        });
        self.state().handler_depth += 1;
        self.compile_get_name(&item_temp)?;
        let pushed = self.compile_for_head_binding(left)?;
        self.compile_statement(body)?;
        if pushed {
            self.pop_block_scope();
        }
        // a continue lands after the per-iteration scope is popped, then pops the close handler
        let continue_at = self.here();
        self.emit(Op::PopHandler);
        self.state().handler_depth -= 1;
        self.emit(Op::Jump(start));
        // finally: reached on throw or return with the iterator on top of the stack
        self.patch_here(handler);
        self.emit(Op::IterClosePending);
        self.emit(Op::EndFinally);
        self.patch_here(exit);
        self.close_loop_with_iterator(continue_at, true)
    }

    fn compile_switch(
        &mut self,
        labels: Vec<Name>,
        discriminant: &Expr,
        cases: &[SwitchCase],
    ) -> Result<(), ScriptError> {
        self.compile_expression(discriminant)?;
        let mut declarations = Vec::new();
        let mut functions = Vec::new();
        for case in cases {
            declarations.extend(lexical_declarations(&case.body));
            functions.extend(block_functions(&case.body));
        }
        for function in &functions {
            declarations.push((function.name.clone().expect("named"), BindingKind::Function));
        }
        let temp = self.alloc_temp();
        self.compile_set_name(&temp, true)?;
        self.emit(Op::Pop);
        self.push_block_scope(&declarations);
        for function in functions {
            self.compile_function_value(&function)?;
            let name = function.name.clone().expect("named");
            self.compile_set_name(&name, true)?;
            self.emit(Op::Pop);
        }
        self.push_target(labels, TargetKind::Switch);
        let mut jumps = Vec::new();
        let mut default_case = None;
        for (position, case) in cases.iter().enumerate() {
            match &case.test {
                Some(test) => {
                    self.compile_get_name(&temp)?;
                    self.compile_expression(test)?;
                    self.emit(Op::Binary(BinaryOperator::StrictEqual));
                    jumps.push((position, self.emit(Op::JumpIfTrue(0))));
                }
                None => default_case = Some(position),
            }
        }
        let to_default = self.emit(Op::Jump(0));
        let mut starts = vec![0u32; cases.len()];
        for (position, case) in cases.iter().enumerate() {
            starts[position] = self.here();
            self.compile_statements(&case.body)?;
        }
        let end = self.here();
        for (position, at) in jumps {
            self.state().patch(at, starts[position]);
        }
        let default_target = default_case.map(|position| starts[position]).unwrap_or(end);
        self.state().patch(to_default, default_target);
        self.pop_target(None);
        self.pop_block_scope();
        Ok(())
    }

    fn compile_try(
        &mut self,
        block: &[Stmt],
        handler: Option<&CatchClause>,
        finalizer: Option<&[Stmt]>,
    ) -> Result<(), ScriptError> {
        self.compile_try_inner(block, handler, finalizer, true)
    }

    fn compile_try_inner(
        &mut self,
        block: &[Stmt],
        handler: Option<&CatchClause>,
        finalizer: Option<&[Stmt]>,
        block_scoped: bool,
    ) -> Result<(), ScriptError> {
        let finally_handler = if finalizer.is_some() {
            let at = self.emit(Op::PushHandler {
                catch: NO_TARGET,
                finally: 0,
            });
            self.state().handler_depth += 1;
            Some(at)
        } else {
            None
        };
        if let Some(handler) = handler {
            let catch_handler = self.emit(Op::PushHandler {
                catch: NO_TARGET - 1,
                finally: NO_TARGET,
            });
            self.state().handler_depth += 1;
            if block_scoped {
                self.compile_block(block)?;
            } else {
                self.compile_statements(block)?;
            }
            self.emit(Op::PopHandler);
            self.state().handler_depth -= 1;
            let skip = self.emit(Op::Jump(0));
            self.patch_here(catch_handler);
            // the thrown value is on the stack
            match &handler.param {
                Some(param) => {
                    let mut names = Vec::new();
                    bound_names(param, &mut names);
                    let declarations: Vec<_> = names
                        .into_iter()
                        .map(|name| (name, BindingKind::Let))
                        .collect();
                    self.push_block_scope(&declarations);
                    if let Some(scope) = self.state().scopes.last_mut() {
                        scope.role = ScopeRole::Catch;
                    }
                    self.compile_binding(param, DeclarationKind::Let)?;
                    self.compile_block(&handler.body)?;
                    self.pop_block_scope();
                }
                None => {
                    self.emit(Op::Pop);
                    self.compile_block(&handler.body)?;
                }
            }
            self.patch_here(skip);
        } else if block_scoped {
            self.compile_block(block)?;
        } else {
            self.compile_statements(block)?;
        }
        if let (Some(at), Some(finalizer)) = (finally_handler, finalizer) {
            self.emit(Op::PopHandler);
            self.state().handler_depth -= 1;
            self.emit(Op::CompletionNormal);
            self.patch_here(at);
            // a finally block that completes normally keeps the value the try gave; an abrupt
            // exit from finally uses the finally block's own completion (starting at undefined)
            let synthetic_using = is_using_finalizer(Some(finalizer));
            let kept = match (!synthetic_using)
                .then(|| self.state().completion.clone())
                .flatten()
            {
                Some(slot) => {
                    let kept = self.alloc_temp();
                    self.compile_get_name(&slot)?;
                    self.compile_set_name(&kept, true)?;
                    self.emit(Op::Pop);
                    self.clear_completion()?;
                    Some((slot, kept))
                }
                None => None,
            };
            self.compile_block(finalizer)?;
            if let Some((slot, kept)) = kept {
                self.compile_get_name(&kept)?;
                self.compile_set_name(&slot, true)?;
                self.emit(Op::Pop);
            }
            self.emit(Op::EndFinally);
        }
        Ok(())
    }

    // ---- bindings and destructuring ----

    // binds the value on top of the stack to a declaration target, consuming it
    fn compile_binding(
        &mut self,
        pattern: &Pattern,
        kind: DeclarationKind,
    ) -> Result<(), ScriptError> {
        self.compile_pattern(pattern, Some(kind))
    }

    fn compile_assign_pattern(&mut self, pattern: &Pattern) -> Result<(), ScriptError> {
        self.compile_pattern(pattern, None)
    }

    fn compile_pattern(
        &mut self,
        pattern: &Pattern,
        declaration: Option<DeclarationKind>,
    ) -> Result<(), ScriptError> {
        let callsite = self.pattern_callsite.take();
        match pattern {
            Pattern::Identifier(name) => {
                if declaration == Some(DeclarationKind::Const) && self.resolve(name).is_none() {
                    let index = self.name(name);
                    self.emit(Op::InitGlobalConst(index));
                    self.emit(Op::Pop);
                    return Ok(());
                }
                let initialize = matches!(
                    declaration,
                    Some(DeclarationKind::Let | DeclarationKind::Const)
                );
                self.compile_set_name(name, initialize)?;
                self.emit(Op::Pop);
            }
            Pattern::Expression(target) => {
                // [value] -> evaluate the target reference, then store
                match target.as_ref() {
                    Expr::Member {
                        object, property, ..
                    } => {
                        self.compile_expression(object)?;
                        self.emit(Op::Swap);
                        let name = self.name(property);
                        self.emit(Op::SetProp { name, ic: 0 });
                    }
                    Expr::Index { object, index, .. } => {
                        self.compile_expression(object)?;
                        self.compile_expression(index)?;
                        self.emit(Op::ToIndexKey);
                        self.emit(Op::RotateUp3);
                        self.emit(Op::SetIndex);
                    }
                    Expr::PrivateMember { object, name, .. } => {
                        self.compile_expression(object)?;
                        self.compile_private_key(name)?;
                        self.emit(Op::RotateUp3);
                        self.emit(Op::SetPrivate);
                    }
                    Expr::Identifier(name) => {
                        self.compile_set_name(name, false)?;
                    }
                    Expr::SuperMember(PropertyKey::Static(name)) => {
                        self.compile_lexical(Lexical::This, Op::This);
                        self.compile_super_home();
                        self.emit(Op::SuperBase);
                        self.emit(Op::RotateUp3);
                        let name = self.name(name);
                        self.emit(Op::SetSuper(name));
                    }
                    Expr::SuperMember(PropertyKey::Computed(key)) => {
                        self.compile_lexical(Lexical::This, Op::This);
                        self.compile_expression(key)?;
                        self.compile_super_home();
                        self.emit(Op::SuperBase);
                        self.emit(Op::Swap);
                        self.emit(Op::RotateUp4);
                        self.emit(Op::SetSuperIndex);
                    }
                    _ => return Err(error("invalid assignment target")),
                }
                self.emit(Op::Pop);
            }
            Pattern::Default { target, default } => {
                let skip = self.emit(Op::JumpIfNotUndefined(0));
                self.emit(Op::Pop);
                self.compile_named_expression(default, target)?;
                self.patch_here(skip);
                self.compile_pattern(target, declaration)?;
            }
            Pattern::Object { properties, rest } => {
                // destructuring a nullish value throws even with no properties
                self.emit(Op::RequireCoercible);
                // the source object sits in a temporary so each property reads from it
                let source = self.alloc_temp();
                self.compile_set_name(&source, true)?;
                self.emit(Op::Pop);
                let keys = if rest.is_some() {
                    let keys = self.alloc_temp();
                    self.emit(Op::NewArray);
                    self.compile_set_name(&keys, true)?;
                    self.emit(Op::Pop);
                    Some(keys)
                } else {
                    None
                };
                for (key, value) in properties {
                    self.compile_get_name(&source)?;
                    match key {
                        PropertyKey::Static(name) => {
                            if let Some(keys) = &keys {
                                self.compile_get_name(keys)?;
                                let index = self.name(name);
                                self.emit(Op::String(index));
                                self.emit(Op::ArrayPush);
                                self.emit(Op::Pop);
                            }
                            let prepared = self.prepare_pattern_target(value, declaration)?;
                            let name = self.name(name);
                            self.emit(Op::GetProp { name, ic: 0 });
                            match prepared {
                                Some(prepared) => self.compile_prepared_store(value, prepared)?,
                                None => self.compile_pattern(value, declaration)?,
                            }
                        }
                        PropertyKey::Computed(expression) => {
                            self.compile_expression(expression)?;
                            self.emit(Op::ToPropertyKey);
                            if let Some(keys) = &keys {
                                self.emit(Op::Dup);
                                self.compile_get_name(keys)?;
                                self.emit(Op::Swap);
                                self.emit(Op::ArrayPush);
                                self.emit(Op::Pop);
                            }
                            let prepared = self.prepare_pattern_target(value, declaration)?;
                            self.emit(Op::GetIndex);
                            match prepared {
                                Some(prepared) => self.compile_prepared_store(value, prepared)?,
                                None => self.compile_pattern(value, declaration)?,
                            }
                        }
                        PropertyKey::Private(_) => return Err(error("invalid pattern key")),
                    }
                }
                if let (Some(rest), Some(keys)) = (rest, keys) {
                    let prepared = self.prepare_pattern_target(rest, declaration)?;
                    self.compile_get_name(&source)?;
                    self.compile_get_name(&keys)?;
                    self.emit(Op::CopyRest);
                    match prepared {
                        Some(prepared) => self.compile_prepared_store(rest, prepared)?,
                        None => self.compile_pattern(rest, declaration)?,
                    }
                }
            }
            Pattern::Array { elements, rest } => {
                self.emit(Op::GetIterator(callsite));
                let handler = self.emit(Op::PushHandler {
                    catch: NO_TARGET,
                    finally: 0,
                });
                self.state().handler_depth += 1;
                for element in elements {
                    match element {
                        Some(element) => {
                            let prepared = self.prepare_pattern_target(element, declaration)?;
                            self.emit(Op::IterValue);
                            match prepared {
                                Some(prepared) => self.compile_prepared_store(element, prepared)?,
                                None => self.compile_pattern(element, declaration)?,
                            }
                        }
                        None => {
                            self.emit(Op::IterValue);
                            self.emit(Op::Pop);
                        }
                    }
                }
                if let Some(rest) = rest {
                    let prepared = self.prepare_pattern_target(rest, declaration)?;
                    self.emit(Op::IterRest);
                    match prepared {
                        Some(prepared) => self.compile_prepared_store(rest, prepared)?,
                        None => self.compile_pattern(rest, declaration)?,
                    }
                }
                self.emit(Op::PopHandler);
                self.state().handler_depth -= 1;
                self.emit(Op::IterClose);
                let done = self.emit(Op::Jump(0));
                self.patch_here(handler);
                self.emit(Op::IterClosePending);
                self.emit(Op::EndFinally);
                self.patch_here(done);
            }
        }
        Ok(())
    }

    fn prepare_pattern_target(
        &mut self,
        pattern: &Pattern,
        declaration: Option<DeclarationKind>,
    ) -> Result<Option<PreparedTarget>, ScriptError> {
        let inner = match pattern {
            Pattern::Default { target, .. } => target.as_ref(),
            other => other,
        };
        match inner {
            Pattern::Identifier(name)
                if matches!(declaration, None | Some(DeclarationKind::Var))
                    && (self.shadowable(name)
                        || !self.with_objects(name).is_empty()
                        || (declaration.is_none()
                            && self.state().strict
                            && self.resolve(name).is_none())) =>
            {
                let (depth, index, kind) = self.fallback(name);
                let name_idx = self.name(name);
                self.emit(Op::ResolveTarget {
                    name: name_idx,
                    depth,
                    index,
                });
                let ref_temp = self.alloc_temp();
                self.compile_set_name(&ref_temp, true)?;
                self.emit(Op::Pop);
                Ok(Some(PreparedTarget::Binding {
                    ref_temp,
                    name: name_idx,
                    depth,
                    index,
                    kind,
                }))
            }
            Pattern::Expression(target) => match target.as_ref() {
                Expr::Member {
                    object, property, ..
                } => {
                    self.compile_expression(object)?;
                    let obj_temp = self.alloc_temp();
                    self.compile_set_name(&obj_temp, true)?;
                    self.emit(Op::Pop);
                    let prop = self.name(property);
                    Ok(Some(PreparedTarget::Member {
                        object: obj_temp,
                        property: prop,
                    }))
                }
                Expr::Index { object, index, .. } => {
                    self.compile_expression(object)?;
                    let obj_temp = self.alloc_temp();
                    self.compile_set_name(&obj_temp, true)?;
                    self.emit(Op::Pop);
                    self.compile_expression(index)?;
                    let key_temp = self.alloc_temp();
                    self.compile_set_name(&key_temp, true)?;
                    self.emit(Op::Pop);
                    Ok(Some(PreparedTarget::Index {
                        object: obj_temp,
                        key: key_temp,
                    }))
                }
                Expr::PrivateMember { object, name, .. } => {
                    self.compile_expression(object)?;
                    let obj_temp = self.alloc_temp();
                    self.compile_set_name(&obj_temp, true)?;
                    self.emit(Op::Pop);
                    self.compile_private_key(name)?;
                    let key_temp = self.alloc_temp();
                    self.compile_set_name(&key_temp, true)?;
                    self.emit(Op::Pop);
                    Ok(Some(PreparedTarget::Private {
                        object: obj_temp,
                        key: key_temp,
                    }))
                }
                Expr::Identifier(name)
                    if self.shadowable(name)
                        || !self.with_objects(name).is_empty()
                        || (self.state().strict && self.resolve(name).is_none()) =>
                {
                    let (depth, index, kind) = self.fallback(name);
                    let name_idx = self.name(name);
                    self.emit(Op::ResolveTarget {
                        name: name_idx,
                        depth,
                        index,
                    });
                    let ref_temp = self.alloc_temp();
                    self.compile_set_name(&ref_temp, true)?;
                    self.emit(Op::Pop);
                    Ok(Some(PreparedTarget::Binding {
                        ref_temp,
                        name: name_idx,
                        depth,
                        index,
                        kind,
                    }))
                }
                Expr::SuperMember(PropertyKey::Static(name)) => {
                    self.compile_lexical(Lexical::This, Op::This);
                    let this_temp = self.alloc_temp();
                    self.compile_set_name(&this_temp, true)?;
                    self.emit(Op::Pop);
                    self.compile_super_home();
                    self.emit(Op::SuperBase);
                    let base_temp = self.alloc_temp();
                    self.compile_set_name(&base_temp, true)?;
                    self.emit(Op::Pop);
                    let prop = self.name(name);
                    Ok(Some(PreparedTarget::SuperStatic {
                        this: this_temp,
                        base: base_temp,
                        property: prop,
                    }))
                }
                Expr::SuperMember(PropertyKey::Computed(key)) => {
                    self.compile_lexical(Lexical::This, Op::This);
                    let this_temp = self.alloc_temp();
                    self.compile_set_name(&this_temp, true)?;
                    self.emit(Op::Pop);
                    self.compile_expression(key)?;
                    let key_temp = self.alloc_temp();
                    self.compile_set_name(&key_temp, true)?;
                    self.emit(Op::Pop);
                    self.compile_super_home();
                    self.emit(Op::SuperBase);
                    let base_temp = self.alloc_temp();
                    self.compile_set_name(&base_temp, true)?;
                    self.emit(Op::Pop);
                    Ok(Some(PreparedTarget::SuperComputed {
                        this: this_temp,
                        base: base_temp,
                        key: key_temp,
                    }))
                }
                _ => Ok(None),
            },
            _ => Ok(None),
        }
    }

    fn compile_prepared_store(
        &mut self,
        pattern: &Pattern,
        prepared: PreparedTarget,
    ) -> Result<(), ScriptError> {
        if let Pattern::Default { target, default } = pattern {
            let skip = self.emit(Op::JumpIfNotUndefined(0));
            self.emit(Op::Pop);
            self.compile_named_expression(default, target)?;
            self.patch_here(skip);
        }
        match prepared {
            PreparedTarget::Binding {
                ref_temp,
                name,
                depth,
                index,
                kind,
            } => {
                self.compile_get_name(&ref_temp)?;
                self.emit(Op::Swap);
                self.emit(Op::PutBinding {
                    name,
                    depth,
                    index,
                    kind,
                });
            }
            PreparedTarget::Member { object, property } => {
                self.compile_get_name(&object)?;
                self.emit(Op::Swap);
                self.emit(Op::SetProp {
                    name: property,
                    ic: 0,
                });
            }
            PreparedTarget::Index { object, key } => {
                self.compile_get_name(&object)?;
                self.compile_get_name(&key)?;
                self.emit(Op::RotateUp3);
                self.emit(Op::SetIndex);
            }
            PreparedTarget::Private { object, key } => {
                self.compile_get_name(&object)?;
                self.compile_get_name(&key)?;
                self.emit(Op::RotateUp3);
                self.emit(Op::SetPrivate);
            }
            PreparedTarget::SuperStatic {
                this,
                base,
                property,
            } => {
                self.compile_get_name(&this)?;
                self.compile_get_name(&base)?;
                self.emit(Op::RotateUp3);
                self.emit(Op::SetSuper(property));
            }
            PreparedTarget::SuperComputed { this, base, key } => {
                self.compile_get_name(&this)?;
                self.compile_get_name(&base)?;
                self.compile_get_name(&key)?;
                self.emit(Op::RotateUp4);
                self.emit(Op::SetSuperIndex);
            }
        }
        self.emit(Op::Pop);
        Ok(())
    }

    fn compile_private_key(&mut self, name: &Name) -> Result<(), ScriptError> {
        let hidden: Name = format!("#{name}").into();
        let name_index = self.name(&hidden);
        match self.resolve(&hidden) {
            Some((depth, index, _)) => {
                self.emit(Op::GetLocal {
                    depth,
                    index,
                    name: name_index,
                });
                Ok(())
            }
            None => Err(error(format!("private name #{name} is not defined"))),
        }
    }

    // anonymous functions and classes take the name of what they are bound to
    fn compile_named_expression(
        &mut self,
        expression: &Expr,
        target: &Pattern,
    ) -> Result<(), ScriptError> {
        if let Pattern::Identifier(name) = target {
            let inferred: Name = if &**name == "*default*" {
                "default".into()
            } else {
                name.clone()
            };
            match expression {
                Expr::Function(function) if function.name.is_none() => {
                    return self.compile_function_named(function, Some(&inferred));
                }
                Expr::Class(class) if class.name.is_none() => {
                    return self.compile_class(class, Some(&inferred));
                }
                // a using declaration names its initializer as a const would
                Expr::Disposal(step @ Disposal::Use { .. }, arguments) => {
                    if let [scope, init] = arguments.as_slice() {
                        self.compile_expression(scope)?;
                        self.compile_named_expression(init, target)?;
                        self.emit(Op::Disposal(*step));
                        return Ok(());
                    }
                }
                _ => {}
            }
        }
        self.compile_expression(expression)
    }

    // ---- functions ----

    fn compile_function_value(&mut self, function: &FunctionNode) -> Result<(), ScriptError> {
        self.compile_function_named(function, None)
    }

    // a function value whose name, when given, is the one a binding inferred for it
    fn compile_function_named(
        &mut self,
        function: &FunctionNode,
        name: Option<&Name>,
    ) -> Result<(), ScriptError> {
        let code = self.build_function_with(function, false, name)?;
        let state = self.state();
        let index = state.children.len() as u32;
        state.children.push(code);
        self.emit(Op::Closure(index));
        Ok(())
    }

    fn build_function(&mut self, function: &FunctionNode) -> Result<Rc<Code>, ScriptError> {
        self.build_function_with(function, false, None)
    }

    fn build_function_with(
        &mut self,
        function: &FunctionNode,
        named_expression: bool,
        inferred_name: Option<&Name>,
    ) -> Result<Rc<Code>, ScriptError> {
        let is_arrow = function.kind == FunctionKind::Arrow;
        let parent_strict = self.functions.last().is_some_and(|state| state.strict);
        let effective_strict = function.strict || parent_strict;
        let mut state = FunctionState::new(is_arrow, false, effective_strict);
        state.tail_eligible = effective_strict
            && !function.is_generator
            && !function.is_async
            && !matches!(
                function.kind,
                FunctionKind::ClassConstructor | FunctionKind::DerivedConstructor
            );
        state.async_generator = function.is_async && function.is_generator;
        state.is_derived_constructor = function.kind == FunctionKind::DerivedConstructor;
        let mut self_scope = None;
        let self_name = function.name.as_ref().filter(|_| named_expression);
        let self_in_function = self_name.is_some_and(|name| self_name_unshadowed(name, function));
        if let Some(name) = self_name
            && !self_in_function
        {
            // the self-name lives in a one-slot scope between the closure and its parent
            let mut outer = ScopeInfo::new(ScopeKind::Outer, true);
            outer.declare(name.clone(), BindingKind::SelfName);
            self_scope = Some(outer.layout());
            state.scopes.push(outer);
        }
        // pure literal defaults, non-computed destructuring, and identifier rest with no
        // arguments, eval, generator, or async need neither an arguments array nor a separate var
        // environment because defaults cannot read bindings or capture closures
        let pure_simple_params = function.rest.is_none()
            && function
                .params
                .iter()
                .all(|param| matches!(param, Pattern::Identifier(_)));
        let fast_default_params = !pure_simple_params
            && !function.is_generator
            && !function.is_async
            && function.eval_context.is_none()
            && function.kind != FunctionKind::DerivedConstructor
            && function
                .rest
                .as_ref()
                .is_none_or(|rest| matches!(rest, Pattern::Identifier(_)))
            && !function.names_arguments
            && params_bound_names_unique(&function.params, function.rest.as_ref())
            && is_safe_fast_params(&function.params, function.rest.as_ref(), &function.body);
        // with parameter expressions the body's vars live in a variable
        // environment of their own over the parameters, so closures made in the
        // parameter list never see them, as the function instantiation steps give
        let has_param_expressions = !fast_default_params
            && function
                .params
                .iter()
                .chain(function.rest.as_ref())
                .any(contains_expression);
        // a direct eval in a sloppy function may grow its variable environment
        let grows = !state.strict && function.eval_context.is_some();
        let mut scope = ScopeInfo::new(ScopeKind::Function, true);
        scope.role = if has_param_expressions {
            ScopeRole::Param
        } else {
            ScopeRole::Var
        };
        scope.grows = grows;
        state.scopes.push(scope);
        self.functions.push(state);
        // an eval in an arrow reads the this and new.target of the function around it
        if is_arrow && function.eval_context.is_some() {
            self.lexical_slot(Lexical::This);
            self.lexical_slot(Lexical::NewTarget);
        }
        // four reserved prologue slots, patched when arrows need lexical state
        for _ in 0..4 {
            self.emit(Op::Nop);
        }
        let simple_params = pure_simple_params || fast_default_params;
        let mut param_slots = Vec::new();
        let mut rest_slot = None;
        let mut param_names = Vec::new();
        if simple_params {
            let mut structured_names = Vec::new();
            for (pos, param) in function.params.iter().enumerate() {
                match param {
                    Pattern::Identifier(name) => {
                        param_names.push(name.clone());
                        param_slots.push(Some(self.declare(name, BindingKind::Param)));
                    }
                    Pattern::Default { target, .. }
                        if matches!(target.as_ref(), Pattern::Identifier(_)) =>
                    {
                        if let Pattern::Identifier(name) = target.as_ref() {
                            param_names.push(name.clone());
                            param_slots.push(Some(self.declare(name, BindingKind::Param)));
                        }
                    }
                    _ => {
                        // reserve linear incoming slot for destructuring parameter
                        let hidden: Name = format!("%param {pos}").into();
                        param_slots.push(Some(self.declare(&hidden, BindingKind::Param)));
                        bound_names(param, &mut structured_names);
                    }
                }
            }
            for name in structured_names {
                param_names.push(name.clone());
                self.declare(&name, BindingKind::Param);
            }
            if let Some(Pattern::Identifier(rest_name)) = &function.rest {
                param_names.push(rest_name.clone());
                rest_slot = Some(self.declare(rest_name, BindingKind::Param));
            }
        } else {
            // declare parameter slots first so defaults see tdz for later params
            for param in &function.params {
                bound_names(param, &mut param_names);
            }
            if let Some(rest) = &function.rest {
                bound_names(rest, &mut param_names);
            }
            for name in &param_names {
                // parameters stay in the function scope under the body's own
                let index = self.state().function_scope_index();
                self.state().scopes[index].declare(name.clone(), BindingKind::Param);
            }
        }
        let body_declares_arguments = !has_param_expressions
            && (block_functions(&function.body)
                .iter()
                .any(|f| f.name.as_deref() == Some("arguments"))
                || lexical_declarations(&function.body)
                    .iter()
                    .any(|(name, _)| &**name == "arguments"));
        if !is_arrow
            && (function.eval_context.is_some() || function.names_arguments)
            && !param_names.iter().any(|name| &**name == "arguments")
            && !body_declares_arguments
            && self
                .resolve("arguments")
                .is_none_or(|(depth, _, _)| depth > 0)
        {
            // declare arguments before compiling defaults so parameter expressions can read it
            let index = self.state().function_scope_index();
            let slot = self.state().scopes[index].declare("arguments".into(), BindingKind::Var);
            self.state().arguments_slot = Some(slot);
        }
        if self_in_function && let Some(name) = self_name {
            // one more prologue slot, patched when something reads the name
            self.emit(Op::Nop);
            let index = self.state().function_scope_index();
            let slot = self.state().scopes[index].declare(name.clone(), BindingKind::SelfName);
            self.state().self_slot = Some(slot);
        }
        if fast_default_params {
            for (pos, (param, slot)) in function.params.iter().zip(param_slots.iter()).enumerate() {
                let Some(slot) = *slot else {
                    continue;
                };
                match param {
                    Pattern::Identifier(_) => {}
                    Pattern::Default { target, default } => {
                        if let Pattern::Identifier(name) = target.as_ref() {
                            let name_idx = self.name(name);
                            self.emit(Op::GetLocal {
                                depth: 0,
                                index: slot,
                                name: name_idx,
                            });
                            let skip = self.emit(Op::JumpIfNotUndefined(0));
                            self.emit(Op::Pop);
                            self.compile_expression(default)?;
                            self.emit(Op::SetLocal {
                                depth: 0,
                                index: slot,
                                name: name_idx,
                            });
                            self.patch_here(skip);
                            self.emit(Op::Pop);
                        } else {
                            let hidden: Name = format!("%param {pos}").into();
                            let name_idx = self.name(&hidden);
                            self.emit(Op::GetLocal {
                                depth: 0,
                                index: slot,
                                name: name_idx,
                            });
                            let skip = self.emit(Op::JumpIfNotUndefined(0));
                            self.emit(Op::Pop);
                            self.compile_expression(default)?;
                            self.patch_here(skip);
                            self.compile_pattern(target, Some(DeclarationKind::Let))?;
                        }
                    }
                    _ => {
                        let hidden: Name = format!("%param {pos}").into();
                        let name_idx = self.name(&hidden);
                        self.emit(Op::GetLocal {
                            depth: 0,
                            index: slot,
                            name: name_idx,
                        });
                        self.compile_pattern(param, Some(DeclarationKind::Let))?;
                    }
                }
            }
        } else if !simple_params {
            // the VM leaves every argument as an array on the stack for destructuring
            self.emit(Op::ArgumentsIterator);
            for param in &function.params {
                self.emit(Op::IterValue);
                self.compile_pattern(param, Some(DeclarationKind::Let))?;
            }
            if let Some(rest) = &function.rest {
                self.emit(Op::IterRest);
                self.compile_pattern(rest, Some(DeclarationKind::Let))?;
            }
            self.emit(Op::IterClose);
        }
        // the parameters are evaluated against the frame's own scope; the body's
        // variable environment enters the chain only here
        if has_param_expressions {
            self.push_var_environment();
            if let Some(scope) = self.state().scopes.last_mut() {
                scope.grows = grows;
            }
        }
        self.declare_function_body(&function.body)?;
        if function.is_generator && !simple_params {
            self.emit(Op::SuspendGenerator);
        }
        self.compile_statements(&function.body)?;
        // the body's variable environment only grows here, after every declaration
        // has taken its slot
        if let Some(target) = self.state().var_target {
            let layout = self.state().scopes[target].layout();
            let block = self.state().scopes[target].block as usize;
            self.state().blocks[block] = layout;
        }
        if function.kind == FunctionKind::ClassConstructor {
            self.emit(Op::This);
        } else {
            self.emit(Op::Undefined);
        }
        self.emit(Op::Return);
        let state = self.functions.pop().expect("function state");
        state.check_limits()?;
        let mut code = self.finish(
            state,
            Some(function.source),
            function.kind,
            function.is_async,
            function.is_generator,
            inferred_name
                .or(function.name.as_ref())
                .map_or("", |name| name),
            function.length() as u32,
            self_scope,
            simple_params,
            param_slots,
            rest_slot,
        );
        code.eval_context = function.eval_context.unwrap_or_default();
        Ok(Rc::new(code))
    }

    // ---- classes ----

    // a class value; an inferred name names it without being bound inside the body
    fn compile_class(
        &mut self,
        class: &ClassNode,
        inferred_name: Option<&Name>,
    ) -> Result<(), ScriptError> {
        for decorator in &class.decorators {
            self.compile_expression(decorator)?;
        }
        // the class scope holds the inner class name and every private name of the body
        let mut declarations = Vec::new();
        if let Some(name) = &class.name {
            declarations.push((name.clone(), BindingKind::Const));
        }
        let mut private_names = Vec::new();
        for member in &class.members {
            if let PropertyKey::Private(name) = &member.key {
                let hidden: Name = format!("#{name}").into();
                if !private_names.contains(&hidden) {
                    private_names.push(hidden.clone());
                    declarations.push((hidden, BindingKind::Const));
                }
            }
        }
        self.push_block_scope(&declarations);
        for hidden in &private_names {
            let name = self.name(hidden);
            self.emit(Op::NewPrivateName(name));
            self.compile_set_name(hidden, true)?;
            self.emit(Op::Pop);
        }
        let has_super = class.superclass.is_some();
        if let Some(superclass) = &class.superclass {
            self.compile_expression(superclass)?;
        }
        let name = class
            .name
            .as_ref()
            .or(inferred_name)
            .cloned()
            .unwrap_or_else(|| "".into());
        // the parser named the constructor method before a binding could name the class
        let constructor_code = match &class.constructor {
            Some(constructor) => self.build_function_with(constructor, false, Some(&name))?,
            None => self.build_function(&default_constructor(&name, has_super, class.source))?,
        };
        let template = Rc::new(ClassTemplate {
            constructor: constructor_code,
        });
        let state = self.state();
        let template_index = state.classes.len() as u32;
        state.classes.push(template);
        // [constructor prototype]
        self.emit(Op::Class {
            template: template_index,
            has_super,
        });
        let mut static_initializers = 0u16;
        for member in &class.members {
            let (computed, name_index) = match &member.key {
                PropertyKey::Static(name) => (false, self.name(name)),
                PropertyKey::Computed(expression) => {
                    self.compile_expression(expression)?;
                    self.emit(Op::ToPropertyKey);
                    (true, 0)
                }
                PropertyKey::Private(name) => {
                    self.compile_private_key(name)?;
                    (true, 0)
                }
            };
            let private = matches!(member.key, PropertyKey::Private(_));
            for decorator in &member.decorators {
                self.compile_expression(decorator)?;
            }
            let dec_flags = u8::from(member.is_static) | (u8::from(private) << 1);
            let dec_name = match &member.key {
                PropertyKey::Static(name) => self.name(name),
                PropertyKey::Private(name) => {
                    let display: Name = format!("#{name}").into();
                    self.name(&display)
                }
                PropertyKey::Computed(_) => self.name(""),
            };
            match member.kind {
                ClassMemberKind::Method | ClassMemberKind::Getter | ClassMemberKind::Setter => {
                    let function = member.function.as_ref().expect("methods have bodies");
                    self.compile_function_value(function)?;
                    let dec_kind = match member.kind {
                        ClassMemberKind::Getter => 2,
                        ClassMemberKind::Setter => 3,
                        _ => 1,
                    };
                    for _ in 0..member.decorators.len() {
                        self.emit(Op::ApplyDecorator {
                            kind: dec_kind,
                            flags: dec_flags,
                            name: dec_name,
                        });
                    }
                    let kind = match (member.kind, private) {
                        (ClassMemberKind::Getter, false) => GETTER,
                        (ClassMemberKind::Setter, false) => SETTER,
                        (_, false) => METHOD,
                        (ClassMemberKind::Getter, true) => PRIVATE_GETTER,
                        (ClassMemberKind::Setter, true) => PRIVATE_SETTER,
                        (_, true) => PRIVATE_METHOD,
                    };
                    self.emit(Op::DefineMethod {
                        is_static: member.is_static,
                        kind,
                        computed,
                        name: name_index,
                    });
                }
                ClassMemberKind::Field => {
                    match &member.function {
                        Some(function) => self.compile_function_value(function)?,
                        None => {
                            self.emit(Op::Undefined);
                        }
                    }
                    for _ in 0..member.decorators.len() {
                        self.emit(Op::ApplyDecorator {
                            kind: 4,
                            flags: dec_flags,
                            name: dec_name,
                        });
                    }
                    self.emit(Op::AddField {
                        is_static: member.is_static,
                        private,
                        computed,
                        name: name_index,
                    });
                    if member.is_static {
                        static_initializers += 1;
                    }
                }
                ClassMemberKind::StaticBlock => {
                    let function = member.function.as_ref().expect("static blocks have bodies");
                    self.compile_function_value(function)?;
                    self.emit(Op::AddField {
                        is_static: true,
                        private: false,
                        computed: false,
                        name: u32::MAX,
                    });
                    static_initializers += 1;
                }
            }
        }
        self.emit(Op::Pop);
        if !class.decorators.is_empty() {
            let class_name = self.name(&name);
            for _ in 0..class.decorators.len() {
                self.emit(Op::ApplyDecorator {
                    kind: 0,
                    flags: 0,
                    name: class_name,
                });
            }
        }
        // the inner name is bound before static fields and blocks run, so they can use it
        if let Some(name) = &class.name {
            self.compile_set_name(name, true)?;
        }
        if static_initializers > 0 {
            self.emit(Op::RunStaticInit);
        }
        self.pop_block_scope();
        Ok(())
    }

    // ---- expressions ----

    fn compile_expression(&mut self, expression: &Expr) -> Result<(), ScriptError> {
        match expression {
            Expr::Number(value) => {
                self.emit(Op::Number(*value));
            }
            Expr::BigInt(digits) => {
                let index = self.name(digits);
                self.emit(Op::BigInt(index));
            }
            Expr::String(value) => {
                let index = self.name_js(value);
                self.emit(Op::String(index));
            }
            Expr::Bool(true) => {
                self.emit(Op::True);
            }
            Expr::Bool(false) => {
                self.emit(Op::False);
            }
            Expr::Null => {
                self.emit(Op::Null);
            }
            Expr::Regex { pattern, flags } => {
                let pattern = self.name_js(pattern);
                let flags = self.name(flags);
                self.emit(Op::Regex { pattern, flags });
            }
            Expr::Template {
                quasis,
                expressions,
            } => {
                let mut count = 0u16;
                for (index, quasi) in quasis.iter().enumerate() {
                    if !quasi.is_empty() {
                        let name = self.name_js(quasi);
                        self.emit(Op::String(name));
                        count += 1;
                    }
                    if let Some(expression) = expressions.get(index) {
                        self.compile_expression(expression)?;
                        count += 1;
                    }
                }
                if count == 0 {
                    let name = self.name("");
                    self.emit(Op::String(name));
                } else {
                    self.emit(Op::TemplateConcat(count));
                }
            }
            Expr::TaggedTemplate {
                tag,
                cooked,
                raw,
                expressions,
            } => {
                self.compile_callee(tag)?;
                let state = self.state();
                let index = state.templates.len() as u32;
                state.templates.push(TemplateSite {
                    cooked: cooked.clone(),
                    raw: raw.clone(),
                });
                self.emit(Op::TemplateObject(index));
                for expression in expressions {
                    self.compile_expression(expression)?;
                }
                self.emit(Op::CallMethod(expressions.len() as u16 + 1));
            }
            Expr::Identifier(name) => self.compile_get_name(name)?,
            Expr::This => self.compile_lexical(Lexical::This, Op::This),
            Expr::NewTarget => self.compile_lexical(Lexical::NewTarget, Op::NewTarget),
            Expr::ImportMeta => {
                self.emit(Op::ImportMeta);
            }
            Expr::Array(elements) => {
                if elements.len() <= u16::MAX as usize
                    && elements
                        .iter()
                        .all(|element| matches!(element, ArrayElement::Item(_)))
                {
                    for element in elements {
                        if let ArrayElement::Item(item) = element {
                            self.compile_expression(item)?;
                        }
                    }
                    self.emit(Op::MakeArray(elements.len() as u16));
                } else {
                    self.emit(Op::NewArray);
                    for element in elements {
                        match element {
                            ArrayElement::Hole => {
                                self.emit(Op::ArrayHole);
                            }
                            ArrayElement::Item(item) => {
                                self.compile_expression(item)?;
                                self.emit(Op::ArrayPush);
                            }
                            ArrayElement::Spread(item) => {
                                self.compile_expression(item)?;
                                let callsite = self.iterable_callsite(item);
                                self.emit(Op::ArraySpread(Some(callsite)));
                            }
                        }
                    }
                }
            }
            Expr::Object(properties) => self.compile_object(properties)?,
            Expr::Function(function) => {
                let named_expression =
                    function.name.is_some() && function.kind == FunctionKind::Normal;
                let code = self.build_function_with(function, named_expression, None)?;
                let state = self.state();
                let index = state.children.len() as u32;
                state.children.push(code);
                self.emit(Op::Closure(index));
            }
            Expr::Class(class) => self.compile_class(class, None)?,
            Expr::Unary { operator, argument } => self.compile_unary(*operator, argument)?,
            Expr::Update {
                increment,
                prefix,
                target,
            } => self.compile_update(*increment, *prefix, target)?,
            Expr::Binary {
                operator,
                left,
                right,
            } => {
                self.compile_expression(left)?;
                self.compile_expression(right)?;
                self.emit(Op::Binary(*operator));
            }
            Expr::Logical {
                operator,
                left,
                right,
            } => {
                self.compile_expression(left)?;
                let jump = self.emit(match operator {
                    LogicalOperator::And => Op::JumpIfFalseKeep(0),
                    LogicalOperator::Or => Op::JumpIfTrueKeep(0),
                    LogicalOperator::Nullish => Op::JumpIfNotNullishKeep(0),
                });
                self.emit(Op::Pop);
                self.compile_expression(right)?;
                self.patch_here(jump);
            }
            Expr::Assign {
                operator,
                target,
                value,
            } => self.compile_assign(*operator, target, value)?,
            Expr::Conditional {
                test,
                consequent,
                alternate,
            } => {
                self.compile_expression(test)?;
                let otherwise = self.emit(Op::JumpIfFalse(0));
                self.compile_expression(consequent)?;
                let end = self.emit(Op::Jump(0));
                self.patch_here(otherwise);
                self.compile_expression(alternate)?;
                self.patch_here(end);
            }
            Expr::Call {
                callee,
                arguments,
                optional,
            } => {
                // a call by the name eval is a direct eval when the name holds the
                // intrinsic, which only the call can tell
                let direct_eval = !*optional
                    && matches!(callee.as_ref(), Expr::Identifier(name) if &**name == "eval");
                self.compile_callee(callee)?;
                if *optional {
                    // [this callee]: a nullish callee ends the chain
                    let skip = self.emit(Op::JumpIfNullishChain(0));
                    self.chain_jumps_push(skip);
                }
                self.compile_call_arguments(arguments, true, direct_eval)?;
            }
            Expr::New { callee, arguments } => {
                self.compile_expression(callee)?;
                if arguments
                    .iter()
                    .any(|argument| matches!(argument, Argument::Spread(_)))
                {
                    self.compile_spread_arguments(arguments)?;
                    self.emit(Op::NewSpread);
                } else {
                    for argument in arguments {
                        if let Argument::Value(value) = argument {
                            self.compile_expression(value)?;
                        }
                    }
                    self.emit(Op::New(arguments.len() as u16));
                }
            }
            Expr::Member {
                object,
                property,
                optional,
            } => {
                self.compile_expression(object)?;
                if *optional {
                    let skip = self.emit(Op::JumpIfNullishChain(0));
                    self.chain_jumps_push(skip);
                }
                let name = self.name(property);
                self.emit(Op::GetProp { name, ic: 0 });
            }
            Expr::Index {
                object,
                index,
                optional,
            } => {
                self.compile_expression(object)?;
                if *optional {
                    let skip = self.emit(Op::JumpIfNullishChain(0));
                    self.chain_jumps_push(skip);
                }
                self.compile_expression(index)?;
                self.emit(Op::GetIndex);
            }
            Expr::PrivateMember {
                object,
                name,
                optional,
            } => {
                self.compile_expression(object)?;
                if *optional {
                    let skip = self.emit(Op::JumpIfNullishChain(0));
                    self.chain_jumps_push(skip);
                }
                self.compile_private_key(name)?;
                self.emit(Op::GetPrivate);
            }
            Expr::PrivateIn { name, object } => {
                self.compile_private_key(name)?;
                self.compile_expression(object)?;
                self.emit(Op::HasPrivate);
            }
            Expr::SuperMember(key) => {
                self.compile_lexical(Lexical::This, Op::This);
                match key {
                    PropertyKey::Static(name) => {
                        self.compile_super_home();
                        self.emit(Op::SuperBase);
                        let name = self.name(name);
                        self.emit(Op::GetSuper(name));
                    }
                    PropertyKey::Computed(expression) => {
                        self.compile_expression(expression)?;
                        self.compile_super_home();
                        self.emit(Op::SuperBase);
                        self.emit(Op::Swap);
                        self.emit(Op::GetSuperIndex);
                    }
                    PropertyKey::Private(_) => return Err(error("invalid super property")),
                }
                // [this value] -> [value]
                self.emit(Op::Swap);
                self.emit(Op::Pop);
            }
            Expr::SuperCall(arguments) => {
                // ensure inner arrow super() captures the enclosing derived constructor state
                if self.in_arrow() {
                    self.lexical_slot(Lexical::This);
                    self.lexical_slot(Lexical::NewTarget);
                    self.lexical_slot(Lexical::Ctor);
                }
                // a default constructor hands its arguments on as they are, past any
                // replaced array iterator
                if let [Argument::Spread(list @ Expr::Identifier(name))] = arguments.as_slice()
                    && &**name == DEFAULT_ARGUMENTS
                {
                    self.compile_expression(list)?;
                    self.emit(Op::SuperCallSpread);
                } else if arguments
                    .iter()
                    .any(|argument| matches!(argument, Argument::Spread(_)))
                {
                    self.compile_spread_arguments(arguments)?;
                    self.emit(Op::SuperCallSpread);
                } else {
                    for argument in arguments {
                        if let Argument::Value(value) = argument {
                            self.compile_expression(value)?;
                        }
                    }
                    self.emit(Op::SuperCall(arguments.len() as u16));
                }
            }
            Expr::OptionalChain(inner) => {
                self.emit(Op::ChainStart);
                let saved = std::mem::take(&mut self.chain_jumps);
                self.compile_expression(inner)?;
                self.emit(Op::ChainEnd);
                let jumps = std::mem::replace(&mut self.chain_jumps, saved);
                for at in jumps {
                    self.patch_here(at);
                }
            }
            Expr::Sequence(expressions) => {
                for (index, expression) in expressions.iter().enumerate() {
                    self.compile_expression(expression)?;
                    if index + 1 < expressions.len() {
                        self.emit(Op::Pop);
                    }
                }
            }
            Expr::Yield { argument, delegate } => {
                match argument {
                    Some(argument) => self.compile_expression(argument)?,
                    None => {
                        self.emit(Op::Undefined);
                    }
                }
                if *delegate && self.state().async_generator {
                    self.emit(Op::GetAsyncIterator);
                    self.emit(Op::Undefined);
                    let start = self.here();
                    self.emit(Op::DelegateCall);
                    self.emit(Op::Await);
                    let done = self.emit(Op::DelegateUnpack(0));
                    self.emit(Op::YieldDelegating);
                    self.emit(Op::Jump(start));
                    self.patch_here(done);
                } else if *delegate {
                    self.emit(Op::GetIterator(None));
                    self.emit(Op::Undefined);
                    let start = self.here();
                    let done = self.emit(Op::DelegateStep(0));
                    self.emit(Op::YieldDelegating);
                    self.emit(Op::Jump(start));
                    self.patch_here(done);
                } else {
                    if self.state().async_generator {
                        self.emit(Op::Await);
                    }
                    self.emit(Op::Yield);
                }
            }
            Expr::Await(argument) => {
                self.compile_expression(argument)?;
                if matches!(argument.as_ref(), Expr::Disposal(Disposal::End { .. }, _)) {
                    // skip awaiting when an async using scope had no evaluated resources
                    let do_await = self.emit(Op::JumpIfNotUndefined(0));
                    let done = self.emit(Op::Jump(0));
                    self.patch_here(do_await);
                    self.emit(Op::Await);
                    self.patch_here(done);
                } else {
                    self.emit(Op::Await);
                }
            }
            Expr::Disposal(step, arguments) => {
                for argument in arguments {
                    self.compile_expression(argument)?;
                }
                self.emit(Op::Disposal(*step));
            }
            Expr::DynamicImport {
                specifier,
                options,
                phase,
            } => {
                self.compile_expression(specifier)?;
                match options {
                    Some(options) => self.compile_expression(options)?,
                    None => {
                        self.emit(Op::Undefined);
                    }
                }
                let phase_tag = match phase {
                    DynamicImportPhase::Evaluation => 0,
                    DynamicImportPhase::Source => 1,
                    DynamicImportPhase::Defer => 2,
                };
                self.emit(Op::DynamicImport(phase_tag));
            }
        }
        Ok(())
    }

    fn chain_jumps_push(&mut self, at: usize) {
        self.chain_jumps.push(at);
    }

    fn compile_super_home(&mut self) {
        if self.in_arrow()
            && let Some((depth, index)) = self.lexical_slot(Lexical::Home)
        {
            let name = self.name("super");
            self.emit(Op::GetLocal { depth, index, name });
        } else {
            self.emit(Op::Home);
        }
    }

    // pushes [this callee] for a call, so methods receive their object
    fn compile_callee(&mut self, callee: &Expr) -> Result<(), ScriptError> {
        match callee {
            Expr::Member {
                object,
                property,
                optional,
            } => {
                self.compile_expression(object)?;
                if *optional {
                    let skip = self.emit(Op::JumpIfNullishChain(0));
                    self.chain_jumps_push(skip);
                }
                self.emit(Op::Dup);
                let name = self.name(property);
                self.emit(Op::GetProp { name, ic: 0 });
            }
            Expr::Index {
                object,
                index,
                optional,
            } => {
                self.compile_expression(object)?;
                if *optional {
                    let skip = self.emit(Op::JumpIfNullishChain(0));
                    self.chain_jumps_push(skip);
                }
                self.emit(Op::Dup);
                self.compile_expression(index)?;
                self.emit(Op::GetIndex);
            }
            Expr::PrivateMember {
                object,
                name,
                optional,
            } => {
                self.compile_expression(object)?;
                if *optional {
                    let skip = self.emit(Op::JumpIfNullishChain(0));
                    self.chain_jumps_push(skip);
                }
                self.emit(Op::Dup);
                self.compile_private_key(name)?;
                self.emit(Op::GetPrivate);
            }
            Expr::SuperMember(key) => {
                self.compile_lexical(Lexical::This, Op::This);
                match key {
                    PropertyKey::Static(name) => {
                        self.compile_super_home();
                        self.emit(Op::SuperBase);
                        let name = self.name(name);
                        self.emit(Op::GetSuper(name));
                    }
                    PropertyKey::Computed(expression) => {
                        self.compile_expression(expression)?;
                        self.compile_super_home();
                        self.emit(Op::SuperBase);
                        self.emit(Op::Swap);
                        self.emit(Op::GetSuperIndex);
                    }
                    PropertyKey::Private(_) => return Err(error("invalid super property")),
                }
            }
            Expr::OptionalChain(inner)
                if matches!(inner.as_ref(), Expr::Member { .. } | Expr::Index { .. }) =>
            {
                // (a?.b)() keeps a as the receiver once the chain completes
                self.emit(Op::ChainStart);
                let saved = std::mem::take(&mut self.chain_jumps);
                self.compile_callee(inner)?;
                self.emit(Op::ChainEnd);
                let jumps = std::mem::replace(&mut self.chain_jumps, saved);
                let done = self.emit(Op::Jump(0));
                for at in jumps {
                    self.patch_here(at);
                }
                // a short circuit leaves one undefined: give it an undefined receiver
                self.emit(Op::Undefined);
                self.emit(Op::Swap);
                self.patch_here(done);
            }
            Expr::Identifier(name) if self.shadowable(name) => {
                let (depth, index, _) = self.fallback(name);
                let name = self.name(name);
                self.emit(Op::CalleeName { name, depth, index });
            }
            Expr::Identifier(name) if !self.with_objects(name).is_empty() => {
                // a function found on a with object is called with that object as this
                let objects = self.with_objects(name);
                let ends = self.compile_with_lookups(name, &objects, |compiler, index| {
                    compiler.emit(Op::Dup);
                    compiler.emit(Op::WithGet(index));
                })?;
                self.emit(Op::Undefined);
                self.compile_get_name_direct(name)?;
                for end in ends {
                    self.patch_here(end);
                }
            }
            _ => {
                self.emit(Op::Undefined);
                self.compile_expression(callee)?;
            }
        }
        Ok(())
    }

    fn compile_tail_expression(&mut self, expression: &Expr) -> Result<(), ScriptError> {
        match expression {
            Expr::Sequence(expressions) if !expressions.is_empty() => {
                let last = expressions.len() - 1;
                for item in &expressions[..last] {
                    self.compile_expression(item)?;
                    self.emit(Op::Pop);
                }
                self.compile_tail_expression(&expressions[last])
            }
            Expr::Logical {
                operator,
                left,
                right,
            } => {
                self.compile_expression(left)?;
                let jump = self.emit(match operator {
                    LogicalOperator::And => Op::JumpIfFalseKeep(0),
                    LogicalOperator::Or => Op::JumpIfTrueKeep(0),
                    LogicalOperator::Nullish => Op::JumpIfNotNullishKeep(0),
                });
                self.emit(Op::Pop);
                self.compile_tail_expression(right)?;
                self.patch_here(jump);
                Ok(())
            }
            Expr::Conditional {
                test,
                consequent,
                alternate,
            } => {
                self.compile_expression(test)?;
                let otherwise = self.emit(Op::JumpIfFalse(0));
                self.compile_tail_expression(consequent)?;
                let end = self.emit(Op::Jump(0));
                self.patch_here(otherwise);
                self.compile_tail_expression(alternate)?;
                self.patch_here(end);
                Ok(())
            }
            Expr::Call {
                callee,
                arguments,
                optional: false,
            } => {
                let direct_eval =
                    matches!(callee.as_ref(), Expr::Identifier(name) if &**name == "eval");
                self.compile_callee(callee)?;
                self.compile_tail_call_arguments(arguments, direct_eval)
            }
            Expr::TaggedTemplate {
                tag,
                cooked,
                raw,
                expressions,
            } => {
                self.compile_callee(tag)?;
                let state = self.state();
                let index = state.templates.len() as u32;
                state.templates.push(TemplateSite {
                    cooked: cooked.clone(),
                    raw: raw.clone(),
                });
                self.emit(Op::TemplateObject(index));
                for expression in expressions {
                    self.compile_expression(expression)?;
                }
                self.emit(Op::TailCallMethod(expressions.len() as u16 + 1));
                Ok(())
            }
            other => self.compile_expression(other),
        }
    }

    fn compile_tail_call_arguments(
        &mut self,
        arguments: &[Argument],
        direct_eval: bool,
    ) -> Result<(), ScriptError> {
        if arguments
            .iter()
            .any(|argument| matches!(argument, Argument::Spread(_)))
        {
            self.compile_spread_arguments(arguments)?;
            self.emit(if direct_eval {
                Op::TailCallEvalSpread
            } else {
                Op::TailCallMethodSpread
            });
        } else {
            for argument in arguments {
                if let Argument::Value(value) = argument {
                    self.compile_expression(value)?;
                }
            }
            let count = arguments.len() as u16;
            self.emit(if direct_eval {
                Op::TailCallEval(count)
            } else {
                Op::TailCallMethod(count)
            });
        }
        Ok(())
    }

    fn compile_call_arguments(
        &mut self,
        arguments: &[Argument],
        method: bool,
        direct_eval: bool,
    ) -> Result<(), ScriptError> {
        if arguments
            .iter()
            .any(|argument| matches!(argument, Argument::Spread(_)))
        {
            self.compile_spread_arguments(arguments)?;
            self.emit(if direct_eval {
                Op::CallEvalSpread
            } else if method {
                Op::CallMethodSpread
            } else {
                Op::CallSpread
            });
        } else {
            for argument in arguments {
                if let Argument::Value(value) = argument {
                    self.compile_expression(value)?;
                }
            }
            let count = arguments.len() as u16;
            self.emit(if direct_eval {
                Op::CallEval(count)
            } else if method {
                Op::CallMethod(count)
            } else {
                Op::Call(count)
            });
        }
        Ok(())
    }

    fn compile_spread_arguments(&mut self, arguments: &[Argument]) -> Result<(), ScriptError> {
        self.emit(Op::NewArray);
        for argument in arguments {
            match argument {
                Argument::Value(value) => {
                    self.compile_expression(value)?;
                    self.emit(Op::ArrayPush);
                }
                Argument::Spread(value) => {
                    self.compile_expression(value)?;
                    let site = callsite(value);
                    let site = self.name(&site);
                    self.emit(Op::ArgumentSpread(site));
                }
            }
        }
        Ok(())
    }

    fn compile_object(&mut self, properties: &[ObjectProperty]) -> Result<(), ScriptError> {
        if !properties.is_empty() && properties.len() <= super::object::SHARED_KEYS {
            let mut keys: Vec<Name> = Vec::with_capacity(properties.len());
            let mut static_distinct = true;
            for property in properties {
                if let ObjectProperty::Value(PropertyKey::Static(name), _) = property
                    && !keys.iter().any(|existing| existing == name)
                {
                    keys.push(name.clone());
                } else {
                    static_distinct = false;
                    break;
                }
            }
            if static_distinct {
                for property in properties {
                    if let ObjectProperty::Value(PropertyKey::Static(name), value) = property {
                        self.compile_named_expression(value, &Pattern::Identifier(name.clone()))?;
                    }
                }
                let index = self.state().object_shapes.len() as u32;
                self.state().object_shapes.push(keys.into());
                self.emit(Op::MakeObject(index));
                return Ok(());
            }
        }
        self.emit(Op::NewObject);
        for property in properties {
            match property {
                ObjectProperty::Value(key, value) => match key {
                    PropertyKey::Static(name) => {
                        self.compile_named_expression(value, &Pattern::Identifier(name.clone()))?;
                        let name = self.name(name);
                        self.emit(Op::DefineField(name));
                    }
                    PropertyKey::Computed(expression) => {
                        self.compile_expression(expression)?;
                        self.emit(Op::ToPropertyKey);
                        self.compile_expression(value)?;
                        let named = matches!(value, Expr::Function(f) if f.name.is_none())
                            || matches!(value, Expr::Class(c) if c.name.is_none());
                        self.emit(Op::DefineComputed(named));
                    }
                    PropertyKey::Private(_) => return Err(error("invalid object key")),
                },
                ObjectProperty::Method {
                    key,
                    kind,
                    function,
                } => {
                    let computed = match key {
                        PropertyKey::Computed(expression) => {
                            self.compile_expression(expression)?;
                            self.emit(Op::ToPropertyKey);
                            true
                        }
                        _ => false,
                    };
                    let static_name = property_name(key);
                    let name = static_name.map(|name| self.name(name)).unwrap_or(0);
                    let inferred = if !computed
                        && let Some(static_name) = static_name
                        && !super::object::is_symbol_key(static_name)
                        && !static_name.starts_with(super::object::PRIVATE_PREFIX)
                    {
                        Some(match kind {
                            MethodKind::Method => Name::from(static_name),
                            MethodKind::Getter => Name::from(format!("get {static_name}")),
                            MethodKind::Setter => Name::from(format!("set {static_name}")),
                        })
                    } else {
                        None
                    };
                    self.compile_function_named(function, inferred.as_ref())?;
                    match kind {
                        MethodKind::Method => {
                            self.emit(Op::DefineLiteralMethod { computed, name });
                        }
                        MethodKind::Getter | MethodKind::Setter => {
                            self.emit(Op::DefineAccessor {
                                getter: *kind == MethodKind::Getter,
                                computed,
                                name,
                            });
                        }
                    }
                }
                ObjectProperty::Spread(value) => {
                    self.compile_expression(value)?;
                    self.emit(Op::ObjectSpread);
                }
                ObjectProperty::Prototype(value) => {
                    self.compile_expression(value)?;
                    self.emit(Op::SetPrototype);
                }
                ObjectProperty::CoverInit(..) => {
                    return Err(error("invalid shorthand property initializer"));
                }
            }
        }
        Ok(())
    }

    fn compile_unary(
        &mut self,
        operator: UnaryOperator,
        argument: &Expr,
    ) -> Result<(), ScriptError> {
        match operator {
            UnaryOperator::TypeOf => {
                if let Expr::Identifier(name) = argument
                    && self.shadowable(name)
                {
                    let (depth, index, _) = self.fallback(name);
                    let name = self.name(name);
                    self.emit(Op::TypeofName { name, depth, index });
                } else if let Expr::Identifier(name) = argument
                    && !self.with_objects(name).is_empty()
                {
                    let objects = self.with_objects(name);
                    let ends = self.compile_with_lookups(name, &objects, |compiler, index| {
                        compiler.emit(Op::WithGet(index));
                        compiler.emit(Op::TypeOf);
                    })?;
                    if self.resolve(name).is_none() {
                        let index = self.name(name);
                        self.emit(Op::TypeofGlobal(index));
                    } else {
                        self.compile_get_name_direct(name)?;
                        self.emit(Op::TypeOf);
                    }
                    for end in ends {
                        self.patch_here(end);
                    }
                } else if let Expr::Identifier(name) = argument
                    && self.resolve(name).is_none()
                    && (&**name != "arguments" || self.lexical_slot(Lexical::Arguments).is_none())
                {
                    let index = self.name(name);
                    self.emit(Op::TypeofGlobal(index));
                } else {
                    self.compile_expression(argument)?;
                    self.emit(Op::TypeOf);
                }
            }
            UnaryOperator::Delete => match argument {
                Expr::Member {
                    object,
                    property,
                    optional,
                } => {
                    self.compile_expression(object)?;
                    if *optional {
                        let skip = self.emit(Op::JumpIfNullishChain(0));
                        self.chain_jumps_push(skip);
                    }
                    let name = self.name(property);
                    self.emit(Op::DeleteProp(name));
                }
                Expr::Index {
                    object,
                    index,
                    optional,
                } => {
                    self.compile_expression(object)?;
                    if *optional {
                        let skip = self.emit(Op::JumpIfNullishChain(0));
                        self.chain_jumps_push(skip);
                    }
                    self.compile_expression(index)?;
                    self.emit(Op::DeleteIndex);
                }
                Expr::SuperMember(key) => {
                    self.compile_lexical(Lexical::This, Op::This);
                    self.emit(Op::Pop);
                    if let PropertyKey::Computed(expr) = key {
                        self.compile_expression(expr)?;
                        self.emit(Op::Pop);
                    }
                    self.emit(Op::DeleteSuper);
                }
                Expr::OptionalChain(inner) => {
                    self.emit(Op::ChainStart);
                    let saved = std::mem::take(&mut self.chain_jumps);
                    self.compile_unary(UnaryOperator::Delete, inner)?;
                    self.emit(Op::ChainEnd);
                    let jumps = std::mem::replace(&mut self.chain_jumps, saved);
                    let done = self.emit(Op::Jump(0));
                    for at in jumps {
                        self.patch_here(at);
                    }
                    // a short-circuited delete is true
                    self.emit(Op::Pop);
                    self.emit(Op::True);
                    self.patch_here(done);
                }
                Expr::Identifier(name) if self.shadowable(name) => {
                    let (depth, _, _) = self.fallback(name);
                    let name = self.name(name);
                    self.emit(Op::DeleteName { name, depth });
                }
                Expr::Identifier(name) if !self.with_objects(name).is_empty() => {
                    let objects = self.with_objects(name);
                    let ends = self.compile_with_lookups(name, &objects, |compiler, index| {
                        compiler.emit(Op::DeleteProp(index));
                    })?;
                    if self.resolve(name).is_some() {
                        self.emit(Op::False);
                    } else {
                        let index = self.name(name);
                        self.emit(Op::DeleteGlobal(index));
                    }
                    for end in ends {
                        self.patch_here(end);
                    }
                }
                Expr::Identifier(name) => {
                    if self.resolve(name).is_some() {
                        self.emit(Op::False);
                    } else {
                        let index = self.name(name);
                        self.emit(Op::DeleteGlobal(index));
                    }
                }
                other => {
                    self.compile_expression(other)?;
                    self.emit(Op::Pop);
                    self.emit(Op::True);
                }
            },
            UnaryOperator::Void => {
                self.compile_expression(argument)?;
                self.emit(Op::Pop);
                self.emit(Op::Undefined);
            }
            UnaryOperator::Not => {
                self.compile_expression(argument)?;
                self.emit(Op::Not);
            }
            UnaryOperator::Negative => {
                self.compile_expression(argument)?;
                self.emit(Op::Negate);
            }
            UnaryOperator::Positive => {
                self.compile_expression(argument)?;
                self.emit(Op::Plus);
            }
            UnaryOperator::BitNot => {
                self.compile_expression(argument)?;
                self.emit(Op::BitNot);
            }
        }
        Ok(())
    }

    // loads a reference's current value, leaving what is needed to store it back underneath
    fn compile_reference_load(&mut self, target: &Expr) -> Result<RefKind, ScriptError> {
        Ok(match target {
            Expr::Identifier(name) => {
                if self.shadowable(name) || !self.with_objects(name).is_empty() {
                    let (depth, index, kind) = self.fallback(name);
                    let name_idx = self.name(name);
                    self.emit(Op::ResolveBinding {
                        name: name_idx,
                        depth,
                        index,
                    });
                    RefKind::Binding {
                        name: name_idx,
                        depth,
                        index,
                        kind,
                    }
                } else {
                    self.compile_get_name(name)?;
                    RefKind::Name(name.clone())
                }
            }
            Expr::Member {
                object, property, ..
            } => {
                self.compile_expression(object)?;
                self.emit(Op::Dup);
                let name = self.name(property);
                self.emit(Op::GetProp { name, ic: 0 });
                RefKind::Member(name)
            }
            Expr::Index { object, index, .. } => {
                self.compile_expression(object)?;
                self.compile_expression(index)?;
                self.emit(Op::ToIndexKey);
                self.emit(Op::Dup2);
                self.emit(Op::GetIndex);
                RefKind::Index
            }
            Expr::PrivateMember { object, name, .. } => {
                self.compile_expression(object)?;
                self.compile_private_key(name)?;
                self.emit(Op::Dup2);
                self.emit(Op::GetPrivate);
                RefKind::Private
            }
            Expr::SuperMember(key) => {
                self.compile_lexical(Lexical::This, Op::This);
                match key {
                    PropertyKey::Static(name) => {
                        self.compile_super_home();
                        self.emit(Op::SuperBase);
                        let name = self.name(name);
                        // [this base] -> [this base this base] -> [this base this value]
                        self.emit(Op::Dup2);
                        self.emit(Op::GetSuper(name));
                        // -> [this base value]
                        self.emit(Op::Swap);
                        self.emit(Op::Pop);
                        RefKind::Super(name)
                    }
                    PropertyKey::Computed(key) => {
                        self.compile_expression(key)?;
                        self.compile_super_home();
                        self.emit(Op::SuperBase);
                        self.emit(Op::Swap);
                        self.emit(Op::ToPropertyKey);
                        // [this base key] -> [this base key this value] -> [this base key value]
                        self.emit(Op::Dup3);
                        self.emit(Op::GetSuperIndex);
                        self.emit(Op::Swap);
                        self.emit(Op::Pop);
                        RefKind::SuperIndex
                    }
                    PropertyKey::Private(_) => return Err(error("invalid assignment target")),
                }
            }
            _ => return Err(error("invalid assignment target")),
        })
    }

    // [reference parts..., value] -> [value], storing it into the reference
    fn compile_reference_store(&mut self, kind: &RefKind) -> Result<(), ScriptError> {
        match kind {
            RefKind::Name(name) => self.compile_set_name(name, false)?,
            RefKind::Binding {
                name,
                depth,
                index,
                kind,
            } => {
                self.emit(Op::PutBinding {
                    name: *name,
                    depth: *depth,
                    index: *index,
                    kind: *kind,
                });
            }
            RefKind::Member(name) => {
                self.emit(Op::SetProp { name: *name, ic: 0 });
            }
            RefKind::Index => {
                self.emit(Op::SetIndex);
            }
            RefKind::Private => {
                self.emit(Op::SetPrivate);
            }
            RefKind::Super(name) => {
                self.emit(Op::SetSuper(*name));
            }
            RefKind::SuperIndex => {
                self.emit(Op::SetSuperIndex);
            }
        }
        Ok(())
    }

    fn compile_assign(
        &mut self,
        operator: AssignOperator,
        target: &Pattern,
        value: &Expr,
    ) -> Result<(), ScriptError> {
        match operator {
            AssignOperator::Assign => match target {
                Pattern::Identifier(name) => {
                    if self.shadowable(name)
                        || !self.with_objects(name).is_empty()
                        || (self.state().strict && self.resolve(name).is_none())
                    {
                        let (depth, index, kind) = self.fallback(name);
                        let name_idx = self.name(name);
                        self.emit(Op::ResolveTarget {
                            name: name_idx,
                            depth,
                            index,
                        });
                        self.compile_named_expression(value, target)?;
                        self.emit(Op::PutBinding {
                            name: name_idx,
                            depth,
                            index,
                            kind,
                        });
                    } else {
                        self.compile_named_expression(value, target)?;
                        self.compile_set_name(name, false)?;
                    }
                }
                Pattern::Expression(expression) => match expression.as_ref() {
                    Expr::Identifier(name) => {
                        if self.shadowable(name)
                            || !self.with_objects(name).is_empty()
                            || (self.state().strict && self.resolve(name).is_none())
                        {
                            let (depth, index, kind) = self.fallback(name);
                            let name_idx = self.name(name);
                            self.emit(Op::ResolveTarget {
                                name: name_idx,
                                depth,
                                index,
                            });
                            self.compile_expression(value)?;
                            self.emit(Op::PutBinding {
                                name: name_idx,
                                depth,
                                index,
                                kind,
                            });
                        } else {
                            self.compile_expression(value)?;
                            self.compile_set_name(name, false)?;
                        }
                    }
                    Expr::Member {
                        object, property, ..
                    } => {
                        self.compile_expression(object)?;
                        self.compile_expression(value)?;
                        let name = self.name(property);
                        self.emit(Op::SetProp { name, ic: 0 });
                    }
                    Expr::Index { object, index, .. } => {
                        self.compile_expression(object)?;
                        self.compile_expression(index)?;
                        self.compile_expression(value)?;
                        self.emit(Op::SetIndex);
                    }
                    Expr::PrivateMember { object, name, .. } => {
                        self.compile_expression(object)?;
                        self.compile_private_key(name)?;
                        self.compile_expression(value)?;
                        self.emit(Op::SetPrivate);
                    }
                    Expr::SuperMember(PropertyKey::Static(name)) => {
                        self.compile_lexical(Lexical::This, Op::This);
                        self.compile_super_home();
                        self.emit(Op::SuperBase);
                        self.compile_expression(value)?;
                        let name = self.name(name);
                        self.emit(Op::SetSuper(name));
                    }
                    Expr::SuperMember(PropertyKey::Computed(key)) => {
                        self.compile_lexical(Lexical::This, Op::This);
                        self.compile_expression(key)?;
                        self.compile_super_home();
                        self.emit(Op::SuperBase);
                        self.emit(Op::Swap);
                        self.compile_expression(value)?;
                        self.emit(Op::SetSuperIndex);
                    }
                    _ => {
                        self.compile_expression(value)?;
                        self.emit(Op::Dup);
                        self.compile_assign_pattern(target)?;
                    }
                },
                _ => {
                    // destructuring assignment evaluates to the right-hand value
                    self.compile_expression(value)?;
                    self.emit(Op::Dup);
                    self.compile_assign_pattern(target)?;
                }
            },
            AssignOperator::Binary(binary) => {
                let Pattern::Expression(expression) = target else {
                    let Pattern::Identifier(name) = target else {
                        return Err(error("invalid compound assignment"));
                    };
                    if self.shadowable(name) || !self.with_objects(name).is_empty() {
                        let (depth, index, kind) = self.fallback(name);
                        let name_idx = self.name(name);
                        self.emit(Op::ResolveBinding {
                            name: name_idx,
                            depth,
                            index,
                        });
                        self.compile_expression(value)?;
                        self.emit(Op::Binary(binary));
                        self.emit(Op::PutBinding {
                            name: name_idx,
                            depth,
                            index,
                            kind,
                        });
                    } else {
                        self.compile_get_name(name)?;
                        self.compile_expression(value)?;
                        self.emit(Op::Binary(binary));
                        self.compile_set_name(name, false)?;
                    }
                    return Ok(());
                };
                let kind = self.compile_reference_load(expression)?;
                self.compile_expression(value)?;
                self.emit(Op::Binary(binary));
                self.compile_reference_store(&kind)?;
            }
            AssignOperator::Logical(logical) => {
                let expression = match target {
                    Pattern::Identifier(name) => Expr::Identifier(name.clone()),
                    Pattern::Expression(expression) => (**expression).clone(),
                    _ => return Err(error("invalid logical assignment")),
                };
                let kind = self.compile_reference_load(&expression)?;
                let jump = self.emit(match logical {
                    LogicalOperator::And => Op::JumpIfFalseKeep(0),
                    LogicalOperator::Or => Op::JumpIfTrueKeep(0),
                    LogicalOperator::Nullish => Op::JumpIfNotNullishKeep(0),
                });
                self.emit(Op::Pop);
                match target {
                    Pattern::Identifier(_) => self.compile_named_expression(value, target)?,
                    _ => self.compile_expression(value)?,
                }
                self.compile_reference_store(&kind)?;
                let end = self.emit(Op::Jump(0));
                self.patch_here(jump);
                // the short circuit leaves the reference parts under the kept value
                match kind {
                    RefKind::Name(_) => {}
                    RefKind::Member(_) | RefKind::Binding { .. } => {
                        self.emit(Op::Swap);
                        self.emit(Op::Pop);
                    }
                    RefKind::Index | RefKind::Private | RefKind::Super(_) => {
                        self.emit(Op::RotateDown3);
                        self.emit(Op::Pop);
                        self.emit(Op::Pop);
                    }
                    RefKind::SuperIndex => {
                        self.emit(Op::RotateDown4);
                        self.emit(Op::Pop);
                        self.emit(Op::Pop);
                        self.emit(Op::Pop);
                    }
                }
                self.patch_here(end);
            }
        }
        Ok(())
    }

    fn compile_update(
        &mut self,
        increment: bool,
        prefix: bool,
        target: &Expr,
    ) -> Result<(), ScriptError> {
        // a writable local no with object or eval can shadow steps in place
        if let Expr::Identifier(name) = target
            && !self.shadowable(name)
            && self.with_objects(name).is_empty()
            && let Some((depth, index, kind)) = self.resolve(name)
            && !matches!(
                kind,
                BindingKind::Const | BindingKind::Import | BindingKind::SelfName
            )
        {
            let name = self.name(name);
            self.emit(Op::UpdateLocal {
                depth,
                index,
                name,
                increment,
                prefix,
            });
            return Ok(());
        }
        let step = if increment {
            Op::Increment
        } else {
            Op::Decrement
        };
        let kind = self.compile_reference_load(target)?;
        self.emit(Op::ToNumeric);
        if prefix {
            self.emit(step);
            self.compile_reference_store(&kind)?;
            return Ok(());
        }
        // postfix keeps the old value: stash it below the reference parts
        let parts = match kind {
            RefKind::Name(_) => 0,
            RefKind::Member(_) | RefKind::Binding { .. } => 1,
            RefKind::Index | RefKind::Private | RefKind::Super(_) => 2,
            RefKind::SuperIndex => 3,
        };
        self.emit(Op::Dup);
        match parts {
            0 => {
                // [old old] -> [old new]
            }
            1 => {
                // [obj old old] -> [old obj old]
                self.emit(Op::RotateDown3);
            }
            2 => {
                // [obj key old old] -> [old obj key old]
                self.emit(Op::RotateDown4);
            }
            _ => {
                // [this home key old old] -> [old this home key old]
                self.emit(Op::RotateDown5);
            }
        }
        self.emit(step);
        self.compile_reference_store(&kind)?;
        self.emit(Op::Pop);
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Lexical {
    This,
    Arguments,
    NewTarget,
    Home,
    Ctor,
}

enum RefKind {
    Name(Name),
    Binding {
        name: u32,
        depth: u16,
        index: u16,
        kind: BindingKind,
    },
    Member(u32),
    Index,
    Private,
    Super(u32),
    SuperIndex,
}

// the rest list of a default derived constructor, a name no script can write
const DEFAULT_ARGUMENTS: &str = "%args";

fn default_constructor(name: &Name, derived: bool, source: (usize, usize)) -> FunctionNode {
    let (params, rest, body) = if derived {
        (
            Vec::new(),
            Some(Pattern::Identifier(DEFAULT_ARGUMENTS.into())),
            vec![Stmt::Expression(Expr::SuperCall(vec![Argument::Spread(
                Expr::Identifier(DEFAULT_ARGUMENTS.into()),
            )]))],
        )
    } else {
        (Vec::new(), None, Vec::new())
    };
    FunctionNode {
        name: Some(name.clone()),
        params,
        rest,
        body,
        kind: if derived {
            FunctionKind::DerivedConstructor
        } else {
            FunctionKind::ClassConstructor
        },
        is_async: false,
        is_generator: false,
        strict: true,
        source,
        eval_context: None,
        names_arguments: false,
    }
}

// whether binding a pattern runs code: a default or a computed key, at any depth
fn is_pure_const_default(expr: &Expr) -> bool {
    match expr {
        Expr::Number(_) | Expr::String(_) | Expr::Bool(_) | Expr::Null => true,
        Expr::Unary { operator, argument } => {
            matches!(
                operator,
                UnaryOperator::Not
                    | UnaryOperator::Negative
                    | UnaryOperator::Positive
                    | UnaryOperator::BitNot
                    | UnaryOperator::Void
            ) && is_pure_const_default(argument)
        }
        Expr::Array(elements) => elements.iter().all(|el| match el {
            ArrayElement::Hole => true,
            ArrayElement::Item(item) => is_pure_const_default(item),
            ArrayElement::Spread(_) => false,
        }),
        Expr::Object(properties) => properties.iter().all(|prop| match prop {
            ObjectProperty::Value(PropertyKey::Static(_), value) => is_pure_const_default(value),
            _ => false,
        }),
        _ => false,
    }
}

fn is_fast_param_pattern(pattern: &Pattern) -> bool {
    match pattern {
        Pattern::Identifier(_) => true,
        Pattern::Expression(_) => false,
        Pattern::Default { target, default } => {
            is_fast_param_pattern(target) && is_pure_const_default(default)
        }
        Pattern::Object { properties, rest } => {
            properties.iter().all(|(key, value)| {
                matches!(key, PropertyKey::Static(_)) && is_fast_param_pattern(value)
            }) && rest
                .as_deref()
                .is_none_or(|r| matches!(r, Pattern::Identifier(_)))
        }
        Pattern::Array { elements, rest } => {
            elements.iter().flatten().all(is_fast_param_pattern)
                && rest
                    .as_deref()
                    .is_none_or(|r| matches!(r, Pattern::Identifier(_)))
        }
    }
}

fn is_fast_param_structure(pattern: &Pattern) -> bool {
    match pattern {
        Pattern::Identifier(_) => true,
        Pattern::Expression(_) => false,
        Pattern::Default { target, .. } => is_fast_param_structure(target),
        Pattern::Object { properties, rest } => {
            properties.iter().all(|(key, value)| {
                matches!(key, PropertyKey::Static(_)) && is_fast_param_structure(value)
            }) && rest
                .as_deref()
                .is_none_or(|r| matches!(r, Pattern::Identifier(_)))
        }
        Pattern::Array { elements, rest } => {
            elements.iter().flatten().all(is_fast_param_structure)
                && rest
                    .as_deref()
                    .is_none_or(|r| matches!(r, Pattern::Identifier(_)))
        }
    }
}

fn collect_nested_function_names(statements: &[Stmt], out: &mut Vec<Name>) {
    for stmt in statements {
        match stmt {
            Stmt::Function(f) => {
                if let Some(name) = &f.name {
                    out.push(name.clone());
                }
            }
            Stmt::Block(body) => collect_nested_function_names(body, out),
            Stmt::If {
                consequent,
                alternate,
                ..
            } => {
                collect_nested_function_names(std::slice::from_ref(consequent), out);
                if let Some(alt) = alternate {
                    collect_nested_function_names(std::slice::from_ref(alt), out);
                }
            }
            Stmt::Labeled { body, .. }
            | Stmt::While { body, .. }
            | Stmt::DoWhile { body, .. }
            | Stmt::With { body, .. }
            | Stmt::For { body, .. }
            | Stmt::ForIn { body, .. }
            | Stmt::ForOf { body, .. } => {
                collect_nested_function_names(std::slice::from_ref(body), out);
            }
            Stmt::Switch { cases, .. } => {
                for case in cases {
                    collect_nested_function_names(&case.body, out);
                }
            }
            Stmt::Try {
                block,
                handler,
                finalizer,
            } => {
                collect_nested_function_names(block, out);
                if let Some(h) = handler {
                    collect_nested_function_names(&h.body, out);
                }
                if let Some(fin) = finalizer {
                    collect_nested_function_names(fin, out);
                }
            }
            _ => {}
        }
    }
}

fn pattern_defaults_safe(pattern: &Pattern, forbidden: &[Name]) -> bool {
    match pattern {
        Pattern::Identifier(_) => true,
        Pattern::Expression(_) => false,
        Pattern::Default { target, default } => {
            if !pattern_defaults_safe(target, forbidden) {
                return false;
            }
            if is_pure_const_default(default) {
                return true;
            }
            let mut safe = true;
            let mut check = |expr: &Expr| {
                if !safe {
                    return;
                }
                match expr {
                    Expr::Function(_)
                    | Expr::Class(_)
                    | Expr::Assign { .. }
                    | Expr::Update { .. }
                    | Expr::Yield { .. }
                    | Expr::Await(_) => safe = false,
                    Expr::Object(props)
                        if props
                            .iter()
                            .any(|p| matches!(p, ObjectProperty::Method { .. })) =>
                    {
                        safe = false;
                    }
                    Expr::Call {
                        callee,
                        optional: false,
                        ..
                    } if matches!(&**callee, Expr::Identifier(name) if &**name == "eval") => {
                        safe = false;
                    }
                    Expr::Identifier(name) if forbidden.iter().any(|f| f == name) => {
                        safe = false;
                    }
                    _ => {}
                }
            };
            walk_expression(default, &mut check);
            safe
        }
        Pattern::Object { properties, rest } => {
            properties
                .iter()
                .all(|(_, value)| pattern_defaults_safe(value, forbidden))
                && rest
                    .as_deref()
                    .is_none_or(|r| pattern_defaults_safe(r, forbidden))
        }
        Pattern::Array { elements, rest } => {
            elements
                .iter()
                .flatten()
                .all(|el| pattern_defaults_safe(el, forbidden))
                && rest
                    .as_deref()
                    .is_none_or(|r| pattern_defaults_safe(r, forbidden))
        }
    }
}

fn is_safe_fast_params(params: &[Pattern], rest: Option<&Pattern>, body: &[Stmt]) -> bool {
    if params.iter().all(is_fast_param_pattern) {
        return true;
    }
    if !params.iter().all(is_fast_param_structure) {
        return false;
    }
    let mut body_declared = Vec::new();
    collect_var_names(body, &mut body_declared);
    for (name, _) in lexical_declarations(body) {
        body_declared.push(name);
    }
    collect_nested_function_names(body, &mut body_declared);
    let mut per_param: Vec<Vec<Name>> = Vec::with_capacity(params.len());
    for param in params {
        let mut names = Vec::new();
        bound_names(param, &mut names);
        per_param.push(names);
    }
    let mut rest_names = Vec::new();
    if let Some(rest) = rest {
        bound_names(rest, &mut rest_names);
    }
    let mut forbidden = Vec::new();
    for (pos, param) in params.iter().enumerate() {
        forbidden.clear();
        forbidden.extend(body_declared.iter().cloned());
        for later in &per_param[pos..] {
            forbidden.extend(later.iter().cloned());
        }
        forbidden.extend(rest_names.iter().cloned());
        if !pattern_defaults_safe(param, &forbidden) {
            return false;
        }
    }
    true
}

// whether nothing a function declares can take the place of its own name, which may then
// share the function scope instead of needing a scope around it
fn self_name_unshadowed(name: &Name, function: &FunctionNode) -> bool {
    if &**name == "arguments" || function.eval_context.is_some() {
        return false;
    }
    let mut declared = Vec::new();
    for param in function.params.iter().chain(function.rest.as_ref()) {
        bound_names(param, &mut declared);
    }
    collect_var_names(&function.body, &mut declared);
    collect_nested_function_names(&function.body, &mut declared);
    !declared.contains(name)
        && !lexical_declarations(&function.body)
            .iter()
            .any(|(declared, _)| declared == name)
}

fn params_bound_names_unique(params: &[Pattern], rest: Option<&Pattern>) -> bool {
    let mut names = Vec::new();
    for param in params {
        bound_names(param, &mut names);
    }
    if let Some(rest) = rest {
        bound_names(rest, &mut names);
    }
    for i in 0..names.len() {
        for j in (i + 1)..names.len() {
            if names[i] == names[j] {
                return false;
            }
        }
    }
    true
}

fn contains_expression(pattern: &Pattern) -> bool {
    match pattern {
        Pattern::Identifier(_) => false,
        Pattern::Default { .. } | Pattern::Expression(_) => true,
        Pattern::Object { properties, rest } => {
            properties.iter().any(|(key, value)| {
                matches!(key, PropertyKey::Computed(_)) || contains_expression(value)
            }) || rest.as_deref().is_some_and(contains_expression)
        }
        Pattern::Array { elements, rest } => {
            elements.iter().flatten().any(contains_expression)
                || rest.as_deref().is_some_and(contains_expression)
        }
    }
}

fn walk_pattern(pattern: &Pattern, visit: &mut dyn FnMut(&Expr)) {
    match pattern {
        Pattern::Identifier(_) => {}
        Pattern::Expression(expression) => walk_expression(expression, visit),
        Pattern::Object { properties, rest } => {
            for (key, value) in properties {
                if let PropertyKey::Computed(key) = key {
                    walk_expression(key, visit);
                }
                walk_pattern(value, visit);
            }
            if let Some(rest) = rest {
                walk_pattern(rest, visit);
            }
        }
        Pattern::Array { elements, rest } => {
            for element in elements.iter().flatten() {
                walk_pattern(element, visit);
            }
            if let Some(rest) = rest {
                walk_pattern(rest, visit);
            }
        }
        Pattern::Default { target, default } => {
            walk_pattern(target, visit);
            walk_expression(default, visit);
        }
    }
}

fn walk_statement(statement: &Stmt, visit: &mut dyn FnMut(&Expr)) {
    match statement {
        Stmt::Expression(expression) | Stmt::Throw(expression) => {
            walk_expression(expression, visit)
        }
        Stmt::Return(Some(expression)) => walk_expression(expression, visit),
        Stmt::Block(body) => body
            .iter()
            .for_each(|statement| walk_statement(statement, visit)),
        Stmt::Declaration { declarators, .. } => {
            for declarator in declarators {
                walk_pattern(&declarator.target, visit);
                if let Some(init) = &declarator.init {
                    walk_expression(init, visit);
                }
            }
        }
        Stmt::If {
            test,
            consequent,
            alternate,
        } => {
            walk_expression(test, visit);
            walk_statement(consequent, visit);
            if let Some(alternate) = alternate {
                walk_statement(alternate, visit);
            }
        }
        Stmt::For {
            init,
            test,
            update,
            body,
        } => {
            match init {
                Some(ForInit::Expression(expression)) => walk_expression(expression, visit),
                Some(ForInit::Declaration { declarators, .. }) => {
                    for declarator in declarators {
                        if let Some(init) = &declarator.init {
                            walk_expression(init, visit);
                        }
                    }
                }
                None => {}
            }
            if let Some(test) = test {
                walk_expression(test, visit);
            }
            if let Some(update) = update {
                walk_expression(update, visit);
            }
            walk_statement(body, visit);
        }
        Stmt::ForIn { right, body, .. } | Stmt::ForOf { right, body, .. } => {
            walk_expression(right, visit);
            walk_statement(body, visit);
        }
        Stmt::While { test, body }
        | Stmt::DoWhile { body, test }
        | Stmt::With { object: test, body } => {
            walk_expression(test, visit);
            walk_statement(body, visit);
        }
        Stmt::Switch {
            discriminant,
            cases,
        } => {
            walk_expression(discriminant, visit);
            for case in cases {
                if let Some(test) = &case.test {
                    walk_expression(test, visit);
                }
                case.body
                    .iter()
                    .for_each(|statement| walk_statement(statement, visit));
            }
        }
        Stmt::Labeled { body, .. } => walk_statement(body, visit),
        Stmt::Try {
            block,
            handler,
            finalizer,
        } => {
            block
                .iter()
                .for_each(|statement| walk_statement(statement, visit));
            if let Some(handler) = handler {
                handler
                    .body
                    .iter()
                    .for_each(|statement| walk_statement(statement, visit));
            }
            if let Some(finalizer) = finalizer {
                finalizer
                    .iter()
                    .for_each(|statement| walk_statement(statement, visit));
            }
        }
        _ => {}
    }
}

fn walk_expression(expression: &Expr, visit: &mut dyn FnMut(&Expr)) {
    visit(expression);
    let mut children: Vec<&Expr> = Vec::new();
    match expression {
        Expr::Function(function) if function.kind == FunctionKind::Arrow => {
            function
                .body
                .iter()
                .for_each(|statement| walk_statement(statement, visit));
        }
        Expr::Template { expressions, .. } => children.extend(expressions),
        Expr::TaggedTemplate {
            tag, expressions, ..
        } => {
            children.push(tag);
            children.extend(expressions);
        }
        Expr::Array(elements) => {
            for element in elements {
                match element {
                    ArrayElement::Item(item) | ArrayElement::Spread(item) => children.push(item),
                    ArrayElement::Hole => {}
                }
            }
        }
        Expr::Object(properties) => {
            for property in properties {
                match property {
                    ObjectProperty::Value(key, value) => {
                        if let PropertyKey::Computed(key) = key {
                            children.push(key);
                        }
                        children.push(value);
                    }
                    ObjectProperty::Spread(value)
                    | ObjectProperty::Prototype(value)
                    | ObjectProperty::CoverInit(_, value) => children.push(value),
                    ObjectProperty::Method { key, .. } => {
                        if let PropertyKey::Computed(key) = key {
                            children.push(key);
                        }
                    }
                }
            }
        }
        Expr::Unary { argument, .. } | Expr::Await(argument) => children.push(argument),
        Expr::Update { target, .. } => children.push(target),
        Expr::Binary { left, right, .. } | Expr::Logical { left, right, .. } => {
            children.push(left);
            children.push(right);
        }
        Expr::Assign { target, value, .. } => {
            walk_pattern(target, visit);
            children.push(value);
        }
        Expr::Conditional {
            test,
            consequent,
            alternate,
        } => {
            children.push(test);
            children.push(consequent);
            children.push(alternate);
        }
        Expr::Call {
            callee, arguments, ..
        }
        | Expr::New { callee, arguments } => {
            children.push(callee);
            for argument in arguments {
                match argument {
                    Argument::Value(value) | Argument::Spread(value) => children.push(value),
                }
            }
        }
        Expr::SuperCall(arguments) => {
            for argument in arguments {
                match argument {
                    Argument::Value(value) | Argument::Spread(value) => children.push(value),
                }
            }
        }
        Expr::Member { object, .. }
        | Expr::PrivateMember { object, .. }
        | Expr::PrivateIn { object, .. } => children.push(object),
        Expr::Index { object, index, .. } => {
            children.push(object);
            children.push(index);
        }
        Expr::SuperMember(PropertyKey::Computed(key)) => children.push(key),
        Expr::OptionalChain(inner) => children.push(inner),
        Expr::Sequence(expressions) | Expr::Disposal(_, expressions) => {
            children.extend(expressions)
        }
        Expr::Yield {
            argument: Some(argument),
            ..
        } => children.push(argument),
        Expr::DynamicImport {
            specifier, options, ..
        } => {
            children.push(specifier);
            if let Some(options) = options {
                children.push(options);
            }
        }
        Expr::Class(class) => {
            if let Some(superclass) = &class.superclass {
                children.push(superclass);
            }
        }
        _ => {}
    }
    for child in children {
        walk_expression(child, visit);
    }
}

fn is_fusable_compare(op: BinaryOperator) -> bool {
    matches!(
        op,
        BinaryOperator::Less
            | BinaryOperator::LessEqual
            | BinaryOperator::Greater
            | BinaryOperator::GreaterEqual
            | BinaryOperator::StrictEqual
            | BinaryOperator::StrictNotEqual
            | BinaryOperator::Equal
            | BinaryOperator::NotEqual
    )
}

fn mark_op_targets(op: Op, barrier: &mut [bool]) {
    let mut mark = |target: u32| {
        if target != NO_TARGET && (target as usize) < barrier.len() {
            barrier[target as usize] = true;
        }
    };
    match op {
        Op::Jump(t)
        | Op::JumpIfFalse(t)
        | Op::JumpIfTrue(t)
        | Op::JumpIfFalseKeep(t)
        | Op::JumpIfTrueKeep(t)
        | Op::JumpIfNotNullishKeep(t)
        | Op::JumpIfNotUndefined(t)
        | Op::JumpIfNullishChain(t)
        | Op::IterStep(t)
        | Op::IterResultUnpack(t)
        | Op::ForInNext(t)
        | Op::DelegateStep(t)
        | Op::DelegateUnpack(t)
        | Op::Exit { target: t, .. }
        | Op::JumpIfRegFalse { target: t, .. }
        | Op::JumpIfRegTrue { target: t, .. }
        | Op::JumpIfNotCompare { target: t, .. }
        | Op::JumpIfNotCompareRegs { target: t, .. } => mark(t),
        Op::PushHandler { catch, finally } => {
            mark(catch);
            mark(finally);
        }
        _ => {}
    }
}

fn remap_op_targets(op: &mut Op, remap: &[u32]) {
    let fix = |target: &mut u32| {
        if *target != NO_TARGET {
            *target = remap[*target as usize];
        }
    };
    match op {
        Op::Jump(t)
        | Op::JumpIfFalse(t)
        | Op::JumpIfTrue(t)
        | Op::JumpIfFalseKeep(t)
        | Op::JumpIfTrueKeep(t)
        | Op::JumpIfNotNullishKeep(t)
        | Op::JumpIfNotUndefined(t)
        | Op::JumpIfNullishChain(t)
        | Op::IterStep(t)
        | Op::IterResultUnpack(t)
        | Op::ForInNext(t)
        | Op::DelegateStep(t)
        | Op::DelegateUnpack(t)
        | Op::Exit { target: t, .. }
        | Op::JumpIfRegFalse { target: t, .. }
        | Op::JumpIfRegTrue { target: t, .. }
        | Op::JumpIfNotCompare { target: t, .. }
        | Op::JumpIfNotCompareRegs { target: t, .. } => fix(t),
        Op::PushHandler { catch, finally } => {
            fix(catch);
            fix(finally);
        }
        _ => {}
    }
}

// checks whether a compiled child (or any descendant) touches the scope at target_depth
// relative to the closure.scope it receives, or uses dynamic scope ops that could
fn captures_scope_at(code: &Code, target_depth: u16) -> bool {
    if code.captures_nothing {
        return false;
    }
    if code.is_script || code.self_scope.is_some() {
        return true;
    }
    let check_depth = if code.uses_regs {
        target_depth
    } else {
        target_depth.saturating_add(1)
    };
    let mut nested = 0u16;
    for &op in code.ops.iter() {
        match op {
            Op::PushScope(_) | Op::PushVarScope(_) => {
                nested = nested.saturating_add(1);
            }
            Op::PopScope => {
                nested = nested.saturating_sub(1);
            }
            Op::Class { .. }
            | Op::CallEval(_)
            | Op::CallEvalSpread
            | Op::TailCallEval(_)
            | Op::TailCallEvalSpread
            | Op::GetName { .. }
            | Op::SetName { .. }
            | Op::ResolveBinding { .. }
            | Op::ResolveTarget { .. }
            | Op::PutBinding { .. }
            | Op::TypeofName { .. }
            | Op::DeleteName { .. }
            | Op::CalleeName { .. }
            | Op::SuperCall(_)
            | Op::SuperCallSpread => return true,
            Op::GetLocal { depth, .. }
            | Op::SetLocal { depth, .. }
            | Op::InitLocal { depth, .. }
            | Op::UpdateLocal { depth, .. }
            | Op::GetLocalProp { depth, .. }
            | Op::GetLocalMethod { depth, .. }
            | Op::SetLocalPop { depth, .. }
            | Op::UpdateLocalPop { depth, .. }
                if depth == check_depth.saturating_add(nested) =>
            {
                return true;
            }
            Op::Closure(index)
                if captures_scope_at(
                    &code.children[index as usize],
                    check_depth.saturating_add(nested),
                ) =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

fn compute_max_scope_depth(ops: &[Op]) -> u8 {
    let mut max_depth = 0u8;
    for &op in ops {
        match op {
            Op::GetLocal { depth, .. }
            | Op::SetLocal { depth, .. }
            | Op::SetLocalPop { depth, .. }
            | Op::InitLocal { depth, .. }
            | Op::UpdateLocal { depth, .. }
            | Op::UpdateLocalPop { depth, .. }
            | Op::GetLocalProp { depth, .. }
            | Op::GetLocalMethod { depth, .. }
                if depth != GLOBAL =>
            {
                let d = depth.saturating_add(1).min(6) as u8;
                max_depth = max_depth.max(d);
            }
            Op::InitThisSlot(_)
            | Op::InitSelfSlot(_)
            | Op::Uninitialize { .. }
            | Op::CloneScope
            | Op::PushScope(_)
            | Op::PushVarScope(_) => {
                max_depth = max_depth.max(1);
            }
            _ => {}
        }
    }
    max_depth
}

// decrements captured ancestor scope depths past an elided register-only parent scope
fn shift_captured_depths(code: &mut Code, above_depth: u16) {
    if code.captures_nothing {
        return;
    }
    let threshold = if code.uses_regs {
        above_depth
    } else {
        above_depth.saturating_add(1)
    };
    let mut nested = 0u16;
    for op in Rc::get_mut(&mut code.ops).expect("compiled ops are unique") {
        match op {
            Op::PushScope(_) | Op::PushVarScope(_) => {
                nested = nested.saturating_add(1);
            }
            Op::PopScope => {
                nested = nested.saturating_sub(1);
            }
            Op::GetLocal { depth, .. }
            | Op::SetLocal { depth, .. }
            | Op::InitLocal { depth, .. }
            | Op::UpdateLocal { depth, .. }
            | Op::GetLocalProp { depth, .. }
            | Op::GetLocalMethod { depth, .. }
            | Op::SetLocalPop { depth, .. }
            | Op::UpdateLocalPop { depth, .. }
                if *depth > threshold.saturating_add(nested) && *depth != GLOBAL =>
            {
                *depth -= 1;
            }
            Op::Closure(index) => {
                let child = &mut code.children[*index as usize];
                if !child.captures_nothing {
                    let child_mut = Rc::get_mut(child).expect("compiled child code is unique");
                    shift_captured_depths(child_mut, threshold.saturating_add(nested));
                }
            }
            _ => {}
        }
    }
    code.max_scope_depth = compute_max_scope_depth(&code.ops);
}

fn is_split_regex_pop(
    ops: &[Op],
    barrier: &[bool],
    names: &[Name],
    at: usize,
) -> Option<(u32, u32)> {
    if at + 7 > ops.len() || (at + 1..at + 7).any(|k| barrier[k]) {
        return None;
    }
    match (
        ops[at],
        ops[at + 1],
        ops[at + 2],
        ops[at + 3],
        ops[at + 4],
        ops[at + 5],
        ops[at + 6],
    ) {
        (
            Op::Dup,
            Op::GetProp {
                name: split_name, ..
            },
            Op::Regex { pattern, flags },
            Op::CallMethod(1),
            Op::Dup,
            Op::GetProp { name: pop_name, .. },
            Op::CallMethod(0),
        ) if &*names[split_name as usize] == "split" && &*names[pop_name as usize] == "pop" => {
            Some((pattern, flags))
        }
        _ => None,
    }
}

// fuses common straight-line instruction pairs/triples without crossing jump or breakpoint targets
fn fuse_ops(ops: &mut Vec<Op>, entry: usize, positions: &mut [(u32, u32)], names: &[Name]) {
    let len = ops.len();
    if len <= entry + 1 {
        return;
    }
    let mut barrier = vec![false; len + 1];
    barrier[0] = true;
    barrier[entry.min(len)] = true;
    barrier[len] = true;
    for &(pc, _) in positions.iter() {
        if (pc as usize) < len {
            barrier[pc as usize] = true;
        }
    }
    for &op in ops.iter() {
        mark_op_targets(op, &mut barrier);
    }

    let mut out = Vec::with_capacity(len);
    let mut remap = vec![0u32; len + 1];
    let mut i = 0;
    while i < entry && i < len {
        remap[i] = out.len() as u32;
        out.push(ops[i]);
        i += 1;
    }
    while i < len {
        remap[i] = out.len() as u32;
        if let Some((pattern, flags)) = is_split_regex_pop(ops, &barrier, names, i) {
            out.push(Op::SplitRegexPop {
                pattern,
                flags,
                cache: 0,
            });
            for k in 1..7 {
                remap[i + k] = out.len() as u32;
            }
            i += 7;
            continue;
        }
        let can2 = i + 2 <= len && !barrier[i + 1];
        let can3 = can2 && i + 3 <= len && !barrier[i + 2];
        let can4 = can3 && i + 4 <= len && !barrier[i + 3];

        // 4-op fusion: GetReg + GetReg + Binary(cmp) + JumpIfFalse
        if can4
            && let (
                Op::GetReg { reg: left, .. },
                Op::GetReg { reg: right, .. },
                Op::Binary(op),
                Op::JumpIfFalse(target),
            ) = (ops[i], ops[i + 1], ops[i + 2], ops[i + 3])
            && is_fusable_compare(op)
        {
            out.push(Op::JumpIfNotCompareRegs {
                left,
                right,
                op,
                target,
            });
            remap[i + 1] = out.len() as u32;
            remap[i + 2] = out.len() as u32;
            remap[i + 3] = out.len() as u32;
            i += 4;
            continue;
        }

        // 3-op fusions
        if can3 {
            let fused3 = match (ops[i], ops[i + 1], ops[i + 2]) {
                (Op::GetReg { reg, .. }, Op::Dup, Op::GetProp { name, ic })
                    if is_split_regex_pop(ops, &barrier, names, i + 1).is_none() =>
                {
                    Some(Op::GetRegMethod { reg, name, ic })
                }
                (Op::GetLocal { depth, index, .. }, Op::Dup, Op::GetProp { name, ic })
                    if is_split_regex_pop(ops, &barrier, names, i + 1).is_none() =>
                {
                    Some(Op::GetLocalMethod {
                        depth,
                        index,
                        name,
                        ic,
                    })
                }
                (Op::GetReg { reg: left, .. }, Op::GetReg { reg: right, .. }, Op::Binary(op)) => {
                    Some(Op::BinaryRegs { left, right, op })
                }
                (Op::GetReg { reg: array, .. }, Op::GetReg { reg: index, .. }, Op::GetIndex) => {
                    Some(Op::GetRegIndex { array, index })
                }
                _ => None,
            };
            if let Some(fused) = fused3 {
                out.push(fused);
                remap[i + 1] = out.len() as u32;
                remap[i + 2] = out.len() as u32;
                i += 3;
                continue;
            }
        }

        // 2-op fusions
        if can2 {
            let fused2 = match (ops[i], ops[i + 1]) {
                (Op::GetReg { reg, .. }, Op::GetProp { name, ic }) => {
                    Some(Op::GetRegProp { reg, name, ic })
                }
                (Op::GetLocal { depth, index, .. }, Op::GetProp { name, ic }) => {
                    Some(Op::GetLocalProp {
                        depth,
                        index,
                        name,
                        ic,
                    })
                }
                (Op::SetReg { reg, .. }, Op::Pop) => Some(Op::SetRegPop { reg }),
                (Op::SetLocal { depth, index, .. }, Op::Pop) => {
                    Some(Op::SetLocalPop { depth, index })
                }
                (Op::SetProp { name, ic }, Op::Pop) => Some(Op::SetPropPop { name, ic }),
                (Op::SetIndex, Op::Pop) => Some(Op::SetIndexPop),
                (Op::UpdateReg { reg, increment, .. }, Op::Pop) => {
                    Some(Op::UpdateRegPop { reg, increment })
                }
                (
                    Op::UpdateLocal {
                        depth,
                        index,
                        increment,
                        ..
                    },
                    Op::Pop,
                ) => Some(Op::UpdateLocalPop {
                    depth,
                    index,
                    increment,
                }),
                (Op::GetReg { reg, .. }, Op::JumpIfFalse(target)) => {
                    Some(Op::JumpIfRegFalse { reg, target })
                }
                (Op::GetReg { reg, .. }, Op::JumpIfTrue(target)) => {
                    Some(Op::JumpIfRegTrue { reg, target })
                }
                (Op::Binary(op), Op::JumpIfFalse(target)) if is_fusable_compare(op) => {
                    Some(Op::JumpIfNotCompare { op, target })
                }
                _ => None,
            };
            if let Some(fused) = fused2 {
                out.push(fused);
                remap[i + 1] = out.len() as u32;
                i += 2;
                continue;
            }
        }

        out.push(ops[i]);
        i += 1;
    }
    remap[len] = out.len() as u32;

    if out.len() == len {
        return;
    }
    for op in &mut out {
        remap_op_targets(op, &remap);
    }
    for (pc, _) in positions.iter_mut() {
        *pc = remap[*pc as usize];
    }
    *ops = out;
}

fn op_max_push(op: Op) -> u32 {
    match op {
        Op::Dup3 | Op::GetRegMethod { .. } | Op::GetLocalMethod { .. } => 3,
        Op::Dup2
        | Op::CalleeName { .. }
        | Op::ResolveBinding { .. }
        | Op::Class { .. }
        | Op::WithHas(_)
        | Op::GetRegProp { .. }
        | Op::GetLocalProp { .. } => 2,
        Op::Undefined
        | Op::Uninitialized
        | Op::ResolveTarget { .. }
        | Op::Null
        | Op::True
        | Op::False
        | Op::Number(_)
        | Op::BigInt(_)
        | Op::String(_)
        | Op::Regex { .. }
        | Op::TemplateObject(_)
        | Op::Dup
        | Op::Home
        | Op::GetLocal { .. }
        | Op::UpdateLocal { .. }
        | Op::GetReg { .. }
        | Op::UpdateReg { .. }
        | Op::GetGlobal(_)
        | Op::GetName { .. }
        | Op::TypeofName { .. }
        | Op::DeleteName { .. }
        | Op::TypeofGlobal(_)
        | Op::DeleteGlobal(_)
        | Op::This
        | Op::GlobalThis
        | Op::NewTarget
        | Op::ImportMeta
        | Op::NewObject
        | Op::NewArray
        | Op::MakeArray(0)
        | Op::GetProp { .. }
        | Op::WithGet(_)
        | Op::GetRegIndex { .. }
        | Op::BinaryRegs { .. }
        | Op::SplitRegexPop { .. }
        | Op::Closure(_)
        | Op::NewPrivateName(_)
        | Op::IterValue
        | Op::IterRest
        | Op::IterStep(_)
        | Op::AsyncIterNext
        | Op::ForInNext(_)
        | Op::GetSuper(_)
        | Op::GetSuperIndex
        | Op::DelegateCall
        | Op::DelegateUnpack(_)
        | Op::DelegateStep(_)
        | Op::Yield
        | Op::YieldDelegating
        | Op::Await => 1,
        _ => 0,
    }
}

fn compute_max_pushes(ops: &[Op]) -> u32 {
    let mut total = 16u32;
    for &op in ops {
        total = total.saturating_add(op_max_push(op));
    }
    total
}

enum PreparedTarget {
    Binding {
        ref_temp: Name,
        name: u32,
        depth: u16,
        index: u16,
        kind: BindingKind,
    },
    Member {
        object: Name,
        property: u32,
    },
    Index {
        object: Name,
        key: Name,
    },
    Private {
        object: Name,
        key: Name,
    },
    SuperStatic {
        this: Name,
        base: Name,
        property: u32,
    },
    SuperComputed {
        this: Name,
        base: Name,
        key: Name,
    },
}

fn is_disposal_end_expr(expr: &Expr) -> bool {
    match expr {
        Expr::Disposal(Disposal::End { .. }, _) => true,
        Expr::Await(inner) => matches!(inner.as_ref(), Expr::Disposal(Disposal::End { .. }, _)),
        _ => false,
    }
}

fn is_using_finalizer(finalizer: Option<&[Stmt]>) -> bool {
    matches!(
        finalizer,
        Some([Stmt::Expression(expr)]) if is_disposal_end_expr(expr)
    )
}

const CODE_CACHE_MIN_BYTES: usize = 64;
const CODE_CACHE_MAX_BYTES: usize = 16 * 1024 * 1024;
const CODE_CACHE_MAX_ENTRIES: usize = 256;
// a source shorter than this is compiled sooner than a thread starts
const APART_MIN_BYTES: usize = 8 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct CodeCacheKey {
    hash: u64,
    len: usize,
    is_module: bool,
}

enum CachedTemplate {
    Script(Rc<Code>),
    Module(Box<ModuleCode>),
}

impl CachedTemplate {
    fn text(&self) -> &Rc<str> {
        match self {
            Self::Script(code) => &code.text,
            Self::Module(module) => &module.code.text,
        }
    }
}

struct CodeCache {
    entries: HashMap<CodeCacheKey, CachedTemplate>,
    order: std::collections::VecDeque<CodeCacheKey>,
    bytes: usize,
}

impl CodeCache {
    fn new() -> Self {
        Self {
            entries: HashMap::default(),
            order: std::collections::VecDeque::new(),
            bytes: 0,
        }
    }

    fn get(&self, key: CodeCacheKey, source: &str) -> Option<&CachedTemplate> {
        self.entries
            .get(&key)
            .filter(|template| template.text().as_ref() == source)
    }

    fn insert(&mut self, key: CodeCacheKey, template: CachedTemplate) {
        let len = key.len;
        if len > CODE_CACHE_MAX_BYTES {
            return;
        }
        if let Some(previous) = self.entries.remove(&key) {
            self.bytes -= previous.text().len();
            self.order.retain(|existing| *existing != key);
        }
        while self.entries.len() >= CODE_CACHE_MAX_ENTRIES
            || self.bytes.saturating_add(len) > CODE_CACHE_MAX_BYTES
        {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(removed) = self.entries.remove(&oldest) {
                self.bytes -= removed.text().len();
            }
        }
        self.bytes += len;
        self.order.push_back(key);
        self.entries.insert(key, template);
    }
}

fn cache_key(source: &str, is_module: bool) -> CodeCacheKey {
    use std::hash::Hasher;
    let mut hasher = crate::hashing::Fast::default();
    hasher.write(source.as_bytes());
    CodeCacheKey {
        hash: hasher.finish(),
        len: source.len(),
        is_module,
    }
}

thread_local! {
    static CODE_CACHE: std::cell::RefCell<CodeCache> = std::cell::RefCell::new(CodeCache::new());
}

pub(super) fn clear_code_cache() {
    CODE_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        cache.entries.clear();
        cache.entries.shrink_to_fit();
        cache.order.clear();
        cache.order.shrink_to_fit();
        cache.bytes = 0;
    });
}

// what another thread compiled of a script the page's own is about to run
pub(super) struct Ready {
    key: CodeCacheKey,
    template: CachedTemplate,
}

// safety: the thread that made it has ended, and with it all that shared a count with a template
unsafe impl Send for Ready {}

// compiles a source on a thread of its own, which is gone once this returns. a source that may
// be a module is one when it is no script; one that is neither is left for the page to refuse
pub(super) fn compile_apart(source: String, may_be_module: bool) -> Option<Ready> {
    if !(APART_MIN_BYTES..=CODE_CACHE_MAX_BYTES).contains(&source.len()) {
        return None;
    }
    let compile = move || {
        let script = super::parser::parse_script(&source)
            .and_then(|script| Compiler::new(&source).compile_script(&script));
        let template = match script {
            Ok(code) => CachedTemplate::Script(code),
            Err(_) if may_be_module => {
                let module = super::parser::parse_module(&source).ok()?;
                let code = Compiler::new(&source).compile_module(&module).ok()?;
                CachedTemplate::Module(Box::new(code))
            }
            Err(_) => return None,
        };
        let key = cache_key(&source, matches!(template, CachedTemplate::Module(_)));
        Some(Ready { key, template })
    };
    std::thread::Builder::new()
        .name("script compile".to_string())
        .stack_size(crate::host::ENGINE_STACK)
        .spawn(compile)
        .ok()?
        .join()
        .ok()?
}

// has the next run of a source another thread compiled find it done
pub(super) fn keep_ready(ready: Ready) {
    CODE_CACHE.with(|cache| cache.borrow_mut().insert(ready.key, ready.template));
}

pub(super) fn compile_script_cached(source: &str) -> Result<Rc<Code>, ScriptError> {
    if source.len() < CODE_CACHE_MIN_BYTES || source.len() > CODE_CACHE_MAX_BYTES {
        let script = {
            let _profile = crate::profile::scope("script: parse");
            super::parser::parse_script(source)?
        };
        let _profile = crate::profile::scope("script: compile");
        return Compiler::new(source).compile_script(&script);
    }
    let key = cache_key(source, false);
    if let Some(copy) = CODE_CACHE.with(|cache| {
        let cache = cache.borrow();
        let Some(CachedTemplate::Script(template)) = cache.get(key, source) else {
            return None;
        };
        let text: Rc<str> = Rc::from(source);
        Some(template.fresh_copy(&text))
    }) {
        crate::profile::count("script: compile cache hit");
        return Ok(copy);
    }
    let script = {
        let _profile = crate::profile::scope("script: parse");
        super::parser::parse_script(source)?
    };
    let template = {
        let _profile = crate::profile::scope("script: compile");
        Compiler::new(source).compile_script(&script)?
    };
    // reuse template.text on first compile; cache hits allocate fresh text for debugger isolation
    let copy = template.fresh_copy(&template.text);
    CODE_CACHE.with(|cache| {
        cache
            .borrow_mut()
            .insert(key, CachedTemplate::Script(template))
    });
    Ok(copy)
}

pub(super) fn compile_module_cached(source: &str) -> Result<ModuleCode, ScriptError> {
    if source.len() < CODE_CACHE_MIN_BYTES || source.len() > CODE_CACHE_MAX_BYTES {
        let module = {
            let _profile = crate::profile::scope("script: parse");
            super::parser::parse_module(source)?
        };
        let _profile = crate::profile::scope("script: compile");
        return Compiler::new(source).compile_module(&module);
    }
    let key = cache_key(source, true);
    if let Some(copy) = CODE_CACHE.with(|cache| {
        let cache = cache.borrow();
        let Some(CachedTemplate::Module(template)) = cache.get(key, source) else {
            return None;
        };
        let text: Rc<str> = Rc::from(source);
        Some(template.fresh_copy(&text))
    }) {
        crate::profile::count("script: module cache hit");
        return Ok(copy);
    }
    let module = {
        let _profile = crate::profile::scope("script: parse");
        super::parser::parse_module(source)?
    };
    let template = {
        let _profile = crate::profile::scope("script: compile");
        Compiler::new(source).compile_module(&module)?
    };
    let copy = template.fresh_copy(&template.code.text);
    CODE_CACHE.with(|cache| {
        cache
            .borrow_mut()
            .insert(key, CachedTemplate::Module(Box::new(template)))
    });
    Ok(copy)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::script::ScriptRuntime;
    use std::cell::RefCell;

    #[test]
    fn typeof_arguments_outside_a_function_reads_the_global() {
        let document = crate::dom::Document::parse("<p></p>").unwrap();
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
        runtime
            .execute(
                r#"
                const kinds = [typeof arguments, (() => typeof arguments)(), (0, eval)("typeof arguments"),
                    eval("typeof arguments"), (function () { return (() => typeof arguments)(); })()];
                globalThis.arguments = 5;
                kinds.push(typeof arguments);
                if (kinds.join() !== "undefined,undefined,undefined,undefined,object,number") throw new Error(kinds.join());
                "#,
            )
            .unwrap();
    }

    #[test]
    fn cached_script_copies_have_distinct_code_and_text_pointers() {
        let source = "function helper_distinct(a, b) { return a + b; } class BoxDistinct { constructor(v) { this.v = v; } } helper_distinct(1, 2);";
        let first = compile_script_cached(source).unwrap();
        let second = compile_script_cached(source).unwrap();

        assert!(!Rc::ptr_eq(&first, &second));
        assert!(!Rc::ptr_eq(&first.text, &second.text));
        assert_eq!(first.text.as_ref(), source);
        assert_eq!(second.text.as_ref(), source);

        assert!(!first.children.is_empty());
        assert!(!Rc::ptr_eq(&first.children[0], &second.children[0]));
        assert!(!Rc::ptr_eq(
            &first.children[0].text,
            &second.children[0].text
        ));
        assert!(Rc::ptr_eq(
            &first.children[0].source.as_ref().unwrap().0,
            &first.text
        ));
        assert!(Rc::ptr_eq(
            &second.children[0].source.as_ref().unwrap().0,
            &second.text
        ));

        assert!(!first.classes.is_empty());
        assert!(!Rc::ptr_eq(
            &first.classes[0].constructor,
            &second.classes[0].constructor
        ));
        assert!(!Rc::ptr_eq(
            &first.classes[0].constructor.text,
            &second.classes[0].constructor.text
        ));
        assert!(Rc::ptr_eq(
            &second.classes[0].constructor.source.as_ref().unwrap().0,
            &second.text
        ));
    }

    #[test]
    fn cached_script_resets_mutable_and_realm_bound_fields() {
        let source = "function read_reset_len(arr) { return arr.length; } const reset_value = read_reset_len([1, 2, 3, 4]);";
        let first = compile_script_cached(source).unwrap();
        let url = Rc::new(super::super::AppUrl::parse_web("https://example.com/reset.js").unwrap());
        first.set_url(&url);
        first.breakpoints.set(5);
        assert!(!first.children[0].ics.is_empty());
        first.children[0].ics[0].record_array_length();
        #[cfg(all(
            target_arch = "x86_64",
            any(target_os = "windows", target_os = "linux")
        ))]
        first.jit_hits.set(17);
        let closure =
            super::super::vm::Closure::from_parts(first.children[0].clone(), None, None, None);
        assert!(
            first.children[0]
                .shared_closure
                .borrow()
                .upgrade()
                .is_some()
        );

        let second = compile_script_cached(source).unwrap();
        assert!(second.base.get().is_none());
        assert!(second.children[0].base.get().is_none());
        assert_eq!(second.breakpoints.get(), 0);
        assert!(!second.children[0].ics[0].is_array_length());
        assert!(
            second.children[0]
                .shared_closure
                .borrow()
                .upgrade()
                .is_none()
        );
        assert!(second.function_template.get().is_none());
        #[cfg(all(
            target_arch = "x86_64",
            any(target_os = "windows", target_os = "linux")
        ))]
        assert_eq!(second.jit_hits.get(), 0);
        drop(closure);
        drop(first);
    }

    #[test]
    fn script_and_module_cache_keys_are_separate() {
        let source = "function shared_kind_fn(x) { return x * 2 + 1; } const shared_kind_result = shared_kind_fn(21);";
        let script_key = cache_key(source, false);
        let module_key = cache_key(source, true);
        assert_ne!(script_key, module_key);

        let script = compile_script_cached(source).unwrap();
        let module = compile_module_cached(source).unwrap();
        assert!(!Rc::ptr_eq(&script, &module.code));
        assert!(!Rc::ptr_eq(&script.text, &module.code.text));

        CODE_CACHE.with(|cache| {
            let cache = cache.borrow();
            assert!(matches!(
                cache.get(script_key, source),
                Some(CachedTemplate::Script(_))
            ));
            assert!(matches!(
                cache.get(module_key, source),
                Some(CachedTemplate::Module(_))
            ));
        });
    }

    #[test]
    fn dropping_copies_leaves_cached_template_untouched_and_errors_not_cached() {
        let source = "function keep_template_fn(n) { return n + 42; } const keep_template_val = keep_template_fn(1);";
        let key = cache_key(source, false);
        let first = compile_script_cached(source).unwrap();
        let ops_len = first.ops.len();
        let names_len = first.names.len();
        drop(first);

        let cached_present = CODE_CACHE.with(|cache| cache.borrow().get(key, source).is_some());
        assert!(cached_present);

        let second = compile_script_cached(source).unwrap();
        assert_eq!(second.ops.len(), ops_len);
        assert_eq!(second.names.len(), names_len);
        assert!(second.base.get().is_none());

        let broken = "function broken_uncached_fn( { return 1 + 2 + 3 + 4 + 5 + 6 + 7 + 8 + 9; }";
        assert!(broken.len() >= CODE_CACHE_MIN_BYTES);
        assert!(compile_script_cached(broken).is_err());
        let broken_key = cache_key(broken, false);
        assert!(CODE_CACHE.with(|cache| cache.borrow().get(broken_key, broken).is_none()));
    }

    #[test]
    fn cached_script_shares_immutable_slices_and_reuses_first_text() {
        let source = "function share_slices(a, b) { const o = { a, b }; { let x = a; const f = () => x; f(); } const tag = (s) => s; return tag`v:${o.a}`; } share_slices(1, 2);";
        let key = cache_key(source, false);
        let first = compile_script_cached(source).unwrap();
        let second = compile_script_cached(source).unwrap();

        CODE_CACHE.with(|cache| {
            let cache = cache.borrow();
            let Some(CachedTemplate::Script(template)) = cache.get(key, source) else {
                panic!("script template missing from cache");
            };
            assert!(Rc::ptr_eq(&first.text, &template.text));
            assert!(!Rc::ptr_eq(&first.text, &second.text));
            assert!(Rc::ptr_eq(&first.ops, &second.ops));
            assert!(Rc::ptr_eq(&first.names, &second.names));
            assert!(Rc::ptr_eq(&first.templates, &second.templates));
            assert!(Rc::ptr_eq(&first.blocks, &second.blocks));
            assert!(Rc::ptr_eq(&first.param_slots, &second.param_slots));
            assert!(Rc::ptr_eq(&first.positions, &second.positions));
        });

        let c1 = &first.children[0];
        let c2 = &second.children[0];
        assert!(Rc::ptr_eq(&c1.ops, &c2.ops));
        assert!(Rc::ptr_eq(&c1.names, &c2.names));
        assert!(Rc::ptr_eq(&c1.templates, &c2.templates));
        assert!(Rc::ptr_eq(&c1.blocks, &c2.blocks));
        assert!(Rc::ptr_eq(&c1.param_slots, &c2.param_slots));
        assert!(Rc::ptr_eq(&c1.positions, &c2.positions));
        assert!(Rc::ptr_eq(&c1.object_shapes[0].0, &c2.object_shapes[0].0));

        let shape = super::super::object::Shape::from_keys(&["a", "b"]);
        assert!(c1.object_shapes[0].1.set(shape).is_ok());
        assert!(c2.object_shapes[0].1.get().is_none());
    }

    #[test]
    fn a_source_compiled_apart_is_what_the_page_makes_of_it() {
        let filler: String = (0..200)
            .map(|i| {
                format!(
                    "function f{i}(a, {{ b }} = {{}}, ...rest) {{ let c = a + {i}; \
                     return () => c + 'text {i}' + `${{b}}`.replace(/x{i}+/g, rest.length); }}\n"
                )
            })
            .collect();
        let script =
            format!("{filler}class Kept {{ #x = 1; get x() {{ return this.#x; }} }} f1(1);");
        let module =
            format!("{filler}import {{ one }} from './one.js'; export const two = one + f2();");
        let broken = format!("{filler}function (");
        let holds = |source: &str, is_module: bool| {
            let key = cache_key(source, is_module);
            CODE_CACHE.with(|cache| cache.borrow().get(key, source).is_some())
        };

        keep_ready(compile_apart(script.clone(), true).expect("a script"));
        assert!(holds(&script, false) && !holds(&script, true));
        let parsed = super::super::parser::parse_script(&script).unwrap();
        let here = Compiler::new(&script).compile_script(&parsed).unwrap();
        let ready = compile_script_cached(&script).unwrap();
        assert_eq!(format!("{ready:?}"), format!("{here:?}"));

        keep_ready(compile_apart(module.clone(), true).expect("a module"));
        assert!(holds(&module, true) && !holds(&module, false));
        let parsed = super::super::parser::parse_module(&module).unwrap();
        let here = Compiler::new(&module).compile_module(&parsed).unwrap();
        let ready = compile_module_cached(&module).unwrap();
        assert_eq!(format!("{:?}", ready.code), format!("{:?}", here.code));

        assert!(compile_apart(module, false).is_none());
        assert!(compile_apart(broken, true).is_none());
        assert!(compile_apart("1".to_string(), false).is_none());
    }
}
