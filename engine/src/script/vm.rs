// the bytecode interpreter: frames run in a loop without recursing on the Rust stack for
// JavaScript-to-JavaScript calls; generators and async functions suspend their frame and
// resume it later, and exceptions unwind through try handlers and finally blocks

use super::ast::{FunctionKind, Name};
use super::compiler::{self, BindingKind, Code, GLOBAL, Layout, NO_TARGET, Op, ScopeRole};
use super::object::{
    JsObject, ObjectClass, ObjectHandle, PRIVATE_PREFIX, Property, Slot, new_object,
};
use super::operations::{Callsite, type_name};
use super::realm::Native;
use super::*;

pub(super) use super::heap::ScopeRef;

pub(super) struct Scope {
    pub(super) slots: Vec<Value>,
    pub(super) parent: Option<ScopeRef>,
    pub(super) layout: Rc<Layout>,
    // names a direct eval added past the compiled layout, one per grown slot
    pub(super) extra: Grown,
}

// boxed and absent until an eval grows the scope, as nearly every scope never is
#[derive(Clone, Default)]
#[allow(clippy::box_collection)]
pub(super) struct Grown(Option<Box<Vec<Name>>>);

impl Grown {
    #[inline(always)]
    pub(super) fn is_none(&self) -> bool {
        self.0.is_none()
    }

    pub(super) fn push(&mut self, name: Name) {
        self.0.get_or_insert_with(Box::default).push(name);
    }
}

impl std::ops::Deref for Grown {
    type Target = [Name];

    fn deref(&self) -> &[Name] {
        self.0.as_deref().map_or(&[], Vec::as_slice)
    }
}

impl std::ops::DerefMut for Grown {
    fn deref_mut(&mut self) -> &mut [Name] {
        self.0.as_deref_mut().map_or(&mut [], Vec::as_mut_slice)
    }
}

impl Drop for Scope {
    #[inline]
    fn drop(&mut self) {
        let len = self.slots.len();
        if len == 0 {
            return;
        }
        let ptr = self.slots.as_mut_ptr();
        // safety: clear len first so unwind cannot double-drop; skip drop_glue for Copy values
        unsafe {
            self.slots.set_len(0);
            for i in 0..len {
                let slot = ptr.add(i);
                if !(*slot).is_copy() {
                    drop_value_slow(std::ptr::read(slot));
                }
            }
        }
    }
}

impl Scope {
    #[allow(clippy::new_ret_no_self)]
    pub(super) fn new(layout: Rc<Layout>, parent: Option<ScopeRef>) -> ScopeRef {
        let slots = super::heap::scope_slots(layout.names.len());
        Self::new_with_slots(layout, parent, slots)
    }

    pub(super) fn new_with_slots(
        layout: Rc<Layout>,
        parent: Option<ScopeRef>,
        slots: Vec<Value>,
    ) -> ScopeRef {
        super::heap::alloc_scope(Scope {
            slots,
            parent,
            layout,
            extra: Grown::default(),
        })
    }
}

#[derive(Clone)]
pub(super) enum FieldKind {
    // a field whose initializer is a literal, or that has none
    Constant(Value),
    Field(Value),
    Method(Value),
    Getter(Value),
    Setter(Value),
    StaticBlock(Value),
}

#[derive(Clone)]
pub(super) struct FieldDefinition {
    pub(super) key: Rc<str>,
    pub(super) private: bool,
    pub(super) kind: FieldKind,
}

// the instance fields and private methods a class constructor installs on each instance,
// and the static ones it installs on itself
#[derive(Default)]
pub(super) struct ClassFields {
    pub(super) fields: Rc<Vec<FieldDefinition>>,
    pub(super) statics: Vec<FieldDefinition>,
}

// rare class and method metadata allocated out of line so ordinary closures stay 24 bytes
#[derive(Default)]
pub(super) struct ClosureMeta {
    pub(super) home: Option<ObjectHandle>,
    // instance fields and private methods a class constructor installs on each instance
    pub(super) class: Option<ClassFields>,
    // lexical this captured directly by arrows inside non-derived functions
    pub(super) lexical_this: Option<Value>,
}

#[cfg(all(
    target_arch = "x86_64",
    any(target_os = "windows", target_os = "linux")
))]
pub(super) struct HeldGlobal {
    // of the frame's own let, const and class bindings, which come before its global object
    version: u64,
    epoch: u32,
    global: ObjectHandle,
    holder: ObjectHandle,
    index: usize,
}

pub(super) struct Closure {
    pub(super) code: Rc<Code>,
    pub(super) scope: Option<ScopeRef>,
    // null for ordinary functions and arrows; allocated on demand for methods and classes
    meta: std::cell::Cell<*mut ClosureMeta>,
}

impl std::fmt::Debug for Closure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Closure")
            .field("scope", &self.scope)
            .finish_non_exhaustive()
    }
}

impl Drop for Closure {
    fn drop(&mut self) {
        let ptr = *self.meta.get_mut();
        if !ptr.is_null() {
            // safety: non-null meta pointer came from Box::into_raw in meta_mut
            drop(unsafe { Box::from_raw(ptr) });
        }
    }
}

impl Closure {
    fn new(code: Rc<Code>, scope: Option<ScopeRef>) -> Self {
        Self {
            code,
            scope,
            meta: std::cell::Cell::new(std::ptr::null_mut()),
        }
    }

    #[inline]
    pub(super) fn from_parts(
        code: Rc<Code>,
        scope: Option<ScopeRef>,
        home: Option<ObjectHandle>,
        lexical_this: Option<Value>,
    ) -> Rc<Self> {
        if scope.is_none()
            && home.is_none()
            && lexical_this.is_none()
            && !matches!(
                code.kind,
                FunctionKind::ClassConstructor | FunctionKind::DerivedConstructor
            )
        {
            if let Some(closure) = code.shared_closure.borrow().upgrade() {
                return closure;
            }
            let closure = Rc::new(Self::new(code.clone(), None));
            code.shared_closure.replace(Rc::downgrade(&closure));
            return closure;
        }
        let closure = Rc::new(Self::new(code, scope));
        if let Some(home) = home {
            closure.set_home_object(home);
        }
        if let Some(this) = lexical_this {
            closure.set_lexical_this(this);
        }
        closure
    }

    fn with_meta_mut<R>(&self, body: impl FnOnce(&mut ClosureMeta) -> R) -> R {
        let mut ptr = self.meta.get();
        if ptr.is_null() {
            ptr = Box::into_raw(Box::default());
            self.meta.set(ptr);
        }
        // safety: single-threaded VM and callers never re-enter with_meta_mut
        body(unsafe { &mut *ptr })
    }

    pub(super) fn home(&self) -> Option<ObjectHandle> {
        let ptr = self.meta.get();
        if ptr.is_null() {
            return None;
        }
        // safety: non-null meta pointer is valid for self's lifetime
        unsafe { (*ptr).home.clone() }
    }

    pub(super) fn set_home_object(&self, home: ObjectHandle) {
        self.with_meta_mut(|meta| meta.home = Some(home));
    }

    #[inline(always)]
    pub(super) fn lexical_this(&self) -> Option<Value> {
        let ptr = self.meta.get();
        if ptr.is_null() {
            return None;
        }
        // safety: non-null meta pointer is valid for self's lifetime
        unsafe { (*ptr).lexical_this.clone() }
    }

    pub(super) fn set_lexical_this(&self, this: Value) {
        self.with_meta_mut(|meta| meta.lexical_this = Some(this));
    }

    pub(super) fn class_fields(&self) -> Option<Rc<Vec<FieldDefinition>>> {
        let ptr = self.meta.get();
        if ptr.is_null() {
            return None;
        }
        // safety: non-null meta pointer is valid for self's lifetime
        let class = unsafe { &*ptr }.class.as_ref()?;
        (!class.fields.is_empty()).then(|| class.fields.clone())
    }

    pub(super) fn take_statics(&self) -> Vec<FieldDefinition> {
        let ptr = self.meta.get();
        if ptr.is_null() {
            return Vec::new();
        }
        // safety: single-threaded VM and no other reference to meta exists here
        unsafe { &mut *ptr }
            .class
            .as_mut()
            .map(|class| std::mem::take(&mut class.statics))
            .unwrap_or_default()
    }

    pub(super) fn add_class_field(&self, is_static: bool, definition: FieldDefinition) {
        self.with_meta_mut(|meta| {
            let class = meta.class.get_or_insert_with(Default::default);
            if is_static {
                class.statics.push(definition);
            } else {
                Rc::make_mut(&mut class.fields).push(definition);
            }
        });
    }

    pub(super) fn insert_private_method(&self, definition: FieldDefinition) {
        self.with_meta_mut(|meta| {
            let class = meta.class.get_or_insert_with(Default::default);
            let fields = Rc::make_mut(&mut class.fields);
            let position = fields
                .iter()
                .position(|field| {
                    matches!(field.kind, FieldKind::Constant(_) | FieldKind::Field(_))
                })
                .unwrap_or(fields.len());
            fields.insert(position, definition);
        });
    }

    // whether what it holds can still change once it is made, or lead to something new: a class
    // gains fields, a method learns its home object after it is made
    pub(super) fn may_change(&self) -> bool {
        match self.code.kind {
            FunctionKind::ClassConstructor | FunctionKind::DerivedConstructor => true,
            kind if self.code.uses_home && kind != FunctionKind::Arrow => true,
            _ => {
                let ptr = self.meta.get();
                // safety: non-null meta pointer is valid for self's lifetime
                !ptr.is_null()
                    && unsafe { &*ptr }
                        .lexical_this
                        .as_ref()
                        .is_some_and(super::heap::value_has_interior)
            }
        }
    }

    #[inline(always)]
    pub(super) fn has_meta(&self) -> bool {
        !self.meta.get().is_null()
    }

    pub(super) fn trace_meta(self: &Rc<Self>, tracer: &mut super::heap::Tracer) {
        let ptr = self.meta.get();
        if ptr.is_null() {
            return;
        }
        // safety: GC runs with active_borrows == 0 and never mutates meta
        let meta = unsafe { &*ptr };
        if let Some(home) = &meta.home {
            tracer.mark_object(home.clone());
        }
        if let Some(this) = &meta.lexical_this {
            tracer.trace_value(this);
        }
        if let Some(class) = &meta.class {
            if !tracer.visit_rc(self) {
                return;
            }
            for field in class.fields.iter().chain(class.statics.iter()) {
                match &field.kind {
                    FieldKind::Constant(value)
                    | FieldKind::Field(value)
                    | FieldKind::Method(value)
                    | FieldKind::Getter(value)
                    | FieldKind::Setter(value)
                    | FieldKind::StaticBlock(value) => tracer.trace_value(value),
                }
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ResumeMode {
    Next,
    Throw,
    Return,
}

pub(super) enum GeneratorState {
    SuspendedStart(Box<Frame>),
    Suspended(Box<Frame>),
    Executing,
    Completed,
}

impl GeneratorState {
    pub(super) fn trace(&self, tracer: &mut super::heap::Tracer) {
        if let Self::SuspendedStart(frame) | Self::Suspended(frame) = self {
            frame.trace(tracer);
        }
    }
}

pub(super) struct AsyncGeneratorRequest {
    pub(super) mode: ResumeMode,
    pub(super) value: Value,
    pub(super) promise: PromiseHandle,
}

pub(super) struct AsyncGeneratorData {
    pub(super) state: GeneratorState,
    pub(super) queue: VecDeque<AsyncGeneratorRequest>,
    // a frame suspended at an await rather than a yield
    pub(super) awaiting: bool,
}

impl AsyncGeneratorData {
    pub(super) fn trace(&self, tracer: &mut super::heap::Tracer) {
        self.state.trace(tracer);
        for request in &self.queue {
            tracer.trace_value(&request.value);
            tracer.trace_promise(&request.promise);
        }
    }
}

pub(super) struct AsyncFunctionData {
    // whose code it runs, whichever realm settles what it awaits
    pub(super) realm: u16,
    pub(super) frame: Option<Box<Frame>>,
    pub(super) promise: PromiseHandle,
    // set when the function is an async generator waiting on an await
    pub(super) generator: Option<Rc<RefCell<AsyncGeneratorData>>>,
    // true when awaiting the value passed to AsyncGenerator.prototype.return
    pub(super) await_return: bool,
}

#[derive(Clone)]
pub(super) struct Handler {
    pub(super) catch: u32,
    pub(super) finally: u32,
    pub(super) stack: usize,
    pub(super) scopes: u16,
    pub(super) chains: usize,
    pub(super) iters: usize,
}

#[repr(C)]
#[derive(Clone)]
pub(super) struct VmIter(pub(super) ArrayHandle, pub(super) u32);

#[derive(Clone)]
pub(super) enum Pending {
    Normal,
    Throw(Value),
    Return(Value),
    Jump {
        target: u32,
        handlers: u16,
        scopes: u16,
    },
}

impl Pending {
    pub(super) fn trace(&self, tracer: &mut super::heap::Tracer) {
        match self {
            Self::Throw(value) | Self::Return(value) => tracer.trace_value(value),
            Self::Normal | Self::Jump { .. } => {}
        }
    }
}

pub(super) const FLAG_USES_REGS: u8 = 1 << 0;
pub(super) const FLAG_OWNS_SCOPE: u8 = 1 << 1;
pub(super) const FLAG_CONSTRUCT: u8 = 1 << 2;
const FLAG_EVAL: u8 = 1 << 3;
pub(super) const FLAG_CALLEE_ON_STACK: u8 = 1 << 4;
pub(super) const FLAG_CALLBACK_REUSE: u8 = 1 << 5;

// rare per-frame state kept out of line so ordinary calls push zero heap allocations
pub(super) struct FrameExtra {
    new_target: Value,
    arguments: Vec<Value>,
    handlers: Vec<Handler>,
    pending: Vec<Pending>,
    chains: Vec<usize>,
    // a resume value injected into a suspended yield or await
    resume: Option<(ResumeMode, Value)>,
    // the outstanding resume mode for yield*, so DelegateStep forwards throw and return
    delegate_mode: ResumeMode,
    // the mode of the last async yield* call, which decides how its result unpacks
    delegate_last: ResumeMode,
    // whether the next yield suspends with a raw iterator result object from sync yield*
    yield_raw: bool,
    // operand values saved across generator/async suspension or initial non-simple args
    saved_stack: Vec<Value>,
    // arguments awaiting placement into registers on frame entry
    init_args: Vec<Value>,
    // caller realm for derived-constructor return validation across realms
    construct_realm: Option<u16>,
}

impl Default for FrameExtra {
    fn default() -> Self {
        Self {
            new_target: Value::Undefined,
            arguments: Vec::new(),
            handlers: Vec::new(),
            pending: Vec::new(),
            chains: Vec::new(),
            resume: None,
            delegate_mode: ResumeMode::Next,
            delegate_last: ResumeMode::Next,
            yield_raw: false,
            saved_stack: Vec::new(),
            init_args: Vec::new(),
            construct_realm: None,
        }
    }
}

impl FrameExtra {
    pub(super) fn with_new_target(new_target: Value) -> Self {
        Self {
            new_target,
            ..Self::default()
        }
    }

    fn is_empty(&self) -> bool {
        matches!(self.new_target, Value::Undefined)
            && self.arguments.is_empty()
            && self.handlers.is_empty()
            && self.pending.is_empty()
            && self.chains.is_empty()
            && self.resume.is_none()
            && self.delegate_mode == ResumeMode::Next
            && self.delegate_last == ResumeMode::Next
            && !self.yield_raw
            && self.saved_stack.is_empty()
            && self.init_args.is_empty()
            && self.construct_realm.is_none()
    }
}

pub(super) struct Frame {
    pub(super) code: Rc<Code>,
    pub(super) closure: Option<Rc<Closure>>,
    pub(super) pc: usize,
    pub(super) reg_base: usize,
    pub(super) stack_base: usize,
    pub(super) return_base: usize,
    // native JIT resume address in the caller frame when called from JIT, null otherwise
    pub(super) return_target: *const u8,
    pub(super) handler_base: u32,
    pub(super) chain_base: u32,
    pub(super) pending_base: u32,
    pub(super) iter_base: u32,
    pub(super) scope: Option<ScopeRef>,
    pub(super) this: Value,
    pub(super) function: Value,
    pub(super) scopes: u16,
    // number of nested scopes from depth 0 that may have escaped to a closure or eval
    pub(super) escaped_scopes: u16,
    pub(super) flags: u8,
    pub(super) extra: Option<Box<FrameExtra>>,
}

impl Frame {
    #[inline(always)]
    fn mark_scopes_escaped(&mut self) {
        let needed = self.scopes.saturating_add(1);
        if self.escaped_scopes < needed {
            self.escaped_scopes = needed;
        }
    }
    #[inline(always)]
    fn uses_regs(&self) -> bool {
        self.flags & FLAG_USES_REGS != 0
    }

    #[inline(always)]
    pub(super) fn construct(&self) -> bool {
        self.flags & FLAG_CONSTRUCT != 0
    }

    #[inline(always)]
    pub(super) fn is_eval(&self) -> bool {
        self.flags & FLAG_EVAL != 0
    }

    #[inline(always)]
    pub(super) fn callee_on_stack(&self) -> bool {
        self.flags & FLAG_CALLEE_ON_STACK != 0
    }

    fn extra_mut(&mut self) -> &mut FrameExtra {
        self.extra.get_or_insert_with(Box::default)
    }

    pub(super) fn trace(&self, tracer: &mut super::heap::Tracer) {
        if let Some(closure) = &self.closure {
            tracer.trace_closure(closure);
        }
        if let Some(scope) = &self.scope {
            tracer.mark_scope(scope.clone());
        }
        tracer.trace_value(&self.this);
        tracer.trace_value(&self.function);
        if let Some(extra) = &self.extra {
            tracer.trace_value(&extra.new_target);
            for value in &extra.arguments {
                tracer.trace_value(value);
            }
            for pending in &extra.pending {
                match pending {
                    Pending::Throw(value) | Pending::Return(value) => tracer.trace_value(value),
                    Pending::Normal | Pending::Jump { .. } => {}
                }
            }
            if let Some((_, value)) = &extra.resume {
                tracer.trace_value(value);
            }
            for value in &extra.saved_stack {
                tracer.trace_value(value);
            }
            for value in &extra.init_args {
                tracer.trace_value(value);
            }
        }
    }

    // whether a throw in this frame lands in one of its catch blocks
    pub(super) fn catches(&self, handlers: &[Handler], end: usize) -> bool {
        let start = self.handler_base as usize;
        handlers
            .get(start..end)
            .is_some_and(|slice| slice.iter().any(|handler| handler.catch != NO_TARGET))
    }

    pub(super) fn function_value(&self, vm_stack: &[Value]) -> Value {
        if self.callee_on_stack() {
            vm_stack[self.reg_base - 1].clone()
        } else {
            self.function.clone()
        }
    }

    fn new_target_value(&self) -> Value {
        self.extra
            .as_ref()
            .map_or(Value::Undefined, |extra| extra.new_target.clone())
    }

    // avoids out-of-line drop_glue::<Value> calls for this/function on every return;
    // returns Some(code) only when this frame held the final reference to Code
    #[inline(always)]
    fn fast_drop_keep_unique_code(mut self) -> Option<Rc<Code>> {
        let this = std::mem::replace(&mut self.this, Value::Undefined);
        let function = std::mem::replace(&mut self.function, Value::Undefined);
        this.fast_drop();
        function.fast_drop();
        let md = std::mem::ManuallyDrop::new(self);
        // safety: this/function are Undefined (Copy); drop remaining fields in place
        unsafe {
            std::ptr::drop_in_place(&md.closure as *const _ as *mut Option<Rc<Closure>>);
            std::ptr::drop_in_place(&md.scope as *const _ as *mut Option<ScopeRef>);
            std::ptr::drop_in_place(&md.extra as *const _ as *mut Option<Box<FrameExtra>>);
            let code = std::ptr::read(&md.code);
            if Rc::strong_count(&code) == 1 {
                Some(code)
            } else {
                drop(code);
                None
            }
        }
    }

    // drops a frame directly in place inside the Vec slot before shrinking frames.len()
    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "windows", target_os = "linux")
    ))]
    #[inline(always)]
    pub(super) unsafe fn drop_in_place_keep_unique_code(slot: *mut Self) -> Option<Rc<Code>> {
        unsafe {
            let this_ptr = std::ptr::addr_of_mut!((*slot).this);
            if !(*this_ptr).is_copy() {
                drop_value_slow(std::ptr::read(this_ptr));
            }
            let fn_ptr = std::ptr::addr_of_mut!((*slot).function);
            if !(*fn_ptr).is_copy() {
                drop_value_slow(std::ptr::read(fn_ptr));
            }
            std::ptr::drop_in_place(std::ptr::addr_of_mut!((*slot).closure));
            let extra_ptr = std::ptr::addr_of_mut!((*slot).extra);
            if (*extra_ptr).is_some() {
                std::ptr::drop_in_place(extra_ptr);
            }
            let code = std::ptr::read(std::ptr::addr_of!((*slot).code));
            if Rc::strong_count(&code) == 1 {
                Some(code)
            } else {
                drop(code);
                None
            }
        }
    }
}

#[inline(always)]
fn truncate_stack(stack: &mut Vec<Value>, new_len: usize) {
    let len = stack.len();
    if len <= new_len {
        return;
    }
    let ptr = stack.as_mut_ptr();
    // safety: shrinking len before dropping prevents double-drop on unwind; new_len..len are live
    unsafe {
        stack.set_len(new_len);
        for index in new_len..len {
            let slot = ptr.add(index);
            if !(*slot).is_copy() {
                drop_value_slow(std::ptr::read(slot));
            }
        }
    }
}

enum EndFinallyOutcome {
    Continue,
    Jump,
    Reload,
    Return(RunResult),
}

#[inline(always)]
fn reserve_headroom(stack: &mut Vec<Value>, need: usize) {
    if stack.capacity() - stack.len() < need {
        reserve_headroom_cold(stack, need);
    }
}

#[cold]
#[inline(never)]
fn reserve_headroom_cold(stack: &mut Vec<Value>, need: usize) {
    stack.reserve(need);
}

#[inline(always)]
unsafe fn push_unchecked(stack: &mut Vec<Value>, value: Value) {
    let len = stack.len();
    debug_assert!(len < stack.capacity());
    unsafe {
        stack.as_mut_ptr().add(len).write(value);
        stack.set_len(len + 1);
    }
}

#[inline(always)]
fn pop_fast(stack: &mut Vec<Value>) -> Value {
    let len = stack.len();
    if len == 0 {
        return Value::Undefined;
    }
    let next = len - 1;
    // safety: next < len so slot is initialized and uniquely owned once len shrinks
    unsafe {
        stack.set_len(next);
        std::ptr::read(stack.as_ptr().add(next))
    }
}

#[inline(always)]
fn fast_compare(op: super::ast::BinaryOperator, left: &Value, right: &Value) -> Option<bool> {
    use super::ast::BinaryOperator as B;
    match (left, right) {
        (Value::Number(l), Value::Number(r)) => Some(match op {
            B::Less => l < r,
            B::LessEqual => l <= r,
            B::Greater => l > r,
            B::GreaterEqual => l >= r,
            B::StrictEqual | B::Equal => l == r,
            B::StrictNotEqual | B::NotEqual => l != r,
            _ => return None,
        }),
        _ => match op {
            B::StrictEqual => Some(values_equal(left, right)),
            B::StrictNotEqual => Some(!values_equal(left, right)),
            B::Equal | B::NotEqual => {
                let eq = match (left, right) {
                    // one of them equals undefined
                    (Value::NodeList(_), _) | (_, Value::NodeList(_)) => return None,
                    (Value::Undefined | Value::Null, Value::Undefined | Value::Null) => true,
                    (Value::Undefined | Value::Null, _) | (_, Value::Undefined | Value::Null) => {
                        false
                    }
                    (Value::String(l), Value::String(r)) => l == r,
                    (Value::Bool(l), Value::Bool(r)) => l == r,
                    (Value::Object(l), Value::Object(r)) => ObjectHandle::ptr_eq(l, r),
                    (Value::Array(l), Value::Array(r)) => super::heap::ArrayHandle::ptr_eq(l, r),
                    (Value::Element(l), Value::Element(r)) => Rc::ptr_eq(l, r),
                    _ => return None,
                };
                Some(if matches!(op, B::Equal) { eq } else { !eq })
            }
            B::Less | B::LessEqual | B::Greater | B::GreaterEqual => {
                if let (Value::String(l), Value::String(r)) = (left, right)
                    && l.is_ascii()
                    && r.is_ascii()
                {
                    let ls: &str = l;
                    let rs: &str = r;
                    return Some(match op {
                        B::Less => ls < rs,
                        B::LessEqual => ls <= rs,
                        B::Greater => ls > rs,
                        _ => ls >= rs,
                    });
                }
                None
            }
            _ => None,
        },
    }
}

pub(super) enum FastNativeCall {
    NotHandled,
    Done,
    FramePushed,
    // Function.prototype.call rewrote vm_stack to a CallMethod(new_count) for fallback
    FallbackMethod(usize),
}

pub(super) enum RunResult {
    Return(Value),
    Yield(Value, Box<Frame>),
    YieldRaw(Value, Box<Frame>),
    Await(Value, Box<Frame>),
}

pub(super) const MAX_FRAMES: usize = 10_000;
const MAX_NESTED_RUNS: usize = 1024;
// what they may take from where the outermost began when the end of the stack is unknown: a
// script may run on a thread with as little as the 1 MiB a windows main thread gets
const NATIVE_STACK_BUDGET: usize = 640 * 1024;

impl ScriptRuntime {
    fn enter_nested_stack_check(&mut self, here: usize) -> bool {
        if self.nested_runs == 0 {
            self.stack_base = here;
            return true;
        }
        if self.nested_runs >= MAX_NESTED_RUNS {
            return false;
        }
        // a native callback re-enters run through tens of kilobytes of frames, a hundred in a
        // debug build, and one that measures the page lays it out from there
        match crate::stack::below(8) {
            Some(low) => !low,
            None => self.stack_base.saturating_sub(here) <= NATIVE_STACK_BUDGET,
        }
    }

    // ---- entry points ----

    pub(super) fn run_script_code(&mut self, code: Rc<Code>) -> Result<Value, ScriptError> {
        let _heap = super::heap::enter(self.heap_id);
        let scope = Scope::new(code.layout.clone(), None);
        let frame = Frame::new(
            code,
            None,
            Some(scope),
            self.global_this_value(),
            Value::Undefined,
            Value::Undefined,
            Vec::new(),
        );
        let prev_gc = self.gc_safepoint_allowed;
        self.gc_safepoint_allowed = self.outermost();
        let outcome = self.run_frame(frame, true);
        self.gc_safepoint_allowed = prev_gc;
        match outcome? {
            RunResult::Return(value) => Ok(value),
            _ => Err(runtime_error("top-level script code cannot suspend")),
        }
    }

    // an indirect eval's code, run as global code
    pub(super) fn run_eval_code(
        &mut self,
        code: Rc<Code>,
        scope: ScopeRef,
    ) -> Result<Value, ScriptError> {
        let mut frame = Frame::new(
            code,
            None,
            Some(scope),
            self.global_this_value(),
            Value::Undefined,
            Value::Undefined,
            Vec::new(),
        );
        frame.flags |= FLAG_EVAL | FLAG_OWNS_SCOPE;
        match self.run(frame)? {
            RunResult::Return(value) => Ok(value),
            _ => Err(runtime_error("top-level script code cannot suspend")),
        }
    }

    pub(super) fn run_module_code_step(
        &mut self,
        code: Rc<Code>,
        scope: ScopeRef,
        url: AppUrl,
    ) -> Result<Option<PromiseHandle>, ScriptError> {
        code.set_url(&Rc::new(url));
        let closure = Rc::new(Closure::new(code.clone(), None));
        let mut frame = Frame::new(
            code,
            Some(closure),
            None,
            Value::Undefined,
            Value::Undefined,
            Value::Undefined,
            Vec::new(),
        );
        frame.scope = Some(scope);
        let prev_gc = self.gc_safepoint_allowed;
        self.gc_safepoint_allowed = self.outermost();
        let outcome = self.run_frame(frame, true);
        self.gc_safepoint_allowed = prev_gc;
        match outcome? {
            RunResult::Return(_) => Ok(None),
            RunResult::Await(value, frame) => {
                let promise = new_promise(PromiseOutcome::Pending);
                // module evaluation inspects and propagates rejection directly
                promise.borrow_mut().handled = true;
                let state = Rc::new(RefCell::new(AsyncFunctionData {
                    realm: self.active_realm,
                    frame: Some(frame),
                    promise: promise.clone(),
                    generator: None,
                    await_return: false,
                }));
                self.await_then_resume(value, state)?;
                Ok(Some(promise))
            }
            RunResult::Yield(..) | RunResult::YieldRaw(..) => {
                Err(runtime_error("modules cannot yield"))
            }
        }
    }

    pub(super) fn new_closure(&self, code: Rc<Code>, scope: Option<ScopeRef>) -> Value {
        let closure = Rc::new(Closure::new(code, scope));
        self.function_object(closure)
    }

    // the function object around a closure, with length, name and a prototype where one applies
    pub(super) fn function_object(&self, closure: Rc<Closure>) -> Value {
        let heap = unsafe { &*super::heap::heap_ptr(self.heap_id) };
        self.function_object_in(heap, closure)
    }

    pub(super) fn function_object_in(
        &self,
        heap: &super::heap::Heap,
        closure: Rc<Closure>,
    ) -> Value {
        let code = closure.code.clone();
        let prototype = if code.is_async && !code.is_generator {
            self.intrinsics.async_function_prototype.clone()
        } else if code.is_generator {
            if code.is_async {
                self.intrinsics.async_generator_function_prototype.clone()
            } else {
                self.intrinsics.generator_function_prototype.clone()
            }
        } else {
            self.intrinsics.function_prototype.clone()
        };
        let constructible = matches!(
            code.kind,
            FunctionKind::Normal
                | FunctionKind::ClassConstructor
                | FunctionKind::DerivedConstructor
        );
        let own_prototype = code.is_generator || (constructible && !code.is_async);
        // the closures of one arrow or method share their length and name until one changes
        if !own_prototype && let Some(template) = code.function_template.get() {
            let handle = heap.alloc_object_fast(JsObject::from_template(
                template,
                Some(prototype),
                ObjectClass::Function(closure),
            ));
            self.tag_object_realm(&handle);
            return Value::Object(handle);
        }
        if !code.is_generator && constructible && !code.is_async {
            let template = code.function_template.get_or_init(|| {
                let mut seed =
                    JsObject::with_prototype(Some(prototype.clone()), ObjectClass::Ordinary);
                seed.reserve(3);
                seed.define_key(
                    "length",
                    Property {
                        slot: Slot::Data(Value::Number(f64::from(code.length))),
                        enumerable: false,
                        writable: false,
                        configurable: true,
                    },
                );
                seed.define_key(
                    "name",
                    Property {
                        slot: Slot::Data(Value::String(code.name.clone())),
                        enumerable: false,
                        writable: false,
                        configurable: true,
                    },
                );
                seed.define_key(
                    "prototype",
                    Property {
                        slot: Slot::Data(Value::Undefined),
                        enumerable: false,
                        writable: !matches!(
                            code.kind,
                            FunctionKind::ClassConstructor | FunctionKind::DerivedConstructor
                        ),
                        configurable: false,
                    },
                );
                seed.template().expect("function template")
            });
            let handle = heap.alloc_object_fast(JsObject::from_template_with_slot(
                heap,
                template,
                Some(prototype),
                ObjectClass::Function(closure),
                2,
                Value::Undefined,
            ));
            self.tag_object_realm(&handle);
            let proto = heap.alloc_object_fast(JsObject::from_template_with_slot(
                heap,
                &self.intrinsics.ctor_proto_template,
                Some(self.intrinsics.object_prototype.clone()),
                ObjectClass::Ordinary,
                0,
                Value::Object(handle.clone()),
            ));
            if let Some(obj) = unsafe { heap.object_mut(&handle) } {
                obj.properties.as_mut_slice()[2] = Slot::Data(Value::Object(proto));
            } else {
                handle.borrow_mut().properties.as_mut_slice()[2] = Slot::Data(Value::Object(proto));
            }
            return Value::Object(handle);
        }
        let mut object = JsObject::with_prototype(Some(prototype), ObjectClass::Function(closure));
        // length, name, and a prototype for what can be constructed or is a generator
        object.reserve(2 + usize::from(own_prototype));
        object.define_key(
            "length",
            Property {
                slot: Slot::Data(Value::Number(f64::from(code.length))),
                enumerable: false,
                writable: false,
                configurable: true,
            },
        );
        object.define_key(
            "name",
            Property {
                slot: Slot::Data(Value::String(code.name.clone())),
                enumerable: false,
                writable: false,
                configurable: true,
            },
        );
        if !own_prototype && let Some(template) = object.template() {
            let _ = code.function_template.set(template);
        }
        let handle = heap.alloc_object_fast(object);
        self.tag_object_realm(&handle);
        if code.is_generator {
            let proto = if code.is_async {
                &self.intrinsics.async_generator_prototype
            } else {
                &self.intrinsics.generator_prototype
            };
            let instance_proto = heap.alloc_object_fast(JsObject::with_prototype(
                Some(proto.clone()),
                ObjectClass::Ordinary,
            ));
            handle.borrow_mut().define_key(
                "prototype",
                Property {
                    slot: Slot::Data(Value::Object(instance_proto)),
                    enumerable: false,
                    writable: true,
                    configurable: false,
                },
            );
        }
        Value::Object(handle)
    }

    // ---- calls ----

    // calls any callable value with a this binding, running JavaScript to completion
    pub(super) fn call_function(
        &mut self,
        callee: Value,
        this: Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        if let Some(closure) = Self::simple_closure(&callee) {
            return self.call_simple_closure(&closure, &callee, this, &arguments);
        }
        let _heap = super::heap::enter(self.heap_id);
        let prepared = self.holding(|runtime| runtime.prepare_call(callee, this, arguments, None));
        match prepared? {
            Prepared::Done(value) => Ok(value),
            Prepared::Frame(frame) => self.run_to_value(frame),
        }
    }

    // runs native code that calls script while it holds values the tracer cannot see
    pub(super) fn holding<T>(&mut self, work: impl FnOnce(&mut Self) -> T) -> T {
        self.holders += 1;
        let result = work(self);
        self.holders -= 1;
        result
    }

    // whether script called now has no native code above it that may hold values
    pub(super) fn outermost(&self) -> bool {
        self.nested_runs == 0 && self.gc_inhibit == 0 && self.holders == 0
    }

    // checks whether callee is an ordinary JS closure eligible for direct stack-frame entry
    pub(super) fn simple_closure(callee: &Value) -> Option<Rc<Closure>> {
        let Value::Object(object) = callee else {
            return None;
        };
        let borrowed = object.try_borrow().ok()?;
        let ObjectClass::Function(closure) = &borrowed.class else {
            return None;
        };
        let code = &closure.code;
        if code.simple_params
            && !code.reads_arguments
            && code.self_scope.is_none()
            && !code.is_generator
            && !code.is_async
            && !matches!(
                code.kind,
                FunctionKind::ClassConstructor | FunctionKind::DerivedConstructor
            )
            && (!code.uses_regs || code.linear_params)
        {
            Some(closure.clone())
        } else {
            None
        }
    }

    // runs a pre-checked JS closure directly on vm_stack without allocating Vec<Value> or FrameExtra
    pub(super) fn call_simple_closure(
        &mut self,
        closure: &Rc<Closure>,
        callee: &Value,
        this: Value,
        args: &[Value],
    ) -> Result<Value, ScriptError> {
        if !self.extra_realms.is_empty()
            && let Value::Object(obj) = callee
        {
            let target_realm = self.object_realm(obj);
            if target_realm != self.active_realm {
                return self.with_realm(target_realm, |rt| {
                    rt.call_simple_closure(closure, callee, this, args)
                });
            }
        }
        let _heap = super::heap::enter(self.heap_id);
        let marker = 0u8;
        let here = std::hint::black_box(&marker) as *const u8 as usize;
        if !self.enter_nested_stack_check(here) {
            return Err(self.range_error("Maximum call stack size exceeded"));
        }
        if self.frames.len() >= MAX_FRAMES {
            return Err(self.range_error("Maximum call stack size exceeded"));
        }
        let code = &closure.code;
        let this = if code.uses_lexical_this {
            closure.lexical_this().unwrap_or(Value::Undefined)
        } else if code.strict || code.kind == FunctionKind::Arrow {
            this
        } else if matches!(this, Value::Undefined | Value::Null) {
            self.global_this_value()
        } else if super::operations::is_primitive(&this) {
            self.coerce_object(this)?
        } else {
            this
        };
        self.enter_nested_run(0);
        if self.nested_runs == 1 {
            crate::profile::script_entered();
        }
        let mirror_base = self.debugger.mirror.len();
        let frame_floor = self.frames.len();
        let stack_floor = self.vm_stack.len();
        let handler_floor = self.vm_handlers.len();
        let chain_floor = self.vm_chains.len();
        let pending_floor = self.vm_pending.len();
        let iter_floor = self.vm_iters.len();
        let heap = unsafe { &*super::heap::heap_ptr(self.heap_id) };
        if code.uses_regs {
            let reg_count = code.registers as usize;
            let param_count = code.param_slots.len();
            reserve_headroom(&mut self.vm_stack, 1 + reg_count + code.max_pushes as usize);
            let keep = args.len().min(param_count);
            let arg_start = stack_floor + 1;
            // safety: headroom for 1 + reg_count slots was reserved above
            unsafe {
                let ptr = self.vm_stack.as_mut_ptr().add(stack_floor);
                ptr.write(callee.clone());
                for (i, value) in args.iter().take(keep).enumerate() {
                    ptr.add(1 + i).write(value.clone());
                }
                for i in keep..reg_count {
                    ptr.add(1 + i).write(Value::Undefined);
                }
                self.vm_stack.set_len(arg_start + reg_count);
            }
            self.frames.push(Frame {
                code: code.clone(),
                closure: Some(closure.clone()),
                pc: code.entry,
                reg_base: arg_start,
                stack_base: arg_start + reg_count,
                return_base: stack_floor,
                return_target: std::ptr::null(),
                handler_base: handler_floor as u32,
                chain_base: chain_floor as u32,
                pending_base: pending_floor as u32,
                iter_base: iter_floor as u32,
                scope: closure.scope.clone(),
                this,
                function: Value::Undefined,
                scopes: 0,
                escaped_scopes: 0,
                flags: FLAG_USES_REGS | FLAG_CALLEE_ON_STACK,
                extra: None,
            });
        } else {
            let mut slots = heap.alloc_scope_slots(code.layout.names.len(), false);
            for (position, slot) in code.param_slots.iter().enumerate() {
                if let Some(slot) = slot
                    && let Some(value) = args.get(position)
                {
                    let old = std::mem::replace(
                        unsafe { slots.get_unchecked_mut(*slot as usize) },
                        value.clone(),
                    );
                    old.fast_drop();
                }
            }
            if let Some(rest_slot) = code.rest_slot {
                let start = code.param_slots.len();
                let rest = if args.len() > start {
                    args[start..].to_vec()
                } else {
                    Vec::new()
                };
                let rest_arr = heap.alloc_array_fast(ArrayData::from(rest));
                let old = std::mem::replace(
                    unsafe { slots.get_unchecked_mut(rest_slot as usize) },
                    Value::Array(rest_arr),
                );
                old.fast_drop();
            }
            let scope = heap.alloc_scope_fast(Scope {
                slots,
                parent: closure.scope.clone(),
                layout: code.layout.clone(),
                extra: Grown::default(),
            });
            reserve_headroom(&mut self.vm_stack, 1 + code.max_pushes as usize);
            unsafe { push_unchecked(&mut self.vm_stack, callee.clone()) };
            let arg_start = self.vm_stack.len();
            self.frames.push(Frame {
                code: code.clone(),
                closure: Some(closure.clone()),
                pc: code.entry,
                reg_base: arg_start,
                stack_base: arg_start,
                return_base: stack_floor,
                return_target: std::ptr::null(),
                handler_base: handler_floor as u32,
                chain_base: chain_floor as u32,
                pending_base: pending_floor as u32,
                iter_base: iter_floor as u32,
                scope: Some(scope),
                this,
                function: Value::Undefined,
                scopes: 0,
                escaped_scopes: 0,
                flags: FLAG_OWNS_SCOPE | FLAG_CALLEE_ON_STACK,
                extra: None,
            });
        }
        let result = self.run_frames(frame_floor);
        if result.is_err() {
            self.frames.truncate(frame_floor);
            truncate_stack(&mut self.vm_stack, stack_floor);
            self.vm_handlers.truncate(handler_floor);
            self.vm_chains.truncate(chain_floor);
            self.vm_pending.truncate(pending_floor);
            self.vm_iters.truncate(iter_floor);
        }
        debug_assert_eq!(self.frames.len(), frame_floor);
        debug_assert_eq!(self.vm_stack.len(), stack_floor);
        debug_assert_eq!(self.vm_handlers.len(), handler_floor);
        debug_assert_eq!(self.vm_chains.len(), chain_floor);
        debug_assert_eq!(self.vm_pending.len(), pending_floor);
        debug_assert_eq!(self.vm_iters.len(), iter_floor);
        self.debugger.mirror.truncate(mirror_base);
        self.nested_runs -= 1;
        if self.nested_runs == 0 {
            self.debug_task_ended();
        }
        match result? {
            RunResult::Return(value) => Ok(value),
            _ => Err(runtime_error("a plain call cannot suspend")),
        }
    }

    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "windows", target_os = "linux")
    ))]
    pub(super) fn jit_callback_enter(&mut self, here: usize) -> bool {
        if self.debugger.active || self.frames.len() >= MAX_FRAMES {
            return false;
        }
        if !self.enter_nested_stack_check(here) {
            return false;
        }
        self.enter_nested_run(0);
        if self.nested_runs == 1 {
            crate::profile::script_entered();
        }
        true
    }

    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "windows", target_os = "linux")
    ))]
    #[inline(always)]
    pub(super) fn raise_young_floor(&mut self, floor: [u64; 3]) {
        self.young_floors[self.nested_runs - 1] = floor;
    }

    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "windows", target_os = "linux")
    ))]
    pub(super) fn jit_callback_exit(&mut self, mirror_base: usize) {
        self.debugger.mirror.truncate(mirror_base);
        self.nested_runs -= 1;
        if self.nested_runs == 0 {
            self.debug_task_ended();
        }
    }

    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "windows", target_os = "linux")
    ))]
    pub(super) fn jit_callback_safepoint(&self, sampling: bool) -> u64 {
        self.safepoint_target(sampling)
    }

    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "windows", target_os = "linux")
    ))]
    #[cold]
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn jit_callback_finish_slow(
        &mut self,
        frame_floor: usize,
        stack_floor: usize,
        handler_floor: usize,
        chain_floor: usize,
        pending_floor: usize,
        iter_floor: usize,
        err: Option<ScriptError>,
    ) -> Result<Value, ScriptError> {
        let outcome = match err {
            None => self.run_frames(frame_floor),
            Some(error) if self.interrupted => Err(error),
            Some(error) => {
                let thrown = self.take_thrown(error);
                self.note_thrown(&thrown);
                if self.debugger.active {
                    self.debug_thrown(&thrown);
                }
                match self.unwind(frame_floor, thrown) {
                    Ok(Some(res)) => Ok(res),
                    Ok(None) => self.run_frames(frame_floor),
                    Err(unhandled) => Err(unhandled),
                }
            }
        };
        if outcome.is_err() {
            self.frames.truncate(frame_floor);
            truncate_stack(&mut self.vm_stack, stack_floor);
            self.vm_handlers.truncate(handler_floor);
            self.vm_chains.truncate(chain_floor);
            self.vm_pending.truncate(pending_floor);
            self.vm_iters.truncate(iter_floor);
        }
        debug_assert_eq!(self.frames.len(), frame_floor);
        debug_assert_eq!(self.vm_stack.len(), stack_floor);
        debug_assert_eq!(self.vm_handlers.len(), handler_floor);
        debug_assert_eq!(self.vm_chains.len(), chain_floor);
        debug_assert_eq!(self.vm_pending.len(), pending_floor);
        debug_assert_eq!(self.vm_iters.len(), iter_floor);
        match outcome? {
            RunResult::Return(value) => Ok(value),
            _ => Err(runtime_error("a plain call cannot suspend")),
        }
    }

    pub(super) fn construct(
        &mut self,
        callee: Value,
        arguments: Vec<Value>,
        new_target: Option<Value>,
    ) -> Result<Value, ScriptError> {
        let _heap = super::heap::enter(self.heap_id);
        let new_target = new_target.unwrap_or_else(|| callee.clone());
        match self.prepare_construct(callee, arguments, new_target)? {
            Prepared::Done(value) => Ok(value),
            Prepared::Frame(frame) => self.run_to_value(frame),
        }
    }

    fn run_to_value(&mut self, frame: Frame) -> Result<Value, ScriptError> {
        match self.run(frame)? {
            RunResult::Return(value) => Ok(value),
            _ => Err(runtime_error("a plain call cannot suspend")),
        }
    }

    pub(super) fn closure_of(value: &Value) -> Option<Rc<Closure>> {
        match value {
            Value::Object(object) => match &object.borrow().class {
                ObjectClass::Function(closure) => Some(closure.clone()),
                _ => None,
            },
            _ => None,
        }
    }

    fn prepare_call(
        &mut self,
        callee: Value,
        this: Value,
        arguments: Vec<Value>,
        _new_target: Option<Value>,
    ) -> Result<Prepared, ScriptError> {
        // native functions can call each other without a frame of script between them
        if crate::stack::below(8) == Some(true) {
            return Err(self.range_error("Maximum call stack size exceeded"));
        }
        let callee = callee.resolve();
        if let Value::Object(object) = &callee {
            enum CallKind {
                Function(Rc<Closure>),
                Bound(Value, Value, Vec<Value>),
                Native(Rc<Native>),
                Proxy(Rc<super::reflect::ProxyData>),
                NotCallable,
            }
            let kind = match &object.borrow().class {
                ObjectClass::Function(closure) => CallKind::Function(closure.clone()),
                ObjectClass::Bound(bound) => CallKind::Bound(
                    bound.target.clone(),
                    bound.this.clone(),
                    bound.arguments.clone(),
                ),
                ObjectClass::Native(native) => CallKind::Native(native.clone()),
                ObjectClass::Proxy(proxy) => CallKind::Proxy(proxy.clone()),
                _ => CallKind::NotCallable,
            };
            match kind {
                CallKind::Function(closure) => {
                    let callee_realm = self.object_realm(object);
                    if callee_realm != self.active_realm {
                        let result = self.with_realm(callee_realm, |rt| {
                            match rt.prepare_call(callee, this, arguments, None)? {
                                Prepared::Done(value) => Ok(value),
                                Prepared::Frame(frame) => rt.run_to_value(frame),
                            }
                        })?;
                        return Ok(Prepared::Done(result));
                    }
                    if matches!(
                        closure.code.kind,
                        FunctionKind::ClassConstructor | FunctionKind::DerivedConstructor
                    ) {
                        return Err(self.type_error(format!(
                            "class constructor {} cannot be invoked without 'new'",
                            closure.code.name
                        )));
                    }
                    let this = if closure.code.uses_lexical_this {
                        closure.lexical_this().unwrap_or(Value::Undefined)
                    } else if closure.code.strict || closure.code.kind == FunctionKind::Arrow {
                        this
                    } else if matches!(this, Value::Undefined | Value::Null) {
                        self.global_this_value()
                    } else if super::operations::is_primitive(&this) {
                        self.coerce_object(this)?
                    } else {
                        this
                    };
                    if closure.code.is_generator {
                        let frame = self.function_frame(
                            &closure,
                            &callee,
                            this,
                            Value::Undefined,
                            arguments,
                            false,
                        );
                        let frame = if closure.code.simple_params {
                            frame
                        } else {
                            match self.run(frame)? {
                                RunResult::Yield(_, suspended)
                                | RunResult::YieldRaw(_, suspended) => *suspended,
                                RunResult::Return(_) | RunResult::Await(..) => {
                                    return Err(runtime_error(
                                        "generator parameter setup did not suspend",
                                    ));
                                }
                            }
                        };
                        return Ok(Prepared::Done(
                            self.make_generator(&callee, &closure, frame)?,
                        ));
                    }
                    if closure.code.is_async {
                        let frame = self.function_frame(
                            &closure,
                            &callee,
                            this,
                            Value::Undefined,
                            arguments,
                            false,
                        );
                        return Ok(Prepared::Done(self.start_async(frame)?));
                    }
                    let frame = self.function_frame(
                        &closure,
                        &callee,
                        this,
                        Value::Undefined,
                        arguments,
                        false,
                    );
                    return Ok(Prepared::Frame(frame));
                }
                CallKind::Bound(target, this, mut all) => {
                    all.extend(arguments);
                    return self.prepare_call(target, this, all, None);
                }
                CallKind::Native(native) => {
                    let callee_realm = self.object_realm(object);
                    match native.as_ref() {
                        // keep Function.prototype.call and apply on the bytecode frame stack so
                        // they avoid Rust stack recursion and preserve safepoint GC eligibility
                        Native::FunctionCall => {
                            if !is_callable(&this) {
                                return Err(self.with_realm(callee_realm, |rt| {
                                    rt.type_error("Function.prototype.call called on non-function")
                                }));
                            }
                            let mut arguments = arguments.into_iter();
                            let receiver = arguments.next().unwrap_or(Value::Undefined);
                            return self.prepare_call(this, receiver, arguments.collect(), None);
                        }
                        // these act for the window whose code called them, such as the frame a
                        // message came from
                        Native::Global(_) => {
                            return self
                                .call_native(&native, this, arguments)
                                .map(Prepared::Done);
                        }
                        Native::FunctionApply => {
                            let (receiver, list) = self.with_realm(callee_realm, |rt| {
                                if !is_callable(&this) {
                                    return Err(rt.type_error(
                                        "Function.prototype.apply was called on a non-function",
                                    ));
                                }
                                let receiver =
                                    arguments.first().cloned().unwrap_or(Value::Undefined);
                                let list = rt.array_like_values(
                                    arguments.get(1).unwrap_or(&Value::Undefined),
                                )?;
                                Ok((receiver, list))
                            })?;
                            return self.prepare_call(this, receiver, list, None);
                        }
                        Native::Reflect(super::reflect::ReflectMethod::Apply) => {
                            let (target, receiver, list) = self.with_realm(callee_realm, |rt| {
                                let target = arguments.first().cloned().unwrap_or(Value::Undefined);
                                if !is_callable(&target) {
                                    return Err(
                                        rt.type_error("Reflect.apply target is not a function")
                                    );
                                }
                                let receiver =
                                    arguments.get(1).cloned().unwrap_or(Value::Undefined);
                                let args_list = arguments.get(2).unwrap_or(&Value::Undefined);
                                if super::operations::is_primitive(args_list) {
                                    return Err(rt.type_error(
                                        "CreateListFromArrayLike called on non-object",
                                    ));
                                }
                                let list = rt.array_like_list(args_list)?;
                                Ok((target, receiver, list))
                            })?;
                            return self.prepare_call(target, receiver, list, None);
                        }
                        Native::Reflect(super::reflect::ReflectMethod::Get) => {
                            let outcome = self.with_realm(callee_realm, |rt| {
                                let target = arguments.first().cloned().unwrap_or(Value::Undefined);
                                if super::operations::is_primitive(&target) {
                                    return Err(rt.type_error("Reflect target must be an object"));
                                }
                                let key = rt.coerce_key(
                                    arguments.get(1).cloned().unwrap_or(Value::Undefined),
                                )?;
                                let receiver = if arguments.len() > 2 {
                                    arguments[2].clone()
                                } else {
                                    target.clone()
                                };
                                match &target {
                                    Value::Object(object) => {
                                        rt.ordinary_get_tail(object.clone(), &key, &receiver)
                                    }
                                    other => rt.get_property_tail(other, &key),
                                }
                            })?;
                            return match outcome {
                                super::operations::GetOutcome::Value(value) => {
                                    Ok(Prepared::Done(value))
                                }
                                super::operations::GetOutcome::Call {
                                    callee,
                                    this,
                                    arguments,
                                } => self.prepare_call(callee, this, arguments, None),
                            };
                        }
                        other => {
                            return Ok(Prepared::Done(self.with_realm(callee_realm, |rt| {
                                rt.call_native(other, this, arguments)
                            })?));
                        }
                    }
                }
                CallKind::Proxy(proxy) => {
                    if !proxy.callable {
                        return Err(self.type_error("value is not a function"));
                    }
                    let (target, trap) = self.proxy_trap(&proxy, "apply")?;
                    return match trap {
                        Some(trap) => {
                            let handler =
                                proxy.handler.borrow().clone().unwrap_or(Value::Undefined);
                            let list = self.make_array(arguments);
                            self.prepare_call(trap, handler, vec![target, this, list], None)
                        }
                        None => self.prepare_call(target, this, arguments, None),
                    };
                }
                CallKind::NotCallable => {
                    return Err(self.type_error("value is not a function"));
                }
            }
        }
        Ok(Prepared::Done(self.call_host(callee, this, arguments)?))
    }

    fn prepare_construct(
        &mut self,
        callee: Value,
        arguments: Vec<Value>,
        new_target: Value,
    ) -> Result<Prepared, ScriptError> {
        let callee = callee.resolve();
        if let Value::Object(object) = &callee {
            let class = object.borrow().class.clone();
            match class {
                ObjectClass::Function(closure) => {
                    let kind = closure.code.kind;
                    if !matches!(
                        kind,
                        FunctionKind::Normal
                            | FunctionKind::ClassConstructor
                            | FunctionKind::DerivedConstructor
                    ) || closure.code.is_async
                        || closure.code.is_generator
                    {
                        return Err(
                            self.type_error(format!("{} is not a constructor", closure.code.name))
                        );
                    }
                    let callee_realm = self.object_realm(object);
                    if callee_realm != self.active_realm {
                        let caller_realm = self.active_realm;
                        let result = self.with_realm(callee_realm, |rt| {
                            match rt.prepare_construct(callee, arguments, new_target)? {
                                Prepared::Done(value) => Ok(value),
                                Prepared::Frame(mut frame) => {
                                    if frame.code.kind == FunctionKind::DerivedConstructor {
                                        frame.extra_mut().construct_realm = Some(caller_realm);
                                    }
                                    rt.run_to_value(frame)
                                }
                            }
                        })?;
                        return Ok(Prepared::Done(result));
                    }
                    let this = if kind == FunctionKind::DerivedConstructor {
                        Value::Uninitialized
                    } else {
                        let prototype = self.prototype_from_constructor(&new_target)?;
                        let instance = Value::Object(new_object(JsObject::with_prototype(
                            Some(prototype),
                            ObjectClass::Ordinary,
                        )));
                        if kind == FunctionKind::ClassConstructor {
                            self.initialize_fields(&closure, &instance)?;
                        }
                        instance
                    };
                    let frame =
                        self.function_frame(&closure, &callee, this, new_target, arguments, true);
                    return Ok(Prepared::Frame(frame));
                }
                ObjectClass::Bound(bound) => {
                    let super::object::BoundFunction {
                        target,
                        arguments: bound,
                        ..
                    } = *bound;
                    let mut all = bound;
                    all.extend(arguments);
                    let new_target = if ObjectHandle::ptr_eq(
                        object,
                        match &new_target {
                            Value::Object(target) => target,
                            _ => object,
                        },
                    ) {
                        target.clone()
                    } else {
                        new_target
                    };
                    return self.prepare_construct(target, all, new_target);
                }
                ObjectClass::Native(native) => {
                    if !native.is_constructor() {
                        return Err(self.type_error("value is not a constructor"));
                    }
                    let callee_realm = self.object_realm(object);
                    return Ok(Prepared::Done(self.with_realm(callee_realm, |rt| {
                        rt.construct_native(
                            Rc::unwrap_or_clone(native),
                            arguments,
                            new_target,
                            Some(object),
                        )
                    })?));
                }
                ObjectClass::Proxy(proxy) => {
                    if !proxy.constructor {
                        return Err(self.type_error("value is not a constructor"));
                    }
                    let (target, trap) = self.proxy_trap(&proxy, "construct")?;
                    return match trap {
                        Some(trap) => {
                            let handler =
                                proxy.handler.borrow().clone().unwrap_or(Value::Undefined);
                            let list = self.make_array(arguments);
                            let result =
                                self.call_function(trap, handler, vec![target, list, new_target])?;
                            if super::operations::is_primitive(&result) {
                                return Err(
                                    self.type_error("proxy construct trap returned a non-object")
                                );
                            }
                            Ok(Prepared::Done(result))
                        }
                        None => self.prepare_construct(target, arguments, new_target),
                    };
                }
                _ => return Err(self.type_error("value is not a constructor")),
            }
        }
        Err(self.type_error(match callee {
            Value::Builtin(_) => "value is not a constructor".to_string(),
            other => format!("{} is not a constructor", other.string_value()),
        }))
    }

    // the prototype for a new instance: new.target's prototype property, or Object.prototype
    pub(super) fn prototype_from_constructor(
        &mut self,
        new_target: &Value,
    ) -> Result<ObjectHandle, ScriptError> {
        let default = self.intrinsics.object_prototype.clone();
        self.prototype_from_constructor_or(new_target, &default)
    }

    pub(super) fn prototype_from_constructor_or(
        &mut self,
        new_target: &Value,
        default: &ObjectHandle,
    ) -> Result<ObjectHandle, ScriptError> {
        let prototype = self.get_property(new_target, "prototype")?;
        match self.prototype_object(&prototype) {
            Some(prototype) => Ok(prototype),
            None => {
                let target_realm = self.get_function_realm(new_target)?;
                if target_realm != self.active_realm {
                    let target_intrinsics = self.intrinsics_of(target_realm);
                    if let Some(mapped) = self
                        .intrinsics
                        .matching_prototype(default, target_intrinsics)
                    {
                        return Ok(mapped);
                    }
                }
                Ok(default.clone())
            }
        }
    }

    pub(super) fn get_function_realm(&mut self, value: &Value) -> Result<u16, ScriptError> {
        let mut current = value.clone();
        loop {
            let Value::Object(object) = current else {
                return Ok(self.active_realm);
            };
            let class = object.borrow().class.clone();
            match class {
                ObjectClass::Bound(bound) => current = bound.target,
                ObjectClass::Proxy(proxy) => match proxy.target.borrow().clone() {
                    Some(target) => current = target,
                    None => {
                        return Err(self.type_error(
                            "Cannot perform 'GetFunctionRealm' on a proxy that has been revoked",
                        ));
                    }
                },
                ObjectClass::Function(_) | ObjectClass::Native(_) => {
                    return Ok(self.object_realm(&object));
                }
                _ => return Ok(self.active_realm),
            }
        }
    }

    pub(super) fn initialize_fields(
        &mut self,
        closure: &Rc<Closure>,
        instance: &Value,
    ) -> Result<(), ScriptError> {
        for field in closure
            .class_fields()
            .iter()
            .flat_map(|fields| fields.iter())
        {
            self.install_field(field, instance)?;
        }
        Ok(())
    }

    fn private_method(method: &Value) -> Property {
        Property {
            slot: Slot::Data(method.clone()),
            enumerable: false,
            writable: false,
            configurable: false,
        }
    }

    // gives an instance just made its fields, or says that one of them needs script to run
    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "windows", target_os = "linux")
    ))]
    pub(super) fn plain_fields(object: &mut JsObject, fields: &[FieldDefinition]) -> bool {
        fields.iter().all(|field| {
            let property = match &field.kind {
                FieldKind::Constant(value) if field.private => Property::hidden(value.clone()),
                FieldKind::Constant(value) => Property::data(value.clone()),
                FieldKind::Method(method) => Self::private_method(method),
                _ => return false,
            };
            object.define_key(&field.key, property);
            true
        })
    }

    fn install_field(
        &mut self,
        field: &FieldDefinition,
        target: &Value,
    ) -> Result<(), ScriptError> {
        let Some(object) = self.backing_object(target) else {
            return Err(self.type_error("fields need an object"));
        };
        match &field.kind {
            FieldKind::Constant(_) | FieldKind::Field(_) => {
                let value = match &field.kind {
                    FieldKind::Field(initializer) => {
                        self.call_function(initializer.clone(), target.clone(), Vec::new())?
                    }
                    FieldKind::Constant(value) => value.clone(),
                    _ => unreachable!("only fields come here"),
                };
                if field.private {
                    if !object.borrow().extensible {
                        return Err(
                            self.type_error("Cannot add private member to non-extensible object")
                        );
                    }
                    if object.borrow().contains_key(&field.key) {
                        return Err(self.type_error("private field is already defined"));
                    }
                    object
                        .borrow_mut()
                        .define_key(&field.key, Property::hidden(value));
                } else if !object.borrow_mut().add_plain_data(&field.key, &value) {
                    self.create_data_property_or_throw(target, field.key.to_string(), value)?;
                }
            }
            FieldKind::Method(method) => {
                if field.private && !object.borrow().extensible {
                    return Err(
                        self.type_error("Cannot add private member to non-extensible object")
                    );
                }
                object
                    .borrow_mut()
                    .define_key(&field.key, Self::private_method(method));
            }
            FieldKind::Getter(getter) => {
                if field.private && !object.borrow().extensible {
                    return Err(
                        self.type_error("Cannot add private member to non-extensible object")
                    );
                }
                self.merge_accessor(&object, &field.key, Some(getter.clone()), None, false)?;
            }
            FieldKind::Setter(setter) => {
                if field.private && !object.borrow().extensible {
                    return Err(
                        self.type_error("Cannot add private member to non-extensible object")
                    );
                }
                self.merge_accessor(&object, &field.key, None, Some(setter.clone()), false)?;
            }
            FieldKind::StaticBlock(block) => {
                self.call_function(block.clone(), target.clone(), Vec::new())?;
            }
        }
        Ok(())
    }

    pub(super) fn merge_accessor(
        &mut self,
        object: &ObjectHandle,
        key: &str,
        getter: Option<Value>,
        setter: Option<Value>,
        enumerable: bool,
    ) -> Result<(), ScriptError> {
        let ok = object
            .borrow_mut()
            .merge_accessor_fast(key, getter, setter, enumerable)
            .is_ok();
        if !ok {
            return Err(self.type_error(format!("Cannot redefine property: {key}")));
        }
        Ok(())
    }

    fn new_scope(&mut self, layout: Rc<Layout>, parent: Option<ScopeRef>) -> ScopeRef {
        Scope::new(layout, parent)
    }

    // the function object a frame runs, which is not the one called when that was bound
    pub(super) fn running_function(&self, top: usize) -> Value {
        Self::unbound(self.frames[top].function_value(&self.vm_stack))
    }

    pub(super) fn unbound(mut function: Value) -> Value {
        while let Value::Object(object) = &function {
            let target = match &object.borrow().class {
                ObjectClass::Bound(bound) => bound.target.clone(),
                _ => break,
            };
            function = target;
        }
        function
    }

    fn function_frame(
        &mut self,
        closure: &Rc<Closure>,
        function: &Value,
        this: Value,
        new_target: Value,
        arguments: Vec<Value>,
        construct: bool,
    ) -> Frame {
        let code = closure.code.clone();
        if code.uses_regs {
            let mut frame = Frame::new(
                code,
                Some(closure.clone()),
                closure.scope.clone(),
                this,
                new_target,
                function.clone(),
                Vec::new(),
            );
            frame.flags |= FLAG_USES_REGS;
            if construct {
                frame.flags |= FLAG_CONSTRUCT;
            }
            if !arguments.is_empty() {
                frame.extra_mut().init_args = arguments;
            }
            return frame;
        }
        let parent = if let Some(layout) = &code.self_scope {
            let scope = self.new_scope(layout.clone(), closure.scope.clone());
            scope.borrow_mut().slots[0] = function.clone();
            Some(scope)
        } else {
            closure.scope.clone()
        };
        let scope = self.new_scope(code.layout.clone(), parent);
        if let Some(slot) = code.ctor_slot {
            scope.borrow_mut().slots[slot as usize] = function.clone();
        }
        let simple = code.simple_params;
        let moves = !code.reads_arguments;
        let mut frame = Frame::new(
            code.clone(),
            Some(closure.clone()),
            Some(scope.clone()),
            this,
            new_target,
            function.clone(),
            if moves { Vec::new() } else { arguments.clone() },
        );
        frame.flags |= FLAG_OWNS_SCOPE;
        if construct {
            frame.flags |= FLAG_CONSTRUCT;
        }
        if simple {
            let mut scope = scope.borrow_mut();
            let mut args = arguments;
            for (position, slot) in code.param_slots.iter().enumerate() {
                if let Some(slot) = slot {
                    scope.slots[*slot as usize] = match args.get_mut(position) {
                        Some(value) if moves => std::mem::replace(value, Value::Undefined),
                        Some(value) => value.clone(),
                        None => Value::Undefined,
                    };
                }
            }
            if let Some(rest_slot) = code.rest_slot {
                let start = code.param_slots.len();
                let rest = if args.len() > start {
                    if moves {
                        args.split_off(start)
                    } else {
                        args[start..].to_vec()
                    }
                } else {
                    Vec::new()
                };
                scope.slots[rest_slot as usize] = Self::new_array(rest);
            }
        } else {
            {
                let mut scope = scope.borrow_mut();
                for (slot, kind) in scope.slots.iter_mut().zip(code.layout.kinds.iter()) {
                    if *kind == BindingKind::Param {
                        *slot = Value::Uninitialized;
                    }
                }
            }
            let arguments = Self::new_array(arguments);
            frame.extra_mut().saved_stack.push(arguments);
        }
        frame
    }

    // host callables: builtins and the constructors the runtime exposes
    fn call_host(
        &mut self,
        callee: Value,
        this: Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        match callee {
            Value::Builtin(builtin) => match builtin.as_ref() {
                Builtin::Native(native) => self.call_native(native, this, arguments),
                _ => self.call_builtin(builtin, arguments),
            },
            other => Err(self.type_error(format!("{} is not a function", other.string_value()))),
        }
    }

    pub(super) fn construct_error_object(
        &mut self,
        kind: &str,
        arguments: Vec<Value>,
        new_target: &Value,
    ) -> Result<Value, ScriptError> {
        let default = self.error_prototype(kind);
        let prototype = match new_target {
            Value::Object(_) => self.prototype_from_constructor_or(new_target, &default)?,
            _ => default,
        };
        let mut object = JsObject::with_prototype(Some(prototype), ObjectClass::Error);
        // AggregateError(errors, message, options) and SuppressedError(error, suppressed, message)
        // take their message after the values they carry
        let message_at = match kind {
            "AggregateError" => 1,
            "SuppressedError" => 2,
            _ => 0,
        };
        if let Some(message) = arguments
            .get(message_at)
            .filter(|value| !matches!(value, Value::Undefined))
        {
            let message = self.coerce_string(message.clone())?;
            object.define(
                "message".to_string(),
                Property::hidden(Value::String(message.into())),
            );
        }
        if kind != "SuppressedError"
            && let Some(options @ Value::Object(_)) = arguments.get(message_at + 1)
            && self.has_property(options, "cause")?
        {
            let cause = self.get_property(options, "cause")?;
            object.define("cause".to_string(), Property::hidden(cause));
        }
        let argument = |index: usize| arguments.get(index).cloned().unwrap_or(Value::Undefined);
        match kind {
            "AggregateError" => {
                let errors = self.iterate_to_vec(argument(0))?;
                object.define(
                    "errors".to_string(),
                    Property::hidden(Self::new_array(errors)),
                );
            }
            "SuppressedError" => {
                object.define("error".to_string(), Property::hidden(argument(0)));
                object.define("suppressed".to_string(), Property::hidden(argument(1)));
            }
            _ => {}
        }
        Ok(self.with_stack(object))
    }

    // ---- the run loop ----

    fn push_frame(&mut self, mut frame: Frame) {
        let base = self.vm_stack.len();
        frame.return_base = base;
        frame.reg_base = base;
        frame.handler_base = self.vm_handlers.len() as u32;
        frame.chain_base = self.vm_chains.len() as u32;
        frame.pending_base = self.vm_pending.len() as u32;
        frame.iter_base = self.vm_iters.len() as u32;
        if let Some(extra) = frame.extra.as_mut() {
            if !extra.handlers.is_empty() {
                self.vm_handlers.append(&mut extra.handlers);
            }
            if !extra.chains.is_empty() {
                self.vm_chains.append(&mut extra.chains);
            }
            if !extra.pending.is_empty() {
                self.vm_pending.append(&mut extra.pending);
            }
        }
        if frame.uses_regs() {
            let reg_count = frame.code.registers as usize;
            self.vm_stack.resize(base + reg_count, Value::Undefined);
            if let Some(extra) = frame.extra.as_mut() {
                let mut args = std::mem::take(&mut extra.init_args);
                for (position, slot) in frame.code.param_slots.iter().enumerate() {
                    if let Some(slot) = slot {
                        self.vm_stack[base + *slot as usize] = match args.get_mut(position) {
                            Some(value) => std::mem::replace(value, Value::Undefined),
                            None => Value::Undefined,
                        };
                    }
                }
                if extra.is_empty() {
                    frame.extra = None;
                }
            }
            frame.stack_base = base + reg_count;
        } else {
            frame.stack_base = base;
            if let Some(extra) = frame.extra.as_mut() {
                if !extra.saved_stack.is_empty() {
                    self.vm_stack.append(&mut extra.saved_stack);
                }
                if extra.is_empty() {
                    frame.extra = None;
                }
            }
        }
        self.frames.push(frame);
    }

    pub(super) fn run(&mut self, frame: Frame) -> Result<RunResult, ScriptError> {
        self.run_frame(frame, false)
    }

    fn run_frame(&mut self, frame: Frame, entry: bool) -> Result<RunResult, ScriptError> {
        let _heap = super::heap::enter(self.heap_id);
        let marker = 0u8;
        let here = std::hint::black_box(&marker) as *const u8 as usize;
        if !self.enter_nested_stack_check(here) {
            return Err(self.range_error("Maximum call stack size exceeded"));
        }
        self.enter_nested_run(if entry && self.extension_page {
            frame.code.text.len()
        } else {
            0
        });
        if self.nested_runs == 1 {
            crate::profile::script_entered();
        }
        let mirror_base = self.debugger.mirror.len();
        let frame_floor = self.frames.len();
        let stack_floor = self.vm_stack.len();
        let handler_floor = self.vm_handlers.len();
        let chain_floor = self.vm_chains.len();
        let pending_floor = self.vm_pending.len();
        let iter_floor = self.vm_iters.len();
        self.push_frame(frame);
        let result = self.run_frames(frame_floor);
        if result.is_err() {
            self.frames.truncate(frame_floor);
            truncate_stack(&mut self.vm_stack, stack_floor);
            self.vm_handlers.truncate(handler_floor);
            self.vm_chains.truncate(chain_floor);
            self.vm_pending.truncate(pending_floor);
            self.vm_iters.truncate(iter_floor);
        }
        debug_assert_eq!(self.frames.len(), frame_floor);
        debug_assert_eq!(self.vm_stack.len(), stack_floor);
        debug_assert_eq!(self.vm_handlers.len(), handler_floor);
        debug_assert_eq!(self.vm_chains.len(), chain_floor);
        debug_assert_eq!(self.vm_pending.len(), pending_floor);
        debug_assert_eq!(self.vm_iters.len(), iter_floor);
        self.debugger.mirror.truncate(mirror_base);
        self.nested_runs -= 1;
        if self.nested_runs == 0 {
            self.debug_task_ended();
        }
        result
    }

    fn enter_nested_run(&mut self, entry_bytes: usize) {
        if std::mem::take(&mut self.leaf_call) {
            panic!("a call that runs no script ran one");
        }
        if self.nested_runs == 0 {
            self.entry_realm = self.active_realm;
            if self.extension_page {
                self.set_step_limit(Some(super::workers::extension_startup_steps(entry_bytes)));
            } else if self.interrupted
                && self.step_limit.is_none()
                && crate::host::interrupt::watching()
            {
                self.interrupted = false;
            }
        }
        self.nested_runs += 1;
        self.young_floors.truncate(self.nested_runs - 1);
        self.young_floors
            .push(super::heap::birth_floor(self.heap_id));
    }

    fn safepoint_target(&self, sampling: bool) -> u64 {
        if self.interrupted {
            return 0;
        }
        let mut target = self
            .step_limit
            .map_or(u64::MAX, |limit| limit.saturating_add(1));
        if sampling {
            target = target.min(self.steps.saturating_add(1024));
        } else if self.gc_inhibit == 0 || self.web_mode {
            target = target.min(self.steps.saturating_add(32_768));
        }
        target
    }

    pub(super) fn check_interrupt(&mut self) -> Result<(), ScriptError> {
        if crate::host::interrupt::stopped() {
            self.interrupted = true;
            return Err(super::runtime_error("script execution interrupted"));
        }
        if self.interrupted || self.step_limit.is_some_and(|limit| self.steps > limit) {
            self.interrupted = true;
            return Err(super::runtime_error("script exceeded its step limit"));
        }
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn hit_safepoint(&mut self, sampling: bool) -> Result<u64, ScriptError> {
        self.check_interrupt()?;
        if sampling {
            self.sample_script();
        }
        self.collect_at_safepoint();
        crate::host::between::pause();
        Ok(self.safepoint_target(sampling))
    }

    fn run_frames(&mut self, frame_floor: usize) -> Result<RunResult, ScriptError> {
        let sampling = crate::profile::enabled();
        loop {
            let outcome = if self.debugger.active {
                self.run_debug_step(frame_floor, sampling)
            } else {
                self.run_fast(frame_floor, sampling).map(Some)
            };
            match outcome {
                Ok(Some(result)) => return Ok(result),
                Ok(None) => {}
                Err(error) if self.interrupted => return Err(error),
                Err(error) => {
                    let thrown = self.take_thrown(error);
                    self.note_thrown(&thrown);
                    if self.debugger.active {
                        self.debug_thrown(&thrown);
                    }
                    if let Some(result) = self.unwind(frame_floor, thrown)? {
                        return Ok(result);
                    }
                }
            }
        }
    }

    fn run_debug_step(
        &mut self,
        frame_floor: usize,
        sampling: bool,
    ) -> Result<Option<RunResult>, ScriptError> {
        self.steps += 1;
        if sampling && self.steps.is_multiple_of(1024) {
            self.sample_script();
        }
        self.check_interrupt()?;
        self.debug_step();
        let top = self.frames.len() - 1;
        let pc = self.frames[top].pc;
        let op = self.frames[top].code.ops[pc];
        self.frames[top].pc = pc + 1;
        self.step_op(op, frame_floor)
    }

    // notes the functions running for the profile, each by its name and the line it starts on
    fn sample_script(&mut self) {
        thread_local! {
            static LABELS: RefCell<HashMap<usize, Rc<str>>> = RefCell::new(HashMap::default());
        }
        let label = |code: &Rc<Code>| {
            LABELS.with(|labels| {
                labels
                    .borrow_mut()
                    .entry(Rc::as_ptr(code) as usize)
                    .or_insert_with(|| {
                        let start = code.source.as_ref().map_or(0, |(_, start, _)| *start);
                        let before = code.text.get(..start).unwrap_or_default();
                        let line = before.matches('\n').count() + 1;
                        let column = before.len() - before.rfind('\n').map_or(0, |at| at + 1) + 1;
                        let name = if code.name.is_empty() {
                            "(anonymous)"
                        } else {
                            &code.name
                        };
                        format!("{name} {line}:{column}").into()
                    })
                    .clone()
            })
        };
        let stack: Vec<Rc<str>> = self.frames.iter().map(|frame| label(&frame.code)).collect();
        crate::profile::sample(&stack);
    }

    // throws a value inside the frame stack: the nearest handler takes it, or the run ends
    fn unwind(
        &mut self,
        frame_floor: usize,
        thrown: Value,
    ) -> Result<Option<RunResult>, ScriptError> {
        loop {
            if self.frames.len() <= frame_floor {
                return Err(self.throw_value(thrown));
            }
            let top = self.frames.len() - 1;
            let handler_base = self.frames[top].handler_base as usize;
            let handler = if self.vm_handlers.len() > handler_base {
                self.vm_handlers.pop()
            } else {
                None
            };
            if let Some(handler) = handler {
                let target_stack = self.frames[top].stack_base + handler.stack;
                truncate_stack(&mut self.vm_stack, target_stack);
                let frame = &mut self.frames[top];
                Self::restore_scopes(frame, handler.scopes);
                self.vm_chains
                    .truncate(frame.chain_base as usize + handler.chains);
                self.vm_iters
                    .truncate(frame.iter_base as usize + handler.iters);
                if handler.catch != NO_TARGET {
                    self.vm_stack.push(thrown);
                    frame.pc = handler.catch as usize;
                    self.note_caught();
                } else {
                    self.vm_pending.push(Pending::Throw(thrown));
                    frame.pc = handler.finally as usize;
                }
                return Ok(None);
            }
            if self.frames.len() == frame_floor + 1 {
                return Err(self.throw_value(thrown));
            }
            let finished = self.frames.pop().expect("frame");
            truncate_stack(&mut self.vm_stack, finished.return_base);
            self.vm_handlers.truncate(finished.handler_base as usize);
            self.vm_chains.truncate(finished.chain_base as usize);
            self.vm_pending.truncate(finished.pending_base as usize);
            self.vm_iters.truncate(finished.iter_base as usize);
        }
    }

    fn restore_scopes_fast(heap: &super::heap::Heap, frame: &mut Frame, target: u16) {
        while frame.scopes > target {
            let depth = frame.scopes;
            let popped = frame.scope.take();
            let parent = popped.as_ref().and_then(|scope| {
                unsafe { heap.scope_at_ref(scope, 0) }
                    .map(|s| s.parent.clone())
                    .unwrap_or_else(|| scope.borrow().parent.clone())
            });
            if depth >= frame.escaped_scopes
                && let Some(scope) = popped
            {
                heap.free_scope_fast(scope);
            }
            frame.scope = parent;
            frame.scopes -= 1;
            if frame.escaped_scopes > frame.scopes + 1 {
                frame.escaped_scopes = frame.scopes + 1;
            }
        }
    }

    fn restore_scopes(frame: &mut Frame, target: u16) {
        while frame.scopes > target {
            let depth = frame.scopes;
            let popped = frame.scope.take();
            let parent = popped
                .as_ref()
                .and_then(|scope| scope.borrow().parent.clone());
            if depth >= frame.escaped_scopes
                && let Some(scope) = popped
            {
                super::heap::free_scope(scope);
            }
            frame.scope = parent;
            frame.scopes -= 1;
            if frame.escaped_scopes > frame.scopes + 1 {
                frame.escaped_scopes = frame.scopes + 1;
            }
        }
    }

    fn with_scope_at<R>(frame: &Frame, depth: u16, read: impl FnOnce(&Scope) -> R) -> R {
        read(&Self::scope_at(frame, depth).borrow())
    }

    #[inline]
    fn scope_at(frame: &Frame, depth: u16) -> ScopeRef {
        let mut scope = frame.scope.clone().expect("a scope is present");
        for _ in 0..depth {
            let parent = scope.borrow().parent.clone().expect("scope depth is valid");
            scope = parent;
        }
        scope
    }

    // what answers for a name before its fallback binding: a with object that has
    // it, or a binding a direct eval grew, on the scopes nearer than depth
    fn shadowing(
        &mut self,
        scope: Option<ScopeRef>,
        name: &str,
        depth: u16,
    ) -> Result<Option<Shadow>, ScriptError> {
        let mut walk = scope;
        let mut level = 0;
        while let Some(current) = walk {
            if depth != GLOBAL && level >= depth {
                break;
            }
            let (object, grown, parent) = {
                let scope = current.borrow();
                (
                    (scope.layout.role == ScopeRole::With).then(|| scope.slots[0].clone()),
                    scope
                        .extra
                        .iter()
                        .position(|extra| &**extra == name)
                        .map(|position| scope.layout.names.len() + position),
                    scope.parent.clone(),
                )
            };
            if let Some(object) = object {
                if self.with_has(&object, name)? {
                    return Ok(Some(Shadow::With(object)));
                }
            } else if let Some(index) = grown {
                return Ok(Some(Shadow::Grown(current, index)));
            }
            walk = parent;
            level += 1;
        }
        Ok(None)
    }

    fn shadowing_loc(
        &mut self,
        scope: Option<ScopeRef>,
        name: &str,
        depth: u16,
    ) -> Result<Option<ShadowLoc>, ScriptError> {
        let mut walk = scope;
        let mut level = 0u16;
        while let Some(current) = walk {
            if depth != GLOBAL && level >= depth {
                break;
            }
            let (object, grown, parent) = {
                let scope = current.borrow();
                (
                    (scope.layout.role == ScopeRole::With).then(|| scope.slots[0].clone()),
                    scope
                        .extra
                        .iter()
                        .position(|extra| &**extra == name)
                        .map(|position| scope.layout.names.len() + position),
                    scope.parent.clone(),
                )
            };
            if let Some(object) = object {
                if self.with_has(&object, name)? {
                    return Ok(Some(ShadowLoc::With(object)));
                }
            } else if let Some(index) = grown {
                return Ok(Some(ShadowLoc::Grown(level, index as u16)));
            }
            walk = parent;
            level += 1;
        }
        Ok(None)
    }

    // whether a with object answers for a name its @@unscopables leaves alone
    fn with_has(&mut self, object: &Value, key: &str) -> Result<bool, ScriptError> {
        if !self.has_property(object, key)? {
            return Ok(false);
        }
        let unscopables = self.get_property(object, symbol_key!(unscopables))?;
        if super::operations::is_primitive(&unscopables) {
            return Ok(true);
        }
        Ok(!super::operations::is_truthy(
            &self.get_property(&unscopables, key)?,
        ))
    }

    // a compiled binding's value, which throws in its dead zone
    fn read_local(
        &mut self,
        top: usize,
        depth: u16,
        index: u16,
        name: u32,
    ) -> Result<Value, ScriptError> {
        let key = self.frames[top].code.names[name as usize].clone();
        self.read_local_named(top, depth, index, &key)
    }

    fn read_local_named(
        &mut self,
        top: usize,
        depth: u16,
        index: u16,
        name: &str,
    ) -> Result<Value, ScriptError> {
        let value = Self::with_scope_at(&self.frames[top], depth, |scope| {
            match &scope.slots[index as usize] {
                Value::Binding(cell) | Value::ConstBinding(cell) => cell.borrow().clone(),
                value => value.clone(),
            }
        });
        if matches!(value, Value::Uninitialized) {
            return Err(self.reference_error(format!("cannot access {name} before initialization")));
        }
        Ok(value)
    }

    fn local_layout_name(&self, top: usize, depth: u16, index: u16) -> Name {
        Self::with_scope_at(&self.frames[top], depth, |scope| {
            scope
                .layout
                .names
                .get(index as usize)
                .cloned()
                .unwrap_or_else(|| "".into())
        })
    }

    fn write_local(
        &mut self,
        top: usize,
        depth: u16,
        index: u16,
        name: u32,
        value: Value,
    ) -> Result<(), ScriptError> {
        let key = self.frames[top].code.names[name as usize].clone();
        self.write_local_named(top, depth, index, &key, value)
    }

    fn write_local_named(
        &mut self,
        top: usize,
        depth: u16,
        index: u16,
        name: &str,
        value: Value,
    ) -> Result<(), ScriptError> {
        let scope_ref = Self::scope_at(&self.frames[top], depth);
        let mut scope = scope_ref.borrow_mut();
        match &mut scope.slots[index as usize] {
            Value::Binding(cell) if !matches!(*cell.borrow(), Value::Uninitialized) => {
                *cell.borrow_mut() = value;
            }
            Value::ConstBinding(_) => {
                drop(scope);
                return Err(self.type_error(format!("Assignment to constant variable '{name}'")));
            }
            Value::Binding(_) | Value::Uninitialized => {
                drop(scope);
                return Err(
                    self.reference_error(format!("cannot access {name} before initialization"))
                );
            }
            slot => *slot = value,
        }
        Ok(())
    }

    // a name op's value when nothing shadows the name
    fn read_fallback(
        &mut self,
        top: usize,
        name: u32,
        depth: u16,
        index: u16,
    ) -> Result<Value, ScriptError> {
        if depth == GLOBAL {
            let key = self.frames[top].code.names[name as usize].clone();
            return self.get_global(&key);
        }
        self.read_local(top, depth, index, name)
    }

    fn read_name(
        &mut self,
        top: usize,
        name: u32,
        depth: u16,
        index: u16,
    ) -> Result<(Value, Value), ScriptError> {
        let key = self.frames[top].code.names[name as usize].clone();
        let scope = self.frames[top].scope.clone();
        Ok(match self.shadowing(scope, &key, depth)? {
            Some(Shadow::With(object)) => {
                let still_exists = self.has_property(&object, &key)?;
                if !still_exists {
                    if self.frames[top].code.strict {
                        return Err(self.reference_error(format!("{key} is not defined")));
                    }
                    return Ok((object, Value::Undefined));
                }
                let value = self.get_property(&object, &key)?;
                (object, value)
            }
            Some(Shadow::Grown(scope, index)) => {
                let value = scope.borrow().slots[index].clone();
                (Value::Undefined, value)
            }
            None => (
                Value::Undefined,
                self.read_fallback(top, name, depth, index)?,
            ),
        })
    }

    // the this and new.target of the function an arrow's code sits in, which it keeps
    // in its hidden slots there
    fn lexical_value(frame: &Frame, hidden: &str) -> Option<Value> {
        let mut walk = frame.scope.clone();
        while let Some(scope) = walk {
            let found = {
                let scope = scope.borrow();
                scope
                    .layout
                    .names
                    .iter()
                    .position(|name| &**name == hidden)
                    .map(|index| scope.slots[index].clone())
            };
            if found.is_some() {
                return found;
            }
            walk = scope.borrow().parent.clone();
        }
        None
    }

    // a direct eval runs in a frame of its own over the caller's scopes, with the
    // caller's this, new.target, function and home object
    fn direct_eval(&mut self, source: &JsStr) -> Result<Option<RunResult>, ScriptError> {
        let fallback_this = self.global_this_value();
        let frame = self.frames.last_mut().expect("a frame is running");
        frame.mark_scopes_escaped();
        let caller_base = frame.code.base.get().cloned();
        let (this, new_target) = if frame.code.kind == FunctionKind::Arrow {
            (
                if frame.code.uses_lexical_this {
                    frame.this.clone()
                } else {
                    Self::lexical_value(frame, "%this").unwrap_or(fallback_this)
                },
                Self::lexical_value(frame, "%newtarget").unwrap_or(Value::Undefined),
            )
        } else {
            (frame.this.clone(), frame.new_target_value())
        };
        let closure = frame.closure.clone();
        let function = frame.function_value(&self.vm_stack);
        let (strict, context) = (frame.code.strict, frame.code.eval_context);
        let scope = frame.scope.clone();
        let (code, scope) = self.instantiate_eval(source, strict, context, scope)?;
        if let Some(base) = caller_base {
            code.set_base(&base);
        }
        if self.frames.len() >= MAX_FRAMES {
            return Err(self.range_error("Maximum call stack size exceeded"));
        }
        let mut frame = Frame::new(
            code,
            closure,
            Some(scope),
            this,
            new_target,
            function,
            Vec::new(),
        );
        frame.flags |= FLAG_EVAL | FLAG_OWNS_SCOPE;
        self.push_frame(frame);
        Ok(None)
    }

    // returns from the top frame, running finally blocks on the way out
    fn do_return(
        &mut self,
        frame_floor: usize,
        value: Value,
    ) -> Result<Option<RunResult>, ScriptError> {
        let top = self.frames.len() - 1;
        let handler_base = self.frames[top].handler_base as usize;
        while self.vm_handlers.len() > handler_base {
            let handler = self.vm_handlers.pop().expect("checked above");
            if handler.finally != NO_TARGET {
                let target_stack = self.frames[top].stack_base + handler.stack;
                truncate_stack(&mut self.vm_stack, target_stack);
                let frame = &mut self.frames[top];
                Self::restore_scopes(frame, handler.scopes);
                self.vm_chains
                    .truncate(frame.chain_base as usize + handler.chains);
                self.vm_iters
                    .truncate(frame.iter_base as usize + handler.iters);
                self.vm_pending.push(Pending::Return(value));
                frame.pc = handler.finally as usize;
                return Ok(None);
            }
        }
        let mut finished = self.frames.pop().expect("a frame is running");
        truncate_stack(&mut self.vm_stack, finished.return_base);
        self.vm_handlers.truncate(finished.handler_base as usize);
        self.vm_chains.truncate(finished.chain_base as usize);
        self.vm_pending.truncate(finished.pending_base as usize);
        self.vm_iters.truncate(finished.iter_base as usize);
        let value = if finished.construct() {
            match value {
                // host objects such as nodes count as objects, so a custom element's
                // constructor can hand back the element super() produced
                ref object if !super::operations::is_primitive(object) => value,
                _ if finished.code.kind == FunctionKind::DerivedConstructor
                    && !matches!(value, Value::Undefined) =>
                {
                    let err_realm = finished
                        .extra
                        .as_ref()
                        .and_then(|e| e.construct_realm)
                        .unwrap_or(self.active_realm);
                    return Err(self.with_realm(err_realm, |rt| {
                        rt.type_error("derived constructors may only return an object or undefined")
                    }));
                }
                _ => {
                    if matches!(finished.this, Value::Uninitialized) {
                        let err_realm = finished
                            .extra
                            .as_ref()
                            .and_then(|e| e.construct_realm)
                            .unwrap_or(self.active_realm);
                        return Err(self.with_realm(err_realm, |rt| {
                            rt.reference_error("must call super constructor before returning")
                        }));
                    }
                    std::mem::replace(&mut finished.this, Value::Undefined)
                }
            }
        } else {
            value
        };
        if self.frames.len() > frame_floor {
            self.vm_stack.push(value);
            Ok(None)
        } else {
            Ok(Some(RunResult::Return(value)))
        }
    }

    // the ordinary call, done in place on the shared stack: register-only functions reuse
    // their caller's argument slots as registers with zero scope or frame allocation; false
    // leaves the stack unchanged for the general call path
    fn call_plain(&mut self, heap: &super::heap::Heap, count: usize, method: bool) -> bool {
        if self.frames.len() >= MAX_FRAMES {
            return false;
        }
        let arg_start = match self.vm_stack.len().checked_sub(count) {
            Some(start) => start,
            None => return false,
        };
        let Some(callee_at) = arg_start.checked_sub(1) else {
            return false;
        };
        let Some(return_base) = callee_at.checked_sub(usize::from(method)) else {
            return false;
        };
        let closure = {
            let Value::Object(object) = (unsafe { self.vm_stack.get_unchecked(callee_at) }) else {
                return false;
            };
            if let Some(borrowed) = unsafe { heap.object_ref(object) } {
                let ObjectClass::Function(closure) = &borrowed.class else {
                    return false;
                };
                if borrowed.realm != self.active_realm {
                    return false;
                }
                closure.clone()
            } else {
                let Ok(borrowed) = object.try_borrow() else {
                    return false;
                };
                if borrowed.realm != self.active_realm {
                    return false;
                }
                let ObjectClass::Function(closure) = &borrowed.class else {
                    return false;
                };
                closure.clone()
            }
        };
        let code = closure.code.clone();
        if code.reads_arguments
            || code.self_scope.is_some()
            || code.is_generator
            || code.is_async
            || matches!(
                code.kind,
                FunctionKind::ClassConstructor | FunctionKind::DerivedConstructor
            )
        {
            return false;
        }
        let this = if method {
            std::mem::replace(
                unsafe { self.vm_stack.get_unchecked_mut(return_base) },
                Value::Undefined,
            )
        } else {
            Value::Undefined
        };
        let this = if code.uses_lexical_this {
            closure.lexical_this().unwrap_or(Value::Undefined)
        } else if code.strict || code.kind == FunctionKind::Arrow {
            this
        } else if matches!(this, Value::Undefined | Value::Null) {
            self.global_this_value()
        } else if super::operations::is_primitive(&this) {
            match self.coerce_object(this) {
                Ok(object) => object,
                Err(_) => return false,
            }
        } else {
            this
        };
        let handler_base = self.vm_handlers.len() as u32;
        let chain_base = self.vm_chains.len() as u32;
        let pending_base = self.vm_pending.len() as u32;
        let iter_base = self.vm_iters.len() as u32;
        if code.uses_regs {
            let reg_count = code.registers as usize;
            let param_count = code.param_slots.len();
            if code.linear_params {
                let keep = count.min(param_count);
                if count > keep {
                    truncate_stack(&mut self.vm_stack, arg_start + keep);
                }
                let grow = reg_count.saturating_sub(keep);
                reserve_headroom(&mut self.vm_stack, grow + code.max_pushes as usize);
                if keep < reg_count {
                    // safety: headroom for grow slots was just reserved above
                    unsafe {
                        let ptr = self.vm_stack.as_mut_ptr().add(arg_start + keep);
                        for i in 0..grow {
                            ptr.add(i).write(Value::Undefined);
                        }
                        self.vm_stack.set_len(arg_start + reg_count);
                    }
                }
            } else {
                // duplicate parameter names in sloppy mode: last occurrence wins
                let mut args = self.vm_stack.split_off(arg_start);
                reserve_headroom(&mut self.vm_stack, reg_count + code.max_pushes as usize);
                unsafe {
                    let ptr = self.vm_stack.as_mut_ptr().add(arg_start);
                    for i in 0..reg_count {
                        ptr.add(i).write(Value::Undefined);
                    }
                    self.vm_stack.set_len(arg_start + reg_count);
                }
                for (position, slot) in code.param_slots.iter().enumerate() {
                    if let Some(slot) = slot {
                        self.vm_stack[arg_start + *slot as usize] = match args.get_mut(position) {
                            Some(value) => std::mem::replace(value, Value::Undefined),
                            None => Value::Undefined,
                        };
                    }
                }
            }
            let pc = code.entry;
            let scope = closure.scope.clone();
            self.frames.push(Frame {
                code,
                closure: Some(closure),
                pc,
                reg_base: arg_start,
                stack_base: arg_start + reg_count,
                return_base,
                return_target: std::ptr::null(),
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
            return true;
        }
        let mut slots = heap.alloc_scope_slots(code.layout.names.len(), false);
        if code.simple_params {
            // every parameter is written, the ones past the arguments as undefined, so the
            // last of two parameters with one name decides its value
            for (position, slot) in code.param_slots.iter().enumerate() {
                if let Some(slot) = slot {
                    let arg = if position < count {
                        std::mem::replace(
                            unsafe { self.vm_stack.get_unchecked_mut(arg_start + position) },
                            Value::Undefined,
                        )
                    } else {
                        Value::Undefined
                    };
                    let old =
                        std::mem::replace(unsafe { slots.get_unchecked_mut(*slot as usize) }, arg);
                    old.fast_drop();
                }
            }
            if let Some(rest_slot) = code.rest_slot {
                let start = code.param_slots.len();
                let rest = if count > start {
                    self.vm_stack.split_off(arg_start + start)
                } else {
                    Vec::new()
                };
                let rest_arr = heap.alloc_array_fast(ArrayData::from(rest));
                let old = std::mem::replace(
                    unsafe { slots.get_unchecked_mut(rest_slot as usize) },
                    Value::Array(rest_arr),
                );
                old.fast_drop();
            }
            truncate_stack(&mut self.vm_stack, arg_start);
            reserve_headroom(&mut self.vm_stack, code.max_pushes as usize);
        } else {
            for (slot, kind) in slots.iter_mut().zip(code.layout.kinds.iter()) {
                if *kind == BindingKind::Param {
                    *slot = Value::Uninitialized;
                }
            }
            // non-simple parameter lists unpack arguments from an array pushed at stack_base
            let args_vec = if count == 0 {
                Vec::new()
            } else {
                self.vm_stack.split_off(arg_start)
            };
            let args_array = heap.alloc_array_fast(ArrayData::from(args_vec));
            reserve_headroom(&mut self.vm_stack, 1 + code.max_pushes as usize);
            unsafe { push_unchecked(&mut self.vm_stack, Value::Array(args_array)) };
        }
        let scope = heap.alloc_scope_fast(Scope {
            slots,
            parent: closure.scope.clone(),
            layout: code.layout.clone(),
            extra: Grown::default(),
        });
        let pc = code.entry;
        self.frames.push(Frame {
            code,
            closure: Some(closure),
            pc,
            reg_base: arg_start,
            stack_base: arg_start,
            return_base,
            return_target: std::ptr::null(),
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
        true
    }

    // zero-allocation fast paths for the hottest native calls directly from vm_stack
    #[cfg_attr(debug_assertions, inline(never))]
    fn call_fast_bound(
        &mut self,
        heap: &super::heap::Heap,
        count: usize,
        method: bool,
        arg_start: usize,
        callee_at: usize,
        return_base: usize,
    ) -> Result<FastNativeCall, ScriptError> {
        let Value::Object(bound_handle) =
            (unsafe { self.vm_stack.get_unchecked(callee_at).clone() })
        else {
            return Ok(FastNativeCall::NotHandled);
        };
        let (target, bound_this, bound_len) = {
            let Some(borrowed) = (unsafe { heap.object_ref(&bound_handle) }) else {
                return Ok(FastNativeCall::NotHandled);
            };
            let ObjectClass::Bound(bound) = &borrowed.class else {
                return Ok(FastNativeCall::NotHandled);
            };
            (
                bound.target.clone(),
                bound.this.clone(),
                bound.arguments.len(),
            )
        };
        if bound_len == 0 {
            // common zero-bound-arg case avoids initializing a 256-byte argument buffer
            let extra_slots = usize::from(!method);
            if extra_slots > 0 {
                reserve_headroom(&mut self.vm_stack, extra_slots);
            }
            unsafe {
                let ptr = self.vm_stack.as_mut_ptr();
                if method {
                    std::ptr::read(ptr.add(return_base)).fast_drop();
                } else if count > 0 {
                    std::ptr::copy(ptr.add(arg_start), ptr.add(return_base + 2), count);
                }
                ptr.add(return_base).write(bound_this);
                ptr.add(return_base + 1).write(target);
                self.vm_stack.set_len(return_base + 2 + count);
            }
            if self.call_plain(heap, count, true) {
                return Ok(FastNativeCall::FramePushed);
            }
            return Ok(FastNativeCall::FallbackMethod(count));
        }
        let mut bound_args: [Value; 16] = [const { Value::Undefined }; 16];
        {
            let Some(borrowed) = (unsafe { heap.object_ref(&bound_handle) }) else {
                return Ok(FastNativeCall::NotHandled);
            };
            let ObjectClass::Bound(bound) = &borrowed.class else {
                return Ok(FastNativeCall::NotHandled);
            };
            for (dst, src) in bound_args
                .iter_mut()
                .take(bound_len)
                .zip(bound.arguments.iter())
            {
                *dst = src.clone();
            }
        }
        let new_count = bound_len + count;
        // rewrite [..., (orig_this?), bound_fn, a0..aN] -> [..., bound_this, target, b0..bM, a0..aN]
        let extra_slots = bound_len + usize::from(!method);
        reserve_headroom(&mut self.vm_stack, extra_slots);
        unsafe {
            let ptr = self.vm_stack.as_mut_ptr();
            if method {
                std::ptr::read(ptr.add(return_base)).fast_drop();
            }
            let new_arg_start = return_base + 2;
            if count > 0 {
                std::ptr::copy(
                    ptr.add(arg_start),
                    ptr.add(new_arg_start + bound_len),
                    count,
                );
            }
            ptr.add(return_base).write(bound_this);
            ptr.add(return_base + 1).write(target);
            for (i, slot) in bound_args.iter_mut().take(bound_len).enumerate() {
                ptr.add(new_arg_start + i)
                    .write(std::mem::replace(slot, Value::Undefined));
            }
            std::mem::forget(bound_args);
            self.vm_stack.set_len(new_arg_start + new_count);
        }
        if self.call_plain(heap, new_count, true) {
            return Ok(FastNativeCall::FramePushed);
        }
        Ok(FastNativeCall::FallbackMethod(new_count))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_fast_collection(
        &mut self,
        heap: &super::heap::Heap,
        col_method: super::collections::CollectionMethod,
        count: usize,
        arg_start: usize,
        return_base: usize,
    ) -> Result<FastNativeCall, ScriptError> {
        use super::collections::{CollectionKind as CK, CollectionMethod as M};
        let Value::Object(obj) = (unsafe { self.vm_stack.get_unchecked(return_base) }) else {
            return Ok(FastNativeCall::NotHandled);
        };
        let Some(borrowed) = (unsafe { heap.object_ref(obj) }) else {
            return Ok(FastNativeCall::NotHandled);
        };
        let collection = match (&borrowed.class, col_method) {
            (
                ObjectClass::Map(col),
                M::Get(CK::Map)
                | M::Has(CK::Map)
                | M::Set(CK::Map)
                | M::Delete(CK::Map)
                | M::Clear(CK::Map)
                | M::Size(CK::Map),
            )
            | (
                ObjectClass::Set(col),
                M::Has(CK::Set)
                | M::Add(CK::Set)
                | M::Delete(CK::Set)
                | M::Clear(CK::Set)
                | M::Size(CK::Set),
            ) => col.clone(),
            _ => return Ok(FastNativeCall::NotHandled),
        };
        if matches!(col_method, M::Set(_) | M::Add(_))
            && collection.borrow().len() >= MAX_RUNTIME_ARRAY_LENGTH
        {
            return Ok(FastNativeCall::NotHandled);
        }
        let result = match col_method {
            M::Get(_) => {
                let value = if count == 0 {
                    collection.borrow().get(&Value::Undefined)
                } else {
                    let key = unsafe { self.vm_stack.get_unchecked(arg_start) };
                    collection.borrow().get(key)
                }
                .unwrap_or(Value::Undefined);
                truncate_stack(&mut self.vm_stack, return_base);
                value
            }
            M::Has(_) => {
                let has = if count == 0 {
                    collection.borrow().has(&Value::Undefined)
                } else {
                    let key = unsafe { self.vm_stack.get_unchecked(arg_start) };
                    collection.borrow().has(key)
                };
                truncate_stack(&mut self.vm_stack, return_base);
                Value::Bool(has)
            }
            M::Size(_) => {
                let len = collection.borrow().len() as f64;
                truncate_stack(&mut self.vm_stack, return_base);
                Value::Number(len)
            }
            M::Delete(_) => {
                let deleted = if count == 0 {
                    collection.borrow_mut().delete(&Value::Undefined)
                } else {
                    let key = unsafe { self.vm_stack.get_unchecked(arg_start) };
                    collection.borrow_mut().delete(key)
                };
                truncate_stack(&mut self.vm_stack, return_base);
                Value::Bool(deleted)
            }
            M::Clear(_) => {
                collection.borrow_mut().clear();
                truncate_stack(&mut self.vm_stack, return_base);
                Value::Undefined
            }
            M::Set(_) | M::Add(_) => {
                // safety: this and callee are Copy Value::Object; move args out directly
                let (this_val, key, val) = unsafe {
                    let ptr = self.vm_stack.as_ptr();
                    let this_val = std::ptr::read(ptr.add(return_base));
                    let key = if count >= 1 {
                        std::ptr::read(ptr.add(arg_start))
                    } else {
                        Value::Undefined
                    };
                    let val = if matches!(col_method, M::Set(_)) && count >= 2 {
                        std::ptr::read(ptr.add(arg_start + 1))
                    } else {
                        if count >= 2 {
                            std::ptr::read(ptr.add(arg_start + 1)).fast_drop();
                        }
                        Value::Undefined
                    };
                    self.vm_stack.set_len(return_base);
                    (this_val, key, val)
                };
                collection.borrow_mut().set(key, val);
                this_val
            }
            _ => unreachable!(),
        };
        self.vm_stack.push(result);
        Ok(FastNativeCall::Done)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_fast_dom(
        &mut self,
        member: super::interfaces::DomMember,
        count: usize,
        arg_start: usize,
        return_base: usize,
    ) -> Result<FastNativeCall, ScriptError> {
        let this_ok = matches!(
            unsafe { self.vm_stack.get_unchecked(return_base) },
            Value::Element(_) | Value::Document
        );
        if !this_ok {
            return Ok(FastNativeCall::NotHandled);
        }
        let mut args = [
            Value::Undefined,
            Value::Undefined,
            Value::Undefined,
            Value::Undefined,
        ];
        // safety: arg_start + count == vm_stack.len(), callee is Copy Value::Object
        let this = unsafe {
            let base = self.vm_stack.as_ptr();
            for (i, slot) in args.iter_mut().take(count).enumerate() {
                *slot = std::ptr::read(base.add(arg_start + i));
            }
            let this = std::ptr::read(base.add(return_base));
            self.vm_stack.set_len(return_base);
            this
        };
        let outcome = self.call_dom_hot(member, &this, &args[..count]);
        match outcome {
            Ok(Some(value)) => {
                for slot in &mut args[..count] {
                    std::mem::replace(slot, Value::Undefined).fast_drop();
                }
                std::mem::forget(args);
                this.fast_drop();
                self.vm_stack.push(value);
                Ok(FastNativeCall::Done)
            }
            Ok(None) => {
                let mut arguments = Vec::with_capacity(count);
                for slot in &mut args[..count] {
                    arguments.push(std::mem::replace(slot, Value::Undefined));
                }
                std::mem::forget(args);
                let value = self.call_dom(member, this, arguments)?;
                self.vm_stack.push(value);
                Ok(FastNativeCall::Done)
            }
            Err(error) => {
                for slot in &mut args[..count] {
                    std::mem::replace(slot, Value::Undefined).fast_drop();
                }
                std::mem::forget(args);
                this.fast_drop();
                Err(error)
            }
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_fast_native(
        &mut self,
        heap: &super::heap::Heap,
        count: usize,
        method: bool,
    ) -> Result<FastNativeCall, ScriptError> {
        let Some(arg_start) = self.vm_stack.len().checked_sub(count) else {
            return Ok(FastNativeCall::NotHandled);
        };
        let Some(callee_at) = arg_start.checked_sub(1) else {
            return Ok(FastNativeCall::NotHandled);
        };
        let Some(return_base) = callee_at.checked_sub(usize::from(method)) else {
            return Ok(FastNativeCall::NotHandled);
        };
        enum HotNative {
            String(super::strings::StringMethod),
            ArrayPush,
            ArrayPop,
            ArrayCallback(super::arrays::ArrayMethod),
            ArrayIsArray,
            JsonParse,
            FunctionCall,
            Bound,
            Collection(super::collections::CollectionMethod),
            ObjectGetOwnPropertyDescriptor,
            Dom(super::interfaces::DomMember),
        }
        let hot = match unsafe { self.vm_stack.get_unchecked(callee_at) } {
            Value::Builtin(b) if matches!(b.as_ref(), Builtin::ArrayIsArray) => {
                HotNative::ArrayIsArray
            }
            Value::Object(object) => {
                let Some(borrowed) = (unsafe { heap.object_ref(object) }) else {
                    return Ok(FastNativeCall::NotHandled);
                };
                if borrowed.realm != self.active_realm {
                    return Ok(FastNativeCall::NotHandled);
                }
                match &borrowed.class {
                    ObjectClass::Bound(bound) if bound.arguments.len() + count <= 16 => {
                        HotNative::Bound
                    }
                    ObjectClass::Native(native) => match native.as_ref() {
                        Native::ArrayIsArray => HotNative::ArrayIsArray,
                        Native::String(m) if count <= 4 => HotNative::String(*m),
                        Native::Array(super::arrays::ArrayMethod::Push) if method => {
                            HotNative::ArrayPush
                        }
                        Native::Array(super::arrays::ArrayMethod::Pop) if method => {
                            HotNative::ArrayPop
                        }
                        Native::Array(
                            m @ (super::arrays::ArrayMethod::ForEach
                            | super::arrays::ArrayMethod::Map
                            | super::arrays::ArrayMethod::Filter
                            | super::arrays::ArrayMethod::Some
                            | super::arrays::ArrayMethod::Every
                            | super::arrays::ArrayMethod::Find
                            | super::arrays::ArrayMethod::FindIndex
                            | super::arrays::ArrayMethod::Reduce
                            | super::arrays::ArrayMethod::ReduceRight
                            | super::arrays::ArrayMethod::Sort
                            | super::arrays::ArrayMethod::ToSorted),
                        ) if method && count <= 2 => HotNative::ArrayCallback(*m),
                        Native::JsonParse if count <= 2 => HotNative::JsonParse,
                        Native::FunctionCall if method => HotNative::FunctionCall,
                        Native::Collection(
                            m @ (super::collections::CollectionMethod::Get(
                                super::collections::CollectionKind::Map,
                            )
                            | super::collections::CollectionMethod::Has(
                                super::collections::CollectionKind::Map
                                | super::collections::CollectionKind::Set,
                            )
                            | super::collections::CollectionMethod::Set(
                                super::collections::CollectionKind::Map,
                            )
                            | super::collections::CollectionMethod::Add(
                                super::collections::CollectionKind::Set,
                            )
                            | super::collections::CollectionMethod::Delete(
                                super::collections::CollectionKind::Map
                                | super::collections::CollectionKind::Set,
                            )
                            | super::collections::CollectionMethod::Clear(
                                super::collections::CollectionKind::Map
                                | super::collections::CollectionKind::Set,
                            )
                            | super::collections::CollectionMethod::Size(
                                super::collections::CollectionKind::Map
                                | super::collections::CollectionKind::Set,
                            )),
                        ) if method && count <= 2 => HotNative::Collection(*m),
                        Native::ObjectGetOwnPropertyDescriptor if count == 2 => {
                            HotNative::ObjectGetOwnPropertyDescriptor
                        }
                        Native::Dom(member)
                            if method
                                && count <= 4
                                && !self.has_custom_elements()
                                && member.is_hot() =>
                        {
                            HotNative::Dom(*member)
                        }
                        _ => return Ok(FastNativeCall::NotHandled),
                    },
                    _ => return Ok(FastNativeCall::NotHandled),
                }
            }
            _ => return Ok(FastNativeCall::NotHandled),
        };
        match hot {
            HotNative::String(string_method) => {
                let mut args = [
                    Value::Undefined,
                    Value::Undefined,
                    Value::Undefined,
                    Value::Undefined,
                ];
                // safety: arg_start + count == vm_stack.len(), callee is Copy Value::Object
                let this = unsafe {
                    let base = self.vm_stack.as_ptr();
                    for (i, slot) in args.iter_mut().take(count).enumerate() {
                        *slot = std::ptr::read(base.add(arg_start + i));
                    }
                    let this = if method {
                        std::ptr::read(base.add(return_base))
                    } else {
                        Value::Undefined
                    };
                    self.vm_stack.set_len(return_base);
                    this
                };
                let result = self.call_string_method_slice(string_method, &this, &args[..count]);
                this.fast_drop();
                for slot in &mut args[..count] {
                    std::mem::replace(slot, Value::Undefined).fast_drop();
                }
                // every element of args is Undefined, so skip drop_in_place<[Value; 4]>
                std::mem::forget(args);
                self.vm_stack.push(result?);
                Ok(FastNativeCall::Done)
            }
            HotNative::Bound => {
                self.call_fast_bound(heap, count, method, arg_start, callee_at, return_base)
            }
            HotNative::ArrayIsArray => {
                let is_arr = if count == 0 {
                    Ok(false)
                } else {
                    match unsafe { self.vm_stack.get_unchecked(arg_start) } {
                        Value::Array(_) => Ok(true),
                        Value::Object(obj) => {
                            if ObjectHandle::ptr_eq(obj, &self.intrinsics.array_prototype) {
                                Ok(true)
                            } else if unsafe { heap.object_ref(obj) }
                                .is_some_and(|o| !matches!(o.class, ObjectClass::Proxy(_)))
                            {
                                Ok(false)
                            } else {
                                let arg = unsafe { self.vm_stack.get_unchecked(arg_start).clone() };
                                self.is_array(&arg)
                            }
                        }
                        other
                            if other.is_copy()
                                || matches!(other, Value::String(_) | Value::Element(_)) =>
                        {
                            Ok(false)
                        }
                        _ => {
                            let arg = unsafe { self.vm_stack.get_unchecked(arg_start).clone() };
                            self.is_array(&arg)
                        }
                    }
                };
                truncate_stack(&mut self.vm_stack, return_base);
                self.vm_stack.push(Value::Bool(is_arr?));
                Ok(FastNativeCall::Done)
            }
            HotNative::Collection(col_method) => {
                self.call_fast_collection(heap, col_method, count, arg_start, return_base)
            }
            HotNative::ObjectGetOwnPropertyDescriptor => {
                let (Value::Object(obj), Value::String(key)) =
                    (unsafe { self.vm_stack.get_unchecked(arg_start) }, unsafe {
                        self.vm_stack.get_unchecked(arg_start + 1)
                    })
                else {
                    return Ok(FastNativeCall::NotHandled);
                };
                let Some(borrowed) = (unsafe { heap.object_ref(obj) }) else {
                    return Ok(FastNativeCall::NotHandled);
                };
                if (borrowed.jit_flags & super::object::JIT_FLAG_NO_PROTO_IC) != 0 {
                    return Ok(FastNativeCall::NotHandled);
                }
                let result = match borrowed.property(key) {
                    Some(prop) => self.descriptor_value_fast(heap, prop),
                    None => Value::Undefined,
                };
                truncate_stack(&mut self.vm_stack, return_base);
                self.vm_stack.push(result);
                Ok(FastNativeCall::Done)
            }
            HotNative::Dom(member) => self.call_fast_dom(member, count, arg_start, return_base),
            HotNative::ArrayPush => {
                let Value::Array(array_handle) =
                    (unsafe { self.vm_stack.get_unchecked(return_base) })
                else {
                    return Ok(FastNativeCall::NotHandled);
                };
                let array_handle = array_handle.clone();
                let Some(array) = (unsafe { heap.array_mut(&array_handle) }) else {
                    return Ok(FastNativeCall::NotHandled);
                };
                if !array.is_plain_in(self.active_realm)
                    || !self.array_protos_clean(heap)
                    || array.values.len().saturating_add(count) > MAX_RUNTIME_ARRAY_LENGTH
                {
                    return Ok(FastNativeCall::NotHandled);
                }
                let needed = array.values.len() + count;
                if needed <= 2 && array.values.capacity() < needed {
                    array.values.reserve_exact(count);
                } else if count > 0 {
                    array.values.reserve(count);
                }
                // safety: moving count values from vm_stack[arg_start..]; this and callee are Copy
                unsafe {
                    let src = self.vm_stack.as_ptr().add(arg_start);
                    for i in 0..count {
                        array.values.push(std::ptr::read(src.add(i)));
                    }
                    self.vm_stack.set_len(return_base);
                }
                let new_len = array.values.len();
                self.vm_stack.push(Value::Number(new_len as f64));
                Ok(FastNativeCall::Done)
            }
            HotNative::ArrayPop => {
                let Value::Array(array_handle) =
                    (unsafe { self.vm_stack.get_unchecked(return_base) })
                else {
                    return Ok(FastNativeCall::NotHandled);
                };
                let array_handle = array_handle.clone();
                let Some(array) = (unsafe { heap.array_mut(&array_handle) }) else {
                    return Ok(FastNativeCall::NotHandled);
                };
                if !array.is_plain_in(self.active_realm) || !self.array_protos_clean(heap) {
                    return Ok(FastNativeCall::NotHandled);
                }
                let value = array.values.pop().unwrap_or(Value::Undefined).filled();
                truncate_stack(&mut self.vm_stack, return_base);
                self.vm_stack.push(value);
                Ok(FastNativeCall::Done)
            }
            HotNative::ArrayCallback(array_method) => {
                let mut args = [Value::Undefined, Value::Undefined];
                // safety: method is true, count <= 2, callee is Copy Value::Object
                let this = unsafe {
                    let base = self.vm_stack.as_ptr();
                    for (i, slot) in args.iter_mut().take(count).enumerate() {
                        *slot = std::ptr::read(base.add(arg_start + i));
                    }
                    let this = std::ptr::read(base.add(return_base));
                    self.vm_stack.set_len(return_base);
                    this
                };
                let result = self.call_array_callback_slice(array_method, this, &args[..count]);
                for slot in &mut args[..count] {
                    std::mem::replace(slot, Value::Undefined).fast_drop();
                }
                std::mem::forget(args);
                self.vm_stack.push(result?);
                Ok(FastNativeCall::Done)
            }
            HotNative::JsonParse => {
                // safety: count <= 2, callee is Copy Value::Object
                let (text, reviver) = unsafe {
                    let base = self.vm_stack.as_ptr();
                    if method {
                        std::ptr::read(base.add(return_base)).fast_drop();
                    }
                    let text = if count >= 1 {
                        std::ptr::read(base.add(arg_start))
                    } else {
                        Value::Undefined
                    };
                    let reviver = if count >= 2 {
                        std::ptr::read(base.add(arg_start + 1))
                    } else {
                        Value::Undefined
                    };
                    self.vm_stack.set_len(return_base);
                    (text, reviver)
                };
                let value = self.json_parse(text, reviver)?;
                self.vm_stack.push(value);
                Ok(FastNativeCall::Done)
            }
            HotNative::FunctionCall => {
                enum CallTargetKind {
                    Js,
                    Native,
                    Other,
                }
                let target_kind = match unsafe { self.vm_stack.get_unchecked(return_base) } {
                    Value::Object(target) => {
                        unsafe { heap.object_ref(target) }.map_or(CallTargetKind::Other, |obj| {
                            match &obj.class {
                                ObjectClass::Function(_) => CallTargetKind::Js,
                                ObjectClass::Native(n)
                                    if !matches!(n.as_ref(), Native::FunctionCall) =>
                                {
                                    CallTargetKind::Native
                                }
                                _ => CallTargetKind::Other,
                            }
                        })
                    }
                    _ => CallTargetKind::Other,
                };
                if matches!(target_kind, CallTargetKind::Other) {
                    return Ok(FastNativeCall::NotHandled);
                }
                let new_count = if count == 0 {
                    // safety: both target and call_fn are Copy Value::Object
                    unsafe {
                        let ptr = self.vm_stack.as_mut_ptr();
                        let target = std::ptr::read(ptr.add(return_base));
                        ptr.add(callee_at).write(target);
                        ptr.add(return_base).write(Value::Undefined);
                    }
                    0
                } else {
                    let new_count = count - 1;
                    // safety: rewrite [target, call_fn, new_this, a1..] -> [new_this, target, a1..]
                    unsafe {
                        let ptr = self.vm_stack.as_mut_ptr();
                        let target = std::ptr::read(ptr.add(return_base));
                        let new_this = std::ptr::read(ptr.add(arg_start));
                        ptr.add(return_base).write(new_this);
                        ptr.add(callee_at).write(target);
                        if new_count > 0 {
                            std::ptr::copy(ptr.add(arg_start + 1), ptr.add(arg_start), new_count);
                        }
                        self.vm_stack.set_len(arg_start + new_count);
                    }
                    new_count
                };
                match target_kind {
                    CallTargetKind::Js => {
                        if self.call_plain(heap, new_count, true) {
                            return Ok(FastNativeCall::FramePushed);
                        }
                        Ok(FastNativeCall::FallbackMethod(new_count))
                    }
                    CallTargetKind::Native => match self.call_fast_native(heap, new_count, true)? {
                        FastNativeCall::NotHandled => Ok(FastNativeCall::FallbackMethod(new_count)),
                        other => Ok(other),
                    },
                    CallTargetKind::Other => unreachable!(),
                }
            }
        }
    }

    #[inline]
    fn call_ic_getter(&mut self, heap: &super::heap::Heap) -> Result<bool, ScriptError> {
        if self.call_plain(heap, 0, true) {
            return Ok(true);
        }
        match self.call_fast_native(heap, 0, true)? {
            FastNativeCall::Done => Ok(false),
            FastNativeCall::FramePushed => Ok(true),
            FastNativeCall::FallbackMethod(new_count) => {
                let arguments = self.pop_arguments(new_count);
                let callee = pop_fast(&mut self.vm_stack);
                let this = pop_fast(&mut self.vm_stack);
                let before = self.frames.len();
                self.call_in_loop(callee, this, arguments)?;
                Ok(self.frames.len() != before)
            }
            FastNativeCall::NotHandled => {
                let callee = pop_fast(&mut self.vm_stack);
                let this = pop_fast(&mut self.vm_stack);
                let before = self.frames.len();
                self.call_in_loop(callee, this, Vec::new())?;
                Ok(self.frames.len() != before)
            }
        }
    }

    #[inline(always)]
    fn ic_get_value(
        &self,
        heap: &super::heap::Heap,
        receiver: &Value,
        cache: &super::object::PropIc,
    ) -> Option<super::object::IcGetHit> {
        use super::object::IcGetHit;
        match receiver {
            Value::Object(handle) => unsafe { heap.object_ref(handle) }
                .and_then(|object| object.ic_get_fast(heap, cache)),
            Value::Element(handle) => unsafe { heap.object_ref(&handle.object) }
                .and_then(|object| object.ic_get_fast(heap, cache)),
            Value::Array(array) => {
                if cache.is_array_length() {
                    unsafe { heap.array_ref(array) }
                        .map(|a| IcGetHit::Value(Value::Number(a.logical_len() as f64)))
                } else if unsafe { heap.array_ref(array) }
                    .is_some_and(|a| a.is_plain_in(self.active_realm))
                {
                    JsObject::ic_array_get_fast(heap, &self.intrinsics.array_prototype, cache)
                        .map(IcGetHit::Value)
                } else {
                    None
                }
            }
            Value::String(text) => {
                if cache.is_string_length() {
                    Some(IcGetHit::Value(Value::Number(text.utf16_len() as f64)))
                } else {
                    JsObject::ic_string_get_fast(heap, &self.intrinsics.string_prototype, cache)
                        .map(IcGetHit::Value)
                }
            }
            _ => None,
        }
    }

    #[inline(always)]
    fn try_fast_get_index(heap: &super::heap::Heap, object: &Value, key: &Value) -> Option<Value> {
        match (object, key) {
            (Value::Array(array), Value::Number(number)) => {
                let num = *number;
                let idx = num as usize;
                if (idx as f64) != num {
                    return None;
                }
                let data = unsafe { heap.array_ref(array)? };
                let value = data.values.get(idx)?;
                if matches!(value, Value::Uninitialized) {
                    return None;
                }
                Some(value.clone())
            }
            (Value::Object(obj), Value::String(key) | Value::Symbol(key)) => {
                let data = unsafe { heap.object_ref(obj)? };
                data.own_data_or_missing(heap, key)
            }
            (Value::TypedArray(array), Value::Number(number)) => {
                super::typed::plain_read(&array.borrow(), *number)
            }
            (Value::String(text), Value::Number(number)) => {
                let num = *number;
                let idx = num as usize;
                if (idx as f64) != num || idx >= text.len() {
                    return None;
                }
                if (idx == 0 && text.as_bytes()[0] < 0x80) || text.is_ascii_fast() {
                    Some(Value::String(JsStr::new_ascii(&text[idx..idx + 1])))
                } else {
                    super::strings::unit_at(text, idx)
                }
            }
            _ => None,
        }
    }

    #[inline(always)]
    fn try_fast_set_index(
        &self,
        heap: &super::heap::Heap,
        object: &Value,
        key: &Value,
        value: Value,
        protos_clean: bool,
    ) -> Result<(), Value> {
        match (object, key) {
            (Value::Array(array), Value::Number(number)) => {
                let num = *number;
                let idx = num as usize;
                if (idx as f64) != num || idx >= u32::MAX as usize {
                    return Err(value);
                }
                let Some(data) = (unsafe { heap.array_mut(array) }) else {
                    return Err(value);
                };
                if !data.is_plain_in(self.active_realm) {
                    return Err(value);
                }
                let len = data.values.len();
                if idx < len {
                    if !protos_clean && matches!(data.values[idx], Value::Uninitialized) {
                        return Err(value);
                    }
                    let old = std::mem::replace(&mut data.values[idx], value);
                    old.fast_drop();
                    return Ok(());
                }
                if protos_clean && idx == len && len < MAX_RUNTIME_ARRAY_LENGTH {
                    data.values.push(value);
                    return Ok(());
                }
                Err(value)
            }
            (Value::Object(obj), Value::String(key) | Value::Symbol(key)) => {
                let Some(data) = (unsafe { heap.object_mut(obj) }) else {
                    return Err(value);
                };
                data.set_own_plain_data_or_add(
                    obj,
                    heap,
                    &self.intrinsics.object_prototype,
                    self.intrinsics.object_proto_shape,
                    key,
                    value,
                )
            }
            _ => Err(value),
        }
    }

    // leaves try regions down to a depth, running each finally block before the jump lands
    fn do_exit(&mut self, target: u32, handlers: u16, scopes: u16) {
        let top = self.frames.len() - 1;
        let stop_at = self.frames[top].handler_base as usize + handlers as usize;
        while self.vm_handlers.len() > stop_at {
            let handler = self.vm_handlers.pop().expect("checked above");
            if handler.finally != NO_TARGET {
                let target_stack = self.frames[top].stack_base + handler.stack;
                truncate_stack(&mut self.vm_stack, target_stack);
                let frame = &mut self.frames[top];
                Self::restore_scopes(frame, handler.scopes);
                self.vm_chains
                    .truncate(frame.chain_base as usize + handler.chains);
                self.vm_iters
                    .truncate(frame.iter_base as usize + handler.iters);
                self.vm_pending.push(Pending::Jump {
                    target,
                    handlers,
                    scopes,
                });
                frame.pc = handler.finally as usize;
                return;
            }
        }
        let frame = &mut self.frames[top];
        Self::restore_scopes(frame, scopes);
        frame.pc = target as usize;
    }

    #[inline(always)]
    fn pop(&mut self) -> Value {
        self.vm_stack.pop().unwrap_or(Value::Undefined)
    }

    fn pop_arguments(&mut self, count: usize) -> Vec<Value> {
        let start = self.vm_stack.len().saturating_sub(count);
        self.vm_stack.split_off(start)
    }

    // unified hot interpreter loop: keeps the active frame's code, pc, ops pointer, register
    // base and heap pointer in locals, stays inline across calls and returns, and checks
    // safepoints and stack headroom only at backward jumps and frame transitions
    fn run_fast(&mut self, frame_floor: usize, sampling: bool) -> Result<RunResult, ScriptError> {
        let heap_ptr: *const super::heap::Heap = super::heap::heap_ptr(self.heap_id);
        let mut top = self.frames.len() - 1;
        let mut code: *const Code = Rc::as_ptr(&self.frames[top].code);
        let mut ops_ptr: *const Op = unsafe { (&*code).ops.as_ptr() };
        let mut pc: usize = self.frames[top].pc;
        let mut reg_base: usize = self.frames[top].reg_base;
        let mut block_start: usize = pc;
        let mut safepoint_at: u64 = self.safepoint_target(sampling);
        reserve_headroom(&mut self.vm_stack, unsafe { (&*code).max_pushes as usize });
        #[cfg(all(
            target_arch = "x86_64",
            any(target_os = "windows", target_os = "linux")
        ))]
        let mut try_jit = true;
        macro_rules! reload_frame {
            () => {
                top = self.frames.len() - 1;
                let frame = unsafe { self.frames.get_unchecked(top) };
                code = Rc::as_ptr(&frame.code);
                ops_ptr = unsafe { (&*code).ops.as_ptr() };
                pc = frame.pc;
                reg_base = frame.reg_base;
                block_start = pc;
                reserve_headroom(&mut self.vm_stack, unsafe { (&*code).max_pushes as usize });
                #[cfg(all(
                    target_arch = "x86_64",
                    any(target_os = "windows", target_os = "linux")
                ))]
                {
                    try_jit = true;
                }
            };
        }
        loop {
            #[cfg(all(
                target_arch = "x86_64",
                any(target_os = "windows", target_os = "linux")
            ))]
            if try_jit {
                try_jit = false;
                if let Some(result) = self.run_fast_try_jit(
                    heap_ptr,
                    &mut top,
                    &mut code,
                    &mut ops_ptr,
                    &mut pc,
                    &mut reg_base,
                    &mut block_start,
                    frame_floor,
                    sampling,
                    &mut safepoint_at,
                )? {
                    return Ok(result);
                }
            }
            // safety: self.frames[top] owns Rc<Code> until frames changes, at which point we reload
            let op_pc = pc;
            debug_assert!(op_pc < unsafe { (&*code).ops.len() });
            let op = unsafe { *ops_ptr.add(op_pc) };
            pc = op_pc + 1;
            match op {
                Op::Nop => {}
                Op::Undefined => unsafe { push_unchecked(&mut self.vm_stack, Value::Undefined) },
                Op::Uninitialized => unsafe {
                    push_unchecked(&mut self.vm_stack, Value::Uninitialized);
                },
                Op::Null => unsafe { push_unchecked(&mut self.vm_stack, Value::Null) },
                Op::True => unsafe { push_unchecked(&mut self.vm_stack, Value::Bool(true)) },
                Op::False => unsafe { push_unchecked(&mut self.vm_stack, Value::Bool(false)) },
                Op::Number(value) => unsafe {
                    push_unchecked(&mut self.vm_stack, Value::Number(value));
                },
                Op::String(index) => {
                    let text = unsafe { (&*code).names.get_unchecked(index as usize).clone() };
                    unsafe { push_unchecked(&mut self.vm_stack, Value::String(text)) };
                }
                Op::Pop => {
                    let len = self.vm_stack.len();
                    if len > 0 {
                        let next = len - 1;
                        unsafe {
                            self.vm_stack.set_len(next);
                            let slot = self.vm_stack.as_ptr().add(next);
                            if !(*slot).is_copy() {
                                drop_value_slow(std::ptr::read(slot));
                            }
                        }
                    }
                }
                Op::Dup => {
                    let len = self.vm_stack.len();
                    let copy = if len > 0 {
                        unsafe { self.vm_stack.get_unchecked(len - 1).clone() }
                    } else {
                        Value::Undefined
                    };
                    unsafe { push_unchecked(&mut self.vm_stack, copy) };
                }
                Op::Dup2 => {
                    let len = self.vm_stack.len();
                    let a = unsafe { self.vm_stack.get_unchecked(len - 2).clone() };
                    let b = unsafe { self.vm_stack.get_unchecked(len - 1).clone() };
                    unsafe {
                        push_unchecked(&mut self.vm_stack, a);
                        push_unchecked(&mut self.vm_stack, b);
                    }
                }
                Op::Swap => {
                    let length = self.vm_stack.len();
                    self.vm_stack.swap(length - 1, length - 2);
                }
                Op::GlobalThis => {
                    let global_this = self.global_this_value();
                    unsafe { push_unchecked(&mut self.vm_stack, global_this) };
                }
                Op::TemplateConcat(1) if matches!(self.vm_stack.last(), Some(Value::String(_))) => {
                }
                Op::ChainStart => {
                    let offset =
                        self.vm_stack.len() - unsafe { self.frames.get_unchecked(top) }.stack_base;
                    self.vm_chains.push(offset);
                }
                Op::ChainEnd => {
                    let base = unsafe { self.frames.get_unchecked(top) }.chain_base as usize;
                    if self.vm_chains.len() > base {
                        self.vm_chains.pop();
                    }
                }
                Op::PushHandler { catch, finally } => {
                    let frame = unsafe { self.frames.get_unchecked(top) };
                    let stack_offset = self.vm_stack.len() - frame.stack_base;
                    let chains = self.vm_chains.len() - frame.chain_base as usize;
                    let iters = self.vm_iters.len() - frame.iter_base as usize;
                    self.vm_handlers.push(Handler {
                        catch,
                        finally,
                        stack: stack_offset,
                        scopes: frame.scopes,
                        chains,
                        iters,
                    });
                }
                Op::PopHandler => {
                    let base = unsafe { self.frames.get_unchecked(top) }.handler_base as usize;
                    if self.vm_handlers.len() > base {
                        self.vm_handlers.pop();
                    }
                }
                Op::CompletionNormal => {
                    self.vm_pending.push(Pending::Normal);
                }
                Op::PushScope(block) => {
                    self.run_fast_push_scope(unsafe { &*heap_ptr }, top, code, block, true);
                }
                Op::PushVarScope(block) => {
                    self.run_fast_push_scope(unsafe { &*heap_ptr }, top, code, block, false);
                }
                Op::PopScope => {
                    self.run_fast_pop_scope(unsafe { &*heap_ptr }, top);
                }
                Op::CloneScope => {
                    self.run_fast_clone_scope(unsafe { &*heap_ptr }, top);
                }
                Op::MakeObject(template) => {
                    self.run_fast_make_object(unsafe { &*heap_ptr }, code, template);
                }
                Op::MakeArray(count) => {
                    self.run_fast_make_array(unsafe { &*heap_ptr }, count as usize);
                }
                Op::Closure(index) => {
                    self.run_fast_closure(top, code, index);
                }
                Op::Uninitialize { index, count } => {
                    self.run_fast_uninitialize(unsafe { &*heap_ptr }, top, index, count);
                }
                Op::IterRest => {
                    self.run_fast_iter_rest(unsafe { &*heap_ptr }, top, pc)?;
                    reserve_headroom(&mut self.vm_stack, unsafe { (&*code).max_pushes as usize });
                }
                Op::EndFinally => match self.run_fast_end_finally(top, pc, frame_floor)? {
                    EndFinallyOutcome::Continue => {}
                    EndFinallyOutcome::Jump => {
                        pc = unsafe { self.frames.get_unchecked(top) }.pc;
                        block_start = pc;
                    }
                    EndFinallyOutcome::Reload => {
                        reload_frame!();
                    }
                    EndFinallyOutcome::Return(result) => return Ok(result),
                },
                Op::GetReg { .. }
                | Op::SetReg { .. }
                | Op::SetRegPop { .. }
                | Op::InitReg(_)
                | Op::UpdateReg { .. }
                | Op::UpdateRegPop { .. }
                | Op::UninitRegs { .. }
                | Op::GetLocal { .. }
                | Op::SetLocal { .. }
                | Op::SetLocalPop { .. }
                | Op::InitLocal { .. }
                | Op::UpdateLocal { .. }
                | Op::UpdateLocalPop { .. }
                | Op::GetGlobal(_)
                | Op::This => {
                    self.run_fast_local_reg_op(heap_ptr, top, code, reg_base, pc, op)?;
                }
                Op::Not
                | Op::TypeOf
                | Op::ToIndexKey
                | Op::Binary(_)
                | Op::BinaryRegs { .. }
                | Op::NewObject
                | Op::NewArray
                | Op::ArrayPush
                | Op::DefineField(_)
                | Op::RequireCoercible
                | Op::Negate
                | Op::Plus
                | Op::Increment
                | Op::Decrement
                | Op::ToPropertyKey => {
                    self.run_fast_arith_unary_op(heap_ptr, top, code, reg_base, pc, op)?;
                }
                Op::Jump(_)
                | Op::JumpIfFalse(_)
                | Op::JumpIfTrue(_)
                | Op::JumpIfRegFalse { .. }
                | Op::JumpIfRegTrue { .. }
                | Op::JumpIfNotCompare { .. }
                | Op::JumpIfNotCompareRegs { .. }
                | Op::JumpIfFalseKeep(_)
                | Op::JumpIfTrueKeep(_)
                | Op::JumpIfNotNullishKeep(_)
                | Op::JumpIfNotUndefined(_)
                | Op::JumpIfNullishChain(_)
                | Op::Exit { .. } => {
                    let _enter_jit = self.run_fast_jump_op(
                        top,
                        code,
                        reg_base,
                        op_pc,
                        &mut pc,
                        &mut block_start,
                        sampling,
                        &mut safepoint_at,
                        op,
                    )?;
                    #[cfg(all(
                        target_arch = "x86_64",
                        any(target_os = "windows", target_os = "linux")
                    ))]
                    if _enter_jit {
                        try_jit = true;
                    }
                }
                Op::GetProp { .. }
                | Op::GetRegProp { .. }
                | Op::GetLocalProp { .. }
                | Op::GetRegMethod { .. }
                | Op::GetLocalMethod { .. }
                | Op::SetProp { .. }
                | Op::SetPropPop { .. }
                | Op::GetIndex
                | Op::GetRegIndex { .. }
                | Op::SetIndex
                | Op::SetIndexPop => {
                    if self.run_fast_prop_ic_op(
                        heap_ptr,
                        top,
                        code,
                        reg_base,
                        pc,
                        op_pc,
                        block_start,
                        sampling,
                        &mut safepoint_at,
                        op,
                    )? {
                        reload_frame!();
                    }
                }
                Op::ArgumentsIterator
                | Op::GetIterator(_)
                | Op::IterValue
                | Op::IterStep(_)
                | Op::IterClose => {
                    self.run_fast_iter_op(
                        heap_ptr,
                        top,
                        code,
                        op_pc,
                        &mut pc,
                        &mut block_start,
                        sampling,
                        &mut safepoint_at,
                        op,
                    )?;
                }
                Op::Call(count) | Op::CallMethod(count) => {
                    if self.run_fast_call_op(
                        heap_ptr,
                        top,
                        code,
                        pc,
                        op_pc,
                        block_start,
                        sampling,
                        &mut safepoint_at,
                        count as usize,
                        matches!(op, Op::CallMethod(_)),
                    )? {
                        reload_frame!();
                    }
                }
                Op::Return => {
                    if let Some(result) = self.run_fast_return_op(heap_ptr, top, pc, frame_floor)? {
                        return Ok(result);
                    }
                    reload_frame!();
                }
                other => {
                    unsafe { self.frames.get_unchecked_mut(top) }.pc = pc;
                    if let Some(result) = self.step_op(other, frame_floor)? {
                        return Ok(result);
                    }
                    reload_frame!();
                }
            }
        }
    }

    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "windows", target_os = "linux")
    ))]
    #[allow(clippy::too_many_arguments)]
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline(never))]
    fn run_fast_try_jit(
        &mut self,
        heap_ptr: *const super::heap::Heap,
        top: &mut usize,
        code: &mut *const Code,
        ops_ptr: &mut *const Op,
        pc: &mut usize,
        reg_base: &mut usize,
        block_start: &mut usize,
        frame_floor: usize,
        sampling: bool,
        safepoint_at: &mut u64,
    ) -> Result<Option<RunResult>, ScriptError> {
        loop {
            let code_ref = unsafe { &**code };
            let jit_opt = if let Some(cached) = code_ref.jit_code.get_cached() {
                cached
            } else {
                let hits = code_ref.jit_hits.get().wrapping_add(1);
                code_ref.jit_hits.set(hits);
                if hits >= super::jit::JIT_THRESHOLD {
                    let compiled = super::jit::compile(unsafe { &*heap_ptr }, code_ref);
                    code_ref.jit_code.set(compiled);
                    code_ref.jit_code.get()
                } else {
                    None
                }
            };
            let Some(jit) = jit_opt else {
                return Ok(None);
            };
            let Some(target) = jit.try_target(*pc) else {
                return Ok(None);
            };
            // keep Rc<Code> (and its executable JitCode buffer) alive even if Op::Return
            // pops the last frame referencing this Code before the JIT epilogue runs
            let _keep_code = unsafe { self.frames.get_unchecked(*top) }.code.clone();
            match super::jit::run_jit_frame(
                self,
                jit,
                target,
                heap_ptr,
                *top,
                frame_floor,
                sampling,
                safepoint_at,
            ) {
                super::jit::JitOutcome::FrameChanged => {
                    *top = self.frames.len() - 1;
                    let frame = unsafe { self.frames.get_unchecked(*top) };
                    *code = Rc::as_ptr(&frame.code);
                    *ops_ptr = unsafe { (&**code).ops.as_ptr() };
                    *pc = frame.pc;
                    *reg_base = frame.reg_base;
                    *block_start = *pc;
                    reserve_headroom(&mut self.vm_stack, unsafe { (&**code).max_pushes as usize });
                }
                super::jit::JitOutcome::Done(result) => return Ok(Some(result)),
                super::jit::JitOutcome::Error(error) => return Err(error),
            }
        }
    }

    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline(never))]
    fn run_fast_local_reg_op(
        &mut self,
        heap_ptr: *const super::heap::Heap,
        top: usize,
        code: *const Code,
        reg_base: usize,
        pc: usize,
        op: Op,
    ) -> Result<(), ScriptError> {
        match op {
            Op::GetReg { reg, name } => {
                let value = unsafe { self.vm_stack.get_unchecked(reg_base + reg as usize) };
                if matches!(value, Value::Uninitialized) {
                    unsafe { self.frames.get_unchecked_mut(top) }.pc = pc;
                    return Err(self.tdz_name_error(top, name));
                }
                let copy = value.clone();
                unsafe { push_unchecked(&mut self.vm_stack, copy) };
            }
            Op::SetReg { reg, name } => {
                let slot_index = reg_base + reg as usize;
                if matches!(
                    unsafe { self.vm_stack.get_unchecked(slot_index) },
                    Value::Uninitialized
                ) {
                    unsafe { self.frames.get_unchecked_mut(top) }.pc = pc;
                    return Err(self.tdz_name_error(top, name));
                }
                let len = self.vm_stack.len();
                let value = if len > 0 {
                    unsafe { self.vm_stack.get_unchecked(len - 1).clone() }
                } else {
                    Value::Undefined
                };
                let old = std::mem::replace(
                    unsafe { self.vm_stack.get_unchecked_mut(slot_index) },
                    value,
                );
                old.fast_drop();
            }
            Op::SetRegPop { reg } => {
                let slot_index = reg_base + reg as usize;
                if matches!(
                    unsafe { self.vm_stack.get_unchecked(slot_index) },
                    Value::Uninitialized
                ) {
                    unsafe { self.frames.get_unchecked_mut(top) }.pc = pc;
                    return Err(self.tdz_reg_error(top, reg));
                }
                let value = pop_fast(&mut self.vm_stack);
                let old = std::mem::replace(
                    unsafe { self.vm_stack.get_unchecked_mut(slot_index) },
                    value,
                );
                old.fast_drop();
            }
            Op::InitReg(reg) => {
                let value = pop_fast(&mut self.vm_stack);
                let old = std::mem::replace(
                    unsafe { self.vm_stack.get_unchecked_mut(reg_base + reg as usize) },
                    value,
                );
                old.fast_drop();
            }
            Op::UpdateReg {
                reg,
                name,
                increment,
                prefix,
            } => {
                let slot_index = reg_base + reg as usize;
                if let Value::Number(slot) = unsafe { self.vm_stack.get_unchecked_mut(slot_index) }
                {
                    let old = *slot;
                    let new = if increment { old + 1.0 } else { old - 1.0 };
                    *slot = new;
                    unsafe {
                        push_unchecked(
                            &mut self.vm_stack,
                            Value::Number(if prefix { new } else { old }),
                        );
                    }
                } else {
                    unsafe { self.frames.get_unchecked_mut(top) }.pc = pc;
                    self.update_reg_slow(top, reg, name, increment, prefix)?;
                    reserve_headroom(&mut self.vm_stack, unsafe { (&*code).max_pushes as usize });
                }
            }
            Op::UpdateRegPop { reg, increment } => {
                let slot_index = reg_base + reg as usize;
                if let Value::Number(slot) = unsafe { self.vm_stack.get_unchecked_mut(slot_index) }
                {
                    *slot = if increment { *slot + 1.0 } else { *slot - 1.0 };
                } else {
                    unsafe { self.frames.get_unchecked_mut(top) }.pc = pc;
                    self.run_fast_update_reg_pop_slow(top, reg, increment)?;
                    reserve_headroom(&mut self.vm_stack, unsafe { (&*code).max_pushes as usize });
                }
            }
            Op::UninitRegs { index, count } => {
                let start = reg_base + index as usize;
                let end = start + count as usize;
                for slot in &mut self.vm_stack[start..end] {
                    let old = std::mem::replace(slot, Value::Uninitialized);
                    old.fast_drop();
                }
            }
            Op::GetLocal { depth, index, name } => {
                let fast = unsafe {
                    self.frames
                        .get_unchecked(top)
                        .scope
                        .as_ref()
                        .and_then(|start| (&*heap_ptr).scope_at_ref(start, depth))
                        .and_then(|scope| match scope.slots.get(index as usize) {
                            Some(Value::Binding(cell) | Value::ConstBinding(cell)) => {
                                let inner = cell.borrow();
                                (!matches!(*inner, Value::Uninitialized)).then(|| inner.clone())
                            }
                            Some(Value::Uninitialized) | None => None,
                            Some(value) => Some(value.clone()),
                        })
                };
                match fast {
                    Some(value) => unsafe { push_unchecked(&mut self.vm_stack, value) },
                    None => {
                        unsafe { self.frames.get_unchecked_mut(top) }.pc = pc;
                        let value = self.read_local(top, depth, index, name)?;
                        unsafe { push_unchecked(&mut self.vm_stack, value) };
                    }
                }
            }
            Op::SetLocal { depth, index, name } => {
                let len = self.vm_stack.len();
                let old_value = unsafe {
                    self.frames
                        .get_unchecked(top)
                        .scope
                        .as_ref()
                        .and_then(|start| (&*heap_ptr).scope_at_mut(start, depth))
                        .and_then(|scope| match scope.slots.get_mut(index as usize) {
                            Some(
                                Value::Binding(_) | Value::ConstBinding(_) | Value::Uninitialized,
                            )
                            | None => None,
                            Some(slot) => {
                                let value = if len > 0 {
                                    self.vm_stack.get_unchecked(len - 1).clone()
                                } else {
                                    Value::Undefined
                                };
                                Some(std::mem::replace(slot, value))
                            }
                        })
                };
                if let Some(old) = old_value {
                    old.fast_drop();
                } else {
                    unsafe { self.frames.get_unchecked_mut(top) }.pc = pc;
                    let value = self.vm_stack.last().cloned().unwrap_or(Value::Undefined);
                    self.write_local(top, depth, index, name, value)?;
                }
            }
            Op::SetLocalPop { depth, index } => {
                let value = pop_fast(&mut self.vm_stack);
                let written = unsafe {
                    self.frames
                        .get_unchecked(top)
                        .scope
                        .as_ref()
                        .and_then(|start| (&*heap_ptr).scope_at_mut(start, depth))
                        .and_then(|scope| match scope.slots.get_mut(index as usize) {
                            Some(
                                Value::Binding(_) | Value::ConstBinding(_) | Value::Uninitialized,
                            )
                            | None => None,
                            Some(slot) => Some(slot),
                        })
                };
                if let Some(slot) = written {
                    let old = std::mem::replace(slot, value);
                    old.fast_drop();
                } else {
                    unsafe { self.frames.get_unchecked_mut(top) }.pc = pc;
                    self.run_fast_set_local_pop_slow(top, depth, index, value)?;
                }
            }
            Op::InitLocal { depth, index } => {
                let value = pop_fast(&mut self.vm_stack);
                let fast = unsafe {
                    self.frames
                        .get_unchecked(top)
                        .scope
                        .as_ref()
                        .and_then(|start| (&*heap_ptr).scope_at_mut(start, depth))
                };
                if let Some(scope) = fast {
                    match &scope.slots[index as usize] {
                        Value::Binding(cell) | Value::ConstBinding(cell) => {
                            let old = std::mem::replace(&mut *cell.borrow_mut(), value);
                            old.fast_drop();
                        }
                        _ => {
                            let old = std::mem::replace(&mut scope.slots[index as usize], value);
                            old.fast_drop();
                        }
                    }
                } else {
                    self.run_fast_init_local_slow(top, depth, index, value);
                }
            }
            Op::UpdateLocal {
                depth,
                index,
                name,
                increment,
                prefix,
            } => {
                let fast = unsafe {
                    self.frames
                        .get_unchecked(top)
                        .scope
                        .as_ref()
                        .and_then(|start| (&*heap_ptr).scope_at_mut(start, depth))
                        .and_then(|scope| {
                            let Value::Number(slot) = scope.slots.get_mut(index as usize)? else {
                                return None;
                            };
                            let old = *slot;
                            let new = if increment { old + 1.0 } else { old - 1.0 };
                            *slot = new;
                            Some(Value::Number(if prefix { new } else { old }))
                        })
                };
                match fast {
                    Some(value) => unsafe { push_unchecked(&mut self.vm_stack, value) },
                    None => {
                        unsafe { self.frames.get_unchecked_mut(top) }.pc = pc;
                        self.update_local_slow(top, depth, index, name, increment, prefix)?;
                        reserve_headroom(&mut self.vm_stack, unsafe {
                            (&*code).max_pushes as usize
                        });
                    }
                }
            }
            Op::UpdateLocalPop {
                depth,
                index,
                increment,
            } => {
                let fast = unsafe {
                    self.frames
                        .get_unchecked(top)
                        .scope
                        .as_ref()
                        .and_then(|start| (&*heap_ptr).scope_at_mut(start, depth))
                        .is_some_and(|scope| {
                            if let Some(Value::Number(slot)) = scope.slots.get_mut(index as usize) {
                                *slot = if increment { *slot + 1.0 } else { *slot - 1.0 };
                                true
                            } else {
                                false
                            }
                        })
                };
                if !fast {
                    unsafe { self.frames.get_unchecked_mut(top) }.pc = pc;
                    self.run_fast_update_local_pop_slow(top, depth, index, increment)?;
                    reserve_headroom(&mut self.vm_stack, unsafe { (&*code).max_pushes as usize });
                }
            }
            Op::GetGlobal(name) => {
                let key: &str = unsafe { (&*code).names.get_unchecked(name as usize) };
                let fast = {
                    let global = self.global.borrow();
                    if global.lexicals.is_empty() || !global.lexicals.contains(key) {
                        if let Some(value) = global.values.get(key) {
                            (!matches!(value, Value::Uninitialized)).then(|| value.resolve())
                        } else if let Some(prop) = global.accessors.get(key) {
                            match &prop.slot {
                                Slot::Data(value) => Some(value.resolve()),
                                Slot::Accessor(_) => None,
                            }
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                };
                match fast {
                    Some(value) => unsafe { push_unchecked(&mut self.vm_stack, value) },
                    None => {
                        unsafe { self.frames.get_unchecked_mut(top) }.pc = pc;
                        self.run_fast_get_global_slow(top, name)?;
                        reserve_headroom(&mut self.vm_stack, unsafe {
                            (&*code).max_pushes as usize
                        });
                    }
                }
            }
            Op::This => {
                let frame = unsafe { self.frames.get_unchecked(top) };
                if matches!(frame.this, Value::Uninitialized) {
                    unsafe { self.frames.get_unchecked_mut(top) }.pc = pc;
                    return Err(self.run_fast_super_this_error());
                }
                let this = frame.this.clone();
                unsafe { push_unchecked(&mut self.vm_stack, this) };
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline(never))]
    fn run_fast_arith_unary_op(
        &mut self,
        heap_ptr: *const super::heap::Heap,
        top: usize,
        code: *const Code,
        reg_base: usize,
        pc: usize,
        op: Op,
    ) -> Result<(), ScriptError> {
        match op {
            Op::Not => {
                let value = pop_fast(&mut self.vm_stack);
                let result = !super::operations::is_truthy(&value);
                value.fast_drop();
                unsafe { push_unchecked(&mut self.vm_stack, Value::Bool(result)) };
            }
            Op::TypeOf => {
                let value = pop_fast(&mut self.vm_stack);
                let kind = self.type_of(&value);
                value.fast_drop();
                unsafe { push_unchecked(&mut self.vm_stack, Value::String(type_name(kind))) };
            }
            Op::ToIndexKey => {
                let len = self.vm_stack.len();
                if len >= 2
                    && matches!(
                        self.vm_stack[len - 2],
                        Value::Undefined | Value::Null | Value::Uninitialized
                    )
                {
                    unsafe { self.frames.get_unchecked_mut(top) }.pc = pc;
                    return Err(self.run_fast_nullish_index_error());
                }
                let keep = match self.vm_stack.last() {
                    Some(Value::String(_)) => true,
                    Some(Value::Number(number)) => {
                        *number >= 0.0 && number.fract() == 0.0 && *number < 4_294_967_295.0
                    }
                    _ => false,
                };
                if !keep {
                    unsafe { self.frames.get_unchecked_mut(top) }.pc = pc;
                    self.run_fast_coerce_key_slow()?;
                    reserve_headroom(&mut self.vm_stack, unsafe { (&*code).max_pushes as usize });
                }
            }
            Op::Binary(operator) => {
                let len = self.vm_stack.len();
                if len >= 2 {
                    let left_ref = unsafe { self.vm_stack.get_unchecked(len - 2) };
                    let right_ref = unsafe { self.vm_stack.get_unchecked(len - 1) };
                    if let (Value::Number(left), Value::Number(right)) = (left_ref, right_ref)
                        && let Some(value) =
                            super::operations::number_binary(operator, *left, *right)
                    {
                        // safety: both operands are numbers with no drop glue
                        unsafe {
                            self.vm_stack.as_mut_ptr().add(len - 2).write(value);
                            self.vm_stack.set_len(len - 1);
                        }
                        return Ok(());
                    }
                    if matches!(
                        operator,
                        super::ast::BinaryOperator::StrictEqual
                            | super::ast::BinaryOperator::StrictNotEqual
                    ) {
                        let equal = values_equal(left_ref, right_ref);
                        let right = pop_fast(&mut self.vm_stack);
                        let left = pop_fast(&mut self.vm_stack);
                        right.fast_drop();
                        left.fast_drop();
                        let result =
                            equal == matches!(operator, super::ast::BinaryOperator::StrictEqual);
                        unsafe { push_unchecked(&mut self.vm_stack, Value::Bool(result)) };
                        return Ok(());
                    }
                }
                if matches!(operator, super::ast::BinaryOperator::Add)
                    && let Some(Op::SetReg { reg, .. } | Op::SetRegPop { reg }) =
                        unsafe { (&*code).ops.get(pc).copied() }
                    // any other right operand may throw or run code that reads the register
                    && matches!(self.vm_stack[len - 1], Value::String(_))
                {
                    let (below, operands) = self.vm_stack.split_at_mut(len - 2);
                    release_append_target(&operands[0], &mut below[reg_base + reg as usize]);
                }
                unsafe { self.frames.get_unchecked_mut(top) }.pc = pc;
                let right = pop_fast(&mut self.vm_stack);
                let left = pop_fast(&mut self.vm_stack);
                let value = self.binary(operator, left, right)?;
                reserve_headroom(&mut self.vm_stack, unsafe { (&*code).max_pushes as usize });
                unsafe { push_unchecked(&mut self.vm_stack, value) };
            }
            Op::BinaryRegs {
                left,
                right,
                op: operator,
            } => {
                let left_ref = unsafe { self.vm_stack.get_unchecked(reg_base + left as usize) };
                if matches!(left_ref, Value::Uninitialized) {
                    unsafe { self.frames.get_unchecked_mut(top) }.pc = pc;
                    return Err(self.tdz_reg_error(top, left));
                }
                let right_ref = unsafe { self.vm_stack.get_unchecked(reg_base + right as usize) };
                if matches!(right_ref, Value::Uninitialized) {
                    unsafe { self.frames.get_unchecked_mut(top) }.pc = pc;
                    return Err(self.tdz_reg_error(top, right));
                }
                if let (Value::Number(l), Value::Number(r)) = (left_ref, right_ref)
                    && let Some(value) = super::operations::number_binary(operator, *l, *r)
                {
                    unsafe { push_unchecked(&mut self.vm_stack, value) };
                    return Ok(());
                }
                if matches!(
                    operator,
                    super::ast::BinaryOperator::StrictEqual
                        | super::ast::BinaryOperator::StrictNotEqual
                ) {
                    let equal = values_equal(left_ref, right_ref);
                    let result =
                        equal == matches!(operator, super::ast::BinaryOperator::StrictEqual);
                    unsafe { push_unchecked(&mut self.vm_stack, Value::Bool(result)) };
                    return Ok(());
                }
                let l = left_ref.clone();
                let r = right_ref.clone();
                unsafe { self.frames.get_unchecked_mut(top) }.pc = pc;
                let value = self.binary(operator, l, r)?;
                reserve_headroom(&mut self.vm_stack, unsafe { (&*code).max_pushes as usize });
                unsafe { push_unchecked(&mut self.vm_stack, value) };
            }
            Op::NewObject => {
                let object = unsafe { &*heap_ptr }.alloc_object_fast(JsObject::with_prototype(
                    Some(self.intrinsics.object_prototype.clone()),
                    ObjectClass::Ordinary,
                ));
                unsafe { push_unchecked(&mut self.vm_stack, Value::Object(object)) };
            }
            Op::NewArray => {
                let array = unsafe { &*heap_ptr }.alloc_array_fast(ArrayData::default());
                unsafe { push_unchecked(&mut self.vm_stack, Value::Array(array)) };
            }
            Op::ArrayPush => {
                let value = pop_fast(&mut self.vm_stack);
                if let Some(Value::Array(array)) = self.vm_stack.last() {
                    if let Some(data) = unsafe { (&*heap_ptr).array_mut(array) } {
                        data.values.push(value);
                    } else {
                        array.borrow_mut().push(value);
                    }
                } else {
                    value.fast_drop();
                }
            }
            Op::DefineField(name) => {
                let value = pop_fast(&mut self.vm_stack);
                if let Some(Value::Object(object)) = self.vm_stack.last() {
                    let key: &str = unsafe { (&*code).names.get_unchecked(name as usize) };
                    if let Some(target) = unsafe { (&*heap_ptr).object_mut(object) } {
                        target.define_key(key, Property::data(value));
                    } else {
                        object.borrow_mut().define_key(key, Property::data(value));
                    }
                } else {
                    value.fast_drop();
                }
            }
            Op::RequireCoercible => {
                if matches!(
                    self.vm_stack.last(),
                    Some(Value::Undefined | Value::Null) | None
                ) {
                    unsafe { self.frames.get_unchecked_mut(top) }.pc = pc;
                    return Err(self.run_fast_destructure_nullish_error());
                }
            }
            Op::Negate => {
                if let Some(Value::Number(number)) = self.vm_stack.last_mut() {
                    *number = -*number;
                } else {
                    unsafe { self.frames.get_unchecked_mut(top) }.pc = pc;
                    let value = pop_fast(&mut self.vm_stack);
                    let result = self.negate_numeric(value)?;
                    reserve_headroom(&mut self.vm_stack, unsafe { (&*code).max_pushes as usize });
                    unsafe { push_unchecked(&mut self.vm_stack, result) };
                }
            }
            Op::Plus => {
                if !matches!(self.vm_stack.last(), Some(Value::Number(_))) {
                    unsafe { self.frames.get_unchecked_mut(top) }.pc = pc;
                    let value = pop_fast(&mut self.vm_stack);
                    let number = self.coerce_number(value)?;
                    reserve_headroom(&mut self.vm_stack, unsafe { (&*code).max_pushes as usize });
                    unsafe { push_unchecked(&mut self.vm_stack, Value::Number(number)) };
                }
            }
            Op::Increment | Op::Decrement => {
                let delta = if matches!(op, Op::Increment) {
                    1.0
                } else {
                    -1.0
                };
                if let Some(Value::Number(number)) = self.vm_stack.last_mut() {
                    *number += delta;
                } else {
                    unsafe { self.frames.get_unchecked_mut(top) }.pc = pc;
                    self.run_fast_step_numeric_slow(matches!(op, Op::Increment))?;
                    reserve_headroom(&mut self.vm_stack, unsafe { (&*code).max_pushes as usize });
                }
            }
            Op::ToPropertyKey => {
                if !matches!(self.vm_stack.last(), Some(Value::String(_))) {
                    unsafe { self.frames.get_unchecked_mut(top) }.pc = pc;
                    self.run_fast_coerce_key_slow()?;
                    reserve_headroom(&mut self.vm_stack, unsafe { (&*code).max_pushes as usize });
                }
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline(never))]
    fn run_fast_jump_op(
        &mut self,
        top: usize,
        code: *const Code,
        reg_base: usize,
        op_pc: usize,
        pc: &mut usize,
        block_start: &mut usize,
        sampling: bool,
        safepoint_at: &mut u64,
        op: Op,
    ) -> Result<bool, ScriptError> {
        match op {
            Op::Jump(target) => {
                let target = target as usize;
                let mut enter_jit = false;
                if target <= op_pc {
                    self.steps += (op_pc + 1).saturating_sub(*block_start).max(1) as u64;
                    if self.steps >= *safepoint_at {
                        *safepoint_at = self.hit_safepoint(sampling)?;
                    }
                    reserve_headroom(&mut self.vm_stack, unsafe { (&*code).max_pushes as usize });
                    enter_jit = true;
                }
                *pc = target;
                *block_start = *pc;
                return Ok(enter_jit);
            }
            Op::JumpIfFalse(target) | Op::JumpIfTrue(target) => {
                let value = pop_fast(&mut self.vm_stack);
                let test = match &value {
                    Value::Bool(test) => *test,
                    other => super::operations::is_truthy(other),
                };
                value.fast_drop();
                if test == matches!(op, Op::JumpIfTrue(_)) {
                    let target = target as usize;
                    let mut enter_jit = false;
                    if target <= op_pc {
                        self.steps += (op_pc + 1).saturating_sub(*block_start).max(1) as u64;
                        if self.steps >= *safepoint_at {
                            *safepoint_at = self.hit_safepoint(sampling)?;
                        }
                        reserve_headroom(&mut self.vm_stack, unsafe {
                            (&*code).max_pushes as usize
                        });
                        enter_jit = true;
                    }
                    *pc = target;
                    *block_start = *pc;
                    if enter_jit {
                        return Ok(true);
                    }
                }
            }
            Op::JumpIfRegFalse { reg, target } | Op::JumpIfRegTrue { reg, target } => {
                let value = unsafe { self.vm_stack.get_unchecked(reg_base + reg as usize) };
                if matches!(value, Value::Uninitialized) {
                    unsafe { self.frames.get_unchecked_mut(top) }.pc = *pc;
                    return Err(self.tdz_reg_error(top, reg));
                }
                let test = match value {
                    Value::Bool(test) => *test,
                    other => super::operations::is_truthy(other),
                };
                if test == matches!(op, Op::JumpIfRegTrue { .. }) {
                    let target = target as usize;
                    let mut enter_jit = false;
                    if target <= op_pc {
                        self.steps += (op_pc + 1).saturating_sub(*block_start).max(1) as u64;
                        if self.steps >= *safepoint_at {
                            *safepoint_at = self.hit_safepoint(sampling)?;
                        }
                        reserve_headroom(&mut self.vm_stack, unsafe {
                            (&*code).max_pushes as usize
                        });
                        enter_jit = true;
                    }
                    *pc = target;
                    *block_start = *pc;
                    if enter_jit {
                        return Ok(true);
                    }
                }
            }
            Op::JumpIfNotCompare {
                op: operator,
                target,
            } => {
                let len = self.vm_stack.len();
                let passed = if len >= 2 {
                    let left_ref = unsafe { self.vm_stack.get_unchecked(len - 2) };
                    let right_ref = unsafe { self.vm_stack.get_unchecked(len - 1) };
                    if let Some(passed) = fast_compare(operator, left_ref, right_ref) {
                        let right = pop_fast(&mut self.vm_stack);
                        let left = pop_fast(&mut self.vm_stack);
                        right.fast_drop();
                        left.fast_drop();
                        passed
                    } else {
                        unsafe { self.frames.get_unchecked_mut(top) }.pc = *pc;
                        let truthy = self.run_fast_compare_slow(operator)?;
                        reserve_headroom(&mut self.vm_stack, unsafe {
                            (&*code).max_pushes as usize
                        });
                        truthy
                    }
                } else {
                    false
                };
                if !passed {
                    let target = target as usize;
                    let mut enter_jit = false;
                    if target <= op_pc {
                        self.steps += (op_pc + 1).saturating_sub(*block_start).max(1) as u64;
                        if self.steps >= *safepoint_at {
                            *safepoint_at = self.hit_safepoint(sampling)?;
                        }
                        reserve_headroom(&mut self.vm_stack, unsafe {
                            (&*code).max_pushes as usize
                        });
                        enter_jit = true;
                    }
                    *pc = target;
                    *block_start = *pc;
                    if enter_jit {
                        return Ok(true);
                    }
                }
            }
            Op::JumpIfNotCompareRegs {
                left,
                right,
                op: operator,
                target,
            } => {
                let left_ref = unsafe { self.vm_stack.get_unchecked(reg_base + left as usize) };
                if matches!(left_ref, Value::Uninitialized) {
                    unsafe { self.frames.get_unchecked_mut(top) }.pc = *pc;
                    return Err(self.tdz_reg_error(top, left));
                }
                let right_ref = unsafe { self.vm_stack.get_unchecked(reg_base + right as usize) };
                if matches!(right_ref, Value::Uninitialized) {
                    unsafe { self.frames.get_unchecked_mut(top) }.pc = *pc;
                    return Err(self.tdz_reg_error(top, right));
                }
                let passed = match fast_compare(operator, left_ref, right_ref) {
                    Some(passed) => passed,
                    None => {
                        let l = left_ref.clone();
                        let r = right_ref.clone();
                        unsafe { self.frames.get_unchecked_mut(top) }.pc = *pc;
                        let truthy = self.run_fast_compare_values_slow(operator, l, r)?;
                        reserve_headroom(&mut self.vm_stack, unsafe {
                            (&*code).max_pushes as usize
                        });
                        truthy
                    }
                };
                if !passed {
                    let target = target as usize;
                    let mut enter_jit = false;
                    if target <= op_pc {
                        self.steps += (op_pc + 1).saturating_sub(*block_start).max(1) as u64;
                        if self.steps >= *safepoint_at {
                            *safepoint_at = self.hit_safepoint(sampling)?;
                        }
                        reserve_headroom(&mut self.vm_stack, unsafe {
                            (&*code).max_pushes as usize
                        });
                        enter_jit = true;
                    }
                    *pc = target;
                    *block_start = *pc;
                    if enter_jit {
                        return Ok(true);
                    }
                }
            }
            Op::JumpIfFalseKeep(target) | Op::JumpIfTrueKeep(target) => {
                let test = match self.vm_stack.last() {
                    Some(Value::Bool(test)) => *test,
                    Some(other) => super::operations::is_truthy(other),
                    None => false,
                };
                if test == matches!(op, Op::JumpIfTrueKeep(_)) {
                    let target = target as usize;
                    let mut enter_jit = false;
                    if target <= op_pc {
                        self.steps += (op_pc + 1).saturating_sub(*block_start).max(1) as u64;
                        if self.steps >= *safepoint_at {
                            *safepoint_at = self.hit_safepoint(sampling)?;
                        }
                        reserve_headroom(&mut self.vm_stack, unsafe {
                            (&*code).max_pushes as usize
                        });
                        enter_jit = true;
                    }
                    *pc = target;
                    *block_start = *pc;
                    if enter_jit {
                        return Ok(true);
                    }
                }
            }
            Op::JumpIfNotNullishKeep(target) => {
                if !matches!(
                    self.vm_stack.last(),
                    Some(Value::Undefined | Value::Null) | None
                ) {
                    let target = target as usize;
                    if target <= op_pc {
                        reserve_headroom(&mut self.vm_stack, unsafe {
                            (&*code).max_pushes as usize
                        });
                    }
                    *pc = target;
                    *block_start = *pc;
                }
            }
            Op::JumpIfNotUndefined(target) => {
                if !matches!(self.vm_stack.last(), Some(Value::Undefined) | None) {
                    let target = target as usize;
                    if target <= op_pc {
                        reserve_headroom(&mut self.vm_stack, unsafe {
                            (&*code).max_pushes as usize
                        });
                    }
                    *pc = target;
                    *block_start = *pc;
                }
            }
            Op::JumpIfNullishChain(target) => {
                if matches!(
                    self.vm_stack.last(),
                    Some(Value::Undefined | Value::Null) | None
                ) {
                    self.run_fast_nullish_chain(top);
                    *pc = target as usize;
                    *block_start = *pc;
                }
            }
            Op::Exit {
                target,
                handlers,
                scopes,
            } => {
                self.do_exit(target, handlers, scopes);
                *pc = unsafe { self.frames.get_unchecked(top) }.pc;
                if *pc <= op_pc {
                    self.steps += (op_pc + 1).saturating_sub(*block_start).max(1) as u64;
                    if self.steps >= *safepoint_at {
                        *safepoint_at = self.hit_safepoint(sampling)?;
                    }
                    reserve_headroom(&mut self.vm_stack, unsafe { (&*code).max_pushes as usize });
                }
                *block_start = *pc;
            }
            _ => unreachable!(),
        }
        Ok(false)
    }

    #[allow(clippy::too_many_arguments)]
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline(never))]
    fn run_fast_get_local_prop_op(
        &mut self,
        heap_ptr: *const super::heap::Heap,
        top: usize,
        code: *const Code,
        pc: usize,
        op_pc: usize,
        block_start: usize,
        sampling: bool,
        safepoint_at: &mut u64,
        depth: u16,
        index: u16,
        name: u32,
        ic: u32,
    ) -> Result<bool, ScriptError> {
        use super::object::IcGetHit;
        let cache = unsafe { (&*code).ics.get_unchecked(ic as usize) };
        let probe = unsafe {
            let heap = &*heap_ptr;
            self.frames
                .get_unchecked(top)
                .scope
                .as_ref()
                .and_then(|start| heap.scope_at_ref(start, depth))
                .and_then(|scope| match scope.slots.get(index as usize) {
                    Some(Value::Binding(cell) | Value::ConstBinding(cell)) => {
                        let inner = cell.borrow();
                        if matches!(*inner, Value::Uninitialized) {
                            return None;
                        }
                        match self.ic_get_value(heap, &inner, cache) {
                            Some(IcGetHit::Value(v)) => Some(Ok(IcGetHit::Value(v))),
                            Some(IcGetHit::Missing) => Some(Ok(IcGetHit::Missing)),
                            Some(IcGetHit::Getter(g)) => Some(Err((inner.clone(), Some(g)))),
                            None => Some(Err((inner.clone(), None))),
                        }
                    }
                    Some(Value::Uninitialized) | None => None,
                    Some(receiver) => match self.ic_get_value(heap, receiver, cache) {
                        Some(IcGetHit::Value(v)) => Some(Ok(IcGetHit::Value(v))),
                        Some(IcGetHit::Missing) => Some(Ok(IcGetHit::Missing)),
                        Some(IcGetHit::Getter(g)) => Some(Err((receiver.clone(), Some(g)))),
                        None => Some(Err((receiver.clone(), None))),
                    },
                })
        };
        match probe {
            Some(Ok(IcGetHit::Value(value))) => unsafe {
                push_unchecked(&mut self.vm_stack, value);
            },
            Some(Ok(IcGetHit::Missing)) => unsafe {
                push_unchecked(&mut self.vm_stack, Value::Undefined);
            },
            Some(Err((recv, Some(getter)))) => {
                unsafe { push_unchecked(&mut self.vm_stack, recv) };
                if self.run_fast_ic_getter_slow(
                    unsafe { &*heap_ptr },
                    top,
                    pc,
                    op_pc,
                    block_start,
                    sampling,
                    safepoint_at,
                    getter,
                )? {
                    return Ok(true);
                }
                reserve_headroom(&mut self.vm_stack, unsafe { (&*code).max_pushes as usize });
            }
            Some(Err((recv, None))) => {
                unsafe { push_unchecked(&mut self.vm_stack, recv) };
                unsafe { self.frames.get_unchecked_mut(top) }.pc = pc;
                if self.get_prop_slow(name, ic)? {
                    return Ok(true);
                }
                reserve_headroom(&mut self.vm_stack, unsafe { (&*code).max_pushes as usize });
            }
            Some(Ok(IcGetHit::Getter(_))) => unreachable!(),
            None => {
                unsafe { self.frames.get_unchecked_mut(top) }.pc = pc;
                if self.run_fast_get_local_prop_slow(top, depth, index, name, ic)? {
                    return Ok(true);
                }
                reserve_headroom(&mut self.vm_stack, unsafe { (&*code).max_pushes as usize });
            }
        }
        Ok(false)
    }

    #[allow(clippy::too_many_arguments)]
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline(never))]
    fn run_fast_prop_ic_op(
        &mut self,
        heap_ptr: *const super::heap::Heap,
        top: usize,
        code: *const Code,
        reg_base: usize,
        pc: usize,
        op_pc: usize,
        block_start: usize,
        sampling: bool,
        safepoint_at: &mut u64,
        op: Op,
    ) -> Result<bool, ScriptError> {
        use super::object::IcGetHit;
        match op {
            Op::GetProp { name, ic } => {
                let cache = unsafe { (&*code).ics.get_unchecked(ic as usize) };
                let hit = self
                    .vm_stack
                    .last()
                    .and_then(|recv| self.ic_get_value(unsafe { &*heap_ptr }, recv, cache));
                match hit {
                    Some(IcGetHit::Value(value)) => {
                        let len = self.vm_stack.len();
                        let old = std::mem::replace(
                            unsafe { self.vm_stack.get_unchecked_mut(len - 1) },
                            value,
                        );
                        old.fast_drop();
                    }
                    Some(IcGetHit::Missing) => {
                        let len = self.vm_stack.len();
                        let old = std::mem::replace(
                            unsafe { self.vm_stack.get_unchecked_mut(len - 1) },
                            Value::Undefined,
                        );
                        old.fast_drop();
                    }
                    Some(IcGetHit::Getter(getter)) => {
                        if self.run_fast_ic_getter_slow(
                            unsafe { &*heap_ptr },
                            top,
                            pc,
                            op_pc,
                            block_start,
                            sampling,
                            safepoint_at,
                            getter,
                        )? {
                            return Ok(true);
                        }
                        reserve_headroom(&mut self.vm_stack, unsafe {
                            (&*code).max_pushes as usize
                        });
                    }
                    None => {
                        unsafe { self.frames.get_unchecked_mut(top) }.pc = pc;
                        if self.get_prop_slow(name, ic)? {
                            return Ok(true);
                        }
                        reserve_headroom(&mut self.vm_stack, unsafe {
                            (&*code).max_pushes as usize
                        });
                    }
                }
            }
            Op::GetRegProp { reg, name, ic } => {
                let receiver = unsafe { self.vm_stack.get_unchecked(reg_base + reg as usize) };
                if matches!(receiver, Value::Uninitialized) {
                    unsafe { self.frames.get_unchecked_mut(top) }.pc = pc;
                    return Err(self.tdz_reg_error(top, reg));
                }
                let cache = unsafe { (&*code).ics.get_unchecked(ic as usize) };
                match self.ic_get_value(unsafe { &*heap_ptr }, receiver, cache) {
                    Some(IcGetHit::Value(value)) => unsafe {
                        push_unchecked(&mut self.vm_stack, value);
                    },
                    Some(IcGetHit::Missing) => unsafe {
                        push_unchecked(&mut self.vm_stack, Value::Undefined);
                    },
                    Some(IcGetHit::Getter(getter)) => {
                        let recv = receiver.clone();
                        unsafe { push_unchecked(&mut self.vm_stack, recv) };
                        if self.run_fast_ic_getter_slow(
                            unsafe { &*heap_ptr },
                            top,
                            pc,
                            op_pc,
                            block_start,
                            sampling,
                            safepoint_at,
                            getter,
                        )? {
                            return Ok(true);
                        }
                        reserve_headroom(&mut self.vm_stack, unsafe {
                            (&*code).max_pushes as usize
                        });
                    }
                    None => {
                        let recv = receiver.clone();
                        unsafe { push_unchecked(&mut self.vm_stack, recv) };
                        unsafe { self.frames.get_unchecked_mut(top) }.pc = pc;
                        if self.get_prop_slow(name, ic)? {
                            return Ok(true);
                        }
                        reserve_headroom(&mut self.vm_stack, unsafe {
                            (&*code).max_pushes as usize
                        });
                    }
                }
            }
            Op::GetLocalProp {
                depth,
                index,
                name,
                ic,
            } => {
                if self.run_fast_get_local_prop_op(
                    heap_ptr,
                    top,
                    code,
                    pc,
                    op_pc,
                    block_start,
                    sampling,
                    safepoint_at,
                    depth,
                    index,
                    name,
                    ic,
                )? {
                    return Ok(true);
                }
            }
            Op::GetRegMethod { reg, name, ic } => {
                return self.run_fast_reg_method_ic_op(
                    heap_ptr,
                    top,
                    code,
                    reg_base,
                    pc,
                    op_pc,
                    block_start,
                    sampling,
                    safepoint_at,
                    reg,
                    name,
                    ic,
                );
            }
            Op::GetLocalMethod {
                depth,
                index,
                name,
                ic,
            } => {
                return self.run_fast_local_method_ic_op(
                    heap_ptr,
                    top,
                    code,
                    pc,
                    op_pc,
                    block_start,
                    sampling,
                    safepoint_at,
                    depth,
                    index,
                    name,
                    ic,
                );
            }
            Op::SetProp { name, ic } | Op::SetPropPop { name, ic } => {
                self.run_fast_set_prop_ic_op(
                    heap_ptr,
                    top,
                    code,
                    pc,
                    matches!(op, Op::SetPropPop { .. }),
                    name,
                    ic,
                )?;
            }
            Op::GetIndex | Op::GetRegIndex { .. } | Op::SetIndex | Op::SetIndexPop => {
                return self.run_fast_index_op(heap_ptr, top, code, reg_base, pc, op);
            }
            _ => unreachable!(),
        }
        Ok(false)
    }

    #[allow(clippy::too_many_arguments)]
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline(never))]
    fn run_fast_reg_method_ic_op(
        &mut self,
        heap_ptr: *const super::heap::Heap,
        top: usize,
        code: *const Code,
        reg_base: usize,
        pc: usize,
        op_pc: usize,
        block_start: usize,
        sampling: bool,
        safepoint_at: &mut u64,
        reg: u16,
        name: u32,
        ic: u32,
    ) -> Result<bool, ScriptError> {
        use super::object::IcGetHit;
        let receiver = unsafe { self.vm_stack.get_unchecked(reg_base + reg as usize) };
        if matches!(receiver, Value::Uninitialized) {
            unsafe { self.frames.get_unchecked_mut(top) }.pc = pc;
            return Err(self.tdz_reg_error(top, reg));
        }
        let recv = receiver.clone();
        let cache = unsafe { (&*code).ics.get_unchecked(ic as usize) };
        match self.ic_get_value(unsafe { &*heap_ptr }, &recv, cache) {
            Some(IcGetHit::Value(value)) => unsafe {
                push_unchecked(&mut self.vm_stack, recv);
                push_unchecked(&mut self.vm_stack, value);
            },
            Some(IcGetHit::Missing) => unsafe {
                push_unchecked(&mut self.vm_stack, recv);
                push_unchecked(&mut self.vm_stack, Value::Undefined);
            },
            Some(IcGetHit::Getter(getter)) => {
                let recv2 = recv.clone();
                unsafe {
                    push_unchecked(&mut self.vm_stack, recv);
                    push_unchecked(&mut self.vm_stack, recv2);
                }
                if self.run_fast_ic_getter_slow(
                    unsafe { &*heap_ptr },
                    top,
                    pc,
                    op_pc,
                    block_start,
                    sampling,
                    safepoint_at,
                    getter,
                )? {
                    return Ok(true);
                }
                reserve_headroom(&mut self.vm_stack, unsafe { (&*code).max_pushes as usize });
            }
            None => {
                let recv2 = recv.clone();
                unsafe {
                    push_unchecked(&mut self.vm_stack, recv);
                    push_unchecked(&mut self.vm_stack, recv2);
                }
                unsafe { self.frames.get_unchecked_mut(top) }.pc = pc;
                if self.get_prop_slow(name, ic)? {
                    return Ok(true);
                }
                reserve_headroom(&mut self.vm_stack, unsafe { (&*code).max_pushes as usize });
            }
        }
        Ok(false)
    }

    #[allow(clippy::too_many_arguments)]
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline(never))]
    fn run_fast_local_method_ic_op(
        &mut self,
        heap_ptr: *const super::heap::Heap,
        top: usize,
        code: *const Code,
        pc: usize,
        op_pc: usize,
        block_start: usize,
        sampling: bool,
        safepoint_at: &mut u64,
        depth: u16,
        index: u16,
        name: u32,
        ic: u32,
    ) -> Result<bool, ScriptError> {
        use super::object::IcGetHit;
        let cache = unsafe { (&*code).ics.get_unchecked(ic as usize) };
        let recv = unsafe {
            self.frames
                .get_unchecked(top)
                .scope
                .as_ref()
                .and_then(|start| (&*heap_ptr).scope_at_ref(start, depth))
                .and_then(|scope| match scope.slots.get(index as usize) {
                    Some(Value::Binding(cell) | Value::ConstBinding(cell)) => {
                        let inner = cell.borrow();
                        (!matches!(*inner, Value::Uninitialized)).then(|| inner.clone())
                    }
                    Some(Value::Uninitialized) | None => None,
                    Some(value) => Some(value.clone()),
                })
        };
        let recv = match recv {
            Some(value) => value,
            None => {
                unsafe { self.frames.get_unchecked_mut(top) }.pc = pc;
                self.run_fast_read_local_layout_slow(top, depth, index)?
            }
        };
        match self.ic_get_value(unsafe { &*heap_ptr }, &recv, cache) {
            Some(IcGetHit::Value(value)) => unsafe {
                push_unchecked(&mut self.vm_stack, recv);
                push_unchecked(&mut self.vm_stack, value);
            },
            Some(IcGetHit::Missing) => unsafe {
                push_unchecked(&mut self.vm_stack, recv);
                push_unchecked(&mut self.vm_stack, Value::Undefined);
            },
            Some(IcGetHit::Getter(getter)) => {
                let recv2 = recv.clone();
                unsafe {
                    push_unchecked(&mut self.vm_stack, recv);
                    push_unchecked(&mut self.vm_stack, recv2);
                }
                if self.run_fast_ic_getter_slow(
                    unsafe { &*heap_ptr },
                    top,
                    pc,
                    op_pc,
                    block_start,
                    sampling,
                    safepoint_at,
                    getter,
                )? {
                    return Ok(true);
                }
                reserve_headroom(&mut self.vm_stack, unsafe { (&*code).max_pushes as usize });
            }
            None => {
                let recv2 = recv.clone();
                unsafe {
                    push_unchecked(&mut self.vm_stack, recv);
                    push_unchecked(&mut self.vm_stack, recv2);
                }
                unsafe { self.frames.get_unchecked_mut(top) }.pc = pc;
                if self.get_prop_slow(name, ic)? {
                    return Ok(true);
                }
                reserve_headroom(&mut self.vm_stack, unsafe { (&*code).max_pushes as usize });
            }
        }
        Ok(false)
    }

    #[allow(clippy::too_many_arguments)]
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline(never))]
    fn run_fast_set_prop_ic_op(
        &mut self,
        heap_ptr: *const super::heap::Heap,
        top: usize,
        code: *const Code,
        pc: usize,
        pop: bool,
        name: u32,
        ic: u32,
    ) -> Result<(), ScriptError> {
        let cache = unsafe { (&*code).ics.get_unchecked(ic as usize) };
        if !pop {
            let len = self.vm_stack.len();
            let hit = len >= 2
                && match unsafe { self.vm_stack.get_unchecked(len - 2) } {
                    Value::Object(handle) => {
                        let value = unsafe { self.vm_stack.get_unchecked(len - 1).clone() };
                        unsafe { (&*heap_ptr).object_mut(handle) }.is_some_and(|target| {
                            target
                                .ic_set_fast(unsafe { &*heap_ptr }, cache, value)
                                .is_ok()
                        })
                    }
                    _ => false,
                };
            if hit {
                let value = pop_fast(&mut self.vm_stack);
                let old =
                    std::mem::replace(unsafe { self.vm_stack.get_unchecked_mut(len - 2) }, value);
                old.fast_drop();
            } else {
                unsafe { self.frames.get_unchecked_mut(top) }.pc = pc;
                self.set_prop_slow(name, ic)?;
                reserve_headroom(&mut self.vm_stack, unsafe { (&*code).max_pushes as usize });
            }
            return Ok(());
        }
        let value = pop_fast(&mut self.vm_stack);
        let object = pop_fast(&mut self.vm_stack);
        let missed = match &object {
            Value::Object(handle) => {
                let heap = unsafe { &*heap_ptr };
                match unsafe { heap.object_mut(handle) } {
                    Some(target) => target.ic_set_fast(heap, cache, value),
                    None => Err(value),
                }
            }
            _ => Err(value),
        };
        if let Err(value) = missed {
            unsafe { self.frames.get_unchecked_mut(top) }.pc = pc;
            self.set_prop_slow_with(object, value, name, ic, false)?;
            reserve_headroom(&mut self.vm_stack, unsafe { (&*code).max_pushes as usize });
        } else {
            object.fast_drop();
        }
        Ok(())
    }

    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline(never))]
    fn run_fast_index_op(
        &mut self,
        heap_ptr: *const super::heap::Heap,
        top: usize,
        code: *const Code,
        reg_base: usize,
        pc: usize,
        op: Op,
    ) -> Result<bool, ScriptError> {
        match op {
            Op::GetIndex => {
                let len = self.vm_stack.len();
                if len >= 2
                    && let Some(value) = Self::try_fast_get_index(
                        unsafe { &*heap_ptr },
                        unsafe { self.vm_stack.get_unchecked(len - 2) },
                        unsafe { self.vm_stack.get_unchecked(len - 1) },
                    )
                {
                    let key = pop_fast(&mut self.vm_stack);
                    key.fast_drop();
                    let old = std::mem::replace(
                        unsafe { self.vm_stack.get_unchecked_mut(len - 2) },
                        value,
                    );
                    old.fast_drop();
                } else {
                    unsafe { self.frames.get_unchecked_mut(top) }.pc = pc;
                    let key = pop_fast(&mut self.vm_stack);
                    let object = pop_fast(&mut self.vm_stack);
                    if self.run_fast_get_index_slow(object, key)? {
                        return Ok(true);
                    }
                    reserve_headroom(&mut self.vm_stack, unsafe { (&*code).max_pushes as usize });
                }
            }
            Op::GetRegIndex { array, index } => {
                let arr_ref = unsafe { self.vm_stack.get_unchecked(reg_base + array as usize) };
                if matches!(arr_ref, Value::Uninitialized) {
                    unsafe { self.frames.get_unchecked_mut(top) }.pc = pc;
                    return Err(self.tdz_reg_error(top, array));
                }
                let idx_ref = unsafe { self.vm_stack.get_unchecked(reg_base + index as usize) };
                if matches!(idx_ref, Value::Uninitialized) {
                    unsafe { self.frames.get_unchecked_mut(top) }.pc = pc;
                    return Err(self.tdz_reg_error(top, index));
                }
                if let Some(value) =
                    Self::try_fast_get_index(unsafe { &*heap_ptr }, arr_ref, idx_ref)
                {
                    unsafe { push_unchecked(&mut self.vm_stack, value) };
                } else {
                    let object = arr_ref.clone();
                    let key = idx_ref.clone();
                    unsafe { self.frames.get_unchecked_mut(top) }.pc = pc;
                    if self.run_fast_get_index_slow(object, key)? {
                        return Ok(true);
                    }
                    reserve_headroom(&mut self.vm_stack, unsafe { (&*code).max_pushes as usize });
                }
            }
            Op::SetIndex => {
                let len = self.vm_stack.len();
                let hit = len >= 3 && {
                    let value = unsafe { self.vm_stack.get_unchecked(len - 1).clone() };
                    self.try_fast_set_index(
                        unsafe { &*heap_ptr },
                        unsafe { self.vm_stack.get_unchecked(len - 3) },
                        unsafe { self.vm_stack.get_unchecked(len - 2) },
                        value,
                        self.array_protos_clean(unsafe { &*heap_ptr }),
                    )
                    .is_ok()
                };
                if hit {
                    let value = pop_fast(&mut self.vm_stack);
                    let key = pop_fast(&mut self.vm_stack);
                    key.fast_drop();
                    let old = std::mem::replace(
                        unsafe { self.vm_stack.get_unchecked_mut(len - 3) },
                        value,
                    );
                    old.fast_drop();
                } else {
                    unsafe { self.frames.get_unchecked_mut(top) }.pc = pc;
                    self.run_fast_set_index_slow(unsafe { (&*code).strict })?;
                    reserve_headroom(&mut self.vm_stack, unsafe { (&*code).max_pushes as usize });
                }
            }
            Op::SetIndexPop => {
                let value = pop_fast(&mut self.vm_stack);
                let key = pop_fast(&mut self.vm_stack);
                let object = pop_fast(&mut self.vm_stack);
                match self.try_fast_set_index(
                    unsafe { &*heap_ptr },
                    &object,
                    &key,
                    value,
                    self.array_protos_clean(unsafe { &*heap_ptr }),
                ) {
                    Ok(()) => {
                        key.fast_drop();
                        object.fast_drop();
                    }
                    Err(value) => {
                        unsafe { self.frames.get_unchecked_mut(top) }.pc = pc;
                        self.run_fast_set_index_pop_slow(object, key, value, unsafe {
                            (&*code).strict
                        })?;
                        reserve_headroom(&mut self.vm_stack, unsafe {
                            (&*code).max_pushes as usize
                        });
                    }
                }
            }
            _ => unreachable!(),
        }
        Ok(false)
    }

    #[allow(clippy::too_many_arguments)]
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline(never))]
    fn run_fast_iter_op(
        &mut self,
        heap_ptr: *const super::heap::Heap,
        top: usize,
        code: *const Code,
        op_pc: usize,
        pc: &mut usize,
        block_start: &mut usize,
        sampling: bool,
        safepoint_at: &mut u64,
        op: Op,
    ) -> Result<(), ScriptError> {
        match op {
            Op::ArgumentsIterator => {
                let len = self.vm_stack.len();
                let slot = unsafe { self.vm_stack.get_unchecked_mut(len - 1) };
                let Value::Array(array) = slot.clone() else {
                    unreachable!("arguments arrive as an array");
                };
                let iter_slot = self.vm_iters.len() as u32;
                self.vm_iters.push(VmIter(array, 0));
                *slot = Value::ArrayIter(iter_slot);
            }
            Op::GetIterator(callsite) => {
                let fast = if let Some(Value::Array(array)) = self.vm_stack.last() {
                    let heap = unsafe { &*heap_ptr };
                    let plain_array = unsafe { heap.array_ref(array) }
                        .is_some_and(|a| a.is_plain_in(self.active_realm));
                    let proto_ok = plain_array
                        && unsafe { heap.object_ref(&self.intrinsics.array_prototype) }
                            .is_some_and(|p| {
                                p.array_iterator_intact(&self.intrinsics.array_values)
                            });
                    proto_ok.then(|| array.clone())
                } else {
                    None
                };
                if let Some(array) = fast {
                    let len = self.vm_stack.len();
                    let iter_slot = self.vm_iters.len() as u32;
                    self.vm_iters.push(VmIter(array, 0));
                    unsafe {
                        *self.vm_stack.get_unchecked_mut(len - 1) = Value::ArrayIter(iter_slot);
                    }
                } else {
                    unsafe { self.frames.get_unchecked_mut(top) }.pc = *pc;
                    self.run_fast_get_iterator_slow(top, callsite)?;
                    reserve_headroom(&mut self.vm_stack, unsafe { (&*code).max_pushes as usize });
                }
            }
            Op::IterValue => {
                let len = self.vm_stack.len();
                let fast = if len > 0
                    && let Value::ArrayIter(iter_slot) =
                        unsafe { self.vm_stack.get_unchecked(len - 1) }
                {
                    let VmIter(array, index) =
                        unsafe { self.vm_iters.get_unchecked_mut(*iter_slot as usize) };
                    if *index == u32::MAX {
                        Some(Value::Undefined)
                    } else if let Some(data) = unsafe { (&*heap_ptr).array_ref(array) } {
                        let idx = *index as usize;
                        if let Some(val) = data.values.get(idx) {
                            *index = (idx + 1) as u32;
                            Some(val.clone().filled())
                        } else {
                            *index = u32::MAX;
                            Some(Value::Undefined)
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some(value) = fast {
                    unsafe { push_unchecked(&mut self.vm_stack, value) };
                } else {
                    unsafe { self.frames.get_unchecked_mut(top) }.pc = *pc;
                    self.run_fast_iter_value_slow()?;
                    reserve_headroom(&mut self.vm_stack, unsafe { (&*code).max_pushes as usize });
                }
            }
            Op::IterStep(target) => {
                let len = self.vm_stack.len();
                let fast = if len > 0
                    && let Value::ArrayIter(iter_slot) =
                        unsafe { self.vm_stack.get_unchecked(len - 1) }
                {
                    let VmIter(array, index) =
                        unsafe { self.vm_iters.get_unchecked_mut(*iter_slot as usize) };
                    if *index == u32::MAX {
                        Some(None)
                    } else if let Some(data) = unsafe { (&*heap_ptr).array_ref(array) } {
                        let idx = *index as usize;
                        if let Some(val) = data.values.get(idx) {
                            *index = (idx + 1) as u32;
                            Some(Some(val.clone().filled()))
                        } else {
                            *index = u32::MAX;
                            Some(None)
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };
                match fast {
                    Some(Some(value)) => unsafe { push_unchecked(&mut self.vm_stack, value) },
                    Some(None) => {
                        let target = target as usize;
                        if target <= op_pc {
                            self.steps += (op_pc + 1).saturating_sub(*block_start).max(1) as u64;
                            if self.steps >= *safepoint_at {
                                *safepoint_at = self.hit_safepoint(sampling)?;
                            }
                            reserve_headroom(&mut self.vm_stack, unsafe {
                                (&*code).max_pushes as usize
                            });
                        }
                        *pc = target;
                        *block_start = *pc;
                    }
                    None => {
                        unsafe { self.frames.get_unchecked_mut(top) }.pc = *pc;
                        if self.run_fast_iter_step_slow()? {
                            reserve_headroom(&mut self.vm_stack, unsafe {
                                (&*code).max_pushes as usize
                            });
                        } else {
                            *pc = target as usize;
                            *block_start = *pc;
                        }
                    }
                }
            }
            Op::IterClose => {
                let value = pop_fast(&mut self.vm_stack);
                if let Value::ArrayIter(iter_slot) = value {
                    let slot = iter_slot as usize;
                    if slot < self.vm_iters.len() {
                        self.vm_iters.truncate(slot);
                    }
                } else {
                    unsafe { self.frames.get_unchecked_mut(top) }.pc = *pc;
                    self.iterator_close(&value)?;
                    value.fast_drop();
                    reserve_headroom(&mut self.vm_stack, unsafe { (&*code).max_pushes as usize });
                }
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline(never))]
    fn run_fast_call_op(
        &mut self,
        heap_ptr: *const super::heap::Heap,
        top: usize,
        code: *const Code,
        pc: usize,
        op_pc: usize,
        block_start: usize,
        sampling: bool,
        safepoint_at: &mut u64,
        count: usize,
        method: bool,
    ) -> Result<bool, ScriptError> {
        self.steps += (op_pc + 1).saturating_sub(block_start).max(1) as u64;
        if self.steps >= *safepoint_at {
            *safepoint_at = self.hit_safepoint(sampling)?;
        }
        unsafe { self.frames.get_unchecked_mut(top) }.pc = pc;
        let heap = unsafe { &*heap_ptr };
        if self.call_plain(heap, count, method) {
            return Ok(true);
        }
        match self.call_fast_native(heap, count, method)? {
            FastNativeCall::Done => {
                reserve_headroom(&mut self.vm_stack, unsafe { (&*code).max_pushes as usize });
                Ok(false)
            }
            FastNativeCall::FramePushed => Ok(true),
            FastNativeCall::FallbackMethod(new_count) => {
                self.run_fast_call_fallback(new_count, true)?;
                Ok(true)
            }
            FastNativeCall::NotHandled => {
                self.run_fast_call_fallback(count, method)?;
                Ok(true)
            }
        }
    }

    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline(never))]
    fn run_fast_return_op(
        &mut self,
        heap_ptr: *const super::heap::Heap,
        top: usize,
        pc: usize,
        frame_floor: usize,
    ) -> Result<Option<RunResult>, ScriptError> {
        let value = pop_fast(&mut self.vm_stack);
        let frame = unsafe { self.frames.get_unchecked(top) };
        if self.vm_handlers.len() == frame.handler_base as usize && !frame.construct() {
            let mut finished = self.frames.pop().expect("a frame is running");
            truncate_stack(&mut self.vm_stack, finished.return_base);
            if self.vm_chains.len() > finished.chain_base as usize {
                self.vm_chains.truncate(finished.chain_base as usize);
            }
            if self.vm_pending.len() > finished.pending_base as usize {
                self.vm_pending.truncate(finished.pending_base as usize);
            }
            if self.vm_iters.len() > finished.iter_base as usize {
                self.vm_iters.truncate(finished.iter_base as usize);
            }
            if finished.scopes > 0 {
                Self::restore_scopes_fast(unsafe { &*heap_ptr }, &mut finished, 0);
            }
            if (finished.flags & FLAG_OWNS_SCOPE) != 0
                && finished.escaped_scopes == 0
                && let Some(scope) = finished.scope.take()
            {
                unsafe { &*heap_ptr }.free_scope_fast(scope);
            }
            let _ = finished.fast_drop_keep_unique_code();
            if self.frames.len() == frame_floor {
                return Ok(Some(RunResult::Return(value)));
            }
            self.vm_stack.push(value);
            return Ok(None);
        }
        unsafe { self.frames.get_unchecked_mut(top) }.pc = pc;
        self.do_return(frame_floor, value)
    }

    #[cold]
    #[inline(never)]
    fn run_fast_update_reg_pop_slow(
        &mut self,
        top: usize,
        reg: u16,
        increment: bool,
    ) -> Result<(), ScriptError> {
        let name = self.frames[top].code.layout.names[reg as usize].clone();
        self.update_reg_slow_named(top, reg, &name, increment, false)?;
        pop_fast(&mut self.vm_stack).fast_drop();
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn run_fast_set_local_pop_slow(
        &mut self,
        top: usize,
        depth: u16,
        index: u16,
        value: Value,
    ) -> Result<(), ScriptError> {
        let name = self.local_layout_name(top, depth, index);
        self.write_local_named(top, depth, index, &name, value)
    }

    #[cold]
    #[inline(never)]
    fn run_fast_init_local_slow(&mut self, top: usize, depth: u16, index: u16, value: Value) {
        let scope_ref = Self::scope_at(&self.frames[top], depth);
        let mut scope = scope_ref.borrow_mut();
        match &scope.slots[index as usize] {
            Value::Binding(cell) | Value::ConstBinding(cell) => {
                let old = std::mem::replace(&mut *cell.borrow_mut(), value);
                old.fast_drop();
            }
            _ => {
                let old = std::mem::replace(&mut scope.slots[index as usize], value);
                old.fast_drop();
            }
        }
    }

    #[cold]
    #[inline(never)]
    fn run_fast_update_local_pop_slow(
        &mut self,
        top: usize,
        depth: u16,
        index: u16,
        increment: bool,
    ) -> Result<(), ScriptError> {
        let name = self.local_layout_name(top, depth, index);
        self.update_local_slow_named(top, depth, index, &name, increment, false)?;
        pop_fast(&mut self.vm_stack).fast_drop();
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn run_fast_get_global_slow(&mut self, top: usize, name: u32) -> Result<(), ScriptError> {
        let key = self.frames[top].code.names[name as usize].clone();
        let value = self.get_global(&key)?;
        self.vm_stack.push(value);
        Ok(())
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn run_fast_push_scope(
        &mut self,
        heap: &super::heap::Heap,
        top: usize,
        code: *const Code,
        block: u16,
        tdz: bool,
    ) {
        let layout = unsafe { (&*code).blocks.get_unchecked(block as usize).clone() };
        let frame = unsafe { self.frames.get_unchecked_mut(top) };
        let parent = frame.scope.clone();
        let slots = heap.alloc_scope_slots(layout.names.len(), tdz);
        let scope = heap.alloc_scope_fast(Scope {
            slots,
            parent,
            layout,
            extra: Grown::default(),
        });
        frame.scope = Some(scope);
        frame.scopes += 1;
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn run_fast_pop_scope(&mut self, heap: &super::heap::Heap, top: usize) {
        let frame = unsafe { self.frames.get_unchecked_mut(top) };
        if frame.scopes > 0 {
            let depth = frame.scopes;
            let popped = frame.scope.take();
            let parent = popped.as_ref().and_then(|scope| {
                unsafe { heap.scope_at_ref(scope, 0) }
                    .map(|s| s.parent.clone())
                    .unwrap_or_else(|| scope.borrow().parent.clone())
            });
            if depth >= frame.escaped_scopes
                && let Some(scope) = popped
            {
                heap.free_scope_fast(scope);
            }
            frame.scope = parent;
            frame.scopes -= 1;
            if frame.escaped_scopes > frame.scopes + 1 {
                frame.escaped_scopes = frame.scopes + 1;
            }
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn run_fast_clone_scope(&mut self, heap: &super::heap::Heap, top: usize) {
        let frame = unsafe { self.frames.get_unchecked_mut(top) };
        let depth = frame.scopes;
        let current = frame.scope.take().expect("a scope to copy");
        let cloned = if let Some(scope) = unsafe { heap.scope_at_ref(&current, 0) } {
            Scope {
                slots: heap.clone_scope_slots(&scope.slots),
                parent: scope.parent.clone(),
                layout: scope.layout.clone(),
                extra: scope.extra.clone(),
            }
        } else {
            let scope = current.borrow();
            Scope {
                slots: heap.clone_scope_slots(&scope.slots),
                parent: scope.parent.clone(),
                layout: scope.layout.clone(),
                extra: scope.extra.clone(),
            }
        };
        if depth > 0 && depth >= frame.escaped_scopes {
            heap.free_scope_fast(current);
        }
        if frame.escaped_scopes > depth {
            frame.escaped_scopes = depth;
        }
        frame.scope = Some(heap.alloc_scope_fast(cloned));
    }

    #[cold]
    #[inline(never)]
    fn run_fast_super_this_error(&mut self) -> ScriptError {
        self.reference_error("must call super constructor before accessing this")
    }

    #[cold]
    #[inline(never)]
    fn run_fast_nullish_index_error(&mut self) -> ScriptError {
        self.type_error("cannot read properties of null or undefined")
    }

    #[cold]
    #[inline(never)]
    fn run_fast_destructure_nullish_error(&mut self) -> ScriptError {
        self.type_error("cannot destructure null or undefined")
    }

    #[cold]
    #[inline(never)]
    fn run_fast_coerce_key_slow(&mut self) -> Result<(), ScriptError> {
        let value = pop_fast(&mut self.vm_stack);
        let key = self.coerce_key(value)?;
        self.vm_stack.push(Value::String(key.into()));
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn run_fast_compare_slow(
        &mut self,
        operator: super::ast::BinaryOperator,
    ) -> Result<bool, ScriptError> {
        let right = pop_fast(&mut self.vm_stack);
        let left = pop_fast(&mut self.vm_stack);
        self.run_fast_compare_values_slow(operator, left, right)
    }

    #[cold]
    #[inline(never)]
    fn run_fast_compare_values_slow(
        &mut self,
        operator: super::ast::BinaryOperator,
        left: Value,
        right: Value,
    ) -> Result<bool, ScriptError> {
        let result = self.binary(operator, left, right)?;
        let truthy = super::operations::is_truthy(&result);
        result.fast_drop();
        Ok(truthy)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn run_fast_make_object(&mut self, heap: &super::heap::Heap, code: *const Code, template: u32) {
        let (keys, cell) = unsafe { (&*code).object_shapes.get_unchecked(template as usize) };
        let shape = cell
            .get_or_init(|| {
                let names: Vec<&str> = keys.iter().map(|name| &**name).collect();
                super::object::Shape::from_keys(&names)
            })
            .clone();
        let count = shape.len();
        let start = self.vm_stack.len() - count;
        let mut slots = Vec::with_capacity(count);
        // safety: moving count live Values off the tail of vm_stack into slots
        unsafe {
            let src = self.vm_stack.as_ptr().add(start);
            for i in 0..count {
                slots.push(Slot::Data(std::ptr::read(src.add(i))));
            }
            self.vm_stack.set_len(start);
        }
        let object = heap.alloc_object_fast(JsObject::from_shape(
            shape,
            slots,
            Some(self.intrinsics.object_prototype.clone()),
        ));
        self.vm_stack.push(Value::Object(object));
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn run_fast_make_array(&mut self, heap: &super::heap::Heap, count: usize) {
        let values = if count == 0 {
            Vec::new()
        } else {
            let start = self.vm_stack.len() - count;
            self.vm_stack.split_off(start)
        };
        let array = heap.alloc_array_fast(ArrayData::from(values));
        self.vm_stack.push(Value::Array(array));
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn run_fast_closure(&mut self, top: usize, code: *const Code, index: u32) {
        let child = unsafe { (&*code).children.get_unchecked(index as usize).clone() };
        let frame = unsafe { self.frames.get_unchecked_mut(top) };
        let scope = if child.captures_nothing {
            None
        } else {
            frame.mark_scopes_escaped();
            frame.scope.clone()
        };
        let home = if child.kind == FunctionKind::Arrow && child.uses_home {
            frame.closure.as_ref().and_then(|closure| closure.home())
        } else {
            None
        };
        let lexical_this = child.uses_lexical_this.then(|| frame.this.clone());
        let closure = Closure::from_parts(child, scope, home, lexical_this);
        let function = self.function_object(closure);
        self.vm_stack.push(function);
    }

    #[allow(clippy::too_many_arguments)]
    #[cold]
    #[inline(never)]
    fn run_fast_ic_getter_slow(
        &mut self,
        heap: &super::heap::Heap,
        top: usize,
        pc: usize,
        op_pc: usize,
        block_start: usize,
        sampling: bool,
        safepoint_at: &mut u64,
        getter: Value,
    ) -> Result<bool, ScriptError> {
        // push getter before safepoint so GC traces it on vm_stack
        self.vm_stack.push(getter);
        self.steps += (op_pc + 1).saturating_sub(block_start).max(1) as u64;
        if self.steps >= *safepoint_at {
            *safepoint_at = self.hit_safepoint(sampling)?;
        }
        unsafe { self.frames.get_unchecked_mut(top) }.pc = pc;
        self.call_ic_getter(heap)
    }

    #[cold]
    #[inline(never)]
    fn run_fast_get_local_prop_slow(
        &mut self,
        top: usize,
        depth: u16,
        index: u16,
        name: u32,
        ic: u32,
    ) -> Result<bool, ScriptError> {
        let key = self.local_layout_name(top, depth, index);
        let recv = self.read_local_named(top, depth, index, &key)?;
        self.vm_stack.push(recv);
        self.get_prop_slow(name, ic)
    }

    #[cold]
    #[inline(never)]
    fn run_fast_read_local_layout_slow(
        &mut self,
        top: usize,
        depth: u16,
        index: u16,
    ) -> Result<Value, ScriptError> {
        let key = self.local_layout_name(top, depth, index);
        self.read_local_named(top, depth, index, &key)
    }

    #[cold]
    #[inline(never)]
    fn run_fast_get_index_slow(&mut self, object: Value, key: Value) -> Result<bool, ScriptError> {
        match self.get_index_tail(&object, key)? {
            super::operations::GetOutcome::Value(value) => {
                self.vm_stack.push(value);
                Ok(false)
            }
            super::operations::GetOutcome::Call {
                callee,
                this,
                arguments,
            } => {
                self.call_in_loop(callee, this, arguments)?;
                Ok(true)
            }
        }
    }

    #[cold]
    #[inline(never)]
    fn run_fast_set_index_slow(&mut self, strict: bool) -> Result<(), ScriptError> {
        let value = pop_fast(&mut self.vm_stack);
        let key = pop_fast(&mut self.vm_stack);
        let object = pop_fast(&mut self.vm_stack);
        self.set_index(&object, key, value.clone(), strict)?;
        object.fast_drop();
        self.vm_stack.push(value);
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn run_fast_set_index_pop_slow(
        &mut self,
        object: Value,
        key: Value,
        value: Value,
        strict: bool,
    ) -> Result<(), ScriptError> {
        self.set_index(&object, key, value, strict)?;
        object.fast_drop();
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn run_fast_call_fallback(&mut self, count: usize, method: bool) -> Result<(), ScriptError> {
        let arguments = self.pop_arguments(count);
        let callee = pop_fast(&mut self.vm_stack);
        let this = if method {
            pop_fast(&mut self.vm_stack)
        } else {
            Value::Undefined
        };
        self.call_in_loop(callee, this, arguments)?;
        Ok(())
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn run_fast_uninitialize(
        &mut self,
        heap: &super::heap::Heap,
        top: usize,
        index: u16,
        count: u16,
    ) {
        if let Some(scope_ref) = unsafe { self.frames.get_unchecked(top) }.scope.as_ref() {
            if let Some(scope) = unsafe { heap.scope_at_mut(scope_ref, 0) } {
                let end = (index as usize + count as usize).min(scope.slots.len());
                for slot in &mut scope.slots[index as usize..end] {
                    let old = std::mem::replace(slot, Value::Uninitialized);
                    old.fast_drop();
                }
            } else {
                let mut scope = scope_ref.borrow_mut();
                let end = (index as usize + count as usize).min(scope.slots.len());
                for slot in &mut scope.slots[index as usize..end] {
                    let old = std::mem::replace(slot, Value::Uninitialized);
                    old.fast_drop();
                }
            }
        }
    }

    #[cold]
    #[inline(never)]
    fn run_fast_step_numeric_slow(&mut self, increment: bool) -> Result<(), ScriptError> {
        let value = pop_fast(&mut self.vm_stack);
        let delta = if increment { 1.0 } else { -1.0 };
        let delta_i = if increment { 1 } else { -1 };
        let result = match self.coerce_numeric(value)? {
            Value::BigInt(value) => Value::BigInt(Rc::new(
                value.add(&super::bigint::BigInt::from_i64(delta_i)),
            )),
            numeric => Value::Number(self.coerce_number(numeric)? + delta),
        };
        self.vm_stack.push(result);
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn run_fast_nullish_chain(&mut self, top: usize) {
        let frame = unsafe { self.frames.get_unchecked(top) };
        let stack_base = frame.stack_base;
        let chain_base = frame.chain_base as usize;
        let mark = if self.vm_chains.len() > chain_base {
            stack_base + self.vm_chains.pop().expect("checked above")
        } else {
            self.vm_stack.len()
        };
        truncate_stack(&mut self.vm_stack, mark);
        self.vm_stack.push(Value::Undefined);
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn run_fast_end_finally(
        &mut self,
        top: usize,
        pc: usize,
        frame_floor: usize,
    ) -> Result<EndFinallyOutcome, ScriptError> {
        let pending_base = unsafe { self.frames.get_unchecked(top) }.pending_base as usize;
        let pending = if self.vm_pending.len() > pending_base {
            self.vm_pending.pop().expect("checked above")
        } else {
            Pending::Normal
        };
        match pending {
            Pending::Normal => Ok(EndFinallyOutcome::Continue),
            Pending::Throw(value) => {
                unsafe { self.frames.get_unchecked_mut(top) }.pc = pc;
                Err(self.throw_value(value))
            }
            Pending::Return(value) => {
                unsafe { self.frames.get_unchecked_mut(top) }.pc = pc;
                if let Some(result) = self.do_return(frame_floor, value)? {
                    return Ok(EndFinallyOutcome::Return(result));
                }
                Ok(EndFinallyOutcome::Reload)
            }
            Pending::Jump {
                target,
                handlers,
                scopes,
            } => {
                self.do_exit(target, handlers, scopes);
                Ok(EndFinallyOutcome::Jump)
            }
        }
    }

    #[cold]
    #[inline(never)]
    fn run_fast_get_iterator_slow(
        &mut self,
        top: usize,
        callsite: Option<u32>,
    ) -> Result<(), ScriptError> {
        let value = pop_fast(&mut self.vm_stack);
        self.iterable_callsite = callsite
            .map(|index| Callsite::Source(self.frames[top].code.names[index as usize].clone()));
        let iterator = self.get_iterator(value);
        self.iterable_callsite = None;
        let iterator = iterator?;
        self.vm_stack.push(iterator);
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn run_fast_iter_value_slow(&mut self) -> Result<(), ScriptError> {
        let iterator = self.vm_stack.last().cloned().unwrap_or(Value::Undefined);
        let value = self.iterator_step(&iterator)?.unwrap_or(Value::Undefined);
        self.vm_stack.push(value);
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn run_fast_iter_step_slow(&mut self) -> Result<bool, ScriptError> {
        let iterator = self.vm_stack.last().cloned().unwrap_or(Value::Undefined);
        match self.iterator_step(&iterator)? {
            Some(value) => {
                self.vm_stack.push(value);
                Ok(true)
            }
            None => Ok(false),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn run_fast_iter_rest(
        &mut self,
        heap: &super::heap::Heap,
        top: usize,
        pc: usize,
    ) -> Result<(), ScriptError> {
        let len = self.vm_stack.len();
        let fast = if len > 0
            && let Value::ArrayIter(iter_slot) = unsafe { self.vm_stack.get_unchecked(len - 1) }
        {
            let VmIter(array, index) =
                unsafe { self.vm_iters.get_unchecked_mut(*iter_slot as usize) };
            if *index == u32::MAX {
                Some(Vec::new())
            } else if let Some(data) = unsafe { heap.array_ref(array) } {
                let idx = *index as usize;
                *index = u32::MAX;
                if idx < data.values.len() {
                    Some(
                        data.values[idx..]
                            .iter()
                            .map(|v| v.clone().filled())
                            .collect(),
                    )
                } else {
                    Some(Vec::new())
                }
            } else {
                None
            }
        } else {
            None
        };
        if let Some(rest) = fast {
            let array = heap.alloc_array_fast(ArrayData::from(rest));
            self.vm_stack.push(Value::Array(array));
        } else {
            unsafe { self.frames.get_unchecked_mut(top) }.pc = pc;
            let iterator = self.vm_stack.last().cloned().unwrap_or(Value::Undefined);
            let mut rest = Vec::new();
            while let Some(value) = self.iterator_step(&iterator)? {
                rest.push(value);
            }
            self.vm_stack.push(Self::new_array(rest));
        }
        Ok(())
    }

    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "windows", target_os = "linux")
    ))]
    pub(super) fn jit_hit_safepoint(&mut self, sampling: bool) -> Result<u64, ScriptError> {
        self.hit_safepoint(sampling)
    }

    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "windows", target_os = "linux")
    ))]
    pub(super) fn jit_call_plain(
        &mut self,
        heap: &super::heap::Heap,
        count: usize,
        method: bool,
    ) -> bool {
        self.call_plain(heap, count, method)
    }

    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "windows", target_os = "linux")
    ))]
    pub(super) fn jit_call_fast_native(
        &mut self,
        heap: &super::heap::Heap,
        count: usize,
        method: bool,
    ) -> Result<FastNativeCall, ScriptError> {
        self.call_fast_native(heap, count, method)
    }

    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "windows", target_os = "linux")
    ))]
    pub(super) fn jit_call_in_loop_stack(
        &mut self,
        count: usize,
        method: bool,
    ) -> Result<(), ScriptError> {
        let arguments = self.pop_arguments(count);
        let callee = pop_fast(&mut self.vm_stack);
        let this = if method {
            pop_fast(&mut self.vm_stack)
        } else {
            Value::Undefined
        };
        let _ = self.call_in_loop(callee, this, arguments)?;
        Ok(())
    }

    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "windows", target_os = "linux")
    ))]
    #[inline(always)]
    pub(super) fn jit_restore_scopes(heap: &super::heap::Heap, frame: &mut Frame) {
        Self::restore_scopes_fast(heap, frame, 0);
    }

    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "windows", target_os = "linux")
    ))]
    pub(super) fn jit_return(
        &mut self,
        heap: &super::heap::Heap,
        top: usize,
        frame_floor: usize,
    ) -> Result<(Option<RunResult>, Option<Rc<Code>>), ScriptError> {
        let value = pop_fast(&mut self.vm_stack);
        let frame = unsafe { self.frames.get_unchecked(top) };
        if self.vm_handlers.len() == frame.handler_base as usize && !frame.construct() {
            let mut finished = self.frames.pop().expect("a frame is running");
            truncate_stack(&mut self.vm_stack, finished.return_base);
            if self.vm_chains.len() > finished.chain_base as usize {
                self.vm_chains.truncate(finished.chain_base as usize);
            }
            if self.vm_pending.len() > finished.pending_base as usize {
                self.vm_pending.truncate(finished.pending_base as usize);
            }
            if self.vm_iters.len() > finished.iter_base as usize {
                self.vm_iters.truncate(finished.iter_base as usize);
            }
            if finished.scopes > 0 {
                Self::restore_scopes_fast(heap, &mut finished, 0);
            }
            if (finished.flags & FLAG_OWNS_SCOPE) != 0
                && finished.escaped_scopes == 0
                && let Some(scope) = finished.scope.take()
            {
                heap.free_scope_fast(scope);
            }
            let keep_code = finished.fast_drop_keep_unique_code();
            if self.frames.len() == frame_floor {
                return Ok((Some(RunResult::Return(value)), keep_code));
            }
            self.vm_stack.push(value);
            return Ok((None, keep_code));
        }
        let code_keep = unsafe { self.frames.get_unchecked(top) }.code.clone();
        Ok((self.do_return(frame_floor, value)?, Some(code_keep)))
    }

    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "windows", target_os = "linux")
    ))]
    #[inline(always)]
    pub(super) fn jit_ic_get_hit(
        &self,
        heap: &super::heap::Heap,
        receiver: &Value,
        cache: &super::object::PropIc,
    ) -> Option<super::object::IcGetHit> {
        self.ic_get_value(heap, receiver, cache)
    }

    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "windows", target_os = "linux")
    ))]
    #[inline(always)]
    pub(super) fn jit_try_fast_get_index(
        heap: &super::heap::Heap,
        object: &Value,
        key: &Value,
    ) -> Option<Value> {
        Self::try_fast_get_index(heap, object, key)
    }

    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "windows", target_os = "linux")
    ))]
    #[inline(always)]
    pub(super) fn jit_try_fast_set_index(
        &self,
        heap: &super::heap::Heap,
        object: &Value,
        key: &Value,
        value: Value,
    ) -> Result<(), Value> {
        match (object, key) {
            (Value::Array(array), Value::Number(number)) => {
                let num = *number;
                let idx = num as usize;
                if (idx as f64) != num || idx >= u32::MAX as usize {
                    return Err(value);
                }
                let Some(data) = (unsafe { heap.array_mut(array) }) else {
                    return Err(value);
                };
                if !data.is_plain_in(self.active_realm) {
                    return Err(value);
                }
                let len = data.values.len();
                if idx < len {
                    if matches!(data.values[idx], Value::Uninitialized)
                        && !self.array_protos_clean(heap)
                    {
                        return Err(value);
                    }
                    let old = std::mem::replace(&mut data.values[idx], value);
                    old.fast_drop();
                    return Ok(());
                }
                if idx == len && len < MAX_RUNTIME_ARRAY_LENGTH && self.array_protos_clean(heap) {
                    data.values.push(value);
                    return Ok(());
                }
                Err(value)
            }
            (Value::Object(obj), Value::String(key) | Value::Symbol(key)) => {
                let Some(data) = (unsafe { heap.object_mut(obj) }) else {
                    return Err(value);
                };
                data.set_own_plain_data_or_add(
                    obj,
                    heap,
                    &self.intrinsics.object_prototype,
                    self.intrinsics.object_proto_shape,
                    key,
                    value,
                )
            }
            _ => Err(value),
        }
    }

    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "windows", target_os = "linux")
    ))]
    #[inline]
    pub(super) fn jit_new_object(&self, heap: &super::heap::Heap) -> Value {
        let object = heap.alloc_object_fast(JsObject::with_prototype(
            Some(self.intrinsics.object_prototype.clone()),
            ObjectClass::Ordinary,
        ));
        Value::Object(object)
    }

    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "windows", target_os = "linux")
    ))]
    #[inline]
    pub(super) unsafe fn jit_make_object4(
        &self,
        heap: &super::heap::Heap,
        shape_ptr: *const super::object::Shape,
        src: *const Value,
    ) -> Value {
        // safety: JitCode._shapes keeps shape_ptr alive for the compiled code's lifetime
        let shape = unsafe {
            Rc::increment_strong_count(shape_ptr);
            Rc::from_raw(shape_ptr)
        };
        let object = heap.alloc_object_fast(unsafe {
            JsObject::from_shape_raw_up_to4(
                heap,
                shape,
                src,
                Some(self.intrinsics.object_prototype.clone()),
            )
        });
        Value::Object(object)
    }

    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "windows", target_os = "linux")
    ))]
    #[inline]
    pub(super) unsafe fn jit_make_object_pre(
        &self,
        heap: &super::heap::Heap,
        shape_ptr: *const super::object::Shape,
        src: *const Value,
    ) -> Value {
        // safety: JitCode._shapes keeps shape_ptr alive for the compiled code's lifetime
        let shape = unsafe {
            Rc::increment_strong_count(shape_ptr);
            Rc::from_raw(shape_ptr)
        };
        let count = shape.len();
        let object = heap.alloc_object_fast(unsafe {
            JsObject::from_shape_raw_values(
                heap,
                shape,
                src,
                count,
                Some(self.intrinsics.object_prototype.clone()),
            )
        });
        Value::Object(object)
    }

    #[inline]
    pub(super) fn try_split_regex_pop(
        &self,
        heap: &super::heap::Heap,
        code: &Code,
        pattern: u32,
        flags: u32,
        cache: u16,
        slot: &mut Value,
    ) -> bool {
        let Value::String(text) = &*slot else {
            return false;
        };
        let intr = &self.intrinsics;
        let intact = unsafe { heap.object_ref(&intr.string_prototype) }.is_some_and(|o| {
            o.string_split_intact_fast(
                heap,
                intr.string_proto_shape,
                intr.string_split_slot,
                intr.string_split_fn,
            )
        }) && unsafe { heap.object_ref(&intr.regexp_prototype) }.is_some_and(|o| {
            o.regexp_split_intact_fast(
                heap,
                intr.regexp_proto_shape,
                intr.regexp_split_slot,
                intr.regexp_split_fn,
            )
        }) && unsafe { heap.object_ref(&intr.array_prototype) }.is_some_and(|o| {
            o.array_pop_intact_fast(
                heap,
                intr.array_proto_shape,
                intr.array_pop_slot,
                intr.array_pop_fn,
            )
        });
        if !intact {
            return false;
        }
        let Some(cell) = code.split_regex_cache.get(cache as usize) else {
            return false;
        };
        let split_kind = *cell.get_or_init(|| {
            let pat = code.names.get(pattern as usize)?;
            let flg = code.names.get(flags as usize)?;
            let parsed = super::pattern::Flags::parse(flg).ok()?;
            let regex = super::pattern::Regex::new(pat, parsed).ok()?;
            regex.ascii_split().map(|(kind, _)| kind)
        });
        let Some(kind) = split_kind else {
            return false;
        };
        // UTF-8 continuation bytes are >= 0x80 so ASCII delimiter bytes never split a character
        let bytes = text.as_bytes();
        let mut i = bytes.len();
        let last_cut = match kind {
            super::pattern::AsciiSplit::One(b0) => {
                let mut found = None;
                while i > 0 {
                    i -= 1;
                    if unsafe { *bytes.get_unchecked(i) } == b0 {
                        found = Some(i);
                        break;
                    }
                }
                found
            }
            super::pattern::AsciiSplit::Two(b0, b1) => {
                let mut found = None;
                while i > 0 {
                    i -= 1;
                    let b = unsafe { *bytes.get_unchecked(i) };
                    if b == b0 || b == b1 {
                        found = Some(i);
                        break;
                    }
                }
                found
            }
            super::pattern::AsciiSplit::Mask(mask) => {
                let mut found = None;
                while i > 0 {
                    i -= 1;
                    let b = unsafe { *bytes.get_unchecked(i) };
                    if b < 128 && ((mask >> b) & 1) == 1 {
                        found = Some(i);
                        break;
                    }
                }
                found
            }
        };
        if let Some(pos) = last_cut {
            let slice = &text[pos + 1..];
            let tail = if text.is_ascii_fast() {
                JsStr::new_ascii(slice)
            } else {
                JsStr::new(slice)
            };
            let old = std::mem::replace(slot, Value::String(tail));
            old.fast_drop();
        }
        true
    }

    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "windows", target_os = "linux")
    ))]
    #[inline]
    pub(super) fn jit_make_closure_from(
        &mut self,
        heap: &super::heap::Heap,
        child: Rc<Code>,
        scope: Option<ScopeRef>,
        home: Option<ObjectHandle>,
        lexical_this: Option<Value>,
    ) -> Value {
        if !child.is_generator
            && !child.is_async
            && matches!(child.kind, FunctionKind::Arrow | FunctionKind::Method)
            && child.function_template.get().is_some()
        {
            let code = Rc::clone(&child);
            let closure = Closure::from_parts(child, scope, home, lexical_this);
            let template = code.function_template.get().expect("checked");
            let handle = heap.alloc_object_fast(JsObject::from_template(
                template,
                Some(self.intrinsics.function_prototype.clone()),
                ObjectClass::Function(closure),
            ));
            self.tag_object_realm(&handle);
            return Value::Object(handle);
        }
        let closure = Closure::from_parts(child, scope, home, lexical_this);
        self.function_object_in(heap, closure)
    }

    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "windows", target_os = "linux")
    ))]
    #[inline]
    pub(super) fn jit_make_closure(
        &mut self,
        heap: &super::heap::Heap,
        top: usize,
        index: u32,
    ) -> Value {
        let frame = unsafe { self.frames.get_unchecked_mut(top) };
        let child = unsafe { frame.code.children.get_unchecked(index as usize).clone() };
        let scope = if child.captures_nothing {
            None
        } else {
            frame.mark_scopes_escaped();
            frame.scope.clone()
        };
        let home = if child.kind == FunctionKind::Arrow && child.uses_home {
            frame.closure.as_ref().and_then(|closure| closure.home())
        } else {
            None
        };
        let lexical_this = child.uses_lexical_this.then(|| frame.this.clone());
        self.jit_make_closure_from(heap, child, scope, home, lexical_this)
    }

    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "windows", target_os = "linux")
    ))]
    #[inline]
    pub(super) fn jit_get_global_fast(&self, key: &str) -> Option<Value> {
        if self.active_realm != 0 {
            return self.frame_global_fast(key);
        }
        let global = self.global.borrow();
        if !global.lexicals.is_empty() && global.lexicals.contains(key) {
            let value = global
                .values
                .get(&super::operations::global_lexical_key(key))?
                .resolve();
            return (!matches!(value, Value::Uninitialized)).then_some(value);
        }
        let value = match global.values.get(key) {
            Some(value) => value,
            None => match &global.accessors.get(key)?.slot {
                Slot::Data(value) => value,
                Slot::Accessor(_) => return None,
            },
        };
        if matches!(value, Value::Uninitialized) {
            return None;
        }
        Some(value.resolve())
    }

    // a plain global of the frame whose code runs, found on its global object or what that
    // inherits from
    fn frame_global_fast(&self, key: &str) -> Option<Value> {
        let global = self.global.borrow();
        if !global.lexicals.is_empty() && global.lexicals.contains(key) {
            return (global
                .values
                .get(&super::operations::global_lexical_key(key)))
            .filter(|value| !matches!(value, Value::Uninitialized))
            .map(Value::resolve);
        }
        let heap = unsafe { &*super::heap::heap_ptr(self.heap_id) };
        let (holder, index) = self.frame_global_holder(heap, key)?;
        // safety: nothing here writes to the heap
        unsafe { heap.object_ref(&holder) }?.plain_slot(index)
    }

    fn frame_global_holder(
        &self,
        heap: &super::heap::Heap,
        key: &str,
    ) -> Option<(ObjectHandle, usize)> {
        let mut holder = &self.active_extra_realm()?.global_object;
        loop {
            // safety: nothing here writes to the heap
            let object = unsafe { heap.object_ref(holder) }?;
            if (object.jit_flags & super::object::JIT_FLAG_PROXY) != 0 {
                return None;
            }
            if let Some(index) = object.slot_position(key) {
                return Some((holder.clone(), index));
            }
            holder = object.own_prototype()?;
        }
    }

    // where a plain global of the running frame is held, for as long as nothing on the way
    // there changes
    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "windows", target_os = "linux")
    ))]
    pub(super) fn jit_frame_global(
        &self,
        heap: &super::heap::Heap,
        key: &str,
    ) -> Option<HeldGlobal> {
        if self.global.borrow().lexicals.contains(key) {
            return None;
        }
        let (holder, index) = self.frame_global_holder(heap, key)?;
        let global = self.active_extra_realm()?.global_object.clone();
        let epoch = JsObject::watch_way(heap, &global, &holder)?;
        Some(HeldGlobal {
            version: self.global.version(),
            epoch,
            global,
            holder,
            index,
        })
    }

    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "windows", target_os = "linux")
    ))]
    #[inline]
    pub(super) fn jit_read_held(
        &self,
        heap: &super::heap::Heap,
        held: &HeldGlobal,
    ) -> Option<Value> {
        if held.epoch != super::object::chain_epoch()
            || held.version != self.global.version()
            || held.global != self.active_extra_realm()?.global_object
        {
            return None;
        }
        // safety: nothing here writes to the heap
        unsafe { heap.object_ref(&held.holder) }?.plain_slot(held.index)
    }

    // writes a plain global of the running frame where it is held, and says whether it could
    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "windows", target_os = "linux")
    ))]
    pub(super) fn jit_write_held(
        &self,
        heap: &super::heap::Heap,
        held: &HeldGlobal,
        value: &Value,
    ) -> bool {
        held.epoch == super::object::chain_epoch()
            && held.version == self.global.version()
            && held.holder == held.global
            && self
                .active_extra_realm()
                .is_some_and(|realm| realm.global_object == held.global)
            // safety: no other reference to the object is held here
            && unsafe { heap.object_mut(&held.holder) }
                .and_then(|object| object.plain_write_slot(held.index))
                .is_some_and(|slot| {
                    *slot = value.clone();
                    true
                })
    }

    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "windows", target_os = "linux")
    ))]
    #[inline]
    pub(super) fn jit_typeof(&self, value: &Value) -> Value {
        Value::String(type_name(self.type_of(value)))
    }

    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "windows", target_os = "linux")
    ))]
    #[inline]
    pub(super) fn jit_args_iter(&mut self, slot: &mut Value) {
        let Value::Array(array) = slot.clone() else {
            unreachable!("arguments arrive as an array");
        };
        let iter_slot = self.vm_iters.len() as u32;
        self.vm_iters.push(VmIter(array, 0));
        *slot = Value::ArrayIter(iter_slot);
    }

    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "windows", target_os = "linux")
    ))]
    #[inline]
    pub(super) fn jit_get_iter_fast(&mut self, heap: &super::heap::Heap, slot: &mut Value) -> bool {
        let Value::Array(array) = slot else {
            return false;
        };
        let plain =
            unsafe { heap.array_ref(array) }.is_some_and(|a| a.is_plain_in(self.active_realm));
        let proto_ok = plain
            && unsafe { heap.object_ref(&self.intrinsics.array_prototype) }
                .is_some_and(|p| p.array_iterator_intact(&self.intrinsics.array_values));
        if !proto_ok {
            return false;
        }
        let array = array.clone();
        let iter_slot = self.vm_iters.len() as u32;
        self.vm_iters.push(VmIter(array, 0));
        *slot = Value::ArrayIter(iter_slot);
        true
    }

    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "windows", target_os = "linux")
    ))]
    #[inline]
    pub(super) fn jit_iter_close_array(&mut self, iter_slot: u32) {
        let slot = iter_slot as usize;
        if slot < self.vm_iters.len() {
            self.vm_iters.truncate(slot);
        }
    }

    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "windows", target_os = "linux")
    ))]
    #[inline]
    pub(super) fn jit_iter_rest_fast(
        &mut self,
        heap: &super::heap::Heap,
        slot: &Value,
    ) -> Option<Value> {
        let Value::ArrayIter(iter_slot) = slot else {
            return None;
        };
        let VmIter(array, index) = unsafe { self.vm_iters.get_unchecked_mut(*iter_slot as usize) };
        let rest = if *index == u32::MAX {
            Vec::new()
        } else {
            let data = unsafe { heap.array_ref(array)? };
            let idx = *index as usize;
            *index = u32::MAX;
            if idx < data.values.len() {
                data.values[idx..]
                    .iter()
                    .map(|v| v.clone().filled())
                    .collect()
            } else {
                Vec::new()
            }
        };
        Some(Value::Array(heap.alloc_array_fast(ArrayData::from(rest))))
    }

    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "windows", target_os = "linux")
    ))]
    #[inline]
    pub(super) fn jit_end_finally_normal(&mut self, top: usize) -> bool {
        let pending_base = unsafe { self.frames.get_unchecked(top) }.pending_base as usize;
        let len = self.vm_pending.len();
        if len <= pending_base {
            return true;
        }
        if matches!(
            unsafe { self.vm_pending.get_unchecked(len - 1) },
            Pending::Normal
        ) {
            self.vm_pending.pop();
            return true;
        }
        false
    }

    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "windows", target_os = "linux")
    ))]
    #[inline]
    pub(super) fn jit_push_scope(
        &mut self,
        heap: &super::heap::Heap,
        top: usize,
        block: u32,
        is_var: bool,
    ) -> (*mut Value, usize) {
        let frame = unsafe { self.frames.get_unchecked_mut(top) };
        let layout = unsafe { frame.code.blocks.get_unchecked(block as usize).clone() };
        let parent = frame.scope.clone();
        let grows = layout.grows;
        let slots = heap.alloc_scope_slots(layout.names.len(), !is_var);
        let scope = heap.alloc_scope_fast(Scope {
            slots,
            parent,
            layout,
            extra: Grown::default(),
        });
        let cached = if grows {
            (std::ptr::null_mut(), 0)
        } else if let Some(s) = unsafe { heap.scope_at_mut(&scope, 0) } {
            (s.slots.as_mut_ptr(), s.slots.len())
        } else {
            (std::ptr::null_mut(), 0)
        };
        frame.scope = Some(scope);
        frame.scopes += 1;
        cached
    }

    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "windows", target_os = "linux")
    ))]
    #[inline]
    pub(super) fn jit_pop_scope(&mut self, heap: &super::heap::Heap, top: usize) {
        let frame = unsafe { self.frames.get_unchecked_mut(top) };
        if frame.scopes > 0 {
            let depth = frame.scopes;
            let popped = frame.scope.take();
            let parent = popped.as_ref().and_then(|scope| {
                unsafe { heap.scope_at_ref(scope, 0) }
                    .map(|s| s.parent.clone())
                    .unwrap_or_else(|| scope.borrow().parent.clone())
            });
            if depth >= frame.escaped_scopes
                && let Some(scope) = popped
            {
                heap.free_scope_fast(scope);
            }
            frame.scope = parent;
            frame.scopes -= 1;
            if frame.escaped_scopes > frame.scopes + 1 {
                frame.escaped_scopes = frame.scopes + 1;
            }
        }
    }

    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "windows", target_os = "linux")
    ))]
    #[inline]
    pub(super) fn jit_clone_scope(
        &mut self,
        heap: &super::heap::Heap,
        top: usize,
    ) -> (*mut Value, usize) {
        let frame = unsafe { self.frames.get_unchecked_mut(top) };
        let depth = frame.scopes;
        let current = frame.scope.take().expect("a scope to copy");
        let cloned = if let Some(scope) = unsafe { heap.scope_at_ref(&current, 0) } {
            Scope {
                slots: heap.clone_scope_slots(&scope.slots),
                parent: scope.parent.clone(),
                layout: scope.layout.clone(),
                extra: scope.extra.clone(),
            }
        } else {
            let scope = current.borrow();
            Scope {
                slots: heap.clone_scope_slots(&scope.slots),
                parent: scope.parent.clone(),
                layout: scope.layout.clone(),
                extra: scope.extra.clone(),
            }
        };
        let grows = cloned.layout.grows;
        if depth > 0 && depth >= frame.escaped_scopes {
            heap.free_scope_fast(current);
        }
        if frame.escaped_scopes > depth {
            frame.escaped_scopes = depth;
        }
        let next = heap.alloc_scope_fast(cloned);
        let cached = if grows {
            (std::ptr::null_mut(), 0)
        } else if let Some(s) = unsafe { heap.scope_at_mut(&next, 0) } {
            (s.slots.as_mut_ptr(), s.slots.len())
        } else {
            (std::ptr::null_mut(), 0)
        };
        frame.scope = Some(next);
        cached
    }

    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "windows", target_os = "linux")
    ))]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn jit_get_prop_ic_or_slow(
        &mut self,
        heap: &super::heap::Heap,
        top: usize,
        op_pc: usize,
        next_pc: usize,
        name: u32,
        ic: u32,
        cache: &super::object::PropIc,
        mode: u32,
        safepoint_at: &mut u64,
        sampling: bool,
    ) -> Result<(), ScriptError> {
        use super::object::IcGetHit;
        let op = unsafe { *self.frames.get_unchecked(top).code.ops.get_unchecked(op_pc) };
        let is_method = matches!(mode, 2 | 4);
        let recv_opt = match op {
            Op::GetProp { .. } => None,
            Op::GetRegProp { reg, .. } | Op::GetRegMethod { reg, .. } => {
                let reg_base = unsafe { self.frames.get_unchecked(top) }.reg_base;
                let value = unsafe { self.vm_stack.get_unchecked(reg_base + reg as usize) };
                if matches!(value, Value::Uninitialized) {
                    unsafe { self.frames.get_unchecked_mut(top) }.pc = next_pc;
                    let key = self.frames[top].code.layout.names[reg as usize].clone();
                    return Err(
                        self.reference_error(format!("cannot access {key} before initialization"))
                    );
                }
                Some(value.clone())
            }
            Op::GetLocalProp { depth, index, .. } | Op::GetLocalMethod { depth, index, .. } => {
                let fast = unsafe {
                    self.frames
                        .get_unchecked(top)
                        .scope
                        .as_ref()
                        .and_then(|start| heap.scope_at_ref(start, depth))
                        .and_then(|scope| match scope.slots.get(index as usize) {
                            Some(Value::Binding(cell) | Value::ConstBinding(cell)) => {
                                let inner = cell.borrow();
                                (!matches!(*inner, Value::Uninitialized)).then(|| inner.clone())
                            }
                            Some(Value::Uninitialized) | None => None,
                            Some(v) => Some(v.clone()),
                        })
                };
                match fast {
                    Some(v) => Some(v),
                    None => {
                        unsafe { self.frames.get_unchecked_mut(top) }.pc = next_pc;
                        let key = self.local_layout_name(top, depth, index);
                        Some(self.read_local_named(top, depth, index, &key)?)
                    }
                }
            }
            _ => unreachable!(),
        };
        let hit = match &recv_opt {
            Some(recv) => self.ic_get_value(heap, recv, cache),
            None => self
                .vm_stack
                .last()
                .and_then(|recv| self.ic_get_value(heap, recv, cache)),
        };
        match hit {
            Some(IcGetHit::Value(value)) => {
                if let Some(recv) = recv_opt {
                    if is_method {
                        self.vm_stack.push(recv);
                    } else {
                        recv.fast_drop();
                    }
                    self.vm_stack.push(value);
                } else {
                    let len = self.vm_stack.len();
                    let old = std::mem::replace(
                        unsafe { self.vm_stack.get_unchecked_mut(len - 1) },
                        value,
                    );
                    old.fast_drop();
                }
                Ok(())
            }
            Some(IcGetHit::Missing) => {
                if let Some(recv) = recv_opt {
                    if is_method {
                        self.vm_stack.push(recv);
                    } else {
                        recv.fast_drop();
                    }
                    self.vm_stack.push(Value::Undefined);
                } else {
                    let len = self.vm_stack.len();
                    let old = std::mem::replace(
                        unsafe { self.vm_stack.get_unchecked_mut(len - 1) },
                        Value::Undefined,
                    );
                    old.fast_drop();
                }
                Ok(())
            }
            Some(IcGetHit::Getter(getter)) => {
                if let Some(recv) = recv_opt {
                    if is_method {
                        let recv2 = recv.clone();
                        self.vm_stack.push(recv);
                        self.vm_stack.push(recv2);
                    } else {
                        self.vm_stack.push(recv);
                    }
                }
                self.vm_stack.push(getter);
                self.steps += 1;
                if self.steps >= *safepoint_at {
                    *safepoint_at = self.hit_safepoint(sampling)?;
                }
                unsafe { self.frames.get_unchecked_mut(top) }.pc = next_pc;
                let _ = self.call_ic_getter(heap)?;
                Ok(())
            }
            None => {
                if let Some(recv) = recv_opt {
                    if is_method {
                        let recv2 = recv.clone();
                        self.vm_stack.push(recv);
                        self.vm_stack.push(recv2);
                    } else {
                        self.vm_stack.push(recv);
                    }
                }
                unsafe { self.frames.get_unchecked_mut(top) }.pc = next_pc;
                let _ = self.get_prop_slow(name, ic)?;
                Ok(())
            }
        }
    }

    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "windows", target_os = "linux")
    ))]
    pub(super) fn jit_set_prop_ic_or_slow(
        &mut self,
        heap: &super::heap::Heap,
        name: u32,
        ic: u32,
        cache: &super::object::PropIc,
        pop: bool,
    ) -> Result<(), ScriptError> {
        if pop {
            let value = pop_fast(&mut self.vm_stack);
            let object = pop_fast(&mut self.vm_stack);
            let missed = match &object {
                Value::Object(handle) => match unsafe { heap.object_mut(handle) } {
                    Some(target) => target.ic_set_fast(heap, cache, value),
                    None => Err(value),
                },
                _ => Err(value),
            };
            if let Err(value) = missed {
                self.set_prop_slow_with(object, value, name, ic, false)?;
            } else {
                object.fast_drop();
            }
        } else {
            let len = self.vm_stack.len();
            let hit = len >= 2
                && match unsafe { self.vm_stack.get_unchecked(len - 2) } {
                    Value::Object(handle) => {
                        let value = unsafe { self.vm_stack.get_unchecked(len - 1).clone() };
                        unsafe { heap.object_mut(handle) }
                            .is_some_and(|target| target.ic_set_fast(heap, cache, value).is_ok())
                    }
                    _ => false,
                };
            if hit {
                let value = pop_fast(&mut self.vm_stack);
                let old =
                    std::mem::replace(unsafe { self.vm_stack.get_unchecked_mut(len - 2) }, value);
                old.fast_drop();
            } else {
                self.set_prop_slow(name, ic)?;
            }
        }
        Ok(())
    }

    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "windows", target_os = "linux")
    ))]
    #[allow(clippy::too_many_arguments)]
    #[cfg_attr(debug_assertions, inline(never))]
    pub(super) fn jit_exec_op(
        &mut self,
        heap: &super::heap::Heap,
        op: Op,
        op_pc: usize,
        next_pc: usize,
        frame_floor: usize,
        safepoint_at: &mut u64,
        sampling: bool,
    ) -> Result<Option<RunResult>, ScriptError> {
        let top = self.frames.len() - 1;
        let reg_base = unsafe { self.frames.get_unchecked(top) }.reg_base;
        let code_ptr: *const Code = Rc::as_ptr(&unsafe { self.frames.get_unchecked(top) }.code);
        match op {
            Op::UpdateReg { .. }
            | Op::UpdateRegPop { .. }
            | Op::UninitRegs { .. }
            | Op::GetLocal { .. }
            | Op::SetLocal { .. }
            | Op::SetLocalPop { .. }
            | Op::InitLocal { .. }
            | Op::UpdateLocal { .. }
            | Op::UpdateLocalPop { .. }
            | Op::GetLocalProp { .. }
            | Op::GetLocalMethod { .. }
            | Op::GetGlobal(_)
            | Op::This
            | Op::PushScope(_)
            | Op::PushVarScope(_)
            | Op::PopScope
            | Op::CloneScope
            | Op::Uninitialize { .. } => {
                self.jit_exec_local_scope_op(
                    heap,
                    top,
                    reg_base,
                    code_ptr,
                    op,
                    op_pc,
                    next_pc,
                    safepoint_at,
                    sampling,
                )?;
                Ok(None)
            }
            Op::TypeOf
            | Op::ToPropertyKey
            | Op::ToIndexKey
            | Op::Negate
            | Op::Plus
            | Op::Increment
            | Op::Decrement
            | Op::Binary(_)
            | Op::BinaryRegs { .. }
            | Op::JumpIfNotCompare { .. }
            | Op::JumpIfNotCompareRegs { .. } => {
                self.jit_exec_expr_op(top, reg_base, op, op_pc, safepoint_at, sampling)?;
                Ok(None)
            }
            Op::NewObject
            | Op::MakeObject(_)
            | Op::NewArray
            | Op::MakeArray(_)
            | Op::ArrayPush
            | Op::DefineField(_)
            | Op::Closure(_)
            | Op::GetIndex
            | Op::GetRegIndex { .. }
            | Op::SetIndex
            | Op::SetIndexPop => {
                self.jit_exec_object_index_op(heap, top, reg_base, code_ptr, op)?;
                Ok(None)
            }
            Op::ArgumentsIterator
            | Op::GetIterator(_)
            | Op::IterValue
            | Op::IterStep(_)
            | Op::IterRest
            | Op::IterClose
            | Op::JumpIfNullishChain(_)
            | Op::EndFinally
            | Op::Exit { .. } => self.jit_exec_iter_control_op(
                heap,
                top,
                code_ptr,
                op,
                op_pc,
                frame_floor,
                safepoint_at,
                sampling,
            ),
            other => self.step_op(other, frame_floor),
        }
    }

    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "windows", target_os = "linux")
    ))]
    #[allow(clippy::too_many_arguments)]
    #[cfg_attr(debug_assertions, inline(never))]
    fn jit_exec_local_scope_op(
        &mut self,
        heap: &super::heap::Heap,
        top: usize,
        reg_base: usize,
        code_ptr: *const Code,
        op: Op,
        op_pc: usize,
        next_pc: usize,
        safepoint_at: &mut u64,
        sampling: bool,
    ) -> Result<(), ScriptError> {
        match op {
            Op::UpdateReg {
                reg,
                name,
                increment,
                prefix,
            } => {
                self.update_reg_slow(top, reg, name, increment, prefix)?;
            }
            Op::UpdateRegPop { reg, increment } => {
                let name = unsafe { (&*code_ptr).layout.names[reg as usize].clone() };
                self.update_reg_slow_named(top, reg, &name, increment, false)?;
                pop_fast(&mut self.vm_stack).fast_drop();
            }
            Op::UninitRegs { index, count } => {
                let start = reg_base + index as usize;
                let end = start + count as usize;
                for slot in &mut self.vm_stack[start..end] {
                    let old = std::mem::replace(slot, Value::Uninitialized);
                    old.fast_drop();
                }
            }
            Op::GetLocal { depth, index, name } => {
                let fast = unsafe {
                    self.frames
                        .get_unchecked(top)
                        .scope
                        .as_ref()
                        .and_then(|start| heap.scope_at_ref(start, depth))
                        .and_then(|scope| match scope.slots.get(index as usize) {
                            Some(Value::Binding(cell) | Value::ConstBinding(cell)) => {
                                let inner = cell.borrow();
                                (!matches!(*inner, Value::Uninitialized)).then(|| inner.clone())
                            }
                            Some(Value::Uninitialized) | None => None,
                            Some(v) => Some(v.clone()),
                        })
                };
                let value = match fast {
                    Some(v) => v,
                    None => self.read_local(top, depth, index, name)?,
                };
                self.vm_stack.push(value);
            }
            Op::SetLocal { depth, index, name } => {
                let value = self.vm_stack.last().cloned().unwrap_or(Value::Undefined);
                let written = unsafe {
                    self.frames
                        .get_unchecked(top)
                        .scope
                        .as_ref()
                        .and_then(|start| heap.scope_at_mut(start, depth))
                        .and_then(|scope| match scope.slots.get_mut(index as usize) {
                            Some(
                                Value::Binding(_) | Value::ConstBinding(_) | Value::Uninitialized,
                            )
                            | None => None,
                            Some(slot) => Some(slot),
                        })
                };
                if let Some(slot) = written {
                    let old = std::mem::replace(slot, value);
                    old.fast_drop();
                } else {
                    self.write_local(top, depth, index, name, value)?;
                }
            }
            Op::SetLocalPop { depth, index } => {
                let value = pop_fast(&mut self.vm_stack);
                let written = unsafe {
                    self.frames
                        .get_unchecked(top)
                        .scope
                        .as_ref()
                        .and_then(|start| heap.scope_at_mut(start, depth))
                        .and_then(|scope| match scope.slots.get_mut(index as usize) {
                            Some(
                                Value::Binding(_) | Value::ConstBinding(_) | Value::Uninitialized,
                            )
                            | None => None,
                            Some(slot) => Some(slot),
                        })
                };
                if let Some(slot) = written {
                    let old = std::mem::replace(slot, value);
                    old.fast_drop();
                } else {
                    let name = self.local_layout_name(top, depth, index);
                    self.write_local_named(top, depth, index, &name, value)?;
                }
            }
            Op::InitLocal { depth, index } => {
                let value = pop_fast(&mut self.vm_stack);
                if let Some(scope) = unsafe {
                    self.frames
                        .get_unchecked(top)
                        .scope
                        .as_ref()
                        .and_then(|start| heap.scope_at_mut(start, depth))
                } {
                    match &scope.slots[index as usize] {
                        Value::Binding(cell) | Value::ConstBinding(cell) => {
                            let old = std::mem::replace(&mut *cell.borrow_mut(), value);
                            old.fast_drop();
                        }
                        _ => {
                            let old = std::mem::replace(&mut scope.slots[index as usize], value);
                            old.fast_drop();
                        }
                    }
                } else {
                    let scope_ref = Self::scope_at(&self.frames[top], depth);
                    let mut scope = scope_ref.borrow_mut();
                    match &scope.slots[index as usize] {
                        Value::Binding(cell) | Value::ConstBinding(cell) => {
                            let old = std::mem::replace(&mut *cell.borrow_mut(), value);
                            old.fast_drop();
                        }
                        _ => {
                            let old = std::mem::replace(&mut scope.slots[index as usize], value);
                            old.fast_drop();
                        }
                    }
                }
            }
            Op::UpdateLocal {
                depth,
                index,
                name,
                increment,
                prefix,
            } => {
                let fast = unsafe {
                    self.frames
                        .get_unchecked(top)
                        .scope
                        .as_ref()
                        .and_then(|start| heap.scope_at_mut(start, depth))
                        .and_then(|scope| {
                            let Value::Number(slot) = scope.slots.get_mut(index as usize)? else {
                                return None;
                            };
                            let old = *slot;
                            let new = if increment { old + 1.0 } else { old - 1.0 };
                            *slot = new;
                            Some(Value::Number(if prefix { new } else { old }))
                        })
                };
                match fast {
                    Some(v) => self.vm_stack.push(v),
                    None => self.update_local_slow(top, depth, index, name, increment, prefix)?,
                }
            }
            Op::UpdateLocalPop {
                depth,
                index,
                increment,
            } => {
                let fast = unsafe {
                    self.frames
                        .get_unchecked(top)
                        .scope
                        .as_ref()
                        .and_then(|start| heap.scope_at_mut(start, depth))
                        .is_some_and(|scope| {
                            if let Some(Value::Number(slot)) = scope.slots.get_mut(index as usize) {
                                *slot = if increment { *slot + 1.0 } else { *slot - 1.0 };
                                true
                            } else {
                                false
                            }
                        })
                };
                if !fast {
                    let name = self.local_layout_name(top, depth, index);
                    self.update_local_slow_named(top, depth, index, &name, increment, false)?;
                    pop_fast(&mut self.vm_stack).fast_drop();
                }
            }
            Op::GetLocalProp { name, ic, .. } => {
                let cache = unsafe { (&*code_ptr).ics.get_unchecked(ic as usize) };
                self.jit_get_prop_ic_or_slow(
                    heap,
                    top,
                    op_pc,
                    next_pc,
                    name,
                    ic,
                    cache,
                    3,
                    safepoint_at,
                    sampling,
                )?;
            }
            Op::GetLocalMethod { name, ic, .. } => {
                let cache = unsafe { (&*code_ptr).ics.get_unchecked(ic as usize) };
                self.jit_get_prop_ic_or_slow(
                    heap,
                    top,
                    op_pc,
                    next_pc,
                    name,
                    ic,
                    cache,
                    4,
                    safepoint_at,
                    sampling,
                )?;
            }
            Op::GetGlobal(name) => {
                let key: &str = unsafe { (&*code_ptr).names.get_unchecked(name as usize) };
                let fast = {
                    let global = self.global.borrow();
                    if global.lexicals.is_empty() || !global.lexicals.contains(key) {
                        if let Some(value) = global.values.get(key) {
                            (!matches!(value, Value::Uninitialized)).then(|| value.resolve())
                        } else if let Some(prop) = global.accessors.get(key) {
                            match &prop.slot {
                                Slot::Data(value) => Some(value.resolve()),
                                Slot::Accessor(_) => None,
                            }
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                };
                let value = match fast {
                    Some(v) => v,
                    None => {
                        let key = unsafe { (&*code_ptr).names[name as usize].clone() };
                        self.get_global(&key)?
                    }
                };
                self.vm_stack.push(value);
            }
            Op::This => {
                let frame = unsafe { self.frames.get_unchecked(top) };
                if matches!(frame.this, Value::Uninitialized) {
                    return Err(
                        self.reference_error("must call super constructor before accessing this")
                    );
                }
                let this = frame.this.clone();
                self.vm_stack.push(this);
            }
            Op::PushScope(block) => {
                let layout = unsafe { (&*code_ptr).blocks.get_unchecked(block as usize).clone() };
                let frame = unsafe { self.frames.get_unchecked_mut(top) };
                let parent = frame.scope.clone();
                let slots = heap.alloc_scope_slots(layout.names.len(), true);
                let scope = heap.alloc_scope_fast(Scope {
                    slots,
                    parent,
                    layout,
                    extra: Grown::default(),
                });
                frame.scope = Some(scope);
                frame.scopes += 1;
            }
            Op::PushVarScope(block) => {
                let layout = unsafe { (&*code_ptr).blocks.get_unchecked(block as usize).clone() };
                let frame = unsafe { self.frames.get_unchecked_mut(top) };
                let parent = frame.scope.clone();
                let slots = heap.alloc_scope_slots(layout.names.len(), false);
                let scope = heap.alloc_scope_fast(Scope {
                    slots,
                    parent,
                    layout,
                    extra: Grown::default(),
                });
                frame.scope = Some(scope);
                frame.scopes += 1;
            }
            Op::PopScope => {
                self.jit_pop_scope(heap, top);
            }
            Op::CloneScope => {
                let _ = self.jit_clone_scope(heap, top);
            }
            Op::Uninitialize { index, count } => {
                if let Some(scope_ref) = unsafe { self.frames.get_unchecked(top) }.scope.as_ref() {
                    if let Some(scope) = unsafe { heap.scope_at_mut(scope_ref, 0) } {
                        let end = (index as usize + count as usize).min(scope.slots.len());
                        for slot in &mut scope.slots[index as usize..end] {
                            let old = std::mem::replace(slot, Value::Uninitialized);
                            old.fast_drop();
                        }
                    } else {
                        let mut scope = scope_ref.borrow_mut();
                        let end = (index as usize + count as usize).min(scope.slots.len());
                        for slot in &mut scope.slots[index as usize..end] {
                            let old = std::mem::replace(slot, Value::Uninitialized);
                            old.fast_drop();
                        }
                    }
                }
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "windows", target_os = "linux")
    ))]
    #[cfg_attr(debug_assertions, inline(never))]
    fn jit_exec_expr_op(
        &mut self,
        top: usize,
        reg_base: usize,
        op: Op,
        op_pc: usize,
        safepoint_at: &mut u64,
        sampling: bool,
    ) -> Result<(), ScriptError> {
        match op {
            Op::TypeOf => {
                let value = pop_fast(&mut self.vm_stack);
                let kind = self.type_of(&value);
                value.fast_drop();
                self.vm_stack.push(Value::String(type_name(kind)));
            }
            Op::ToPropertyKey => {
                let value = pop_fast(&mut self.vm_stack);
                let key = self.coerce_key(value)?;
                self.vm_stack.push(Value::String(key.into()));
            }
            Op::ToIndexKey => {
                let len = self.vm_stack.len();
                if len >= 2
                    && matches!(
                        self.vm_stack[len - 2],
                        Value::Undefined | Value::Null | Value::Uninitialized
                    )
                {
                    return Err(self.type_error("cannot read properties of null or undefined"));
                }
                let value = pop_fast(&mut self.vm_stack);
                let key = self.coerce_key(value)?;
                self.vm_stack.push(Value::String(key.into()));
            }
            Op::Negate => {
                let value = pop_fast(&mut self.vm_stack);
                let result = self.negate_numeric(value)?;
                self.vm_stack.push(result);
            }
            Op::Plus => {
                let value = pop_fast(&mut self.vm_stack);
                let number = self.coerce_number(value)?;
                self.vm_stack.push(Value::Number(number));
            }
            Op::Increment | Op::Decrement => {
                let value = pop_fast(&mut self.vm_stack);
                let delta = if matches!(op, Op::Increment) {
                    1.0
                } else {
                    -1.0
                };
                let delta_i = if matches!(op, Op::Increment) { 1 } else { -1 };
                let result = match self.coerce_numeric(value)? {
                    Value::BigInt(v) => {
                        Value::BigInt(Rc::new(v.add(&super::bigint::BigInt::from_i64(delta_i))))
                    }
                    numeric => Value::Number(self.coerce_number(numeric)? + delta),
                };
                self.vm_stack.push(result);
            }
            Op::Binary(operator) => {
                let right = pop_fast(&mut self.vm_stack);
                let left = pop_fast(&mut self.vm_stack);
                let result = self.binary(operator, left, right)?;
                self.vm_stack.push(result);
            }
            Op::BinaryRegs {
                left,
                right,
                op: operator,
            } => {
                let left_ref = unsafe { self.vm_stack.get_unchecked(reg_base + left as usize) };
                if matches!(left_ref, Value::Uninitialized) {
                    return Err(self.tdz_reg_error(top, left));
                }
                let right_ref = unsafe { self.vm_stack.get_unchecked(reg_base + right as usize) };
                if matches!(right_ref, Value::Uninitialized) {
                    return Err(self.tdz_reg_error(top, right));
                }
                let l = left_ref.clone();
                let r = right_ref.clone();
                let result = self.binary(operator, l, r)?;
                self.vm_stack.push(result);
            }
            Op::JumpIfNotCompare {
                op: operator,
                target,
            } => {
                let right = pop_fast(&mut self.vm_stack);
                let left = pop_fast(&mut self.vm_stack);
                let result = self.binary(operator, left, right)?;
                let passed = super::operations::is_truthy(&result);
                result.fast_drop();
                if !passed {
                    let target = target as usize;
                    if target <= op_pc {
                        self.steps += 1;
                        if self.steps >= *safepoint_at {
                            *safepoint_at = self.hit_safepoint(sampling)?;
                        }
                    }
                    unsafe { self.frames.get_unchecked_mut(top) }.pc = target;
                }
            }
            Op::JumpIfNotCompareRegs {
                left,
                right,
                op: operator,
                target,
            } => {
                let left_ref = unsafe { self.vm_stack.get_unchecked(reg_base + left as usize) };
                if matches!(left_ref, Value::Uninitialized) {
                    return Err(self.tdz_reg_error(top, left));
                }
                let right_ref = unsafe { self.vm_stack.get_unchecked(reg_base + right as usize) };
                if matches!(right_ref, Value::Uninitialized) {
                    return Err(self.tdz_reg_error(top, right));
                }
                let l = left_ref.clone();
                let r = right_ref.clone();
                let result = self.binary(operator, l, r)?;
                let passed = super::operations::is_truthy(&result);
                result.fast_drop();
                if !passed {
                    let target = target as usize;
                    if target <= op_pc {
                        self.steps += 1;
                        if self.steps >= *safepoint_at {
                            *safepoint_at = self.hit_safepoint(sampling)?;
                        }
                    }
                    unsafe { self.frames.get_unchecked_mut(top) }.pc = target;
                }
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "windows", target_os = "linux")
    ))]
    #[cfg_attr(debug_assertions, inline(never))]
    fn jit_exec_object_index_op(
        &mut self,
        heap: &super::heap::Heap,
        top: usize,
        reg_base: usize,
        code_ptr: *const Code,
        op: Op,
    ) -> Result<(), ScriptError> {
        match op {
            Op::NewObject
            | Op::MakeObject(_)
            | Op::NewArray
            | Op::MakeArray(_)
            | Op::ArrayPush
            | Op::DefineField(_)
            | Op::Closure(_) => self.jit_exec_object_alloc_op(heap, top, code_ptr, op),
            Op::GetIndex | Op::GetRegIndex { .. } | Op::SetIndex | Op::SetIndexPop => {
                self.jit_exec_index_op(heap, top, reg_base, code_ptr, op)
            }
            _ => unreachable!(),
        }
    }

    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "windows", target_os = "linux")
    ))]
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline(never))]
    fn jit_exec_object_alloc_op(
        &mut self,
        heap: &super::heap::Heap,
        top: usize,
        code_ptr: *const Code,
        op: Op,
    ) -> Result<(), ScriptError> {
        match op {
            Op::NewObject => {
                let object = heap.alloc_object_fast(JsObject::with_prototype(
                    Some(self.intrinsics.object_prototype.clone()),
                    ObjectClass::Ordinary,
                ));
                self.vm_stack.push(Value::Object(object));
            }
            Op::MakeObject(template) => {
                let (keys, cell) =
                    unsafe { (&*code_ptr).object_shapes.get_unchecked(template as usize) };
                let shape = cell
                    .get_or_init(|| {
                        let names: Vec<&str> = keys.iter().map(|name| &**name).collect();
                        super::object::Shape::from_keys(&names)
                    })
                    .clone();
                let count = shape.len();
                let start = self.vm_stack.len() - count;
                let mut slots = Vec::with_capacity(count);
                unsafe {
                    let src = self.vm_stack.as_ptr().add(start);
                    for i in 0..count {
                        slots.push(Slot::Data(std::ptr::read(src.add(i))));
                    }
                    self.vm_stack.set_len(start);
                }
                let object = heap.alloc_object_fast(JsObject::from_shape(
                    shape,
                    slots,
                    Some(self.intrinsics.object_prototype.clone()),
                ));
                self.vm_stack.push(Value::Object(object));
            }
            Op::NewArray => {
                let array = heap.alloc_array_fast(ArrayData::default());
                self.vm_stack.push(Value::Array(array));
            }
            Op::MakeArray(count) => {
                let count = count as usize;
                let values = if count == 0 {
                    Vec::new()
                } else {
                    let start = self.vm_stack.len() - count;
                    self.vm_stack.split_off(start)
                };
                let array = heap.alloc_array_fast(ArrayData::from(values));
                self.vm_stack.push(Value::Array(array));
            }
            Op::ArrayPush => {
                let value = pop_fast(&mut self.vm_stack);
                if let Some(Value::Array(array)) = self.vm_stack.last() {
                    if let Some(data) = unsafe { heap.array_mut(array) } {
                        data.values.push(value);
                    } else {
                        array.borrow_mut().push(value);
                    }
                } else {
                    value.fast_drop();
                }
            }
            Op::DefineField(name) => {
                let value = pop_fast(&mut self.vm_stack);
                if let Some(Value::Object(object)) = self.vm_stack.last() {
                    let key: &str = unsafe { (&*code_ptr).names.get_unchecked(name as usize) };
                    if let Some(target) = unsafe { heap.object_mut(object) } {
                        target.define_key(key, Property::data(value));
                    } else {
                        object.borrow_mut().define_key(key, Property::data(value));
                    }
                } else {
                    value.fast_drop();
                }
            }
            Op::Closure(index) => {
                let child = unsafe { (&*code_ptr).children.get_unchecked(index as usize).clone() };
                let frame = unsafe { self.frames.get_unchecked_mut(top) };
                let scope = if child.captures_nothing {
                    None
                } else {
                    frame.mark_scopes_escaped();
                    frame.scope.clone()
                };
                let home = if child.kind == FunctionKind::Arrow && child.uses_home {
                    frame.closure.as_ref().and_then(|closure| closure.home())
                } else {
                    None
                };
                let lexical_this = child.uses_lexical_this.then(|| frame.this.clone());
                let closure = Closure::from_parts(child, scope, home, lexical_this);
                let function = self.function_object(closure);
                self.vm_stack.push(function);
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "windows", target_os = "linux")
    ))]
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline(never))]
    fn jit_exec_index_op(
        &mut self,
        heap: &super::heap::Heap,
        top: usize,
        reg_base: usize,
        code_ptr: *const Code,
        op: Op,
    ) -> Result<(), ScriptError> {
        match op {
            Op::GetIndex => {
                let len = self.vm_stack.len();
                if len >= 2
                    && let Some(value) = Self::try_fast_get_index(
                        heap,
                        unsafe { self.vm_stack.get_unchecked(len - 2) },
                        unsafe { self.vm_stack.get_unchecked(len - 1) },
                    )
                {
                    let key = pop_fast(&mut self.vm_stack);
                    key.fast_drop();
                    let old = std::mem::replace(
                        unsafe { self.vm_stack.get_unchecked_mut(len - 2) },
                        value,
                    );
                    old.fast_drop();
                } else {
                    let key = pop_fast(&mut self.vm_stack);
                    let object = pop_fast(&mut self.vm_stack);
                    match self.get_index_tail(&object, key)? {
                        super::operations::GetOutcome::Value(v) => self.vm_stack.push(v),
                        super::operations::GetOutcome::Call {
                            callee,
                            this,
                            arguments,
                        } => {
                            let _ = self.call_in_loop(callee, this, arguments)?;
                        }
                    }
                }
            }
            Op::GetRegIndex { array, index } => {
                let arr_ref = unsafe { self.vm_stack.get_unchecked(reg_base + array as usize) };
                if matches!(arr_ref, Value::Uninitialized) {
                    return Err(self.tdz_reg_error(top, array));
                }
                let idx_ref = unsafe { self.vm_stack.get_unchecked(reg_base + index as usize) };
                if matches!(idx_ref, Value::Uninitialized) {
                    return Err(self.tdz_reg_error(top, index));
                }
                if let Some(value) = Self::try_fast_get_index(heap, arr_ref, idx_ref) {
                    self.vm_stack.push(value);
                } else {
                    let object = arr_ref.clone();
                    let key = idx_ref.clone();
                    match self.get_index_tail(&object, key)? {
                        super::operations::GetOutcome::Value(v) => self.vm_stack.push(v),
                        super::operations::GetOutcome::Call {
                            callee,
                            this,
                            arguments,
                        } => {
                            let _ = self.call_in_loop(callee, this, arguments)?;
                        }
                    }
                }
            }
            Op::SetIndex => {
                let len = self.vm_stack.len();
                let hit = len >= 3 && {
                    let value = unsafe { self.vm_stack.get_unchecked(len - 1).clone() };
                    self.try_fast_set_index(
                        heap,
                        unsafe { self.vm_stack.get_unchecked(len - 3) },
                        unsafe { self.vm_stack.get_unchecked(len - 2) },
                        value,
                        self.array_protos_clean(heap),
                    )
                    .is_ok()
                };
                if hit {
                    let value = pop_fast(&mut self.vm_stack);
                    let key = pop_fast(&mut self.vm_stack);
                    key.fast_drop();
                    let old = std::mem::replace(
                        unsafe { self.vm_stack.get_unchecked_mut(len - 3) },
                        value,
                    );
                    old.fast_drop();
                } else {
                    let value = pop_fast(&mut self.vm_stack);
                    let key = pop_fast(&mut self.vm_stack);
                    let object = pop_fast(&mut self.vm_stack);
                    let strict = unsafe { (&*code_ptr).strict };
                    self.set_index(&object, key, value.clone(), strict)?;
                    object.fast_drop();
                    self.vm_stack.push(value);
                }
            }
            Op::SetIndexPop => {
                let value = pop_fast(&mut self.vm_stack);
                let key = pop_fast(&mut self.vm_stack);
                let object = pop_fast(&mut self.vm_stack);
                match self.try_fast_set_index(
                    heap,
                    &object,
                    &key,
                    value,
                    self.array_protos_clean(heap),
                ) {
                    Ok(()) => {
                        key.fast_drop();
                        object.fast_drop();
                    }
                    Err(value) => {
                        let strict = unsafe { (&*code_ptr).strict };
                        self.set_index(&object, key, value, strict)?;
                        object.fast_drop();
                    }
                }
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    #[cfg(all(
        target_arch = "x86_64",
        any(target_os = "windows", target_os = "linux")
    ))]
    #[allow(clippy::too_many_arguments)]
    #[cfg_attr(debug_assertions, inline(never))]
    fn jit_exec_iter_control_op(
        &mut self,
        heap: &super::heap::Heap,
        top: usize,
        code_ptr: *const Code,
        op: Op,
        op_pc: usize,
        frame_floor: usize,
        safepoint_at: &mut u64,
        sampling: bool,
    ) -> Result<Option<RunResult>, ScriptError> {
        match op {
            Op::ArgumentsIterator => {
                let len = self.vm_stack.len();
                let slot = unsafe { self.vm_stack.get_unchecked_mut(len - 1) };
                let Value::Array(array) = slot.clone() else {
                    unreachable!("arguments arrive as an array");
                };
                let iter_slot = self.vm_iters.len() as u32;
                self.vm_iters.push(VmIter(array, 0));
                *slot = Value::ArrayIter(iter_slot);
                Ok(None)
            }
            Op::GetIterator(callsite) => {
                let fast = if let Some(Value::Array(array)) = self.vm_stack.last() {
                    let plain_array = unsafe { heap.array_ref(array) }
                        .is_some_and(|a| a.is_plain_in(self.active_realm));
                    let proto_ok = plain_array
                        && unsafe { heap.object_ref(&self.intrinsics.array_prototype) }
                            .is_some_and(|p| {
                                p.array_iterator_intact(&self.intrinsics.array_values)
                            });
                    proto_ok.then(|| array.clone())
                } else {
                    None
                };
                if let Some(array) = fast {
                    let len = self.vm_stack.len();
                    let iter_slot = self.vm_iters.len() as u32;
                    self.vm_iters.push(VmIter(array, 0));
                    unsafe {
                        *self.vm_stack.get_unchecked_mut(len - 1) = Value::ArrayIter(iter_slot);
                    }
                } else {
                    let value = pop_fast(&mut self.vm_stack);
                    self.iterable_callsite = callsite.map(|index| {
                        Callsite::Source(unsafe {
                            (&*code_ptr).names.get_unchecked(index as usize).clone()
                        })
                    });
                    let iterator = self.get_iterator(value);
                    self.iterable_callsite = None;
                    self.vm_stack.push(iterator?);
                }
                Ok(None)
            }
            Op::IterValue => {
                let len = self.vm_stack.len();
                let fast = if len > 0
                    && let Value::ArrayIter(iter_slot) =
                        unsafe { self.vm_stack.get_unchecked(len - 1) }
                {
                    let VmIter(array, index) =
                        unsafe { self.vm_iters.get_unchecked_mut(*iter_slot as usize) };
                    if *index == u32::MAX {
                        Some(Value::Undefined)
                    } else if let Some(data) = unsafe { heap.array_ref(array) } {
                        let idx = *index as usize;
                        if let Some(val) = data.values.get(idx) {
                            *index = (idx + 1) as u32;
                            Some(val.clone().filled())
                        } else {
                            *index = u32::MAX;
                            Some(Value::Undefined)
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };
                let value = match fast {
                    Some(v) => v,
                    None => {
                        let iterator = self.vm_stack.last().cloned().unwrap_or(Value::Undefined);
                        self.iterator_step(&iterator)?.unwrap_or(Value::Undefined)
                    }
                };
                self.vm_stack.push(value);
                Ok(None)
            }
            Op::IterStep(target) => {
                let len = self.vm_stack.len();
                let fast = if len > 0
                    && let Value::ArrayIter(iter_slot) =
                        unsafe { self.vm_stack.get_unchecked(len - 1) }
                {
                    let VmIter(array, index) =
                        unsafe { self.vm_iters.get_unchecked_mut(*iter_slot as usize) };
                    if *index == u32::MAX {
                        Some(None)
                    } else if let Some(data) = unsafe { heap.array_ref(array) } {
                        let idx = *index as usize;
                        if let Some(val) = data.values.get(idx) {
                            *index = (idx + 1) as u32;
                            Some(Some(val.clone().filled()))
                        } else {
                            *index = u32::MAX;
                            Some(None)
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };
                match fast {
                    Some(Some(v)) => self.vm_stack.push(v),
                    Some(None) => {
                        let target = target as usize;
                        if target <= op_pc {
                            self.steps += 1;
                            if self.steps >= *safepoint_at {
                                *safepoint_at = self.hit_safepoint(sampling)?;
                            }
                        }
                        unsafe { self.frames.get_unchecked_mut(top) }.pc = target;
                    }
                    None => {
                        let iterator = self.vm_stack.last().cloned().unwrap_or(Value::Undefined);
                        match self.iterator_step(&iterator)? {
                            Some(v) => self.vm_stack.push(v),
                            None => {
                                unsafe { self.frames.get_unchecked_mut(top) }.pc = target as usize
                            }
                        }
                    }
                }
                Ok(None)
            }
            Op::IterRest => {
                let len = self.vm_stack.len();
                let fast = if len > 0
                    && let Value::ArrayIter(iter_slot) =
                        unsafe { self.vm_stack.get_unchecked(len - 1) }
                {
                    let VmIter(array, index) =
                        unsafe { self.vm_iters.get_unchecked_mut(*iter_slot as usize) };
                    if *index == u32::MAX {
                        Some(Vec::new())
                    } else if let Some(data) = unsafe { heap.array_ref(array) } {
                        let idx = *index as usize;
                        *index = u32::MAX;
                        if idx < data.values.len() {
                            Some(
                                data.values[idx..]
                                    .iter()
                                    .map(|v| v.clone().filled())
                                    .collect(),
                            )
                        } else {
                            Some(Vec::new())
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some(rest) = fast {
                    let array = heap.alloc_array_fast(ArrayData::from(rest));
                    self.vm_stack.push(Value::Array(array));
                } else {
                    let iterator = self.vm_stack.last().cloned().unwrap_or(Value::Undefined);
                    let mut rest = Vec::new();
                    while let Some(v) = self.iterator_step(&iterator)? {
                        rest.push(v);
                    }
                    self.vm_stack.push(Self::new_array(rest));
                }
                Ok(None)
            }
            Op::IterClose => {
                let value = pop_fast(&mut self.vm_stack);
                if let Value::ArrayIter(iter_slot) = value {
                    let slot = iter_slot as usize;
                    if slot < self.vm_iters.len() {
                        self.vm_iters.truncate(slot);
                    }
                } else {
                    self.iterator_close(&value)?;
                    value.fast_drop();
                }
                Ok(None)
            }
            Op::JumpIfNullishChain(target) => {
                if matches!(
                    self.vm_stack.last(),
                    Some(Value::Undefined | Value::Null) | None
                ) {
                    let frame = unsafe { self.frames.get_unchecked(top) };
                    let stack_base = frame.stack_base;
                    let chain_base = frame.chain_base as usize;
                    let mark = if self.vm_chains.len() > chain_base {
                        stack_base + self.vm_chains.pop().expect("checked above")
                    } else {
                        self.vm_stack.len()
                    };
                    truncate_stack(&mut self.vm_stack, mark);
                    self.vm_stack.push(Value::Undefined);
                    unsafe { self.frames.get_unchecked_mut(top) }.pc = target as usize;
                }
                Ok(None)
            }
            Op::EndFinally => {
                let pending_base = unsafe { self.frames.get_unchecked(top) }.pending_base as usize;
                let pending = if self.vm_pending.len() > pending_base {
                    self.vm_pending.pop().expect("checked above")
                } else {
                    Pending::Normal
                };
                match pending {
                    Pending::Normal => Ok(None),
                    Pending::Throw(value) => Err(self.throw_value(value)),
                    Pending::Return(value) => self.do_return(frame_floor, value),
                    Pending::Jump {
                        target,
                        handlers,
                        scopes,
                    } => {
                        self.do_exit(target, handlers, scopes);
                        Ok(None)
                    }
                }
            }
            Op::Exit {
                target,
                handlers,
                scopes,
            } => {
                self.do_exit(target, handlers, scopes);
                let target_pc = unsafe { self.frames.get_unchecked(top) }.pc;
                if target_pc <= op_pc {
                    self.steps += 1;
                    if self.steps >= *safepoint_at {
                        *safepoint_at = self.hit_safepoint(sampling)?;
                    }
                }
                Ok(None)
            }
            _ => unreachable!(),
        }
    }

    fn update_reg_slow(
        &mut self,
        top: usize,
        reg: u16,
        name: u32,
        increment: bool,
        prefix: bool,
    ) -> Result<(), ScriptError> {
        let name = self.frames[top].code.names[name as usize].clone();
        self.update_reg_slow_named(top, reg, &name, increment, prefix)
    }

    fn update_reg_slow_named(
        &mut self,
        top: usize,
        reg: u16,
        name: &str,
        increment: bool,
        prefix: bool,
    ) -> Result<(), ScriptError> {
        let slot_index = self.frames[top].reg_base + reg as usize;
        let current = self.vm_stack[slot_index].clone();
        if matches!(current, Value::Uninitialized) {
            return Err(self.reference_error(format!("cannot access {name} before initialization")));
        }
        let delta = if increment { 1 } else { -1 };
        let (old, new) = match current {
            Value::Number(number) => (
                Value::Number(number),
                Value::Number(number + f64::from(delta)),
            ),
            other => match self.coerce_numeric(other)? {
                Value::BigInt(value) => {
                    let stepped = value.add(&super::bigint::BigInt::from_i64(i64::from(delta)));
                    (Value::BigInt(value), Value::BigInt(Rc::new(stepped)))
                }
                numeric => {
                    let number = self.coerce_number(numeric)?;
                    (
                        Value::Number(number),
                        Value::Number(number + f64::from(delta)),
                    )
                }
            },
        };
        let replaced = std::mem::replace(&mut self.vm_stack[slot_index], new.clone());
        replaced.fast_drop();
        self.vm_stack.push(if prefix { new } else { old });
        Ok(())
    }

    fn update_local_slow(
        &mut self,
        top: usize,
        depth: u16,
        index: u16,
        name: u32,
        increment: bool,
        prefix: bool,
    ) -> Result<(), ScriptError> {
        let name = self.frames[top].code.names[name as usize].clone();
        self.update_local_slow_named(top, depth, index, &name, increment, prefix)
    }

    fn update_local_slow_named(
        &mut self,
        top: usize,
        depth: u16,
        index: u16,
        name: &str,
        increment: bool,
        prefix: bool,
    ) -> Result<(), ScriptError> {
        let current = self.read_local_named(top, depth, index, name)?;
        let delta = if increment { 1 } else { -1 };
        let (old, new) = match current {
            Value::Number(number) => (
                Value::Number(number),
                Value::Number(number + f64::from(delta)),
            ),
            other => match self.coerce_numeric(other)? {
                Value::BigInt(value) => {
                    let stepped = value.add(&super::bigint::BigInt::from_i64(i64::from(delta)));
                    (Value::BigInt(value), Value::BigInt(Rc::new(stepped)))
                }
                numeric => {
                    let number = self.coerce_number(numeric)?;
                    (
                        Value::Number(number),
                        Value::Number(number + f64::from(delta)),
                    )
                }
            },
        };
        self.write_local_named(top, depth, index, name, new.clone())?;
        self.vm_stack.push(if prefix { new } else { old });
        Ok(())
    }

    fn get_prop_slow(&mut self, name: u32, ic: u32) -> Result<bool, ScriptError> {
        let object = self.pop();
        let top = self.frames.len() - 1;
        let code = self.frames[top].code.clone();
        let cache = &code.ics[ic as usize];
        let key = code.names[name as usize].clone();
        let outcome = self.get_property_tail(&object, &key)?;
        if !cache.is_megamorphic() {
            match &object {
                Value::Object(handle) => {
                    if let Ok(object) = handle.try_borrow() {
                        if object.can_record_get_ic() {
                            object.record_get_ic(&key, cache);
                        } else {
                            cache.note_uncacheable();
                        }
                    }
                }
                Value::Element(handle) => {
                    if let Ok(object) = handle.object.try_borrow() {
                        if object.can_record_get_ic() {
                            object.record_get_ic(&key, cache);
                        } else {
                            cache.note_uncacheable();
                        }
                    }
                }
                Value::Array(array) => {
                    if &*key == "length" {
                        cache.record_array_length();
                    } else if array.borrow().is_plain_in(self.active_realm)
                        && key.parse::<usize>().is_err()
                    {
                        JsObject::record_array_method_ic(
                            &self.intrinsics.array_prototype,
                            &key,
                            cache,
                        );
                    }
                }
                Value::String(_) => {
                    if &*key == "length" {
                        cache.record_string_length();
                    } else if super::object::array_index(&key).is_none() {
                        JsObject::record_string_method_ic(
                            &self.intrinsics.string_prototype,
                            &key,
                            cache,
                        );
                    }
                }
                _ => {}
            }
        }
        match outcome {
            super::operations::GetOutcome::Value(value) => {
                self.vm_stack.push(value);
                Ok(false)
            }
            super::operations::GetOutcome::Call {
                callee,
                this,
                arguments,
            } => {
                if arguments.is_empty()
                    && !self.has_custom_elements()
                    && let Value::Object(obj) = &callee
                    && let Some(member) = unsafe {
                        (&*super::heap::heap_ptr(self.heap_id))
                            .object_ref(obj)
                            .filter(|o| o.realm == self.active_realm)
                            .and_then(|o| match &o.class {
                                ObjectClass::Native(n) => match n.as_ref() {
                                    Native::Dom(m) if m.is_hot() => Some(*m),
                                    _ => None,
                                },
                                _ => None,
                            })
                    }
                    && let Some(value) = self.call_dom_hot(member, &this, &[])?
                {
                    self.vm_stack.push(value);
                    return Ok(false);
                }
                self.call_in_loop(callee, this, arguments)?;
                Ok(true)
            }
        }
    }

    fn set_prop_slow(&mut self, name: u32, ic: u32) -> Result<(), ScriptError> {
        let value = self.pop();
        let object = self.pop();
        self.set_prop_slow_with(object, value, name, ic, true)
    }

    fn set_prop_slow_with(
        &mut self,
        object: Value,
        value: Value,
        name: u32,
        ic: u32,
        push_result: bool,
    ) -> Result<(), ScriptError> {
        let top = self.frames.len() - 1;
        let code = self.frames[top].code.clone();
        let cache = &code.ics[ic as usize];
        let key = code.names[name as usize].clone();
        let strict = code.strict;
        let from_shape = match &object {
            Value::Object(handle) => handle.try_borrow().ok().and_then(|o| o.shape_handle()),
            _ => None,
        };
        let keep = if push_result {
            let saved = value.clone();
            self.set_property(&object, &key, value, strict)?;
            Some(saved)
        } else {
            self.set_property(&object, &key, value, strict)?;
            None
        };
        if let Value::Object(handle) = &object
            && let Ok(target) = handle.try_borrow()
        {
            target.record_set_ic(&key, from_shape, cache);
        }
        if let Some(saved) = keep {
            self.vm_stack.push(saved);
        }
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn tdz_name_error(&mut self, top: usize, name: u32) -> ScriptError {
        let name = self.frames[top].code.names[name as usize].clone();
        self.reference_error(format!("cannot access {name} before initialization"))
    }

    #[cold]
    #[inline(never)]
    fn tdz_reg_error(&mut self, top: usize, reg: u16) -> ScriptError {
        let name = self.frames[top].code.layout.names[reg as usize].clone();
        self.reference_error(format!("cannot access {name} before initialization"))
    }

    // executes one opcode on the top frame; Some ends this run with a result
    #[cfg_attr(debug_assertions, inline(never))]
    fn step_op(&mut self, op: Op, frame_floor: usize) -> Result<Option<RunResult>, ScriptError> {
        let top = self.frames.len() - 1;
        match op {
            Op::Nop | Op::Debugger => {}
            Op::Undefined => self.vm_stack.push(Value::Undefined),
            Op::Null => self.vm_stack.push(Value::Null),
            Op::True => self.vm_stack.push(Value::Bool(true)),
            Op::False => self.vm_stack.push(Value::Bool(false)),
            Op::Number(value) => self.vm_stack.push(Value::Number(value)),
            Op::Pop => {
                if let Some(value) = self.vm_stack.pop() {
                    value.fast_drop();
                }
            }
            Op::Dup => {
                let value = self.vm_stack.last().cloned().unwrap_or(Value::Undefined);
                self.vm_stack.push(value);
            }
            Op::Swap => {
                let length = self.vm_stack.len();
                self.vm_stack.swap(length - 1, length - 2);
            }
            Op::GlobalThis => self.vm_stack.push(self.global_this_value()),
            Op::Uninitialized => self.vm_stack.push(Value::Uninitialized),
            Op::Jump(target) => self.frames[top].pc = target as usize,
            Op::ChainStart => {
                let offset = self.vm_stack.len() - self.frames[top].stack_base;
                self.vm_chains.push(offset);
            }
            Op::ChainEnd => {
                let chain_base = self.frames[top].chain_base as usize;
                if self.vm_chains.len() > chain_base {
                    self.vm_chains.pop();
                }
            }
            Op::PopHandler => {
                let base = self.frames[top].handler_base as usize;
                if self.vm_handlers.len() > base {
                    self.vm_handlers.pop();
                }
            }
            Op::CompletionNormal => self.vm_pending.push(Pending::Normal),

            Op::BigInt(_)
            | Op::String(_)
            | Op::Regex { .. }
            | Op::TemplateObject(_)
            | Op::Dup2
            | Op::Dup3
            | Op::RotateUp4
            | Op::RotateDown5
            | Op::RotateDown3
            | Op::RotateDown4
            | Op::RotateUp3
            | Op::RequireCoercible
            | Op::CopyRest => self.step_literal_stack_op(top, op)?,

            Op::GetReg { .. }
            | Op::SetReg { .. }
            | Op::InitReg(_)
            | Op::UpdateReg { .. }
            | Op::UninitRegs { .. }
            | Op::GetLocal { .. }
            | Op::SetLocal { .. }
            | Op::UpdateLocal { .. }
            | Op::InitLocal { .. }
            | Op::GetGlobal(_)
            | Op::DeclareLexical(_)
            | Op::TypeofGlobal(_)
            | Op::SetGlobal(_)
            | Op::InitGlobal(_)
            | Op::InitGlobalConst(_)
            | Op::DeclareGlobal(_)
            | Op::DeleteGlobal(_) => self.step_local_global_op(top, op)?,

            Op::GetName { .. }
            | Op::CalleeName { .. }
            | Op::TypeofName { .. }
            | Op::SetName { .. }
            | Op::ResolveBinding { .. }
            | Op::ResolveTarget { .. }
            | Op::PutBinding { .. }
            | Op::DeleteName { .. } => self.step_name_op(top, op)?,

            Op::PushScope(_)
            | Op::PushVarScope(_)
            | Op::Uninitialize { .. }
            | Op::PopScope
            | Op::CloneScope
            | Op::This
            | Op::NewTarget
            | Op::Home
            | Op::ImportMeta
            | Op::InitThisSlot(_)
            | Op::InitNewTargetSlot(_)
            | Op::InitHomeSlot(_)
            | Op::InitSelfSlot(_)
            | Op::InitSelfReg(_)
            | Op::InitArgumentsSlot(_) => self.step_scope_env_op(top, op)?,

            Op::NewObject
            | Op::MakeObject(_)
            | Op::NewArray
            | Op::MakeArray(_)
            | Op::ArrayPush
            | Op::ArrayHole
            | Op::ArraySpread(_)
            | Op::ArgumentSpread(_)
            | Op::DefineField(_)
            | Op::DefineComputed(_)
            | Op::DefineAccessor { .. }
            | Op::ObjectSpread
            | Op::SetPrototype => self.step_object_array_op(top, op)?,

            Op::GetProp { .. }
            | Op::GetIndex
            | Op::SetProp { .. }
            | Op::SetIndex
            | Op::WithHas(_)
            | Op::WithGet(_)
            | Op::DeleteProp(_)
            | Op::DeleteIndex
            | Op::SuperBase
            | Op::DeleteSuper
            | Op::GetSuper(_)
            | Op::GetSuperIndex
            | Op::SetSuper(_)
            | Op::SetSuperIndex
            | Op::GetPrivate
            | Op::SetPrivate
            | Op::HasPrivate
            | Op::NewPrivateName(_) => self.step_property_op(top, op)?,

            Op::Call(_)
            | Op::CallMethod(_)
            | Op::CallEval(_)
            | Op::CallEvalSpread
            | Op::CallSpread
            | Op::CallMethodSpread
            | Op::TailCallMethod(_)
            | Op::TailCallMethodSpread
            | Op::TailCallEval(_)
            | Op::TailCallEvalSpread
            | Op::New(_)
            | Op::NewSpread
            | Op::SuperCall(_)
            | Op::SuperCallSpread => return self.step_call_op(op, frame_floor),

            Op::Closure(_)
            | Op::Class { .. }
            | Op::DefineMethod { .. }
            | Op::DefineLiteralMethod { .. }
            | Op::AddField { .. }
            | Op::RunStaticInit
            | Op::ApplyDecorator { .. } => self.step_class_closure_op(top, op)?,

            Op::Binary(_)
            | Op::Negate
            | Op::Plus
            | Op::ToNumeric
            | Op::Not
            | Op::BitNot
            | Op::TypeOf
            | Op::ToIndexKey
            | Op::ToPropertyKey
            | Op::Increment
            | Op::Decrement
            | Op::TemplateConcat(_)
            | Op::JumpIfFalse(_)
            | Op::JumpIfTrue(_)
            | Op::JumpIfFalseKeep(_)
            | Op::JumpIfTrueKeep(_)
            | Op::JumpIfNotNullishKeep(_)
            | Op::JumpIfNotUndefined(_)
            | Op::JumpIfNullishChain(_) => self.step_expr_jump_op(top, op)?,

            Op::GetIterator(_)
            | Op::Disposal(_)
            | Op::ArgumentsIterator
            | Op::GetAsyncIterator
            | Op::IterValue
            | Op::IterRest
            | Op::IterClose
            | Op::IterClosePending
            | Op::IterStep(_)
            | Op::AsyncIterNext
            | Op::IterResultUnpack(_)
            | Op::ForInPrepare
            | Op::ForInNext(_)
            | Op::Throw
            | Op::ThrowConstAssign(_)
            | Op::PushHandler { .. }
            | Op::EndFinally
            | Op::Exit { .. }
            | Op::Return => return self.step_iter_control_op(top, op, frame_floor),

            Op::Yield
            | Op::YieldDelegating
            | Op::SuspendGenerator
            | Op::DelegateCall
            | Op::DelegateUnpack(_)
            | Op::DelegateStep(_)
            | Op::Await
            | Op::DynamicImport(_) => return self.step_suspend_op(top, op, frame_floor),

            Op::GetRegProp { .. }
            | Op::GetLocalProp { .. }
            | Op::GetRegMethod { .. }
            | Op::GetLocalMethod { .. }
            | Op::SetRegPop { .. }
            | Op::SetLocalPop { .. }
            | Op::SetPropPop { .. }
            | Op::SetIndexPop
            | Op::UpdateRegPop { .. }
            | Op::UpdateLocalPop { .. }
            | Op::JumpIfRegFalse { .. }
            | Op::JumpIfRegTrue { .. }
            | Op::JumpIfNotCompare { .. }
            | Op::JumpIfNotCompareRegs { .. }
            | Op::BinaryRegs { .. }
            | Op::GetRegIndex { .. }
            | Op::SplitRegexPop { .. } => self.step_fused_op(top, op)?,
        }
        Ok(None)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn step_literal_stack_op(&mut self, top: usize, op: Op) -> Result<(), ScriptError> {
        match op {
            Op::BigInt(index) => {
                let value =
                    super::bigint::BigInt::parse(&self.frames[top].code.names[index as usize])
                        .expect("the lexer produced decimal digits");
                self.vm_stack.push(Value::BigInt(Rc::new(value)));
            }
            // the literal's text is shared, not copied, each time it is read
            Op::String(index) => {
                let text = self.frames[top].code.names[index as usize].clone();
                self.vm_stack.push(Value::String(text));
            }
            Op::Regex { pattern, flags } => {
                let code = self.frames[top].code.clone();
                let regex =
                    self.new_regexp(&code.names[pattern as usize], &code.names[flags as usize])?;
                self.vm_stack.push(regex);
            }
            Op::TemplateObject(index) => {
                let code = self.frames[top].code.clone();
                let value = self.template_object(&code, index as usize);
                self.vm_stack.push(value);
            }
            Op::Dup2 => {
                let length = self.vm_stack.len();
                let a = self.vm_stack[length - 2].clone();
                let b = self.vm_stack[length - 1].clone();
                self.vm_stack.push(a);
                self.vm_stack.push(b);
            }
            Op::Dup3 => {
                let length = self.vm_stack.len();
                let a = self.vm_stack[length - 3].clone();
                let b = self.vm_stack[length - 2].clone();
                let c = self.vm_stack[length - 1].clone();
                self.vm_stack.push(a);
                self.vm_stack.push(b);
                self.vm_stack.push(c);
            }
            Op::RotateUp4 => {
                let length = self.vm_stack.len();
                let value = self.vm_stack.remove(length - 4);
                self.vm_stack.push(value);
            }
            Op::RotateDown5 => {
                let value = self.pop();
                let length = self.vm_stack.len();
                self.vm_stack.insert(length - 4, value);
            }
            Op::RotateDown3 => {
                let value = self.pop();
                let length = self.vm_stack.len();
                self.vm_stack.insert(length - 2, value);
            }
            Op::RotateDown4 => {
                let value = self.pop();
                let length = self.vm_stack.len();
                self.vm_stack.insert(length - 3, value);
            }
            Op::RotateUp3 => {
                let length = self.vm_stack.len();
                let value = self.vm_stack.remove(length - 3);
                self.vm_stack.push(value);
            }
            Op::RequireCoercible => {
                if matches!(
                    self.vm_stack.last(),
                    Some(Value::Undefined | Value::Null) | None
                ) {
                    return Err(self.type_error("cannot destructure null or undefined"));
                }
            }
            Op::CopyRest => {
                let keys = self.pop();
                let source = self.pop();
                let excluded: Vec<String> = match keys {
                    Value::Array(keys) => keys.borrow().iter().map(Value::property_key).collect(),
                    _ => Vec::new(),
                };
                let copy = self.new_plain_object();
                for (key, value) in self.own_enumerable_entries(&source)? {
                    if !excluded.contains(&key) {
                        copy.borrow_mut().insert(key, value);
                    }
                }
                self.vm_stack.push(Value::Object(copy));
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn step_local_global_op(&mut self, top: usize, op: Op) -> Result<(), ScriptError> {
        match op {
            Op::GetReg { reg, name } => {
                let slot_index = self.frames[top].reg_base + reg as usize;
                let value = self.vm_stack[slot_index].clone();
                if matches!(value, Value::Uninitialized) {
                    return Err(self.tdz_name_error(top, name));
                }
                self.vm_stack.push(value);
            }
            Op::SetReg { reg, name } => {
                let slot_index = self.frames[top].reg_base + reg as usize;
                if matches!(self.vm_stack[slot_index], Value::Uninitialized) {
                    return Err(self.tdz_name_error(top, name));
                }
                let value = self.vm_stack.last().cloned().unwrap_or(Value::Undefined);
                let old = std::mem::replace(&mut self.vm_stack[slot_index], value);
                old.fast_drop();
            }
            Op::InitReg(reg) => {
                let value = self.pop();
                let slot_index = self.frames[top].reg_base + reg as usize;
                let old = std::mem::replace(&mut self.vm_stack[slot_index], value);
                old.fast_drop();
            }
            Op::UpdateReg {
                reg,
                name,
                increment,
                prefix,
            } => {
                self.update_reg_slow(top, reg, name, increment, prefix)?;
            }
            Op::UninitRegs { index, count } => {
                let start = self.frames[top].reg_base + index as usize;
                let end = start + count as usize;
                for slot in &mut self.vm_stack[start..end] {
                    let old = std::mem::replace(slot, Value::Uninitialized);
                    old.fast_drop();
                }
            }
            Op::GetLocal { depth, index, name } => {
                let value = self.read_local(top, depth, index, name)?;
                self.vm_stack.push(value);
            }
            Op::SetLocal { depth, index, name } => {
                let value = self.vm_stack.last().cloned().unwrap_or(Value::Undefined);
                self.write_local(top, depth, index, name, value)?;
            }
            Op::UpdateLocal {
                depth,
                index,
                name,
                increment,
                prefix,
            } => {
                self.update_local_slow(top, depth, index, name, increment, prefix)?;
            }
            Op::InitLocal { depth, index } => {
                let value = self.pop();
                let scope_ref = Self::scope_at(&self.frames[top], depth);
                let mut scope = scope_ref.borrow_mut();
                match &scope.slots[index as usize] {
                    Value::Binding(cell) | Value::ConstBinding(cell) => *cell.borrow_mut() = value,
                    _ => scope.slots[index as usize] = value,
                }
            }
            Op::GetGlobal(name) => {
                let name = self.frames[top].code.names[name as usize].clone();
                let value = self.get_global(&name)?;
                self.vm_stack.push(value);
            }
            Op::DeclareLexical(name) => {
                self.declare_global_lexical(top, name)?;
            }
            Op::TypeofGlobal(name) => {
                let name = self.frames[top].code.names[name as usize].clone();
                let value = self.typeof_global_value(&name)?;
                let kind = self.type_of(&value);
                self.vm_stack.push(Value::String(type_name(kind)));
            }
            Op::SetGlobal(name) => {
                let name = self.frames[top].code.names[name as usize].clone();
                let value = self.vm_stack.last().cloned().unwrap_or(Value::Undefined);
                let strict = self.frames[top].code.strict;
                self.set_global(&name, value, strict)?;
            }
            Op::InitGlobal(name) => {
                let value = self.vm_stack.last().cloned().unwrap_or(Value::Undefined);
                self.init_global_binding(top, name, value)?;
            }
            Op::InitGlobalConst(name) => {
                let name = self.frames[top].code.names[name as usize].clone();
                let value = self.vm_stack.last().cloned().unwrap_or(Value::Undefined);
                let key = super::operations::global_lexical_key(&name);
                self.global
                    .borrow_mut()
                    .values
                    .insert(key, Value::ConstBinding(Rc::new(RefCell::new(value))));
            }
            Op::DeclareGlobal(name) => {
                self.declare_global_var(top, name);
            }
            Op::DeleteGlobal(name) => {
                let name = self.frames[top].code.names[name as usize].clone();
                let deleted = if self.global.borrow().lexicals.contains(&*name) {
                    false
                } else {
                    let target = self.global_target();
                    self.delete_property(&target, &name, false)?
                };
                self.vm_stack.push(Value::Bool(deleted));
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn step_name_op(&mut self, top: usize, op: Op) -> Result<(), ScriptError> {
        match op {
            Op::GetName { name, depth, index } => {
                let (_, value) = self.read_name(top, name, depth, index)?;
                if matches!(value, Value::Uninitialized) {
                    return Err(self.tdz_name_error(top, name));
                }
                self.vm_stack.push(value);
            }
            Op::CalleeName { name, depth, index } => {
                let (this, callee) = self.read_name(top, name, depth, index)?;
                self.vm_stack.push(this);
                self.vm_stack.push(callee);
            }
            Op::TypeofName { name, depth, index } => {
                let key = self.frames[top].code.names[name as usize].clone();
                let scope = self.frames[top].scope.clone();
                let value = match self.shadowing(scope, &key, depth)? {
                    Some(Shadow::With(object)) => {
                        let still_exists = self.has_property(&object, &key)?;
                        if !still_exists {
                            if self.frames[top].code.strict {
                                return Err(self.reference_error(format!("{key} is not defined")));
                            }
                            Value::Undefined
                        } else {
                            self.get_property(&object, &key)?
                        }
                    }
                    Some(Shadow::Grown(scope, index)) => scope.borrow().slots[index].clone(),
                    None if depth == GLOBAL => self.typeof_global_value(&key)?,
                    None => self.read_local(top, depth, index, name)?,
                };
                let kind = self.type_of(&value);
                self.vm_stack.push(Value::String(type_name(kind)));
            }
            Op::SetName {
                name,
                depth,
                index,
                kind,
            } => {
                let key = self.frames[top].code.names[name as usize].clone();
                let value = self.vm_stack.last().cloned().unwrap_or(Value::Undefined);
                let strict = self.frames[top].code.strict;
                let scope = self.frames[top].scope.clone();
                match self.shadowing(scope, &key, depth)? {
                    Some(Shadow::With(object)) => {
                        let still_exists = self.has_property(&object, &key)?;
                        if !still_exists && strict {
                            return Err(self.reference_error(format!("{key} is not defined")));
                        }
                        self.set_property(&object, &key, value, strict)?;
                    }
                    Some(Shadow::Grown(scope, index)) => scope.borrow_mut().slots[index] = value,
                    None if depth == GLOBAL => self.set_global(&key, value, strict)?,
                    None => match kind {
                        BindingKind::Const | BindingKind::Import => {
                            return Err(
                                self.type_error(format!("Assignment to constant variable '{key}'"))
                            );
                        }
                        BindingKind::SelfName if strict => {
                            return Err(
                                self.type_error(format!("Assignment to constant variable '{key}'"))
                            );
                        }
                        // a sloppy write to a function expression's own name is dropped
                        BindingKind::SelfName => {}
                        _ => self.write_local(top, depth, index, name, value)?,
                    },
                }
            }
            Op::ResolveBinding { name, depth, index } => {
                let key = self.frames[top].code.names[name as usize].clone();
                let scope = self.frames[top].scope.clone();
                let (binding_ref, value) = match self.shadowing_loc(scope, &key, depth)? {
                    Some(ShadowLoc::With(object)) => {
                        let still_exists = self.has_property(&object, &key)?;
                        let value = if !still_exists {
                            if self.frames[top].code.strict {
                                return Err(self.reference_error(format!("{key} is not defined")));
                            }
                            Value::Undefined
                        } else {
                            self.get_property(&object, &key)?
                        };
                        (object, value)
                    }
                    Some(ShadowLoc::Grown(level, slot)) => {
                        let value = Self::with_scope_at(&self.frames[top], level, |scope| {
                            scope.slots[slot as usize].clone()
                        });
                        if matches!(value, Value::Uninitialized) {
                            return Err(self.tdz_name_error(top, name));
                        }
                        let packed = (((slot as u32) << 16) | (level as u32)) as f64;
                        (
                            Value::Binding(Rc::new(RefCell::new(Value::Number(packed)))),
                            value,
                        )
                    }
                    None => {
                        let value = self.read_fallback(top, name, depth, index)?;
                        if matches!(value, Value::Uninitialized) {
                            return Err(self.tdz_name_error(top, name));
                        }
                        (Value::Undefined, value)
                    }
                };
                self.vm_stack.push(binding_ref);
                self.vm_stack.push(value);
            }
            Op::ResolveTarget { name, depth, index } => {
                let binding_ref = self.resolve_target(top, name, depth, index)?;
                self.vm_stack.push(binding_ref);
            }
            Op::PutBinding {
                name,
                depth,
                index,
                kind,
            } => {
                let key = self.frames[top].code.names[name as usize].clone();
                let value = self.pop();
                let binding_ref = self.pop();
                let strict = self.frames[top].code.strict;
                match binding_ref {
                    Value::Null => {
                        return Err(self.reference_error(format!("{key} is not defined")));
                    }
                    Value::Undefined => {
                        if depth == GLOBAL {
                            self.set_global(&key, value.clone(), strict)?;
                        } else {
                            match kind {
                                BindingKind::Const | BindingKind::Import => {
                                    return Err(self.type_error(format!(
                                        "Assignment to constant variable '{key}'"
                                    )));
                                }
                                BindingKind::SelfName if strict => {
                                    return Err(self.type_error(format!(
                                        "Assignment to constant variable '{key}'"
                                    )));
                                }
                                BindingKind::SelfName => {}
                                _ => self.write_local(top, depth, index, name, value.clone())?,
                            }
                        }
                    }
                    Value::Binding(cell) => {
                        let packed = match *cell.borrow() {
                            Value::Number(n) => n as u32,
                            _ => 0,
                        };
                        let level = (packed & 0xffff) as u16;
                        let slot = (packed >> 16) as usize;
                        let scope = Self::scope_at(&self.frames[top], level);
                        scope.borrow_mut().slots[slot] = value.clone();
                    }
                    object => {
                        let still_exists = self.has_property(&object, &key)?;
                        if !still_exists && strict {
                            return Err(self.reference_error(format!("{key} is not defined")));
                        }
                        self.set_property(&object, &key, value.clone(), strict)?;
                    }
                }
                self.vm_stack.push(value);
            }
            Op::DeleteName { name, depth } => {
                let key = self.frames[top].code.names[name as usize].clone();
                let strict = self.frames[top].code.strict;
                let scope = self.frames[top].scope.clone();
                let deleted = match self.shadowing(scope, &key, depth)? {
                    Some(Shadow::With(object)) => self.delete_property(&object, &key, strict)?,
                    // an eval's binding is deletable, as the eval declaration steps made it
                    Some(Shadow::Grown(scope, index)) => {
                        let mut scope = scope.borrow_mut();
                        let position = index - scope.layout.names.len();
                        scope.extra[position] = "".into();
                        scope.slots[index] = Value::Undefined;
                        true
                    }
                    None if depth == GLOBAL => {
                        if self.global.borrow().lexicals.contains(&*key) {
                            false
                        } else {
                            let target = self.global_target();
                            self.delete_property(&target, &key, false)?
                        }
                    }
                    None => false,
                };
                self.vm_stack.push(Value::Bool(deleted));
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn step_scope_env_op(&mut self, top: usize, op: Op) -> Result<(), ScriptError> {
        match op {
            Op::PushScope(block) => {
                let layout = self.frames[top].code.blocks[block as usize].clone();
                let parent = self.frames[top].scope.clone();
                let scope = self.new_scope(layout, parent);
                // lexical bindings in a block start in their temporal dead zone
                for slot in scope.borrow_mut().slots.iter_mut() {
                    *slot = Value::Uninitialized;
                }
                let frame = &mut self.frames[top];
                frame.scope = Some(scope);
                frame.scopes += 1;
            }
            Op::PushVarScope(block) => {
                let layout = self.frames[top].code.blocks[block as usize].clone();
                let parent = self.frames[top].scope.clone();
                // a function's variable environment, whose bindings start undefined
                let scope = self.new_scope(layout, parent);
                let frame = &mut self.frames[top];
                frame.scope = Some(scope);
                frame.scopes += 1;
            }
            Op::Uninitialize { index, count } => {
                if let Some(scope) = &self.frames[top].scope {
                    let mut scope = scope.borrow_mut();
                    let range =
                        index as usize..(index as usize + count as usize).min(scope.slots.len());
                    scope.slots[range].fill(Value::Uninitialized);
                }
            }
            Op::PopScope => {
                let target = self.frames[top].scopes.saturating_sub(1);
                Self::restore_scopes(&mut self.frames[top], target);
            }
            Op::CloneScope => {
                let frame = &mut self.frames[top];
                let depth = frame.scopes;
                let current = frame.scope.take().expect("a scope to copy");
                let (layout, parent, slots, extra) = {
                    let scope = current.borrow();
                    (
                        scope.layout.clone(),
                        scope.parent.clone(),
                        scope.slots.clone(),
                        scope.extra.clone(),
                    )
                };
                if depth > 0 && depth >= frame.escaped_scopes {
                    super::heap::free_scope(current);
                }
                if frame.escaped_scopes > depth {
                    frame.escaped_scopes = depth;
                }
                let copy = Scope::new_with_slots(layout, parent, slots);
                copy.borrow_mut().extra = extra;
                frame.scope = Some(copy);
            }
            Op::This => {
                if matches!(self.frames[top].this, Value::Uninitialized) {
                    return Err(
                        self.reference_error("must call super constructor before accessing this")
                    );
                }
                let this = self.frames[top].this.clone();
                self.vm_stack.push(this);
            }
            Op::NewTarget => {
                let target = self.frames[top].new_target_value();
                self.vm_stack.push(target);
            }
            Op::Home => {
                let home = self.frames[top]
                    .closure
                    .as_ref()
                    .and_then(|closure| closure.home())
                    .map(Value::Object)
                    .unwrap_or(Value::Undefined);
                self.vm_stack.push(home);
            }
            Op::ImportMeta => {
                let base = self.frames[top].code.base.get().cloned();
                let meta = match base {
                    Some(ScriptBase::Address(url)) => {
                        let key = modules::ModuleId(url.clone());
                        match self.import_metas.get(&key) {
                            Some(meta) => meta.clone(),
                            None => {
                                let meta = new_object(JsObject::with_prototype(
                                    None,
                                    ObjectClass::Ordinary,
                                ));
                                meta.borrow_mut().insert(
                                    "url".to_string(),
                                    Value::String(url.to_string().into()),
                                );
                                self.import_metas.insert(key, meta.clone());
                                meta
                            }
                        }
                    }
                    _ => new_object(JsObject::with_prototype(None, ObjectClass::Ordinary)),
                };
                self.vm_stack.push(Value::Object(meta));
            }
            Op::InitThisSlot(slot) => {
                let value = self.frames[top].this.clone();
                Self::scope_at(&self.frames[top], 0).borrow_mut().slots[slot as usize] = value;
            }
            Op::InitNewTargetSlot(slot) => {
                let value = self.frames[top].new_target_value();
                Self::scope_at(&self.frames[top], 0).borrow_mut().slots[slot as usize] = value;
            }
            Op::InitSelfSlot(slot) => {
                let function = self.running_function(top);
                Self::scope_at(&self.frames[top], 0).borrow_mut().slots[slot as usize] = function;
            }
            Op::InitSelfReg(reg) => {
                let function = self.running_function(top);
                let slot = self.frames[top].reg_base + reg as usize;
                self.vm_stack[slot] = function;
            }
            Op::InitHomeSlot(slot) => {
                let home = self.frames[top]
                    .closure
                    .as_ref()
                    .and_then(|closure| closure.home())
                    .map(Value::Object)
                    .unwrap_or(Value::Undefined);
                Self::scope_at(&self.frames[top], 0).borrow_mut().slots[slot as usize] = home;
            }
            Op::InitArgumentsSlot(slot) => {
                let arguments = self.frames[top]
                    .extra
                    .as_ref()
                    .map(|extra| extra.arguments.clone())
                    .unwrap_or_default();
                let code = self.frames[top].code.clone();
                let is_mapped = !code.strict && code.simple_params && code.rest_slot.is_none();
                let callee = is_mapped.then(|| self.frames[top].function_value(&self.vm_stack));
                let scope = Self::scope_at(&self.frames[top], 0);
                let mapped = if is_mapped && !code.param_slots.is_empty() && !arguments.is_empty() {
                    let count = arguments.len().min(code.param_slots.len());
                    let mut slots = vec![None; count];
                    let mut seen: Vec<u16> = Vec::with_capacity(code.param_slots.len());
                    for (pos, param_slot) in code.param_slots.iter().enumerate().rev() {
                        if let Some(param_slot) = *param_slot
                            && !seen.contains(&param_slot)
                        {
                            seen.push(param_slot);
                            if pos < count {
                                slots[pos] = Some(param_slot);
                            }
                        }
                    }
                    if slots.iter().any(Option::is_some) {
                        self.frames[top].escaped_scopes = self.frames[top].escaped_scopes.max(1);
                        Some(super::object::MappedArguments {
                            scope: scope.clone(),
                            slots,
                        })
                    } else {
                        None
                    }
                } else {
                    None
                };
                let object = self.arguments_object(arguments, callee, mapped);
                scope.borrow_mut().slots[slot as usize] = object;
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn step_object_array_op(&mut self, top: usize, op: Op) -> Result<(), ScriptError> {
        match op {
            Op::NewObject => {
                let object = self.new_plain_object();
                self.vm_stack.push(Value::Object(object));
            }
            Op::MakeObject(template) => {
                let shape = {
                    let (keys, cell) = &self.frames[top].code.object_shapes[template as usize];
                    cell.get_or_init(|| {
                        let names: Vec<&str> = keys.iter().map(|name| &**name).collect();
                        super::object::Shape::from_keys(&names)
                    })
                    .clone()
                };
                let count = shape.len();
                let start = self.vm_stack.len() - count;
                let slots: Vec<Slot> = self.vm_stack.drain(start..).map(Slot::Data).collect();
                let object = new_object(JsObject::from_shape(
                    shape,
                    slots,
                    Some(self.intrinsics.object_prototype.clone()),
                ));
                self.vm_stack.push(Value::Object(object));
            }
            Op::NewArray => self.vm_stack.push(self.make_array(Vec::new())),
            Op::MakeArray(count) => {
                let count = count as usize;
                let values = if count == 0 {
                    Vec::new()
                } else {
                    let start = self.vm_stack.len() - count;
                    self.vm_stack.split_off(start)
                };
                self.vm_stack.push(self.make_array(values));
            }
            Op::ArrayPush => {
                let value = self.pop();
                if let Some(Value::Array(array)) = self.vm_stack.last() {
                    array.borrow_mut().push(value);
                }
            }
            Op::ArrayHole => {
                if let Some(Value::Array(array)) = self.vm_stack.last() {
                    array.borrow_mut().push(Value::Uninitialized);
                }
            }
            Op::ArraySpread(_) | Op::ArgumentSpread(_) => {
                let value = self.pop();
                let code = self.frames[top].code.clone();
                let name = |index: u32| code.names[index as usize].clone();
                self.iterable_callsite = match op {
                    Op::ArraySpread(message) => message.map(name).map(Callsite::Source),
                    Op::ArgumentSpread(site) => Some(Callsite::Argument(name(site))),
                    _ => None,
                };
                let items = self.iterate_to_vec(value);
                self.iterable_callsite = None;
                let items = items?;
                if let Some(Value::Array(array)) = self.vm_stack.last().cloned() {
                    let mut array = array.borrow_mut();
                    if array.len() + items.len() > MAX_RUNTIME_ARRAY_LENGTH {
                        drop(array);
                        return Err(self.range_error("array exceeds the length limit"));
                    }
                    array.extend(items);
                }
            }
            Op::DefineField(name) => {
                let value = self.pop();
                if let Some(Value::Object(object)) = self.vm_stack.last() {
                    object.borrow_mut().define_key(
                        &self.frames[top].code.names[name as usize],
                        Property::data(value),
                    );
                }
            }
            Op::DefineComputed(named) => {
                let value = self.pop();
                let key = self.pop().property_key();
                if named {
                    Self::set_function_name(&value, &key, None);
                }
                if let Some(Value::Object(object)) = self.vm_stack.last() {
                    object.borrow_mut().define(key, Property::data(value));
                }
            }
            Op::DefineAccessor {
                getter,
                computed,
                name,
            } => {
                let function = self.pop();
                let owned_str;
                let static_name;
                let key: &str = if computed {
                    owned_str = self.pop().property_key();
                    &owned_str
                } else {
                    static_name = self.frames[top].code.names[name as usize].clone();
                    &static_name
                };
                let Some(Value::Object(object)) = self.vm_stack.last().cloned() else {
                    return Err(runtime_error("accessor target is not an object"));
                };
                Self::set_home(&function, &object);
                if computed || super::object::is_symbol_key(key) || key.starts_with(PRIVATE_PREFIX)
                {
                    Self::set_function_name(
                        &function,
                        key,
                        Some(if getter { "get" } else { "set" }),
                    );
                }
                if getter {
                    self.merge_accessor(&object, key, Some(function), None, true)?;
                } else {
                    self.merge_accessor(&object, key, None, Some(function), true)?;
                }
            }
            Op::ObjectSpread => {
                let source = self.pop();
                let entries = self.own_enumerable_entries(&source)?;
                if let Some(Value::Object(object)) = self.vm_stack.last() {
                    let mut object = object.borrow_mut();
                    for (key, value) in entries {
                        object.define(key, Property::data(value));
                    }
                }
            }
            Op::SetPrototype => {
                let value = self.pop();
                let prototype = self.prototype_object(&value);
                if let Some(Value::Object(object)) = self.vm_stack.last()
                    && (prototype.is_some() || matches!(value, Value::Null))
                {
                    object.borrow_mut().set_prototype(prototype);
                }
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn step_property_op(&mut self, top: usize, op: Op) -> Result<(), ScriptError> {
        match op {
            Op::GetProp { name, ic } => {
                self.get_prop_slow(name, ic)?;
            }
            Op::GetIndex => {
                let key = self.pop();
                let object = self.pop();
                match self.get_index_tail(&object, key)? {
                    super::operations::GetOutcome::Value(value) => self.vm_stack.push(value),
                    super::operations::GetOutcome::Call {
                        callee,
                        this,
                        arguments,
                    } => {
                        self.call_in_loop(callee, this, arguments)?;
                    }
                }
            }
            Op::SetProp { name, ic } => {
                self.set_prop_slow(name, ic)?;
            }
            Op::SetIndex => {
                let value = self.pop();
                let key = self.pop();
                let object = self.pop();
                let strict = self.frames[top].code.strict;
                self.set_index(&object, key, value.clone(), strict)?;
                self.vm_stack.push(value);
            }
            Op::WithHas(name) => {
                let object = self.pop();
                let key = self.frames[top].code.names[name as usize].clone();
                let has = self.with_has(&object, &key)?;
                self.vm_stack.push(object);
                self.vm_stack.push(Value::Bool(has));
            }
            Op::WithGet(name) => {
                let object = self.pop();
                let key = self.frames[top].code.names[name as usize].clone();
                let value = if !self.has_property(&object, &key)? {
                    if self.frames[top].code.strict {
                        return Err(self.reference_error(format!("{key} is not defined")));
                    }
                    Value::Undefined
                } else {
                    self.get_property(&object, &key)?
                };
                self.vm_stack.push(value);
            }
            Op::DeleteProp(name) => {
                let object = self.pop();
                let key = self.frames[top].code.names[name as usize].clone();
                let strict = self.frames[top].code.strict;
                let deleted = self.delete_property(&object, &key, strict)?;
                self.vm_stack.push(Value::Bool(deleted));
            }
            Op::DeleteIndex => {
                let key = self.pop();
                let object = self.pop();
                let strict = self.frames[top].code.strict;
                let key = self.coerce_key(key)?;
                let deleted = self.delete_property(&object, &key, strict)?;
                self.vm_stack.push(Value::Bool(deleted));
            }
            Op::SuperBase => {
                let home = self.pop();
                let base = self.super_base(&home)?;
                self.vm_stack.push(base);
            }
            Op::DeleteSuper => {
                return Err(self.reference_error("Unsupported reference to 'super'"));
            }
            Op::GetSuper(name) => {
                let Value::Object(base) = self.pop() else {
                    return Err(self.type_error("Cannot read properties of null"));
                };
                let this = self.vm_stack.last().cloned().unwrap_or(Value::Undefined);
                let key = self.frames[top].code.names[name as usize].clone();
                let value = self.ordinary_get(base, &key, &this)?;
                self.vm_stack.push(value);
            }
            Op::GetSuperIndex => {
                let key = self.pop();
                let Value::Object(base) = self.pop() else {
                    return Err(self.type_error("Cannot read properties of null"));
                };
                let this = self.vm_stack.last().cloned().unwrap_or(Value::Undefined);
                let key = self.coerce_key(key)?;
                let value = self.ordinary_get(base, &key, &this)?;
                self.vm_stack.push(value);
            }
            Op::SetSuper(name) => {
                let value = self.pop();
                let Value::Object(base) = self.pop() else {
                    return Err(self.type_error("Cannot set properties of null"));
                };
                let this = self.pop();
                let strict = self.frames[top].code.strict;
                let key = self.frames[top].code.names[name as usize].clone();
                self.ordinary_set(base, &key, value.clone(), &this, strict)?;
                self.vm_stack.push(value);
            }
            Op::SetSuperIndex => {
                let value = self.pop();
                let key = self.pop();
                let Value::Object(base) = self.pop() else {
                    return Err(self.type_error("Cannot set properties of null"));
                };
                let this = self.pop();
                let strict = self.frames[top].code.strict;
                let key = self.coerce_key(key)?;
                self.ordinary_set(base, &key, value.clone(), &this, strict)?;
                self.vm_stack.push(value);
            }
            Op::GetPrivate => {
                let key = self.pop().property_key();
                let object = self.pop();
                let value = self.get_private(&object, &key)?;
                self.vm_stack.push(value);
            }
            Op::SetPrivate => {
                let value = self.pop();
                let key = self.pop().property_key();
                let object = self.pop();
                self.set_private(&object, &key, value.clone())?;
                self.vm_stack.push(value);
            }
            Op::HasPrivate => {
                let object = self.pop();
                let key = self.pop().property_key();
                let Some(object) = self.backing_object(&object) else {
                    return Err(self.type_error("private brand checks need an object"));
                };
                let has = object.borrow().contains_key(&key);
                self.vm_stack.push(Value::Bool(has));
            }
            Op::NewPrivateName(name) => {
                self.private_names += 1;
                let key = format!(
                    "{}{}:{}",
                    PRIVATE_PREFIX, self.private_names, self.frames[top].code.names[name as usize]
                );
                self.vm_stack.push(Value::String(key.into()));
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn step_call_op(
        &mut self,
        op: Op,
        frame_floor: usize,
    ) -> Result<Option<RunResult>, ScriptError> {
        match op {
            Op::Call(count) | Op::CallMethod(count) => {
                let method = matches!(op, Op::CallMethod(_));
                let heap = unsafe { &*super::heap::heap_ptr(self.heap_id) };
                if !self.call_plain(heap, count as usize, method) {
                    let arguments = self.pop_arguments(count as usize);
                    let callee = self.pop();
                    let this = if method { self.pop() } else { Value::Undefined };
                    self.call_in_loop(callee, this, arguments)?;
                }
                Ok(None)
            }
            Op::CallEval(_) | Op::CallEvalSpread => {
                let arguments = match op {
                    Op::CallEval(count) => self.pop_arguments(count as usize),
                    _ => match self.pop() {
                        Value::Array(array) => {
                            array.borrow().iter().cloned().map(Value::filled).collect()
                        }
                        _ => Vec::new(),
                    },
                };
                let callee = self.pop();
                let this = self.pop();
                let direct = matches!(
                    callee.resolve(),
                    Value::Object(ref object)
                        if ObjectHandle::ptr_eq(object, &self.intrinsics.eval_function)
                );
                if !direct {
                    return self.call_in_loop(callee, this, arguments);
                }
                match arguments.into_iter().next() {
                    Some(Value::String(source)) => self.direct_eval(&source),
                    Some(script)
                        if let Some(source) = Self::trusted_text(&script, "TrustedScript") =>
                    {
                        self.direct_eval(&source)
                    }
                    first => {
                        self.vm_stack.push(first.unwrap_or(Value::Undefined));
                        Ok(None)
                    }
                }
            }
            Op::CallSpread | Op::CallMethodSpread => {
                let list = self.pop();
                let callee = self.pop();
                let this = if matches!(op, Op::CallMethodSpread) {
                    self.pop()
                } else {
                    Value::Undefined
                };
                let arguments = match list {
                    Value::Array(array) => {
                        array.borrow().iter().cloned().map(Value::filled).collect()
                    }
                    _ => Vec::new(),
                };
                self.call_in_loop(callee, this, arguments)
            }
            Op::TailCallMethod(_)
            | Op::TailCallMethodSpread
            | Op::TailCallEval(_)
            | Op::TailCallEvalSpread => self.step_tail_call(op, frame_floor),
            Op::New(count) => {
                let arguments = self.pop_arguments(count as usize);
                let callee = self.pop();
                self.construct_in_loop(callee, arguments, None)
            }
            Op::NewSpread => {
                let list = self.pop();
                let callee = self.pop();
                let arguments = match list {
                    Value::Array(array) => {
                        array.borrow().iter().cloned().map(Value::filled).collect()
                    }
                    _ => Vec::new(),
                };
                self.construct_in_loop(callee, arguments, None)
            }
            Op::SuperCall(count) => {
                let arguments = self.pop_arguments(count as usize);
                self.super_call(frame_floor, arguments)
            }
            Op::SuperCallSpread => {
                let list = self.pop();
                let arguments = match list {
                    Value::Array(array) => {
                        array.borrow().iter().cloned().map(Value::filled).collect()
                    }
                    _ => Vec::new(),
                };
                self.super_call(frame_floor, arguments)
            }
            _ => unreachable!(),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn step_class_closure_op(&mut self, top: usize, op: Op) -> Result<(), ScriptError> {
        match op {
            Op::Closure(index) => {
                let code = self.frames[top].code.children[index as usize].clone();
                let scope = if code.captures_nothing {
                    None
                } else {
                    self.frames[top].mark_scopes_escaped();
                    self.frames[top].scope.clone()
                };
                let home = self.frames[top]
                    .closure
                    .as_ref()
                    .and_then(|closure| closure.home());
                let lexical_this = code
                    .uses_lexical_this
                    .then(|| self.frames[top].this.clone());
                let function = self.new_closure(code.clone(), scope);
                // arrows and nested methods keep the home object of where they were made
                if let Some(closure) = Self::closure_of(&function) {
                    if code.kind == FunctionKind::Arrow
                        && code.uses_home
                        && let Some(home) = home
                    {
                        closure.set_home_object(home);
                    }
                    if let Some(this) = lexical_this {
                        closure.set_lexical_this(this);
                    }
                }
                self.vm_stack.push(function);
            }
            Op::Class {
                template,
                has_super,
            } => {
                let template = self.frames[top].code.classes[template as usize].clone();
                let superclass = if has_super { Some(self.pop()) } else { None };
                self.frames[top].mark_scopes_escaped();
                let scope = self.frames[top].scope.clone();
                let (constructor, prototype) = self.create_class(&template, superclass, scope)?;
                self.vm_stack.push(constructor);
                self.vm_stack.push(prototype);
            }
            Op::DefineMethod {
                is_static,
                kind,
                computed,
                name,
            } => {
                let function = self.pop();
                let key = if computed {
                    self.pop().property_key()
                } else {
                    self.frames[top].code.names[name as usize].to_string()
                };
                let length = self.vm_stack.len();
                let (Value::Object(constructor), Value::Object(prototype)) = (
                    self.vm_stack[length - 2].clone(),
                    self.vm_stack[length - 1].clone(),
                ) else {
                    return Err(runtime_error("method target is not a class"));
                };
                let target = if is_static {
                    constructor.clone()
                } else {
                    prototype
                };
                Self::set_home(&function, &target);
                self.define_method(&constructor, &target, key, kind, function, is_static)?;
            }
            Op::DefineLiteralMethod { computed, name } => {
                let function = self.pop();
                let owned_key;
                let key: &str = if computed {
                    owned_key = self.pop().property_key();
                    &owned_key
                } else {
                    &self.frames[top].code.names[name as usize]
                };
                let Some(Value::Object(object)) = self.vm_stack.last().cloned() else {
                    return Err(runtime_error("method target is not an object"));
                };
                Self::set_home(&function, &object);
                if computed || super::object::is_symbol_key(key) || key.starts_with(PRIVATE_PREFIX)
                {
                    Self::set_function_name(&function, key, None);
                }
                object
                    .borrow_mut()
                    .define_key(key, Property::data(function));
            }
            Op::AddField {
                is_static,
                private,
                computed,
                name,
            } => {
                let initializer = self.pop();
                let key = if name == u32::MAX {
                    String::new()
                } else if computed {
                    self.pop().property_key()
                } else {
                    self.frames[top].code.names[name as usize].to_string()
                };
                let length = self.vm_stack.len();
                let (Value::Object(constructor), Value::Object(prototype)) = (
                    self.vm_stack[length - 2].clone(),
                    self.vm_stack[length - 1].clone(),
                ) else {
                    return Err(runtime_error("field target is not a class"));
                };
                let home = if is_static {
                    constructor.clone()
                } else {
                    prototype
                };
                Self::set_home(&initializer, &home);
                let Some(closure) = Self::closure_of(&Value::Object(constructor)) else {
                    return Err(runtime_error("field target is not a class"));
                };
                let kind = if name == u32::MAX {
                    FieldKind::StaticBlock(initializer)
                } else if matches!(initializer, Value::Undefined) {
                    FieldKind::Constant(Value::Undefined)
                } else {
                    match Self::closure_of(&initializer)
                        .and_then(|closure| closure.code.returned_literal())
                    {
                        Some(value) => FieldKind::Constant(value),
                        None => FieldKind::Field(initializer),
                    }
                };
                let definition = FieldDefinition {
                    key: key.into(),
                    private,
                    kind,
                };
                closure.add_class_field(is_static, definition);
            }
            Op::RunStaticInit => {
                let constructor = self.vm_stack.last().cloned().unwrap_or(Value::Undefined);
                if let Some(closure) = Self::closure_of(&constructor) {
                    let statics = closure.take_statics();
                    for field in statics {
                        self.install_field(&field, &constructor)?;
                    }
                }
            }
            Op::ApplyDecorator { kind, flags, name } => {
                let target = self.pop();
                let decorator = self.pop();
                let is_static = (flags & 1) != 0;
                let private = (flags & 2) != 0;
                let name_str = self.frames[top].code.names[name as usize].clone();
                let kind_str = match kind {
                    0 => "class",
                    1 => "method",
                    2 => "getter",
                    3 => "setter",
                    _ => "field",
                };
                let mut entries = vec![
                    ("kind".to_string(), Value::String(kind_str.into())),
                    (
                        "name".to_string(),
                        if name_str.is_empty() && kind == 0 {
                            Value::Undefined
                        } else {
                            Value::String(name_str)
                        },
                    ),
                ];
                if kind != 0 {
                    entries.push(("static".to_string(), Value::Bool(is_static)));
                    entries.push(("private".to_string(), Value::Bool(private)));
                }
                let context = self.object_from_entries(entries);
                let arg0 = if kind == 4 {
                    Value::Undefined
                } else {
                    target.clone()
                };
                let result =
                    self.call_function(decorator, Value::Undefined, vec![arg0, context])?;
                let updated = match (kind, result) {
                    (_, Value::Undefined) => target,
                    (4, func) if super::is_callable(&func) => {
                        if matches!(target, Value::Undefined) {
                            func
                        } else {
                            target
                        }
                    }
                    (0..=3, func) if super::is_callable(&func) => func,
                    _ => {
                        return Err(
                            self.type_error("decorator must return undefined or a function")
                        );
                    }
                };
                self.vm_stack.push(updated);
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn step_expr_jump_op(&mut self, top: usize, op: Op) -> Result<(), ScriptError> {
        match op {
            Op::Binary(operator) => {
                let right = self.pop();
                let left = self.pop();
                let value = self.binary(operator, left, right)?;
                self.vm_stack.push(value);
            }
            Op::Negate => {
                let value = self.pop();
                let result = self.negate_numeric(value)?;
                self.vm_stack.push(result);
            }
            Op::Plus => {
                let value = self.pop();
                let number = self.coerce_number(value)?;
                self.vm_stack.push(Value::Number(number));
            }
            Op::ToNumeric => {
                let value = self.pop();
                let numeric = self.coerce_numeric(value)?;
                self.vm_stack.push(numeric);
            }
            Op::Not => {
                let value = self.pop();
                let result = !super::operations::is_truthy(&value);
                value.fast_drop();
                self.vm_stack.push(Value::Bool(result));
            }
            Op::BitNot => {
                let value = self.pop();
                let result = match self.coerce_numeric(value)? {
                    Value::BigInt(value) => Value::BigInt(Rc::new(value.not())),
                    other => Value::Number(f64::from(!super::operations::to_int32_number(
                        self.coerce_number(other)?,
                    ))),
                };
                self.vm_stack.push(result);
            }
            Op::TypeOf => {
                let value = self.pop();
                let kind = self.type_of(&value);
                value.fast_drop();
                self.vm_stack.push(Value::String(type_name(kind)));
            }
            Op::ToIndexKey => {
                let len = self.vm_stack.len();
                if len >= 2
                    && matches!(
                        self.vm_stack[len - 2],
                        Value::Undefined | Value::Null | Value::Uninitialized
                    )
                {
                    return Err(self.type_error("cannot read properties of null or undefined"));
                }
                let keep = match self.vm_stack.last() {
                    Some(Value::String(_)) => true,
                    Some(Value::Number(number)) => {
                        *number >= 0.0 && number.fract() == 0.0 && *number < 4_294_967_295.0
                    }
                    _ => false,
                };
                if !keep {
                    let value = self.pop();
                    let key = self.coerce_key(value)?;
                    self.vm_stack.push(Value::String(key.into()));
                }
            }
            Op::ToPropertyKey => {
                let value = self.pop();
                let key = self.coerce_key(value)?;
                self.vm_stack.push(Value::String(key.into()));
            }
            Op::Increment | Op::Decrement => {
                let value = self.pop();
                let delta = if matches!(op, Op::Increment) { 1 } else { -1 };
                let result = match value {
                    Value::Number(number) => Value::Number(number + f64::from(delta)),
                    other => match self.coerce_numeric(other)? {
                        Value::BigInt(value) => Value::BigInt(Rc::new(
                            value.add(&super::bigint::BigInt::from_i64(i64::from(delta))),
                        )),
                        numeric => Value::Number(self.coerce_number(numeric)? + f64::from(delta)),
                    },
                };
                self.vm_stack.push(result);
            }
            Op::TemplateConcat(count) => {
                if count == 1 && matches!(self.vm_stack.last(), Some(Value::String(_))) {
                    return Ok(());
                }
                let parts = self.pop_arguments(count as usize);
                let mut resolved: Vec<JsStr> = Vec::with_capacity(parts.len());
                let mut any_surrogate = false;
                for part in parts {
                    let s = match part {
                        Value::String(part) => part,
                        Value::Symbol(_) => {
                            return Err(self.type_error("cannot convert a symbol to a string"));
                        }
                        other => JsStr::from(self.coerce_string(other)?),
                    };
                    any_surrogate |= s.has_surrogates();
                    resolved.push(s);
                }
                let out = if any_surrogate {
                    let mut units = Vec::new();
                    for s in resolved {
                        units.extend(s.to_utf16());
                    }
                    JsStr::from_utf16(&units)
                } else {
                    let mut text = String::new();
                    for s in resolved {
                        text.push_str(&s);
                    }
                    text.into()
                };
                self.vm_stack.push(Value::String(out));
            }
            Op::JumpIfFalse(target) => {
                let value = self.pop();
                let test = match &value {
                    Value::Bool(test) => *test,
                    other => super::operations::is_truthy(other),
                };
                value.fast_drop();
                if !test {
                    self.frames[top].pc = target as usize;
                }
            }
            Op::JumpIfTrue(target) => {
                let value = self.pop();
                let test = match &value {
                    Value::Bool(test) => *test,
                    other => super::operations::is_truthy(other),
                };
                value.fast_drop();
                if test {
                    self.frames[top].pc = target as usize;
                }
            }
            Op::JumpIfFalseKeep(target) => {
                if !self
                    .vm_stack
                    .last()
                    .is_some_and(super::operations::is_truthy)
                {
                    self.frames[top].pc = target as usize;
                }
            }
            Op::JumpIfTrueKeep(target) => {
                if self
                    .vm_stack
                    .last()
                    .is_some_and(super::operations::is_truthy)
                {
                    self.frames[top].pc = target as usize;
                }
            }
            Op::JumpIfNotNullishKeep(target) => {
                if !matches!(
                    self.vm_stack.last(),
                    Some(Value::Undefined | Value::Null) | None
                ) {
                    self.frames[top].pc = target as usize;
                }
            }
            Op::JumpIfNotUndefined(target) => {
                if !matches!(self.vm_stack.last(), Some(Value::Undefined) | None) {
                    self.frames[top].pc = target as usize;
                }
            }
            Op::JumpIfNullishChain(target) => {
                if matches!(
                    self.vm_stack.last(),
                    Some(Value::Undefined | Value::Null) | None
                ) {
                    let stack_base = self.frames[top].stack_base;
                    let chain_base = self.frames[top].chain_base as usize;
                    let mark = if self.vm_chains.len() > chain_base {
                        stack_base + self.vm_chains.pop().expect("checked above")
                    } else {
                        self.vm_stack.len()
                    };
                    truncate_stack(&mut self.vm_stack, mark);
                    self.vm_stack.push(Value::Undefined);
                    self.frames[top].pc = target as usize;
                }
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn step_iter_control_op(
        &mut self,
        top: usize,
        op: Op,
        frame_floor: usize,
    ) -> Result<Option<RunResult>, ScriptError> {
        match op {
            Op::GetIterator(callsite) => {
                let value = self.pop();
                self.iterable_callsite = callsite.map(|index| {
                    Callsite::Source(self.frames[top].code.names[index as usize].clone())
                });
                let iterator = self.get_iterator(value);
                self.iterable_callsite = None;
                self.vm_stack.push(iterator?);
            }
            Op::Disposal(step) => {
                let value = match step {
                    super::ast::Disposal::Scope { asynchronous } => self.using_scope(asynchronous),
                    super::ast::Disposal::Use { asynchronous } => {
                        let value = self.pop();
                        let scope = self.pop();
                        self.using_add(&scope, value, asynchronous)?
                    }
                    super::ast::Disposal::End { error } => {
                        let thrown = error.then(|| self.pop());
                        let scope = self.pop();
                        self.using_end(&scope, thrown)?
                    }
                };
                self.vm_stack.push(value);
            }
            Op::ArgumentsIterator => {
                let Value::Array(array) = self.pop() else {
                    unreachable!("arguments arrive as an array")
                };
                let iter_slot = self.vm_iters.len() as u32;
                self.vm_iters.push(VmIter(array, 0));
                self.vm_stack.push(Value::ArrayIter(iter_slot));
            }
            Op::GetAsyncIterator => {
                let value = self.pop();
                let iterator = self.get_async_iterator(value)?;
                self.vm_stack.push(iterator);
            }
            Op::IterValue => {
                if let Some(&Value::ArrayIter(iter_slot)) = self.vm_stack.last() {
                    let VmIter(array, index) = &mut self.vm_iters[iter_slot as usize];
                    let value = if *index == u32::MAX {
                        Value::Undefined
                    } else {
                        let idx = *index as usize;
                        match array.borrow().get(idx).cloned() {
                            Some(val) => {
                                *index = (idx + 1) as u32;
                                val.filled()
                            }
                            None => {
                                *index = u32::MAX;
                                Value::Undefined
                            }
                        }
                    };
                    self.vm_stack.push(value);
                } else {
                    let iterator = self.vm_stack.last().cloned().unwrap_or(Value::Undefined);
                    let value = self.iterator_step(&iterator)?.unwrap_or(Value::Undefined);
                    self.vm_stack.push(value);
                }
            }
            Op::IterRest => {
                if let Some(&Value::ArrayIter(iter_slot)) = self.vm_stack.last() {
                    let VmIter(array, index) = &mut self.vm_iters[iter_slot as usize];
                    let rest = if *index == u32::MAX {
                        Vec::new()
                    } else {
                        let idx = *index as usize;
                        *index = u32::MAX;
                        let borrowed = array.borrow();
                        if idx < borrowed.len() {
                            borrowed[idx..].iter().map(|v| v.clone().filled()).collect()
                        } else {
                            Vec::new()
                        }
                    };
                    self.vm_stack.push(Self::new_array(rest));
                } else {
                    let iterator = self.vm_stack.last().cloned().unwrap_or(Value::Undefined);
                    let mut rest = Vec::new();
                    while let Some(value) = self.iterator_step(&iterator)? {
                        rest.push(value);
                    }
                    self.vm_stack.push(Self::new_array(rest));
                }
            }
            Op::IterClose => {
                let iterator = self.pop();
                if let Value::ArrayIter(iter_slot) = iterator {
                    let slot = iter_slot as usize;
                    if slot < self.vm_iters.len() {
                        self.vm_iters.truncate(slot);
                    }
                } else {
                    self.iterator_close(&iterator)?;
                }
            }
            Op::IterClosePending => {
                let iterator = self.pop();
                self.close_iterator_pending(top, iterator)?;
            }
            Op::IterStep(target) => {
                if let Some(&Value::ArrayIter(iter_slot)) = self.vm_stack.last() {
                    let VmIter(array, index) = &mut self.vm_iters[iter_slot as usize];
                    let next = if *index == u32::MAX {
                        None
                    } else {
                        let idx = *index as usize;
                        match array.borrow().get(idx).cloned() {
                            Some(val) => {
                                *index = (idx + 1) as u32;
                                Some(val.filled())
                            }
                            None => {
                                *index = u32::MAX;
                                None
                            }
                        }
                    };
                    match next {
                        Some(value) => self.vm_stack.push(value),
                        None => self.frames[top].pc = target as usize,
                    }
                } else {
                    let iterator = self.vm_stack.last().cloned().unwrap_or(Value::Undefined);
                    match self.iterator_step(&iterator)? {
                        Some(value) => self.vm_stack.push(value),
                        None => self.frames[top].pc = target as usize,
                    }
                }
            }
            Op::AsyncIterNext => {
                let iterator = self.vm_stack.last().cloned().unwrap_or(Value::Undefined);
                let promise = self.async_iterator_next(&iterator)?;
                self.vm_stack.push(promise);
            }
            Op::IterResultUnpack(target) => {
                let result = self.pop();
                if !matches!(result, Value::Object(_)) {
                    return Err(self.type_error("iterator result is not an object"));
                }
                let done = super::operations::is_truthy(&self.get_property(&result, "done")?);
                if done {
                    self.frames[top].pc = target as usize;
                } else {
                    let value = self.get_property(&result, "value")?;
                    self.vm_stack.push(value);
                }
            }
            Op::ForInPrepare => {
                let value = self.pop();
                let iterator =
                    Value::VmIterator(Rc::new(RefCell::new(self.for_in_prepare(value)?)));
                self.vm_stack.push(iterator);
            }
            Op::ForInNext(target) => {
                let iterator = self.vm_stack.last().cloned().unwrap_or(Value::Undefined);
                match self.for_in_step(&iterator)? {
                    Some(key) => self.vm_stack.push(Value::String(key)),
                    None => self.frames[top].pc = target as usize,
                }
            }
            Op::Throw => {
                let value = self.pop();
                return Err(self.throw_value(value));
            }
            Op::ThrowConstAssign(name) => {
                let name = self.frames[top].code.names[name as usize].clone();
                return Err(self.type_error(format!("Assignment to constant variable '{name}'")));
            }
            Op::PushHandler { catch, finally } => {
                let stack_offset = self.vm_stack.len() - self.frames[top].stack_base;
                let scopes = self.frames[top].scopes;
                let chains = self.vm_chains.len() - self.frames[top].chain_base as usize;
                let iters = self.vm_iters.len() - self.frames[top].iter_base as usize;
                self.vm_handlers.push(Handler {
                    catch,
                    finally,
                    stack: stack_offset,
                    scopes,
                    chains,
                    iters,
                });
            }
            Op::EndFinally => {
                let base = self.frames[top].pending_base as usize;
                let pending = if self.vm_pending.len() > base {
                    self.vm_pending.pop().expect("checked above")
                } else {
                    Pending::Normal
                };
                match pending {
                    Pending::Normal => {}
                    Pending::Throw(value) => return Err(self.throw_value(value)),
                    Pending::Return(value) => return self.do_return(frame_floor, value),
                    Pending::Jump {
                        target,
                        handlers,
                        scopes,
                    } => self.do_exit(target, handlers, scopes),
                }
            }
            Op::Exit {
                target,
                handlers,
                scopes,
            } => self.do_exit(target, handlers, scopes),
            Op::Return => {
                let value = self.pop();
                return self.do_return(frame_floor, value);
            }
            _ => unreachable!(),
        }
        Ok(None)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn step_suspend_op(
        &mut self,
        top: usize,
        op: Op,
        frame_floor: usize,
    ) -> Result<Option<RunResult>, ScriptError> {
        match op {
            Op::Yield | Op::YieldDelegating => {
                let resume = self.frames[top]
                    .extra
                    .as_mut()
                    .and_then(|extra| extra.resume.take());
                if let Some((mode, value)) = resume {
                    // resuming: the sent value lands where the yield was
                    match (mode, matches!(op, Op::YieldDelegating)) {
                        (ResumeMode::Next, _) => self.vm_stack.push(value),
                        (mode, true) => {
                            self.frames[top].extra_mut().delegate_mode = mode;
                            self.vm_stack.push(value);
                        }
                        (ResumeMode::Throw, false) => {
                            return Err(self.throw_value(value));
                        }
                        (ResumeMode::Return, false) => return self.do_return(frame_floor, value),
                    }
                    return Ok(None);
                }
                let value = self.pop();
                let raw = self.frames[top]
                    .extra
                    .as_mut()
                    .is_some_and(|extra| std::mem::take(&mut extra.yield_raw));
                // the yield runs again on resume to receive the sent value
                self.frames[top].pc -= 1;
                self.suspend_frame(frame_floor, value, raw)
            }
            Op::SuspendGenerator => self.suspend_frame(frame_floor, Value::Uninitialized, false),
            Op::DelegateCall => {
                let sent = self.pop();
                if let Some(Value::ArrayIter(iter_slot)) = self.vm_stack.last() {
                    let iter_slot = *iter_slot;
                    let VmIter(array, index) = self.vm_iters[iter_slot as usize].clone();
                    let state = if index == u32::MAX {
                        VmIterator::Done
                    } else {
                        VmIterator::Array {
                            array,
                            index: index as usize,
                        }
                    };
                    if (iter_slot as usize) < self.vm_iters.len() {
                        self.vm_iters.truncate(iter_slot as usize);
                    }
                    *self.vm_stack.last_mut().expect("checked above") =
                        Value::VmIterator(Rc::new(RefCell::new(state)));
                }
                let iterator = self.vm_stack.last().cloned().unwrap_or(Value::Undefined);
                let extra = self.frames[top].extra_mut();
                let mode = std::mem::replace(&mut extra.delegate_mode, ResumeMode::Next);
                extra.delegate_last = mode;
                let promise = self.delegate_call(&iterator, mode, sent)?;
                self.vm_stack.push(promise);
                Ok(None)
            }
            Op::DelegateUnpack(target) => {
                let result = self.pop();
                if super::operations::is_primitive(&result) {
                    return Err(self.type_error("iterator result is not an object"));
                }
                let done = super::operations::is_truthy(&self.get_property(&result, "done")?);
                let value = self.get_property(&result, "value")?;
                if done {
                    self.pop().fast_drop();
                    let last = self.frames[top]
                        .extra
                        .as_ref()
                        .map_or(ResumeMode::Next, |extra| extra.delegate_last);
                    if last == ResumeMode::Return {
                        return self.do_return(frame_floor, value);
                    }
                    self.vm_stack.push(value);
                    self.frames[top].pc = target as usize;
                } else {
                    self.vm_stack.push(value);
                }
                Ok(None)
            }
            Op::DelegateStep(target) => {
                let sent = self.pop();
                if let Some(Value::ArrayIter(iter_slot)) = self.vm_stack.last() {
                    let iter_slot = *iter_slot;
                    let VmIter(array, index) = self.vm_iters[iter_slot as usize].clone();
                    let state = if index == u32::MAX {
                        VmIterator::Done
                    } else {
                        VmIterator::Array {
                            array,
                            index: index as usize,
                        }
                    };
                    if (iter_slot as usize) < self.vm_iters.len() {
                        self.vm_iters.truncate(iter_slot as usize);
                    }
                    *self.vm_stack.last_mut().expect("checked above") =
                        Value::VmIterator(Rc::new(RefCell::new(state)));
                }
                let iterator = self.vm_stack.last().cloned().unwrap_or(Value::Undefined);
                let mode = self.frames[top]
                    .extra
                    .as_mut()
                    .map_or(ResumeMode::Next, |extra| {
                        std::mem::replace(&mut extra.delegate_mode, ResumeMode::Next)
                    });
                let result = self.delegate_resume(&iterator, mode, sent)?;
                match result {
                    DelegateResult::Yielded(value) => self.vm_stack.push(value),
                    DelegateResult::YieldRaw(result) => {
                        self.frames[top].extra_mut().yield_raw = true;
                        self.vm_stack.push(result);
                    }
                    DelegateResult::Done(value) => {
                        self.pop().fast_drop();
                        self.vm_stack.push(value);
                        self.frames[top].pc = target as usize;
                    }
                    DelegateResult::Returned(value) => {
                        self.pop().fast_drop();
                        return self.do_return(frame_floor, value);
                    }
                }
                Ok(None)
            }
            Op::Await => {
                let resume = self.frames[top]
                    .extra
                    .as_mut()
                    .and_then(|extra| extra.resume.take());
                if let Some((mode, value)) = resume {
                    match mode {
                        ResumeMode::Next => self.vm_stack.push(value),
                        _ => {
                            return Err(self.throw_value(value));
                        }
                    }
                    return Ok(None);
                }
                let value = self.pop();
                self.frames[top].pc -= 1;
                if self.frames.len() != frame_floor + 1 {
                    return Err(runtime_error("await outside a resumable frame"));
                }
                let mut frame = self.frames.pop().expect("async frame");
                let mut saved = self.vm_stack.split_off(frame.stack_base);
                truncate_stack(&mut self.vm_stack, frame.return_base);
                for value in &mut saved {
                    if let Value::ArrayIter(iter_slot) = *value {
                        let VmIter(array, index) = self.vm_iters[iter_slot as usize].clone();
                        let state = if index == u32::MAX {
                            VmIterator::Done
                        } else {
                            VmIterator::Array {
                                array,
                                index: index as usize,
                            }
                        };
                        *value = Value::VmIterator(Rc::new(RefCell::new(state)));
                    }
                }
                self.vm_iters.truncate(frame.iter_base as usize);
                let handlers = self.vm_handlers.split_off(frame.handler_base as usize);
                let chains = self.vm_chains.split_off(frame.chain_base as usize);
                let pending = self.vm_pending.split_off(frame.pending_base as usize);
                let extra = frame.extra_mut();
                extra.saved_stack = saved;
                extra.handlers = handlers;
                extra.chains = chains;
                extra.pending = pending;
                Ok(Some(RunResult::Await(value, Box::new(frame))))
            }
            Op::DynamicImport(phase) => {
                let options = self.pop();
                let specifier = self.pop();
                let base = self.frames[top].code.base.get().cloned();
                let promise = self.dynamic_import_promise(base, specifier, options, phase);
                self.vm_stack.push(promise);
                Ok(None)
            }
            _ => unreachable!(),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn step_fused_op(&mut self, top: usize, op: Op) -> Result<(), ScriptError> {
        match op {
            Op::GetRegProp { reg, name, ic } => {
                let slot_index = self.frames[top].reg_base + reg as usize;
                let recv = self.vm_stack[slot_index].clone();
                if matches!(recv, Value::Uninitialized) {
                    return Err(self.tdz_reg_error(top, reg));
                }
                self.vm_stack.push(recv);
                self.get_prop_slow(name, ic)?;
            }
            Op::GetLocalProp {
                depth,
                index,
                name,
                ic,
            } => {
                let key = self.local_layout_name(top, depth, index);
                let recv = self.read_local_named(top, depth, index, &key)?;
                self.vm_stack.push(recv);
                self.get_prop_slow(name, ic)?;
            }
            Op::GetRegMethod { reg, name, ic } => {
                let slot_index = self.frames[top].reg_base + reg as usize;
                let recv = self.vm_stack[slot_index].clone();
                if matches!(recv, Value::Uninitialized) {
                    return Err(self.tdz_reg_error(top, reg));
                }
                self.vm_stack.push(recv.clone());
                self.vm_stack.push(recv);
                self.get_prop_slow(name, ic)?;
            }
            Op::GetLocalMethod {
                depth,
                index,
                name,
                ic,
            } => {
                let key = self.local_layout_name(top, depth, index);
                let recv = self.read_local_named(top, depth, index, &key)?;
                self.vm_stack.push(recv.clone());
                self.vm_stack.push(recv);
                self.get_prop_slow(name, ic)?;
            }
            Op::SetRegPop { reg } => {
                let slot_index = self.frames[top].reg_base + reg as usize;
                if matches!(self.vm_stack[slot_index], Value::Uninitialized) {
                    return Err(self.tdz_reg_error(top, reg));
                }
                let value = self.pop();
                let old = std::mem::replace(&mut self.vm_stack[slot_index], value);
                old.fast_drop();
            }
            Op::SetLocalPop { depth, index } => {
                let value = self.pop();
                let key = self.local_layout_name(top, depth, index);
                self.write_local_named(top, depth, index, &key, value)?;
            }
            Op::SetPropPop { name, ic } => {
                let value = self.pop();
                let object = self.pop();
                self.set_prop_slow_with(object, value, name, ic, false)?;
            }
            Op::SetIndexPop => {
                let value = self.pop();
                let key = self.pop();
                let object = self.pop();
                let strict = self.frames[top].code.strict;
                self.set_index(&object, key, value, strict)?;
            }
            Op::UpdateRegPop { reg, increment } => {
                let key = self.frames[top].code.layout.names[reg as usize].clone();
                self.update_reg_slow_named(top, reg, &key, increment, false)?;
                self.pop().fast_drop();
            }
            Op::UpdateLocalPop {
                depth,
                index,
                increment,
            } => {
                let key = self.local_layout_name(top, depth, index);
                self.update_local_slow_named(top, depth, index, &key, increment, false)?;
                self.pop().fast_drop();
            }
            Op::JumpIfRegFalse { reg, target } | Op::JumpIfRegTrue { reg, target } => {
                let slot_index = self.frames[top].reg_base + reg as usize;
                let value = self.vm_stack[slot_index].clone();
                if matches!(value, Value::Uninitialized) {
                    return Err(self.tdz_reg_error(top, reg));
                }
                let test = super::operations::is_truthy(&value);
                value.fast_drop();
                if test == matches!(op, Op::JumpIfRegTrue { .. }) {
                    self.frames[top].pc = target as usize;
                }
            }
            Op::JumpIfNotCompare {
                op: operator,
                target,
            } => {
                let right = self.pop();
                let left = self.pop();
                let passed = super::operations::is_truthy(&self.binary(operator, left, right)?);
                if !passed {
                    self.frames[top].pc = target as usize;
                }
            }
            Op::JumpIfNotCompareRegs {
                left,
                right,
                op: operator,
                target,
            } => {
                let base = self.frames[top].reg_base;
                let l = self.vm_stack[base + left as usize].clone();
                if matches!(l, Value::Uninitialized) {
                    return Err(self.tdz_reg_error(top, left));
                }
                let r = self.vm_stack[base + right as usize].clone();
                if matches!(r, Value::Uninitialized) {
                    return Err(self.tdz_reg_error(top, right));
                }
                let passed = super::operations::is_truthy(&self.binary(operator, l, r)?);
                if !passed {
                    self.frames[top].pc = target as usize;
                }
            }
            Op::BinaryRegs {
                left,
                right,
                op: operator,
            } => {
                let base = self.frames[top].reg_base;
                let l = self.vm_stack[base + left as usize].clone();
                if matches!(l, Value::Uninitialized) {
                    return Err(self.tdz_reg_error(top, left));
                }
                let r = self.vm_stack[base + right as usize].clone();
                if matches!(r, Value::Uninitialized) {
                    return Err(self.tdz_reg_error(top, right));
                }
                let value = self.binary(operator, l, r)?;
                self.vm_stack.push(value);
            }
            Op::GetRegIndex { array, index } => {
                let base = self.frames[top].reg_base;
                let object = self.vm_stack[base + array as usize].clone();
                if matches!(object, Value::Uninitialized) {
                    return Err(self.tdz_reg_error(top, array));
                }
                let key = self.vm_stack[base + index as usize].clone();
                if matches!(key, Value::Uninitialized) {
                    return Err(self.tdz_reg_error(top, index));
                }
                match self.get_index_tail(&object, key)? {
                    super::operations::GetOutcome::Value(value) => self.vm_stack.push(value),
                    super::operations::GetOutcome::Call {
                        callee,
                        this,
                        arguments,
                    } => {
                        self.call_in_loop(callee, this, arguments)?;
                    }
                }
            }
            Op::SplitRegexPop {
                pattern,
                flags,
                cache,
            } => {
                let heap = unsafe { &*super::heap::heap_ptr(self.heap_id) };
                let code = self.frames[top].code.clone();
                let handled = if let Some(slot) = self.vm_stack.last_mut() {
                    let slot_ptr: *mut Value = slot;
                    // safety: try_split_regex_pop only reads self.intrinsics and mutates *slot_ptr
                    self.try_split_regex_pop(heap, &code, pattern, flags, cache, unsafe {
                        &mut *slot_ptr
                    })
                } else {
                    false
                };
                if !handled {
                    let recv = self.pop();
                    let split_fn = self.get_property(&recv, "split")?;
                    let pat = code.names[pattern as usize].clone();
                    let flg = code.names[flags as usize].clone();
                    let re = self.new_regexp(&pat, &flg)?;
                    let arr = self.call_function(split_fn, recv, vec![re])?;
                    let pop_fn = self.get_property(&arr, "pop")?;
                    let res = self.call_function(pop_fn, arr, Vec::new())?;
                    self.vm_stack.push(res);
                }
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    fn set_home(function: &Value, home: &ObjectHandle) {
        if let Some(closure) = Self::closure_of(function)
            && closure.code.uses_home
        {
            closure.set_home_object(home.clone());
        }
    }

    fn set_function_name(function: &Value, key: &str, prefix: Option<&str>) {
        let Value::Object(object) = function else {
            return;
        };
        let name: JsStr = if super::object::is_symbol_key(key) {
            let display = match super::operations::symbol_description(key) {
                Some(desc) => format!("[{desc}]"),
                None => String::new(),
            };
            match prefix {
                Some(prefix) => format!("{prefix} {display}").into(),
                None => display.into(),
            }
        } else if let Some(rest) = key.strip_prefix(PRIVATE_PREFIX) {
            let raw = rest.split_once(':').map_or(rest, |(_, name)| name);
            match prefix {
                Some(prefix) => format!("{prefix} #{raw}").into(),
                None => format!("#{raw}").into(),
            }
        } else {
            match prefix {
                Some(prefix) => {
                    let mut buf = String::with_capacity(prefix.len() + 1 + key.len());
                    buf.push_str(prefix);
                    buf.push(' ');
                    buf.push_str(key);
                    buf.into()
                }
                None => JsStr::new(key),
            }
        };
        object.borrow_mut().define_key(
            "name",
            Property {
                slot: Slot::Data(Value::String(name)),
                enumerable: false,
                writable: false,
                configurable: true,
            },
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn define_method(
        &mut self,
        constructor: &ObjectHandle,
        target: &ObjectHandle,
        key: String,
        kind: u8,
        function: Value,
        is_static: bool,
    ) -> Result<(), ScriptError> {
        if is_static
            && matches!(kind, compiler::METHOD | compiler::GETTER | compiler::SETTER)
            && key == "prototype"
        {
            return Err(self.type_error("Classes may not have a static property named 'prototype'"));
        }
        match kind {
            compiler::METHOD => {
                Self::set_function_name(&function, &key, None);
                self.define_own(target, key, Property::hidden(function))?;
            }
            compiler::GETTER => {
                Self::set_function_name(&function, &key, Some("get"));
                self.merge_accessor(target, &key, Some(function), None, false)?;
            }
            compiler::SETTER => {
                Self::set_function_name(&function, &key, Some("set"));
                self.merge_accessor(target, &key, None, Some(function), false)?;
            }
            _ => {
                let prefix = match kind {
                    compiler::PRIVATE_GETTER => Some("get"),
                    compiler::PRIVATE_SETTER => Some("set"),
                    _ => None,
                };
                Self::set_function_name(&function, &key, prefix);
                // private methods and accessors are installed on each instance, or on the class
                let field_kind = match kind {
                    compiler::PRIVATE_GETTER => FieldKind::Getter(function),
                    compiler::PRIVATE_SETTER => FieldKind::Setter(function),
                    _ => FieldKind::Method(function),
                };
                let definition = FieldDefinition {
                    key: key.into(),
                    private: true,
                    kind: field_kind,
                };
                if is_static {
                    let target = Value::Object(constructor.clone());
                    self.install_field(&definition, &target)?;
                } else if let Some(closure) = Self::closure_of(&Value::Object(constructor.clone()))
                {
                    // methods come before fields, so they exist when initializers run
                    closure.insert_private_method(definition);
                }
            }
        }
        Ok(())
    }

    fn create_class(
        &mut self,
        template: &Rc<compiler::ClassTemplate>,
        superclass: Option<Value>,
        scope: Option<ScopeRef>,
    ) -> Result<(Value, Value), ScriptError> {
        let (prototype_parent, constructor_parent) = match &superclass {
            None => (
                Some(self.intrinsics.object_prototype.clone()),
                self.intrinsics.function_prototype.clone(),
            ),
            Some(Value::Null) => (None, self.intrinsics.function_prototype.clone()),
            Some(superclass) => {
                if !Self::is_constructor(superclass) {
                    return Err(self.type_error("class extends value is not a constructor or null"));
                }
                let prototype = match self.get_property(superclass, "prototype")? {
                    Value::Object(prototype) => Some(prototype),
                    Value::Null => None,
                    _ => {
                        return Err(self.type_error("class extends value has an invalid prototype"));
                    }
                };
                let parent = match superclass {
                    Value::Object(parent) => parent.clone(),
                    // host constructors such as Error inherit through a stand-in function object
                    _ => self.intrinsics.function_prototype.clone(),
                };
                (prototype, parent)
            }
        };
        let constructor = self.new_closure(template.constructor.clone(), scope);
        let Value::Object(constructor_object) = &constructor else {
            unreachable!("closures are objects");
        };
        constructor_object
            .borrow_mut()
            .set_prototype(Some(constructor_parent));
        let prototype = new_object(JsObject::with_prototype(
            prototype_parent,
            ObjectClass::Ordinary,
        ));
        prototype.borrow_mut().define(
            "constructor".to_string(),
            Property::hidden(constructor.clone()),
        );
        constructor_object.borrow_mut().define(
            "prototype".to_string(),
            Property {
                slot: Slot::Data(Value::Object(prototype.clone())),
                enumerable: false,
                writable: false,
                configurable: false,
            },
        );
        if let Some(closure) = Self::closure_of(&constructor)
            && closure.code.uses_home
        {
            closure.set_home_object(prototype.clone());
        }
        Ok((constructor, Value::Object(prototype)))
    }

    // super(...) in a derived constructor or inner arrow: construct the parent with new.target
    fn super_call(
        &mut self,
        frame_floor: usize,
        arguments: Vec<Value>,
    ) -> Result<Option<RunResult>, ScriptError> {
        let top = self.frames.len() - 1;
        let is_direct = self.frames[top].code.kind == FunctionKind::DerivedConstructor;
        let (function, new_target, ctor_scope, this_slot) = if is_direct {
            let function = self.frames[top].function_value(&self.vm_stack);
            let new_target = self.frames[top].new_target_value();
            let this_slot = match self.frames[top].code.ops.first() {
                Some(Op::InitThisSlot(slot)) => Some(*slot as usize),
                _ => None,
            };
            let scope =
                this_slot.map(|_| Self::scope_at(&self.frames[top], self.frames[top].scopes));
            (function, new_target, scope, this_slot)
        } else {
            let mut found = None;
            let mut cursor = self.frames[top].scope.clone();
            while let Some(scope) = cursor {
                let next = {
                    let borrowed = scope.borrow();
                    if let Some(ctor_pos) = borrowed
                        .layout
                        .names
                        .iter()
                        .position(|name| &**name == "%ctor")
                    {
                        let function = borrowed.slots[ctor_pos].clone();
                        let new_target = borrowed
                            .layout
                            .names
                            .iter()
                            .position(|name| &**name == "%newtarget")
                            .map(|pos| borrowed.slots[pos].clone())
                            .unwrap_or(Value::Undefined);
                        let this_slot = borrowed
                            .layout
                            .names
                            .iter()
                            .position(|name| &**name == "%this");
                        found = Some((function, new_target, Some(scope.clone()), this_slot));
                        break;
                    }
                    borrowed.parent.clone()
                };
                cursor = next;
            }
            match found {
                Some(state) => state,
                None => {
                    let function = self.frames[top].function_value(&self.vm_stack);
                    let new_target = self.frames[top].new_target_value();
                    (function, new_target, None, None)
                }
            }
        };
        let parent = match &function {
            Value::Object(object) => object
                .borrow()
                .prototype_or(&self.intrinsics)
                .map(Value::Object),
            _ => None,
        };
        let Some(parent) = parent.filter(Self::is_constructor) else {
            return Err(self.type_error("super constructor is unavailable"));
        };
        let this = self.construct(parent, arguments, Some(new_target))?;
        let already_bound = if let (Some(scope), Some(slot)) = (&ctor_scope, this_slot) {
            !matches!(scope.borrow().slots[slot], Value::Uninitialized)
        } else {
            !matches!(self.frames[top].this, Value::Uninitialized)
        };
        if already_bound {
            return Err(self.reference_error("super constructor may only be called once"));
        }
        if let (Some(scope), Some(slot)) = (&ctor_scope, this_slot) {
            scope.borrow_mut().slots[slot] = this.clone();
            for frame in self.frames.iter_mut().rev() {
                if frame.scope.is_some() {
                    let root = Self::scope_at(frame, frame.scopes);
                    if &root == scope {
                        frame.this = this.clone();
                    }
                }
            }
        }
        if is_direct || self.frames[top].is_eval() {
            for frame in self.frames[frame_floor..].iter_mut().rev() {
                frame.this = this.clone();
                if !frame.is_eval() {
                    break;
                }
            }
        }
        if let Some(closure) = Self::closure_of(&function) {
            self.initialize_fields(&closure, &this)?;
        }
        self.vm_stack.push(this);
        Ok(None)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn step_tail_call(
        &mut self,
        op: Op,
        frame_floor: usize,
    ) -> Result<Option<RunResult>, ScriptError> {
        self.steps += 1;
        // run safepoint while this, callee and arguments are still rooted on vm_stack
        if (self.steps & 1023) == 0 {
            self.hit_safepoint(false)?;
        }
        let arguments = match op {
            Op::TailCallMethod(count) | Op::TailCallEval(count) => {
                self.pop_arguments(count as usize)
            }
            Op::TailCallMethodSpread | Op::TailCallEvalSpread => match self.pop() {
                Value::Array(array) => array.borrow().iter().cloned().map(Value::filled).collect(),
                _ => Vec::new(),
            },
            _ => unreachable!("non-tail-call op"),
        };
        let callee = self.pop();
        let this = self.pop();
        if matches!(op, Op::TailCallEval(_) | Op::TailCallEvalSpread) {
            let direct = matches!(
                callee.resolve(),
                Value::Object(ref object)
                    if ObjectHandle::ptr_eq(object, &self.intrinsics.eval_function)
            );
            if direct {
                return match arguments.into_iter().next() {
                    Some(Value::String(source)) => self.direct_eval(&source),
                    Some(script)
                        if let Some(source) = Self::trusted_text(&script, "TrustedScript") =>
                    {
                        self.direct_eval(&source)
                    }
                    first => {
                        self.vm_stack.push(first.unwrap_or(Value::Undefined));
                        Ok(None)
                    }
                };
            }
        }
        let top = self.frames.len() - 1;
        let eligible = {
            let frame = &self.frames[top];
            !frame.construct()
                && !frame.is_eval()
                && (frame.flags & FLAG_CALLBACK_REUSE) == 0
                && self.vm_handlers.len() == frame.handler_base as usize
        };
        if !eligible {
            return self.call_in_loop(callee, this, arguments);
        }
        let mut finished = self.frames.pop().expect("a frame is running");
        let saved_return_target = finished.return_target;
        truncate_stack(&mut self.vm_stack, finished.return_base);
        if self.vm_chains.len() > finished.chain_base as usize {
            self.vm_chains.truncate(finished.chain_base as usize);
        }
        if self.vm_pending.len() > finished.pending_base as usize {
            self.vm_pending.truncate(finished.pending_base as usize);
        }
        if self.vm_iters.len() > finished.iter_base as usize {
            self.vm_iters.truncate(finished.iter_base as usize);
        }
        let heap = unsafe { &*super::heap::heap_ptr(self.heap_id) };
        if finished.scopes > 0 {
            Self::restore_scopes_fast(heap, &mut finished, 0);
        }
        if (finished.flags & FLAG_OWNS_SCOPE) != 0
            && finished.escaped_scopes == 0
            && let Some(scope) = finished.scope.take()
        {
            heap.free_scope_fast(scope);
        }
        let _ = finished.fast_drop_keep_unique_code();
        match self.prepare_call(callee, this, arguments, None)? {
            Prepared::Done(value) => {
                if self.frames.len() == frame_floor {
                    return Ok(Some(RunResult::Return(value)));
                }
                self.vm_stack.push(value);
                Ok(None)
            }
            Prepared::Frame(mut frame) => {
                if self.frames.len() >= MAX_FRAMES {
                    return Err(self.range_error("Maximum call stack size exceeded"));
                }
                frame.return_target = saved_return_target;
                self.push_frame(frame);
                Ok(None)
            }
        }
    }

    fn call_in_loop(
        &mut self,
        callee: Value,
        this: Value,
        arguments: Vec<Value>,
    ) -> Result<Option<RunResult>, ScriptError> {
        match self.prepare_call(callee, this, arguments, None)? {
            Prepared::Done(value) => self.vm_stack.push(value),
            Prepared::Frame(frame) => {
                if self.frames.len() >= MAX_FRAMES {
                    return Err(self.range_error("Maximum call stack size exceeded"));
                }
                self.push_frame(frame);
            }
        }
        Ok(None)
    }

    fn construct_in_loop(
        &mut self,
        callee: Value,
        arguments: Vec<Value>,
        new_target: Option<Value>,
    ) -> Result<Option<RunResult>, ScriptError> {
        let new_target = new_target.unwrap_or_else(|| callee.clone());
        match self.prepare_construct(callee, arguments, new_target)? {
            Prepared::Done(value) => self.vm_stack.push(value),
            Prepared::Frame(frame) => {
                if self.frames.len() >= MAX_FRAMES {
                    return Err(self.range_error("Maximum call stack size exceeded"));
                }
                self.push_frame(frame);
            }
        }
        Ok(None)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn resolve_target(
        &mut self,
        top: usize,
        name: u32,
        depth: u16,
        _index: u16,
    ) -> Result<Value, ScriptError> {
        let key = self.frames[top].code.names[name as usize].clone();
        let scope = self.frames[top].scope.clone();
        match self.shadowing_loc(scope, &key, depth)? {
            Some(ShadowLoc::With(object)) => Ok(object),
            Some(ShadowLoc::Grown(level, slot)) => {
                let packed = (((slot as u32) << 16) | (level as u32)) as f64;
                Ok(Value::Binding(Rc::new(RefCell::new(Value::Number(packed)))))
            }
            None => {
                if depth == GLOBAL && self.frames[top].code.strict && !self.has_global_binding(&key)
                {
                    Ok(Value::Null)
                } else {
                    Ok(Value::Undefined)
                }
            }
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn typeof_global_value(&mut self, name: &str) -> Result<Value, ScriptError> {
        let is_lex = {
            let global = self.global.borrow();
            !global.lexicals.is_empty() && global.lexicals.contains(name)
        };
        if is_lex {
            let key = super::operations::global_lexical_key(name);
            let found = self.global.borrow().values.get(&key).cloned();
            return match found {
                Some(Value::Uninitialized) | None => {
                    Err(self
                        .reference_error(format!("Cannot access '{name}' before initialization")))
                }
                Some(value) => Ok(value.resolve()),
            };
        }
        if let Some(global_obj) = self.active_global_object() {
            let target = Value::Object(global_obj);
            if self.has_property(&target, name)? {
                return self.get_property(&target, name);
            }
            return Ok(self
                .frame_named_property(self.active_realm, name)
                .unwrap_or(Value::Undefined));
        }
        match self.get_global_accessor(name) {
            Some(value) => value,
            None => Ok(self.lookup_global(name).unwrap_or(Value::Undefined)),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn declare_global_lexical(&mut self, top: usize, name: u32) -> Result<(), ScriptError> {
        let name = self.frames[top].code.names[name as usize].to_string();
        let target = self.global_target();
        let restricted = self
            .own_property_of(&target, &name)?
            .is_some_and(|property| !property.configurable);
        if restricted {
            return Err(self.throw_error(
                "SyntaxError",
                format!("identifier '{name}' has already been declared"),
            ));
        }
        let key = super::operations::global_lexical_key(&name);
        let mut global = self.global.borrow_mut();
        global.lexicals.insert(name);
        global.values.insert(key, Value::Uninitialized);
        Ok(())
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn init_global_binding(
        &mut self,
        top: usize,
        name: u32,
        value: Value,
    ) -> Result<(), ScriptError> {
        let name = self.frames[top].code.names[name as usize].clone();
        let is_lex = self.global.borrow().lexicals.contains(&*name);
        if is_lex {
            let key = super::operations::global_lexical_key(&name);
            self.global.borrow_mut().values.insert(key, value);
            return Ok(());
        }
        let is_eval = self.frames[top].is_eval();
        if let Some(global_obj) = self.active_global_object() {
            let non_configurable = global_obj
                .borrow()
                .property(&name)
                .is_some_and(|property| !property.configurable);
            let mut obj = global_obj.borrow_mut();
            if non_configurable {
                if let Some(slot) = obj.slot_mut(&name) {
                    *slot = Slot::Data(value);
                }
            } else {
                obj.define(
                    name.to_string(),
                    Property {
                        slot: Slot::Data(value),
                        enumerable: true,
                        writable: true,
                        configurable: is_eval,
                    },
                );
            }
            return Ok(());
        }
        let mut global = self.global.borrow_mut();
        let non_configurable = global
            .accessors
            .get(&*name)
            .is_some_and(|property| !property.configurable);
        if non_configurable {
            if let Some(property) = global.accessors.get_mut(&*name) {
                property.slot = Slot::Data(value);
            }
        } else {
            global.values.remove(&*name);
            global.accessors.remove(&*name);
            global.hidden.remove(&*name);
            if is_eval {
                global.values.insert(name.to_string(), value);
            } else {
                global.accessors.insert(
                    name.to_string(),
                    Property {
                        slot: Slot::Data(value),
                        enumerable: true,
                        writable: true,
                        configurable: false,
                    },
                );
            }
        }
        Ok(())
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn declare_global_var(&mut self, top: usize, name: u32) {
        let name = self.frames[top].code.names[name as usize].clone();
        let is_eval = self.frames[top].is_eval();
        if let Some(global_obj) = self.active_global_object() {
            let mut obj = global_obj.borrow_mut();
            if obj.property(&name).is_none() {
                obj.define(
                    name.to_string(),
                    Property {
                        slot: Slot::Data(Value::Undefined),
                        enumerable: true,
                        writable: true,
                        configurable: is_eval,
                    },
                );
            }
            return;
        }
        let has_own = {
            let global = self.global.borrow();
            global.values.contains_key(&*name) || global.accessors.contains_key(&*name)
        } || self.member(Value::Window, &name).is_ok();
        if has_own {
            return;
        }
        let mut global = self.global.borrow_mut();
        if is_eval {
            global.values.insert(name.to_string(), Value::Undefined);
        } else {
            global.accessors.insert(
                name.to_string(),
                Property {
                    slot: Slot::Data(Value::Undefined),
                    enumerable: true,
                    writable: true,
                    configurable: false,
                },
            );
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn close_iterator_abrupt(&mut self, iterator: Value) {
        if let Value::ArrayIter(iter_slot) = iterator {
            let slot = iter_slot as usize;
            if slot < self.vm_iters.len() {
                self.vm_iters.truncate(slot);
            }
            return;
        }
        let saved = self.pending_exception.take();
        if self.iterator_close(&iterator).is_err() {
            self.pending_exception = None;
        }
        self.pending_exception = saved;
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn close_iterator_pending(&mut self, top: usize, iterator: Value) -> Result<(), ScriptError> {
        let pending_base = self.frames[top].pending_base as usize;
        let is_throw = self.vm_pending.len() > pending_base
            && matches!(self.vm_pending.last(), Some(Pending::Throw(_)));
        if is_throw {
            self.close_iterator_abrupt(iterator);
            return Ok(());
        }
        if let Value::ArrayIter(iter_slot) = iterator {
            let slot = iter_slot as usize;
            if slot < self.vm_iters.len() {
                self.vm_iters.truncate(slot);
            }
        } else {
            self.iterator_close(&iterator)?;
        }
        Ok(())
    }

    // ---- generators ----

    fn suspend_frame(
        &mut self,
        frame_floor: usize,
        value: Value,
        raw: bool,
    ) -> Result<Option<RunResult>, ScriptError> {
        if self.frames.len() != frame_floor + 1 {
            return Err(runtime_error("yield outside a resumable frame"));
        }
        let mut frame = self.frames.pop().expect("generator frame");
        let mut saved = self.vm_stack.split_off(frame.stack_base);
        truncate_stack(&mut self.vm_stack, frame.return_base);
        // materialize inline array iterators before suspending so vm_iters stays LIFO
        for value in &mut saved {
            if let Value::ArrayIter(iter_slot) = *value {
                let VmIter(array, index) = self.vm_iters[iter_slot as usize].clone();
                let state = if index == u32::MAX {
                    VmIterator::Done
                } else {
                    VmIterator::Array {
                        array,
                        index: index as usize,
                    }
                };
                *value = Value::VmIterator(Rc::new(RefCell::new(state)));
            }
        }
        self.vm_iters.truncate(frame.iter_base as usize);
        let handlers = self.vm_handlers.split_off(frame.handler_base as usize);
        let chains = self.vm_chains.split_off(frame.chain_base as usize);
        let pending = self.vm_pending.split_off(frame.pending_base as usize);
        let extra = frame.extra_mut();
        extra.saved_stack = saved;
        extra.handlers = handlers;
        extra.chains = chains;
        extra.pending = pending;
        let frame = Box::new(frame);
        Ok(Some(if raw {
            RunResult::YieldRaw(value, frame)
        } else {
            RunResult::Yield(value, frame)
        }))
    }

    fn make_generator(
        &mut self,
        function: &Value,
        closure: &Rc<Closure>,
        frame: Frame,
    ) -> Result<Value, ScriptError> {
        let default_proto = if closure.code.is_async {
            self.intrinsics.async_generator_prototype.clone()
        } else {
            self.intrinsics.generator_prototype.clone()
        };
        let generator = if closure.code.is_async {
            let data = Rc::new(RefCell::new(AsyncGeneratorData {
                state: GeneratorState::SuspendedStart(Box::new(frame)),
                queue: VecDeque::new(),
                awaiting: false,
            }));
            new_object(JsObject::with_prototype(
                Some(default_proto.clone()),
                ObjectClass::AsyncGenerator(data),
            ))
        } else {
            let state = Rc::new(RefCell::new(GeneratorState::SuspendedStart(Box::new(
                frame,
            ))));
            new_object(JsObject::with_prototype(
                Some(default_proto.clone()),
                ObjectClass::Generator(state),
            ))
        };
        // root the generator while reading function.prototype so a getter cannot collect the frame
        let root_base = self.temp_roots.len();
        self.temp_roots.push(Value::Object(generator.clone()));
        let proto_val = self.get_property(function, "prototype");
        self.temp_roots.truncate(root_base);
        let prototype = match proto_val? {
            Value::Object(prototype) => Some(prototype),
            Value::Array(array) => Some(self.array_prototype_wrapper(&array)),
            _ => None,
        };
        if let Some(prototype) = prototype {
            generator.borrow_mut().prototype = Some(prototype);
        }
        Ok(Value::Object(generator))
    }

    // runs a generator to its next yield; the result is an iterator result object
    pub(super) fn generator_resume(
        &mut self,
        state: &Rc<RefCell<GeneratorState>>,
        mode: ResumeMode,
        value: Value,
    ) -> Result<Value, ScriptError> {
        let current = std::mem::replace(&mut *state.borrow_mut(), GeneratorState::Executing);
        let (mut frame, started) = match current {
            GeneratorState::Executing => {
                *state.borrow_mut() = GeneratorState::Executing;
                return Err(self.type_error("generator is already running"));
            }
            GeneratorState::Completed => {
                *state.borrow_mut() = GeneratorState::Completed;
                return match mode {
                    ResumeMode::Next => Ok(self.iterator_result(Value::Undefined, true)),
                    ResumeMode::Return => Ok(self.iterator_result(value, true)),
                    ResumeMode::Throw => Err(self.throw_value(value)),
                };
            }
            GeneratorState::SuspendedStart(frame) => (frame, false),
            GeneratorState::Suspended(frame) => (frame, true),
        };
        if !started {
            match mode {
                ResumeMode::Next => {}
                ResumeMode::Return => {
                    *state.borrow_mut() = GeneratorState::Completed;
                    return Ok(self.iterator_result(value, true));
                }
                ResumeMode::Throw => {
                    *state.borrow_mut() = GeneratorState::Completed;
                    return Err(self.throw_value(value));
                }
            }
        } else {
            frame.extra_mut().resume = Some((mode, value));
        }
        let realm = self.frame_realm_of(&frame);
        match self.with_realm(realm, |runtime| runtime.run(*frame)) {
            Ok(RunResult::Yield(value, frame)) => {
                *state.borrow_mut() = GeneratorState::Suspended(frame);
                Ok(self.iterator_result(value, false))
            }
            Ok(RunResult::YieldRaw(result, frame)) => {
                *state.borrow_mut() = GeneratorState::Suspended(frame);
                Ok(result)
            }
            Ok(RunResult::Return(value)) => {
                *state.borrow_mut() = GeneratorState::Completed;
                Ok(self.iterator_result(value, true))
            }
            Ok(RunResult::Await(..)) => {
                *state.borrow_mut() = GeneratorState::Completed;
                Err(runtime_error("await in a synchronous generator"))
            }
            Err(error) => {
                *state.borrow_mut() = GeneratorState::Completed;
                Err(error)
            }
        }
    }

    // ---- async functions ----

    fn start_async(&mut self, frame: Frame) -> Result<Value, ScriptError> {
        let promise = new_promise(PromiseOutcome::Pending);
        let state = Rc::new(RefCell::new(AsyncFunctionData {
            realm: self.active_realm,
            frame: Some(Box::new(frame)),
            promise: promise.clone(),
            generator: None,
            await_return: false,
        }));
        self.async_step(&state, None)?;
        Ok(Value::Promise(promise))
    }

    // runs an async function until it awaits or finishes, settling its promise at the end
    pub(super) fn async_step(
        &mut self,
        state: &Rc<RefCell<AsyncFunctionData>>,
        resume: Option<(ResumeMode, Value)>,
    ) -> Result<(), ScriptError> {
        let Some(mut frame) = state.borrow_mut().frame.take() else {
            return Ok(());
        };
        if resume.is_some() {
            frame.extra_mut().resume = resume;
        }
        let promise = state.borrow().promise.clone();
        let root_base = self.temp_roots.len();
        self.temp_roots.push(Value::Promise(promise.clone()));
        let run_result = self.run(*frame);
        self.temp_roots.truncate(root_base);
        match run_result {
            Ok(RunResult::Return(value)) => {
                self.resolve_promise(&promise, value)?;
            }
            Ok(RunResult::Await(value, frame)) => {
                state.borrow_mut().frame = Some(frame);
                if let Err(error) = self.await_then_resume(value, state.clone()) {
                    let reason = self.take_thrown(error);
                    self.async_step(state, Some((ResumeMode::Throw, reason)))?;
                }
            }
            Ok(RunResult::Yield(..) | RunResult::YieldRaw(..)) => {
                self.settle_promise(
                    &promise,
                    PromiseOutcome::Rejected(Value::String(
                        "yield in an async function".to_string().into(),
                    )),
                );
            }
            Err(error) => {
                let reason = self.take_thrown(error);
                self.settle_promise(&promise, PromiseOutcome::Rejected(reason));
            }
        }
        Ok(())
    }

    // subscribes a suspended async frame to a value, resuming it as a microtask
    pub(super) fn await_then_resume(
        &mut self,
        value: Value,
        state: Rc<RefCell<AsyncFunctionData>>,
    ) -> Result<(), ScriptError> {
        let promise = match self.promise_resolve_intrinsic(value)? {
            Value::Promise(promise) => promise,
            other => self.fulfilled_promise(other),
        };
        let fulfilled = Value::builtin(Builtin::native(Native::AsyncResume(
            AsyncResumeHandle(state.clone()),
            false,
        )));
        let rejected = Value::builtin(Builtin::native(Native::AsyncResume(
            AsyncResumeHandle(state),
            true,
        )));
        self.promise_then(promise, Some(&fulfilled), Some(&rejected))?;
        Ok(())
    }

    // ---- async generators ----

    pub(super) fn async_generator_enqueue(
        &mut self,
        data: &Rc<RefCell<AsyncGeneratorData>>,
        mode: ResumeMode,
        value: Value,
    ) -> Result<Value, ScriptError> {
        let promise = new_promise(PromiseOutcome::Pending);
        data.borrow_mut().queue.push_back(AsyncGeneratorRequest {
            mode,
            value,
            promise: promise.clone(),
        });
        let idle = matches!(
            data.borrow().state,
            GeneratorState::SuspendedStart(_)
                | GeneratorState::Suspended(_)
                | GeneratorState::Completed
        ) && !data.borrow().awaiting;
        if idle {
            self.async_generator_drain(data)?;
        }
        Ok(Value::Promise(promise))
    }

    fn async_generator_drain(
        &mut self,
        data: &Rc<RefCell<AsyncGeneratorData>>,
    ) -> Result<(), ScriptError> {
        loop {
            let Some(request) = data.borrow_mut().queue.pop_front() else {
                return Ok(());
            };
            let state = std::mem::replace(&mut data.borrow_mut().state, GeneratorState::Executing);
            let (frame, started) = match state {
                GeneratorState::Completed => {
                    data.borrow_mut().state = GeneratorState::Completed;
                    match request.mode {
                        ResumeMode::Next => {
                            let result = self.iterator_result(Value::Undefined, true);
                            self.settle_promise(
                                &request.promise,
                                PromiseOutcome::Fulfilled(result),
                            );
                        }
                        ResumeMode::Return => {
                            let result = self.iterator_result(request.value, true);
                            self.settle_promise(
                                &request.promise,
                                PromiseOutcome::Fulfilled(result),
                            );
                        }
                        ResumeMode::Throw => {
                            self.settle_promise(
                                &request.promise,
                                PromiseOutcome::Rejected(request.value),
                            );
                        }
                    }
                    continue;
                }
                GeneratorState::Executing => return Ok(()),
                GeneratorState::SuspendedStart(frame) => (frame, false),
                GeneratorState::Suspended(frame) => (frame, true),
            };
            data.borrow_mut().queue.push_front(AsyncGeneratorRequest {
                mode: request.mode,
                value: Value::Undefined,
                promise: request.promise.clone(),
            });
            let resume = if started && request.mode == ResumeMode::Return {
                // await the return value before resuming the suspended async generator
                data.borrow_mut().awaiting = true;
                let promise = new_promise(PromiseOutcome::Pending);
                let state = Rc::new(RefCell::new(AsyncFunctionData {
                    realm: self.active_realm,
                    frame: Some(frame),
                    promise,
                    generator: Some(data.clone()),
                    await_return: true,
                }));
                if let Err(error) = self.await_then_resume(request.value, state.clone()) {
                    let reason = self.take_thrown(error);
                    data.borrow_mut().awaiting = false;
                    if let Some(frame) = state.borrow_mut().frame.take() {
                        self.async_generator_run(data, *frame, Some((ResumeMode::Throw, reason)))?;
                    }
                }
                if data.borrow().awaiting {
                    return Ok(());
                }
                continue;
            } else if started {
                Some((request.mode, request.value))
            } else if request.mode != ResumeMode::Next {
                data.borrow_mut().queue.pop_front();
                data.borrow_mut().state = GeneratorState::Completed;
                match request.mode {
                    ResumeMode::Return => {
                        let result = self.iterator_result(request.value, true);
                        self.settle_promise(&request.promise, PromiseOutcome::Fulfilled(result));
                    }
                    _ => self
                        .settle_promise(&request.promise, PromiseOutcome::Rejected(request.value)),
                }
                continue;
            } else {
                None
            };
            self.async_generator_run(data, *frame, resume)?;
            if data.borrow().awaiting {
                return Ok(());
            }
        }
    }

    pub(super) fn async_generator_run(
        &mut self,
        data: &Rc<RefCell<AsyncGeneratorData>>,
        mut frame: Frame,
        resume: Option<(ResumeMode, Value)>,
    ) -> Result<(), ScriptError> {
        if resume.is_some() {
            frame.extra_mut().resume = resume;
        }
        let realm = self.frame_realm_of(&frame);
        let outcome = self.with_realm(realm, |runtime| runtime.run(frame));
        let request = data.borrow_mut().queue.pop_front();
        match outcome {
            Ok(RunResult::Yield(value, frame)) => {
                data.borrow_mut().state = GeneratorState::Suspended(frame);
                if let Some(request) = request {
                    let result = self.iterator_result(value, false);
                    self.settle_promise(&request.promise, PromiseOutcome::Fulfilled(result));
                }
            }
            Ok(RunResult::YieldRaw(result, frame)) => {
                data.borrow_mut().state = GeneratorState::Suspended(frame);
                if let Some(request) = request {
                    self.settle_promise(&request.promise, PromiseOutcome::Fulfilled(result));
                }
            }
            Ok(RunResult::Return(value)) => {
                data.borrow_mut().state = GeneratorState::Completed;
                if let Some(request) = request {
                    let result = self.iterator_result(value, true);
                    self.settle_promise(&request.promise, PromiseOutcome::Fulfilled(result));
                }
            }
            Ok(RunResult::Await(value, frame)) => {
                // the request stays at the head of the queue until the frame yields
                if let Some(request) = request {
                    data.borrow_mut().queue.push_front(request);
                }
                data.borrow_mut().awaiting = true;
                let promise = new_promise(PromiseOutcome::Pending);
                let state = Rc::new(RefCell::new(AsyncFunctionData {
                    realm: self.active_realm,
                    frame: Some(frame),
                    promise,
                    generator: Some(data.clone()),
                    await_return: false,
                }));
                if let Err(error) = self.await_then_resume(value, state.clone()) {
                    let reason = self.take_thrown(error);
                    data.borrow_mut().awaiting = false;
                    if let Some(frame) = state.borrow_mut().frame.take() {
                        self.async_generator_run(data, *frame, Some((ResumeMode::Throw, reason)))?;
                    }
                }
            }
            Err(error) => {
                data.borrow_mut().state = GeneratorState::Completed;
                let reason = self.take_thrown(error);
                if let Some(request) = request {
                    self.settle_promise(&request.promise, PromiseOutcome::Rejected(reason));
                }
            }
        }
        Ok(())
    }

    // the realm of the function a suspended frame runs
    fn frame_realm_of(&self, frame: &Frame) -> u16 {
        match &frame.function {
            Value::Object(function) => self.object_realm(function),
            _ => self.active_realm,
        }
    }

    // resumes a suspended async frame after the awaited promise settled
    pub(super) fn async_resume(
        &mut self,
        state: &Rc<RefCell<AsyncFunctionData>>,
        value: Value,
        rejected: bool,
    ) -> Result<(), ScriptError> {
        let realm = state.borrow().realm;
        if realm != self.active_realm {
            return self.with_realm(realm, |runtime| {
                runtime.async_resume(state, value, rejected)
            });
        }
        let mode = if rejected {
            ResumeMode::Throw
        } else if state.borrow().await_return {
            ResumeMode::Return
        } else {
            ResumeMode::Next
        };
        let generator = state.borrow().generator.clone();
        match generator {
            Some(data) => {
                let Some(frame) = state.borrow_mut().frame.take() else {
                    return Ok(());
                };
                data.borrow_mut().awaiting = false;
                self.async_generator_run(&data, *frame, Some((mode, value)))?;
                if !data.borrow().awaiting {
                    self.async_generator_drain(&data)?;
                }
                Ok(())
            }
            None => self.async_step(state, Some((mode, value))),
        }
    }
}

pub(super) enum Prepared {
    Done(Value),
    Frame(Frame),
}

pub(super) enum DelegateResult {
    Yielded(Value),
    YieldRaw(Value),
    Done(Value),
    Returned(Value),
}

impl Frame {
    #[allow(clippy::too_many_arguments)]
    fn new(
        code: Rc<Code>,
        closure: Option<Rc<Closure>>,
        scope: Option<ScopeRef>,
        this: Value,
        new_target: Value,
        function: Value,
        arguments: Vec<Value>,
    ) -> Self {
        let extra = (!matches!(new_target, Value::Undefined) || !arguments.is_empty()).then(|| {
            Box::new(FrameExtra {
                new_target,
                arguments,
                ..FrameExtra::default()
            })
        });
        Frame {
            pc: code.entry,
            code,
            closure,
            reg_base: 0,
            stack_base: 0,
            return_base: 0,
            return_target: std::ptr::null(),
            handler_base: 0,
            chain_base: 0,
            pending_base: 0,
            iter_base: 0,
            scope,
            this,
            function,
            scopes: 0,
            escaped_scopes: 0,
            flags: 0,
            extra,
        }
    }
}

// `s = s + t` and `s += t` on a register: the register is written next with the sum, so the
// string it holds is let go of first, which leaves the operand the one handle to it and lets
// the sum grow it in place instead of copying it
pub(super) fn release_append_target(left: &Value, slot: &mut Value) {
    if let (Value::String(operand), Value::String(held)) = (left, &*slot)
        && JsStr::ptr_eq(operand, held)
        && operand.handles() == 2
        // a sum that may prove too long leaves the register as it was
        && operand.len() <= MAX_JOINED_STRING_BYTES / 2
    {
        *slot = Value::Undefined;
    }
}

// what answers for a name ahead of its compiled binding
enum Shadow {
    With(Value),
    Grown(ScopeRef, usize),
}

enum ShadowLoc {
    With(Value),
    Grown(u16, u16),
}

// a wrapper so an async resumption can sit inside the Builtin enum
#[derive(Clone)]
pub(super) struct AsyncResumeHandle(pub(super) Rc<RefCell<AsyncFunctionData>>);

impl fmt::Debug for AsyncResumeHandle {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("AsyncResume")
    }
}

impl PartialEq for AsyncResumeHandle {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

#[cfg(test)]
#[test]
fn a_scope_keeps_no_room_for_eval_names_until_an_eval_adds_one() {
    assert_eq!(std::mem::size_of::<Scope>(), 48);
}

#[cfg(test)]
#[test]
fn parameter_tdz_sync_generators_compound_assign_and_restricted_props() {
    let document =
        crate::dom::Document::parse(r#"<p id="out"></p>"#).expect("document should parse");
    let document = Rc::new(RefCell::new(document));
    let mut runtime = ScriptRuntime::new(document.clone());
    runtime
        .execute(
            r#"
            const seen = [];
            try { (function (a = b, b = 1) {})(); } catch (e) { seen.push(e.name); }
            seen.push((function (a, b = arguments[0]) { return b; })(7));
            let genBodyRan = false;
            function* badGen(a = (() => { throw new RangeError("sync"); })()) { genBodyRan = true; yield a; }
            try { badGen(); } catch (e) { seen.push(e.name, genBodyRan); }
            function* okGen(a = 5) { genBodyRan = true; yield a; }
            const g1 = okGen();
            seen.push(genBodyRan, g1.return(9).value, genBodyRan);
            const g2 = okGen();
            seen.push(g2.next().value, genBodyRan);
            try { (function (p = eval("var arguments")) {})(); } catch (e) { seen.push(e.name); }
            seen.push(((p = eval("var arguments = 'ok'")) => arguments)());
            let keyRead = false;
            const key = { toString() { keyRead = true; return "k"; } };
            try { null[key] += 1; } catch (e) { seen.push(e.name, keyRead); }
            const obj = { x: 10 };
            with (obj) { x += (delete obj.x, 5); }
            seen.push(obj.x);
            const del = { get x() { delete this.x; return 2; } };
            with (del) {
                (function () {
                    "use strict";
                    try { x += 1; seen.push("ok"); } catch (e) { seen.push(e.name); }
                })();
            }
            const cd = Object.getOwnPropertyDescriptor(Function.prototype, "caller");
            const ad = Object.getOwnPropertyDescriptor(Function.prototype, "arguments");
            seen.push(cd.get === cd.set, cd.get === ad.get);
            function sloppy() { return sloppy.caller; }
            seen.push(sloppy());
            try { (function () { "use strict"; }).caller; } catch (e) { seen.push(e.name); }
            document.getElementById("out").textContent = seen.join("|");
            "#,
        )
        .expect("script should run");
    let out = document.borrow().find_element_by_id("out").unwrap();
    assert_eq!(
        document.borrow().element_text_content(out).as_deref(),
        Some(
            "ReferenceError|7|RangeError|false|false|9|false|5|true|SyntaxError|ok|TypeError|false|15|ReferenceError|true|true||TypeError"
        )
    );
}

#[test]
fn strict_tail_calls_run_without_growing_the_stack() {
    let document =
        crate::dom::Document::parse(r#"<p id="out"></p>"#).expect("document should parse");
    let document = Rc::new(RefCell::new(document));
    let mut runtime = ScriptRuntime::new(document.clone());
    runtime
        .execute(
            r#"
            function makeNonEval() {
                var eval = function(n) {
                    "use strict";
                    return n === 0 && "done" || eval(n - 1);
                };
                return eval;
            }
            var nonEval = makeNonEval();
            "#,
        )
        .expect("setup should run");
    runtime
        .execute(
            r#"
            "use strict";
            function down(n, acc) {
                if (n === 0) return acc;
                return down(n - 1, acc + 1);
            }
            const arrowDown = (n, acc) => n === 0 ? acc : arrowDown(n - 1, acc + 1);
            const obj = {
                step(n) {
                    return n <= 0 ? "ok" : (0, this.step(n - 1));
                }
            };
            function tag(parts, n) {
                return n <= 0 ? parts[0] : tag`hit${n - 1}`;
            }
            function tryFin(n) {
                if (n === 0) return 42;
                try { throw 1; } catch (_) {} finally { return tryFin(n - 1); }
            }
            function nullish(n) {
                return (n === 0 ? "zero" : null) ?? nullish(n - 1);
            }
            function spreadDown(...args) {
                if (args[0] === 0) return args[1];
                return spreadDown(...[args[0] - 1, args[1] + 1]);
            }
            document.getElementById("out").textContent = [
                down(15000, 0),
                arrowDown(15000, 0),
                obj.step(15000),
                tag`hit${15000}`,
                tryFin(15000),
                nonEval(15000),
                nullish(15000),
                spreadDown(15000, 0),
            ].join("|");
            "#,
        )
        .expect("script should run");
    let out = document.borrow().find_element_by_id("out").unwrap();
    assert_eq!(
        document.borrow().element_text_content(out).as_deref(),
        Some("15000|15000|ok|hit|42|done|zero|15000")
    );
}
