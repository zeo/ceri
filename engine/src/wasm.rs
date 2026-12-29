use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::shared_bytes::{
    AtomicOp, Budget, Reservation, STORES, SharedBytes, WaitOutcome, plain_atomic,
};

static NEXT_MODULE_ID: AtomicU64 = AtomicU64::new(1);

thread_local! {
    // tracks total call depth across reentrant host->wasm->host invocations on this thread
    static WASM_CALL_DEPTH: Cell<usize> = const { Cell::new(0) };
    // tracks remaining execution fuel across reentrant host->wasm->host calls when active
    static WASM_ACTIVE_FUEL: Cell<Option<u64>> = const { Cell::new(None) };
}

struct HostCallGuard {
    prev_depth: usize,
    prev_fuel: Option<u64>,
}

impl HostCallGuard {
    fn enter(next_depth: usize, fuel: u64) -> Self {
        let prev_depth = WASM_CALL_DEPTH.with(|cell| cell.replace(next_depth));
        let prev_fuel = WASM_ACTIVE_FUEL.with(|cell| cell.replace(Some(fuel)));
        Self {
            prev_depth,
            prev_fuel,
        }
    }

    fn remaining_fuel(&self) -> Option<u64> {
        WASM_ACTIVE_FUEL.with(Cell::get)
    }
}

impl Drop for HostCallGuard {
    fn drop(&mut self) {
        WASM_CALL_DEPTH.with(|cell| cell.set(self.prev_depth));
        WASM_ACTIVE_FUEL.with(|cell| cell.set(self.prev_fuel));
    }
}

const MAX_WASM_BYTES: usize = 32 * 1024 * 1024;
const MAX_WASM_VECTOR: u32 = 100_000;
const MAX_WASM_FUNCTIONS: usize = 64_000;
const MAX_WASM_LOCALS: usize = 50_000;
const MAX_WASM_ARITY: u32 = 1_000;
const MAX_FUNCTION_BYTES: usize = 7_654_321;
const MAX_MODULE_ELEMENTS: usize = 1_000_000;
const MAX_MODULE_LOCALS: usize = 4_000_000;
const MAX_MODULE_INSTRUCTIONS: usize = 12_000_000;
static COMPILED_BYTES: Budget = Budget::new(if usize::BITS >= 64 {
    512 << 20
} else {
    128 << 20
});
const MAX_WASM_CALL_DEPTH: usize = 256;
const MAX_WASM_STACK: usize = 1_000_000;
const MAX_WASM_TABLES: usize = 100;
const MAX_WASM_TABLE_ELEMENTS: u32 = 100_000;
const MAX_WASM_MEMORY_PAGES: u32 = if usize::BITS >= 64 { 12_288 } else { 1024 };
const SPEC_MAX_MEMORY_PAGES: u32 = 65_536;
const PAGE_SIZE: usize = 65_536;
pub(crate) const DEFAULT_WASM_FUEL: u64 = 50_000_000;

const WEB_WINDOW: Duration = Duration::from_secs(20);
const WEB_FUEL_PER_MS: u64 = 60_000;
const WEB_FUEL: u64 = WEB_WINDOW.as_millis() as u64 * WEB_FUEL_PER_MS;

thread_local! {
    static WEB_CALL: Cell<Option<WebCall>> = const { Cell::new(None) };
}

#[derive(Clone, Copy)]
struct WebCall {
    deadline: Instant,
    credit: u64,
}

struct WebCallGuard;

impl Drop for WebCallGuard {
    fn drop(&mut self) {
        WEB_CALL.set(None);
    }
}

impl WebCall {
    fn start(now: Instant) -> Self {
        Self {
            deadline: now + WEB_WINDOW,
            credit: 0,
        }
    }

    // an idle worker may serve many tasks in one call, but a busy loop never earns time
    fn waited(&mut self, start: Instant, end: Instant) {
        let idle = end.saturating_duration_since(start);
        if idle < Duration::from_millis(1) || start >= self.deadline {
            return;
        }
        let earned = idle.min(WEB_WINDOW);
        let left = self.deadline.duration_since(start);
        self.deadline = end + (left + earned).min(WEB_WINDOW);
        self.credit = (self.credit + earned.as_millis() as u64 * WEB_FUEL_PER_MS).min(WEB_FUEL);
    }
}

#[inline(never)]
fn poll_execution(fuel: &mut u64) -> Result<(), String> {
    if crate::host::interrupt::stopped() {
        return Err(EXECUTION_STOPPED.to_string());
    }
    if let Some(mut call) = WEB_CALL.get() {
        if Instant::now() >= call.deadline {
            return Err("WebAssembly execution time limit exceeded".to_string());
        }
        if *fuel == 0 && WASM_ACTIVE_FUEL.get().is_none() {
            *fuel = std::mem::take(&mut call.credit);
            WEB_CALL.set(Some(call));
        }
        crate::host::between::pause();
    }
    if *fuel == 0 {
        return Err("WebAssembly execution fuel exhausted".to_string());
    }
    Ok(())
}
const CANON_F32_NAN: u32 = 0x7FC0_0000;
const CANON_F64_NAN: u64 = 0x7FF8_0000_0000_0000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ValueType {
    I32,
    I64,
    F32,
    F64,
    V128,
    FuncRef,
    ExternRef,
}

impl ValueType {
    fn is_ref(self) -> bool {
        matches!(self, Self::FuncRef | Self::ExternRef)
    }
}

#[derive(Clone)]
pub(crate) struct FuncRef(Rc<TableEntry>);

impl std::fmt::Debug for FuncRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "FuncRef({}:{})", self.0.owner_id, self.0.func_index)
    }
}

impl PartialEq for FuncRef {
    fn eq(&self, other: &Self) -> bool {
        self.0.owner_id == other.0.owner_id && self.0.func_index == other.0.func_index
    }
}

#[derive(Clone, Debug)]
pub(crate) enum Val {
    I32(i32),
    I64(i64),
    F32(f32),
    F64(f64),
    V128([u8; 16]),
    FuncRef(Option<FuncRef>),
    ExternRef(Option<u64>),
}

impl Val {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn val_type(&self) -> ValueType {
        match self {
            Self::I32(_) => ValueType::I32,
            Self::I64(_) => ValueType::I64,
            Self::F32(_) => ValueType::F32,
            Self::F64(_) => ValueType::F64,
            Self::V128(_) => ValueType::V128,
            Self::FuncRef(_) => ValueType::FuncRef,
            Self::ExternRef(_) => ValueType::ExternRef,
        }
    }

    pub(crate) fn default_for(value_type: ValueType) -> Self {
        match value_type {
            ValueType::I32 => Self::I32(0),
            ValueType::I64 => Self::I64(0),
            ValueType::F32 => Self::F32(0.0),
            ValueType::F64 => Self::F64(0.0),
            ValueType::V128 => Self::V128([0; 16]),
            ValueType::FuncRef => Self::FuncRef(None),
            ValueType::ExternRef => Self::ExternRef(None),
        }
    }
}

impl PartialEq for Val {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::I32(a), Self::I32(b)) => a == b,
            (Self::I64(a), Self::I64(b)) => a == b,
            (Self::F32(a), Self::F32(b)) => a.to_bits() == b.to_bits(),
            (Self::F64(a), Self::F64(b)) => a.to_bits() == b.to_bits(),
            (Self::V128(a), Self::V128(b)) => a == b,
            (Self::FuncRef(a), Self::FuncRef(b)) => a == b,
            (Self::ExternRef(a), Self::ExternRef(b)) => a == b,
            _ => false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FuncType {
    pub(crate) params: Arc<[ValueType]>,
    pub(crate) results: Arc<[ValueType]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Limits {
    pub(crate) min: u32,
    pub(crate) max: Option<u32>,
}

impl Limits {
    fn matches(&self, required: &Self) -> bool {
        if self.min < required.min {
            return false;
        }
        match (self.max, required.max) {
            (_, None) => true,
            (Some(actual), Some(expected)) => actual <= expected,
            (None, Some(_)) => false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct GlobalType {
    pub(crate) value_type: ValueType,
    pub(crate) mutable: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MemoryType {
    pub(crate) limits: Limits,
    pub(crate) shared: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TableType {
    pub(crate) elem_type: ValueType,
    pub(crate) limits: Limits,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) enum ExportKind {
    Function(u32),
    Table(u32),
    Memory(u32),
    Global(u32),
}

const OUT_OF_BOUNDS: &str = "WebAssembly memory access out of bounds";
pub(crate) const EXECUTION_STOPPED: &str = "WebAssembly execution ended with its thread";

#[derive(Debug)]
pub(crate) struct Memory {
    reservation: Reservation,
    // left empty by a shared memory, so its accesses miss here and go on to the store
    data: Vec<u8>,
    max_pages: Option<u32>,
    shared: Option<Arc<SharedBytes>>,
}

impl Memory {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn new(limits: Limits) -> Result<Self, String> {
        let bytes = Self::initial_bytes(limits)?;
        let mut memory = Self {
            reservation: STORES.reservation(),
            data: Vec::new(),
            max_pages: limits.max,
            shared: None,
        };
        if !memory.resize(bytes) {
            return Err("WebAssembly memory allocation failed".to_string());
        }
        Ok(memory)
    }

    fn resize(&mut self, len: usize) -> bool {
        let extra = len - self.data.len();
        if !self.reservation.grow(extra) {
            return false;
        }
        if self.data.try_reserve_exact(extra).is_err() {
            self.reservation.release(extra);
            return false;
        }
        self.data.resize(len, 0);
        true
    }

    // a shared memory never moves, so the room for its maximum is taken at once
    pub(crate) fn new_shared(limits: Limits) -> Result<Self, String> {
        let byte_len = Self::initial_bytes(limits)?;
        let max = limits
            .max
            .ok_or_else(|| "shared WebAssembly memory must declare a maximum".to_string())?;
        let capacity = max.min(MAX_WASM_MEMORY_PAGES) as usize * PAGE_SIZE;
        let store = SharedBytes::new(byte_len, capacity)
            .ok_or_else(|| "WebAssembly shared memory allocation failed".to_string())?;
        Ok(Self::from_shared(store, max))
    }

    // another handle on a shared memory, for the thread its store was sent to
    pub(crate) fn from_shared(store: Arc<SharedBytes>, max_pages: u32) -> Self {
        Self {
            reservation: STORES.reservation(),
            data: Vec::new(),
            max_pages: Some(max_pages),
            shared: Some(store),
        }
    }

    fn of_type(ty: MemoryType) -> Result<Self, String> {
        if ty.shared {
            Self::new_shared(ty.limits)
        } else {
            Self::new(ty.limits)
        }
    }

    fn initial_bytes(limits: Limits) -> Result<usize, String> {
        if limits.min > SPEC_MAX_MEMORY_PAGES
            || limits.max.is_some_and(|max| max > SPEC_MAX_MEMORY_PAGES)
        {
            return Err("WebAssembly memory size exceeds the 65536-page spec limit".to_string());
        }
        if limits.max.is_some_and(|max| limits.min > max) {
            return Err("WebAssembly memory minimum exceeds maximum".to_string());
        }
        if limits.min > MAX_WASM_MEMORY_PAGES {
            return Err(format!(
                "WebAssembly memory request of {} pages exceeds host limit of {MAX_WASM_MEMORY_PAGES}",
                limits.min
            ));
        }
        (limits.min as usize)
            .checked_mul(PAGE_SIZE)
            .ok_or_else(|| "WebAssembly memory size overflowed".to_string())
    }

    pub(crate) fn shared_store(&self) -> Option<&Arc<SharedBytes>> {
        self.shared.as_ref()
    }

    pub(crate) fn max_pages(&self) -> Option<u32> {
        self.max_pages
    }

    pub(crate) fn pages_count(&self) -> u32 {
        self.pages()
    }

    pub(crate) fn swap_bytes(&mut self, bytes: &mut Vec<u8>) {
        std::mem::swap(&mut self.data, bytes);
    }

    pub(crate) fn grow_pages(&mut self, delta: u32) -> i32 {
        self.grow(delta)
    }

    fn ty(&self) -> MemoryType {
        MemoryType {
            limits: Limits {
                min: self.pages(),
                max: self.max_pages,
            },
            shared: self.shared.is_some(),
        }
    }

    fn len(&self) -> usize {
        match &self.shared {
            Some(store) => store.len(),
            None => self.data.len(),
        }
    }

    fn pages(&self) -> u32 {
        (self.len() / PAGE_SIZE) as u32
    }

    fn grow(&mut self, delta: u32) -> i32 {
        if let Some(store) = &self.shared {
            // past the reserved room the store refuses, which is the host limit at work
            return (delta as usize)
                .checked_mul(PAGE_SIZE)
                .and_then(|bytes| store.grow_by(bytes))
                .map_or(-1, |old| (old / PAGE_SIZE) as i32);
        }
        let old = self.pages();
        let Some(new_pages) = old.checked_add(delta) else {
            return -1;
        };
        let cap = self
            .max_pages
            .unwrap_or(SPEC_MAX_MEMORY_PAGES)
            .min(MAX_WASM_MEMORY_PAGES);
        if new_pages > cap {
            return -1;
        }
        let Some(new_len) = (new_pages as usize).checked_mul(PAGE_SIZE) else {
            return -1;
        };
        if self.resize(new_len) { old as i32 } else { -1 }
    }

    fn check(&self, addr: u64, len: usize) -> Result<(), String> {
        if addr.saturating_add(len as u64) > self.len() as u64 {
            return Err(OUT_OF_BOUNDS.to_string());
        }
        Ok(())
    }

    #[inline]
    fn read(&self, addr: u64, out: &mut [u8]) -> Result<(), String> {
        let end = addr.saturating_add(out.len() as u64);
        if end <= self.data.len() as u64 {
            out.copy_from_slice(&self.data[addr as usize..end as usize]);
            return Ok(());
        }
        self.read_shared(addr, out)
    }

    #[cold]
    fn read_shared(&self, addr: u64, out: &mut [u8]) -> Result<(), String> {
        match (&self.shared, usize::try_from(addr)) {
            (Some(store), Ok(addr)) if store.read(addr, out) => Ok(()),
            _ => Err(OUT_OF_BOUNDS.to_string()),
        }
    }

    #[inline]
    fn write(&mut self, addr: u64, bytes: &[u8]) -> Result<(), String> {
        let end = addr.saturating_add(bytes.len() as u64);
        if end <= self.data.len() as u64 {
            self.data[addr as usize..end as usize].copy_from_slice(bytes);
            return Ok(());
        }
        self.write_shared(addr, bytes)
    }

    #[cold]
    fn write_shared(&self, addr: u64, bytes: &[u8]) -> Result<(), String> {
        match (&self.shared, usize::try_from(addr)) {
            (Some(store), Ok(addr)) if store.write(addr, bytes) => Ok(()),
            _ => Err(OUT_OF_BOUNDS.to_string()),
        }
    }

    // the bulk operations below are given ranges already checked against len
    fn bytes(&self, start: usize, end: usize) -> Cow<'_, [u8]> {
        match &self.shared {
            Some(store) => Cow::Owned(store.read_vec(start, end - start).unwrap_or_default()),
            None => Cow::Borrowed(&self.data[start..end]),
        }
    }

    fn copy_within(&mut self, from: usize, to: usize, len: usize) {
        match &self.shared {
            Some(store) => {
                store.copy_within(from, to, len);
            }
            None => self.data.copy_within(from..from + len, to),
        }
    }

    fn fill(&mut self, start: usize, end: usize, value: u8) {
        match &self.shared {
            Some(store) => {
                store.fill(start, end - start, value);
            }
            None => self.data[start..end].fill(value),
        }
    }
}

#[derive(Clone)]
enum TableTarget {
    Imported(HostFn),
    // weak store breaks table -> store -> table cycles while allowing cross-module dispatch
    Defined {
        inner: Rc<ModuleInner>,
        store: Weak<RefCell<Store>>,
    },
}

#[derive(Clone)]
struct TableEntry {
    owner_id: u64,
    func_index: u32,
    func_type: FuncType,
    target: TableTarget,
}

pub(crate) struct Table {
    reservation: Reservation,
    elem_type: ValueType,
    elements: Vec<Val>,
    max: Option<u32>,
}

impl Table {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn new(limits: Limits) -> Result<Self, String> {
        Self::new_typed(ValueType::FuncRef, limits)
    }

    pub(crate) fn new_typed(elem_type: ValueType, limits: Limits) -> Result<Self, String> {
        if !elem_type.is_ref() {
            return Err("WebAssembly table element type must be a reference type".to_string());
        }
        if limits.max.is_some_and(|max| limits.min > max) {
            return Err("WebAssembly table minimum exceeds maximum".to_string());
        }
        if limits.min > MAX_WASM_TABLE_ELEMENTS {
            return Err("WebAssembly table initial size exceeds host limit".to_string());
        }
        let mut table = Self {
            reservation: STORES.reservation(),
            elem_type,
            elements: Vec::new(),
            max: limits.max,
        };
        if table.grow(limits.min, Val::default_for(elem_type)) < 0 {
            return Err("WebAssembly table allocation failed".to_string());
        }
        Ok(table)
    }

    fn limits(&self) -> Limits {
        Limits {
            min: self.elements.len() as u32,
            max: self.max,
        }
    }

    fn grow(&mut self, delta: u32, init: Val) -> i32 {
        if init.val_type() != self.elem_type {
            return -1;
        }
        let old = self.elements.len() as u32;
        let Some(new_len) = old.checked_add(delta) else {
            return -1;
        };
        let cap = self
            .max
            .unwrap_or(MAX_WASM_TABLE_ELEMENTS)
            .min(MAX_WASM_TABLE_ELEMENTS);
        if new_len > cap {
            return -1;
        }
        let extra = delta as usize * size_of::<Val>();
        if !self.reservation.grow(extra) {
            return -1;
        }
        if self.elements.try_reserve_exact(delta as usize).is_err() {
            self.reservation.release(extra);
            return -1;
        }
        self.elements.resize(new_len as usize, init);
        old as i32
    }
}

#[derive(Clone)]
pub(crate) struct Global {
    ty: GlobalType,
    value: Val,
}

impl Global {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn new(value: Val, mutable: bool) -> Self {
        Self {
            ty: GlobalType {
                value_type: value.val_type(),
                mutable,
            },
            value,
        }
    }
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) type HostFn = Rc<dyn Fn(&[Val]) -> Result<Vec<Val>, String>>;

#[derive(Clone)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) enum ImportValue {
    Function {
        func_type: FuncType,
        callback: HostFn,
    },
    Table(Rc<RefCell<Table>>),
    Memory(Rc<RefCell<Memory>>),
    Global(Rc<RefCell<Global>>),
}

#[derive(Clone, Default)]
pub(crate) struct Imports {
    entries: BTreeMap<(String, String), ImportValue>,
}

#[cfg_attr(not(test), allow(dead_code))]
impl Imports {
    pub(crate) fn add_func(
        &mut self,
        module: impl Into<String>,
        name: impl Into<String>,
        params: Vec<ValueType>,
        results: Vec<ValueType>,
        callback: impl Fn(&[Val]) -> Result<Vec<Val>, String> + 'static,
    ) -> &mut Self {
        self.entries.insert(
            (module.into(), name.into()),
            ImportValue::Function {
                func_type: FuncType {
                    params: params.into(),
                    results: results.into(),
                },
                callback: Rc::new(callback),
            },
        );
        self
    }

    pub(crate) fn add_memory(
        &mut self,
        module: impl Into<String>,
        name: impl Into<String>,
        memory: Rc<RefCell<Memory>>,
    ) -> &mut Self {
        self.entries
            .insert((module.into(), name.into()), ImportValue::Memory(memory));
        self
    }

    pub(crate) fn add_table(
        &mut self,
        module: impl Into<String>,
        name: impl Into<String>,
        table: Rc<RefCell<Table>>,
    ) -> &mut Self {
        self.entries
            .insert((module.into(), name.into()), ImportValue::Table(table));
        self
    }

    pub(crate) fn add_global(
        &mut self,
        module: impl Into<String>,
        name: impl Into<String>,
        global: Rc<RefCell<Global>>,
    ) -> &mut Self {
        self.entries
            .insert((module.into(), name.into()), ImportValue::Global(global));
        self
    }

    pub(crate) fn add(
        &mut self,
        module: impl Into<String>,
        name: impl Into<String>,
        value: ImportValue,
    ) -> &mut Self {
        self.entries.insert((module.into(), name.into()), value);
        self
    }
}

enum FuncEntry<'a> {
    Imported(&'a HostFn),
    Defined(&'a DefinedFunction),
}

struct DefinedFunction {
    locals: Vec<ValueType>,
    code: Box<[Instr]>,
}

struct Store {
    memories: Vec<Rc<RefCell<Memory>>>,
    tables: Vec<Rc<RefCell<Table>>>,
    globals: Vec<Rc<RefCell<Global>>>,
    data_segments: Vec<bool>,
    elem_segments: Vec<Vec<Val>>,
}

struct ModuleInner {
    id: u64,
    compiled: Arc<CompiledModule>,
    imports: Vec<HostFn>,
}

impl ModuleInner {
    fn entry(&self, index: u32) -> FuncEntry<'_> {
        let index = index as usize;
        match self.imports.get(index) {
            Some(callback) => FuncEntry::Imported(callback),
            None => FuncEntry::Defined(
                &self.compiled.validated.defined_functions[index - self.imports.len()],
            ),
        }
    }

    fn function_type(&self, index: u32) -> Option<&FuncType> {
        let type_index = self
            .compiled
            .validated
            .func_type_indices
            .get(index as usize)?;
        Some(&self.compiled.parsed.types[*type_index as usize])
    }
}

#[derive(Clone)]
pub(crate) struct Module {
    inner: Rc<ModuleInner>,
    store: Rc<RefCell<Store>>,
}

fn make_table_entry(
    inner: &Rc<ModuleInner>,
    store: &Rc<RefCell<Store>>,
    func_index: u32,
) -> TableEntry {
    let entry = inner.entry(func_index);
    let func_type = inner.compiled.func_type(func_index).clone();
    let target = match entry {
        FuncEntry::Imported(callback) => TableTarget::Imported(callback.clone()),
        FuncEntry::Defined(_) => TableTarget::Defined {
            inner: Rc::clone(inner),
            store: Rc::downgrade(store),
        },
    };
    TableEntry {
        owner_id: inner.id,
        func_index,
        func_type,
        target,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FrameKind {
    Function,
    Block,
    Loop,
    If,
}

#[derive(Clone, Copy, Debug)]
struct MemArg {
    offset: u32,
    base: I32Input,
    value: I32Input,
}

#[derive(Clone, Copy, Debug)]
enum I32Binary {
    Eq,
    Ne,
    LtS,
    LtU,
    GtS,
    GtU,
    LeS,
    LeU,
    GeS,
    GeU,
    Add,
    Sub,
    Mul,
    DivS,
    DivU,
    RemS,
    RemU,
    And,
    Or,
    Xor,
    Shl,
    ShrS,
    ShrU,
    Rotl,
    Rotr,
}

#[derive(Clone, Copy, Debug)]
enum I32Input {
    Stack,
    Local(u32),
    Const(i32),
}

impl I32Input {
    #[inline]
    fn read(self, locals: &[Val], stack: &mut Vec<Val>) -> i32 {
        match self {
            Self::Stack => pop_i32(stack),
            Self::Const(n) => n,
            Self::Local(i) => match locals[i as usize] {
                Val::I32(n) => n,
                _ => unreachable!("validated i32 local"),
            },
        }
    }
}

const _: () = assert!(MAX_WASM_LOCALS <= u16::MAX as usize);

#[derive(Clone, Copy, Debug)]
enum I32Output {
    Stack,
    Set(u16),
    Tee(u16),
}

#[derive(Clone, Debug)]
enum Instr {
    I32Binary {
        op: I32Binary,
        left: I32Input,
        right: I32Input,
        output: I32Output,
    },
    Unreachable,
    Nop,
    Unless {
        condition: I32Input,
        pc: u32,
    },
    Br(Branch),
    BrIf {
        condition: I32Input,
        target: Branch,
    },
    BrTable(Box<[Branch]>),
    Call(u32),
    CallIndirect {
        type_index: u32,
        table_index: u32,
    },
    Drop,
    Select,
    LocalGet(u32),
    LocalSet(u32),
    LocalTee(u32),
    GlobalGet(u32),
    GlobalSet(u32),
    I32Load(MemArg),
    I64Load(MemArg),
    F32Load(MemArg),
    F64Load(MemArg),
    I32Load8S(MemArg),
    I32Load8U(MemArg),
    I32Load16S(MemArg),
    I32Load16U(MemArg),
    I64Load8S(MemArg),
    I64Load8U(MemArg),
    I64Load16S(MemArg),
    I64Load16U(MemArg),
    I64Load32S(MemArg),
    I64Load32U(MemArg),
    I32Store(MemArg),
    I64Store(MemArg),
    F32Store(MemArg),
    F64Store(MemArg),
    I32Store8(MemArg),
    I32Store16(MemArg),
    I64Store8(MemArg),
    I64Store16(MemArg),
    I64Store32(MemArg),
    MemorySize(u32),
    MemoryGrow(u32),
    I32Const(i32),
    I64Const(i64),
    F32Const(f32),
    F64Const(f64),
    I32Eqz,
    I64Eqz,
    I64Eq,
    I64Ne,
    I64LtS,
    I64LtU,
    I64GtS,
    I64GtU,
    I64LeS,
    I64LeU,
    I64GeS,
    I64GeU,
    F32Eq,
    F32Ne,
    F32Lt,
    F32Gt,
    F32Le,
    F32Ge,
    F64Eq,
    F64Ne,
    F64Lt,
    F64Gt,
    F64Le,
    F64Ge,
    I32Clz,
    I32Ctz,
    I32Popcnt,
    I64Clz,
    I64Ctz,
    I64Popcnt,
    I64Add,
    I64Sub,
    I64Mul,
    I64DivS,
    I64DivU,
    I64RemS,
    I64RemU,
    I64And,
    I64Or,
    I64Xor,
    I64Shl,
    I64ShrS,
    I64ShrU,
    I64Rotl,
    I64Rotr,
    F32Abs,
    F32Neg,
    F32Ceil,
    F32Floor,
    F32Trunc,
    F32Nearest,
    F32Sqrt,
    F32Add,
    F32Sub,
    F32Mul,
    F32Div,
    F32Min,
    F32Max,
    F32Copysign,
    F64Abs,
    F64Neg,
    F64Ceil,
    F64Floor,
    F64Trunc,
    F64Nearest,
    F64Sqrt,
    F64Add,
    F64Sub,
    F64Mul,
    F64Div,
    F64Min,
    F64Max,
    F64Copysign,
    I32WrapI64,
    I32TruncF32S,
    I32TruncF32U,
    I32TruncF64S,
    I32TruncF64U,
    I64ExtendI32S,
    I64ExtendI32U,
    I64TruncF32S,
    I64TruncF32U,
    I64TruncF64S,
    I64TruncF64U,
    F32ConvertI32S,
    F32ConvertI32U,
    F32ConvertI64S,
    F32ConvertI64U,
    F32DemoteF64,
    F64ConvertI32S,
    F64ConvertI32U,
    F64ConvertI64S,
    F64ConvertI64U,
    F64PromoteF32,
    I32ReinterpretF32,
    I64ReinterpretF64,
    F32ReinterpretI32,
    F64ReinterpretI64,
    I32Extend8S,
    I32Extend16S,
    I64Extend8S,
    I64Extend16S,
    I64Extend32S,
    I32TruncSatF32S,
    I32TruncSatF32U,
    I32TruncSatF64S,
    I32TruncSatF64U,
    I64TruncSatF32S,
    I64TruncSatF32U,
    I64TruncSatF64S,
    I64TruncSatF64U,
    MemoryInit {
        data_index: u32,
        mem_index: u32,
    },
    DataDrop(u32),
    MemoryCopy {
        dst_mem: u32,
        src_mem: u32,
    },
    MemoryFill(u32),
    TableInit {
        elem_index: u32,
        table_index: u32,
    },
    ElemDrop(u32),
    TableCopy {
        dst_table: u32,
        src_table: u32,
    },
    TableGet(u32),
    TableSet(u32),
    TableGrow(u32),
    TableSize(u32),
    TableFill(u32),
    RefNull(ValueType),
    RefIsNull,
    RefFunc(u32),
    V128Const([u8; 16]),
    V128Shuffle([u8; 16]),
    V128Mem {
        op: u8,
        arg: MemArg,
        lane: u8,
    },
    V128Lane {
        op: u8,
        lane: u8,
    },
    V128Op(u8),
    AtomicNotify(MemArg),
    AtomicWait {
        arg: MemArg,
        wide: bool,
    },
    AtomicFence,
    // a load, store or read-modify-write of width bytes, carried as an i64 when wide
    Atomic {
        op: AtomicOp,
        arg: MemArg,
        wide: bool,
        width: u8,
    },
}

#[derive(Clone, Copy)]
pub(crate) enum ImportDesc {
    Function(u32),
    Table(TableType),
    Memory(MemoryType),
    Global(GlobalType),
}

pub(crate) struct ParsedImport {
    pub(crate) module: String,
    pub(crate) name: String,
    pub(crate) desc: ImportDesc,
}

pub(crate) struct Export {
    pub(crate) name: Arc<str>,
    pub(crate) kind: ExportKind,
}

#[derive(Clone, Copy)]
enum ConstExpr {
    I32(i32),
    I64(i64),
    F32(f32),
    F64(f64),
    V128([u8; 16]),
    RefNull(ValueType),
    RefFunc(u32),
    GlobalGet(u32),
}

struct ParsedGlobal {
    ty: GlobalType,
    init: ConstExpr,
}

enum ElemMode {
    Active { table_index: u32, offset: ConstExpr },
    Passive,
    Declarative,
}

struct ParsedElem {
    elem_type: ValueType,
    mode: ElemMode,
    init: Vec<ConstExpr>,
}

enum DataMode {
    Active { mem_index: u32, offset: ConstExpr },
    Passive,
}

struct ParsedData {
    mode: DataMode,
    bytes: Vec<u8>,
}

struct RawBody {
    locals: Vec<ValueType>,
    code: Vec<u8>,
}

struct ParsedModule {
    types: Vec<FuncType>,
    parsed_imports: Vec<ParsedImport>,
    defined_func_types: Vec<u32>,
    defined_tables: Vec<TableType>,
    defined_memories: Vec<MemoryType>,
    defined_globals: Vec<ParsedGlobal>,
    exports: BTreeMap<Arc<str>, ExportKind>,
    export_order: Vec<Export>,
    custom_sections: Vec<(String, Vec<u8>)>,
    start_func: Option<u32>,
    parsed_elems: Vec<ParsedElem>,
    data_count: Option<u32>,
    raw_bodies: Vec<RawBody>,
    parsed_data: Vec<ParsedData>,
}

struct ValidatedModule {
    func_type_indices: Vec<u32>,
    table_types: Vec<TableType>,
    memory_count: usize,
    global_types: Vec<GlobalType>,
    imported_global_count: usize,
    defined_functions: Vec<DefinedFunction>,
}

pub(crate) struct CompiledModule {
    reservation: Reservation,
    parsed: Box<ParsedModule>,
    validated: ValidatedModule,
}

impl PartialEq for CompiledModule {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}

impl std::fmt::Debug for CompiledModule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompiledModule")
            .field("functions", &self.validated.func_type_indices.len())
            .finish_non_exhaustive()
    }
}

impl CompiledModule {
    pub(crate) fn compile(bytes: &[u8]) -> Result<Arc<Self>, String> {
        let mut reservation = COMPILED_BYTES.reservation();
        if !reservation.grow(bytes.len()) {
            return Err("WebAssembly compiled module budget exceeded".to_string());
        }
        let mut parsed = parse_module(bytes)?;
        // binary size covers the retained names, data and value types but not their containers
        let metadata = size_of::<Self>()
            + size_of::<ParsedModule>()
            + parsed.types.len() * (size_of::<FuncType>() + 4 * size_of::<usize>())
            + parsed.parsed_imports.len() * size_of::<ParsedImport>()
            + parsed.defined_func_types.len() * (size_of::<DefinedFunction>() + size_of::<u32>())
            + parsed.defined_globals.len() * (size_of::<ParsedGlobal>() + size_of::<GlobalType>())
            + parsed.custom_sections.capacity() * size_of::<(String, Vec<u8>)>()
            + parsed.parsed_data.len() * size_of::<ParsedData>()
            + parsed.parsed_elems.len() * size_of::<ParsedElem>()
            + parsed
                .parsed_elems
                .iter()
                .map(|e| e.init.len())
                .sum::<usize>()
                * size_of::<ConstExpr>()
            + parsed.exports.len() * (2 * size_of::<Export>() + 4 * size_of::<usize>());
        if !reservation.grow(metadata) {
            return Err("WebAssembly compiled module budget exceeded".to_string());
        }
        let validated = validate_module(&mut parsed, &mut reservation)?;
        Ok(Arc::new(Self {
            parsed,
            validated,
            reservation,
        }))
    }

    pub(crate) fn held_bytes(&self) -> usize {
        self.reservation.bytes()
    }

    pub(crate) fn imports(&self) -> &[ParsedImport] {
        &self.parsed.parsed_imports
    }

    pub(crate) fn exports(&self) -> &[Export] {
        &self.parsed.export_order
    }

    pub(crate) fn custom_sections(&self) -> &[(String, Vec<u8>)] {
        &self.parsed.custom_sections
    }

    pub(crate) fn types(&self) -> &[FuncType] {
        &self.parsed.types
    }

    pub(crate) fn table_type(&self, index: u32) -> TableType {
        self.validated.table_types[index as usize]
    }

    pub(crate) fn global_type(&self, index: u32) -> GlobalType {
        self.validated.global_types[index as usize]
    }

    pub(crate) fn func_type(&self, index: u32) -> &FuncType {
        &self.parsed.types[self.validated.func_type_indices[index as usize] as usize]
    }

    pub(crate) fn instantiate(self: &Arc<Self>, imports: &Imports) -> Result<Module, String> {
        let linked = link_module_resources(&self.parsed, &self.validated, imports)?;
        let module = build_module_store(self, linked)?;
        if let Some(start_idx) = self.parsed.start_func {
            module.invoke_values(start_idx, &[])?;
        }
        Ok(module)
    }
}

struct LinkedResources {
    functions: Vec<HostFn>,
    tables: Vec<Rc<RefCell<Table>>>,
    memories: Vec<Rc<RefCell<Memory>>>,
    globals: Vec<Rc<RefCell<Global>>>,
}

#[cfg_attr(debug_assertions, inline(never))]
fn parse_module(bytes: &[u8]) -> Result<Box<ParsedModule>, String> {
    if bytes.len() > MAX_WASM_BYTES {
        return Err(format!(
            "WebAssembly module exceeds the {} MiB limit",
            MAX_WASM_BYTES >> 20
        ));
    }
    let mut reader = Reader::new(bytes);
    if reader.read_bytes::<4>()? != *b"\0asm" {
        return Err("WebAssembly module has an invalid header".to_string());
    }
    if reader.read_bytes::<4>()? != [1, 0, 0, 0] {
        return Err("only WebAssembly version 1 is supported".to_string());
    }

    let mut parsed = Box::new(ParsedModule {
        types: Vec::new(),
        parsed_imports: Vec::new(),
        defined_func_types: Vec::new(),
        defined_tables: Vec::new(),
        defined_memories: Vec::new(),
        defined_globals: Vec::new(),
        exports: BTreeMap::new(),
        export_order: Vec::new(),
        custom_sections: Vec::new(),
        start_func: None,
        parsed_elems: Vec::new(),
        data_count: None,
        raw_bodies: Vec::new(),
        parsed_data: Vec::new(),
    });

    let mut last_rank = 0u8;
    while !reader.is_empty() {
        let section_id = reader.read_u8()?;
        let section_length = reader.read_u32()? as usize;
        let mut section = reader.take(section_length)?;
        if section_id != 0 {
            let rank = section_rank(section_id)?;
            if rank <= last_rank {
                return Err(format!(
                    "WebAssembly section {section_id} is duplicated or out of order"
                ));
            }
            last_rank = rank;
        }
        match section_id {
            0 => {
                if parsed.custom_sections.len() >= MAX_WASM_VECTOR as usize {
                    return Err("WebAssembly module has too many custom sections".to_string());
                }
                let name = section.read_name()?;
                parsed
                    .custom_sections
                    .push((name, section.remaining().to_vec()));
            }
            1 => parse_type_section(&mut section, &mut parsed.types)?,
            2 => parse_import_section(&mut section, &mut parsed.parsed_imports)?,
            3 => parse_function_section(&mut section, &mut parsed.defined_func_types)?,
            4 => parse_table_section(&mut section, &mut parsed.defined_tables)?,
            5 => parse_memory_section(&mut section, &mut parsed.defined_memories)?,
            6 => parse_global_section(&mut section, &mut parsed.defined_globals)?,
            7 => parse_export_section(&mut section, &mut parsed.exports, &mut parsed.export_order)?,
            8 => parsed.start_func = Some(section.read_u32()?),
            9 => parse_element_section(&mut section, &mut parsed.parsed_elems)?,
            12 => parsed.data_count = Some(section.read_u32()?),
            10 => parse_code_section(&mut section, &mut parsed.raw_bodies)?,
            11 => parse_data_section(&mut section, &mut parsed.parsed_data)?,
            _ => return Err(format!("unknown WebAssembly section {section_id}")),
        }
        if section_id != 0 && !section.is_empty() {
            return Err(format!(
                "WebAssembly section {section_id} has trailing bytes"
            ));
        }
    }

    if parsed.defined_func_types.len() != parsed.raw_bodies.len() {
        return Err("WebAssembly function and code sections have different lengths".to_string());
    }
    if let Some(expected_data) = parsed.data_count
        && expected_data as usize != parsed.parsed_data.len()
    {
        return Err(
            "WebAssembly data count section does not match data section length".to_string(),
        );
    }
    Ok(parsed)
}

#[cfg_attr(debug_assertions, inline(never))]
fn validate_module(
    parsed: &mut ParsedModule,
    reservation: &mut Reservation,
) -> Result<ValidatedModule, String> {
    // build index spaces and validate module-level declarations before linking imports
    let mut func_type_indices: Vec<u32> = Vec::new();
    let mut table_types: Vec<TableType> = Vec::new();
    let mut memory_types: Vec<MemoryType> = Vec::new();
    let mut global_types: Vec<GlobalType> = Vec::new();
    let mut imported_global_count = 0usize;

    for import in &parsed.parsed_imports {
        match import.desc {
            ImportDesc::Function(type_index) => {
                if parsed.types.get(type_index as usize).is_none() {
                    return Err(
                        "WebAssembly imported function refers to a missing type".to_string()
                    );
                }
                func_type_indices.push(type_index);
            }
            ImportDesc::Table(table_type) => table_types.push(table_type),
            ImportDesc::Memory(memory_type) => memory_types.push(memory_type),
            ImportDesc::Global(global_type) => {
                global_types.push(global_type);
                imported_global_count += 1;
            }
        }
    }

    for &type_index in &parsed.defined_func_types {
        if parsed.types.get(type_index as usize).is_none() {
            return Err("WebAssembly function refers to a missing type".to_string());
        }
        func_type_indices.push(type_index);
    }
    if func_type_indices.len() > MAX_WASM_FUNCTIONS {
        return Err("WebAssembly module has too many functions".to_string());
    }

    table_types.extend_from_slice(&parsed.defined_tables);
    if table_types.len() > MAX_WASM_TABLES {
        return Err("WebAssembly module has too many tables".to_string());
    }

    memory_types.extend_from_slice(&parsed.defined_memories);
    if memory_types.len() > 1 {
        return Err("WebAssembly 1.0 allows at most one memory".to_string());
    }

    let func_count = func_type_indices.len();
    let mut declared_funcs = vec![false; func_count];

    for global in &parsed.defined_globals {
        validate_const_expr(
            global.init,
            global.ty.value_type,
            &global_types[..imported_global_count],
            func_count,
        )?;
        if let ConstExpr::RefFunc(idx) = global.init {
            declared_funcs[idx as usize] = true;
        }
        global_types.push(global.ty);
    }

    let mut elem_types = Vec::with_capacity(parsed.parsed_elems.len());
    for elem in &parsed.parsed_elems {
        if let ElemMode::Active {
            table_index,
            offset,
        } = elem.mode
        {
            let Some(table_ty) = table_types.get(table_index as usize) else {
                return Err("WebAssembly element segment refers to a missing table".to_string());
            };
            if table_ty.elem_type != elem.elem_type {
                return Err(
                    "WebAssembly element segment type does not match target table".to_string(),
                );
            }
            validate_const_expr(
                offset,
                ValueType::I32,
                &global_types[..imported_global_count],
                func_count,
            )?;
        }
        for &expr in &elem.init {
            validate_const_expr(
                expr,
                elem.elem_type,
                &global_types[..imported_global_count],
                func_count,
            )?;
            if let ConstExpr::RefFunc(idx) = expr {
                declared_funcs[idx as usize] = true;
            }
        }
        elem_types.push(elem.elem_type);
    }

    for data in &parsed.parsed_data {
        if let DataMode::Active { mem_index, offset } = data.mode {
            if memory_types.get(mem_index as usize).is_none() {
                return Err("WebAssembly data segment refers to a missing memory".to_string());
            }
            validate_const_expr(
                offset,
                ValueType::I32,
                &global_types[..imported_global_count],
                func_count,
            )?;
        }
    }

    for &kind in parsed.exports.values() {
        match kind {
            ExportKind::Function(idx) => {
                if func_type_indices.get(idx as usize).is_none() {
                    return Err("WebAssembly export refers to a missing function".to_string());
                }
                declared_funcs[idx as usize] = true;
            }
            ExportKind::Table(idx) if table_types.get(idx as usize).is_none() => {
                return Err("WebAssembly export refers to a missing table".to_string());
            }
            ExportKind::Memory(idx) if memory_types.get(idx as usize).is_none() => {
                return Err("WebAssembly export refers to a missing memory".to_string());
            }
            ExportKind::Global(idx) if global_types.get(idx as usize).is_none() => {
                return Err("WebAssembly export refers to a missing global".to_string());
            }
            _ => {}
        }
    }

    if let Some(start_idx) = parsed.start_func {
        let Some(&type_index) = func_type_indices.get(start_idx as usize) else {
            return Err("WebAssembly start function is out of range".to_string());
        };
        let func_type = &parsed.types[type_index as usize];
        if !func_type.params.is_empty() || !func_type.results.is_empty() {
            return Err("WebAssembly start function must have type [] -> []".to_string());
        }
    }

    let validation_ctx = ValidationCtx {
        types: &parsed.types,
        func_type_indices: &func_type_indices,
        table_types: &table_types,
        memory_count: memory_types.len(),
        global_types: &global_types,
        elem_types: &elem_types,
        declared_funcs: &declared_funcs,
        data_count: parsed.data_count,
    };
    let raw_bodies = std::mem::take(&mut parsed.raw_bodies);
    let defined_func_types = std::mem::take(&mut parsed.defined_func_types);
    let mut remaining = MAX_MODULE_INSTRUCTIONS;
    let mut defined_functions = Vec::with_capacity(raw_bodies.len());
    for (body, type_index) in raw_bodies.into_iter().zip(defined_func_types) {
        // a byte can produce at most one instruction or one branch target
        let bound = body.code.len() * size_of::<Instr>();
        if !reservation.grow(bound + body.locals.capacity() * size_of::<ValueType>()) {
            return Err("WebAssembly compiled module budget exceeded".to_string());
        }
        let (code, targets) = decode_and_validate(&body, type_index, &validation_ctx, remaining)?;
        remaining -= code.len();
        reservation
            .release(bound - code.len() * size_of::<Instr>() - targets * size_of::<Branch>());
        defined_functions.push(DefinedFunction {
            locals: body.locals,
            code: code.into_boxed_slice(),
        });
    }
    Ok(ValidatedModule {
        func_type_indices,
        table_types,
        memory_count: memory_types.len(),
        global_types,
        imported_global_count,
        defined_functions,
    })
}

#[cfg_attr(debug_assertions, inline(never))]
fn link_module_resources(
    parsed: &ParsedModule,
    validated: &ValidatedModule,
    imports: &Imports,
) -> Result<LinkedResources, String> {
    let mut functions =
        Vec::with_capacity(validated.func_type_indices.len() - validated.defined_functions.len());
    let mut tables = Vec::with_capacity(validated.table_types.len());
    let mut memories = Vec::with_capacity(validated.memory_count);
    let mut globals = Vec::with_capacity(validated.global_types.len());

    for import in &parsed.parsed_imports {
        let key = (import.module.clone(), import.name.clone());
        let Some(provided) = imports.entries.get(&key) else {
            return Err(format!(
                "missing WebAssembly import {}.{}",
                import.module, import.name
            ));
        };
        match (import.desc, provided) {
            (
                ImportDesc::Function(type_index),
                ImportValue::Function {
                    func_type,
                    callback,
                },
            ) => {
                if *func_type != parsed.types[type_index as usize] {
                    return Err(format!(
                        "WebAssembly import {}.{} function signature mismatch",
                        import.module, import.name
                    ));
                }
                functions.push(callback.clone());
            }
            (ImportDesc::Table(required), ImportValue::Table(table)) => {
                let borrowed = table.borrow();
                if borrowed.elem_type != required.elem_type
                    || !borrowed.limits().matches(&required.limits)
                {
                    return Err(format!(
                        "WebAssembly import {}.{} table type incompatible",
                        import.module, import.name
                    ));
                }
                drop(borrowed);
                tables.push(table.clone());
            }
            (ImportDesc::Memory(required), ImportValue::Memory(memory)) => {
                let actual = memory.borrow().ty();
                if actual.shared != required.shared {
                    return Err(format!(
                        "WebAssembly import {}.{} memory sharing incompatible",
                        import.module, import.name
                    ));
                }
                if !actual.limits.matches(&required.limits) {
                    return Err(format!(
                        "WebAssembly import {}.{} memory limits incompatible",
                        import.module, import.name
                    ));
                }
                memories.push(memory.clone());
            }
            (ImportDesc::Global(required), ImportValue::Global(global)) => {
                if global.borrow().ty != required {
                    return Err(format!(
                        "WebAssembly import {}.{} global type mismatch",
                        import.module, import.name
                    ));
                }
                globals.push(global.clone());
            }
            _ => {
                return Err(format!(
                    "WebAssembly import {}.{} has incompatible kind",
                    import.module, import.name
                ));
            }
        }
    }

    for table_type in &parsed.defined_tables {
        tables.push(Rc::new(RefCell::new(Table::new_typed(
            table_type.elem_type,
            table_type.limits,
        )?)));
    }
    for &memory_type in &parsed.defined_memories {
        memories.push(Rc::new(RefCell::new(Memory::of_type(memory_type)?)));
    }
    Ok(LinkedResources {
        functions,
        tables,
        memories,
        globals,
    })
}

#[cfg_attr(debug_assertions, inline(never))]
fn build_module_store(
    compiled: &Arc<CompiledModule>,
    linked: LinkedResources,
) -> Result<Module, String> {
    let parsed = &compiled.parsed;
    let imported_global_count = compiled.validated.imported_global_count;
    // evaluate all active segment offsets and check bounds before mutating tables/memories
    let mut active_elems = Vec::new();
    let mut raw_elem_segments = Vec::with_capacity(parsed.parsed_elems.len());
    for elem in &parsed.parsed_elems {
        match elem.mode {
            ElemMode::Active {
                table_index,
                offset,
            } => {
                let base = eval_const_i32(offset, &linked.globals)? as u32 as u64;
                let table_len = linked.tables[table_index as usize].borrow().elements.len() as u64;
                let end = base
                    .checked_add(elem.init.len() as u64)
                    .ok_or_else(|| "WebAssembly element segment out of bounds".to_string())?;
                if end > table_len {
                    return Err("WebAssembly element segment out of bounds".to_string());
                }
                active_elems.push((table_index as usize, base as usize, &elem.init));
                raw_elem_segments.push(&[][..]);
            }
            ElemMode::Passive => raw_elem_segments.push(&elem.init),
            ElemMode::Declarative => raw_elem_segments.push(&[][..]),
        }
    }

    let mut active_data = Vec::new();
    let mut data_segments = Vec::with_capacity(parsed.parsed_data.len());
    for data in &parsed.parsed_data {
        match data.mode {
            DataMode::Active { mem_index, offset } => {
                let base = eval_const_i32(offset, &linked.globals)? as u32 as u64;
                let mem_len = linked.memories[mem_index as usize].borrow().len() as u64;
                let end = base
                    .checked_add(data.bytes.len() as u64)
                    .ok_or_else(|| "WebAssembly data segment out of bounds".to_string())?;
                if end > mem_len {
                    return Err("WebAssembly data segment out of bounds".to_string());
                }
                active_data.push((mem_index as usize, base as usize, &data.bytes));
                data_segments.push(false);
            }
            DataMode::Passive => data_segments.push(true),
        }
    }

    let inner = Rc::new(ModuleInner {
        id: NEXT_MODULE_ID.fetch_add(1, Ordering::Relaxed),
        compiled: compiled.clone(),
        imports: linked.functions,
    });
    let store = Rc::new(RefCell::new(Store {
        memories: linked.memories,
        tables: linked.tables,
        globals: linked.globals,
        data_segments,
        elem_segments: Vec::new(),
    }));
    let imported_globals_snapshot: Vec<Rc<RefCell<Global>>> =
        store.borrow().globals[..imported_global_count].to_vec();
    let mut evaluated_defined_globals = Vec::with_capacity(parsed.defined_globals.len());
    for global in &parsed.defined_globals {
        let value = eval_const_expr(
            global.init,
            &imported_globals_snapshot,
            Some((&inner, &store)),
        )?;
        evaluated_defined_globals.push(Rc::new(RefCell::new(Global {
            ty: global.ty,
            value,
        })));
    }
    let mut elem_segments = Vec::with_capacity(raw_elem_segments.len());
    for exprs in raw_elem_segments {
        let mut vals = Vec::with_capacity(exprs.len());
        for &expr in exprs {
            vals.push(eval_const_expr(
                expr,
                &imported_globals_snapshot,
                Some((&inner, &store)),
            )?);
        }
        elem_segments.push(vals);
    }
    let mut evaluated_active_elems = Vec::with_capacity(active_elems.len());
    for (table_index, base, exprs) in active_elems {
        let mut vals = Vec::with_capacity(exprs.len());
        for &expr in exprs {
            vals.push(eval_const_expr(
                expr,
                &imported_globals_snapshot,
                Some((&inner, &store)),
            )?);
        }
        evaluated_active_elems.push((table_index, base, vals));
    }
    {
        let mut store_mut = store.borrow_mut();
        store_mut.globals.extend(evaluated_defined_globals);
        store_mut.elem_segments = elem_segments;
        for (table_index, base, vals) in evaluated_active_elems {
            let mut table = store_mut.tables[table_index].borrow_mut();
            for (slot, val) in vals.into_iter().enumerate() {
                table.elements[base + slot] = val;
            }
        }
        for (mem_index, base, bytes) in active_data {
            let mut memory = store_mut.memories[mem_index].borrow_mut();
            memory.write(base as u64, bytes)?;
        }
    }
    Ok(Module { inner, store })
}

impl Module {
    pub(crate) fn function_type(&self, index: u32) -> Option<&FuncType> {
        self.inner.function_type(index)
    }

    pub(crate) fn exported_functions(&self) -> impl Iterator<Item = (&str, u32)> {
        self.inner
            .compiled
            .parsed
            .exports
            .iter()
            .filter_map(|(name, kind)| match *kind {
                ExportKind::Function(index) => Some((name.as_ref(), index)),
                _ => None,
            })
    }

    pub(crate) fn instantiate(bytes: &[u8]) -> Result<Self, String> {
        Self::instantiate_with_imports(bytes, &Imports::default())
    }

    pub(crate) fn instantiate_with_imports(
        bytes: &[u8],
        imports: &Imports,
    ) -> Result<Self, String> {
        CompiledModule::compile(bytes)?.instantiate(imports)
    }

    pub(crate) fn invoke(
        &self,
        function_index: u32,
        arguments: &[i32],
    ) -> Result<Option<i32>, String> {
        let vals: Vec<Val> = arguments.iter().copied().map(Val::I32).collect();
        let results = self.invoke_values(function_index, &vals)?;
        match results.as_slice() {
            [] => Ok(None),
            [Val::I32(value)] => Ok(Some(*value)),
            [_] => Err("WebAssembly function returned a non-i32 result".to_string()),
            _ => Err(
                "WebAssembly functions with multiple results cannot map to single i32".to_string(),
            ),
        }
    }

    pub(crate) fn invoke_values(
        &self,
        function_index: u32,
        arguments: &[Val],
    ) -> Result<Vec<Val>, String> {
        self.invoke_values_with_fuel(function_index, arguments, DEFAULT_WASM_FUEL)
    }

    pub(crate) fn invoke_web(
        &self,
        function_index: u32,
        arguments: &[Val],
    ) -> Result<Vec<Val>, String> {
        if !crate::host::interrupt::watching() && !crate::shared_bytes::can_block() {
            return self.invoke_values(function_index, arguments);
        }
        if WEB_CALL.get().is_some() || WASM_ACTIVE_FUEL.get().is_some() {
            return self.invoke_values_with_fuel(function_index, arguments, WEB_FUEL);
        }
        WEB_CALL.set(Some(WebCall::start(Instant::now())));
        let _guard = WebCallGuard;
        self.invoke_values_with_fuel(function_index, arguments, WEB_FUEL)
    }

    pub(crate) fn invoke_values_with_fuel(
        &self,
        function_index: u32,
        arguments: &[Val],
        fuel: u64,
    ) -> Result<Vec<Val>, String> {
        let depth = WASM_CALL_DEPTH.with(Cell::get);
        if let Some(parent_fuel) = WASM_ACTIVE_FUEL.with(Cell::get) {
            let start_fuel = parent_fuel.min(fuel);
            let mut local_fuel = start_fuel;
            let result = self.execute(function_index, arguments, depth, &mut local_fuel);
            let spent = start_fuel - local_fuel;
            WASM_ACTIVE_FUEL.with(|cell| cell.set(Some(parent_fuel.saturating_sub(spent))));
            result
        } else {
            let mut local_fuel = fuel;
            self.execute(function_index, arguments, depth, &mut local_fuel)
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn call(&self, export_name: &str, arguments: &[Val]) -> Result<Vec<Val>, String> {
        self.call_with_fuel(export_name, arguments, DEFAULT_WASM_FUEL)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn call_with_fuel(
        &self,
        export_name: &str,
        arguments: &[Val],
        fuel: u64,
    ) -> Result<Vec<Val>, String> {
        match self.inner.compiled.parsed.exports.get(export_name) {
            Some(ExportKind::Function(index)) => {
                self.invoke_values_with_fuel(*index, arguments, fuel)
            }
            Some(_) => Err(format!(
                "WebAssembly export {export_name} is not a function"
            )),
            None => Err(format!("WebAssembly export {export_name} not found")),
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn export(&self, name: &str) -> Option<ExportKind> {
        self.inner.compiled.parsed.exports.get(name).copied()
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn exported_memory(&self, name: &str) -> Option<Rc<RefCell<Memory>>> {
        let ExportKind::Memory(index) = *self.inner.compiled.parsed.exports.get(name)? else {
            return None;
        };
        self.store.borrow().memories.get(index as usize).cloned()
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn exported_table(&self, name: &str) -> Option<Rc<RefCell<Table>>> {
        let ExportKind::Table(index) = *self.inner.compiled.parsed.exports.get(name)? else {
            return None;
        };
        self.store.borrow().tables.get(index as usize).cloned()
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn exported_global(&self, name: &str) -> Option<Rc<RefCell<Global>>> {
        let ExportKind::Global(index) = *self.inner.compiled.parsed.exports.get(name)? else {
            return None;
        };
        self.store.borrow().globals.get(index as usize).cloned()
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn exported_func_import(&self, name: &str) -> Option<ImportValue> {
        let ExportKind::Function(index) = *self.inner.compiled.parsed.exports.get(name)? else {
            return None;
        };
        let func_type = self.inner.compiled.func_type(index).clone();
        // downgrade store so cross-module exported_func_import links cannot form strong cycles
        let inner = self.inner.clone();
        let store = Rc::downgrade(&self.store);
        Some(ImportValue::Function {
            func_type,
            callback: Rc::new(move |args| {
                let Some(store) = store.upgrade() else {
                    return Err("WebAssembly cross-module target instance was dropped".to_string());
                };
                Module {
                    inner: inner.clone(),
                    store,
                }
                .invoke_values(index, args)
            }),
        })
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn read_memory(
        &self,
        index: u32,
        offset: u32,
        len: usize,
    ) -> Result<Vec<u8>, String> {
        let store = self.store.borrow();
        let mem = store
            .memories
            .get(index as usize)
            .ok_or_else(|| "WebAssembly memory index out of range".to_string())?;
        let mut bytes = vec![0; len];
        mem.borrow().read(u64::from(offset), &mut bytes)?;
        Ok(bytes)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn write_memory(&self, index: u32, offset: u32, data: &[u8]) -> Result<(), String> {
        let store = self.store.borrow();
        let mem = store
            .memories
            .get(index as usize)
            .ok_or_else(|| "WebAssembly memory index out of range".to_string())?;
        mem.borrow_mut().write(u64::from(offset), data)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn memory_size(&self, index: u32) -> Result<u32, String> {
        let store = self.store.borrow();
        let mem = store
            .memories
            .get(index as usize)
            .ok_or_else(|| "WebAssembly memory index out of range".to_string())?;
        Ok(mem.borrow().pages())
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn table_size(&self, index: u32) -> Result<u32, String> {
        let store = self.store.borrow();
        let table = store
            .tables
            .get(index as usize)
            .ok_or_else(|| "WebAssembly table index out of range".to_string())?;
        Ok(table.borrow().elements.len() as u32)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn get_global(&self, export_name: &str) -> Result<Val, String> {
        let Some(ExportKind::Global(index)) = self.inner.compiled.parsed.exports.get(export_name)
        else {
            return Err(format!("WebAssembly global export {export_name} not found"));
        };
        let store = self.store.borrow();
        Ok(store.globals[*index as usize].borrow().value.clone())
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn set_global(&self, export_name: &str, value: Val) -> Result<(), String> {
        let Some(ExportKind::Global(index)) = self.inner.compiled.parsed.exports.get(export_name)
        else {
            return Err(format!("WebAssembly global export {export_name} not found"));
        };
        let store = self.store.borrow();
        let mut global = store.globals[*index as usize].borrow_mut();
        if !global.ty.mutable {
            return Err(format!("WebAssembly global {export_name} is immutable"));
        }
        if global.ty.value_type != value.val_type() {
            return Err(format!("WebAssembly global {export_name} type mismatch"));
        }
        global.value = value;
        Ok(())
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn validate_entry(
        &self,
        function_index: u32,
        arguments: &[Val],
        depth: usize,
    ) -> Result<(FuncEntry<'_>, &FuncType), String> {
        if depth > MAX_WASM_CALL_DEPTH {
            return Err("WebAssembly call stack limit exceeded".to_string());
        }
        let func_type = self
            .inner
            .function_type(function_index)
            .ok_or_else(|| "WebAssembly call refers to a missing function".to_string())?;
        let entry = self.inner.entry(function_index);
        if arguments.len() != func_type.params.len() {
            return Err(format!(
                "WebAssembly function expected {} arguments, received {}",
                func_type.params.len(),
                arguments.len()
            ));
        }
        for (arg, &expected) in arguments.iter().zip(func_type.params.iter()) {
            if arg.val_type() != expected {
                return Err("WebAssembly argument type mismatch".to_string());
            }
        }
        Ok((entry, func_type))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn build_initial_frame(
        function_index: u32,
        initial_func: &DefinedFunction,
        arguments: &[Val],
    ) -> ExecFrame {
        let mut locals = Vec::with_capacity(arguments.len() + initial_func.locals.len());
        locals.extend_from_slice(arguments);
        locals.extend(initial_func.locals.iter().copied().map(Val::default_for));
        ExecFrame {
            func_index: function_index,
            locals,
            pc: 0,
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn invoke_host(
        callback: &HostFn,
        func_type: &FuncType,
        arguments: &[Val],
        next_depth: usize,
        fuel: &mut u64,
    ) -> Result<Vec<Val>, String> {
        let guard = HostCallGuard::enter(next_depth, *fuel);
        let result = callback(arguments);
        if let Some(remaining) = guard.remaining_fuel() {
            *fuel = remaining;
        }
        drop(guard);
        Self::check_host_results(result, func_type)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn check_host_results(
        result: Result<Vec<Val>, String>,
        func_type: &FuncType,
    ) -> Result<Vec<Val>, String> {
        let results = result?;
        if results.len() != func_type.results.len()
            || results
                .iter()
                .zip(func_type.results.iter())
                .any(|(val, &expected)| val.val_type() != expected)
        {
            return Err("WebAssembly host function returned invalid result types".to_string());
        }
        Ok(results)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn return_values(
        stack: &mut Vec<Val>,
        base: usize,
        result: Result<Vec<Val>, String>,
    ) -> Result<(), String> {
        let results = result?;
        if results.len() > MAX_WASM_STACK - base {
            return Err("WebAssembly operand stack limit exceeded".to_string());
        }
        stack.truncate(base);
        stack.extend(results);
        Ok(())
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn push_defined_frame<'a>(
        callee_index: u32,
        callee_func: &'a DefinedFunction,
        callee_type: &FuncType,
        base_stack: usize,
        stack: &mut Vec<Val>,
        frames: &mut Calls,
        active: &mut ExecFrame,
    ) -> &'a [Instr] {
        // each depth reuses its local and label buffers until this invocation returns
        if frames.depth == frames.callers.len() {
            frames.callers.push(ExecFrame::default());
        }
        active.pc += 1;
        std::mem::swap(active, &mut frames.callers[frames.depth]);
        frames.depth += 1;
        active.func_index = callee_index;
        active.pc = 0;
        active
            .locals
            .reserve(callee_type.params.len() + callee_func.locals.len());
        active.locals.extend(stack.drain(base_stack..));
        active
            .locals
            .extend(callee_func.locals.iter().copied().map(Val::default_for));
        &callee_func.code
    }

    fn execute(
        &self,
        function_index: u32,
        arguments: &[Val],
        depth: usize,
        fuel: &mut u64,
    ) -> Result<Vec<Val>, String> {
        let (entry, func_type) = self.validate_entry(function_index, arguments, depth)?;
        let initial_func = match entry {
            FuncEntry::Imported(callback) => {
                return Self::invoke_host(callback, func_type, arguments, depth + 1, fuel);
            }
            FuncEntry::Defined(func) => func,
        };

        let mut code: &[Instr] = &initial_func.code;
        let mut stack: Vec<Val> = Vec::new();
        let mut frames = Calls::default();
        let mut active = Self::build_initial_frame(function_index, initial_func, arguments);

        loop {
            while active.pc < code.len() {
                if *fuel & 0x3fff == 0 {
                    poll_execution(fuel)?;
                }
                *fuel -= 1;
                let callee = match &code[active.pc] {
                    Instr::I32Binary {
                        op,
                        left,
                        right,
                        output,
                    } => {
                        exec_i32(*op, *left, *right, *output, &mut active.locals, &mut stack)?;
                        active.pc += 1;
                        continue;
                    }
                    Instr::Call(callee) => *callee,
                    Instr::CallIndirect {
                        type_index,
                        table_index,
                    } => {
                        let entry = self.indirect_target(
                            *type_index,
                            *table_index,
                            pop_i32(&mut stack) as u32 as usize,
                        )?;
                        if entry.owner_id != self.inner.id {
                            Self::call_foreign(&entry, depth + frames.depth + 1, fuel, &mut stack)?;
                            active.pc += 1;
                            continue;
                        }
                        entry.func_index
                    }
                    Instr::Unreachable => {
                        return Err("WebAssembly unreachable instruction trapped".to_string());
                    }
                    Instr::Nop => {
                        active.pc += 1;
                        continue;
                    }
                    Instr::Unless { condition, pc } => {
                        active.pc = if condition.read(&active.locals, &mut stack) == 0 {
                            *pc as usize
                        } else {
                            active.pc + 1
                        };
                        continue;
                    }
                    Instr::Br(target) => {
                        active.pc = target.jump(&mut stack);
                        continue;
                    }
                    Instr::BrIf { condition, target } => {
                        active.pc = if condition.read(&active.locals, &mut stack) != 0 {
                            target.jump(&mut stack)
                        } else {
                            active.pc + 1
                        };
                        continue;
                    }
                    Instr::BrTable(targets) => {
                        let selector = pop_i32(&mut stack) as u32 as usize;
                        active.pc = targets[selector.min(targets.len() - 1)].jump(&mut stack);
                        continue;
                    }
                    instr => {
                        self.exec_step(instr, &mut active.locals, &mut stack)?;
                        active.pc += 1;
                        continue;
                    }
                };
                if let Some(next_code) =
                    self.call_callee(callee, depth, fuel, &mut stack, &mut frames, &mut active)?
                {
                    code = next_code;
                }
            }
            if frames.depth == 0 {
                return Ok(stack);
            }
            active.locals.clear();
            frames.depth -= 1;
            std::mem::swap(&mut active, &mut frames.callers[frames.depth]);
            code = match self.inner.entry(active.func_index) {
                FuncEntry::Defined(func) => &func.code,
                FuncEntry::Imported(_) => unreachable!("caller is defined"),
            };
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn indirect_target(
        &self,
        type_index: u32,
        table_index: u32,
        elem_index: usize,
    ) -> Result<Rc<TableEntry>, String> {
        let entry = {
            let store = self.store.borrow();
            let table = store.tables[table_index as usize].borrow();
            let slot = table
                .elements
                .get(elem_index)
                .ok_or_else(|| "WebAssembly indirect call index out of bounds".to_string())?;
            match slot {
                Val::FuncRef(Some(func_ref)) => Rc::clone(&func_ref.0),
                Val::FuncRef(None) => {
                    return Err(
                        "WebAssembly indirect call hit uninitialized table element".to_string()
                    );
                }
                _ => {
                    return Err("WebAssembly indirect call targets non-funcref table".to_string());
                }
            }
        };
        let expected_type = &self.inner.compiled.parsed.types[type_index as usize];
        if &entry.func_type != expected_type {
            return Err("WebAssembly indirect call signature mismatch".to_string());
        }
        Ok(entry)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_foreign(
        entry: &TableEntry,
        next_depth: usize,
        fuel: &mut u64,
        stack: &mut Vec<Val>,
    ) -> Result<(), String> {
        let expected_type = &entry.func_type;
        if next_depth > MAX_WASM_CALL_DEPTH {
            return Err("WebAssembly call stack limit exceeded".to_string());
        }
        let base_stack = stack.len() - expected_type.params.len();
        let args = &stack[base_stack..];
        let results = match &entry.target {
            TableTarget::Imported(callback) => {
                Self::invoke_host(callback, expected_type, args, next_depth, fuel)
            }
            TableTarget::Defined { inner, store } => {
                let Some(store) = store.upgrade() else {
                    return Err("WebAssembly indirect call target instance was dropped".to_string());
                };
                let callee_module = Module {
                    inner: Rc::clone(inner),
                    store,
                };
                callee_module.execute(entry.func_index, args, next_depth, fuel)
            }
        };
        Self::return_values(stack, base_stack, results)
    }

    // outline instruction groups in debug builds so one stack frame never sums all opcodes
    #[cfg_attr(debug_assertions, inline(never))]
    #[cfg_attr(not(debug_assertions), inline(always))]
    fn exec_step(
        &self,
        instr: &Instr,
        locals: &mut [Val],
        stack: &mut Vec<Val>,
    ) -> Result<(), String> {
        match instr {
            Instr::Drop
            | Instr::Select
            | Instr::LocalGet(_)
            | Instr::LocalSet(_)
            | Instr::LocalTee(_)
            | Instr::GlobalGet(_)
            | Instr::GlobalSet(_)
            | Instr::I32Const(_)
            | Instr::I64Const(_)
            | Instr::F32Const(_)
            | Instr::F64Const(_) => self.exec_var_const(instr, locals, stack),
            Instr::I32Load(_)
            | Instr::I64Load(_)
            | Instr::F32Load(_)
            | Instr::F64Load(_)
            | Instr::I32Load8S(_)
            | Instr::I32Load8U(_)
            | Instr::I32Load16S(_)
            | Instr::I32Load16U(_)
            | Instr::I64Load8S(_)
            | Instr::I64Load8U(_)
            | Instr::I64Load16S(_)
            | Instr::I64Load16U(_)
            | Instr::I64Load32S(_)
            | Instr::I64Load32U(_)
            | Instr::I32Store(_)
            | Instr::I64Store(_)
            | Instr::F32Store(_)
            | Instr::F64Store(_)
            | Instr::I32Store8(_)
            | Instr::I32Store16(_)
            | Instr::I64Store8(_)
            | Instr::I64Store16(_)
            | Instr::I64Store32(_)
            | Instr::MemorySize(_)
            | Instr::MemoryGrow(_) => self.exec_memory(instr, locals, stack),
            Instr::MemoryInit { .. }
            | Instr::DataDrop(_)
            | Instr::MemoryCopy { .. }
            | Instr::MemoryFill(_)
            | Instr::TableInit { .. }
            | Instr::ElemDrop(_)
            | Instr::TableCopy { .. } => self.exec_bulk(instr, stack),
            Instr::AtomicNotify(_)
            | Instr::AtomicWait { .. }
            | Instr::AtomicFence
            | Instr::Atomic { .. } => self.exec_atomic(instr, stack),
            Instr::RefNull(_)
            | Instr::RefIsNull
            | Instr::RefFunc(_)
            | Instr::TableGet(_)
            | Instr::TableSet(_)
            | Instr::TableGrow(_)
            | Instr::TableSize(_)
            | Instr::TableFill(_) => self.exec_ref_table(instr, stack),
            Instr::V128Const(bytes) => push_val(stack, Val::V128(*bytes)),
            Instr::V128Shuffle(lanes) => exec_simd_shuffle(lanes, stack),
            Instr::V128Mem { op, arg, lane } => self.exec_simd_mem(*op, *arg, *lane, stack),
            Instr::V128Lane { op, lane } => exec_simd_lane(*op, *lane, stack),
            Instr::V128Op(op) => exec_simd_op(*op, stack),
            Instr::I32Eqz
            | Instr::I32Clz
            | Instr::I32Ctz
            | Instr::I32Popcnt
            | Instr::I32Extend8S
            | Instr::I32Extend16S => exec_i32_op(instr, stack),
            Instr::I64Eqz
            | Instr::I64Eq
            | Instr::I64Ne
            | Instr::I64LtS
            | Instr::I64LtU
            | Instr::I64GtS
            | Instr::I64GtU
            | Instr::I64LeS
            | Instr::I64LeU
            | Instr::I64GeS
            | Instr::I64GeU
            | Instr::I64Clz
            | Instr::I64Ctz
            | Instr::I64Popcnt
            | Instr::I64Add
            | Instr::I64Sub
            | Instr::I64Mul
            | Instr::I64DivS
            | Instr::I64DivU
            | Instr::I64RemS
            | Instr::I64RemU
            | Instr::I64And
            | Instr::I64Or
            | Instr::I64Xor
            | Instr::I64Shl
            | Instr::I64ShrS
            | Instr::I64ShrU
            | Instr::I64Rotl
            | Instr::I64Rotr
            | Instr::I64Extend8S
            | Instr::I64Extend16S
            | Instr::I64Extend32S => exec_i64_op(instr, stack),
            Instr::F32Eq
            | Instr::F32Ne
            | Instr::F32Lt
            | Instr::F32Gt
            | Instr::F32Le
            | Instr::F32Ge
            | Instr::F64Eq
            | Instr::F64Ne
            | Instr::F64Lt
            | Instr::F64Gt
            | Instr::F64Le
            | Instr::F64Ge
            | Instr::F32Abs
            | Instr::F32Neg
            | Instr::F32Ceil
            | Instr::F32Floor
            | Instr::F32Trunc
            | Instr::F32Nearest
            | Instr::F32Sqrt
            | Instr::F32Add
            | Instr::F32Sub
            | Instr::F32Mul
            | Instr::F32Div
            | Instr::F32Min
            | Instr::F32Max
            | Instr::F32Copysign
            | Instr::F64Abs
            | Instr::F64Neg
            | Instr::F64Ceil
            | Instr::F64Floor
            | Instr::F64Trunc
            | Instr::F64Nearest
            | Instr::F64Sqrt
            | Instr::F64Add
            | Instr::F64Sub
            | Instr::F64Mul
            | Instr::F64Div
            | Instr::F64Min
            | Instr::F64Max
            | Instr::F64Copysign => exec_float_op(instr, stack),
            _ => exec_conv_op(instr, stack),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    #[cfg_attr(not(debug_assertions), inline(always))]
    fn exec_var_const(
        &self,
        instr: &Instr,
        locals: &mut [Val],
        stack: &mut Vec<Val>,
    ) -> Result<(), String> {
        match instr {
            Instr::Drop => {
                stack.pop();
                Ok(())
            }
            Instr::Select => {
                let cond = pop_i32(stack);
                let val2 = stack.pop().expect("validated stack");
                let val1 = stack.pop().expect("validated stack");
                push_val(stack, if cond != 0 { val1 } else { val2 })
            }
            Instr::LocalGet(idx) => push_val(stack, locals[*idx as usize].clone()),
            Instr::LocalSet(idx) => {
                locals[*idx as usize] = stack.pop().expect("validated stack");
                Ok(())
            }
            Instr::LocalTee(idx) => {
                locals[*idx as usize] = stack.last().expect("validated stack").clone();
                Ok(())
            }
            Instr::GlobalGet(idx) => {
                let val = self.store.borrow().globals[*idx as usize]
                    .borrow()
                    .value
                    .clone();
                push_val(stack, val)
            }
            Instr::GlobalSet(idx) => {
                let val = stack.pop().expect("validated stack");
                self.store.borrow().globals[*idx as usize]
                    .borrow_mut()
                    .value = val;
                Ok(())
            }
            Instr::I32Const(v) => push_val(stack, Val::I32(*v)),
            Instr::I64Const(v) => push_val(stack, Val::I64(*v)),
            Instr::F32Const(v) => push_val(stack, Val::F32(*v)),
            Instr::F64Const(v) => push_val(stack, Val::F64(*v)),
            _ => unreachable!("non-var/const instruction"),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    #[cfg_attr(not(debug_assertions), inline(always))]
    fn exec_memory(
        &self,
        instr: &Instr,
        locals: &[Val],
        stack: &mut Vec<Val>,
    ) -> Result<(), String> {
        let loaded = match instr {
            Instr::I32Load(arg) => {
                let addr = effective_addr(arg.base.read(locals, stack), arg.offset);
                Val::I32(i32::from_le_bytes(self.load_array(addr)?))
            }
            Instr::I64Load(arg) => {
                let addr = effective_addr(arg.base.read(locals, stack), arg.offset);
                Val::I64(i64::from_le_bytes(self.load_array(addr)?))
            }
            Instr::F32Load(arg) => {
                let addr = effective_addr(arg.base.read(locals, stack), arg.offset);
                Val::F32(f32::from_le_bytes(self.load_array(addr)?))
            }
            Instr::F64Load(arg) => {
                let addr = effective_addr(arg.base.read(locals, stack), arg.offset);
                Val::F64(f64::from_le_bytes(self.load_array(addr)?))
            }
            Instr::I32Load8S(arg) => {
                let addr = effective_addr(arg.base.read(locals, stack), arg.offset);
                let [b] = self.load_array(addr)?;
                Val::I32(i32::from(b as i8))
            }
            Instr::I32Load8U(arg) => {
                let addr = effective_addr(arg.base.read(locals, stack), arg.offset);
                let [b] = self.load_array(addr)?;
                Val::I32(i32::from(b))
            }
            Instr::I32Load16S(arg) => {
                let addr = effective_addr(arg.base.read(locals, stack), arg.offset);
                Val::I32(i32::from(i16::from_le_bytes(self.load_array(addr)?)))
            }
            Instr::I32Load16U(arg) => {
                let addr = effective_addr(arg.base.read(locals, stack), arg.offset);
                Val::I32(i32::from(u16::from_le_bytes(self.load_array(addr)?)))
            }
            Instr::I64Load8S(arg) => {
                let addr = effective_addr(arg.base.read(locals, stack), arg.offset);
                let [b] = self.load_array(addr)?;
                Val::I64(i64::from(b as i8))
            }
            Instr::I64Load8U(arg) => {
                let addr = effective_addr(arg.base.read(locals, stack), arg.offset);
                let [b] = self.load_array(addr)?;
                Val::I64(i64::from(b))
            }
            Instr::I64Load16S(arg) => {
                let addr = effective_addr(arg.base.read(locals, stack), arg.offset);
                Val::I64(i64::from(i16::from_le_bytes(self.load_array(addr)?)))
            }
            Instr::I64Load16U(arg) => {
                let addr = effective_addr(arg.base.read(locals, stack), arg.offset);
                Val::I64(i64::from(u16::from_le_bytes(self.load_array(addr)?)))
            }
            Instr::I64Load32S(arg) => {
                let addr = effective_addr(arg.base.read(locals, stack), arg.offset);
                Val::I64(i64::from(i32::from_le_bytes(self.load_array(addr)?)))
            }
            Instr::I64Load32U(arg) => {
                let addr = effective_addr(arg.base.read(locals, stack), arg.offset);
                Val::I64(i64::from(u32::from_le_bytes(self.load_array(addr)?)))
            }
            Instr::MemorySize(mem_idx) => {
                let pages = self.store.borrow().memories[*mem_idx as usize]
                    .borrow()
                    .pages();
                Val::I32(pages as i32)
            }
            Instr::MemoryGrow(mem_idx) => {
                let delta = pop_i32(stack) as u32;
                let old = self.store.borrow().memories[*mem_idx as usize]
                    .borrow_mut()
                    .grow(delta);
                Val::I32(old)
            }
            _ => return self.exec_store(instr, locals, stack),
        };
        push_val(stack, loaded)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    #[cfg_attr(not(debug_assertions), inline(always))]
    fn exec_store(
        &self,
        instr: &Instr,
        locals: &[Val],
        stack: &mut Vec<Val>,
    ) -> Result<(), String> {
        let mut buf = [0u8; 8];
        let (addr, len) = match instr {
            Instr::I32Store(arg) => {
                let bytes = arg.value.read(locals, stack).to_le_bytes();
                buf[..4].copy_from_slice(&bytes);
                (effective_addr(arg.base.read(locals, stack), arg.offset), 4)
            }
            Instr::I64Store(arg) => {
                let bytes = pop_i64(stack).to_le_bytes();
                buf[..8].copy_from_slice(&bytes);
                (effective_addr(arg.base.read(locals, stack), arg.offset), 8)
            }
            Instr::F32Store(arg) => {
                let bytes = pop_f32(stack).to_le_bytes();
                buf[..4].copy_from_slice(&bytes);
                (effective_addr(arg.base.read(locals, stack), arg.offset), 4)
            }
            Instr::F64Store(arg) => {
                let bytes = pop_f64(stack).to_le_bytes();
                buf[..8].copy_from_slice(&bytes);
                (effective_addr(arg.base.read(locals, stack), arg.offset), 8)
            }
            Instr::I32Store8(arg) => {
                buf[0] = arg.value.read(locals, stack) as u8;
                (effective_addr(arg.base.read(locals, stack), arg.offset), 1)
            }
            Instr::I32Store16(arg) => {
                let bytes = (arg.value.read(locals, stack) as u16).to_le_bytes();
                buf[..2].copy_from_slice(&bytes);
                (effective_addr(arg.base.read(locals, stack), arg.offset), 2)
            }
            Instr::I64Store8(arg) => {
                buf[0] = pop_i64(stack) as u8;
                (effective_addr(arg.base.read(locals, stack), arg.offset), 1)
            }
            Instr::I64Store16(arg) => {
                let bytes = (pop_i64(stack) as u16).to_le_bytes();
                buf[..2].copy_from_slice(&bytes);
                (effective_addr(arg.base.read(locals, stack), arg.offset), 2)
            }
            Instr::I64Store32(arg) => {
                let bytes = (pop_i64(stack) as u32).to_le_bytes();
                buf[..4].copy_from_slice(&bytes);
                (effective_addr(arg.base.read(locals, stack), arg.offset), 4)
            }
            _ => unreachable!("non-store memory instruction"),
        };
        self.store_bytes(addr, &buf[..len])
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn exec_atomic(&self, instr: &Instr, stack: &mut Vec<Val>) -> Result<(), String> {
        let store = self.store.borrow();
        let result = match instr {
            Instr::AtomicNotify(arg) => {
                let count = pop_i32(stack) as u32;
                let addr = atomic_addr(pop_i32(stack), arg.offset, 4)?;
                let mem = store.memories[0].borrow();
                mem.check(addr, 4)?;
                // nothing can wait on an unshared memory
                let woken = mem
                    .shared
                    .as_ref()
                    .map_or(0, |shared| shared.notify(addr as usize, count as usize));
                Val::I32(woken as i32)
            }
            Instr::AtomicWait { arg, wide } => {
                let timeout = pop_i64(stack);
                let (expected, width) = if *wide {
                    (pop_i64(stack) as u64, 8)
                } else {
                    (u64::from(pop_i32(stack) as u32), 4)
                };
                let addr = atomic_addr(pop_i32(stack), arg.offset, width)?;
                let shared = {
                    let mem = store.memories[0].borrow();
                    mem.check(addr, width)?;
                    mem.shared.clone()
                };
                drop(store);
                let Some(shared) = shared else {
                    return Err("WebAssembly atomic wait expected shared memory".to_string());
                };
                // a negative timeout waits without end
                let timeout = u64::try_from(timeout).ok().map(Duration::from_nanos);
                let start = WEB_CALL.get().map(|_| Instant::now());
                let outcome = shared.wait(addr as usize, width, expected, timeout);
                if let Some(start) = start
                    && matches!(outcome, Some(WaitOutcome::Woken | WaitOutcome::TimedOut))
                    && let Some(mut call) = WEB_CALL.get()
                {
                    call.waited(start, Instant::now());
                    WEB_CALL.set(Some(call));
                }
                Val::I32(match outcome {
                    Some(WaitOutcome::Woken) => 0,
                    Some(WaitOutcome::NotEqual) => 1,
                    Some(WaitOutcome::TimedOut) => 2,
                    Some(WaitOutcome::Stopped) => {
                        return Err(EXECUTION_STOPPED.to_string());
                    }
                    None => {
                        return Err("WebAssembly atomic wait cannot block this thread".to_string());
                    }
                })
            }
            Instr::Atomic {
                op,
                arg,
                wide,
                width,
            } => {
                let pop = |stack: &mut Vec<Val>| {
                    if *wide {
                        pop_i64(stack) as u64
                    } else {
                        u64::from(pop_i32(stack) as u32)
                    }
                };
                let replacement = if *op == AtomicOp::CompareExchange {
                    pop(stack)
                } else {
                    0
                };
                let operand = if *op == AtomicOp::Load { 0 } else { pop(stack) };
                let width = usize::from(*width);
                let addr = atomic_addr(pop_i32(stack), arg.offset, width)?;
                let mut mem = store.memories[0].borrow_mut();
                mem.check(addr, width)?;
                let mem = &mut *mem;
                let start = addr as usize;
                let held = match &mem.shared {
                    Some(shared) => shared
                        .atomic(start, width, *op, operand, replacement)
                        .ok_or_else(|| OUT_OF_BOUNDS.to_string())?,
                    None => plain_atomic(
                        &mut mem.data[start..start + width],
                        *op,
                        operand,
                        replacement,
                    ),
                };
                if *op == AtomicOp::Store {
                    return Ok(());
                }
                if *wide {
                    Val::I64(held as i64)
                } else {
                    Val::I32(held as u32 as i32)
                }
            }
            _ => return Ok(()),
        };
        push_val(stack, result)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn exec_bulk(&self, instr: &Instr, stack: &mut Vec<Val>) -> Result<(), String> {
        match instr {
            Instr::MemoryInit {
                data_index,
                mem_index,
            } => {
                let n = pop_i32(stack) as u32 as u64;
                let s = pop_i32(stack) as u32 as u64;
                let d = pop_i32(stack) as u32 as u64;
                let store = self.store.borrow();
                let index = *data_index as usize;
                let seg = if store.data_segments[index] {
                    self.inner.compiled.parsed.parsed_data[index]
                        .bytes
                        .as_slice()
                } else {
                    &[]
                };
                let mut mem = store.memories[*mem_index as usize].borrow_mut();
                let (s_end, d_end) =
                    checked_copy_bounds(s, d, n, seg.len(), mem.len(), "memory.init")?;
                debug_assert_eq!(d_end - d as usize, s_end - s as usize);
                mem.write(d, &seg[s as usize..s_end])?;
            }
            Instr::DataDrop(data_index) => {
                self.store.borrow_mut().data_segments[*data_index as usize] = false;
            }
            Instr::MemoryCopy { dst_mem, src_mem } => {
                let n = pop_i32(stack) as u32 as u64;
                let s = pop_i32(stack) as u32 as u64;
                let d = pop_i32(stack) as u32 as u64;
                let store = self.store.borrow();
                if dst_mem == src_mem {
                    let mut mem = store.memories[*dst_mem as usize].borrow_mut();
                    let len = mem.len();
                    checked_copy_bounds(s, d, n, len, len, "memory.copy")?;
                    mem.copy_within(s as usize, d as usize, n as usize);
                } else {
                    let src = store.memories[*src_mem as usize].borrow();
                    let mut dst = store.memories[*dst_mem as usize].borrow_mut();
                    let (s_end, _) =
                        checked_copy_bounds(s, d, n, src.len(), dst.len(), "memory.copy")?;
                    dst.write(d, &src.bytes(s as usize, s_end))?;
                }
            }
            Instr::MemoryFill(mem_index) => {
                let n = pop_i32(stack) as u32 as u64;
                let val = pop_i32(stack) as u8;
                let d = pop_i32(stack) as u32 as u64;
                let store = self.store.borrow();
                let mut mem = store.memories[*mem_index as usize].borrow_mut();
                let (_, d_end) =
                    checked_copy_bounds(0, d, n, n as usize, mem.len(), "memory.fill")?;
                mem.fill(d as usize, d_end, val);
            }
            Instr::TableInit {
                elem_index,
                table_index,
            } => {
                let n = pop_i32(stack) as u32 as u64;
                let s = pop_i32(stack) as u32 as u64;
                let d = pop_i32(stack) as u32 as u64;
                let store = self.store.borrow();
                let seg = &store.elem_segments[*elem_index as usize];
                let mut table = store.tables[*table_index as usize].borrow_mut();
                let (s_end, d_end) =
                    checked_copy_bounds(s, d, n, seg.len(), table.elements.len(), "table.init")?;
                table.elements[d as usize..d_end].clone_from_slice(&seg[s as usize..s_end]);
            }
            Instr::ElemDrop(elem_index) => {
                self.store.borrow_mut().elem_segments[*elem_index as usize].clear();
            }
            Instr::TableCopy {
                dst_table,
                src_table,
            } => {
                let n = pop_i32(stack) as u32 as u64;
                let s = pop_i32(stack) as u32 as u64;
                let d = pop_i32(stack) as u32 as u64;
                let store = self.store.borrow();
                // check pointer identity as well as table index in case two imports alias one table
                if dst_table == src_table
                    || Rc::ptr_eq(
                        &store.tables[*dst_table as usize],
                        &store.tables[*src_table as usize],
                    )
                {
                    let mut table = store.tables[*dst_table as usize].borrow_mut();
                    let len = table.elements.len();
                    let _ = checked_copy_bounds(s, d, n, len, len, "table.copy")?;
                    let count = n as usize;
                    if d <= s {
                        for i in 0..count {
                            table.elements[d as usize + i] = table.elements[s as usize + i].clone();
                        }
                    } else {
                        for i in (0..count).rev() {
                            table.elements[d as usize + i] = table.elements[s as usize + i].clone();
                        }
                    }
                } else {
                    let src = store.tables[*src_table as usize].borrow();
                    let mut dst = store.tables[*dst_table as usize].borrow_mut();
                    let (s_end, d_end) = checked_copy_bounds(
                        s,
                        d,
                        n,
                        src.elements.len(),
                        dst.elements.len(),
                        "table.copy",
                    )?;
                    dst.elements[d as usize..d_end]
                        .clone_from_slice(&src.elements[s as usize..s_end]);
                }
            }
            _ => unreachable!("non-bulk instruction"),
        }
        Ok(())
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn exec_ref_table(&self, instr: &Instr, stack: &mut Vec<Val>) -> Result<(), String> {
        match instr {
            Instr::RefNull(ty) => push_val(stack, Val::default_for(*ty)),
            Instr::RefIsNull => {
                let is_null = match stack.pop() {
                    Some(Val::FuncRef(None) | Val::ExternRef(None)) => 1,
                    Some(Val::FuncRef(Some(_)) | Val::ExternRef(Some(_))) => 0,
                    _ => unreachable!("validated ref operand"),
                };
                push_val(stack, Val::I32(is_null))
            }
            Instr::RefFunc(func_idx) => {
                let entry = make_table_entry(&self.inner, &self.store, *func_idx);
                push_val(stack, Val::FuncRef(Some(FuncRef(Rc::new(entry)))))
            }
            Instr::TableGet(table_idx) => {
                let idx = pop_i32(stack) as u32 as usize;
                let val = {
                    let store = self.store.borrow();
                    let table = store.tables[*table_idx as usize].borrow();
                    table
                        .elements
                        .get(idx)
                        .cloned()
                        .ok_or_else(|| "WebAssembly table.get out of bounds".to_string())?
                };
                push_val(stack, val)
            }
            Instr::TableSet(table_idx) => {
                let val = stack.pop().expect("validated table.set value");
                let idx = pop_i32(stack) as u32 as usize;
                let store = self.store.borrow();
                let mut table = store.tables[*table_idx as usize].borrow_mut();
                let slot = table
                    .elements
                    .get_mut(idx)
                    .ok_or_else(|| "WebAssembly table.set out of bounds".to_string())?;
                *slot = val;
                Ok(())
            }
            Instr::TableGrow(table_idx) => {
                let delta = pop_i32(stack) as u32;
                let init = stack.pop().expect("validated table.grow init");
                let old = self.store.borrow().tables[*table_idx as usize]
                    .borrow_mut()
                    .grow(delta, init);
                push_val(stack, Val::I32(old))
            }
            Instr::TableSize(table_idx) => {
                let len = self.store.borrow().tables[*table_idx as usize]
                    .borrow()
                    .elements
                    .len() as i32;
                push_val(stack, Val::I32(len))
            }
            Instr::TableFill(table_idx) => {
                let n = pop_i32(stack) as u32 as u64;
                let val = stack.pop().expect("validated table.fill value");
                let d = pop_i32(stack) as u32 as u64;
                let store = self.store.borrow();
                let mut table = store.tables[*table_idx as usize].borrow_mut();
                let (_, d_end) =
                    checked_copy_bounds(0, d, n, n as usize, table.elements.len(), "table.fill")?;
                table.elements[d as usize..d_end].fill(val);
                Ok(())
            }
            _ => unreachable!("non-ref/table instruction"),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn exec_simd_mem(
        &self,
        op: u8,
        arg: MemArg,
        lane: u8,
        stack: &mut Vec<Val>,
    ) -> Result<(), String> {
        match op {
            0x00..=0x0a | 0x5c | 0x5d => self.exec_simd_load(op, arg, stack),
            0x0b | 0x54..=0x5b => self.exec_simd_store_or_lane(op, arg, lane, stack),
            _ => unreachable!("validated simd mem op"),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn exec_simd_load(&self, op: u8, arg: MemArg, stack: &mut Vec<Val>) -> Result<(), String> {
        let addr = effective_addr(pop_i32(stack), arg.offset);
        let out = match op {
            0x00 => self.load_array::<16>(addr)?,
            0x01..=0x06 => self.exec_simd_load_extend(op, addr)?,
            0x07 => [self.load_array::<1>(addr)?[0]; 16],
            0x08 => {
                let c = self.load_array::<2>(addr)?;
                let mut out = [0u8; 16];
                for dst in out.as_chunks_mut::<2>().0 {
                    *dst = c;
                }
                out
            }
            0x09 => {
                let c = self.load_array::<4>(addr)?;
                let mut out = [0u8; 16];
                for dst in out.as_chunks_mut::<4>().0 {
                    *dst = c;
                }
                out
            }
            0x0a => {
                let c = self.load_array::<8>(addr)?;
                let mut out = [0u8; 16];
                out[..8].copy_from_slice(&c);
                out[8..].copy_from_slice(&c);
                out
            }
            0x5c => {
                let c = self.load_array::<4>(addr)?;
                let mut out = [0u8; 16];
                out[..4].copy_from_slice(&c);
                out
            }
            0x5d => {
                let c = self.load_array::<8>(addr)?;
                let mut out = [0u8; 16];
                out[..8].copy_from_slice(&c);
                out
            }
            _ => unreachable!("validated simd load op"),
        };
        push_val(stack, Val::V128(out))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn exec_simd_load_extend(&self, op: u8, addr: u64) -> Result<[u8; 16], String> {
        let raw = self.load_array::<8>(addr)?;
        let mut out = [0u8; 16];
        match op {
            0x01 => {
                for (i, &b) in raw.iter().enumerate() {
                    out[i * 2..i * 2 + 2].copy_from_slice(&(i16::from(b as i8)).to_le_bytes());
                }
            }
            0x02 => {
                for (i, &b) in raw.iter().enumerate() {
                    out[i * 2..i * 2 + 2].copy_from_slice(&(u16::from(b)).to_le_bytes());
                }
            }
            0x03 => {
                for (i, c) in raw.as_chunks::<2>().0.iter().enumerate() {
                    let v = i32::from(i16::from_le_bytes(*c));
                    out[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
                }
            }
            0x04 => {
                for (i, c) in raw.as_chunks::<2>().0.iter().enumerate() {
                    let v = u32::from(u16::from_le_bytes(*c));
                    out[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
                }
            }
            0x05 => {
                for (i, c) in raw.as_chunks::<4>().0.iter().enumerate() {
                    let v = i64::from(i32::from_le_bytes(*c));
                    out[i * 8..i * 8 + 8].copy_from_slice(&v.to_le_bytes());
                }
            }
            0x06 => {
                for (i, c) in raw.as_chunks::<4>().0.iter().enumerate() {
                    let v = u64::from(u32::from_le_bytes(*c));
                    out[i * 8..i * 8 + 8].copy_from_slice(&v.to_le_bytes());
                }
            }
            _ => unreachable!(),
        }
        Ok(out)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn exec_simd_store_or_lane(
        &self,
        op: u8,
        arg: MemArg,
        lane: u8,
        stack: &mut Vec<Val>,
    ) -> Result<(), String> {
        let mut vec = pop_v128(stack);
        let addr = effective_addr(pop_i32(stack), arg.offset);
        let idx = lane as usize;
        match op {
            0x0b => self.store_bytes(addr, &vec),
            0x54..=0x57 => {
                match op {
                    0x54 => vec[idx] = self.load_array::<1>(addr)?[0],
                    0x55 => vec[idx * 2..idx * 2 + 2].copy_from_slice(&self.load_array::<2>(addr)?),
                    0x56 => vec[idx * 4..idx * 4 + 4].copy_from_slice(&self.load_array::<4>(addr)?),
                    0x57 => vec[idx * 8..idx * 8 + 8].copy_from_slice(&self.load_array::<8>(addr)?),
                    _ => unreachable!(),
                }
                push_val(stack, Val::V128(vec))
            }
            0x58 => self.store_bytes(addr, &vec[idx..idx + 1]),
            0x59 => self.store_bytes(addr, &vec[idx * 2..idx * 2 + 2]),
            0x5a => self.store_bytes(addr, &vec[idx * 4..idx * 4 + 4]),
            0x5b => self.store_bytes(addr, &vec[idx * 8..idx * 8 + 8]),
            _ => unreachable!("validated simd store/lane op"),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_callee<'a>(
        &'a self,
        callee_index: u32,
        depth: usize,
        fuel: &mut u64,
        stack: &mut Vec<Val>,
        frames: &mut Calls,
        active: &mut ExecFrame,
    ) -> Result<Option<&'a [Instr]>, String> {
        let next_depth = depth + frames.depth + 1;
        if next_depth > MAX_WASM_CALL_DEPTH {
            return Err("WebAssembly call stack limit exceeded".to_string());
        }
        let callee_entry = self.inner.entry(callee_index);
        let callee_type = self.inner.compiled.func_type(callee_index);
        let base_stack = stack.len() - callee_type.params.len();
        match callee_entry {
            FuncEntry::Imported(callback) => {
                let results = Self::invoke_host(
                    callback,
                    callee_type,
                    &stack[base_stack..],
                    next_depth,
                    fuel,
                );
                Self::return_values(stack, base_stack, results)?;
                active.pc += 1;
                Ok(None)
            }
            FuncEntry::Defined(callee_func) => Ok(Some(Self::push_defined_frame(
                callee_index,
                callee_func,
                callee_type,
                base_stack,
                stack,
                frames,
                active,
            ))),
        }
    }

    fn load_array<const N: usize>(&self, addr: u64) -> Result<[u8; N], String> {
        let store = self.store.borrow();
        let mut bytes = [0; N];
        store.memories[0].borrow().read(addr, &mut bytes)?;
        Ok(bytes)
    }

    fn store_bytes(&self, addr: u64, bytes: &[u8]) -> Result<(), String> {
        let store = self.store.borrow();
        store.memories[0].borrow_mut().write(addr, bytes)
    }
}

fn checked_copy_bounds(
    s: u64,
    d: u64,
    n: u64,
    src_len: usize,
    dst_len: usize,
    op: &'static str,
) -> Result<(usize, usize), String> {
    let s_end = s
        .checked_add(n)
        .ok_or_else(|| format!("WebAssembly {op} out of bounds"))?;
    let d_end = d
        .checked_add(n)
        .ok_or_else(|| format!("WebAssembly {op} out of bounds"))?;
    if s_end > src_len as u64 || d_end > dst_len as u64 {
        return Err(format!("WebAssembly {op} out of bounds"));
    }
    Ok((s_end as usize, d_end as usize))
}

#[cfg_attr(debug_assertions, inline(never))]
#[cfg_attr(not(debug_assertions), inline(always))]
fn exec_i32(
    op: I32Binary,
    left: I32Input,
    right: I32Input,
    output: I32Output,
    locals: &mut [Val],
    stack: &mut Vec<Val>,
) -> Result<(), String> {
    let b = right.read(locals, stack);
    let a = left.read(locals, stack);
    let value = eval_i32(op, a, b)?;
    match output {
        I32Output::Stack => push_val(stack, Val::I32(value))?,
        I32Output::Set(i) => locals[i as usize] = Val::I32(value),
        I32Output::Tee(i) => {
            locals[i as usize] = Val::I32(value);
            push_val(stack, Val::I32(value))?;
        }
    }
    Ok(())
}

#[cfg_attr(debug_assertions, inline(never))]
fn eval_i32(op: I32Binary, a: i32, b: i32) -> Result<i32, String> {
    Ok(match op {
        I32Binary::Eq => i32::from(a == b),
        I32Binary::Ne => i32::from(a != b),
        I32Binary::LtS => i32::from(a < b),
        I32Binary::LtU => i32::from((a as u32) < (b as u32)),
        I32Binary::GtS => i32::from(a > b),
        I32Binary::GtU => i32::from((a as u32) > (b as u32)),
        I32Binary::LeS => i32::from(a <= b),
        I32Binary::LeU => i32::from((a as u32) <= (b as u32)),
        I32Binary::GeS => i32::from(a >= b),
        I32Binary::GeU => i32::from((a as u32) >= (b as u32)),
        I32Binary::Add => a.wrapping_add(b),
        I32Binary::Sub => a.wrapping_sub(b),
        I32Binary::Mul => a.wrapping_mul(b),
        I32Binary::DivS => {
            if b == 0 {
                return Err("WebAssembly i32.div_s divided by zero".to_string());
            }
            if a == i32::MIN && b == -1 {
                return Err("WebAssembly i32.div_s overflowed".to_string());
            }
            a.wrapping_div(b)
        }
        I32Binary::DivU => {
            if b == 0 {
                return Err("WebAssembly i32.div_u divided by zero".to_string());
            }
            ((a as u32) / (b as u32)) as i32
        }
        I32Binary::RemS => {
            if b == 0 {
                return Err("WebAssembly i32.rem_s divided by zero".to_string());
            }
            // wasm spec defines i32.rem_s(i32::min, -1) == 0 without trapping
            if a == i32::MIN && b == -1 {
                0
            } else {
                a.wrapping_rem(b)
            }
        }
        I32Binary::RemU => {
            if b == 0 {
                return Err("WebAssembly i32.rem_u divided by zero".to_string());
            }
            ((a as u32) % (b as u32)) as i32
        }
        I32Binary::And => a & b,
        I32Binary::Or => a | b,
        I32Binary::Xor => a ^ b,
        I32Binary::Shl => a.wrapping_shl(b as u32),
        I32Binary::ShrS => a.wrapping_shr(b as u32),
        I32Binary::ShrU => ((a as u32).wrapping_shr(b as u32)) as i32,
        I32Binary::Rotl => a.rotate_left((b as u32) & 31),
        I32Binary::Rotr => a.rotate_right((b as u32) & 31),
    })
}

#[cfg_attr(debug_assertions, inline(never))]
fn exec_i32_op(instr: &Instr, stack: &mut Vec<Val>) -> Result<(), String> {
    let out = match instr {
        Instr::I32Eqz => i32::from(pop_i32(stack) == 0),
        Instr::I32Clz => pop_i32(stack).leading_zeros() as i32,
        Instr::I32Ctz => pop_i32(stack).trailing_zeros() as i32,
        Instr::I32Popcnt => pop_i32(stack).count_ones() as i32,
        Instr::I32Extend8S => i32::from(pop_i32(stack) as i8),
        Instr::I32Extend16S => i32::from(pop_i32(stack) as i16),
        _ => unreachable!("non-i32 instruction"),
    };
    push_val(stack, Val::I32(out))
}

#[cfg_attr(debug_assertions, inline(never))]
fn exec_i64_op(instr: &Instr, stack: &mut Vec<Val>) -> Result<(), String> {
    let out = match instr {
        Instr::I64Eqz => Val::I32(i32::from(pop_i64(stack) == 0)),
        Instr::I64Clz => Val::I64(i64::from(pop_i64(stack).leading_zeros())),
        Instr::I64Ctz => Val::I64(i64::from(pop_i64(stack).trailing_zeros())),
        Instr::I64Popcnt => Val::I64(i64::from(pop_i64(stack).count_ones())),
        Instr::I64Extend8S => Val::I64(i64::from(pop_i64(stack) as i8)),
        Instr::I64Extend16S => Val::I64(i64::from(pop_i64(stack) as i16)),
        Instr::I64Extend32S => Val::I64(i64::from(pop_i64(stack) as i32)),
        _ => {
            let b = pop_i64(stack);
            let a = pop_i64(stack);
            match instr {
                Instr::I64Eq => Val::I32(i32::from(a == b)),
                Instr::I64Ne => Val::I32(i32::from(a != b)),
                Instr::I64LtS => Val::I32(i32::from(a < b)),
                Instr::I64LtU => Val::I32(i32::from((a as u64) < (b as u64))),
                Instr::I64GtS => Val::I32(i32::from(a > b)),
                Instr::I64GtU => Val::I32(i32::from((a as u64) > (b as u64))),
                Instr::I64LeS => Val::I32(i32::from(a <= b)),
                Instr::I64LeU => Val::I32(i32::from((a as u64) <= (b as u64))),
                Instr::I64GeS => Val::I32(i32::from(a >= b)),
                Instr::I64GeU => Val::I32(i32::from((a as u64) >= (b as u64))),
                Instr::I64Add => Val::I64(a.wrapping_add(b)),
                Instr::I64Sub => Val::I64(a.wrapping_sub(b)),
                Instr::I64Mul => Val::I64(a.wrapping_mul(b)),
                Instr::I64DivS => {
                    if b == 0 {
                        return Err("WebAssembly i64.div_s divided by zero".to_string());
                    }
                    if a == i64::MIN && b == -1 {
                        return Err("WebAssembly i64.div_s overflowed".to_string());
                    }
                    Val::I64(a.wrapping_div(b))
                }
                Instr::I64DivU => {
                    if b == 0 {
                        return Err("WebAssembly i64.div_u divided by zero".to_string());
                    }
                    Val::I64(((a as u64) / (b as u64)) as i64)
                }
                Instr::I64RemS => {
                    if b == 0 {
                        return Err("WebAssembly i64.rem_s divided by zero".to_string());
                    }
                    // wasm spec defines i64.rem_s(i64::min, -1) == 0 without trapping
                    let r = if a == i64::MIN && b == -1 {
                        0
                    } else {
                        a.wrapping_rem(b)
                    };
                    Val::I64(r)
                }
                Instr::I64RemU => {
                    if b == 0 {
                        return Err("WebAssembly i64.rem_u divided by zero".to_string());
                    }
                    Val::I64(((a as u64) % (b as u64)) as i64)
                }
                Instr::I64And => Val::I64(a & b),
                Instr::I64Or => Val::I64(a | b),
                Instr::I64Xor => Val::I64(a ^ b),
                Instr::I64Shl => Val::I64(a.wrapping_shl(b as u32)),
                Instr::I64ShrS => Val::I64(a.wrapping_shr(b as u32)),
                Instr::I64ShrU => Val::I64(((a as u64).wrapping_shr(b as u32)) as i64),
                Instr::I64Rotl => Val::I64(a.rotate_left((b as u32) & 63)),
                Instr::I64Rotr => Val::I64(a.rotate_right((b as u32) & 63)),
                _ => unreachable!("non-i64 instruction"),
            }
        }
    };
    push_val(stack, out)
}

// compare the bits so optimized arithmetic preserves the chosen nan sign
#[inline]
fn canon_f32(v: f32) -> f32 {
    if v.abs().to_bits() > f32::INFINITY.to_bits() {
        f32::from_bits(CANON_F32_NAN)
    } else {
        v
    }
}

#[inline]
fn canon_f64(v: f64) -> f64 {
    if v.abs().to_bits() > f64::INFINITY.to_bits() {
        f64::from_bits(CANON_F64_NAN)
    } else {
        v
    }
}

#[cfg_attr(debug_assertions, inline(never))]
fn exec_float_op(instr: &Instr, stack: &mut Vec<Val>) -> Result<(), String> {
    let out = match instr {
        // abs, neg, and copysign operate purely on the sign bit and preserve nan payload bits
        Instr::F32Abs => Val::F32(f32::from_bits(pop_f32(stack).to_bits() & 0x7FFF_FFFF)),
        Instr::F32Neg => Val::F32(f32::from_bits(pop_f32(stack).to_bits() ^ 0x8000_0000)),
        Instr::F32Ceil => Val::F32(canon_f32(pop_f32(stack).ceil())),
        Instr::F32Floor => Val::F32(canon_f32(pop_f32(stack).floor())),
        Instr::F32Trunc => Val::F32(canon_f32(pop_f32(stack).trunc())),
        Instr::F32Nearest => Val::F32(canon_f32(pop_f32(stack).round_ties_even())),
        Instr::F32Sqrt => Val::F32(canon_f32(pop_f32(stack).sqrt())),
        Instr::F64Abs => Val::F64(f64::from_bits(
            pop_f64(stack).to_bits() & 0x7FFF_FFFF_FFFF_FFFF,
        )),
        Instr::F64Neg => Val::F64(f64::from_bits(
            pop_f64(stack).to_bits() ^ 0x8000_0000_0000_0000,
        )),
        Instr::F64Ceil => Val::F64(canon_f64(pop_f64(stack).ceil())),
        Instr::F64Floor => Val::F64(canon_f64(pop_f64(stack).floor())),
        Instr::F64Trunc => Val::F64(canon_f64(pop_f64(stack).trunc())),
        Instr::F64Nearest => Val::F64(canon_f64(pop_f64(stack).round_ties_even())),
        Instr::F64Sqrt => Val::F64(canon_f64(pop_f64(stack).sqrt())),
        Instr::F32Eq
        | Instr::F32Ne
        | Instr::F32Lt
        | Instr::F32Gt
        | Instr::F32Le
        | Instr::F32Ge
        | Instr::F32Add
        | Instr::F32Sub
        | Instr::F32Mul
        | Instr::F32Div
        | Instr::F32Min
        | Instr::F32Max
        | Instr::F32Copysign => {
            let b = pop_f32(stack);
            let a = pop_f32(stack);
            match instr {
                Instr::F32Eq => Val::I32(i32::from(a == b)),
                Instr::F32Ne => Val::I32(i32::from(a != b)),
                Instr::F32Lt => Val::I32(i32::from(a < b)),
                Instr::F32Gt => Val::I32(i32::from(a > b)),
                Instr::F32Le => Val::I32(i32::from(a <= b)),
                Instr::F32Ge => Val::I32(i32::from(a >= b)),
                Instr::F32Add => Val::F32(canon_f32(a + b)),
                Instr::F32Sub => Val::F32(canon_f32(a - b)),
                Instr::F32Mul => Val::F32(canon_f32(a * b)),
                Instr::F32Div => Val::F32(canon_f32(a / b)),
                Instr::F32Min => Val::F32(wasm_min_f32(a, b)),
                Instr::F32Max => Val::F32(wasm_max_f32(a, b)),
                Instr::F32Copysign => Val::F32(f32::from_bits(
                    (a.to_bits() & 0x7FFF_FFFF) | (b.to_bits() & 0x8000_0000),
                )),
                _ => unreachable!("non-f32 binary instruction"),
            }
        }
        _ => {
            let b = pop_f64(stack);
            let a = pop_f64(stack);
            match instr {
                Instr::F64Eq => Val::I32(i32::from(a == b)),
                Instr::F64Ne => Val::I32(i32::from(a != b)),
                Instr::F64Lt => Val::I32(i32::from(a < b)),
                Instr::F64Gt => Val::I32(i32::from(a > b)),
                Instr::F64Le => Val::I32(i32::from(a <= b)),
                Instr::F64Ge => Val::I32(i32::from(a >= b)),
                Instr::F64Add => Val::F64(canon_f64(a + b)),
                Instr::F64Sub => Val::F64(canon_f64(a - b)),
                Instr::F64Mul => Val::F64(canon_f64(a * b)),
                Instr::F64Div => Val::F64(canon_f64(a / b)),
                Instr::F64Min => Val::F64(wasm_min_f64(a, b)),
                Instr::F64Max => Val::F64(wasm_max_f64(a, b)),
                Instr::F64Copysign => Val::F64(f64::from_bits(
                    (a.to_bits() & 0x7FFF_FFFF_FFFF_FFFF) | (b.to_bits() & 0x8000_0000_0000_0000),
                )),
                _ => unreachable!("non-f64 binary instruction"),
            }
        }
    };
    push_val(stack, out)
}

#[cfg_attr(debug_assertions, inline(never))]
fn exec_conv_op(instr: &Instr, stack: &mut Vec<Val>) -> Result<(), String> {
    let out = match instr {
        Instr::I32WrapI64 => Val::I32(pop_i64(stack) as i32),
        Instr::I32TruncF32S => Val::I32(trunc_f32_to_i32_s(pop_f32(stack))?),
        Instr::I32TruncF32U => Val::I32(trunc_f32_to_i32_u(pop_f32(stack))? as i32),
        Instr::I32TruncF64S => Val::I32(trunc_f64_to_i32_s(pop_f64(stack))?),
        Instr::I32TruncF64U => Val::I32(trunc_f64_to_i32_u(pop_f64(stack))? as i32),
        Instr::I64ExtendI32S => Val::I64(i64::from(pop_i32(stack))),
        Instr::I64ExtendI32U => Val::I64(i64::from(pop_i32(stack) as u32)),
        Instr::I64TruncF32S => Val::I64(trunc_f32_to_i64_s(pop_f32(stack))?),
        Instr::I64TruncF32U => Val::I64(trunc_f32_to_i64_u(pop_f32(stack))? as i64),
        Instr::I64TruncF64S => Val::I64(trunc_f64_to_i64_s(pop_f64(stack))?),
        Instr::I64TruncF64U => Val::I64(trunc_f64_to_i64_u(pop_f64(stack))? as i64),
        Instr::F32ConvertI32S => Val::F32(pop_i32(stack) as f32),
        Instr::F32ConvertI32U => Val::F32((pop_i32(stack) as u32) as f32),
        Instr::F32ConvertI64S => Val::F32(pop_i64(stack) as f32),
        Instr::F32ConvertI64U => Val::F32((pop_i64(stack) as u64) as f32),
        Instr::F32DemoteF64 => Val::F32(canon_f32(pop_f64(stack) as f32)),
        Instr::F64ConvertI32S => Val::F64(f64::from(pop_i32(stack))),
        Instr::F64ConvertI32U => Val::F64(f64::from(pop_i32(stack) as u32)),
        Instr::F64ConvertI64S => Val::F64(pop_i64(stack) as f64),
        Instr::F64ConvertI64U => Val::F64((pop_i64(stack) as u64) as f64),
        Instr::F64PromoteF32 => Val::F64(canon_f64(f64::from(pop_f32(stack)))),
        Instr::I32ReinterpretF32 => Val::I32(pop_f32(stack).to_bits() as i32),
        Instr::I64ReinterpretF64 => Val::I64(pop_f64(stack).to_bits() as i64),
        Instr::F32ReinterpretI32 => Val::F32(f32::from_bits(pop_i32(stack) as u32)),
        Instr::F64ReinterpretI64 => Val::F64(f64::from_bits(pop_i64(stack) as u64)),
        Instr::I32TruncSatF32S => Val::I32(pop_f32(stack) as i32),
        Instr::I32TruncSatF32U => Val::I32((pop_f32(stack) as u32) as i32),
        Instr::I32TruncSatF64S => Val::I32(pop_f64(stack) as i32),
        Instr::I32TruncSatF64U => Val::I32((pop_f64(stack) as u32) as i32),
        Instr::I64TruncSatF32S => Val::I64(pop_f32(stack) as i64),
        Instr::I64TruncSatF32U => Val::I64((pop_f32(stack) as u64) as i64),
        Instr::I64TruncSatF64S => Val::I64(pop_f64(stack) as i64),
        Instr::I64TruncSatF64U => Val::I64((pop_f64(stack) as u64) as i64),
        _ => unreachable!("non-conversion instruction"),
    };
    push_val(stack, out)
}

#[derive(Clone, Copy, Debug)]
struct Branch {
    pc: u32,
    discard: u32,
    keep: u32,
}

impl Branch {
    fn jump(self, stack: &mut Vec<Val>) -> usize {
        if self.discard != 0 {
            let from = stack.len() - self.keep as usize;
            stack.drain(from - self.discard as usize..from);
        }
        self.pc as usize
    }
}

#[derive(Default)]
struct Calls {
    callers: Vec<ExecFrame>,
    depth: usize,
}

#[derive(Default)]
struct ExecFrame {
    func_index: u32,
    locals: Vec<Val>,
    pc: usize,
}

fn effective_addr(base: i32, offset: u32) -> u64 {
    u64::from(base as u32) + u64::from(offset)
}

fn atomic_addr(base: i32, offset: u32, width: usize) -> Result<u64, String> {
    let addr = effective_addr(base, offset);
    if !addr.is_multiple_of(width as u64) {
        return Err("WebAssembly unaligned atomic access".to_string());
    }
    Ok(addr)
}

fn push_val(stack: &mut Vec<Val>, val: Val) -> Result<(), String> {
    if stack.len() >= MAX_WASM_STACK {
        return Err("WebAssembly operand stack limit exceeded".to_string());
    }
    stack.push(val);
    Ok(())
}

fn pop_i32(stack: &mut Vec<Val>) -> i32 {
    match stack.pop() {
        Some(Val::I32(v)) => v,
        _ => unreachable!("validated i32 operand"),
    }
}

fn pop_i64(stack: &mut Vec<Val>) -> i64 {
    match stack.pop() {
        Some(Val::I64(v)) => v,
        _ => unreachable!("validated i64 operand"),
    }
}

fn pop_f32(stack: &mut Vec<Val>) -> f32 {
    match stack.pop() {
        Some(Val::F32(v)) => v,
        _ => unreachable!("validated f32 operand"),
    }
}

fn pop_f64(stack: &mut Vec<Val>) -> f64 {
    match stack.pop() {
        Some(Val::F64(v)) => v,
        _ => unreachable!("validated f64 operand"),
    }
}

fn pop_v128(stack: &mut Vec<Val>) -> [u8; 16] {
    match stack.pop() {
        Some(Val::V128(v)) => v,
        _ => unreachable!("validated v128 operand"),
    }
}

fn lanes_i16(v: [u8; 16]) -> [i16; 8] {
    std::array::from_fn(|i| i16::from_le_bytes([v[i * 2], v[i * 2 + 1]]))
}

fn pack_i16(lanes: [i16; 8]) -> [u8; 16] {
    let mut out = [0u8; 16];
    for (i, v) in lanes.into_iter().enumerate() {
        out[i * 2..i * 2 + 2].copy_from_slice(&v.to_le_bytes());
    }
    out
}

fn lanes_i32(v: [u8; 16]) -> [i32; 4] {
    std::array::from_fn(|i| i32::from_le_bytes(v[i * 4..i * 4 + 4].try_into().unwrap()))
}

fn pack_i32(lanes: [i32; 4]) -> [u8; 16] {
    let mut out = [0u8; 16];
    for (i, v) in lanes.into_iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
    }
    out
}

fn lanes_i64(v: [u8; 16]) -> [i64; 2] {
    [
        i64::from_le_bytes(v[0..8].try_into().unwrap()),
        i64::from_le_bytes(v[8..16].try_into().unwrap()),
    ]
}

fn pack_i64(lanes: [i64; 2]) -> [u8; 16] {
    let mut out = [0u8; 16];
    out[0..8].copy_from_slice(&lanes[0].to_le_bytes());
    out[8..16].copy_from_slice(&lanes[1].to_le_bytes());
    out
}

fn lanes_f32(v: [u8; 16]) -> [f32; 4] {
    std::array::from_fn(|i| f32::from_le_bytes(v[i * 4..i * 4 + 4].try_into().unwrap()))
}

fn pack_f32(lanes: [f32; 4]) -> [u8; 16] {
    let mut out = [0u8; 16];
    for (i, v) in lanes.into_iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
    }
    out
}

fn lanes_f64(v: [u8; 16]) -> [f64; 2] {
    [
        f64::from_le_bytes(v[0..8].try_into().unwrap()),
        f64::from_le_bytes(v[8..16].try_into().unwrap()),
    ]
}

fn pack_f64(lanes: [f64; 2]) -> [u8; 16] {
    let mut out = [0u8; 16];
    out[0..8].copy_from_slice(&lanes[0].to_le_bytes());
    out[8..16].copy_from_slice(&lanes[1].to_le_bytes());
    out
}

#[cfg_attr(debug_assertions, inline(never))]
fn exec_simd_shuffle(lanes: &[u8; 16], stack: &mut Vec<Val>) -> Result<(), String> {
    let b = pop_v128(stack);
    let a = pop_v128(stack);
    let out = std::array::from_fn(|i| {
        let idx = lanes[i] as usize;
        if idx < 16 { a[idx] } else { b[idx - 16] }
    });
    push_val(stack, Val::V128(out))
}

#[cfg_attr(debug_assertions, inline(never))]
fn exec_simd_lane(op: u8, lane: u8, stack: &mut Vec<Val>) -> Result<(), String> {
    let idx = lane as usize;
    match op {
        0x15 => {
            let v = pop_v128(stack);
            push_val(stack, Val::I32(i32::from(v[idx] as i8)))
        }
        0x16 => {
            let v = pop_v128(stack);
            push_val(stack, Val::I32(i32::from(v[idx])))
        }
        0x17 => {
            let scalar = pop_i32(stack) as u8;
            let mut v = pop_v128(stack);
            v[idx] = scalar;
            push_val(stack, Val::V128(v))
        }
        0x18 => {
            let v = lanes_i16(pop_v128(stack));
            push_val(stack, Val::I32(i32::from(v[idx])))
        }
        0x19 => {
            let v = lanes_i16(pop_v128(stack));
            push_val(stack, Val::I32(i32::from(v[idx] as u16)))
        }
        0x1a => {
            let scalar = pop_i32(stack) as i16;
            let mut v = lanes_i16(pop_v128(stack));
            v[idx] = scalar;
            push_val(stack, Val::V128(pack_i16(v)))
        }
        0x1b => {
            let v = lanes_i32(pop_v128(stack));
            push_val(stack, Val::I32(v[idx]))
        }
        0x1c => {
            let scalar = pop_i32(stack);
            let mut v = lanes_i32(pop_v128(stack));
            v[idx] = scalar;
            push_val(stack, Val::V128(pack_i32(v)))
        }
        0x1d => {
            let v = lanes_i64(pop_v128(stack));
            push_val(stack, Val::I64(v[idx]))
        }
        0x1e => {
            let scalar = pop_i64(stack);
            let mut v = lanes_i64(pop_v128(stack));
            v[idx] = scalar;
            push_val(stack, Val::V128(pack_i64(v)))
        }
        0x1f => {
            let v = lanes_f32(pop_v128(stack));
            push_val(stack, Val::F32(v[idx]))
        }
        0x20 => {
            let scalar = pop_f32(stack);
            let mut v = lanes_f32(pop_v128(stack));
            v[idx] = scalar;
            push_val(stack, Val::V128(pack_f32(v)))
        }
        0x21 => {
            let v = lanes_f64(pop_v128(stack));
            push_val(stack, Val::F64(v[idx]))
        }
        0x22 => {
            let scalar = pop_f64(stack);
            let mut v = lanes_f64(pop_v128(stack));
            v[idx] = scalar;
            push_val(stack, Val::V128(pack_f64(v)))
        }
        _ => unreachable!("validated simd lane op"),
    }
}

#[cfg_attr(debug_assertions, inline(never))]
fn exec_simd_op(op: u8, stack: &mut Vec<Val>) -> Result<(), String> {
    match op {
        0x0e..=0x14 | 0x4d..=0x53 => exec_simd_basic(op, stack),
        0x23..=0x4c | 0xd6..=0xdb => exec_simd_cmp(op, stack),
        0x60..=0x7f => exec_simd_i8(op, stack),
        0x80..=0x9f => exec_simd_i16(op, stack),
        0xa0..=0xbf => exec_simd_i32(op, stack),
        0xc0..=0xd5 | 0xdc..=0xdf => exec_simd_i64(op, stack),
        0x5e..=0x5f | 0xe0..=0xff => exec_simd_float(op, stack),
        _ => unreachable!("validated simd op"),
    }
}

#[cfg_attr(debug_assertions, inline(never))]
fn exec_simd_basic(op: u8, stack: &mut Vec<Val>) -> Result<(), String> {
    match op {
        0x0e => {
            let indices = pop_v128(stack);
            let src = pop_v128(stack);
            let out = std::array::from_fn(|i| {
                let idx = indices[i] as usize;
                if idx < 16 { src[idx] } else { 0 }
            });
            push_val(stack, Val::V128(out))
        }
        0x0f => {
            let v = pop_i32(stack) as u8;
            push_val(stack, Val::V128([v; 16]))
        }
        0x10 => {
            let v = pop_i32(stack) as i16;
            push_val(stack, Val::V128(pack_i16([v; 8])))
        }
        0x11 => {
            let v = pop_i32(stack);
            push_val(stack, Val::V128(pack_i32([v; 4])))
        }
        0x12 => {
            let v = pop_i64(stack);
            push_val(stack, Val::V128(pack_i64([v; 2])))
        }
        0x13 => {
            let v = pop_f32(stack);
            push_val(stack, Val::V128(pack_f32([v; 4])))
        }
        0x14 => {
            let v = pop_f64(stack);
            push_val(stack, Val::V128(pack_f64([v; 2])))
        }
        0x4d => {
            let a = pop_v128(stack);
            push_val(stack, Val::V128(a.map(|b| !b)))
        }
        0x4e..=0x51 => {
            let b = pop_v128(stack);
            let a = pop_v128(stack);
            let out = std::array::from_fn(|i| match op {
                0x4e => a[i] & b[i],
                0x4f => a[i] & !b[i],
                0x50 => a[i] | b[i],
                0x51 => a[i] ^ b[i],
                _ => unreachable!(),
            });
            push_val(stack, Val::V128(out))
        }
        0x52 => {
            let mask = pop_v128(stack);
            let v2 = pop_v128(stack);
            let v1 = pop_v128(stack);
            let out = std::array::from_fn(|i| (v1[i] & mask[i]) | (v2[i] & !mask[i]));
            push_val(stack, Val::V128(out))
        }
        0x53 => {
            let a = pop_v128(stack);
            push_val(stack, Val::I32(i32::from(a.iter().any(|&b| b != 0))))
        }
        _ => unreachable!("validated simd basic op"),
    }
}

#[cfg_attr(debug_assertions, inline(never))]
fn exec_simd_cmp(op: u8, stack: &mut Vec<Val>) -> Result<(), String> {
    let b = pop_v128(stack);
    let a = pop_v128(stack);
    let out = match op {
        0x23..=0x2c => std::array::from_fn(|i| {
            let (x, y) = (a[i], b[i]);
            let hit = match op {
                0x23 => x == y,
                0x24 => x != y,
                0x25 => (x as i8) < (y as i8),
                0x26 => x < y,
                0x27 => (x as i8) > (y as i8),
                0x28 => x > y,
                0x29 => (x as i8) <= (y as i8),
                0x2a => x <= y,
                0x2b => (x as i8) >= (y as i8),
                0x2c => x >= y,
                _ => unreachable!(),
            };
            if hit { 0xff } else { 0 }
        }),
        0x2d..=0x36 => {
            let (la, lb) = (lanes_i16(a), lanes_i16(b));
            pack_i16(std::array::from_fn(|i| {
                let (x, y) = (la[i], lb[i]);
                let hit = match op {
                    0x2d => x == y,
                    0x2e => x != y,
                    0x2f => x < y,
                    0x30 => (x as u16) < (y as u16),
                    0x31 => x > y,
                    0x32 => (x as u16) > (y as u16),
                    0x33 => x <= y,
                    0x34 => (x as u16) <= (y as u16),
                    0x35 => x >= y,
                    0x36 => (x as u16) >= (y as u16),
                    _ => unreachable!(),
                };
                if hit { -1 } else { 0 }
            }))
        }
        0x37..=0x40 => {
            let (la, lb) = (lanes_i32(a), lanes_i32(b));
            pack_i32(std::array::from_fn(|i| {
                let (x, y) = (la[i], lb[i]);
                let hit = match op {
                    0x37 => x == y,
                    0x38 => x != y,
                    0x39 => x < y,
                    0x3a => (x as u32) < (y as u32),
                    0x3b => x > y,
                    0x3c => (x as u32) > (y as u32),
                    0x3d => x <= y,
                    0x3e => (x as u32) <= (y as u32),
                    0x3f => x >= y,
                    0x40 => (x as u32) >= (y as u32),
                    _ => unreachable!(),
                };
                if hit { -1 } else { 0 }
            }))
        }
        0x41..=0x46 => {
            let (la, lb) = (lanes_f32(a), lanes_f32(b));
            pack_i32(std::array::from_fn(|i| {
                let (x, y) = (la[i], lb[i]);
                let hit = match op {
                    0x41 => x == y,
                    0x42 => x != y,
                    0x43 => x < y,
                    0x44 => x > y,
                    0x45 => x <= y,
                    0x46 => x >= y,
                    _ => unreachable!(),
                };
                if hit { -1 } else { 0 }
            }))
        }
        0x47..=0x4c => {
            let (la, lb) = (lanes_f64(a), lanes_f64(b));
            pack_i64(std::array::from_fn(|i| {
                let (x, y) = (la[i], lb[i]);
                let hit = match op {
                    0x47 => x == y,
                    0x48 => x != y,
                    0x49 => x < y,
                    0x4a => x > y,
                    0x4b => x <= y,
                    0x4c => x >= y,
                    _ => unreachable!(),
                };
                if hit { -1 } else { 0 }
            }))
        }
        0xd6..=0xdb => {
            let (la, lb) = (lanes_i64(a), lanes_i64(b));
            pack_i64(std::array::from_fn(|i| {
                let (x, y) = (la[i], lb[i]);
                let hit = match op {
                    0xd6 => x == y,
                    0xd7 => x != y,
                    0xd8 => x < y,
                    0xd9 => x > y,
                    0xda => x <= y,
                    0xdb => x >= y,
                    _ => unreachable!(),
                };
                if hit { -1 } else { 0 }
            }))
        }
        _ => unreachable!("validated simd cmp op"),
    };
    push_val(stack, Val::V128(out))
}

#[cfg_attr(debug_assertions, inline(never))]
fn exec_simd_i8(op: u8, stack: &mut Vec<Val>) -> Result<(), String> {
    match op {
        0x60 => {
            let a = pop_v128(stack);
            push_val(stack, Val::V128(a.map(|x| (x as i8).wrapping_abs() as u8)))
        }
        0x61 => {
            let a = pop_v128(stack);
            push_val(stack, Val::V128(a.map(|x| (x as i8).wrapping_neg() as u8)))
        }
        0x62 => {
            let a = pop_v128(stack);
            push_val(stack, Val::V128(a.map(|x| x.count_ones() as u8)))
        }
        0x63 => {
            let a = pop_v128(stack);
            push_val(stack, Val::I32(i32::from(a.iter().all(|&x| x != 0))))
        }
        0x64 => {
            let a = pop_v128(stack);
            let mut mask = 0i32;
            for (i, &x) in a.iter().enumerate() {
                if (x as i8) < 0 {
                    mask |= 1 << i;
                }
            }
            push_val(stack, Val::I32(mask))
        }
        0x65 | 0x66 => {
            let b = lanes_i16(pop_v128(stack));
            let a = lanes_i16(pop_v128(stack));
            let out = std::array::from_fn(|i| {
                let src = if i < 8 { a[i] } else { b[i - 8] };
                if op == 0x65 {
                    src.clamp(i16::from(i8::MIN), i16::from(i8::MAX)) as i8 as u8
                } else {
                    src.clamp(0, i16::from(u8::MAX)) as u8
                }
            });
            push_val(stack, Val::V128(out))
        }
        0x67..=0x6a => {
            let a = lanes_f32(pop_v128(stack));
            let out = a.map(|x| {
                canon_f32(match op {
                    0x67 => x.ceil(),
                    0x68 => x.floor(),
                    0x69 => x.trunc(),
                    0x6a => x.round_ties_even(),
                    _ => unreachable!(),
                })
            });
            push_val(stack, Val::V128(pack_f32(out)))
        }
        0x6b..=0x6d => {
            let shift = (pop_i32(stack) as u32) & 7;
            let a = pop_v128(stack);
            let out = a.map(|x| match op {
                0x6b => x.wrapping_shl(shift),
                0x6c => (x as i8).wrapping_shr(shift) as u8,
                0x6d => x.wrapping_shr(shift),
                _ => unreachable!(),
            });
            push_val(stack, Val::V128(out))
        }
        0x6e..=0x73 | 0x76..=0x79 | 0x7b => {
            let b = pop_v128(stack);
            let a = pop_v128(stack);
            let out = std::array::from_fn(|i| {
                let (x, y) = (a[i], b[i]);
                match op {
                    0x6e => x.wrapping_add(y),
                    0x6f => (x as i8).saturating_add(y as i8) as u8,
                    0x70 => x.saturating_add(y),
                    0x71 => x.wrapping_sub(y),
                    0x72 => (x as i8).saturating_sub(y as i8) as u8,
                    0x73 => x.saturating_sub(y),
                    0x76 => (x as i8).min(y as i8) as u8,
                    0x77 => x.min(y),
                    0x78 => (x as i8).max(y as i8) as u8,
                    0x79 => x.max(y),
                    0x7b => ((u16::from(x) + u16::from(y) + 1) >> 1) as u8,
                    _ => unreachable!(),
                }
            });
            push_val(stack, Val::V128(out))
        }
        0x74 | 0x75 | 0x7a => {
            let a = lanes_f64(pop_v128(stack));
            let out = a.map(|x| {
                canon_f64(match op {
                    0x74 => x.ceil(),
                    0x75 => x.floor(),
                    0x7a => x.trunc(),
                    _ => unreachable!(),
                })
            });
            push_val(stack, Val::V128(pack_f64(out)))
        }
        0x7c | 0x7d => {
            let a = pop_v128(stack);
            let out = std::array::from_fn(|i| {
                if op == 0x7c {
                    i16::from(a[i * 2] as i8).wrapping_add(i16::from(a[i * 2 + 1] as i8))
                } else {
                    (u16::from(a[i * 2]).wrapping_add(u16::from(a[i * 2 + 1]))) as i16
                }
            });
            push_val(stack, Val::V128(pack_i16(out)))
        }
        0x7e | 0x7f => {
            let a = lanes_i16(pop_v128(stack));
            let out = std::array::from_fn(|i| {
                if op == 0x7e {
                    i32::from(a[i * 2]).wrapping_add(i32::from(a[i * 2 + 1]))
                } else {
                    (u32::from(a[i * 2] as u16).wrapping_add(u32::from(a[i * 2 + 1] as u16))) as i32
                }
            });
            push_val(stack, Val::V128(pack_i32(out)))
        }
        _ => unreachable!("validated simd i8 op"),
    }
}

#[cfg_attr(debug_assertions, inline(never))]
fn exec_simd_i16(op: u8, stack: &mut Vec<Val>) -> Result<(), String> {
    match op {
        0x80 => {
            let a = lanes_i16(pop_v128(stack));
            push_val(stack, Val::V128(pack_i16(a.map(i16::wrapping_abs))))
        }
        0x81 => {
            let a = lanes_i16(pop_v128(stack));
            push_val(stack, Val::V128(pack_i16(a.map(i16::wrapping_neg))))
        }
        0x82 => {
            let b = lanes_i16(pop_v128(stack));
            let a = lanes_i16(pop_v128(stack));
            let out = std::array::from_fn(|i| {
                let prod = (i32::from(a[i]) * i32::from(b[i]) + 0x4000) >> 15;
                prod.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16
            });
            push_val(stack, Val::V128(pack_i16(out)))
        }
        0x83 => {
            let a = lanes_i16(pop_v128(stack));
            push_val(stack, Val::I32(i32::from(a.iter().all(|&x| x != 0))))
        }
        0x84 => {
            let a = lanes_i16(pop_v128(stack));
            let mut mask = 0i32;
            for (i, &x) in a.iter().enumerate() {
                if x < 0 {
                    mask |= 1 << i;
                }
            }
            push_val(stack, Val::I32(mask))
        }
        0x85 | 0x86 => {
            let b = lanes_i32(pop_v128(stack));
            let a = lanes_i32(pop_v128(stack));
            let out = std::array::from_fn(|i| {
                let src = if i < 4 { a[i] } else { b[i - 4] };
                if op == 0x85 {
                    src.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16
                } else {
                    src.clamp(0, i32::from(u16::MAX)) as u16 as i16
                }
            });
            push_val(stack, Val::V128(pack_i16(out)))
        }
        0x87..=0x8a => {
            let a = pop_v128(stack);
            let base = if op == 0x88 || op == 0x8a { 8 } else { 0 };
            let signed = op == 0x87 || op == 0x88;
            let out = std::array::from_fn(|i| {
                let b = a[base + i];
                if signed {
                    i16::from(b as i8)
                } else {
                    u16::from(b) as i16
                }
            });
            push_val(stack, Val::V128(pack_i16(out)))
        }
        0x8b..=0x8d => {
            let shift = (pop_i32(stack) as u32) & 15;
            let a = lanes_i16(pop_v128(stack));
            let out = a.map(|x| match op {
                0x8b => x.wrapping_shl(shift),
                0x8c => x.wrapping_shr(shift),
                0x8d => (x as u16).wrapping_shr(shift) as i16,
                _ => unreachable!(),
            });
            push_val(stack, Val::V128(pack_i16(out)))
        }
        0x8e..=0x93 | 0x95..=0x99 | 0x9b => {
            let b = lanes_i16(pop_v128(stack));
            let a = lanes_i16(pop_v128(stack));
            let out = std::array::from_fn(|i| {
                let (x, y) = (a[i], b[i]);
                match op {
                    0x8e => x.wrapping_add(y),
                    0x8f => x.saturating_add(y),
                    0x90 => (x as u16).saturating_add(y as u16) as i16,
                    0x91 => x.wrapping_sub(y),
                    0x92 => x.saturating_sub(y),
                    0x93 => (x as u16).saturating_sub(y as u16) as i16,
                    0x95 => x.wrapping_mul(y),
                    0x96 => x.min(y),
                    0x97 => (x as u16).min(y as u16) as i16,
                    0x98 => x.max(y),
                    0x99 => (x as u16).max(y as u16) as i16,
                    0x9b => ((u32::from(x as u16) + u32::from(y as u16) + 1) >> 1) as u16 as i16,
                    _ => unreachable!(),
                }
            });
            push_val(stack, Val::V128(pack_i16(out)))
        }
        0x94 => {
            let a = lanes_f64(pop_v128(stack));
            push_val(
                stack,
                Val::V128(pack_f64(a.map(|x| canon_f64(x.round_ties_even())))),
            )
        }
        0x9c..=0x9f => {
            let b = pop_v128(stack);
            let a = pop_v128(stack);
            let base = if op == 0x9d || op == 0x9f { 8 } else { 0 };
            let signed = op == 0x9c || op == 0x9d;
            let out = std::array::from_fn(|i| {
                let (x, y) = (a[base + i], b[base + i]);
                if signed {
                    i16::from(x as i8).wrapping_mul(i16::from(y as i8))
                } else {
                    u16::from(x).wrapping_mul(u16::from(y)) as i16
                }
            });
            push_val(stack, Val::V128(pack_i16(out)))
        }
        _ => unreachable!("validated simd i16 op"),
    }
}

#[cfg_attr(debug_assertions, inline(never))]
fn exec_simd_i32(op: u8, stack: &mut Vec<Val>) -> Result<(), String> {
    match op {
        0xa0 => {
            let a = lanes_i32(pop_v128(stack));
            push_val(stack, Val::V128(pack_i32(a.map(i32::wrapping_abs))))
        }
        0xa1 => {
            let a = lanes_i32(pop_v128(stack));
            push_val(stack, Val::V128(pack_i32(a.map(i32::wrapping_neg))))
        }
        0xa3 => {
            let a = lanes_i32(pop_v128(stack));
            push_val(stack, Val::I32(i32::from(a.iter().all(|&x| x != 0))))
        }
        0xa4 => {
            let a = lanes_i32(pop_v128(stack));
            let mut mask = 0i32;
            for (i, &x) in a.iter().enumerate() {
                if x < 0 {
                    mask |= 1 << i;
                }
            }
            push_val(stack, Val::I32(mask))
        }
        0xa7..=0xaa => {
            let a = lanes_i16(pop_v128(stack));
            let base = if op == 0xa8 || op == 0xaa { 4 } else { 0 };
            let signed = op == 0xa7 || op == 0xa8;
            let out = std::array::from_fn(|i| {
                let v = a[base + i];
                if signed {
                    i32::from(v)
                } else {
                    u32::from(v as u16) as i32
                }
            });
            push_val(stack, Val::V128(pack_i32(out)))
        }
        0xab..=0xad => {
            let shift = (pop_i32(stack) as u32) & 31;
            let a = lanes_i32(pop_v128(stack));
            let out = a.map(|x| match op {
                0xab => x.wrapping_shl(shift),
                0xac => x.wrapping_shr(shift),
                0xad => (x as u32).wrapping_shr(shift) as i32,
                _ => unreachable!(),
            });
            push_val(stack, Val::V128(pack_i32(out)))
        }
        0xae | 0xb1 | 0xb5..=0xb9 => {
            let b = lanes_i32(pop_v128(stack));
            let a = lanes_i32(pop_v128(stack));
            let out = std::array::from_fn(|i| {
                let (x, y) = (a[i], b[i]);
                match op {
                    0xae => x.wrapping_add(y),
                    0xb1 => x.wrapping_sub(y),
                    0xb5 => x.wrapping_mul(y),
                    0xb6 => x.min(y),
                    0xb7 => (x as u32).min(y as u32) as i32,
                    0xb8 => x.max(y),
                    0xb9 => (x as u32).max(y as u32) as i32,
                    _ => unreachable!(),
                }
            });
            push_val(stack, Val::V128(pack_i32(out)))
        }
        0xba => {
            let b = lanes_i16(pop_v128(stack));
            let a = lanes_i16(pop_v128(stack));
            let out = std::array::from_fn(|i| {
                let p0 = i32::from(a[i * 2]).wrapping_mul(i32::from(b[i * 2]));
                let p1 = i32::from(a[i * 2 + 1]).wrapping_mul(i32::from(b[i * 2 + 1]));
                p0.wrapping_add(p1)
            });
            push_val(stack, Val::V128(pack_i32(out)))
        }
        0xbc..=0xbf => {
            let b = lanes_i16(pop_v128(stack));
            let a = lanes_i16(pop_v128(stack));
            let base = if op == 0xbd || op == 0xbf { 4 } else { 0 };
            let signed = op == 0xbc || op == 0xbd;
            let out = std::array::from_fn(|i| {
                let (x, y) = (a[base + i], b[base + i]);
                if signed {
                    i32::from(x).wrapping_mul(i32::from(y))
                } else {
                    u32::from(x as u16).wrapping_mul(u32::from(y as u16)) as i32
                }
            });
            push_val(stack, Val::V128(pack_i32(out)))
        }
        _ => unreachable!("validated simd i32 op"),
    }
}

#[cfg_attr(debug_assertions, inline(never))]
fn exec_simd_i64(op: u8, stack: &mut Vec<Val>) -> Result<(), String> {
    match op {
        0xc0 => {
            let a = lanes_i64(pop_v128(stack));
            push_val(stack, Val::V128(pack_i64(a.map(i64::wrapping_abs))))
        }
        0xc1 => {
            let a = lanes_i64(pop_v128(stack));
            push_val(stack, Val::V128(pack_i64(a.map(i64::wrapping_neg))))
        }
        0xc3 => {
            let a = lanes_i64(pop_v128(stack));
            push_val(stack, Val::I32(i32::from(a.iter().all(|&x| x != 0))))
        }
        0xc4 => {
            let a = lanes_i64(pop_v128(stack));
            let mask = i32::from(a[0] < 0) | (i32::from(a[1] < 0) << 1);
            push_val(stack, Val::I32(mask))
        }
        0xc7..=0xca => {
            let a = lanes_i32(pop_v128(stack));
            let base = if op == 0xc8 || op == 0xca { 2 } else { 0 };
            let signed = op == 0xc7 || op == 0xc8;
            let out = std::array::from_fn(|i| {
                let v = a[base + i];
                if signed {
                    i64::from(v)
                } else {
                    u64::from(v as u32) as i64
                }
            });
            push_val(stack, Val::V128(pack_i64(out)))
        }
        0xcb..=0xcd => {
            let shift = (pop_i32(stack) as u32) & 63;
            let a = lanes_i64(pop_v128(stack));
            let out = a.map(|x| match op {
                0xcb => x.wrapping_shl(shift),
                0xcc => x.wrapping_shr(shift),
                0xcd => (x as u64).wrapping_shr(shift) as i64,
                _ => unreachable!(),
            });
            push_val(stack, Val::V128(pack_i64(out)))
        }
        0xce | 0xd1 | 0xd5 => {
            let b = lanes_i64(pop_v128(stack));
            let a = lanes_i64(pop_v128(stack));
            let out = std::array::from_fn(|i| match op {
                0xce => a[i].wrapping_add(b[i]),
                0xd1 => a[i].wrapping_sub(b[i]),
                0xd5 => a[i].wrapping_mul(b[i]),
                _ => unreachable!(),
            });
            push_val(stack, Val::V128(pack_i64(out)))
        }
        0xdc..=0xdf => {
            let b = lanes_i32(pop_v128(stack));
            let a = lanes_i32(pop_v128(stack));
            let base = if op == 0xdd || op == 0xdf { 2 } else { 0 };
            let signed = op == 0xdc || op == 0xdd;
            let out = std::array::from_fn(|i| {
                let (x, y) = (a[base + i], b[base + i]);
                if signed {
                    i64::from(x).wrapping_mul(i64::from(y))
                } else {
                    u64::from(x as u32).wrapping_mul(u64::from(y as u32)) as i64
                }
            });
            push_val(stack, Val::V128(pack_i64(out)))
        }
        _ => unreachable!("validated simd i64 op"),
    }
}

#[cfg_attr(debug_assertions, inline(never))]
fn exec_simd_float(op: u8, stack: &mut Vec<Val>) -> Result<(), String> {
    let out = match op {
        0x5e => {
            let a = lanes_f64(pop_v128(stack));
            pack_f32([canon_f32(a[0] as f32), canon_f32(a[1] as f32), 0.0, 0.0])
        }
        0x5f => {
            let a = lanes_f32(pop_v128(stack));
            pack_f64([canon_f64(f64::from(a[0])), canon_f64(f64::from(a[1]))])
        }
        0xe0 => {
            let a = lanes_f32(pop_v128(stack));
            pack_f32(a.map(|x| f32::from_bits(x.to_bits() & 0x7fff_ffff)))
        }
        0xe1 => {
            let a = lanes_f32(pop_v128(stack));
            pack_f32(a.map(|x| f32::from_bits(x.to_bits() ^ 0x8000_0000)))
        }
        0xe3 => {
            let a = lanes_f32(pop_v128(stack));
            pack_f32(a.map(|x| canon_f32(x.sqrt())))
        }
        0xe4..=0xeb => {
            let b = lanes_f32(pop_v128(stack));
            let a = lanes_f32(pop_v128(stack));
            pack_f32(std::array::from_fn(|i| {
                let (x, y) = (a[i], b[i]);
                match op {
                    0xe4 => canon_f32(x + y),
                    0xe5 => canon_f32(x - y),
                    0xe6 => canon_f32(x * y),
                    0xe7 => canon_f32(x / y),
                    0xe8 => wasm_min_f32(x, y),
                    0xe9 => wasm_max_f32(x, y),
                    0xea => {
                        if y < x {
                            y
                        } else {
                            x
                        }
                    }
                    0xeb => {
                        if x < y {
                            y
                        } else {
                            x
                        }
                    }
                    _ => unreachable!(),
                }
            }))
        }
        0xec => {
            let a = lanes_f64(pop_v128(stack));
            pack_f64(a.map(|x| f64::from_bits(x.to_bits() & 0x7fff_ffff_ffff_ffff)))
        }
        0xed => {
            let a = lanes_f64(pop_v128(stack));
            pack_f64(a.map(|x| f64::from_bits(x.to_bits() ^ 0x8000_0000_0000_0000)))
        }
        0xef => {
            let a = lanes_f64(pop_v128(stack));
            pack_f64(a.map(|x| canon_f64(x.sqrt())))
        }
        0xf0..=0xf7 => {
            let b = lanes_f64(pop_v128(stack));
            let a = lanes_f64(pop_v128(stack));
            pack_f64(std::array::from_fn(|i| {
                let (x, y) = (a[i], b[i]);
                match op {
                    0xf0 => canon_f64(x + y),
                    0xf1 => canon_f64(x - y),
                    0xf2 => canon_f64(x * y),
                    0xf3 => canon_f64(x / y),
                    0xf4 => wasm_min_f64(x, y),
                    0xf5 => wasm_max_f64(x, y),
                    0xf6 => {
                        if y < x {
                            y
                        } else {
                            x
                        }
                    }
                    0xf7 => {
                        if x < y {
                            y
                        } else {
                            x
                        }
                    }
                    _ => unreachable!(),
                }
            }))
        }
        0xf8 => {
            let a = lanes_f32(pop_v128(stack));
            pack_i32(a.map(|x| x.trunc() as i32))
        }
        0xf9 => {
            let a = lanes_f32(pop_v128(stack));
            pack_i32(a.map(|x| (x.trunc() as u32) as i32))
        }
        0xfa => {
            let a = lanes_i32(pop_v128(stack));
            pack_f32(a.map(|x| x as f32))
        }
        0xfb => {
            let a = lanes_i32(pop_v128(stack));
            pack_f32(a.map(|x| (x as u32) as f32))
        }
        0xfc => {
            let a = lanes_f64(pop_v128(stack));
            pack_i32([a[0].trunc() as i32, a[1].trunc() as i32, 0, 0])
        }
        0xfd => {
            let a = lanes_f64(pop_v128(stack));
            pack_i32([
                (a[0].trunc() as u32) as i32,
                (a[1].trunc() as u32) as i32,
                0,
                0,
            ])
        }
        0xfe => {
            let a = lanes_i32(pop_v128(stack));
            pack_f64([f64::from(a[0]), f64::from(a[1])])
        }
        0xff => {
            let a = lanes_i32(pop_v128(stack));
            pack_f64([f64::from(a[0] as u32), f64::from(a[1] as u32)])
        }
        _ => unreachable!("validated simd float op"),
    };
    push_val(stack, Val::V128(out))
}

// wasm min/max propagate canonical nan and distinguish -0.0 from +0.0 unlike rust f32::min/max
fn wasm_min_f32(a: f32, b: f32) -> f32 {
    if a.is_nan() || b.is_nan() {
        f32::from_bits(CANON_F32_NAN)
    } else if a == 0.0 && b == 0.0 {
        if a.is_sign_negative() || b.is_sign_negative() {
            -0.0
        } else {
            0.0
        }
    } else if a < b {
        a
    } else {
        b
    }
}

fn wasm_max_f32(a: f32, b: f32) -> f32 {
    if a.is_nan() || b.is_nan() {
        f32::from_bits(CANON_F32_NAN)
    } else if a == 0.0 && b == 0.0 {
        if a.is_sign_positive() || b.is_sign_positive() {
            0.0
        } else {
            -0.0
        }
    } else if a > b {
        a
    } else {
        b
    }
}

fn wasm_min_f64(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::from_bits(CANON_F64_NAN)
    } else if a == 0.0 && b == 0.0 {
        if a.is_sign_negative() || b.is_sign_negative() {
            -0.0
        } else {
            0.0
        }
    } else if a < b {
        a
    } else {
        b
    }
}

fn wasm_max_f64(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::from_bits(CANON_F64_NAN)
    } else if a == 0.0 && b == 0.0 {
        if a.is_sign_positive() || b.is_sign_positive() {
            0.0
        } else {
            -0.0
        }
    } else if a > b {
        a
    } else {
        b
    }
}

// trapping float-to-int conversions check exact ieee-754 representable bounds after truncating
fn trunc_f32_to_i32_s(v: f32) -> Result<i32, String> {
    if v.is_nan() {
        return Err("WebAssembly invalid conversion to integer".to_string());
    }
    let t = v.trunc();
    if !(-2_147_483_648.0_f32..2_147_483_648.0_f32).contains(&t) {
        return Err("WebAssembly integer overflow".to_string());
    }
    Ok(t as i32)
}

fn trunc_f32_to_i32_u(v: f32) -> Result<u32, String> {
    if v.is_nan() {
        return Err("WebAssembly invalid conversion to integer".to_string());
    }
    let t = v.trunc();
    if !(0.0_f32..4_294_967_296.0_f32).contains(&t) {
        return Err("WebAssembly integer overflow".to_string());
    }
    Ok(t as u32)
}

fn trunc_f64_to_i32_s(v: f64) -> Result<i32, String> {
    if v.is_nan() {
        return Err("WebAssembly invalid conversion to integer".to_string());
    }
    let t = v.trunc();
    if !(-2_147_483_648.0_f64..2_147_483_648.0_f64).contains(&t) {
        return Err("WebAssembly integer overflow".to_string());
    }
    Ok(t as i32)
}

fn trunc_f64_to_i32_u(v: f64) -> Result<u32, String> {
    if v.is_nan() {
        return Err("WebAssembly invalid conversion to integer".to_string());
    }
    let t = v.trunc();
    if !(0.0_f64..4_294_967_296.0_f64).contains(&t) {
        return Err("WebAssembly integer overflow".to_string());
    }
    Ok(t as u32)
}

fn trunc_f32_to_i64_s(v: f32) -> Result<i64, String> {
    if v.is_nan() {
        return Err("WebAssembly invalid conversion to integer".to_string());
    }
    let t = v.trunc();
    if !(-9_223_372_036_854_775_808.0_f32..9_223_372_036_854_775_808.0_f32).contains(&t) {
        return Err("WebAssembly integer overflow".to_string());
    }
    Ok(t as i64)
}

fn trunc_f32_to_i64_u(v: f32) -> Result<u64, String> {
    if v.is_nan() {
        return Err("WebAssembly invalid conversion to integer".to_string());
    }
    let t = v.trunc();
    if !(0.0_f32..18_446_744_073_709_551_616.0_f32).contains(&t) {
        return Err("WebAssembly integer overflow".to_string());
    }
    Ok(t as u64)
}

fn trunc_f64_to_i64_s(v: f64) -> Result<i64, String> {
    if v.is_nan() {
        return Err("WebAssembly invalid conversion to integer".to_string());
    }
    let t = v.trunc();
    if !(-9_223_372_036_854_775_808.0_f64..9_223_372_036_854_775_808.0_f64).contains(&t) {
        return Err("WebAssembly integer overflow".to_string());
    }
    Ok(t as i64)
}

fn trunc_f64_to_i64_u(v: f64) -> Result<u64, String> {
    if v.is_nan() {
        return Err("WebAssembly invalid conversion to integer".to_string());
    }
    let t = v.trunc();
    if !(0.0_f64..18_446_744_073_709_551_616.0_f64).contains(&t) {
        return Err("WebAssembly integer overflow".to_string());
    }
    Ok(t as u64)
}

// canonical section order places datacount (12) between element (9) and code (10)
fn section_rank(section_id: u8) -> Result<u8, String> {
    match section_id {
        1..=9 => Ok(section_id),
        12 => Ok(10),
        10 => Ok(11),
        11 => Ok(12),
        other => Err(format!("unknown WebAssembly section {other}")),
    }
}

struct ValidationCtx<'a> {
    types: &'a [FuncType],
    func_type_indices: &'a [u32],
    table_types: &'a [TableType],
    memory_count: usize,
    global_types: &'a [GlobalType],
    elem_types: &'a [ValueType],
    declared_funcs: &'a [bool],
    data_count: Option<u32>,
}

struct CtrlFrame<'a> {
    kind: FrameKind,
    params: &'a [ValueType],
    results: &'a [ValueType],
    height: usize,
    unreachable: bool,
    start_pc: usize,
    label: u32,
    has_else: bool,
}

impl<'a> CtrlFrame<'a> {
    fn label_types(&self) -> &'a [ValueType] {
        if self.kind == FrameKind::Loop {
            self.params
        } else {
            self.results
        }
    }
}

struct Validator<'a> {
    ctx: &'a ValidationCtx<'a>,
    locals: Vec<ValueType>,
    vals: Vec<Option<ValueType>>,
    ctrl: Vec<CtrlFrame<'a>>,
    branch_targets: usize,
    labels: Vec<u32>,
    fold_from: usize,
    code: Vec<Instr>,
}

impl<'a> Validator<'a> {
    fn pop_any(&mut self) -> Result<Option<ValueType>, String> {
        let frame = self
            .ctrl
            .last()
            .ok_or_else(|| "WebAssembly control stack underflow".to_string())?;
        if self.vals.len() == frame.height {
            if frame.unreachable {
                return Ok(None);
            }
            return Err("WebAssembly type error: stack underflow".to_string());
        }
        Ok(self.vals.pop().expect("len > height"))
    }

    fn pop_expect(&mut self, expected: ValueType) -> Result<(), String> {
        match self.pop_any()? {
            Some(actual) if actual != expected => {
                Err("WebAssembly type mismatch on operand stack".to_string())
            }
            _ => Ok(()),
        }
    }

    fn pop_types(&mut self, expected: &[ValueType]) -> Result<(), String> {
        for &ty in expected.iter().rev() {
            self.pop_expect(ty)?;
        }
        Ok(())
    }

    fn push_val(&mut self, ty: Option<ValueType>) {
        self.vals.push(ty);
    }

    fn push_types(&mut self, types: &[ValueType]) {
        for &ty in types {
            self.vals.push(Some(ty));
        }
    }

    fn mark_unreachable(&mut self) -> Result<(), String> {
        let frame = self
            .ctrl
            .last_mut()
            .ok_or_else(|| "WebAssembly control stack underflow".to_string())?;
        self.vals.truncate(frame.height);
        frame.unreachable = true;
        Ok(())
    }

    fn label_types(&self, depth: u32) -> Result<&'a [ValueType], String> {
        let depth = depth as usize;
        if depth >= self.ctrl.len() {
            return Err("WebAssembly branch label out of range".to_string());
        }
        Ok(self.ctrl[self.ctrl.len() - 1 - depth].label_types())
    }

    // after popping the branch arguments, the validator knows exactly which values to discard
    fn branch(&self, depth: u32) -> Branch {
        let frame = &self.ctrl[self.ctrl.len() - 1 - depth as usize];
        Branch {
            pc: frame.label,
            discard: self.vals.len().saturating_sub(frame.height) as u32,
            keep: frame.label_types().len() as u32,
        }
    }

    fn resolve_labels(&mut self) {
        for instr in &mut self.code {
            match instr {
                Instr::Br(branch) | Instr::BrIf { target: branch, .. } => {
                    branch.pc = self.labels[branch.pc as usize];
                }
                Instr::BrTable(targets) => {
                    for target in targets {
                        target.pc = self.labels[target.pc as usize];
                    }
                }
                _ => {}
            }
        }
    }

    fn read_memarg(&self, reader: &mut Reader<'_>, max_align: u32) -> Result<MemArg, String> {
        let (align, arg) = self.read_aligned_memarg(reader)?;
        if align > max_align {
            return Err("WebAssembly memory alignment exceeds natural width".to_string());
        }
        Ok(arg)
    }

    fn read_aligned_memarg(&self, reader: &mut Reader<'_>) -> Result<(u32, MemArg), String> {
        if self.ctx.memory_count == 0 {
            return Err("WebAssembly memory instruction without a declared memory".to_string());
        }
        let align = reader.read_u32()?;
        let offset = reader.read_u32()?;
        Ok((
            align,
            MemArg {
                offset,
                base: I32Input::Stack,
                value: I32Input::Stack,
            },
        ))
    }

    fn validate_load(
        &mut self,
        reader: &mut Reader<'_>,
        max_align: u32,
        result: ValueType,
        ctor: fn(MemArg) -> Instr,
    ) -> Result<(), String> {
        let mut arg = self.read_memarg(reader, max_align)?;
        self.pop_expect(ValueType::I32)?;
        self.push_val(Some(result));
        arg.base = self.i32_input();
        self.code.push(ctor(arg));
        Ok(())
    }

    fn validate_store(
        &mut self,
        reader: &mut Reader<'_>,
        max_align: u32,
        val_type: ValueType,
        ctor: fn(MemArg) -> Instr,
    ) -> Result<(), String> {
        let mut arg = self.read_memarg(reader, max_align)?;
        self.pop_expect(val_type)?;
        self.pop_expect(ValueType::I32)?;
        if val_type == ValueType::I32 {
            arg.value = self.i32_input();
            arg.base = self.i32_input();
        }
        self.code.push(ctor(arg));
        Ok(())
    }

    fn validate_unary(
        &mut self,
        param: ValueType,
        result: ValueType,
        instr: Instr,
    ) -> Result<(), String> {
        self.pop_expect(param)?;
        self.push_val(Some(result));
        self.code.push(instr);
        Ok(())
    }

    fn validate_binary(
        &mut self,
        param: ValueType,
        result: ValueType,
        instr: Instr,
    ) -> Result<(), String> {
        self.pop_expect(param)?;
        self.pop_expect(param)?;
        self.push_val(Some(result));
        self.code.push(instr);
        Ok(())
    }

    #[inline(never)]
    fn decode_block_start(&mut self, opcode: u8, reader: &mut Reader<'_>) -> Result<(), String> {
        let (params, results) = read_block_type(reader, self.ctx.types)?;
        if opcode == 0x04 {
            self.pop_expect(ValueType::I32)?;
        }
        self.pop_types(params)?;
        let height = self.vals.len();
        self.push_types(params);
        let kind = match opcode {
            0x02 => FrameKind::Block,
            0x03 => FrameKind::Loop,
            _ => {
                let condition = self.i32_input();
                self.code.push(Instr::Unless { condition, pc: 0 });
                FrameKind::If
            }
        };
        let start_pc = self.code.len();
        let label = self.labels.len() as u32;
        self.labels.push(0);
        self.fold_from = start_pc;
        self.ctrl.push(CtrlFrame {
            kind,
            params,
            results,
            height,
            unreachable: false,
            start_pc,
            label,
            has_else: false,
        });
        Ok(())
    }

    #[inline(never)]
    fn decode_else(&mut self) -> Result<(), String> {
        let (results, params, height, start_pc, label) = {
            let frame = self
                .ctrl
                .last()
                .ok_or_else(|| "unexpected WebAssembly else instruction".to_string())?;
            if frame.kind != FrameKind::If || frame.has_else {
                return Err("unexpected WebAssembly else instruction".to_string());
            }
            (
                frame.results,
                frame.params,
                frame.height,
                frame.start_pc,
                frame.label,
            )
        };
        self.pop_types(results)?;
        if self.vals.len() != height {
            return Err("WebAssembly if branch left extra values on the stack".to_string());
        }
        let else_pc = self.code.len();
        self.code.push(Instr::Br(Branch {
            pc: label,
            discard: 0,
            keep: 0,
        }));
        if let Instr::Unless { pc, .. } = &mut self.code[start_pc - 1] {
            *pc = else_pc as u32 + 1;
        }
        let frame = self.ctrl.last_mut().expect("if frame");
        frame.unreachable = false;
        frame.has_else = true;
        self.push_types(params);
        Ok(())
    }

    #[inline(never)]
    fn decode_end(&mut self, reader: &Reader<'_>) -> Result<(), String> {
        let frame = self
            .ctrl
            .last()
            .ok_or_else(|| "unexpected WebAssembly end instruction".to_string())?;
        // verify block results and exact stack height at frame exit
        let results = frame.results;
        let height = frame.height;
        if frame.kind == FrameKind::If && !frame.has_else && frame.params != frame.results {
            return Err(
                "WebAssembly if without else must have identical param and result types"
                    .to_string(),
            );
        }
        self.pop_types(results)?;
        if self.vals.len() != height {
            return Err("WebAssembly function left values on the stack".to_string());
        }
        let popped = self.ctrl.pop().expect("frame");
        let end_pc = self.code.len() as u32;
        self.labels[popped.label as usize] = if popped.kind == FrameKind::Loop {
            popped.start_pc as u32
        } else {
            end_pc
        };
        if popped.kind == FrameKind::If
            && !popped.has_else
            && let Instr::Unless { pc, .. } = &mut self.code[popped.start_pc - 1]
        {
            *pc = end_pc;
        }
        if popped.kind == FrameKind::Function && !reader.is_empty() {
            return Err(
                "WebAssembly function body has trailing instructions after end".to_string(),
            );
        }
        // a jump can land here without executing the preceding instruction
        self.fold_from = self.code.len();
        self.push_types(results);
        Ok(())
    }

    #[inline(never)]
    fn decode_br_table(&mut self, reader: &mut Reader<'_>) -> Result<(), String> {
        let count = reader.read_vector_length()?;
        let mut depths = Vec::with_capacity(count as usize + 1);
        for _ in 0..=count {
            depths.push(reader.read_u32()?);
        }
        self.pop_expect(ValueType::I32)?;
        let expected = self.label_types(depths[0])?;
        self.pop_types(expected)?;
        let mut targets = Vec::with_capacity(depths.len());
        for depth in depths {
            if self.label_types(depth)? != expected {
                return Err("WebAssembly br_table targets have mismatched label types".to_string());
            }
            targets.push(self.branch(depth));
        }
        self.branch_targets += targets.len();
        self.code.push(Instr::BrTable(targets.into_boxed_slice()));
        self.mark_unreachable()
    }

    #[inline(never)]
    fn decode_control(&mut self, opcode: u8, reader: &mut Reader<'_>) -> Result<(), String> {
        match opcode {
            0x00 => {
                self.code.push(Instr::Unreachable);
                self.mark_unreachable()
            }
            0x01 => {
                self.code.push(Instr::Nop);
                Ok(())
            }
            0x02..=0x04 => self.decode_block_start(opcode, reader),
            0x05 => self.decode_else(),
            0x0b => self.decode_end(reader),
            0x0c => {
                let target = reader.read_u32()?;
                let expected = self.label_types(target)?;
                self.pop_types(expected)?;
                self.code.push(Instr::Br(self.branch(target)));
                self.mark_unreachable()
            }
            0x0d => {
                let target = reader.read_u32()?;
                let expected = self.label_types(target)?;
                self.pop_expect(ValueType::I32)?;
                self.pop_types(expected)?;
                let target = self.branch(target);
                self.push_types(expected);
                let condition = self.i32_input();
                self.code.push(Instr::BrIf { condition, target });
                Ok(())
            }
            0x0e => self.decode_br_table(reader),
            0x0f => {
                let expected = self.ctrl[0].results;
                self.pop_types(expected)?;
                self.code
                    .push(Instr::Br(self.branch((self.ctrl.len() - 1) as u32)));
                self.mark_unreachable()
            }
            0x10 => {
                let target = reader.read_u32()?;
                let &callee_type_idx = self
                    .ctx
                    .func_type_indices
                    .get(target as usize)
                    .ok_or_else(|| "WebAssembly call refers to a missing function".to_string())?;
                let callee_type = &self.ctx.types[callee_type_idx as usize];
                self.pop_types(&callee_type.params)?;
                self.push_types(&callee_type.results);
                self.code.push(Instr::Call(target));
                Ok(())
            }
            0x11 => {
                let type_index = reader.read_u32()?;
                let table_index = reader.read_u32()?;
                let table_ty = self
                    .ctx
                    .table_types
                    .get(table_index as usize)
                    .ok_or_else(|| {
                        "WebAssembly call_indirect refers to a missing table".to_string()
                    })?;
                if table_ty.elem_type != ValueType::FuncRef {
                    return Err("WebAssembly call_indirect requires a funcref table".to_string());
                }
                let callee_type = self.ctx.types.get(type_index as usize).ok_or_else(|| {
                    "WebAssembly call_indirect refers to a missing type".to_string()
                })?;
                self.pop_expect(ValueType::I32)?;
                self.pop_types(&callee_type.params)?;
                self.push_types(&callee_type.results);
                self.code.push(Instr::CallIndirect {
                    type_index,
                    table_index,
                });
                Ok(())
            }
            other => Err(format!("unsupported WebAssembly opcode 0x{other:02x}")),
        }
    }

    #[inline(never)]
    fn decode_param_or_var(&mut self, opcode: u8, reader: &mut Reader<'_>) -> Result<(), String> {
        match opcode {
            0x1a => {
                self.pop_any()?;
                self.code.push(Instr::Drop);
                Ok(())
            }
            0x1b => {
                self.pop_expect(ValueType::I32)?;
                let t2 = self.pop_any()?;
                let t1 = self.pop_any()?;
                if t1.is_some_and(ValueType::is_ref) || t2.is_some_and(ValueType::is_ref) {
                    return Err(
                        "WebAssembly untyped select cannot operate on reference types".to_string(),
                    );
                }
                let out = match (t1, t2) {
                    (Some(a), Some(b)) if a != b => {
                        return Err("WebAssembly select operands have mismatched types".to_string());
                    }
                    (Some(a), _) | (_, Some(a)) => Some(a),
                    (None, None) => None,
                };
                self.push_val(out);
                self.code.push(Instr::Select);
                Ok(())
            }
            0x1c => {
                let types = read_value_types(reader)?;
                if types.len() != 1 {
                    return Err("WebAssembly typed select must specify one value type".to_string());
                }
                let ty = types[0];
                self.pop_expect(ValueType::I32)?;
                self.pop_expect(ty)?;
                self.pop_expect(ty)?;
                self.push_val(Some(ty));
                self.code.push(Instr::Select);
                Ok(())
            }
            0x20 => {
                let index = reader.read_u32()?;
                let &ty = self
                    .locals
                    .get(index as usize)
                    .ok_or_else(|| "WebAssembly local.get index is out of range".to_string())?;
                self.push_val(Some(ty));
                self.code.push(Instr::LocalGet(index));
                Ok(())
            }
            0x21 | 0x22 => {
                let index = reader.read_u32()?;
                let &ty = self
                    .locals
                    .get(index as usize)
                    .ok_or_else(|| "WebAssembly local write index is out of range".to_string())?;
                self.pop_expect(ty)?;
                let tee = opcode == 0x22;
                if tee {
                    self.push_val(Some(ty));
                }
                if self.code.len() > self.fold_from
                    && let Some(Instr::I32Binary { output, .. }) = self.code.last_mut()
                    && matches!(output, I32Output::Stack)
                {
                    *output = if tee {
                        I32Output::Tee(index as u16)
                    } else {
                        I32Output::Set(index as u16)
                    };
                } else {
                    self.code.push(if tee {
                        Instr::LocalTee(index)
                    } else {
                        Instr::LocalSet(index)
                    });
                }
                Ok(())
            }
            0x23 => {
                let index = reader.read_u32()?;
                let global =
                    self.ctx.global_types.get(index as usize).ok_or_else(|| {
                        "WebAssembly global.get index is out of range".to_string()
                    })?;
                self.push_val(Some(global.value_type));
                self.code.push(Instr::GlobalGet(index));
                Ok(())
            }
            0x24 => {
                let index = reader.read_u32()?;
                let global =
                    self.ctx.global_types.get(index as usize).ok_or_else(|| {
                        "WebAssembly global.set index is out of range".to_string()
                    })?;
                if !global.mutable {
                    return Err("WebAssembly global.set targets an immutable global".to_string());
                }
                self.pop_expect(global.value_type)?;
                self.code.push(Instr::GlobalSet(index));
                Ok(())
            }
            0x25 => {
                let index = reader.read_u32()?;
                let table =
                    self.ctx.table_types.get(index as usize).ok_or_else(|| {
                        "WebAssembly table.get table index out of range".to_string()
                    })?;
                self.pop_expect(ValueType::I32)?;
                self.push_val(Some(table.elem_type));
                self.code.push(Instr::TableGet(index));
                Ok(())
            }
            0x26 => {
                let index = reader.read_u32()?;
                let table =
                    self.ctx.table_types.get(index as usize).ok_or_else(|| {
                        "WebAssembly table.set table index out of range".to_string()
                    })?;
                self.pop_expect(table.elem_type)?;
                self.pop_expect(ValueType::I32)?;
                self.code.push(Instr::TableSet(index));
                Ok(())
            }
            other => Err(format!("unsupported WebAssembly opcode 0x{other:02x}")),
        }
    }

    #[inline(never)]
    fn decode_ref(&mut self, opcode: u8, reader: &mut Reader<'_>) -> Result<(), String> {
        match opcode {
            0xd0 => {
                let ref_type = read_ref_type(reader)?;
                self.push_val(Some(ref_type));
                self.code.push(Instr::RefNull(ref_type));
                Ok(())
            }
            0xd1 => {
                if let Some(ty) = self.pop_any()?
                    && !ty.is_ref()
                {
                    return Err("WebAssembly ref.is_null requires a reference operand".to_string());
                }
                self.push_val(Some(ValueType::I32));
                self.code.push(Instr::RefIsNull);
                Ok(())
            }
            0xd2 => {
                let func_idx = reader.read_u32()?;
                if func_idx as usize >= self.ctx.func_type_indices.len() {
                    return Err("WebAssembly ref.func refers to a missing function".to_string());
                }
                if !self.ctx.declared_funcs[func_idx as usize] {
                    return Err("WebAssembly ref.func refers to an undeclared function".to_string());
                }
                self.push_val(Some(ValueType::FuncRef));
                self.code.push(Instr::RefFunc(func_idx));
                Ok(())
            }
            other => Err(format!("unsupported WebAssembly opcode 0x{other:02x}")),
        }
    }

    #[inline(never)]
    fn decode_memory(&mut self, opcode: u8, reader: &mut Reader<'_>) -> Result<(), String> {
        type MemOpDesc = (u32, ValueType, fn(MemArg) -> Instr);
        let load: Option<MemOpDesc> = match opcode {
            0x28 => Some((2, ValueType::I32, Instr::I32Load)),
            0x29 => Some((3, ValueType::I64, Instr::I64Load)),
            0x2a => Some((2, ValueType::F32, Instr::F32Load)),
            0x2b => Some((3, ValueType::F64, Instr::F64Load)),
            0x2c => Some((0, ValueType::I32, Instr::I32Load8S)),
            0x2d => Some((0, ValueType::I32, Instr::I32Load8U)),
            0x2e => Some((1, ValueType::I32, Instr::I32Load16S)),
            0x2f => Some((1, ValueType::I32, Instr::I32Load16U)),
            0x30 => Some((0, ValueType::I64, Instr::I64Load8S)),
            0x31 => Some((0, ValueType::I64, Instr::I64Load8U)),
            0x32 => Some((1, ValueType::I64, Instr::I64Load16S)),
            0x33 => Some((1, ValueType::I64, Instr::I64Load16U)),
            0x34 => Some((2, ValueType::I64, Instr::I64Load32S)),
            0x35 => Some((2, ValueType::I64, Instr::I64Load32U)),
            _ => None,
        };
        if let Some((max_align, result, ctor)) = load {
            return self.validate_load(reader, max_align, result, ctor);
        }
        let store: Option<MemOpDesc> = match opcode {
            0x36 => Some((2, ValueType::I32, Instr::I32Store)),
            0x37 => Some((3, ValueType::I64, Instr::I64Store)),
            0x38 => Some((2, ValueType::F32, Instr::F32Store)),
            0x39 => Some((3, ValueType::F64, Instr::F64Store)),
            0x3a => Some((0, ValueType::I32, Instr::I32Store8)),
            0x3b => Some((1, ValueType::I32, Instr::I32Store16)),
            0x3c => Some((0, ValueType::I64, Instr::I64Store8)),
            0x3d => Some((1, ValueType::I64, Instr::I64Store16)),
            0x3e => Some((2, ValueType::I64, Instr::I64Store32)),
            _ => None,
        };
        if let Some((max_align, val_type, ctor)) = store {
            return self.validate_store(reader, max_align, val_type, ctor);
        }
        match opcode {
            0x3f => {
                let reserved = reader.read_u8()?;
                if reserved != 0 {
                    return Err("WebAssembly memory.size reserved byte must be zero".to_string());
                }
                if self.ctx.memory_count == 0 {
                    return Err("WebAssembly memory.size refers to a missing memory".to_string());
                }
                self.push_val(Some(ValueType::I32));
                self.code.push(Instr::MemorySize(0));
                Ok(())
            }
            0x40 => {
                let reserved = reader.read_u8()?;
                if reserved != 0 {
                    return Err("WebAssembly memory.grow reserved byte must be zero".to_string());
                }
                if self.ctx.memory_count == 0 {
                    return Err("WebAssembly memory.grow refers to a missing memory".to_string());
                }
                self.pop_expect(ValueType::I32)?;
                self.push_val(Some(ValueType::I32));
                self.code.push(Instr::MemoryGrow(0));
                Ok(())
            }
            other => Err(format!("unsupported WebAssembly opcode 0x{other:02x}")),
        }
    }

    #[inline(never)]
    fn decode_const(&mut self, opcode: u8, reader: &mut Reader<'_>) -> Result<(), String> {
        match opcode {
            0x41 => {
                let val = reader.read_i32()?;
                self.push_val(Some(ValueType::I32));
                self.code.push(Instr::I32Const(val));
            }
            0x42 => {
                let val = reader.read_i64()?;
                self.push_val(Some(ValueType::I64));
                self.code.push(Instr::I64Const(val));
            }
            0x43 => {
                let val = f32::from_le_bytes(reader.read_bytes::<4>()?);
                self.push_val(Some(ValueType::F32));
                self.code.push(Instr::F32Const(val));
            }
            0x44 => {
                let val = f64::from_le_bytes(reader.read_bytes::<8>()?);
                self.push_val(Some(ValueType::F64));
                self.code.push(Instr::F64Const(val));
            }
            other => return Err(format!("unsupported WebAssembly opcode 0x{other:02x}")),
        }
        Ok(())
    }

    // only fold adjacent producers, never look past a control or side effect
    fn i32_input(&mut self) -> I32Input {
        if self.code.len() <= self.fold_from {
            return I32Input::Stack;
        }
        let input = match self.code.last() {
            Some(Instr::LocalGet(i)) => I32Input::Local(*i),
            Some(Instr::I32Const(n)) => I32Input::Const(*n),
            _ => return I32Input::Stack,
        };
        self.code.pop();
        input
    }

    #[inline(never)]
    fn decode_numeric(&mut self, opcode: u8) -> Result<(), String> {
        if let Some(op) = decode_i32_binary(opcode) {
            self.pop_expect(ValueType::I32)?;
            self.pop_expect(ValueType::I32)?;
            self.push_val(Some(ValueType::I32));
            let right = self.i32_input();
            let left = self.i32_input();
            self.code.push(Instr::I32Binary {
                op,
                left,
                right,
                output: I32Output::Stack,
            });
            return Ok(());
        }
        if let Some((param, result, instr)) = decode_unary_numeric(opcode) {
            return self.validate_unary(param, result, instr);
        }
        if let Some((param, result, instr)) = decode_binary_numeric(opcode) {
            return self.validate_binary(param, result, instr);
        }
        Err(format!("unsupported WebAssembly opcode 0x{opcode:02x}"))
    }

    #[inline(never)]
    fn decode_prefix_fc(&mut self, reader: &mut Reader<'_>) -> Result<(), String> {
        let sub = reader.read_u32()?;
        let sat = match sub {
            0 => Some((ValueType::F32, ValueType::I32, Instr::I32TruncSatF32S)),
            1 => Some((ValueType::F32, ValueType::I32, Instr::I32TruncSatF32U)),
            2 => Some((ValueType::F64, ValueType::I32, Instr::I32TruncSatF64S)),
            3 => Some((ValueType::F64, ValueType::I32, Instr::I32TruncSatF64U)),
            4 => Some((ValueType::F32, ValueType::I64, Instr::I64TruncSatF32S)),
            5 => Some((ValueType::F32, ValueType::I64, Instr::I64TruncSatF32U)),
            6 => Some((ValueType::F64, ValueType::I64, Instr::I64TruncSatF64S)),
            7 => Some((ValueType::F64, ValueType::I64, Instr::I64TruncSatF64U)),
            _ => None,
        };
        if let Some((param, result, instr)) = sat {
            return self.validate_unary(param, result, instr);
        }
        match sub {
            8..=11 => self.decode_fc_memory(sub, reader),
            12..=17 => self.decode_fc_table(sub, reader),
            other => Err(format!("unsupported WebAssembly 0xfc sub-opcode {other}")),
        }
    }

    #[inline(never)]
    fn decode_prefix_fe(&mut self, reader: &mut Reader<'_>) -> Result<(), String> {
        use ValueType::{I32, I64};
        let sub = reader.read_u32()?;
        if sub == 0x03 {
            if reader.read_u8()? != 0 {
                return Err("WebAssembly atomic.fence reserved byte must be zero".to_string());
            }
            self.code.push(Instr::AtomicFence);
            return Ok(());
        }
        // each family lists its seven forms in this order of value type and access width
        const FORMS: [(ValueType, u8); 7] = [
            (I32, 4),
            (I64, 8),
            (I32, 1),
            (I32, 2),
            (I64, 1),
            (I64, 2),
            (I64, 4),
        ];
        let family = match sub {
            0x00..=0x02 => None,
            0x10..=0x16 => Some((AtomicOp::Load, 0x10)),
            0x17..=0x1d => Some((AtomicOp::Store, 0x17)),
            0x1e..=0x24 => Some((AtomicOp::Add, 0x1e)),
            0x25..=0x2b => Some((AtomicOp::Sub, 0x25)),
            0x2c..=0x32 => Some((AtomicOp::And, 0x2c)),
            0x33..=0x39 => Some((AtomicOp::Or, 0x33)),
            0x3a..=0x40 => Some((AtomicOp::Xor, 0x3a)),
            0x41..=0x47 => Some((AtomicOp::Exchange, 0x41)),
            0x48..=0x4e => Some((AtomicOp::CompareExchange, 0x48)),
            other => return Err(format!("unsupported WebAssembly 0xfe sub-opcode {other}")),
        };
        let (ty, width) = match family {
            Some((_, first)) => FORMS[(sub - first) as usize],
            None if sub == 0x02 => (I64, 8),
            None => (I32, 4),
        };
        // unlike a plain access, an atomic one must state exactly its natural alignment
        let (align, arg) = self.read_aligned_memarg(reader)?;
        if align != width.trailing_zeros() {
            return Err("WebAssembly atomic alignment must equal natural width".to_string());
        }
        let wide = ty == I64;
        match family {
            None if sub == 0x00 => {
                self.pop_expect(I32)?;
                self.pop_expect(I32)?;
                self.push_val(Some(I32));
                self.code.push(Instr::AtomicNotify(arg));
            }
            None => {
                self.pop_expect(I64)?;
                self.pop_expect(ty)?;
                self.pop_expect(I32)?;
                self.push_val(Some(I32));
                self.code.push(Instr::AtomicWait { arg, wide });
            }
            Some((op, _)) => {
                if op == AtomicOp::CompareExchange {
                    self.pop_expect(ty)?;
                }
                if op != AtomicOp::Load {
                    self.pop_expect(ty)?;
                }
                self.pop_expect(I32)?;
                if op != AtomicOp::Store {
                    self.push_val(Some(ty));
                }
                self.code.push(Instr::Atomic {
                    op,
                    arg,
                    wide,
                    width,
                });
            }
        }
        Ok(())
    }

    #[inline(never)]
    fn decode_fc_memory(&mut self, sub: u32, reader: &mut Reader<'_>) -> Result<(), String> {
        match sub {
            8 => {
                let data_index = reader.read_u32()?;
                let mem_index = reader.read_u8()?;
                let count = self.ctx.data_count.ok_or_else(|| {
                    "WebAssembly memory.init requires a data count section".to_string()
                })?;
                if data_index >= count {
                    return Err("WebAssembly memory.init data index out of range".to_string());
                }
                if mem_index != 0 {
                    return Err("WebAssembly memory.init reserved byte must be zero".to_string());
                }
                if self.ctx.memory_count == 0 {
                    return Err("WebAssembly memory.init memory index out of range".to_string());
                }
                self.pop_types(&[ValueType::I32, ValueType::I32, ValueType::I32])?;
                self.code.push(Instr::MemoryInit {
                    data_index,
                    mem_index: 0,
                });
            }
            9 => {
                let data_index = reader.read_u32()?;
                let count = self.ctx.data_count.ok_or_else(|| {
                    "WebAssembly data.drop requires a data count section".to_string()
                })?;
                if data_index >= count {
                    return Err("WebAssembly data.drop index out of range".to_string());
                }
                self.code.push(Instr::DataDrop(data_index));
            }
            10 => {
                let dst_mem = reader.read_u8()?;
                let src_mem = reader.read_u8()?;
                if dst_mem != 0 || src_mem != 0 {
                    return Err("WebAssembly memory.copy reserved bytes must be zero".to_string());
                }
                if self.ctx.memory_count == 0 {
                    return Err("WebAssembly memory.copy memory index out of range".to_string());
                }
                self.pop_types(&[ValueType::I32, ValueType::I32, ValueType::I32])?;
                self.code.push(Instr::MemoryCopy {
                    dst_mem: 0,
                    src_mem: 0,
                });
            }
            11 => {
                let mem_index = reader.read_u8()?;
                if mem_index != 0 {
                    return Err("WebAssembly memory.fill reserved byte must be zero".to_string());
                }
                if self.ctx.memory_count == 0 {
                    return Err("WebAssembly memory.fill memory index out of range".to_string());
                }
                self.pop_types(&[ValueType::I32, ValueType::I32, ValueType::I32])?;
                self.code.push(Instr::MemoryFill(0));
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    #[inline(never)]
    fn decode_fc_table(&mut self, sub: u32, reader: &mut Reader<'_>) -> Result<(), String> {
        match sub {
            12 => {
                let elem_index = reader.read_u32()?;
                let table_index = reader.read_u32()?;
                let &elem_ty = self
                    .ctx
                    .elem_types
                    .get(elem_index as usize)
                    .ok_or_else(|| {
                        "WebAssembly table.init element index out of range".to_string()
                    })?;
                let table_ty = self
                    .ctx
                    .table_types
                    .get(table_index as usize)
                    .ok_or_else(|| "WebAssembly table.init table index out of range".to_string())?;
                if elem_ty != table_ty.elem_type {
                    return Err("WebAssembly table.init element type mismatch".to_string());
                }
                self.pop_types(&[ValueType::I32, ValueType::I32, ValueType::I32])?;
                self.code.push(Instr::TableInit {
                    elem_index,
                    table_index,
                });
            }
            13 => {
                let elem_index = reader.read_u32()?;
                if elem_index as usize >= self.ctx.elem_types.len() {
                    return Err("WebAssembly elem.drop index out of range".to_string());
                }
                self.code.push(Instr::ElemDrop(elem_index));
            }
            14 => {
                let dst_table = reader.read_u32()?;
                let src_table = reader.read_u32()?;
                let dst_ty = self
                    .ctx
                    .table_types
                    .get(dst_table as usize)
                    .ok_or_else(|| "WebAssembly table.copy table index out of range".to_string())?;
                let src_ty = self
                    .ctx
                    .table_types
                    .get(src_table as usize)
                    .ok_or_else(|| "WebAssembly table.copy table index out of range".to_string())?;
                if dst_ty.elem_type != src_ty.elem_type {
                    return Err("WebAssembly table.copy table element type mismatch".to_string());
                }
                self.pop_types(&[ValueType::I32, ValueType::I32, ValueType::I32])?;
                self.code.push(Instr::TableCopy {
                    dst_table,
                    src_table,
                });
            }
            15 => {
                let table_index = reader.read_u32()?;
                let table_ty = self
                    .ctx
                    .table_types
                    .get(table_index as usize)
                    .ok_or_else(|| "WebAssembly table.grow table index out of range".to_string())?;
                self.pop_expect(ValueType::I32)?;
                self.pop_expect(table_ty.elem_type)?;
                self.push_val(Some(ValueType::I32));
                self.code.push(Instr::TableGrow(table_index));
            }
            16 => {
                let table_index = reader.read_u32()?;
                if table_index as usize >= self.ctx.table_types.len() {
                    return Err("WebAssembly table.size table index out of range".to_string());
                }
                self.push_val(Some(ValueType::I32));
                self.code.push(Instr::TableSize(table_index));
            }
            17 => {
                let table_index = reader.read_u32()?;
                let table_ty = self
                    .ctx
                    .table_types
                    .get(table_index as usize)
                    .ok_or_else(|| "WebAssembly table.fill table index out of range".to_string())?;
                self.pop_expect(ValueType::I32)?;
                self.pop_expect(table_ty.elem_type)?;
                self.pop_expect(ValueType::I32)?;
                self.code.push(Instr::TableFill(table_index));
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    #[inline(never)]
    fn decode_prefix_fd(&mut self, reader: &mut Reader<'_>) -> Result<(), String> {
        let sub = reader.read_u32()?;
        let Ok(op) = u8::try_from(sub) else {
            return Err(format!("unsupported WebAssembly 0xfd sub-opcode {sub}"));
        };
        match op {
            0x00..=0x0b | 0x54..=0x5d => self.decode_simd_mem(op, reader),
            0x0c => {
                let bytes = reader.read_bytes::<16>()?;
                self.push_val(Some(ValueType::V128));
                self.code.push(Instr::V128Const(bytes));
                Ok(())
            }
            0x0d => {
                let lanes = reader.read_bytes::<16>()?;
                if lanes.iter().any(|&lane| lane >= 32) {
                    return Err("WebAssembly i8x16.shuffle lane index out of range".to_string());
                }
                self.pop_expect(ValueType::V128)?;
                self.pop_expect(ValueType::V128)?;
                self.push_val(Some(ValueType::V128));
                self.code.push(Instr::V128Shuffle(lanes));
                Ok(())
            }
            0x15..=0x22 => self.decode_simd_lane(op, reader),
            _ => {
                let Some((params, result)) = simd_op_signature(op) else {
                    return Err(format!("unsupported WebAssembly 0xfd sub-opcode {op}"));
                };
                self.pop_types(params)?;
                self.push_val(Some(result));
                self.code.push(Instr::V128Op(op));
                Ok(())
            }
        }
    }

    #[inline(never)]
    fn decode_simd_mem(&mut self, op: u8, reader: &mut Reader<'_>) -> Result<(), String> {
        let max_align = match op {
            0x00 | 0x0b => 4,
            0x01..=0x06 | 0x0a | 0x57 | 0x5b | 0x5d => 3,
            0x09 | 0x56 | 0x5a | 0x5c => 2,
            0x08 | 0x55 | 0x59 => 1,
            0x07 | 0x54 | 0x58 => 0,
            _ => unreachable!("simd mem op"),
        };
        let arg = self.read_memarg(reader, max_align)?;
        let lane = if matches!(op, 0x54..=0x5b) {
            let max_lane = match op {
                0x54 | 0x58 => 16,
                0x55 | 0x59 => 8,
                0x56 | 0x5a => 4,
                0x57 | 0x5b => 2,
                _ => unreachable!(),
            };
            let lane = reader.read_u8()?;
            if lane >= max_lane {
                return Err("WebAssembly SIMD lane index out of range".to_string());
            }
            lane
        } else {
            0
        };
        match op {
            0x00..=0x0a | 0x5c | 0x5d => {
                self.pop_expect(ValueType::I32)?;
                self.push_val(Some(ValueType::V128));
            }
            0x0b | 0x58..=0x5b => {
                self.pop_expect(ValueType::V128)?;
                self.pop_expect(ValueType::I32)?;
            }
            0x54..=0x57 => {
                self.pop_expect(ValueType::V128)?;
                self.pop_expect(ValueType::I32)?;
                self.push_val(Some(ValueType::V128));
            }
            _ => unreachable!(),
        }
        self.code.push(Instr::V128Mem { op, arg, lane });
        Ok(())
    }

    #[inline(never)]
    fn decode_simd_lane(&mut self, op: u8, reader: &mut Reader<'_>) -> Result<(), String> {
        let max_lane = match op {
            0x15..=0x17 => 16,
            0x18..=0x1a => 8,
            0x1b..=0x1c | 0x1f..=0x20 => 4,
            0x1d..=0x1e | 0x21..=0x22 => 2,
            _ => unreachable!("simd lane op"),
        };
        let lane = reader.read_u8()?;
        if lane >= max_lane {
            return Err("WebAssembly SIMD lane index out of range".to_string());
        }
        match op {
            0x15 | 0x16 | 0x18 | 0x19 | 0x1b => {
                self.pop_expect(ValueType::V128)?;
                self.push_val(Some(ValueType::I32));
            }
            0x1d => {
                self.pop_expect(ValueType::V128)?;
                self.push_val(Some(ValueType::I64));
            }
            0x1f => {
                self.pop_expect(ValueType::V128)?;
                self.push_val(Some(ValueType::F32));
            }
            0x21 => {
                self.pop_expect(ValueType::V128)?;
                self.push_val(Some(ValueType::F64));
            }
            0x17 | 0x1a | 0x1c => {
                self.pop_expect(ValueType::I32)?;
                self.pop_expect(ValueType::V128)?;
                self.push_val(Some(ValueType::V128));
            }
            0x1e => {
                self.pop_expect(ValueType::I64)?;
                self.pop_expect(ValueType::V128)?;
                self.push_val(Some(ValueType::V128));
            }
            0x20 => {
                self.pop_expect(ValueType::F32)?;
                self.pop_expect(ValueType::V128)?;
                self.push_val(Some(ValueType::V128));
            }
            0x22 => {
                self.pop_expect(ValueType::F64)?;
                self.pop_expect(ValueType::V128)?;
                self.push_val(Some(ValueType::V128));
            }
            _ => unreachable!(),
        }
        self.code.push(Instr::V128Lane { op, lane });
        Ok(())
    }
}

fn simd_op_signature(op: u8) -> Option<(&'static [ValueType], ValueType)> {
    const I32_1: &[ValueType] = &[ValueType::I32];
    const I64_1: &[ValueType] = &[ValueType::I64];
    const F32_1: &[ValueType] = &[ValueType::F32];
    const F64_1: &[ValueType] = &[ValueType::F64];
    const V1: &[ValueType] = &[ValueType::V128];
    const V2: &[ValueType] = &[ValueType::V128, ValueType::V128];
    const V3: &[ValueType] = &[ValueType::V128, ValueType::V128, ValueType::V128];
    const VI: &[ValueType] = &[ValueType::V128, ValueType::I32];
    Some(match op {
        0x0e => (V2, ValueType::V128),
        0x0f..=0x11 => (I32_1, ValueType::V128),
        0x12 => (I64_1, ValueType::V128),
        0x13 => (F32_1, ValueType::V128),
        0x14 => (F64_1, ValueType::V128),
        0x23..=0x4c => (V2, ValueType::V128),
        0x4d => (V1, ValueType::V128),
        0x4e..=0x51 => (V2, ValueType::V128),
        0x52 => (V3, ValueType::V128),
        0x53 => (V1, ValueType::I32),
        0x5e..=0x5f => (V1, ValueType::V128),
        0x60..=0x62 => (V1, ValueType::V128),
        0x63..=0x64 => (V1, ValueType::I32),
        0x65..=0x66 => (V2, ValueType::V128),
        0x67..=0x6a => (V1, ValueType::V128),
        0x6b..=0x6d => (VI, ValueType::V128),
        0x6e..=0x73 => (V2, ValueType::V128),
        0x74..=0x75 => (V1, ValueType::V128),
        0x76..=0x79 => (V2, ValueType::V128),
        0x7a => (V1, ValueType::V128),
        0x7b => (V2, ValueType::V128),
        0x7c..=0x7f => (V1, ValueType::V128),
        0x80..=0x81 => (V1, ValueType::V128),
        0x82 => (V2, ValueType::V128),
        0x83..=0x84 => (V1, ValueType::I32),
        0x85..=0x86 => (V2, ValueType::V128),
        0x87..=0x8a => (V1, ValueType::V128),
        0x8b..=0x8d => (VI, ValueType::V128),
        0x8e..=0x93 => (V2, ValueType::V128),
        0x94 => (V1, ValueType::V128),
        0x95..=0x99 | 0x9b..=0x9f => (V2, ValueType::V128),
        0xa0..=0xa1 => (V1, ValueType::V128),
        0xa3..=0xa4 => (V1, ValueType::I32),
        0xa7..=0xaa => (V1, ValueType::V128),
        0xab..=0xad => (VI, ValueType::V128),
        0xae | 0xb1 | 0xb5..=0xba | 0xbc..=0xbf => (V2, ValueType::V128),
        0xc0..=0xc1 => (V1, ValueType::V128),
        0xc3..=0xc4 => (V1, ValueType::I32),
        0xc7..=0xca => (V1, ValueType::V128),
        0xcb..=0xcd => (VI, ValueType::V128),
        0xce | 0xd1 | 0xd5..=0xdf => (V2, ValueType::V128),
        0xe0..=0xe1 | 0xe3 => (V1, ValueType::V128),
        0xe4..=0xeb => (V2, ValueType::V128),
        0xec..=0xed | 0xef => (V1, ValueType::V128),
        0xf0..=0xf7 => (V2, ValueType::V128),
        0xf8..=0xff => (V1, ValueType::V128),
        _ => return None,
    })
}

fn decode_unary_numeric(opcode: u8) -> Option<(ValueType, ValueType, Instr)> {
    Some(match opcode {
        0x45 => (ValueType::I32, ValueType::I32, Instr::I32Eqz),
        0x50 => (ValueType::I64, ValueType::I32, Instr::I64Eqz),
        0x67 => (ValueType::I32, ValueType::I32, Instr::I32Clz),
        0x68 => (ValueType::I32, ValueType::I32, Instr::I32Ctz),
        0x69 => (ValueType::I32, ValueType::I32, Instr::I32Popcnt),
        0x79 => (ValueType::I64, ValueType::I64, Instr::I64Clz),
        0x7a => (ValueType::I64, ValueType::I64, Instr::I64Ctz),
        0x7b => (ValueType::I64, ValueType::I64, Instr::I64Popcnt),
        0x8b => (ValueType::F32, ValueType::F32, Instr::F32Abs),
        0x8c => (ValueType::F32, ValueType::F32, Instr::F32Neg),
        0x8d => (ValueType::F32, ValueType::F32, Instr::F32Ceil),
        0x8e => (ValueType::F32, ValueType::F32, Instr::F32Floor),
        0x8f => (ValueType::F32, ValueType::F32, Instr::F32Trunc),
        0x90 => (ValueType::F32, ValueType::F32, Instr::F32Nearest),
        0x91 => (ValueType::F32, ValueType::F32, Instr::F32Sqrt),
        0x99 => (ValueType::F64, ValueType::F64, Instr::F64Abs),
        0x9a => (ValueType::F64, ValueType::F64, Instr::F64Neg),
        0x9b => (ValueType::F64, ValueType::F64, Instr::F64Ceil),
        0x9c => (ValueType::F64, ValueType::F64, Instr::F64Floor),
        0x9d => (ValueType::F64, ValueType::F64, Instr::F64Trunc),
        0x9e => (ValueType::F64, ValueType::F64, Instr::F64Nearest),
        0x9f => (ValueType::F64, ValueType::F64, Instr::F64Sqrt),
        0xa7 => (ValueType::I64, ValueType::I32, Instr::I32WrapI64),
        0xa8 => (ValueType::F32, ValueType::I32, Instr::I32TruncF32S),
        0xa9 => (ValueType::F32, ValueType::I32, Instr::I32TruncF32U),
        0xaa => (ValueType::F64, ValueType::I32, Instr::I32TruncF64S),
        0xab => (ValueType::F64, ValueType::I32, Instr::I32TruncF64U),
        0xac => (ValueType::I32, ValueType::I64, Instr::I64ExtendI32S),
        0xad => (ValueType::I32, ValueType::I64, Instr::I64ExtendI32U),
        0xae => (ValueType::F32, ValueType::I64, Instr::I64TruncF32S),
        0xaf => (ValueType::F32, ValueType::I64, Instr::I64TruncF32U),
        0xb0 => (ValueType::F64, ValueType::I64, Instr::I64TruncF64S),
        0xb1 => (ValueType::F64, ValueType::I64, Instr::I64TruncF64U),
        0xb2 => (ValueType::I32, ValueType::F32, Instr::F32ConvertI32S),
        0xb3 => (ValueType::I32, ValueType::F32, Instr::F32ConvertI32U),
        0xb4 => (ValueType::I64, ValueType::F32, Instr::F32ConvertI64S),
        0xb5 => (ValueType::I64, ValueType::F32, Instr::F32ConvertI64U),
        0xb6 => (ValueType::F64, ValueType::F32, Instr::F32DemoteF64),
        0xb7 => (ValueType::I32, ValueType::F64, Instr::F64ConvertI32S),
        0xb8 => (ValueType::I32, ValueType::F64, Instr::F64ConvertI32U),
        0xb9 => (ValueType::I64, ValueType::F64, Instr::F64ConvertI64S),
        0xba => (ValueType::I64, ValueType::F64, Instr::F64ConvertI64U),
        0xbb => (ValueType::F32, ValueType::F64, Instr::F64PromoteF32),
        0xbc => (ValueType::F32, ValueType::I32, Instr::I32ReinterpretF32),
        0xbd => (ValueType::F64, ValueType::I64, Instr::I64ReinterpretF64),
        0xbe => (ValueType::I32, ValueType::F32, Instr::F32ReinterpretI32),
        0xbf => (ValueType::I64, ValueType::F64, Instr::F64ReinterpretI64),
        0xc0 => (ValueType::I32, ValueType::I32, Instr::I32Extend8S),
        0xc1 => (ValueType::I32, ValueType::I32, Instr::I32Extend16S),
        0xc2 => (ValueType::I64, ValueType::I64, Instr::I64Extend8S),
        0xc3 => (ValueType::I64, ValueType::I64, Instr::I64Extend16S),
        0xc4 => (ValueType::I64, ValueType::I64, Instr::I64Extend32S),
        _ => return None,
    })
}

fn decode_i32_binary(opcode: u8) -> Option<I32Binary> {
    Some(match opcode {
        0x46 => I32Binary::Eq,
        0x47 => I32Binary::Ne,
        0x48 => I32Binary::LtS,
        0x49 => I32Binary::LtU,
        0x4a => I32Binary::GtS,
        0x4b => I32Binary::GtU,
        0x4c => I32Binary::LeS,
        0x4d => I32Binary::LeU,
        0x4e => I32Binary::GeS,
        0x4f => I32Binary::GeU,
        0x6a => I32Binary::Add,
        0x6b => I32Binary::Sub,
        0x6c => I32Binary::Mul,
        0x6d => I32Binary::DivS,
        0x6e => I32Binary::DivU,
        0x6f => I32Binary::RemS,
        0x70 => I32Binary::RemU,
        0x71 => I32Binary::And,
        0x72 => I32Binary::Or,
        0x73 => I32Binary::Xor,
        0x74 => I32Binary::Shl,
        0x75 => I32Binary::ShrS,
        0x76 => I32Binary::ShrU,
        0x77 => I32Binary::Rotl,
        0x78 => I32Binary::Rotr,
        _ => return None,
    })
}

fn decode_binary_numeric(opcode: u8) -> Option<(ValueType, ValueType, Instr)> {
    Some(match opcode {
        0x51 => (ValueType::I64, ValueType::I32, Instr::I64Eq),
        0x52 => (ValueType::I64, ValueType::I32, Instr::I64Ne),
        0x53 => (ValueType::I64, ValueType::I32, Instr::I64LtS),
        0x54 => (ValueType::I64, ValueType::I32, Instr::I64LtU),
        0x55 => (ValueType::I64, ValueType::I32, Instr::I64GtS),
        0x56 => (ValueType::I64, ValueType::I32, Instr::I64GtU),
        0x57 => (ValueType::I64, ValueType::I32, Instr::I64LeS),
        0x58 => (ValueType::I64, ValueType::I32, Instr::I64LeU),
        0x59 => (ValueType::I64, ValueType::I32, Instr::I64GeS),
        0x5a => (ValueType::I64, ValueType::I32, Instr::I64GeU),
        0x5b => (ValueType::F32, ValueType::I32, Instr::F32Eq),
        0x5c => (ValueType::F32, ValueType::I32, Instr::F32Ne),
        0x5d => (ValueType::F32, ValueType::I32, Instr::F32Lt),
        0x5e => (ValueType::F32, ValueType::I32, Instr::F32Gt),
        0x5f => (ValueType::F32, ValueType::I32, Instr::F32Le),
        0x60 => (ValueType::F32, ValueType::I32, Instr::F32Ge),
        0x61 => (ValueType::F64, ValueType::I32, Instr::F64Eq),
        0x62 => (ValueType::F64, ValueType::I32, Instr::F64Ne),
        0x63 => (ValueType::F64, ValueType::I32, Instr::F64Lt),
        0x64 => (ValueType::F64, ValueType::I32, Instr::F64Gt),
        0x65 => (ValueType::F64, ValueType::I32, Instr::F64Le),
        0x66 => (ValueType::F64, ValueType::I32, Instr::F64Ge),
        0x7c => (ValueType::I64, ValueType::I64, Instr::I64Add),
        0x7d => (ValueType::I64, ValueType::I64, Instr::I64Sub),
        0x7e => (ValueType::I64, ValueType::I64, Instr::I64Mul),
        0x7f => (ValueType::I64, ValueType::I64, Instr::I64DivS),
        0x80 => (ValueType::I64, ValueType::I64, Instr::I64DivU),
        0x81 => (ValueType::I64, ValueType::I64, Instr::I64RemS),
        0x82 => (ValueType::I64, ValueType::I64, Instr::I64RemU),
        0x83 => (ValueType::I64, ValueType::I64, Instr::I64And),
        0x84 => (ValueType::I64, ValueType::I64, Instr::I64Or),
        0x85 => (ValueType::I64, ValueType::I64, Instr::I64Xor),
        0x86 => (ValueType::I64, ValueType::I64, Instr::I64Shl),
        0x87 => (ValueType::I64, ValueType::I64, Instr::I64ShrS),
        0x88 => (ValueType::I64, ValueType::I64, Instr::I64ShrU),
        0x89 => (ValueType::I64, ValueType::I64, Instr::I64Rotl),
        0x8a => (ValueType::I64, ValueType::I64, Instr::I64Rotr),
        0x92 => (ValueType::F32, ValueType::F32, Instr::F32Add),
        0x93 => (ValueType::F32, ValueType::F32, Instr::F32Sub),
        0x94 => (ValueType::F32, ValueType::F32, Instr::F32Mul),
        0x95 => (ValueType::F32, ValueType::F32, Instr::F32Div),
        0x96 => (ValueType::F32, ValueType::F32, Instr::F32Min),
        0x97 => (ValueType::F32, ValueType::F32, Instr::F32Max),
        0x98 => (ValueType::F32, ValueType::F32, Instr::F32Copysign),
        0xa0 => (ValueType::F64, ValueType::F64, Instr::F64Add),
        0xa1 => (ValueType::F64, ValueType::F64, Instr::F64Sub),
        0xa2 => (ValueType::F64, ValueType::F64, Instr::F64Mul),
        0xa3 => (ValueType::F64, ValueType::F64, Instr::F64Div),
        0xa4 => (ValueType::F64, ValueType::F64, Instr::F64Min),
        0xa5 => (ValueType::F64, ValueType::F64, Instr::F64Max),
        0xa6 => (ValueType::F64, ValueType::F64, Instr::F64Copysign),
        _ => return None,
    })
}

fn decode_and_validate(
    body: &RawBody,
    type_index: u32,
    ctx: &ValidationCtx<'_>,
    remaining: usize,
) -> Result<(Vec<Instr>, usize), String> {
    let func_type = &ctx.types[type_index as usize];
    if func_type.params.len() + body.locals.len() > MAX_WASM_LOCALS {
        return Err("WebAssembly function has too many locals".to_string());
    }
    let mut locals = Vec::with_capacity(func_type.params.len() + body.locals.len());
    locals.extend_from_slice(&func_type.params);
    locals.extend_from_slice(&body.locals);

    let mut v = Validator {
        ctx,
        locals,
        vals: Vec::new(),
        branch_targets: 0,
        labels: vec![0],
        fold_from: 0,
        ctrl: vec![CtrlFrame {
            kind: FrameKind::Function,
            params: &func_type.params,
            results: &func_type.results,
            height: 0,
            unreachable: false,
            start_pc: 0,
            label: 0,
            has_else: false,
        }],
        code: Vec::new(),
    };

    let mut reader = Reader::new(&body.code);
    while !reader.is_empty() {
        if v.code.len() >= remaining {
            return Err("WebAssembly module has too many instructions".to_string());
        }
        if v.vals.len() > MAX_WASM_STACK || v.ctrl.len() > MAX_WASM_VECTOR as usize {
            return Err("WebAssembly validation stack limit exceeded".to_string());
        }
        let opcode = reader.read_u8()?;
        match opcode {
            0x00..=0x11 => v.decode_control(opcode, &mut reader)?,
            0x1a..=0x26 => v.decode_param_or_var(opcode, &mut reader)?,
            0x28..=0x40 => v.decode_memory(opcode, &mut reader)?,
            0x41..=0x44 => v.decode_const(opcode, &mut reader)?,
            0x45..=0xc4 => v.decode_numeric(opcode)?,
            0xd0..=0xd2 => v.decode_ref(opcode, &mut reader)?,
            0xfc => v.decode_prefix_fc(&mut reader)?,
            0xfe => v.decode_prefix_fe(&mut reader)?,
            0xfd => v.decode_prefix_fd(&mut reader)?,
            other => return Err(format!("unsupported WebAssembly opcode 0x{other:02x}")),
        }
    }

    if !v.ctrl.is_empty() {
        return Err("WebAssembly function body has unclosed control block".to_string());
    }
    v.resolve_labels();
    Ok((v.code, v.branch_targets))
}

fn read_block_type<'a>(
    reader: &mut Reader<'_>,
    types: &'a [FuncType],
) -> Result<(&'a [ValueType], &'a [ValueType]), String> {
    let first = reader.peek_u8()?;
    match first {
        0x40 => {
            reader.read_u8()?;
            Ok((&[], &[]))
        }
        0x6f | 0x70 | 0x7b..=0x7f => Ok((&[], std::slice::from_ref(read_value_type_ref(reader)?))),
        _ => {
            let index = reader.read_s33()?;
            if index < 0 {
                return Err(format!("invalid WebAssembly block type {index}"));
            }
            let func_type = types
                .get(index as usize)
                .ok_or_else(|| "WebAssembly block refers to a missing type".to_string())?;
            Ok((&func_type.params, &func_type.results))
        }
    }
}

fn validate_const_expr(
    expr: ConstExpr,
    expected: ValueType,
    globals: &[GlobalType],
    func_count: usize,
) -> Result<(), String> {
    let actual = match expr {
        ConstExpr::I32(_) => ValueType::I32,
        ConstExpr::I64(_) => ValueType::I64,
        ConstExpr::F32(_) => ValueType::F32,
        ConstExpr::F64(_) => ValueType::F64,
        ConstExpr::V128(_) => ValueType::V128,
        ConstExpr::RefNull(ty) => ty,
        ConstExpr::RefFunc(idx) => {
            if idx as usize >= func_count {
                return Err(
                    "WebAssembly const expr ref.func refers to a missing function".to_string(),
                );
            }
            ValueType::FuncRef
        }
        ConstExpr::GlobalGet(idx) => {
            let global = globals
                .get(idx as usize)
                .ok_or_else(|| "WebAssembly const expr global index out of range".to_string())?;
            if global.mutable {
                return Err("WebAssembly const expr cannot reference a mutable global".to_string());
            }
            global.value_type
        }
    };
    if actual != expected {
        return Err("WebAssembly const expr type mismatch".to_string());
    }
    Ok(())
}

fn eval_const_expr(
    expr: ConstExpr,
    globals: &[Rc<RefCell<Global>>],
    instance: Option<(&Rc<ModuleInner>, &Rc<RefCell<Store>>)>,
) -> Result<Val, String> {
    Ok(match expr {
        ConstExpr::I32(v) => Val::I32(v),
        ConstExpr::I64(v) => Val::I64(v),
        ConstExpr::F32(v) => Val::F32(v),
        ConstExpr::F64(v) => Val::F64(v),
        ConstExpr::V128(v) => Val::V128(v),
        ConstExpr::RefNull(ty) => Val::default_for(ty),
        ConstExpr::RefFunc(idx) => {
            let (inner, store) = instance.ok_or_else(|| {
                "WebAssembly ref.func const expr requires an instantiated module".to_string()
            })?;
            Val::FuncRef(Some(FuncRef(Rc::new(make_table_entry(inner, store, idx)))))
        }
        ConstExpr::GlobalGet(idx) => globals
            .get(idx as usize)
            .ok_or_else(|| "WebAssembly const expr global index out of range".to_string())?
            .borrow()
            .value
            .clone(),
    })
}

fn eval_const_i32(expr: ConstExpr, globals: &[Rc<RefCell<Global>>]) -> Result<i32, String> {
    match eval_const_expr(expr, globals, None)? {
        Val::I32(v) => Ok(v),
        _ => Err("WebAssembly offset const expr must evaluate to i32".to_string()),
    }
}

fn parse_const_expr(reader: &mut Reader<'_>) -> Result<ConstExpr, String> {
    let expr = match reader.read_u8()? {
        0x41 => ConstExpr::I32(reader.read_i32()?),
        0x42 => ConstExpr::I64(reader.read_i64()?),
        0x43 => ConstExpr::F32(f32::from_le_bytes(reader.read_bytes::<4>()?)),
        0x44 => ConstExpr::F64(f64::from_le_bytes(reader.read_bytes::<8>()?)),
        0x23 => ConstExpr::GlobalGet(reader.read_u32()?),
        0xd0 => ConstExpr::RefNull(read_ref_type(reader)?),
        0xd2 => ConstExpr::RefFunc(reader.read_u32()?),
        0xfd => {
            let sub = reader.read_u32()?;
            if sub != 0x0c {
                return Err(format!(
                    "WebAssembly 0xfd sub-opcode {sub} is not valid in a constant expression"
                ));
            }
            ConstExpr::V128(reader.read_bytes::<16>()?)
        }
        other => {
            return Err(format!(
                "WebAssembly constant expression opcode 0x{other:02x} is not constant"
            ));
        }
    };
    if reader.read_u8()? != 0x0b {
        return Err("WebAssembly constant expression must end with 0x0b".to_string());
    }
    Ok(expr)
}

fn parse_limits(reader: &mut Reader<'_>) -> Result<Limits, String> {
    let flag = reader.read_u8()?;
    parse_flagged_limits(reader, flag)
}

fn parse_flagged_limits(reader: &mut Reader<'_>, flag: u8) -> Result<Limits, String> {
    match flag {
        0x00 => Ok(Limits {
            min: reader.read_u32()?,
            max: None,
        }),
        0x01 => {
            let min = reader.read_u32()?;
            let max = reader.read_u32()?;
            if min > max {
                return Err("WebAssembly limits minimum exceeds maximum".to_string());
            }
            Ok(Limits {
                min,
                max: Some(max),
            })
        }
        other => Err(format!("invalid WebAssembly limits flag 0x{other:02x}")),
    }
}

fn parse_table_type(reader: &mut Reader<'_>) -> Result<TableType, String> {
    let elem_type = read_ref_type(reader)?;
    let limits = parse_limits(reader)?;
    Ok(TableType { elem_type, limits })
}

fn parse_memory_type(reader: &mut Reader<'_>) -> Result<MemoryType, String> {
    let flag = reader.read_u8()?;
    if flag == 0x02 {
        return Err("shared WebAssembly memory must declare a maximum".to_string());
    }
    // bit 1 of the flag marks a memory of the threads proposal as shared
    let shared = flag == 0x03;
    let limits = parse_flagged_limits(reader, if shared { 0x01 } else { flag })?;
    if limits.min > SPEC_MAX_MEMORY_PAGES
        || limits.max.is_some_and(|max| max > SPEC_MAX_MEMORY_PAGES)
    {
        return Err("WebAssembly memory limits exceed 65536 pages".to_string());
    }
    Ok(MemoryType { limits, shared })
}

fn parse_global_type(reader: &mut Reader<'_>) -> Result<GlobalType, String> {
    let value_type = read_value_type(reader)?;
    let mutable = match reader.read_u8()? {
        0x00 => false,
        0x01 => true,
        other => {
            return Err(format!(
                "invalid WebAssembly global mutability 0x{other:02x}"
            ));
        }
    };
    Ok(GlobalType {
        value_type,
        mutable,
    })
}

fn parse_type_section(reader: &mut Reader<'_>, types: &mut Vec<FuncType>) -> Result<(), String> {
    let count = reader.read_vector_length()?;
    types.reserve(count as usize);
    for _ in 0..count {
        if reader.read_u8()? != 0x60 {
            return Err("WebAssembly type is not a function type".to_string());
        }
        let params = read_value_types(reader)?;
        let results = read_value_types(reader)?;
        types.push(FuncType {
            params: params.into(),
            results: results.into(),
        });
    }
    Ok(())
}

fn parse_import_section(
    reader: &mut Reader<'_>,
    imports: &mut Vec<ParsedImport>,
) -> Result<(), String> {
    let count = reader.read_vector_length()?;
    imports.reserve(count as usize);
    for _ in 0..count {
        let module = reader.read_name()?;
        let name = reader.read_name()?;
        let desc = match reader.read_u8()? {
            0x00 => ImportDesc::Function(reader.read_u32()?),
            0x01 => ImportDesc::Table(parse_table_type(reader)?),
            0x02 => ImportDesc::Memory(parse_memory_type(reader)?),
            0x03 => ImportDesc::Global(parse_global_type(reader)?),
            other => return Err(format!("invalid WebAssembly import kind 0x{other:02x}")),
        };
        imports.push(ParsedImport { module, name, desc });
    }
    Ok(())
}

fn parse_function_section(
    reader: &mut Reader<'_>,
    function_types: &mut Vec<u32>,
) -> Result<(), String> {
    let count = reader.read_vector_length()?;
    if count as usize > MAX_WASM_FUNCTIONS {
        return Err("WebAssembly module has too many functions".to_string());
    }
    function_types.reserve(count as usize);
    for _ in 0..count {
        function_types.push(reader.read_u32()?);
    }
    Ok(())
}

fn parse_table_section(reader: &mut Reader<'_>, tables: &mut Vec<TableType>) -> Result<(), String> {
    let count = reader.read_vector_length()?;
    if count as usize > MAX_WASM_TABLES {
        return Err("WebAssembly module has too many tables".to_string());
    }
    for _ in 0..count {
        tables.push(parse_table_type(reader)?);
    }
    Ok(())
}

fn parse_memory_section(
    reader: &mut Reader<'_>,
    memories: &mut Vec<MemoryType>,
) -> Result<(), String> {
    let count = reader.read_vector_length()?;
    if count > 1 {
        return Err("WebAssembly 1.0 allows at most one memory".to_string());
    }
    for _ in 0..count {
        memories.push(parse_memory_type(reader)?);
    }
    Ok(())
}

fn parse_global_section(
    reader: &mut Reader<'_>,
    globals: &mut Vec<ParsedGlobal>,
) -> Result<(), String> {
    let count = reader.read_vector_length()?;
    globals.reserve(count as usize);
    for _ in 0..count {
        let ty = parse_global_type(reader)?;
        let init = parse_const_expr(reader)?;
        globals.push(ParsedGlobal { ty, init });
    }
    Ok(())
}

fn parse_export_section(
    reader: &mut Reader<'_>,
    exports: &mut BTreeMap<Arc<str>, ExportKind>,
    order: &mut Vec<Export>,
) -> Result<(), String> {
    let count = reader.read_vector_length()?;
    for _ in 0..count {
        let name = reader.read_name()?;
        let kind = match reader.read_u8()? {
            0x00 => ExportKind::Function(reader.read_u32()?),
            0x01 => ExportKind::Table(reader.read_u32()?),
            0x02 => ExportKind::Memory(reader.read_u32()?),
            0x03 => ExportKind::Global(reader.read_u32()?),
            other => return Err(format!("invalid WebAssembly export kind 0x{other:02x}")),
        };
        let name: Arc<str> = name.into();
        if exports.insert(name.clone(), kind).is_some() {
            return Err(format!("WebAssembly export {name} is duplicated"));
        }
        order.push(Export { name, kind });
    }
    Ok(())
}

fn parse_element_section(
    reader: &mut Reader<'_>,
    elems: &mut Vec<ParsedElem>,
) -> Result<(), String> {
    let count = reader.read_vector_length()?;
    elems.reserve(count as usize);
    let mut remaining = MAX_MODULE_ELEMENTS;
    for _ in 0..count {
        let flags = reader.read_u32()?;
        let (mode, elem_type, uses_exprs) = match flags {
            0 => (
                ElemMode::Active {
                    table_index: 0,
                    offset: parse_const_expr(reader)?,
                },
                ValueType::FuncRef,
                false,
            ),
            1 => {
                let elemkind = reader.read_u8()?;
                if elemkind != 0x00 {
                    return Err(format!(
                        "unsupported WebAssembly element kind 0x{elemkind:02x}"
                    ));
                }
                (ElemMode::Passive, ValueType::FuncRef, false)
            }
            2 => {
                let table_index = reader.read_u32()?;
                let offset = parse_const_expr(reader)?;
                let elemkind = reader.read_u8()?;
                if elemkind != 0x00 {
                    return Err(format!(
                        "unsupported WebAssembly element kind 0x{elemkind:02x}"
                    ));
                }
                (
                    ElemMode::Active {
                        table_index,
                        offset,
                    },
                    ValueType::FuncRef,
                    false,
                )
            }
            3 => {
                let elemkind = reader.read_u8()?;
                if elemkind != 0x00 {
                    return Err(format!(
                        "unsupported WebAssembly element kind 0x{elemkind:02x}"
                    ));
                }
                (ElemMode::Declarative, ValueType::FuncRef, false)
            }
            4 => (
                ElemMode::Active {
                    table_index: 0,
                    offset: parse_const_expr(reader)?,
                },
                ValueType::FuncRef,
                true,
            ),
            5 => {
                let reftype = read_ref_type(reader)?;
                (ElemMode::Passive, reftype, true)
            }
            6 => {
                let table_index = reader.read_u32()?;
                let offset = parse_const_expr(reader)?;
                let reftype = read_ref_type(reader)?;
                (
                    ElemMode::Active {
                        table_index,
                        offset,
                    },
                    reftype,
                    true,
                )
            }
            7 => {
                let reftype = read_ref_type(reader)?;
                (ElemMode::Declarative, reftype, true)
            }
            other => {
                return Err(format!(
                    "unsupported WebAssembly element segment flags {other}"
                ));
            }
        };
        let item_count = reader.read_vector_length()?;
        remaining = remaining
            .checked_sub(item_count as usize)
            .ok_or_else(|| "WebAssembly module has too many element initializers".to_string())?;
        let mut init = Vec::with_capacity(item_count as usize);
        if uses_exprs {
            for _ in 0..item_count {
                init.push(parse_const_expr(reader)?);
            }
        } else {
            for _ in 0..item_count {
                init.push(ConstExpr::RefFunc(reader.read_u32()?));
            }
        }
        elems.push(ParsedElem {
            elem_type,
            mode,
            init,
        });
    }
    Ok(())
}

fn parse_code_section(reader: &mut Reader<'_>, bodies: &mut Vec<RawBody>) -> Result<(), String> {
    let count = reader.read_vector_length()?;
    if count as usize > MAX_WASM_FUNCTIONS {
        return Err("WebAssembly module has too many functions".to_string());
    }
    bodies.reserve(count as usize);
    let mut remaining = MAX_MODULE_LOCALS;
    for _ in 0..count {
        let body_size = reader.read_u32()? as usize;
        if body_size > MAX_FUNCTION_BYTES {
            return Err("WebAssembly function body is too large".to_string());
        }
        let mut body = reader.take(body_size)?;
        let declaration_count = body.read_vector_length()?;
        let mut locals = Vec::new();
        for _ in 0..declaration_count {
            let count = body.read_u32()? as usize;
            let value_type = read_value_type(&mut body)?;
            if locals.len().saturating_add(count) > MAX_WASM_LOCALS {
                return Err("WebAssembly function has too many locals".to_string());
            }
            remaining = remaining
                .checked_sub(count)
                .ok_or_else(|| "WebAssembly module has too many locals".to_string())?;
            locals.extend(std::iter::repeat_n(value_type, count));
        }
        let code = body.remaining().to_vec();
        if code.last() != Some(&0x0b) {
            return Err("WebAssembly function body is missing its end instruction".to_string());
        }
        bodies.push(RawBody { locals, code });
    }
    Ok(())
}

fn parse_data_section(
    reader: &mut Reader<'_>,
    segments: &mut Vec<ParsedData>,
) -> Result<(), String> {
    let count = reader.read_vector_length()?;
    segments.reserve(count as usize);
    for _ in 0..count {
        let flags = reader.read_u32()?;
        let mode = match flags {
            0 => DataMode::Active {
                mem_index: 0,
                offset: parse_const_expr(reader)?,
            },
            1 => DataMode::Passive,
            2 => {
                let mem_index = reader.read_u32()?;
                let offset = parse_const_expr(reader)?;
                DataMode::Active { mem_index, offset }
            }
            other => {
                return Err(format!(
                    "unsupported WebAssembly data segment flags {other}"
                ));
            }
        };
        let len = reader.read_u32()? as usize;
        let bytes = reader.take(len)?.remaining().to_vec();
        segments.push(ParsedData { mode, bytes });
    }
    Ok(())
}

fn read_value_types(reader: &mut Reader<'_>) -> Result<Vec<ValueType>, String> {
    let count = reader.read_vector_length()?;
    if count > MAX_WASM_ARITY {
        return Err("WebAssembly function has too many parameters or results".to_string());
    }
    (0..count).map(|_| read_value_type(reader)).collect()
}

fn read_ref_type(reader: &mut Reader<'_>) -> Result<ValueType, String> {
    match reader.read_u8()? {
        0x70 => Ok(ValueType::FuncRef),
        0x6f => Ok(ValueType::ExternRef),
        other => Err(format!(
            "unsupported WebAssembly reference type 0x{other:02x}"
        )),
    }
}

fn read_value_type(reader: &mut Reader<'_>) -> Result<ValueType, String> {
    read_value_type_ref(reader).copied()
}

fn read_value_type_ref(reader: &mut Reader<'_>) -> Result<&'static ValueType, String> {
    match reader.read_u8()? {
        0x7f => Ok(&ValueType::I32),
        0x7e => Ok(&ValueType::I64),
        0x7d => Ok(&ValueType::F32),
        0x7c => Ok(&ValueType::F64),
        0x7b => Ok(&ValueType::V128),
        0x70 => Ok(&ValueType::FuncRef),
        0x6f => Ok(&ValueType::ExternRef),
        other => Err(format!("unsupported WebAssembly value type 0x{other:02x}")),
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
    offset: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, offset: 0 }
    }

    fn is_empty(&self) -> bool {
        self.offset == self.bytes.len()
    }

    fn remaining(&self) -> &[u8] {
        &self.bytes[self.offset..]
    }

    fn peek_u8(&self) -> Result<u8, String> {
        self.bytes
            .get(self.offset)
            .copied()
            .ok_or_else(|| "WebAssembly binary ended unexpectedly".to_string())
    }

    fn read_u8(&mut self) -> Result<u8, String> {
        let byte = self.peek_u8()?;
        self.offset += 1;
        Ok(byte)
    }

    fn read_bytes<const N: usize>(&mut self) -> Result<[u8; N], String> {
        let bytes = self.take(N)?;
        bytes
            .remaining()
            .try_into()
            .map_err(|_| "WebAssembly binary ended unexpectedly".to_string())
    }

    fn take(&mut self, length: usize) -> Result<Reader<'a>, String> {
        let end = self
            .offset
            .checked_add(length)
            .ok_or_else(|| "WebAssembly section length overflowed".to_string())?;
        let bytes = self
            .bytes
            .get(self.offset..end)
            .ok_or_else(|| "WebAssembly section exceeds the module".to_string())?;
        self.offset = end;
        Ok(Reader::new(bytes))
    }

    fn read_u32(&mut self) -> Result<u32, String> {
        let mut value = 0u32;
        for shift in (0..35).step_by(7) {
            let byte = self.read_u8()?;
            let bits = u32::from(byte & 0x7f);
            if shift == 28 && bits > 0x0f {
                return Err("WebAssembly unsigned integer is too large".to_string());
            }
            value |= bits << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
        }
        Err("WebAssembly unsigned integer is too long".to_string())
    }

    fn read_i32(&mut self) -> Result<i32, String> {
        let mut value = 0u32;
        for shift in (0..35).step_by(7) {
            let byte = self.read_u8()?;
            let payload = u32::from(byte & 0x7f);
            if shift == 28 {
                let sign_bit = byte & 0x40 != 0;
                if (!sign_bit && payload > 0x07) || (sign_bit && payload < 0x78) {
                    return Err("WebAssembly signed integer is too large".to_string());
                }
            }
            value |= payload << shift;
            if byte & 0x80 == 0 {
                if shift < 28 && byte & 0x40 != 0 {
                    value |= (!0u32) << (shift + 7);
                }
                return Ok(value as i32);
            }
        }
        Err("WebAssembly signed integer is too long".to_string())
    }

    fn read_i64(&mut self) -> Result<i64, String> {
        let mut value = 0u64;
        for shift in (0..70).step_by(7) {
            let byte = self.read_u8()?;
            let payload = u64::from(byte & 0x7f);
            if shift == 63 {
                // tenth byte supplies bit 63 (sign bit) only; unused upper bits must sign-extend it
                if payload != 0x00 && payload != 0x7f {
                    return Err("WebAssembly signed i64 is too large".to_string());
                }
            }
            value |= payload << shift;
            if byte & 0x80 == 0 {
                if shift < 63 && byte & 0x40 != 0 {
                    value |= (!0u64) << (shift + 7);
                }
                return Ok(value as i64);
            }
        }
        Err("WebAssembly signed i64 is too long".to_string())
    }

    // signed 33-bit leb128 used for multi-value block type indices
    fn read_s33(&mut self) -> Result<i64, String> {
        let mut value = 0u64;
        for shift in (0..35).step_by(7) {
            let byte = self.read_u8()?;
            let payload = u64::from(byte & 0x7f);
            if shift == 28 {
                let sign_bit = byte & 0x40 != 0;
                if (!sign_bit && payload > 0x0f) || (sign_bit && payload < 0x70) {
                    return Err("WebAssembly s33 block type is too large".to_string());
                }
            }
            value |= payload << shift;
            if byte & 0x80 == 0 {
                if shift < 28 && byte & 0x40 != 0 {
                    value |= (!0u64) << (shift + 7);
                } else if shift == 28 && byte & 0x40 != 0 {
                    value |= (!0u64) << 33;
                }
                return Ok(value as i64);
            }
        }
        Err("WebAssembly s33 block type is too long".to_string())
    }

    fn read_vector_length(&mut self) -> Result<u32, String> {
        let length = self.read_u32()?;
        if length > MAX_WASM_VECTOR {
            return Err("WebAssembly vector is too large".to_string());
        }
        Ok(length)
    }

    fn read_name(&mut self) -> Result<String, String> {
        let length = usize::try_from(self.read_u32()?)
            .map_err(|_| "WebAssembly name is too long".to_string())?;
        let bytes = self.take(length)?.remaining().to_vec();
        String::from_utf8(bytes).map_err(|_| "WebAssembly name is not UTF-8".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leb_u32(mut v: u32, out: &mut Vec<u8>) {
        loop {
            let mut b = (v & 0x7f) as u8;
            v >>= 7;
            if v != 0 {
                b |= 0x80;
            }
            out.push(b);
            if v == 0 {
                break;
            }
        }
    }

    fn leb_i32(mut v: i32, out: &mut Vec<u8>) {
        loop {
            let b = (v & 0x7f) as u8;
            v >>= 7;
            let done = (v == 0 && b & 0x40 == 0) || (v == -1 && b & 0x40 != 0);
            out.push(if done { b } else { b | 0x80 });
            if done {
                break;
            }
        }
    }

    fn leb_i64(mut v: i64, out: &mut Vec<u8>) {
        loop {
            let b = (v & 0x7f) as u8;
            v >>= 7;
            let done = (v == 0 && b & 0x40 == 0) || (v == -1 && b & 0x40 != 0);
            out.push(if done { b } else { b | 0x80 });
            if done {
                break;
            }
        }
    }

    fn section(id: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![id];
        leb_u32(payload.len() as u32, &mut out);
        out.extend_from_slice(payload);
        out
    }

    fn vec_bytes(items: &[Vec<u8>]) -> Vec<u8> {
        let mut out = Vec::new();
        leb_u32(items.len() as u32, &mut out);
        for item in items {
            out.extend_from_slice(item);
        }
        out
    }

    fn func_type(params: &[u8], results: &[u8]) -> Vec<u8> {
        let mut out = vec![0x60];
        leb_u32(params.len() as u32, &mut out);
        out.extend_from_slice(params);
        leb_u32(results.len() as u32, &mut out);
        out.extend_from_slice(results);
        out
    }

    fn name_bytes(name: &str) -> Vec<u8> {
        let mut out = Vec::new();
        leb_u32(name.len() as u32, &mut out);
        out.extend_from_slice(name.as_bytes());
        out
    }

    fn export_entry(name: &str, kind: u8, idx: u32) -> Vec<u8> {
        let mut out = name_bytes(name);
        out.push(kind);
        leb_u32(idx, &mut out);
        out
    }

    fn body_bytes(locals: &[(u32, u8)], code: &[u8]) -> Vec<u8> {
        let mut inner = Vec::new();
        leb_u32(locals.len() as u32, &mut inner);
        for &(count, ty) in locals {
            leb_u32(count, &mut inner);
            inner.push(ty);
        }
        inner.extend_from_slice(code);
        inner.push(0x0b);
        let mut out = Vec::new();
        leb_u32(inner.len() as u32, &mut out);
        out.extend_from_slice(&inner);
        out
    }

    fn assemble(sections: &[Vec<u8>]) -> Vec<u8> {
        let mut out = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
        for s in sections {
            out.extend_from_slice(s);
        }
        out
    }

    const ADD_MODULE: &[u8] = &[
        0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00, 0x01, 0x07, 0x01, 0x60, 0x02, 0x7f, 0x7f,
        0x01, 0x7f, 0x03, 0x02, 0x01, 0x00, 0x07, 0x07, 0x01, 0x03, 0x61, 0x64, 0x64, 0x00, 0x00,
        0x0a, 0x09, 0x01, 0x07, 0x00, 0x20, 0x00, 0x20, 0x01, 0x6a, 0x0b,
    ];

    #[test]
    fn compiled_code_is_shared_but_start_globals_and_memory_belong_to_each_instance() {
        let start = body_bytes(&[], &[0x23, 0, 0x41, 1, 0x6a, 0x24, 0]);
        let bytes = assemble(&[
            section(0, &[1, b'n', 3]),
            section(1, &vec_bytes(&[func_type(&[], &[])])),
            section(3, &[1, 0]),
            section(5, &[1, 0, 1]),
            section(6, &[1, 0x7f, 1, 0x41, 7, 0x0b]),
            section(
                7,
                &vec_bytes(&[export_entry("z", 3, 0), export_entry("a", 0, 0)]),
            ),
            section(8, &[0]),
            section(10, &vec_bytes(&[start])),
            section(0, &[1, b'n', 4]),
        ]);
        let compiled = CompiledModule::compile(&bytes).unwrap();
        assert_eq!(compiled.exports()[0].name.as_ref(), "z");
        assert_eq!(
            compiled.custom_sections(),
            &[("n".into(), vec![3]), ("n".into(), vec![4])]
        );
        let first = compiled.instantiate(&Imports::default()).unwrap();
        assert!(Arc::ptr_eq(&compiled, &first.inner.compiled));
        first.call("a", &[]).unwrap();
        first.write_memory(0, 0, &[55]).unwrap();
        std::thread::spawn(move || {
            let other = compiled.instantiate(&Imports::default()).unwrap();
            assert!(Arc::ptr_eq(&compiled, &other.inner.compiled));
            assert_eq!(other.get_global("z").unwrap(), Val::I32(8));
            assert_eq!(other.read_memory(0, 0, 1).unwrap(), [0]);
        })
        .join()
        .unwrap();
        assert_eq!(first.get_global("z").unwrap(), Val::I32(9));
        assert_eq!(first.read_memory(0, 0, 1).unwrap(), [55]);
    }

    #[test]
    fn validation_keeps_large_memory_declarations_without_allocating_them() {
        let huge = assemble(&[section(5, &[1, 0, 0x80, 0x80, 4])]);
        let compiled = CompiledModule::compile(&huge).unwrap();
        assert!(compiled.held_bytes() < PAGE_SIZE);
        assert!(compiled.instantiate(&Imports::default()).is_err());
        let invalid = assemble(&[section(5, &[1, 0, 0x81, 0x80, 4])]);
        assert!(CompiledModule::compile(&invalid).is_err());
        if usize::BITS >= 64 {
            assert_eq!(
                Memory::initial_bytes(Limits {
                    min: 8192,
                    max: None
                })
                .unwrap(),
                512 << 20
            );
        }
    }

    #[test]
    fn many_small_functions_fit_but_compact_declarations_cannot_expand_without_limit() {
        let make = |count, body| {
            assemble(&[
                section(1, &vec_bytes(&[func_type(&[], &[])])),
                section(3, &vec_bytes(&vec![vec![0]; count])),
                section(10, &vec_bytes(&vec![body; count])),
            ])
        };
        let many = make(12_070, body_bytes(&[], &[]));
        let code = CompiledModule::compile(&many).unwrap();
        assert_eq!(code.validated.defined_functions.len(), 12_070);
        let full = make(
            MAX_MODULE_LOCALS / MAX_WASM_LOCALS + 1,
            body_bytes(&[(MAX_WASM_LOCALS as u32, 0x7f)], &[]),
        );
        assert!(
            CompiledModule::compile(&full)
                .unwrap_err()
                .contains("too many locals")
        );
    }

    #[test]
    fn allocation_limits_follow_the_last_owner_and_reject_overflow() {
        static LIMIT: Budget = Budget::new(1024);
        let mut first = LIMIT.reservation();
        assert!(first.grow(900));
        let kept = Arc::new(first);
        let worker = kept.clone();
        drop(kept);
        let mut next = LIMIT.reservation();
        assert!(!next.grow(125));
        assert!(!next.grow(usize::MAX));
        assert!(next.grow(124));
        assert!(!next.grow(1));
        drop(worker);
        assert!(next.grow(900));
        next.release(200);
        assert!(next.grow(200));
    }

    #[test]
    fn block_types_and_cloned_signatures_share_their_values() {
        let types = [FuncType {
            params: vec![ValueType::I32; 1000].into(),
            results: vec![ValueType::I64; 1000].into(),
        }];
        let (params, results) = read_block_type(&mut Reader::new(&[0]), &types).unwrap();
        let entry = types[0].clone();
        assert!(std::ptr::eq(params, entry.params.as_ref()));
        assert!(std::ptr::eq(results, entry.results.as_ref()));
    }

    #[test]
    fn signatures_locals_and_function_bodies_obey_the_web_limits() {
        let types = |params, results| {
            section(
                1,
                &vec_bytes(&[func_type(&vec![0x7f; params], &vec![0x7f; results])]),
            )
        };
        let compile =
            |params, results| CompiledModule::compile(&assemble(&[types(params, results)]));
        compile(1000, 1000).unwrap();
        assert!(compile(1001, 0).is_err());
        assert!(compile(0, 1001).is_err());
        let locals = |count| {
            assemble(&[
                types(1, 0),
                section(3, &[1, 0]),
                section(10, &vec_bytes(&[body_bytes(&[(count, 0x7f)], &[])])),
            ])
        };
        CompiledModule::compile(&locals(49_999)).unwrap();
        assert!(CompiledModule::compile(&locals(50_000)).is_err());

        let mut code = vec![1];
        leb_u32(7_654_322, &mut code);
        let err = CompiledModule::compile(&assemble(&[section(10, &code)])).unwrap_err();
        assert!(err.contains("function body is too large"));
    }

    #[test]
    fn table_growth_reserves_space_only_for_successful_allocations() {
        let mut table = Table::new(Limits {
            min: 2,
            max: Some(4),
        })
        .unwrap();
        assert_eq!(table.reservation.bytes(), 2 * size_of::<Val>());
        assert_eq!(table.grow(3, Val::FuncRef(None)), -1);
        assert_eq!(table.reservation.bytes(), 2 * size_of::<Val>());
        assert_eq!(table.grow(2, Val::FuncRef(None)), 2);
        assert_eq!(table.reservation.bytes(), 4 * size_of::<Val>());
    }

    #[test]
    fn parses_and_invokes_an_i32_export() {
        let module = Module::instantiate(ADD_MODULE).expect("module should parse");
        assert_eq!(
            module.exported_functions().collect::<Vec<_>>(),
            vec![("add", 0)]
        );
        assert_eq!(
            module.invoke(0, &[2, 3]).expect("function should run"),
            Some(5)
        );
    }

    #[test]
    fn rejects_missing_imports_and_stack_leftovers_at_validation() {
        let missing_import = assemble(&[
            section(1, &vec_bytes(&[func_type(&[], &[])])),
            section(
                2,
                &vec_bytes(&[{
                    let mut imp = name_bytes("env");
                    imp.extend_from_slice(&name_bytes("f"));
                    imp.push(0x00);
                    imp.push(0x00);
                    imp
                }]),
            ),
        ]);
        let err = Module::instantiate(&missing_import)
            .err()
            .expect("missing import must fail");
        assert!(err.contains("missing WebAssembly import env.f"), "{err}");

        let leftover = assemble(&[
            section(1, &vec_bytes(&[func_type(&[], &[])])),
            section(3, &vec_bytes(&[vec![0]])),
            section(10, &vec_bytes(&[body_bytes(&[], &[0x41, 0x01])])),
        ]);
        let err = Module::instantiate(&leftover)
            .err()
            .expect("leftover stack values must fail validation");
        assert!(err.contains("left values on the stack"), "{err}");
    }

    #[test]
    fn executes_numeric_types_sign_extension_and_saturating_truncation() {
        // f0: (i64, i64) -> i64: (rotl(a, 5) ^ b) + popcnt(a) + rem_s(i64::min, -1)
        let mut f0 = vec![
            0x20, 0x00, 0x42, 0x05, 0x89, // i64.rotl(a, 5)
            0x20, 0x01, 0x85, // i64.xor
            0x20, 0x00, 0x7b, // i64.popcnt
            0x7c, // i64.add
            0x42, // i64.const min
        ];
        leb_i64(i64::MIN, &mut f0);
        f0.extend_from_slice(&[0x42, 0x7f, 0x81, 0x7c]); // rem_s(min, -1) == 0, add

        // f1: (f64, f64) -> f64: nearest(a) + min(a, b) + copysign(2.0, b)
        let mut f1 = vec![
            0x20, 0x00, 0x9e, // f64.nearest
            0x20, 0x00, 0x20, 0x01, 0xa4, // f64.min
            0xa0, // f64.add
            0x44,
        ];
        f1.extend_from_slice(&2.0_f64.to_le_bytes());
        f1.extend_from_slice(&[0x20, 0x01, 0xa6, 0xa0]); // copysign, add

        // f2: (i32) -> (i32, i32): (extend8_s(x), extend16_s(x)) multi-value
        let f2 = vec![0x20, 0x00, 0xc0, 0x20, 0x00, 0xc1];

        // f3: (f32, f64) -> (i32, i64): (i32.trunc_sat_f32_s, i64.trunc_sat_f64_u)
        let f3 = vec![0x20, 0x00, 0xfc, 0x00, 0x20, 0x01, 0xfc, 0x07];

        // f4: (f64) -> i32: trapping i32.trunc_f64_s
        let f4 = vec![0x20, 0x00, 0xaa];

        let bytes = assemble(&[
            section(
                1,
                &vec_bytes(&[
                    func_type(&[0x7e, 0x7e], &[0x7e]),
                    func_type(&[0x7c, 0x7c], &[0x7c]),
                    func_type(&[0x7f], &[0x7f, 0x7f]),
                    func_type(&[0x7d, 0x7c], &[0x7f, 0x7e]),
                    func_type(&[0x7c], &[0x7f]),
                ]),
            ),
            section(
                3,
                &vec_bytes(&[vec![0], vec![1], vec![2], vec![3], vec![4]]),
            ),
            section(
                7,
                &vec_bytes(&[
                    export_entry("i64_ops", 0, 0),
                    export_entry("f64_ops", 0, 1),
                    export_entry("sext", 0, 2),
                    export_entry("trunc_sat", 0, 3),
                    export_entry("trunc_trap", 0, 4),
                ]),
            ),
            section(
                10,
                &vec_bytes(&[
                    body_bytes(&[], &f0),
                    body_bytes(&[], &f1),
                    body_bytes(&[], &f2),
                    body_bytes(&[], &f3),
                    body_bytes(&[], &f4),
                ]),
            ),
        ]);

        let m = Module::instantiate(&bytes).expect("numeric module should instantiate");
        let a = 0x1234_5678_9abc_def0_u64 as i64;
        let b = 0x0f0f_0f0f_0f0f_0f0f_i64;
        let expected_i64 = (a.rotate_left(5) ^ b).wrapping_add(i64::from(a.count_ones()));
        assert_eq!(
            m.call("i64_ops", &[Val::I64(a), Val::I64(b)]).unwrap(),
            vec![Val::I64(expected_i64)]
        );

        // nearest(2.5) == 2.0 (round-to-even), min(2.5, -1.0) == -1.0, copysign(2.0, -1.0) == -2.0
        assert_eq!(
            m.call("f64_ops", &[Val::F64(2.5), Val::F64(-1.0)]).unwrap(),
            vec![Val::F64(-1.0)]
        );
        // nan propagation in wasm f64.min
        let nan_out = m
            .call("f64_ops", &[Val::F64(2.5), Val::F64(f64::NAN)])
            .unwrap();
        assert!(matches!(nan_out[0], Val::F64(v) if v.is_nan()));

        // sign extension multi-value return
        assert_eq!(
            m.call("sext", &[Val::I32(0x0000_80ff)]).unwrap(),
            vec![Val::I32(-1), Val::I32(-32513)]
        );

        // saturating trunc handles nan and out-of-range without trapping
        assert_eq!(
            m.call("trunc_sat", &[Val::F32(f32::NAN), Val::F64(1e30)])
                .unwrap(),
            vec![Val::I32(0), Val::I64(u64::MAX as i64)]
        );
        assert_eq!(
            m.call("trunc_sat", &[Val::F32(-1e20), Val::F64(-5.0)])
                .unwrap(),
            vec![Val::I32(i32::MIN), Val::I64(0)]
        );

        // trapping trunc traps on nan and 2^31
        assert!(m.call("trunc_trap", &[Val::F64(f64::NAN)]).is_err());
        assert!(m.call("trunc_trap", &[Val::F64(2_147_483_648.0)]).is_err());
        assert_eq!(
            m.call("trunc_trap", &[Val::F64(-2_147_483_648.0)]).unwrap(),
            vec![Val::I32(i32::MIN)]
        );
    }

    #[test]
    fn branches_discard_only_their_own_stack_values_and_preserve_join_points() {
        let bytes = memory_module(
            &[0, 1],
            false,
            &[
                // each table entry keeps the same result at a different stack height
                (
                    "table",
                    &[I32],
                    &[I32],
                    vec![
                        0x02, I32, 0x41, 5, 0x02, I32, 0x41, 7, 0x41, 11, 0x20, 0, 0x0e, 1, 0, 1,
                        0x0b, 0x6a, 0x0b,
                    ],
                ),
                (
                    "caller",
                    &[I32],
                    &[I32],
                    vec![0x41, 23, 0x20, 0, 0x10, 0, 0x6a],
                ),
                (
                    "select",
                    &[I32],
                    &[I32],
                    vec![
                        0x02, I32, 0x41, 3, 0x20, 0, 0x0d, 0, 0x1a, 0x41, 9, 0x0b, 0x41, 1, 0x6a,
                    ],
                ),
                (
                    "set",
                    &[I32],
                    &[I32],
                    vec![
                        0x02, I32, 0x41, 3, 0x20, 0, 0x0d, 0, 0x41, 1, 0x6a, 0x0b, 0x21, 0, 0x20, 0,
                    ],
                ),
                (
                    "ret",
                    &[I32],
                    &[I32],
                    vec![0x41, 8, 0x02, 0x40, 0x41, 3, 0x20, 0, 0x0f, 0x0b],
                ),
            ],
        );
        let m = Module::instantiate(&bytes).unwrap();
        for n in [0, 1, -1, 32] {
            for (name, value) in [
                ("table", if n == 0 { 16 } else { 11 }),
                ("caller", if n == 0 { 39 } else { 34 }),
                ("select", if n == 0 { 10 } else { 4 }),
                ("set", if n == 0 { 4 } else { 3 }),
                ("ret", n),
            ] {
                assert_eq!(
                    m.call(name, &[Val::I32(n)]).unwrap(),
                    vec![Val::I32(value)],
                    "{name}({n})"
                );
            }
        }
    }

    #[test]
    fn executes_multi_value_control_flow_loops_and_br_table() {
        // type 0: (i32) -> (i32, i32) (loop and function signature: compute (sum 1..=n, fact(n)))
        // type 1: (i32, i32, i32) -> (i32, i32) (multi-value loop params: (i, sum, fact))
        // loop iterates while i > 0, branching back with (i-1, sum+i, fact*i)
        let loop_body = vec![
            0x20, 0x00, // local.get n -> i
            0x41, 0x00, // sum = 0
            0x41, 0x01, // fact = 1
            0x03, 0x01, // loop (type 1: (i32,i32,i32) -> (i32,i32))
            0x21, 0x03, // local.set fact
            0x21, 0x02, // local.set sum
            0x22, 0x01, // local.tee i
            0x45, // i == 0
            0x04, 0x02, // if (type 2: () -> (i32,i32))
            0x20, 0x02, // sum
            0x20, 0x03, // fact
            0x05, // else
            0x20, 0x01, 0x41, 0x01, 0x6b, // i - 1
            0x20, 0x02, 0x20, 0x01, 0x6a, // sum + i
            0x20, 0x03, 0x20, 0x01, 0x6c, // fact * i
            0x0c, 0x01, // br 1 (loop start with 3 params)
            0x0b, // end if
            0x0b, // end loop
        ];

        // br_table dispatch: 0 -> 10, 1 -> 20, default -> 30
        let switch_body = vec![
            0x02, 0x7f, // block -> i32 (depth 2 from inner)
            0x02, 0x40, // block (depth 1)
            0x02, 0x40, // block (depth 0)
            0x20, 0x00, // selector
            0x0e, 0x02, 0x00, 0x01, 0x01, // br_table [0, 1] default 1
            0x0b, // end depth 0 (case 0)
            0x41, 0x0a, // 10
            0x0c, 0x01, // br outer
            0x0b, // end depth 1 (case 1 / default)
            0x20, 0x00, 0x41, 0x01, 0x46, // selector == 1
            0x04, 0x7f, 0x41, 0x14, 0x05, 0x41, 0x1e, 0x0b, // 20 else 30
            0x0b, // end outer
        ];

        let bytes = assemble(&[
            section(
                1,
                &vec_bytes(&[
                    func_type(&[0x7f], &[0x7f, 0x7f]),
                    func_type(&[0x7f, 0x7f, 0x7f], &[0x7f, 0x7f]),
                    func_type(&[], &[0x7f, 0x7f]),
                    func_type(&[0x7f], &[0x7f]),
                ]),
            ),
            section(3, &vec_bytes(&[vec![0], vec![3]])),
            section(
                7,
                &vec_bytes(&[export_entry("sum_fact", 0, 0), export_entry("switch", 0, 1)]),
            ),
            section(
                10,
                &vec_bytes(&[
                    body_bytes(&[(3, 0x7f)], &loop_body),
                    body_bytes(&[], &switch_body),
                ]),
            ),
        ]);

        let m = Module::instantiate(&bytes).expect("control flow module should instantiate");
        assert_eq!(
            m.call("sum_fact", &[Val::I32(5)]).unwrap(),
            vec![Val::I32(15), Val::I32(120)]
        );
        assert_eq!(
            m.call("switch", &[Val::I32(0)]).unwrap(),
            vec![Val::I32(10)]
        );
        assert_eq!(
            m.call("switch", &[Val::I32(1)]).unwrap(),
            vec![Val::I32(20)]
        );
        assert_eq!(
            m.call("switch", &[Val::I32(99)]).unwrap(),
            vec![Val::I32(30)]
        );
    }

    #[test]
    fn executes_memory_bulk_ops_and_traps_on_overflowing_effective_address() {
        // active data at offset 0 and passive data in seg 1
        let mut active_seg = vec![0x00, 0x41, 0x00, 0x0b];
        leb_u32(2, &mut active_seg);
        active_seg.extend_from_slice(b"hi");

        let mut passive_seg = vec![0x01];
        leb_u32(4, &mut passive_seg);
        passive_seg.extend_from_slice(b"ABCD");

        // f0: bulk_ops() -> i32
        //   memory.init seg=1 dst=10 src=0 len=4
        //   memory.copy dst=12 src=10 len=4 overlapping
        //   memory.fill dst=20 val=0x5a len=3
        //   data.drop seg=1
        //   memory.grow(1) -> returns old size (1)
        let mut f0 = vec![
            0x41, 10, 0x41, 0, 0x41, 4, 0xfc, 0x08, 0x01, 0x00, // memory.init 1 0
            0x41, 12, 0x41, 10, 0x41, 4, 0xfc, 0x0a, 0x00, 0x00, // memory.copy 0 0
            0x41, 20, 0x41,
        ];
        leb_i32(0x5a, &mut f0);
        f0.extend_from_slice(&[
            0x41, 3, 0xfc, 0x0b, 0x00, // memory.fill 0
            0xfc, 0x09, 0x01, // data.drop 1
            0x41, 0x01, 0x40, 0x00, // memory.grow 1
        ]);
        // f1: init_dropped() -> tries memory.init(1, 0, 0, 1) after drop -> must trap
        let f1 = vec![0x41, 0, 0x41, 0, 0x41, 1, 0xfc, 0x08, 0x01, 0x00];
        // f2: load_offset(base) -> i32.load offset=16 where base = -1 must trap
        let f2 = vec![0x20, 0x00, 0x28, 0x02, 0x10];

        let bytes = assemble(&[
            section(
                1,
                &vec_bytes(&[
                    func_type(&[], &[0x7f]),
                    func_type(&[], &[]),
                    func_type(&[0x7f], &[0x7f]),
                ]),
            ),
            section(3, &vec_bytes(&[vec![0], vec![1], vec![2]])),
            // memory limits: min=1, max=2
            section(5, &vec_bytes(&[vec![0x01, 0x01, 0x02]])),
            section(
                7,
                &vec_bytes(&[
                    export_entry("bulk_ops", 0, 0),
                    export_entry("init_dropped", 0, 1),
                    export_entry("load_offset", 0, 2),
                    export_entry("mem", 2, 0),
                ]),
            ),
            // section 12 (datacount) must appear before section 10 (code)
            section(12, &[0x02]),
            section(
                10,
                &vec_bytes(&[
                    body_bytes(&[], &f0),
                    body_bytes(&[], &f1),
                    body_bytes(&[], &f2),
                ]),
            ),
            section(11, &vec_bytes(&[active_seg, passive_seg])),
        ]);

        let m = Module::instantiate(&bytes).expect("bulk memory module should instantiate");
        assert_eq!(m.read_memory(0, 0, 2).unwrap(), b"hi");
        assert_eq!(m.memory_size(0).unwrap(), 1);
        assert_eq!(m.call("bulk_ops", &[]).unwrap(), vec![Val::I32(1)]);
        assert_eq!(m.memory_size(0).unwrap(), 2);
        assert_eq!(m.read_memory(0, 10, 6).unwrap(), b"ABABCD");
        assert_eq!(m.read_memory(0, 20, 3).unwrap(), &[0x5a, 0x5a, 0x5a]);

        // memory.init after data.drop must trap
        assert!(m.call("init_dropped", &[]).is_err());
        // effective address 0xffff_ffff + 16 must trap, not wrap to 15
        assert!(m.call("load_offset", &[Val::I32(-1)]).is_err());
    }

    #[test]
    fn executes_imports_tables_call_indirect_globals_and_start() {
        // imported func 0: env.scale(i32) -> i32
        // imported global 0: env.base (immutable i32)
        // defined global 1: mutable i32 initialized from global.get 0
        // defined func 1: double(x) -> x * 2
        // defined func 2: start() -> global.set 1 (global.get 1 + 10)
        // defined func 3: dispatch(slot, x) -> call_indirect type 0 table 0 (x, slot) + scale(global.get 1)
        let mut imp_func = name_bytes("env");
        imp_func.extend_from_slice(&name_bytes("scale"));
        imp_func.extend_from_slice(&[0x00, 0x00]); // func type 0

        let mut imp_glob = name_bytes("env");
        imp_glob.extend_from_slice(&name_bytes("base"));
        imp_glob.extend_from_slice(&[0x03, 0x7f, 0x00]); // immutable i32

        // active elem seg 0 at offset 0: [func 1]
        let elem0 = vec![0x00, 0x41, 0x00, 0x0b, 0x01, 0x01];
        // passive elem seg 1: [func 0] (imported scale)
        let elem1 = vec![0x01, 0x00, 0x01, 0x00];

        // func 1 (double): local.get 0 * 2
        let f_double = vec![0x20, 0x00, 0x41, 0x02, 0x6c];
        // func 2 (start): global.set 1 (global.get 1 + 10); table.init elem=1 table=0 dst=1 src=0 len=1; elem.drop 1
        let f_start = vec![
            0x23, 0x01, 0x41, 0x0a, 0x6a, 0x24, 0x01, // global 1 += 10
            0x41, 0x01, 0x41, 0x00, 0x41, 0x01, 0xfc, 0x0c, 0x01, 0x00, // table.init 1 0
            0xfc, 0x0d, 0x01, // elem.drop 1
        ];
        // func 3 (dispatch(slot, x) -> i32): call_indirect(type=0, table=0)(x, slot) + global.get 1
        let f_dispatch = vec![
            0x20, 0x01, // arg x
            0x20, 0x00, // table slot
            0x11, 0x00, 0x00, // call_indirect type=0 table=0
            0x23, 0x01, // global.get 1
            0x6a, // add
        ];
        // func 4 (wrong_sig() -> i32): puts slot 2 into table via call_indirect mismatch test
        let f_wrong = vec![0x41, 0x07];

        // active elem seg 2 at offset 2: [func 4]
        let elem2 = vec![0x00, 0x41, 0x02, 0x0b, 0x01, 0x04];

        let bytes = assemble(&[
            section(
                1,
                &vec_bytes(&[
                    func_type(&[0x7f], &[0x7f]),       // type 0
                    func_type(&[], &[]),               // type 1 (start)
                    func_type(&[0x7f, 0x7f], &[0x7f]), // type 2 (dispatch)
                    func_type(&[], &[0x7f]),           // type 3 (wrong_sig)
                ]),
            ),
            section(2, &vec_bytes(&[imp_func, imp_glob])),
            section(3, &vec_bytes(&[vec![0], vec![1], vec![2], vec![3]])),
            // table 0: funcref, min=4, max=4
            section(4, &vec_bytes(&[vec![0x70, 0x01, 0x04, 0x04]])),
            // defined global 1: mutable i32 = global.get 0
            section(6, &vec_bytes(&[vec![0x7f, 0x01, 0x23, 0x00, 0x0b]])),
            section(
                7,
                &vec_bytes(&[
                    export_entry("dispatch", 0, 3),
                    export_entry("counter", 3, 1),
                    export_entry("tbl", 1, 0),
                ]),
            ),
            section(8, &[0x02]), // start = func 2
            section(9, &vec_bytes(&[elem0, elem1, elem2])),
            section(
                10,
                &vec_bytes(&[
                    body_bytes(&[], &f_double),
                    body_bytes(&[], &f_start),
                    body_bytes(&[], &f_dispatch),
                    body_bytes(&[], &f_wrong),
                ]),
            ),
        ]);

        let mut imports = Imports::default();
        imports.add_func(
            "env",
            "scale",
            vec![ValueType::I32],
            vec![ValueType::I32],
            |args| {
                let Val::I32(x) = args[0] else {
                    unreachable!();
                };
                Ok(vec![Val::I32(x * 10)])
            },
        );
        imports.add_global(
            "env",
            "base",
            Rc::new(RefCell::new(Global::new(Val::I32(5), false))),
        );

        let m = Module::instantiate_with_imports(&bytes, &imports)
            .expect("imports + tables + start module should instantiate");
        assert_eq!(m.table_size(0).unwrap(), 4);
        // start function incremented counter from base(5) to 15
        assert_eq!(m.get_global("counter").unwrap(), Val::I32(15));
        // slot 0 = double(4) = 8; + counter(15) = 23
        assert_eq!(
            m.call("dispatch", &[Val::I32(0), Val::I32(4)]).unwrap(),
            vec![Val::I32(23)]
        );
        // slot 1 = imported scale(4) = 40 (populated by table.init in start); + 15 = 55
        assert_eq!(
            m.call("dispatch", &[Val::I32(1), Val::I32(4)]).unwrap(),
            vec![Val::I32(55)]
        );
        // slot 2 has type () -> i32, mismatching (i32) -> i32
        assert!(m.call("dispatch", &[Val::I32(2), Val::I32(4)]).is_err());
        // slot 3 is uninitialized
        assert!(m.call("dispatch", &[Val::I32(3), Val::I32(4)]).is_err());
        // slot 99 is out of bounds
        assert!(m.call("dispatch", &[Val::I32(99), Val::I32(4)]).is_err());

        // mutable global export can be mutated from host
        m.set_global("counter", Val::I32(100)).unwrap();
        assert_eq!(m.get_global("counter").unwrap(), Val::I32(100));
    }

    #[test]
    fn enforces_recursion_limit_and_alignment_and_mutability_validation() {
        // infinite recursion must trap cleanly at the call depth limit
        let rec = assemble(&[
            section(1, &vec_bytes(&[func_type(&[], &[])])),
            section(3, &vec_bytes(&[vec![0]])),
            section(7, &vec_bytes(&[export_entry("boom", 0, 0)])),
            section(10, &vec_bytes(&[body_bytes(&[], &[0x10, 0x00])])),
        ]);
        let m = Module::instantiate(&rec).unwrap();
        assert!(
            m.call("boom", &[])
                .unwrap_err()
                .contains("call stack limit")
        );

        // i32.load with align=3 (8 bytes > natural 4) must fail validation
        let bad_align = assemble(&[
            section(1, &vec_bytes(&[func_type(&[], &[0x7f])])),
            section(3, &vec_bytes(&[vec![0]])),
            section(5, &vec_bytes(&[vec![0x00, 0x01]])),
            section(
                10,
                &vec_bytes(&[body_bytes(&[], &[0x41, 0x00, 0x28, 0x03, 0x00])]),
            ),
        ]);
        assert!(
            Module::instantiate(&bad_align)
                .err()
                .expect("excessive alignment must fail")
                .contains("alignment")
        );

        // global.set on immutable global must fail validation
        let bad_glob = assemble(&[
            section(1, &vec_bytes(&[func_type(&[], &[])])),
            section(3, &vec_bytes(&[vec![0]])),
            section(6, &vec_bytes(&[vec![0x7f, 0x00, 0x41, 0x01, 0x0b]])),
            section(
                10,
                &vec_bytes(&[body_bytes(&[], &[0x41, 0x02, 0x24, 0x00])]),
            ),
        ]);
        assert!(
            Module::instantiate(&bad_glob)
                .err()
                .expect("setting immutable global must fail")
                .contains("immutable")
        );
    }

    #[test]
    fn executes_narrow_memory_widths_select_reinterpret_and_table_copy() {
        // f0: store8/store16/load8_s/load8_u/load16_s/load16_u + i64.load32_s/u + typed select
        let mut f0 = vec![
            0x41, 0x00, // addr 0
            0x41, // i32.const -2
        ];
        leb_i32(-2, &mut f0);
        f0.extend_from_slice(&[
            0x3a, 0x00, 0x00, // i32.store8 offset=0 -> 0xfe
            0x41, 0x04, // addr 4
            0x41, // i32.const -300
        ]);
        leb_i32(-300, &mut f0);
        f0.extend_from_slice(&[
            0x3b, 0x01, 0x00, // i32.store16 offset=0
            0x41, 0x00, 0x2c, 0x00, 0x00, // i32.load8_s(0) == -2
            0x41, 0x00, 0x2d, 0x00, 0x00, // i32.load8_u(0) == 254
            0x41, 0x04, 0x2e, 0x01, 0x00, // i32.load16_s(4) == -300
            0x41, 0x04, 0x2f, 0x01, 0x00, // i32.load16_u(4) == 65236
            0x6a, 0x6a, 0x6a, // sum = -2 + 254 - 300 + 65236 = 65188
            // typed select: select(sum, 0, 1) -> sum
            0x41, 0x00, 0x41, 0x01, 0x1c, 0x01, 0x7f,
        ]);

        // f1: f32/f64 reinterpret & promote/demote roundtrip + polymorphic dead code after return
        let mut f1 = vec![0x43];
        f1.extend_from_slice(&(-3.25_f32).to_le_bytes());
        f1.extend_from_slice(&[
            0xbc, // i32.reinterpret_f32
            0xbe, // f32.reinterpret_i32
            0xbb, // f64.promote_f32
            0xbd, // i64.reinterpret_f64
            0xbf, // f64.reinterpret_i64
            0xb6, // f32.demote_f64
            0x0f, // return
            0x00, 0x6a, 0x1a, // unreachable polymorphic tail must validate cleanly
        ]);

        // f2 returns 77; f3 copies slot 0 to slot 2 via table.copy and calls slot 2
        let mut f2 = vec![0x41];
        leb_i32(77, &mut f2);
        let f3 = vec![
            0x41, 0x02, 0x41, 0x00, 0x41, 0x01, 0xfc, 0x0e, 0x00, 0x00, // table.copy 0 0
            0x41, 0x02, 0x11, 0x00, 0x00, // call_indirect type 0 table 0
        ];

        let elem0 = vec![0x00, 0x41, 0x00, 0x0b, 0x01, 0x02]; // table[0] = func 2

        let bytes = assemble(&[
            section(
                1,
                &vec_bytes(&[
                    func_type(&[], &[0x7f]), // type 0
                    func_type(&[], &[0x7d]), // type 1
                ]),
            ),
            section(3, &vec_bytes(&[vec![0], vec![1], vec![0], vec![0]])),
            section(4, &vec_bytes(&[vec![0x70, 0x00, 0x04]])),
            section(5, &vec_bytes(&[vec![0x00, 0x01]])),
            section(
                7,
                &vec_bytes(&[
                    export_entry("narrow", 0, 0),
                    export_entry("bits", 0, 1),
                    export_entry("copy_call", 0, 3),
                ]),
            ),
            section(9, &vec_bytes(&[elem0])),
            section(
                10,
                &vec_bytes(&[
                    body_bytes(&[], &f0),
                    body_bytes(&[], &f1),
                    body_bytes(&[], &f2),
                    body_bytes(&[], &f3),
                ]),
            ),
        ]);

        let m = Module::instantiate(&bytes).expect("module should instantiate");
        assert_eq!(m.call("narrow", &[]).unwrap(), vec![Val::I32(65188)]);
        assert_eq!(m.call("bits", &[]).unwrap(), vec![Val::F32(-3.25)]);
        assert_eq!(m.call("copy_call", &[]).unwrap(), vec![Val::I32(77)]);
        assert_eq!(m.export("narrow"), Some(ExportKind::Function(0)));
        m.write_memory(0, 64, b"wasm").unwrap();
        assert_eq!(m.read_memory(0, 64, 4).unwrap(), b"wasm");
    }

    #[test]
    fn links_imported_memory_and_table_and_checks_limits() {
        let mut imp_mem = name_bytes("env");
        imp_mem.extend_from_slice(&name_bytes("mem"));
        imp_mem.extend_from_slice(&[0x02, 0x01, 0x01, 0x04]); // mem min=1, max=4

        let mut imp_tbl = name_bytes("env");
        imp_tbl.extend_from_slice(&name_bytes("tbl"));
        imp_tbl.extend_from_slice(&[0x01, 0x70, 0x00, 0x02]); // funcref min=2

        // func 0: () -> i32 reads i32 from imported memory[0]
        let f0 = vec![0x41, 0x00, 0x28, 0x02, 0x00];
        // func 1: () -> i32 calls slot 1 via call_indirect on imported table
        let f1 = vec![0x41, 0x01, 0x11, 0x00, 0x00];
        let elem0 = vec![0x00, 0x41, 0x01, 0x0b, 0x01, 0x00]; // imported table[1] = func 0

        let bytes = assemble(&[
            section(1, &vec_bytes(&[func_type(&[], &[0x7f])])),
            section(2, &vec_bytes(&[imp_mem, imp_tbl])),
            section(3, &vec_bytes(&[vec![0], vec![0]])),
            section(
                7,
                &vec_bytes(&[
                    export_entry("run", 0, 1),
                    export_entry("mem", 2, 0),
                    export_entry("tbl", 1, 0),
                ]),
            ),
            section(9, &vec_bytes(&[elem0])),
            section(
                10,
                &vec_bytes(&[body_bytes(&[], &f0), body_bytes(&[], &f1)]),
            ),
        ]);

        let shared_mem = Rc::new(RefCell::new(
            Memory::new(Limits {
                min: 1,
                max: Some(4),
            })
            .unwrap(),
        ));
        let shared_tbl = Rc::new(RefCell::new(
            Table::new(Limits {
                min: 2,
                max: Some(4),
            })
            .unwrap(),
        ));

        let mut imports = Imports::default();
        imports
            .add_memory("env", "mem", shared_mem.clone())
            .add_table("env", "tbl", shared_tbl);

        let m = Module::instantiate_with_imports(&bytes, &imports)
            .expect("imported memory and table should link");
        assert_eq!(m.export("mem"), Some(ExportKind::Memory(0)));
        assert_eq!(m.export("tbl"), Some(ExportKind::Table(0)));
        m.write_memory(0, 0, &42_i32.to_le_bytes()).unwrap();
        assert_eq!(m.call("run", &[]).unwrap(), vec![Val::I32(42)]);

        // incompatible memory limits (unbounded imported memory vs max=4 required) must fail
        let mut bad_imports = Imports::default();
        bad_imports
            .add_memory(
                "env",
                "mem",
                Rc::new(RefCell::new(
                    Memory::new(Limits { min: 1, max: None }).unwrap(),
                )),
            )
            .add_table(
                "env",
                "tbl",
                Rc::new(RefCell::new(
                    Table::new(Limits { min: 2, max: None }).unwrap(),
                )),
            );
        assert!(
            Module::instantiate_with_imports(&bytes, &bad_imports)
                .err()
                .expect("unbounded memory must fail max-bounded import")
                .contains("memory limits incompatible")
        );
    }

    #[test]
    fn host_reentrancy_respects_call_depth_limit_without_stack_overflow() {
        // func 0: imported env.step(i32) -> i32
        // bounce calls step directly, indirect uses the same function through a table
        let mut imp_step = name_bytes("env");
        imp_step.extend_from_slice(&name_bytes("step"));
        imp_step.extend_from_slice(&[0x00, 0x00]); // func type 0

        let mut bounce_body = vec![
            0x20, 0x00, // local.get 0
            0x45, // i32.eqz
            0x04, 0x7f, // if (result i32)
            0x41, 0x00, // i32.const 0
            0x05, // else
            0x20, 0x00, // local.get 0
            0x41, 0x01, // i32.const 1
            0x6b, // i32.sub
        ];
        let mut indirect = bounce_body.clone();
        bounce_body.extend_from_slice(&[0x10, 0x00]);
        indirect.extend_from_slice(&[0x41, 0, 0x11, 0, 0]);
        for body in [&mut bounce_body, &mut indirect] {
            body.extend_from_slice(&[0x41, 0x01, 0x6a, 0x0b]);
        }

        let bytes = assemble(&[
            section(1, &vec_bytes(&[func_type(&[0x7f], &[0x7f])])),
            section(2, &vec_bytes(&[imp_step])),
            section(3, &vec_bytes(&[vec![0], vec![0]])),
            section(4, &vec_bytes(&[vec![0x70, 0, 1]])),
            section(
                7,
                &vec_bytes(&[export_entry("bounce", 0, 1), export_entry("indirect", 0, 2)]),
            ),
            section(9, &vec_bytes(&[vec![0, 0x41, 0, 0x0b, 1, 0]])),
            section(
                10,
                &vec_bytes(&[body_bytes(&[], &bounce_body), body_bytes(&[], &indirect)]),
            ),
        ]);

        // exercise direct and table calls on the same tight stack in debug builds
        let handle = std::thread::Builder::new()
            .name("wasm-reentrant-stack-check".to_string())
            .stack_size(1024 * 1024)
            .spawn(move || {
                for export in ["bounce", "indirect"] {
                    let slot: Rc<RefCell<Option<Module>>> = Rc::new(RefCell::new(None));
                    let slot_for_host = slot.clone();
                    let mut imports = Imports::default();
                    imports.add_func(
                        "env",
                        "step",
                        vec![ValueType::I32],
                        vec![ValueType::I32],
                        move |args| {
                            let borrowed = slot_for_host.borrow();
                            let module = borrowed.as_ref().expect("module initialized");
                            module.call(export, args)
                        },
                    );
                    let module =
                        Module::instantiate_with_imports(&bytes, &imports).expect("instantiate");
                    *slot.borrow_mut() = Some(module);

                    let ok = slot
                        .borrow()
                        .as_ref()
                        .unwrap()
                        .call(export, &[Val::I32(64)])
                        .expect("64 reentrant levels should fit in 1 MiB debug stack");
                    assert_eq!(ok, vec![Val::I32(64)]);

                    let err = slot
                        .borrow()
                        .as_ref()
                        .unwrap()
                        .call(export, &[Val::I32(400)])
                        .expect_err("reentrancy above MAX_WASM_CALL_DEPTH must trap");
                    assert!(err.contains("call stack limit"), "unexpected err: {err}");

                    // depth guard must unwind cleanly after trap
                    let after = slot
                        .borrow()
                        .as_ref()
                        .unwrap()
                        .call(export, &[Val::I32(8)])
                        .expect("subsequent call after trap should succeed");
                    assert_eq!(after, vec![Val::I32(8)]);
                    slot.borrow_mut().take();
                }
            })
            .expect("spawn reentrancy check thread");
        handle
            .join()
            .expect("reentrancy thread should not overflow stack");
    }

    #[test]
    fn unreachable_stack_polymorphism_and_validation_edge_cases() {
        let build_single = |params: &[u8], results: &[u8], body: &[u8]| {
            assemble(&[
                section(1, &vec_bytes(&[func_type(params, results)])),
                section(3, &vec_bytes(&[vec![0]])),
                section(7, &vec_bytes(&[export_entry("f", 0, 0)])),
                section(10, &vec_bytes(&[body_bytes(&[], body)])),
            ])
        };

        // valid polymorphic sequences after unreachable, br, return, and select
        let valid_cases: &[(&[u8], &[u8], Vec<u8>)] = &[
            (&[], &[0x7f], vec![0x00, 0x6a]),       // unreachable; i32.add
            (&[], &[0x7f], vec![0x00, 0x1b, 0x6a]), // unreachable; select; i32.add
            (&[], &[0x7f], vec![0x41, 0x05, 0x0f, 0x1a, 0x41, 0x01]), // i32.const 5; return; drop; i32.const 1
            (
                &[0x7f],
                &[0x7f],
                vec![
                    0x20, 0x00, // local.get 0
                    0x04, 0x7f, // if (result i32)
                    0x00, // unreachable
                    0x05, // else
                    0x41, 0x2a, // i32.const 42
                    0x0b, // end
                ],
            ),
        ];
        for (params, results, body) in valid_cases {
            let bytes = build_single(params, results, body);
            Module::instantiate(&bytes).expect("spec-valid polymorphic body should validate");
        }

        // multi-value if without else with identical param and result type (i32 -> i32) is valid
        let if_no_else_valid = assemble(&[
            section(
                1,
                &vec_bytes(&[func_type(&[0x7f], &[0x7f]), func_type(&[0x7f], &[0x7f])]),
            ),
            section(3, &vec_bytes(&[vec![0]])),
            section(7, &vec_bytes(&[export_entry("f", 0, 0)])),
            section(
                10,
                &vec_bytes(&[body_bytes(
                    &[],
                    &[
                        0x41, 0x0a, // value 10
                        0x20, 0x00, // cond
                        0x04, 0x01, // if (type 1: i32 -> i32)
                        0x41, 0x05, 0x6a, // + 5
                        0x0b, // end
                    ],
                )]),
            ),
        ]);
        let m = Module::instantiate(&if_no_else_valid).expect("matching if without else");
        assert_eq!(m.call("f", &[Val::I32(0)]).unwrap(), vec![Val::I32(10)]);
        assert_eq!(m.call("f", &[Val::I32(1)]).unwrap(), vec![Val::I32(15)]);

        // invalid polymorphic bodies must be rejected during validation
        let invalid_cases: &[(&[u8], &[u8], Vec<u8>)] = &[
            (&[], &[0x7f], vec![0x00, 0x42, 0x01, 0x6a]), // unreachable; i64.const 1; i32.add
            (&[], &[0x7f], vec![0x00, 0x41, 0x01, 0x41, 0x02]), // unreachable; i32.const 1; i32.const 2
            (&[], &[0x7f], vec![0x00, 0x42, 0x01, 0x41, 0x00, 0x1b]), // unreachable; i64; i32; select -> i64 != i32
            (
                &[0x7f],
                &[0x7f],
                vec![0x20, 0x00, 0x04, 0x7f, 0x41, 0x01, 0x0b], // if (result i32) without else
            ),
            (
                &[],
                &[0x7f],
                vec![
                    0x02, 0x7f, // block (result i32)
                    0x02, 0x7e, // block (result i64)
                    0x00, // unreachable
                    0x0e, 0x01, 0x00, 0x01, // br_table 0 1 (mismatched i64 vs i32)
                    0x0b, 0x1a, 0x41, 0x00, 0x0b,
                ],
            ),
        ];
        for (params, results, body) in invalid_cases {
            let bytes = build_single(params, results, body);
            assert!(
                Module::instantiate(&bytes).is_err(),
                "invalid body {body:02x?} must fail validation"
            );
        }

        // memory.size with overlong LEB128 0x80 0x00 or non-zero reserved byte must fail
        for bad_mem_size in [vec![0x3f, 0x80, 0x00], vec![0x3f, 0x01]] {
            let bytes = assemble(&[
                section(1, &vec_bytes(&[func_type(&[], &[0x7f])])),
                section(3, &vec_bytes(&[vec![0]])),
                section(5, &vec_bytes(&[vec![0x00, 0x01]])),
                section(10, &vec_bytes(&[body_bytes(&[], &bad_mem_size)])),
            ]);
            assert!(
                Module::instantiate(&bytes).is_err(),
                "bad memory.size {bad_mem_size:02x?} must fail validation"
            );
        }

        // active data offset referencing a defined immutable global (not imported) must fail
        let bad_data_global = assemble(&[
            section(5, &vec_bytes(&[vec![0x00, 0x01]])),
            section(6, &vec_bytes(&[vec![0x7f, 0x00, 0x41, 0x00, 0x0b]])),
            section(11, &vec_bytes(&[vec![0x00, 0x23, 0x00, 0x0b, 0x01, b'x']])),
        ]);
        assert!(
            Module::instantiate(&bad_data_global).is_err(),
            "active data offset may only reference imported immutable globals"
        );
    }

    #[test]
    fn canonical_nan_bitwise_float_ops_and_trunc_boundaries() {
        let mut types = Vec::new();
        let mut func_types = Vec::new();
        let mut exports = Vec::new();
        let mut bodies = Vec::new();
        let mut add_fn = |name: &str, params: &[u8], results: &[u8], code: &[u8]| {
            let ty_idx = types.len() as u32;
            types.push(func_type(params, results));
            let fn_idx = func_types.len() as u32;
            func_types.push(vec![ty_idx as u8]);
            exports.push(export_entry(name, 0, fn_idx));
            bodies.push(body_bytes(&[], code));
        };

        add_fn("f32_abs", &[0x7d], &[0x7d], &[0x20, 0x00, 0x8b]);
        add_fn("f32_neg", &[0x7d], &[0x7d], &[0x20, 0x00, 0x8c]);
        add_fn(
            "f32_copysign",
            &[0x7d, 0x7d],
            &[0x7d],
            &[0x20, 0x00, 0x20, 0x01, 0x98],
        );
        add_fn(
            "f32_add",
            &[0x7d, 0x7d],
            &[0x7d],
            &[0x20, 0x00, 0x20, 0x01, 0x92],
        );
        add_fn(
            "f32_div",
            &[0x7d, 0x7d],
            &[0x7d],
            &[0x20, 0x00, 0x20, 0x01, 0x95],
        );
        add_fn("f32_sqrt", &[0x7d], &[0x7d], &[0x20, 0x00, 0x91]);
        add_fn(
            "f32_min",
            &[0x7d, 0x7d],
            &[0x7d],
            &[0x20, 0x00, 0x20, 0x01, 0x96],
        );
        add_fn(
            "f32_max",
            &[0x7d, 0x7d],
            &[0x7d],
            &[0x20, 0x00, 0x20, 0x01, 0x97],
        );
        add_fn("f32_nearest", &[0x7d], &[0x7d], &[0x20, 0x00, 0x90]);
        add_fn("f32_demote", &[0x7c], &[0x7d], &[0x20, 0x00, 0xb6]);
        add_fn("f64_abs", &[0x7c], &[0x7c], &[0x20, 0x00, 0x99]);
        add_fn("f64_neg", &[0x7c], &[0x7c], &[0x20, 0x00, 0x9a]);
        add_fn(
            "f64_copysign",
            &[0x7c, 0x7c],
            &[0x7c],
            &[0x20, 0x00, 0x20, 0x01, 0xa6],
        );
        add_fn("f64_sqrt", &[0x7c], &[0x7c], &[0x20, 0x00, 0x9f]);
        add_fn("f64_promote", &[0x7d], &[0x7c], &[0x20, 0x00, 0xbb]);
        add_fn("i32_trunc_f32_s", &[0x7d], &[0x7f], &[0x20, 0x00, 0xa8]);
        add_fn("i32_trunc_f32_u", &[0x7d], &[0x7f], &[0x20, 0x00, 0xa9]);
        add_fn(
            "i32_trunc_sat_f32_s",
            &[0x7d],
            &[0x7f],
            &[0x20, 0x00, 0xfc, 0x00],
        );
        add_fn(
            "i32_trunc_sat_f32_u",
            &[0x7d],
            &[0x7f],
            &[0x20, 0x00, 0xfc, 0x01],
        );
        add_fn(
            "i32_div_s",
            &[0x7f, 0x7f],
            &[0x7f],
            &[0x20, 0x00, 0x20, 0x01, 0x6d],
        );
        add_fn(
            "i32_rem_s",
            &[0x7f, 0x7f],
            &[0x7f],
            &[0x20, 0x00, 0x20, 0x01, 0x6f],
        );
        add_fn(
            "i64_div_s",
            &[0x7e, 0x7e],
            &[0x7e],
            &[0x20, 0x00, 0x20, 0x01, 0x7f],
        );
        add_fn(
            "i64_rem_s",
            &[0x7e, 0x7e],
            &[0x7e],
            &[0x20, 0x00, 0x20, 0x01, 0x81],
        );

        let bytes = assemble(&[
            section(1, &vec_bytes(&types)),
            section(3, &vec_bytes(&func_types)),
            section(7, &vec_bytes(&exports)),
            section(10, &vec_bytes(&bodies)),
        ]);
        let m = Module::instantiate(&bytes).expect("float/int spec module");

        let custom_f32_nan = f32::from_bits(0xFF81_2345);
        let custom_f64_nan = f64::from_bits(0xFFF0_0000_1234_5678);
        let f32_bits = |res: Vec<Val>| match res[0] {
            Val::F32(v) => v.to_bits(),
            _ => panic!("expected f32"),
        };
        let f64_bits = |res: Vec<Val>| match res[0] {
            Val::F64(v) => v.to_bits(),
            _ => panic!("expected f64"),
        };

        // bitwise ops preserve exact nan payload bits
        assert_eq!(
            f32_bits(m.call("f32_abs", &[Val::F32(custom_f32_nan)]).unwrap()),
            0x7F81_2345
        );
        assert_eq!(
            f32_bits(m.call("f32_neg", &[Val::F32(custom_f32_nan)]).unwrap()),
            0x7F81_2345
        );
        assert_eq!(
            f32_bits(
                m.call(
                    "f32_copysign",
                    &[Val::F32(f32::from_bits(0x7F81_2345)), Val::F32(-0.0)]
                )
                .unwrap()
            ),
            0xFF81_2345
        );
        assert_eq!(
            f64_bits(m.call("f64_abs", &[Val::F64(custom_f64_nan)]).unwrap()),
            0x7FF0_0000_1234_5678
        );
        assert_eq!(
            f64_bits(m.call("f64_neg", &[Val::F64(custom_f64_nan)]).unwrap()),
            0x7FF0_0000_1234_5678
        );
        assert_eq!(
            f64_bits(
                m.call(
                    "f64_copysign",
                    &[
                        Val::F64(f64::from_bits(0x7FF0_0000_1234_5678)),
                        Val::F64(-1.0)
                    ]
                )
                .unwrap()
            ),
            0xFFF0_0000_1234_5678
        );

        // arithmetic/conversion ops produce exact canonical quiet nan
        assert_eq!(
            f32_bits(m.call("f32_div", &[Val::F32(0.0), Val::F32(0.0)]).unwrap()),
            CANON_F32_NAN
        );
        assert_eq!(
            f32_bits(m.call("f32_sqrt", &[Val::F32(-1.0)]).unwrap()),
            CANON_F32_NAN
        );
        assert_eq!(
            f32_bits(
                m.call("f32_add", &[Val::F32(custom_f32_nan), Val::F32(1.0)])
                    .unwrap()
            ),
            CANON_F32_NAN
        );
        assert_eq!(
            f32_bits(
                m.call("f32_min", &[Val::F32(1.0), Val::F32(custom_f32_nan)])
                    .unwrap()
            ),
            CANON_F32_NAN
        );
        assert_eq!(
            f32_bits(
                m.call("f32_max", &[Val::F32(custom_f32_nan), Val::F32(1.0)])
                    .unwrap()
            ),
            CANON_F32_NAN
        );
        assert_eq!(
            f32_bits(m.call("f32_nearest", &[Val::F32(custom_f32_nan)]).unwrap()),
            CANON_F32_NAN
        );
        assert_eq!(
            f32_bits(m.call("f32_demote", &[Val::F64(custom_f64_nan)]).unwrap()),
            CANON_F32_NAN
        );
        assert_eq!(
            f64_bits(m.call("f64_sqrt", &[Val::F64(-1.0)]).unwrap()),
            CANON_F64_NAN
        );
        assert_eq!(
            f64_bits(m.call("f64_promote", &[Val::F32(custom_f32_nan)]).unwrap()),
            CANON_F64_NAN
        );

        // min/max signed zero handling
        assert_eq!(
            f32_bits(m.call("f32_min", &[Val::F32(0.0), Val::F32(-0.0)]).unwrap()),
            (-0.0_f32).to_bits()
        );
        assert_eq!(
            f32_bits(m.call("f32_max", &[Val::F32(-0.0), Val::F32(0.0)]).unwrap()),
            0.0_f32.to_bits()
        );

        // trunc and trunc_sat boundary behavior
        assert_eq!(
            m.call("i32_trunc_f32_s", &[Val::F32(2_147_483_520.0)])
                .unwrap(),
            vec![Val::I32(2_147_483_520)]
        );
        assert!(
            m.call("i32_trunc_f32_s", &[Val::F32(2_147_483_648.0)])
                .is_err()
        );
        assert_eq!(
            m.call("i32_trunc_f32_s", &[Val::F32(-2_147_483_648.0)])
                .unwrap(),
            vec![Val::I32(i32::MIN)]
        );
        assert_eq!(
            m.call("i32_trunc_f32_u", &[Val::F32(-0.999)]).unwrap(),
            vec![Val::I32(0)]
        );
        assert!(m.call("i32_trunc_f32_u", &[Val::F32(-1.0)]).is_err());
        assert_eq!(
            m.call("i32_trunc_sat_f32_s", &[Val::F32(custom_f32_nan)])
                .unwrap(),
            vec![Val::I32(0)]
        );
        assert_eq!(
            m.call("i32_trunc_sat_f32_s", &[Val::F32(f32::INFINITY)])
                .unwrap(),
            vec![Val::I32(i32::MAX)]
        );
        assert_eq!(
            m.call("i32_trunc_sat_f32_u", &[Val::F32(-5.0)]).unwrap(),
            vec![Val::I32(0)]
        );

        // div_s overflow traps while rem_s(MIN, -1) returns 0
        assert!(
            m.call("i32_div_s", &[Val::I32(i32::MIN), Val::I32(-1)])
                .is_err()
        );
        assert_eq!(
            m.call("i32_rem_s", &[Val::I32(i32::MIN), Val::I32(-1)])
                .unwrap(),
            vec![Val::I32(0)]
        );
        assert!(
            m.call("i64_div_s", &[Val::I64(i64::MIN), Val::I64(-1)])
                .is_err()
        );
        assert_eq!(
            m.call("i64_rem_s", &[Val::I64(i64::MIN), Val::I64(-1)])
                .unwrap(),
            vec![Val::I64(0)]
        );
    }

    #[test]
    fn unaligned_loads_and_u64_effective_address_overflow_trap() {
        let mut store_load = vec![0x20, 0x00, 0x20, 0x01, 0x36, 0x00, 0x00]; // i32.store align=0 offset=0
        store_load.extend_from_slice(&[0x20, 0x00, 0x28, 0x00, 0x00]); // i32.load align=0 offset=0
        let overflow_load = vec![0x20, 0x00, 0x28, 0x00, 0x04]; // i32.load align=0 offset=4

        let bytes = assemble(&[
            section(
                1,
                &vec_bytes(&[
                    func_type(&[0x7f, 0x7f], &[0x7f]),
                    func_type(&[0x7f], &[0x7f]),
                ]),
            ),
            section(3, &vec_bytes(&[vec![0], vec![1]])),
            section(5, &vec_bytes(&[vec![0x00, 0x01]])),
            section(
                7,
                &vec_bytes(&[export_entry("rw", 0, 0), export_entry("load_off4", 0, 1)]),
            ),
            section(
                10,
                &vec_bytes(&[
                    body_bytes(&[], &store_load),
                    body_bytes(&[], &overflow_load),
                ]),
            ),
        ]);
        let m = Module::instantiate(&bytes).expect("memory module");
        assert_eq!(
            m.call("rw", &[Val::I32(3), Val::I32(0x1122_3344)]).unwrap(),
            vec![Val::I32(0x1122_3344)]
        );
        assert_eq!(
            m.call("rw", &[Val::I32(65_532), Val::I32(0x5566_7788)])
                .unwrap(),
            vec![Val::I32(0x5566_7788)]
        );
        assert!(m.call("rw", &[Val::I32(65_533), Val::I32(1)]).is_err());
        // base = 0xffff_ffff + offset 4 = 0x1_0000_0003 (must not wrap to 3)
        assert!(m.call("load_off4", &[Val::I32(-1)]).is_err());
    }

    #[test]
    fn cross_module_shared_table_memory_and_global_mutations() {
        // module A:
        //   defines private memory (mem 0) initialized with 100 at offset 0
        //   defines private global 0 (immutable i32 = 7) and exported mutable global 1 (i32 = 10)
        //   defines exported table 0 (size 4)
        //   func 0 (i32 -> i32): param0 + global0 (7) + mem0[0] (100) + global1
        //   func 1 (() -> i64): i64.const 999
        //   func 2 (exported "copy_slot"): table.init 1 (slot 2 = func 0); table.copy 0 0 (dst=3, src=2, n=1)
        //   func 3 (exported "call_tbl"): call_indirect (type 0) on table 0
        let f0_body = vec![
            0x20, 0x00, // local.get 0
            0x23, 0x00, // global.get 0 (7)
            0x6a, // i32.add
            0x41, 0x00, 0x28, 0x02, 0x00, // i32.load 0
            0x6a, // i32.add
            0x23, 0x01, // global.get 1 (shared)
            0x6a, // i32.add
        ];
        let f1_body = vec![0x42, 0xe7, 0x07]; // i64.const 999
        let f2_body = vec![
            0x41, 0x02, 0x41, 0x00, 0x41, 0x01, 0xfc, 0x0c, 0x01,
            0x00, // table.init elem=1 tbl=0
            0x41, 0x03, 0x41, 0x02, 0x41, 0x01, 0xfc, 0x0e, 0x00,
            0x00, // table.copy tbl=0 <- tbl=0
        ];
        let f3_body = vec![
            0x20, 0x00, // arg
            0x20, 0x01, // table index
            0x11, 0x00, 0x00, // call_indirect type=0 tbl=0
        ];
        let mut active_elem = vec![0x00, 0x41, 0x00, 0x0b]; // active tbl 0 offset 0
        active_elem.extend_from_slice(&[0x02, 0x00, 0x01]); // [func 0, func 1]
        let passive_elem = vec![0x01, 0x00, 0x01, 0x00]; // passive funcref [func 0]
        let mut data_seg = vec![0x00, 0x41, 0x00, 0x0b, 0x04];
        data_seg.extend_from_slice(&100_i32.to_le_bytes());

        let mod_a_bytes = assemble(&[
            section(
                1,
                &vec_bytes(&[
                    func_type(&[0x7f], &[0x7f]),
                    func_type(&[], &[0x7e]),
                    func_type(&[], &[]),
                    func_type(&[0x7f, 0x7f], &[0x7f]),
                ]),
            ),
            section(3, &vec_bytes(&[vec![0], vec![1], vec![2], vec![3]])),
            section(4, &vec_bytes(&[vec![0x70, 0x00, 0x04]])),
            section(5, &vec_bytes(&[vec![0x00, 0x01]])),
            section(
                6,
                &vec_bytes(&[
                    vec![0x7f, 0x00, 0x41, 0x07, 0x0b],
                    vec![0x7f, 0x01, 0x41, 0x0a, 0x0b],
                ]),
            ),
            section(
                7,
                &vec_bytes(&[
                    export_entry("tbl", 1, 0),
                    export_entry("mem", 2, 0),
                    export_entry("g", 3, 1),
                    export_entry("copy_slot", 0, 2),
                    export_entry("call_tbl", 0, 3),
                ]),
            ),
            section(9, &vec_bytes(&[active_elem, passive_elem])),
            section(
                10,
                &vec_bytes(&[
                    body_bytes(&[], &f0_body),
                    body_bytes(&[], &f1_body),
                    body_bytes(&[], &f2_body),
                    body_bytes(&[], &f3_body),
                ]),
            ),
            section(11, &vec_bytes(&[data_seg])),
        ]);
        let mod_a = Module::instantiate(&mod_a_bytes).expect("module A should instantiate");
        mod_a.call("copy_slot", &[]).expect("copy_slot");

        // module B imports A's table, memory, and mutable global; defines its own func 0 (x * 3)
        // and installs it into slot 0 via passive table.init on demand
        let mut imp_tbl = name_bytes("a");
        imp_tbl.extend_from_slice(&name_bytes("tbl"));
        imp_tbl.extend_from_slice(&[0x01, 0x70, 0x00, 0x04]);
        let mut imp_mem = name_bytes("a");
        imp_mem.extend_from_slice(&name_bytes("mem"));
        imp_mem.extend_from_slice(&[0x02, 0x00, 0x01]);
        let mut imp_g = name_bytes("a");
        imp_g.extend_from_slice(&name_bytes("g"));
        imp_g.extend_from_slice(&[0x03, 0x7f, 0x01]);

        let b_f0 = vec![0x20, 0x00, 0x41, 0x03, 0x6c]; // x * 3
        let b_call_tbl = vec![0x20, 0x00, 0x20, 0x01, 0x11, 0x00, 0x00];
        let b_mutate = vec![
            0x41, 0x00, 0x41, 0xc8, 0x01, 0x36, 0x02, 0x00, // mem[0] = 200
            0x41, 0x14, 0x24, 0x00, // global 0 = 20
        ];
        let b_override_slot0 = vec![0x41, 0x00, 0x41, 0x00, 0x41, 0x01, 0xfc, 0x0c, 0x00, 0x00];

        let mod_b_bytes = assemble(&[
            section(
                1,
                &vec_bytes(&[
                    func_type(&[0x7f], &[0x7f]),
                    func_type(&[0x7f, 0x7f], &[0x7f]),
                    func_type(&[], &[]),
                ]),
            ),
            section(2, &vec_bytes(&[imp_tbl, imp_mem, imp_g])),
            section(3, &vec_bytes(&[vec![0], vec![1], vec![2], vec![2]])),
            section(
                7,
                &vec_bytes(&[
                    export_entry("call_tbl", 0, 1),
                    export_entry("mutate", 0, 2),
                    export_entry("override_slot0", 0, 3),
                ]),
            ),
            section(9, &vec_bytes(&[vec![0x01, 0x00, 0x01, 0x00]])), // passive [b.func 0]
            section(
                10,
                &vec_bytes(&[
                    body_bytes(&[], &b_f0),
                    body_bytes(&[], &b_call_tbl),
                    body_bytes(&[], &b_mutate),
                    body_bytes(&[], &b_override_slot0),
                ]),
            ),
        ]);
        let mut imports = Imports::default();
        imports
            .add_table("a", "tbl", mod_a.exported_table("tbl").expect("tbl"))
            .add_memory("a", "mem", mod_a.exported_memory("mem").expect("mem"))
            .add_global("a", "g", mod_a.exported_global("g").expect("g"));
        let mod_b = Module::instantiate_with_imports(&mod_b_bytes, &imports)
            .expect("module B should link against module A");

        // B calls A's func 0 in slot 0 and copied slot 3 using A's private global & shared mem/global
        assert_eq!(
            mod_b.call("call_tbl", &[Val::I32(5), Val::I32(0)]).unwrap(),
            vec![Val::I32(5 + 7 + 100 + 10)]
        );
        assert_eq!(
            mod_b.call("call_tbl", &[Val::I32(5), Val::I32(3)]).unwrap(),
            vec![Val::I32(5 + 7 + 100 + 10)]
        );
        // dynamic type check catches A's ()->i64 in slot 1, and bounds check catches slot 4
        assert!(
            mod_b
                .call("call_tbl", &[Val::I32(5), Val::I32(1)])
                .unwrap_err()
                .contains("signature mismatch")
        );
        assert!(
            mod_b
                .call("call_tbl", &[Val::I32(5), Val::I32(4)])
                .unwrap_err()
                .contains("out of bounds")
        );

        // shared memory and mutable global writes in B are immediately visible to A
        mod_b.call("mutate", &[]).expect("mutate shared state");
        assert_eq!(
            mod_b.call("call_tbl", &[Val::I32(5), Val::I32(3)]).unwrap(),
            vec![Val::I32(5 + 7 + 200 + 20)]
        );
        assert_eq!(mod_a.get_global("g").unwrap(), Val::I32(20));

        // B installs its own function into slot 0; A calls slot 0 and runs B's x * 3
        mod_b.call("override_slot0", &[]).expect("override slot 0");
        assert_eq!(
            mod_a.call("call_tbl", &[Val::I32(9), Val::I32(0)]).unwrap(),
            vec![Val::I32(27)]
        );

        // link an exported function from module A into module C via Imports::add
        let exported_fn = mod_a.exported_func_import("call_tbl").expect("call_tbl");
        let mut imp_call = name_bytes("a");
        imp_call.extend_from_slice(&name_bytes("call_tbl"));
        imp_call.extend_from_slice(&[0x00, 0x00]);
        let mod_c_bytes = assemble(&[
            section(1, &vec_bytes(&[func_type(&[0x7f, 0x7f], &[0x7f])])),
            section(2, &vec_bytes(&[imp_call])),
            section(3, &vec_bytes(&[vec![0]])),
            section(7, &vec_bytes(&[export_entry("fwd", 0, 1)])),
            section(
                10,
                &vec_bytes(&[body_bytes(&[], &[0x20, 0x00, 0x20, 0x01, 0x10, 0x00])]),
            ),
        ]);
        let mut c_imports = Imports::default();
        c_imports.add("a", "call_tbl", exported_fn);
        let mod_c = Module::instantiate_with_imports(&mod_c_bytes, &c_imports)
            .expect("module C should link exported func from module A");
        assert_eq!(
            mod_c.call("fwd", &[Val::I32(4), Val::I32(0)]).unwrap(),
            vec![Val::I32(12)]
        );

        // dropping module a leaves no cycle even while c holds its exported func import
        let weak_a_store = Rc::downgrade(&mod_a.store);
        drop(mod_a);
        assert!(
            weak_a_store.upgrade().is_none(),
            "module A store must drop without reference cycles"
        );
        assert!(
            mod_b
                .call("call_tbl", &[Val::I32(5), Val::I32(3)])
                .unwrap_err()
                .contains("dropped")
        );
        assert!(
            mod_c
                .call("fwd", &[Val::I32(4), Val::I32(0)])
                .unwrap_err()
                .contains("dropped")
        );
    }

    #[test]
    fn terminating_a_worker_interrupts_a_computing_module_before_its_fuel_runs_out() {
        let bytes = memory_module(
            &[0, 1],
            false,
            &[("spin", &[], &[], vec![0x03, 0x40, 0x0c, 0, 0x0b])],
        );
        let error = std::thread::spawn(move || {
            let m = Module::instantiate(&bytes).unwrap();
            crate::shared_bytes::allow_blocking(Arc::new(std::sync::atomic::AtomicBool::new(true)));
            m.call_with_fuel("spin", &[], 20_000).unwrap_err()
        })
        .join()
        .unwrap();
        assert_eq!(error, EXECUTION_STOPPED);
    }

    #[test]
    fn only_a_real_worker_wait_replenishes_a_bounded_web_call() {
        let start = Instant::now();
        let mut call = WebCall::start(start);
        let busy = start + Duration::from_secs(8);
        call.waited(busy, busy + Duration::from_micros(20));
        assert_eq!(call.credit, 0);
        assert_eq!(call.deadline, start + WEB_WINDOW);
        let wake = busy + Duration::from_secs(2);
        call.waited(busy, wake);
        assert_eq!(call.deadline, start + WEB_WINDOW + Duration::from_secs(4));
        assert_eq!(call.credit, WEB_FUEL_PER_MS * 2000);
        let much_later = wake + Duration::from_secs(200);
        call.waited(wake, much_later);
        assert_eq!(call.deadline, much_later + WEB_WINDOW);
        assert_eq!(call.credit, WEB_FUEL);

        WEB_CALL.set(Some(call));
        let _guard = WebCallGuard;
        let mut fuel = 0;
        {
            let _nested = HostCallGuard::enter(1, 0);
            assert!(poll_execution(&mut fuel).unwrap_err().contains("fuel"));
        }
        poll_execution(&mut fuel).unwrap();
        assert_eq!(fuel, WEB_FUEL);
        assert!(poll_execution(&mut 0).unwrap_err().contains("fuel"));
        call.deadline = start;
        call.waited(start, much_later);
        WEB_CALL.set(Some(call));
        assert!(
            poll_execution(&mut fuel)
                .unwrap_err()
                .contains("time limit")
        );
    }

    #[test]
    fn execution_fuel_traps_infinite_loops_and_recovers_cleanly() {
        let spin_body = vec![0x03, 0x40, 0x0c, 0x00, 0x0b]; // loop br 0 end
        let add_body = vec![0x20, 0x00, 0x41, 0x01, 0x6a]; // x + 1
        let bytes = assemble(&[
            section(
                1,
                &vec_bytes(&[func_type(&[], &[]), func_type(&[0x7f], &[0x7f])]),
            ),
            section(3, &vec_bytes(&[vec![0], vec![1]])),
            section(
                7,
                &vec_bytes(&[export_entry("spin", 0, 0), export_entry("inc", 0, 1)]),
            ),
            section(
                10,
                &vec_bytes(&[body_bytes(&[], &spin_body), body_bytes(&[], &add_body)]),
            ),
        ]);
        let m = Module::instantiate(&bytes).expect("instantiate fuel module");
        let err = m
            .call_with_fuel("spin", &[], 200)
            .expect_err("infinite loop must exhaust fuel");
        assert!(err.contains("fuel exhausted"), "unexpected error: {err}");
        // subsequent calls continue cleanly after a fuel trap
        assert_eq!(m.call("inc", &[Val::I32(41)]).unwrap(), vec![Val::I32(42)]);

        // infinite loop inside start section must also abort cleanly during instantiation
        let spin_start = assemble(&[
            section(1, &vec_bytes(&[func_type(&[], &[])])),
            section(3, &vec_bytes(&[vec![0]])),
            section(8, &[0]),
            section(10, &vec_bytes(&[body_bytes(&[], &spin_body)])),
        ]);
        // cap via thread-local or verify bounded default fuel aborts fast
        let started = std::time::Instant::now();
        let err = Module::instantiate(&spin_start)
            .err()
            .expect("start loop traps");
        assert!(err.contains("fuel exhausted"), "unexpected error: {err}");
        assert!(started.elapsed().as_secs() < 10);
    }

    #[test]
    fn reference_types_funcref_externref_tables_and_all_elem_modes() {
        // types
        // 0: (i32) -> (i32)
        // 1: () -> (i32)
        // 2: (externref, i32) -> (externref)
        // 3: (externref) -> (i32)
        // 4: (i32) -> ()
        // 5: (i32, i32) -> (i32)
        let types = section(
            1,
            &vec_bytes(&[
                func_type(&[0x7f], &[0x7f]),
                func_type(&[], &[0x7f]),
                func_type(&[0x6f, 0x7f], &[0x6f]),
                func_type(&[0x6f], &[0x7f]),
                func_type(&[0x7f], &[]),
                func_type(&[0x7f, 0x7f], &[0x7f]),
            ]),
        );
        // tables
        // 0: funcref min=2 max=6
        // 1: funcref min=3 max=6
        // 2: externref min=2 max=4
        let tables = section(
            4,
            &vec_bytes(&[
                vec![0x70, 0x01, 2, 6],
                vec![0x70, 0x01, 3, 6],
                vec![0x6f, 0x01, 2, 4],
            ]),
        );
        // globals
        // 0: mut funcref = ref.null funcref
        // 1: mut externref = ref.null externref
        // 2: immut funcref = ref.func 0 (also declares func 0)
        let globals = section(
            6,
            &vec_bytes(&[
                vec![0x70, 0x01, 0xd0, 0x70, 0x0b],
                vec![0x6f, 0x01, 0xd0, 0x6f, 0x0b],
                vec![0x70, 0x00, 0xd2, 0x00, 0x0b],
            ]),
        );
        // functions
        // 0: (i32)->(i32): x + 10
        // 1: (i32)->(i32): x * 2
        // 2: (i32)->(i32): x + 100 (declared via declarative elem flag 7)
        // 3: (i32, i32)->(i32): call_indirect table 1 slot p0 with arg p1
        // 4: ()->(i32): exercise ref.func 2, table.grow/size/set/get/fill/init/copy/elem.drop
        // 5: (externref, i32)->(externref): store in table 2, grow/fill, typed select, return
        // 6: (externref)->(i32): ref.is_null
        let funcs = section(
            3,
            &vec_bytes(&[
                vec![0],
                vec![0],
                vec![0],
                vec![5],
                vec![1],
                vec![2],
                vec![3],
            ]),
        );
        let exports = section(
            7,
            &vec_bytes(&[
                export_entry("call_t1", 0, 3),
                export_entry("run_funcref", 0, 4),
                export_entry("run_externref", 0, 5),
                export_entry("is_null_ext", 0, 6),
                export_entry("t_ext", 1, 2),
            ]),
        );
        // element segments covering active expr (4, 6), passive expr (5), declarative expr (7)
        // seg 0: flag 4 active table 0 offset 0 exprs [ref.func 0, ref.null funcref]
        let mut seg0 = vec![4, 0x41, 0x00, 0x0b];
        seg0.extend_from_slice(&vec_bytes(&[
            vec![0xd2, 0x00, 0x0b],
            vec![0xd0, 0x70, 0x0b],
        ]));
        // seg 1: flag 6 active table 1 offset 1 reftype funcref exprs [ref.func 1]
        let mut seg1 = vec![6, 1, 0x41, 0x01, 0x0b, 0x70];
        seg1.extend_from_slice(&vec_bytes(&[vec![0xd2, 0x01, 0x0b]]));
        // seg 2: flag 5 passive reftype funcref exprs [ref.func 0, ref.func 1]
        let mut seg2 = vec![5, 0x70];
        seg2.extend_from_slice(&vec_bytes(&[
            vec![0xd2, 0x00, 0x0b],
            vec![0xd2, 0x01, 0x0b],
        ]));
        // seg 3: flag 7 declarative reftype funcref exprs [ref.func 2]
        let mut seg3 = vec![7, 0x70];
        seg3.extend_from_slice(&vec_bytes(&[vec![0xd2, 0x02, 0x0b]]));
        // seg 4: flag 5 passive reftype externref exprs [ref.null externref]
        let mut seg4 = vec![5, 0x6f];
        seg4.extend_from_slice(&vec_bytes(&[vec![0xd0, 0x6f, 0x0b]]));
        let elems = section(9, &vec_bytes(&[seg0, seg1, seg2, seg3, seg4]));

        let body0 = body_bytes(&[], &[0x20, 0, 0x41, 10, 0x6a]);
        let body1 = body_bytes(&[], &[0x20, 0, 0x41, 2, 0x6c]);
        let body2 = body_bytes(&[], &[0x20, 0, 0x41, 0xe4, 0x00, 0x6a]); // x + 100
        // call_indirect type 0 table 1: arg = local 1, idx = local 0
        let body3 = body_bytes(&[], &[0x20, 1, 0x20, 0, 0x11, 0, 1]);
        // body4 exercises table.size, table.grow, table.set/get, ref.is_null, table.fill,
        // table.init, elem.drop, ref.func 2, and global.set/get funcref
        let body4 = body_bytes(
            &[(1, 0x70)],
            &[
                // global.set 0 (ref.func 2)
                0xd2, 2, 0x24, 0, // table.set 0 slot 1 = global.get 0 (func 2)
                0x41, 1, 0x23, 0, 0x26, 0,
                // table.grow 0 with ref.func 2 by 2 -> old size 2
                0xd2, 2, 0x41, 2, 0xfc, 15, 0, 0x1a,
                // table.size 0 == 4; table.fill 0 start=2 val=ref.func 1 len=2
                0x41, 2, 0xd2, 1, 0x41, 2, 0xfc, 17, 0,
                // table.init seg=2 dst=table 1 (d=0, s=0, n=2) -> table 1 [func 0, func 1, null]
                0x41, 0, 0x41, 0, 0x41, 2, 0xfc, 12, 2, 1, // elem.drop seg 2
                0xfc, 13, 2, // table.set 1 slot 2 = table.get 0 slot 1 (func 2)
                0x41, 2, 0x41, 1, 0x25, 0, 0x26, 1,
                // check table.get 0 slot 3 is not null, plus call_indirect table 1 slot 2 with 5 => 105
                0x41, 5, 0x41, 2, 0x11, 0, 1, // add table.size 0 (4) => 109
                0xfc, 16, 0, 0x6a,
                // add ref.is_null (table.get 0 slot 0) (0) + ref.is_null (ref.null funcref) (1) => 110
                0x41, 0, 0x25, 0, 0xd1, 0x6a, 0xd0, 0x70, 0xd1, 0x6a,
                // try growing table 0 past max=6 (delta=10 -> -1), add 1 => 110
                0xd0, 0x70, 0x41, 10, 0xfc, 15, 0, 0x41, 1, 0x6a, 0x6a,
            ],
        );
        // body5: (externref, i32) -> externref
        // table.set 2 slot 0 = local 0, table.grow 2 (local 0, delta=2) -> old=2, new=4
        // table.fill 2 d=1 val=ref.null externref n=1
        // typed select [externref]: (table.get 2 slot 3) vs (table.get 2 slot 1) using local 1
        let body5 = body_bytes(
            &[],
            &[
                0x41, 0, 0x20, 0, 0x26, 2, 0x20, 0, 0x41, 2, 0xfc, 15, 2, 0x1a, 0x41, 1, 0xd0,
                0x6f, 0x41, 1, 0xfc, 17, 2, 0x41, 3, 0x25, 2, 0x41, 1, 0x25, 2, 0x20, 1, 0x1c, 1,
                0x6f,
            ],
        );
        // body6: (externref) -> i32: ref.is_null local 0
        let body6 = body_bytes(&[], &[0x20, 0, 0xd1]);
        let code = section(
            10,
            &vec_bytes(&[body0, body1, body2, body3, body4, body5, body6]),
        );

        let bytes = assemble(&[types, funcs, tables, globals, exports, elems, code]);
        let m = Module::instantiate(&bytes).expect("instantiate ref types module");

        // active elem seg 1 initialized table 1 slot 1 = func 1 (x * 2)
        assert_eq!(
            m.call("call_t1", &[Val::I32(1), Val::I32(7)]).unwrap(),
            vec![Val::I32(14)]
        );
        assert_eq!(m.call("run_funcref", &[]).unwrap(), vec![Val::I32(110)]);
        // after run_funcref, table 1 has [func 0 (+10), func 1 (*2), func 2 (+100)]
        assert_eq!(
            m.call("call_t1", &[Val::I32(0), Val::I32(7)]).unwrap(),
            vec![Val::I32(17)]
        );
        assert_eq!(
            m.call("call_t1", &[Val::I32(2), Val::I32(7)]).unwrap(),
            vec![Val::I32(107)]
        );
        // externref roundtrip + typed select + ref.is_null
        assert_eq!(
            m.call("run_externref", &[Val::ExternRef(Some(99)), Val::I32(1)])
                .unwrap(),
            vec![Val::ExternRef(Some(99))]
        );
        assert_eq!(
            m.call("is_null_ext", &[Val::ExternRef(Some(99))]).unwrap(),
            vec![Val::I32(0)]
        );
        assert_eq!(
            m.call("is_null_ext", &[Val::ExternRef(None)]).unwrap(),
            vec![Val::I32(1)]
        );
        assert_eq!(m.table_size(2).unwrap(), 4);
    }

    #[test]
    fn reference_types_validation_rejects_invalid_uses() {
        // 1. undeclared ref.func must fail validation
        let undeclared = assemble(&[
            section(1, &vec_bytes(&[func_type(&[], &[0x70])])),
            section(3, &vec_bytes(&[vec![0]])),
            section(10, &vec_bytes(&[body_bytes(&[], &[0xd2, 0])])),
        ]);
        assert!(
            Module::instantiate(&undeclared)
                .err()
                .expect("undeclared ref.func")
                .contains("undeclared")
        );

        // 2. untyped select (0x1b) on externref must fail validation
        let bad_select = assemble(&[
            section(1, &vec_bytes(&[func_type(&[0x6f, 0x6f, 0x7f], &[0x6f])])),
            section(3, &vec_bytes(&[vec![0]])),
            section(
                10,
                &vec_bytes(&[body_bytes(&[], &[0x20, 0, 0x20, 1, 0x20, 2, 0x1b])]),
            ),
        ]);
        assert!(
            Module::instantiate(&bad_select)
                .err()
                .expect("untyped select on ref")
                .contains("reference types")
        );

        // 3. call_indirect targeting externref table must fail validation
        let bad_call_indirect = assemble(&[
            section(1, &vec_bytes(&[func_type(&[], &[])])),
            section(3, &vec_bytes(&[vec![0]])),
            section(4, &vec_bytes(&[vec![0x6f, 0x00, 1]])),
            section(10, &vec_bytes(&[body_bytes(&[], &[0x41, 0, 0x11, 0, 0])])),
        ]);
        assert!(
            Module::instantiate(&bad_call_indirect)
                .err()
                .expect("call_indirect on externref table")
                .contains("funcref table")
        );

        // 4. table.copy between funcref and externref tables must fail validation
        let bad_table_copy = assemble(&[
            section(1, &vec_bytes(&[func_type(&[], &[])])),
            section(3, &vec_bytes(&[vec![0]])),
            section(4, &vec_bytes(&[vec![0x70, 0x00, 1], vec![0x6f, 0x00, 1]])),
            section(
                10,
                &vec_bytes(&[body_bytes(
                    &[],
                    &[0x41, 0, 0x41, 0, 0x41, 0, 0xfc, 14, 0, 1],
                )]),
            ),
        ]);
        assert!(
            Module::instantiate(&bad_table_copy)
                .err()
                .expect("mismatched table.copy")
                .contains("element type mismatch")
        );

        // 5. ref.is_null on i32 must fail validation
        let bad_is_null = assemble(&[
            section(1, &vec_bytes(&[func_type(&[0x7f], &[0x7f])])),
            section(3, &vec_bytes(&[vec![0]])),
            section(10, &vec_bytes(&[body_bytes(&[], &[0x20, 0, 0xd1])])),
        ]);
        assert!(
            Module::instantiate(&bad_is_null)
                .err()
                .expect("ref.is_null on i32")
                .contains("reference operand")
        );
    }

    fn emit_fd(out: &mut Vec<u8>, op: u32) {
        out.push(0xfd);
        let mut v = op;
        loop {
            let mut b = (v & 0x7f) as u8;
            v >>= 7;
            if v != 0 {
                b |= 0x80;
            }
            out.push(b);
            if v == 0 {
                break;
            }
        }
    }

    #[test]
    fn simd_loads_stores_lanes_splats_shuffles_swizzle_and_bitwise() {
        // memory 0: 1 page; global 0: immut v128 = [0..16]
        let mut g_init = vec![0x7b, 0x00];
        emit_fd(&mut g_init, 0x0c);
        g_init.extend_from_slice(&[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]);
        g_init.push(0x0b);

        // func 0: () -> (v128) tests v128.store, v128.load, load_lane, store_lane, load_splat,
        // load_zero, load8x8_s, i8x16.shuffle, i8x16.swizzle, bitselect, andnot
        let mut b0 = Vec::new();
        // store global 0 at mem[0..16]
        b0.extend_from_slice(&[0x41, 0, 0x23, 0]);
        emit_fd(&mut b0, 0x0b);
        b0.extend_from_slice(&[4, 0]); // v128.store align=4 offset=0
        // load mem[0..16], replace lane 0 with 0xaa via v128.load8_lane from mem[15] (value 15)
        // store global 0 at offset 0, load8_lane offset 15 into lane 0, tee local 0
        b0.extend_from_slice(&[0x41, 0, 0x23, 0]);
        emit_fd(&mut b0, 0x0b);
        b0.extend_from_slice(&[4, 0]);
        b0.extend_from_slice(&[0x41, 15, 0x23, 0]);
        emit_fd(&mut b0, 0x54);
        b0.extend_from_slice(&[0, 0, 0]);
        b0.extend_from_slice(&[0x22, 0]); // local.tee 0
        // store32_lane lane 0 of local 0 to offset 32
        b0.extend_from_slice(&[0x41, 32, 0x20, 0]);
        emit_fd(&mut b0, 0x5a);
        b0.extend_from_slice(&[2, 0, 0]);
        // drop local 0 tee from stack, load32_zero from offset 32 -> [15, 1, 2, 3, 0..0]
        b0.push(0x1a);
        b0.extend_from_slice(&[0x41, 32]);
        emit_fd(&mut b0, 0x5c);
        b0.extend_from_slice(&[2, 0]);
        // swizzle with indices [3, 2, 1, 0, 20, 255, 0, 0, ...] -> [3, 2, 1, 15, 0, 0, 15, ...]
        emit_fd(&mut b0, 0x0c);
        b0.extend_from_slice(&[3, 2, 1, 0, 20, 255, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9]);
        emit_fd(&mut b0, 0x0e);

        // func 1: (v128, v128) -> (v128) shuffle + bitselect + andnot + not
        let mut b1 = Vec::new();
        b1.extend_from_slice(&[0x20, 0, 0x20, 1]);
        emit_fd(&mut b1, 0x0d);
        b1.extend_from_slice(&[0, 16, 1, 17, 2, 18, 3, 19, 4, 20, 5, 21, 6, 22, 7, 23]);
        // v128.bitselect(shuffled, param1, mask=[0xff,0x00,...])
        b1.extend_from_slice(&[0x20, 1]);
        emit_fd(&mut b1, 0x0c);
        b1.extend_from_slice(&[
            0xff, 0x00, 0xff, 0x00, 0xff, 0x00, 0xff, 0x00, 0xff, 0x00, 0xff, 0x00, 0xff, 0x00,
            0xff, 0x00,
        ]);
        emit_fd(&mut b1, 0x52);

        // func 2: (i32) -> (i32) splat, replace_lane, extract_lane_s/u, any_true
        let mut b2 = Vec::new();
        // i8x16.splat(-2) -> replace lane 3 with param0 -> extract_lane_u lane 3 + extract_lane_s lane 0 + any_true
        b2.extend_from_slice(&[0x41, 0x7e]); // -2
        emit_fd(&mut b2, 0x0f); // i8x16.splat
        b2.extend_from_slice(&[0x20, 0]);
        emit_fd(&mut b2, 0x17);
        b2.push(3); // replace_lane 3
        b2.extend_from_slice(&[0x22, 1]); // tee local 1 (v128)
        emit_fd(&mut b2, 0x16);
        b2.push(3); // extract_lane_u 3
        b2.extend_from_slice(&[0x20, 1]);
        emit_fd(&mut b2, 0x15);
        b2.push(0); // extract_lane_s 0 => -2
        b2.push(0x6a); // add
        b2.extend_from_slice(&[0x20, 1]);
        emit_fd(&mut b2, 0x53); // v128.any_true => 1
        b2.push(0x6a);

        // func 3: (i32) -> (v128) v128.load at param0 (for out-of-bounds trap test)
        let mut b3 = vec![0x20, 0];
        emit_fd(&mut b3, 0x00);
        b3.extend_from_slice(&[0, 0]);

        let bytes = assemble(&[
            section(
                1,
                &vec_bytes(&[
                    func_type(&[], &[0x7b]),
                    func_type(&[0x7b, 0x7b], &[0x7b]),
                    func_type(&[0x7f], &[0x7f]),
                    func_type(&[0x7f], &[0x7b]),
                ]),
            ),
            section(3, &vec_bytes(&[vec![0], vec![1], vec![2], vec![3]])),
            section(5, &vec_bytes(&[vec![0x00, 1]])),
            section(6, &vec_bytes(&[g_init])),
            section(
                7,
                &vec_bytes(&[
                    export_entry("mem_swiz", 0, 0),
                    export_entry("shuf_sel", 0, 1),
                    export_entry("lanes", 0, 2),
                    export_entry("load_at", 0, 3),
                ]),
            ),
            section(
                10,
                &vec_bytes(&[
                    body_bytes(&[(1, 0x7b)], &b0),
                    body_bytes(&[], &b1),
                    body_bytes(&[(1, 0x7b)], &b2),
                    body_bytes(&[], &b3),
                ]),
            ),
        ]);
        let m = Module::instantiate(&bytes).expect("instantiate simd mem/lane module");
        assert_eq!(
            m.call("mem_swiz", &[]).unwrap(),
            vec![Val::V128([
                3, 2, 1, 15, 0, 0, 15, 1, 2, 3, 0, 0, 0, 0, 0, 0
            ])]
        );
        let va = Val::V128([10, 11, 12, 13, 14, 15, 16, 17, 0, 0, 0, 0, 0, 0, 0, 0]);
        let vb = Val::V128([
            100, 101, 102, 103, 104, 105, 106, 107, 108, 109, 110, 111, 112, 113, 114, 115,
        ]);
        // shuffled = [10,100,11,101,12,102,13,103,14,104,15,105,16,106,17,107]
        // bitselect takes even lanes from shuffled, odd lanes from vb
        assert_eq!(
            m.call("shuf_sel", &[va, vb]).unwrap(),
            vec![Val::V128([
                10, 101, 11, 103, 12, 105, 13, 107, 14, 109, 15, 111, 16, 113, 17, 115
            ])]
        );
        // 200 + (-2) + 1 = 199
        assert_eq!(
            m.call("lanes", &[Val::I32(200)]).unwrap(),
            vec![Val::I32(199)]
        );
        // out-of-bounds v128.load at 65530 traps cleanly
        assert!(
            m.call("load_at", &[Val::I32(65_530)])
                .unwrap_err()
                .contains("out of bounds")
        );
    }

    #[test]
    fn simd_integer_arithmetic_comparisons_narrowing_widening_and_dot() {
        // func 0: (v128, v128) -> (v128) i8x16.add_sat_s + i8x16.abs
        let mut b0 = vec![0x20, 0, 0x20, 1];
        emit_fd(&mut b0, 0x6f); // i8x16.add_sat_s
        emit_fd(&mut b0, 0x60); // i8x16.abs

        // func 1: (v128, v128) -> (v128) i16x8.q15mulr_sat_s
        let mut b1 = vec![0x20, 0, 0x20, 1];
        emit_fd(&mut b1, 0x82);

        // func 2: (v128, v128) -> (v128) i32x4.dot_i16x8_s
        let mut b2 = vec![0x20, 0, 0x20, 1];
        emit_fd(&mut b2, 0xba);

        // func 3: (v128, v128) -> (i32) i64x2.lt_s then i64x2.bitmask
        let mut b3 = vec![0x20, 0, 0x20, 1];
        emit_fd(&mut b3, 0xd8); // i64x2.lt_s
        emit_fd(&mut b3, 0xc4); // i64x2.bitmask

        // func 4: (v128, v128) -> (v128) i8x16.narrow_i16x8_u
        let mut b4 = vec![0x20, 0, 0x20, 1];
        emit_fd(&mut b4, 0x66);

        // func 5: (v128) -> (v128) i16x8.extadd_pairwise_i8x16_s
        let mut b5 = vec![0x20, 0];
        emit_fd(&mut b5, 0x7c);

        // func 6: (v128, v128) -> (v128) i64x2.extmul_low_i32x4_s
        let mut b6 = vec![0x20, 0, 0x20, 1];
        emit_fd(&mut b6, 0xdc);

        // func 7: (v128, i32) -> (v128) i32x4.shr_u
        let mut b7 = vec![0x20, 0, 0x20, 1];
        emit_fd(&mut b7, 0xad);

        let bytes = assemble(&[
            section(
                1,
                &vec_bytes(&[
                    func_type(&[0x7b, 0x7b], &[0x7b]),
                    func_type(&[0x7b, 0x7b], &[0x7f]),
                    func_type(&[0x7b], &[0x7b]),
                    func_type(&[0x7b, 0x7f], &[0x7b]),
                ]),
            ),
            section(
                3,
                &vec_bytes(&[
                    vec![0],
                    vec![0],
                    vec![0],
                    vec![1],
                    vec![0],
                    vec![2],
                    vec![0],
                    vec![3],
                ]),
            ),
            section(
                7,
                &vec_bytes(&[
                    export_entry("i8_sat_abs", 0, 0),
                    export_entry("q15", 0, 1),
                    export_entry("dot16", 0, 2),
                    export_entry("i64_lt_mask", 0, 3),
                    export_entry("narrow_u", 0, 4),
                    export_entry("extadd8", 0, 5),
                    export_entry("extmul64", 0, 6),
                    export_entry("shr32_u", 0, 7),
                ]),
            ),
            section(
                10,
                &vec_bytes(&[
                    body_bytes(&[], &b0),
                    body_bytes(&[], &b1),
                    body_bytes(&[], &b2),
                    body_bytes(&[], &b3),
                    body_bytes(&[], &b4),
                    body_bytes(&[], &b5),
                    body_bytes(&[], &b6),
                    body_bytes(&[], &b7),
                ]),
            ),
        ]);
        let m = Module::instantiate(&bytes).expect("instantiate simd int module");

        // i8x16.add_sat_s([100, -100, -128, 0..], [50, -50, 0, 0..]) = [127, -128, -128, 0..]
        // i8x16.abs wraps -128 to -128 (0x80)
        let mut a8 = [0u8; 16];
        let mut b8 = [0u8; 16];
        a8[0] = 100;
        b8[0] = 50;
        a8[1] = (-100i8) as u8;
        b8[1] = (-50i8) as u8;
        a8[2] = (-10i8) as u8;
        b8[2] = 3;
        let res = m
            .call("i8_sat_abs", &[Val::V128(a8), Val::V128(b8)])
            .unwrap();
        let Val::V128(out) = res[0] else {
            panic!("expected v128");
        };
        assert_eq!(out[0], 127);
        assert_eq!(out[1], 0x80); // wrapping_abs(-128) == -128
        assert_eq!(out[2], 7); // abs(-7) == 7

        // q15mulr_sat_s: -32768 * -32768 saturates to 32767; 16384 * 16384 => 8192
        let q_a = Val::V128(pack_i16([i16::MIN, 16384, -16384, 0, 0, 0, 0, 0]));
        let q_b = Val::V128(pack_i16([i16::MIN, 16384, 16384, 0, 0, 0, 0, 0]));
        assert_eq!(
            m.call("q15", &[q_a, q_b]).unwrap(),
            vec![Val::V128(pack_i16([i16::MAX, 8192, -8192, 0, 0, 0, 0, 0]))]
        );

        // dot_i16x8_s: [1*10 + 2*20, 3*30 + (-4)*40, ...] = [50, -70, 0, 0]
        let d_a = Val::V128(pack_i16([1, 2, 3, -4, 0, 0, 0, 0]));
        let d_b = Val::V128(pack_i16([10, 20, 30, 40, 0, 0, 0, 0]));
        assert_eq!(
            m.call("dot16", &[d_a, d_b]).unwrap(),
            vec![Val::V128(pack_i32([50, -70, 0, 0]))]
        );

        // i64x2.lt_s: [-5 < 10 (true), 20 < 10 (false)] -> bitmask = 0b01 = 1
        let l_a = Val::V128(pack_i64([-5, 20]));
        let l_b = Val::V128(pack_i64([10, 10]));
        assert_eq!(
            m.call("i64_lt_mask", &[l_a, l_b]).unwrap(),
            vec![Val::I32(1)]
        );

        // narrow_i16x8_u clamps negatives to 0 and >255 to 255
        let n_a = Val::V128(pack_i16([-10, 0, 42, 300, -1, 255, 256, 1]));
        let n_b = Val::V128(pack_i16([5, -5, 1000, 100, 0, 0, 0, 0]));
        assert_eq!(
            m.call("narrow_u", &[n_a, n_b]).unwrap(),
            vec![Val::V128([
                0, 0, 42, 255, 0, 255, 255, 1, 5, 0, 255, 100, 0, 0, 0, 0
            ])]
        );

        // extadd_pairwise_i8x16_s: [100 + 100 = 200, -100 + -100 = -200, ...]
        let mut p8 = [0u8; 16];
        p8[0] = 100;
        p8[1] = 100;
        p8[2] = (-100i8) as u8;
        p8[3] = (-100i8) as u8;
        assert_eq!(
            m.call("extadd8", &[Val::V128(p8)]).unwrap(),
            vec![Val::V128(pack_i16([200, -200, 0, 0, 0, 0, 0, 0]))]
        );

        // extmul_low_i32x4_s: [100_000 * 100_000, -50_000 * 50_000]
        let em_a = Val::V128(pack_i32([100_000, -50_000, 0, 0]));
        let em_b = Val::V128(pack_i32([100_000, 50_000, 0, 0]));
        assert_eq!(
            m.call("extmul64", &[em_a, em_b]).unwrap(),
            vec![Val::V128(pack_i64([10_000_000_000, -2_500_000_000]))]
        );

        // i32x4.shr_u shifts modulo 32 (shift 33 == shift 1)
        let sh_a = Val::V128(pack_i32([-2, 16, 0, 8]));
        assert_eq!(
            m.call("shr32_u", &[sh_a, Val::I32(33)]).unwrap(),
            vec![Val::V128(pack_i32([0x7fff_ffff, 8, 0, 4]))]
        );
    }

    #[test]
    fn simd_float_arithmetic_rounding_pmin_pmax_and_conversions() {
        // func 0: (v128, v128) -> (v128) f32x4.add then f32x4.nearest
        let mut b0 = vec![0x20, 0, 0x20, 1];
        emit_fd(&mut b0, 0xe4); // f32x4.add
        emit_fd(&mut b0, 0x6a); // f32x4.nearest

        // func 1: (v128, v128) -> (v128) f32x4.pmin
        let mut b1 = vec![0x20, 0, 0x20, 1];
        emit_fd(&mut b1, 0xea);

        // func 2: (v128) -> (v128) i32x4.trunc_sat_f32x4_s
        let mut b2 = vec![0x20, 0];
        emit_fd(&mut b2, 0xf8);

        // func 3: (v128) -> (v128) f64x2.promote_low_f32x4 -> f64x2.sqrt -> f32x4.demote_f64x2_zero
        let mut b3 = vec![0x20, 0];
        emit_fd(&mut b3, 0x5f); // f64x2.promote_low_f32x4
        emit_fd(&mut b3, 0xef); // f64x2.sqrt
        emit_fd(&mut b3, 0x5e); // f32x4.demote_f64x2_zero

        // func 4: (v128) -> (v128) f64x2.convert_low_i32x4_u -> i32x4.trunc_sat_f64x2_u_zero
        let mut b4 = vec![0x20, 0];
        emit_fd(&mut b4, 0xff); // f64x2.convert_low_i32x4_u
        emit_fd(&mut b4, 0xfd); // i32x4.trunc_sat_f64x2_u_zero

        // func 5: (v128) -> (v128) f64x2.nearest
        let mut b5 = vec![0x20, 0];
        emit_fd(&mut b5, 0x94);

        let bytes = assemble(&[
            section(
                1,
                &vec_bytes(&[
                    func_type(&[0x7b, 0x7b], &[0x7b]),
                    func_type(&[0x7b], &[0x7b]),
                ]),
            ),
            section(
                3,
                &vec_bytes(&[vec![0], vec![0], vec![1], vec![1], vec![1], vec![1]]),
            ),
            section(
                7,
                &vec_bytes(&[
                    export_entry("f32_add_near", 0, 0),
                    export_entry("f32_pmin", 0, 1),
                    export_entry("trunc_sat_s", 0, 2),
                    export_entry("promote_sqrt_demote", 0, 3),
                    export_entry("u32_f64_roundtrip", 0, 4),
                    export_entry("f64_near", 0, 5),
                ]),
            ),
            section(
                10,
                &vec_bytes(&[
                    body_bytes(&[], &b0),
                    body_bytes(&[], &b1),
                    body_bytes(&[], &b2),
                    body_bytes(&[], &b3),
                    body_bytes(&[], &b4),
                    body_bytes(&[], &b5),
                ]),
            ),
        ]);
        let m = Module::instantiate(&bytes).expect("instantiate simd float module");

        // ties-to-even: 2.5 -> 2.0, 3.5 -> 4.0, -2.5 -> -2.0, 1.25 -> 1.0
        let fa = Val::V128(pack_f32([2.0, 3.0, -2.0, 1.0]));
        let fb = Val::V128(pack_f32([0.5, 0.5, -0.5, 0.25]));
        assert_eq!(
            m.call("f32_add_near", &[fa, fb]).unwrap(),
            vec![Val::V128(pack_f32([2.0, 4.0, -2.0, 1.0]))]
        );

        // pmin(a, b) = (b < a) ? b : a -> pmin(5.0, nan) == 5.0; pmin(nan, 5.0) == nan
        let pa = Val::V128(pack_f32([5.0, 1.0, 5.0, f32::NAN]));
        let pb = Val::V128(pack_f32([2.0, 3.0, f32::NAN, 5.0]));
        let Val::V128(p_out) = m.call("f32_pmin", &[pa, pb]).unwrap()[0] else {
            panic!("expected v128");
        };
        let p_lanes = lanes_f32(p_out);
        assert_eq!(p_lanes[0], 2.0);
        assert_eq!(p_lanes[1], 1.0);
        assert_eq!(p_lanes[2], 5.0);
        assert!(p_lanes[3].is_nan());

        // trunc_sat_f32x4_s clamps nan -> 0, +inf -> i32 max, -inf -> i32 min
        let ts = Val::V128(pack_f32([
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            -42.9,
        ]));
        assert_eq!(
            m.call("trunc_sat_s", &[ts]).unwrap(),
            vec![Val::V128(pack_i32([0, i32::MAX, i32::MIN, -42]))]
        );

        // promote_low_f32x4([9.0, 16.0, 99.0, 88.0]) -> sqrt -> demote_zero -> [3.0, 4.0, 0.0, 0.0]
        let ps = Val::V128(pack_f32([9.0, 16.0, 99.0, 88.0]));
        assert_eq!(
            m.call("promote_sqrt_demote", &[ps]).unwrap(),
            vec![Val::V128(pack_f32([3.0, 4.0, 0.0, 0.0]))]
        );

        // u32 -> f64 -> trunc_sat_u_zero preserves full u32 max in lower 2 lanes and zeroes upper 2
        let rt = Val::V128(pack_i32([-1, 123_456, 777, 888]));
        assert_eq!(
            m.call("u32_f64_roundtrip", &[rt]).unwrap(),
            vec![Val::V128(pack_i32([-1, 123_456, 0, 0]))]
        );

        // f64x2.nearest ties-to-even
        assert_eq!(
            m.call("f64_near", &[Val::V128(pack_f64([4.5, 5.5]))])
                .unwrap(),
            vec![Val::V128(pack_f64([4.0, 6.0]))]
        );
    }

    #[test]
    fn simd_validation_rejects_bad_lanes_alignment_unknown_ops_and_respects_fuel() {
        // 1. shuffle lane >= 32 rejected
        let mut bad_shuf = vec![0x20, 0, 0x20, 1];
        emit_fd(&mut bad_shuf, 0x0d);
        bad_shuf.extend_from_slice(&[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 32]);
        let m_shuf = assemble(&[
            section(1, &vec_bytes(&[func_type(&[0x7b, 0x7b], &[0x7b])])),
            section(3, &vec_bytes(&[vec![0]])),
            section(10, &vec_bytes(&[body_bytes(&[], &bad_shuf)])),
        ]);
        assert!(
            Module::instantiate(&m_shuf)
                .err()
                .expect("bad shuffle lane")
                .contains("lane index")
        );

        // 2. extract_lane out of range (i32x4 lane 4) rejected
        let mut bad_lane = vec![0x20, 0];
        emit_fd(&mut bad_lane, 0x1b);
        bad_lane.push(4);
        let m_lane = assemble(&[
            section(1, &vec_bytes(&[func_type(&[0x7b], &[0x7f])])),
            section(3, &vec_bytes(&[vec![0]])),
            section(10, &vec_bytes(&[body_bytes(&[], &bad_lane)])),
        ]);
        assert!(
            Module::instantiate(&m_lane)
                .err()
                .expect("bad extract lane")
                .contains("lane index")
        );

        // 3. v128.load alignment > 4 rejected
        let mut bad_align = vec![0x41, 0];
        emit_fd(&mut bad_align, 0x00);
        bad_align.extend_from_slice(&[5, 0]);
        let m_align = assemble(&[
            section(1, &vec_bytes(&[func_type(&[], &[0x7b])])),
            section(3, &vec_bytes(&[vec![0]])),
            section(5, &vec_bytes(&[vec![0x00, 1]])),
            section(10, &vec_bytes(&[body_bytes(&[], &bad_align)])),
        ]);
        assert!(
            Module::instantiate(&m_align)
                .err()
                .expect("bad v128.load alignment")
                .contains("alignment")
        );

        // 4. reserved/unknown 0xfd sub-opcodes (0x9a, 0x100) rejected
        for bad_op in [0x9au32, 0xa2, 0x100] {
            let mut body = vec![0x20, 0];
            emit_fd(&mut body, bad_op);
            let bin = assemble(&[
                section(1, &vec_bytes(&[func_type(&[0x7b], &[0x7b])])),
                section(3, &vec_bytes(&[vec![0]])),
                section(10, &vec_bytes(&[body_bytes(&[], &body)])),
            ]);
            assert!(
                Module::instantiate(&bin)
                    .err()
                    .expect("unknown 0xfd op")
                    .contains("0xfd")
            );
        }

        // 5. infinite simd loop traps cleanly on fuel exhaustion
        let mut spin_simd = vec![0x03, 0x40, 0x20, 0, 0x20, 0];
        emit_fd(&mut spin_simd, 0xae); // i32x4.add
        spin_simd.extend_from_slice(&[0x21, 0, 0x0c, 0, 0x0b]);
        let m_spin = assemble(&[
            section(1, &vec_bytes(&[func_type(&[0x7b], &[])])),
            section(3, &vec_bytes(&[vec![0]])),
            section(7, &vec_bytes(&[export_entry("spin_simd", 0, 0)])),
            section(10, &vec_bytes(&[body_bytes(&[], &spin_simd)])),
        ]);
        let inst = Module::instantiate(&m_spin).expect("instantiate spin_simd");
        assert!(
            inst.call_with_fuel("spin_simd", &[Val::V128([1; 16])], 100)
                .unwrap_err()
                .contains("fuel exhausted")
        );
    }

    #[test]
    fn wasm2_multi_table_ref_bounds_aliasing_and_atomic_trap_safety() {
        let shared_table = Rc::new(RefCell::new(
            Table::new_typed(
                ValueType::FuncRef,
                Limits {
                    min: 4,
                    max: Some(6),
                },
            )
            .expect("shared table"),
        ));
        let mut imports = Imports::default();
        imports.add_table("env", "t0", Rc::clone(&shared_table));
        imports.add_table("env", "t1", Rc::clone(&shared_table));

        // types: 0: (i32)->(i32), 1: (i32, i32, i32)->(), 2: (i32, i32)->(i32),
        //        3: (i32)->(i32), 4: (externref, i32, i32)->(), 5: (i32)->(externref), 6: ()->(i32)
        let types = section(
            1,
            &vec_bytes(&[
                func_type(&[0x7f], &[0x7f]),
                func_type(&[0x7f, 0x7f, 0x7f], &[]),
                func_type(&[0x7f, 0x7f], &[0x7f]),
                func_type(&[0x6f, 0x7f, 0x7f], &[]),
                func_type(&[0x7f], &[0x6f]),
                func_type(&[], &[0x7f]),
            ]),
        );
        let encode_name = |s: &str| -> Vec<u8> {
            let mut out = vec![s.len() as u8];
            out.extend_from_slice(s.as_bytes());
            out
        };
        let import_sec = section(
            2,
            &vec_bytes(&[
                // env.t0: funcref [4..6]
                [
                    encode_name("env"),
                    encode_name("t0"),
                    vec![0x01, 0x70, 0x01, 4, 6],
                ]
                .concat(),
                // env.t1: funcref [4..6] (aliases env.t0)
                [
                    encode_name("env"),
                    encode_name("t1"),
                    vec![0x01, 0x70, 0x01, 4, 6],
                ]
                .concat(),
            ]),
        );
        // defined tables:
        // table 2: funcref [2..4]
        // table 3: externref [2..3]
        // table 4: externref [2..4]
        let tables = section(
            4,
            &vec_bytes(&[
                vec![0x70, 0x01, 2, 4],
                vec![0x6f, 0x01, 2, 3],
                vec![0x6f, 0x01, 2, 4],
            ]),
        );
        // funcs:
        // 0: f0(x)=x+1, 1: f1(x)=x+2, 2: f2(x)=x+3 (type 0)
        // 3: copy_alias(d,s,n) -> table.copy 0 1 (type 1)
        // 4: copy_0_to_2(d,s,n) -> table.copy 2 0 (type 1)
        // 5: init_passive(d,s,n) -> table.init seg=1 tbl=2 (type 1)
        // 6: init_active(d,s,n) -> table.init seg=0 tbl=2 (type 1)
        // 7: init_decl(d,s,n) -> table.init seg=2 tbl=2 (type 1)
        // 8: drop_passive() -> elem.drop 1; return 0 (type 5)
        // 9: fill_t2(d,n) -> table.fill 2 with ref.func 2 (type 2 -> returns table.size 2)
        // 10: grow_t0(delta) -> table.grow 0 (ref.null funcref, delta) (type 0)
        // 11: call_t1(idx, arg) -> call_indirect type 0 table 1 (type 2)
        // 12: call_t2(idx, arg) -> call_indirect type 0 table 2 (type 2)
        // 13: call_t2_bad_sig(idx, arg) -> call_indirect type 5 (()->i32) table 2 (type 2)
        // 14: fill_ext3(ref, d, n) -> table.fill 3 (type 3)
        // 15: copy_ext3_to_4(d, s, n) -> table.copy 4 3 (type 1)
        // 16: get_ext4(idx) -> table.get 4 (type 4)
        // 17: get_t0_null(idx) -> ref.is_null (table.get 0 idx) (type 0)
        let funcs = section(
            3,
            &vec_bytes(&[
                vec![0],
                vec![0],
                vec![0],
                vec![1],
                vec![1],
                vec![1],
                vec![1],
                vec![1],
                vec![5],
                vec![2],
                vec![0],
                vec![2],
                vec![2],
                vec![2],
                vec![3],
                vec![1],
                vec![4],
                vec![0],
            ]),
        );
        let exports = section(
            7,
            &vec_bytes(&[
                export_entry("copy_alias", 0, 3),
                export_entry("copy_0_to_2", 0, 4),
                export_entry("init_passive", 0, 5),
                export_entry("init_active", 0, 6),
                export_entry("init_decl", 0, 7),
                export_entry("drop_passive", 0, 8),
                export_entry("fill_t2", 0, 9),
                export_entry("grow_t0", 0, 10),
                export_entry("call_t1", 0, 11),
                export_entry("call_t2", 0, 12),
                export_entry("call_t2_bad_sig", 0, 13),
                export_entry("fill_ext3", 0, 14),
                export_entry("copy_ext3_to_4", 0, 15),
                export_entry("get_ext4", 0, 16),
                export_entry("get_t0_null", 0, 17),
            ]),
        );
        // elem 0: active on table 0 offset 0 = [func 0, func 1, func 2]
        // elem 1: passive = [func 2, func 0]
        // elem 2: declarative = [func 2]
        let elems = section(
            9,
            &vec_bytes(&[
                vec![0, 0x41, 0, 0x0b, 3, 0, 1, 2],
                vec![1, 0x00, 2, 2, 0],
                vec![3, 0x00, 1, 2],
            ]),
        );
        let code = section(
            10,
            &vec_bytes(&[
                body_bytes(&[], &[0x20, 0, 0x41, 1, 0x6a]),
                body_bytes(&[], &[0x20, 0, 0x41, 2, 0x6a]),
                body_bytes(&[], &[0x20, 0, 0x41, 3, 0x6a]),
                body_bytes(&[], &[0x20, 0, 0x20, 1, 0x20, 2, 0xfc, 14, 0, 1]),
                body_bytes(&[], &[0x20, 0, 0x20, 1, 0x20, 2, 0xfc, 14, 2, 0]),
                body_bytes(&[], &[0x20, 0, 0x20, 1, 0x20, 2, 0xfc, 12, 1, 2]),
                body_bytes(&[], &[0x20, 0, 0x20, 1, 0x20, 2, 0xfc, 12, 0, 2]),
                body_bytes(&[], &[0x20, 0, 0x20, 1, 0x20, 2, 0xfc, 12, 2, 2]),
                body_bytes(&[], &[0xfc, 13, 1, 0x41, 0]),
                body_bytes(&[], &[0x20, 0, 0xd2, 2, 0x20, 1, 0xfc, 17, 2, 0xfc, 16, 2]),
                body_bytes(&[], &[0xd0, 0x70, 0x20, 0, 0xfc, 15, 0]),
                body_bytes(&[], &[0x20, 1, 0x20, 0, 0x11, 0, 1]),
                body_bytes(&[], &[0x20, 1, 0x20, 0, 0x11, 0, 2]),
                body_bytes(&[], &[0x20, 0, 0x11, 5, 2, 0x20, 1, 0x6a]),
                body_bytes(&[], &[0x20, 1, 0x20, 0, 0x20, 2, 0xfc, 17, 3]),
                body_bytes(&[], &[0x20, 0, 0x20, 1, 0x20, 2, 0xfc, 14, 4, 3]),
                body_bytes(&[], &[0x20, 0, 0x25, 4]),
                body_bytes(&[], &[0x20, 0, 0x25, 0, 0xd1]),
            ]),
        );

        let bin = assemble(&[types, import_sec, funcs, tables, exports, elems, code]);
        let m = Module::instantiate_with_imports(&bin, &imports).expect("instantiate multi-table");

        // overlapping table.copy across aliased imported tables (0 <- 1, forward d > s)
        // before: [f0, f1, f2, null] -> copy d=1, s=0, n=3 -> [f0, f0, f1, f2]
        m.call("copy_alias", &[Val::I32(1), Val::I32(0), Val::I32(3)])
            .expect("overlapping aliased table.copy must not panic");
        assert_eq!(
            m.call("call_t1", &[Val::I32(0), Val::I32(10)]).unwrap(),
            vec![Val::I32(11)]
        );
        assert_eq!(
            m.call("call_t1", &[Val::I32(1), Val::I32(10)]).unwrap(),
            vec![Val::I32(11)]
        );
        assert_eq!(
            m.call("call_t1", &[Val::I32(2), Val::I32(10)]).unwrap(),
            vec![Val::I32(12)]
        );
        assert_eq!(
            m.call("call_t1", &[Val::I32(3), Val::I32(10)]).unwrap(),
            vec![Val::I32(13)]
        );

        // overlapping backward copy (d < s): copy d=0, s=1, n=3 -> [f0, f1, f2, f2]
        m.call("copy_alias", &[Val::I32(0), Val::I32(1), Val::I32(3)])
            .expect("overlapping aliased backward copy");
        assert_eq!(
            m.call("call_t1", &[Val::I32(1), Val::I32(10)]).unwrap(),
            vec![Val::I32(12)]
        );
        assert_eq!(
            m.call("call_t1", &[Val::I32(2), Val::I32(10)]).unwrap(),
            vec![Val::I32(13)]
        );

        // zero-length bounds at exact end succeed, 1 past end traps without mutating table
        m.call("copy_alias", &[Val::I32(4), Val::I32(4), Val::I32(0)])
            .expect("zero-len copy at table end succeeds");
        assert!(
            m.call("copy_alias", &[Val::I32(5), Val::I32(0), Val::I32(0)])
                .unwrap_err()
                .contains("out of bounds")
        );
        // u32 wraparound d = u32::MAX, n = 1 must trap atomically
        assert!(
            m.call("copy_alias", &[Val::I32(-1), Val::I32(0), Val::I32(1)])
                .unwrap_err()
                .contains("out of bounds")
        );
        assert_eq!(
            m.call("call_t1", &[Val::I32(0), Val::I32(10)]).unwrap(),
            vec![Val::I32(11)]
        );

        // active & declarative segments are implicitly dropped: n=0 s=0 ok, n=1 or s=1 traps
        m.call("init_active", &[Val::I32(0), Val::I32(0), Val::I32(0)])
            .expect("zero-len active init ok");
        assert!(
            m.call("init_active", &[Val::I32(0), Val::I32(0), Val::I32(1)])
                .unwrap_err()
                .contains("out of bounds")
        );
        m.call("init_decl", &[Val::I32(0), Val::I32(0), Val::I32(0)])
            .expect("zero-len declarative init ok");
        assert!(
            m.call("init_decl", &[Val::I32(0), Val::I32(1), Val::I32(0)])
                .unwrap_err()
                .contains("out of bounds")
        );

        // passive init, atomic oob trap check, then elem.drop
        m.call("init_passive", &[Val::I32(0), Val::I32(0), Val::I32(2)])
            .expect("passive init into table 2");
        assert_eq!(
            m.call("call_t2", &[Val::I32(0), Val::I32(10)]).unwrap(),
            vec![Val::I32(13)]
        );
        assert_eq!(
            m.call("call_t2", &[Val::I32(1), Val::I32(10)]).unwrap(),
            vec![Val::I32(11)]
        );
        // oob table.fill must leave table 2 untouched
        assert!(
            m.call("fill_t2", &[Val::I32(1), Val::I32(2)])
                .unwrap_err()
                .contains("out of bounds")
        );
        assert_eq!(
            m.call("call_t2", &[Val::I32(1), Val::I32(10)]).unwrap(),
            vec![Val::I32(11)]
        );
        // signature mismatch and oob indirect calls on table 2 trap cleanly
        assert!(
            m.call("call_t2_bad_sig", &[Val::I32(0), Val::I32(1)])
                .unwrap_err()
                .contains("signature mismatch")
        );
        assert!(
            m.call("call_t2", &[Val::I32(9), Val::I32(1)])
                .unwrap_err()
                .contains("out of bounds")
        );
        m.call("drop_passive", &[]).unwrap();
        assert!(
            m.call("init_passive", &[Val::I32(0), Val::I32(0), Val::I32(1)])
                .unwrap_err()
                .contains("out of bounds")
        );

        // table.grow boundaries: delta=0, grow to max=6, exceed max (-1), u32::MAX overflow (-1)
        assert_eq!(
            m.call("grow_t0", &[Val::I32(0)]).unwrap(),
            vec![Val::I32(4)]
        );
        assert_eq!(
            m.call("grow_t0", &[Val::I32(2)]).unwrap(),
            vec![Val::I32(4)]
        );
        assert_eq!(
            m.call("grow_t0", &[Val::I32(1)]).unwrap(),
            vec![Val::I32(-1)]
        );
        assert_eq!(
            m.call("grow_t0", &[Val::I32(-1)]).unwrap(),
            vec![Val::I32(-1)]
        );
        // newly grown slot 5 is null -> ref.is_null=1 and call_indirect traps uninitialized
        assert_eq!(
            m.call("get_t0_null", &[Val::I32(5)]).unwrap(),
            vec![Val::I32(1)]
        );
        assert!(
            m.call("call_t1", &[Val::I32(5), Val::I32(1)])
                .unwrap_err()
                .contains("uninitialized")
        );
        assert!(
            m.call("get_t0_null", &[Val::I32(6)])
                .unwrap_err()
                .contains("out of bounds")
        );

        // externref multi-table fill + cross-table copy + oob trap atomicity
        m.call(
            "fill_ext3",
            &[Val::ExternRef(Some(555)), Val::I32(0), Val::I32(2)],
        )
        .unwrap();
        m.call("copy_ext3_to_4", &[Val::I32(0), Val::I32(0), Val::I32(2)])
            .unwrap();
        assert_eq!(
            m.call("get_ext4", &[Val::I32(1)]).unwrap(),
            vec![Val::ExternRef(Some(555))]
        );
        assert!(
            m.call("copy_ext3_to_4", &[Val::I32(1), Val::I32(0), Val::I32(2)])
                .unwrap_err()
                .contains("out of bounds")
        );
        assert_eq!(
            m.call("get_ext4", &[Val::I32(1)]).unwrap(),
            vec![Val::ExternRef(Some(555))]
        );

        // atomic instantiation rollback: active elem 0 valid on imported table, elem 1 oob on table 1
        let untouched = Rc::new(RefCell::new(
            Table::new_typed(
                ValueType::FuncRef,
                Limits {
                    min: 2,
                    max: Some(2),
                },
            )
            .unwrap(),
        ));
        let mut rollback_imports = Imports::default();
        rollback_imports.add_table("env", "t", Rc::clone(&untouched));
        let rollback_bin = assemble(&[
            section(1, &vec_bytes(&[func_type(&[], &[])])),
            section(
                2,
                &vec_bytes(&[[
                    encode_name("env"),
                    encode_name("t"),
                    vec![0x01, 0x70, 0x01, 2, 2],
                ]
                .concat()]),
            ),
            section(3, &vec_bytes(&[vec![0]])),
            section(4, &vec_bytes(&[vec![0x70, 0x01, 1, 1]])),
            section(
                9,
                &vec_bytes(&[
                    vec![0, 0x41, 0, 0x0b, 1, 0],
                    vec![2, 1, 0x41, 1, 0x0b, 0x00, 1, 0],
                ]),
            ),
            section(10, &vec_bytes(&[body_bytes(&[], &[])])),
        ]);
        assert!(
            Module::instantiate_with_imports(&rollback_bin, &rollback_imports)
                .err()
                .expect("oob active elem")
                .contains("out of bounds")
        );
        assert_eq!(
            untouched.borrow().elements,
            vec![Val::FuncRef(None), Val::FuncRef(None)],
            "failed instantiation must leave imported table unmodified"
        );
    }

    #[test]
    fn wasm2_simd_memory_bounds_wraparound_and_select_trap_safety() {
        let mut load16 = vec![0x20, 0];
        emit_fd(&mut load16, 0x00);
        load16.extend_from_slice(&[0, 0]);

        let mut store16 = vec![0x20, 0, 0x20, 1];
        emit_fd(&mut store16, 0x0b);
        store16.extend_from_slice(&[0, 0]);

        // load16_off1: v128.load offset=1 align=0 (tests base=-1 + offset=1 wraparound)
        let mut load16_off1 = vec![0x20, 0];
        emit_fd(&mut load16_off1, 0x00);
        load16_off1.extend_from_slice(&[0, 1]);

        let mut load64_zero = vec![0x20, 0];
        emit_fd(&mut load64_zero, 0x5d);
        load64_zero.extend_from_slice(&[0, 0]);

        let mut load32_lane = vec![0x20, 0, 0x20, 1];
        emit_fd(&mut load32_lane, 0x56);
        load32_lane.extend_from_slice(&[0, 0, 3]);

        let mut store8_lane_off1 = vec![0x20, 0, 0x20, 1];
        emit_fd(&mut store8_lane_off1, 0x58);
        store8_lane_off1.extend_from_slice(&[0, 1, 15]);

        let mut swizzle = vec![0x20, 0, 0x20, 1];
        emit_fd(&mut swizzle, 0x0e);

        // untyped select (0x1b) is valid on v128 in wasm 2.0
        let v128_sel = vec![0x20, 0, 0x20, 1, 0x20, 2, 0x1b];

        let bin = assemble(&[
            section(
                1,
                &vec_bytes(&[
                    func_type(&[0x7f], &[0x7b]),
                    func_type(&[0x7f, 0x7b], &[]),
                    func_type(&[0x7f, 0x7b], &[0x7b]),
                    func_type(&[0x7b, 0x7b], &[0x7b]),
                    func_type(&[0x7b, 0x7b, 0x7f], &[0x7b]),
                ]),
            ),
            section(
                3,
                &vec_bytes(&[
                    vec![0],
                    vec![1],
                    vec![0],
                    vec![0],
                    vec![2],
                    vec![1],
                    vec![3],
                    vec![4],
                ]),
            ),
            section(5, &vec_bytes(&[vec![0x01, 1, 1]])),
            section(
                7,
                &vec_bytes(&[
                    export_entry("load16", 0, 0),
                    export_entry("store16", 0, 1),
                    export_entry("load16_off1", 0, 2),
                    export_entry("load64_zero", 0, 3),
                    export_entry("load32_lane", 0, 4),
                    export_entry("store8_lane_off1", 0, 5),
                    export_entry("swizzle", 0, 6),
                    export_entry("v128_sel", 0, 7),
                ]),
            ),
            section(
                10,
                &vec_bytes(&[
                    body_bytes(&[], &load16),
                    body_bytes(&[], &store16),
                    body_bytes(&[], &load16_off1),
                    body_bytes(&[], &load64_zero),
                    body_bytes(&[], &load32_lane),
                    body_bytes(&[], &store8_lane_off1),
                    body_bytes(&[], &swizzle),
                    body_bytes(&[], &v128_sel),
                ]),
            ),
        ]);
        let m = Module::instantiate(&bin).expect("instantiate simd bounds module");

        let pat = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
        // exact end of 64KiB page: 65520 + 16 == 65536 succeeds; 65521 traps
        m.call("store16", &[Val::I32(65_520), Val::V128(pat)])
            .expect("store16 at exact page boundary");
        assert_eq!(
            m.call("load16", &[Val::I32(65_520)]).unwrap(),
            vec![Val::V128(pat)]
        );
        assert!(
            m.call("load16", &[Val::I32(65_521)])
                .unwrap_err()
                .contains("out of bounds")
        );
        assert!(
            m.call("store16", &[Val::I32(65_521), Val::V128([0xff; 16])])
                .unwrap_err()
                .contains("out of bounds")
        );
        // atomic trap safety: boundary bytes remain untouched after failed store16
        assert_eq!(
            m.call("load16", &[Val::I32(65_520)]).unwrap(),
            vec![Val::V128(pat)]
        );

        // v128.load64_zero at 65528 succeeds (zeros upper 8 bytes); 65529 traps
        assert_eq!(
            m.call("load64_zero", &[Val::I32(65_528)]).unwrap(),
            vec![Val::V128([
                9, 10, 11, 12, 13, 14, 15, 16, 0, 0, 0, 0, 0, 0, 0, 0
            ])]
        );
        assert!(
            m.call("load64_zero", &[Val::I32(65_529)])
                .unwrap_err()
                .contains("out of bounds")
        );

        // v128.load32_lane at 65532 succeeds; 65533 traps
        assert_eq!(
            m.call("load32_lane", &[Val::I32(65_532), Val::V128([0; 16])])
                .unwrap(),
            vec![Val::V128([
                0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 13, 14, 15, 16
            ])]
        );
        assert!(
            m.call("load32_lane", &[Val::I32(65_533), Val::V128([0; 16])])
                .unwrap_err()
                .contains("out of bounds")
        );

        // 32-bit effective address wraparound (-1 + 1 == 2^32) must trap and leave addr 0 untouched
        assert!(
            m.call("load16_off1", &[Val::I32(-1)])
                .unwrap_err()
                .contains("out of bounds")
        );
        assert!(
            m.call("store8_lane_off1", &[Val::I32(-1), Val::V128([0xaa; 16])])
                .unwrap_err()
                .contains("out of bounds")
        );
        assert_eq!(
            m.call("load16", &[Val::I32(0)]).unwrap(),
            vec![Val::V128([0; 16])]
        );

        // i8x16.swizzle out-of-range indices >= 16 produce 0 without panicking
        let idx = [0, 15, 16, 17, 31, 64, 127, 128, 200, 255, 1, 2, 3, 4, 5, 6];
        assert_eq!(
            m.call("swizzle", &[Val::V128(pat), Val::V128(idx)])
                .unwrap(),
            vec![Val::V128([1, 16, 0, 0, 0, 0, 0, 0, 0, 0, 2, 3, 4, 5, 6, 7])]
        );

        // untyped select on v128 works
        assert_eq!(
            m.call(
                "v128_sel",
                &[Val::V128(pat), Val::V128([0x55; 16]), Val::I32(0)]
            )
            .unwrap(),
            vec![Val::V128([0x55; 16])]
        );

        // validation: v128.load without memory and typed select with != 1 types fail
        let no_mem = assemble(&[
            section(1, &vec_bytes(&[func_type(&[0x7f], &[0x7b])])),
            section(3, &vec_bytes(&[vec![0]])),
            section(10, &vec_bytes(&[body_bytes(&[], &load16)])),
        ]);
        assert!(
            Module::instantiate(&no_mem)
                .err()
                .expect("simd load without memory")
                .contains("memory")
        );
        let bad_sel_arity = assemble(&[
            section(1, &vec_bytes(&[func_type(&[0x7f, 0x7f, 0x7f], &[0x7f])])),
            section(3, &vec_bytes(&[vec![0]])),
            section(
                10,
                &vec_bytes(&[body_bytes(
                    &[],
                    &[0x20, 0, 0x20, 1, 0x20, 2, 0x1c, 2, 0x7f, 0x7f],
                )]),
            ),
        ]);
        assert!(
            Module::instantiate(&bad_sel_arity)
                .err()
                .expect("typed select with 2 types")
                .contains("one value type")
        );
    }
    type TestFunc<'a> = (&'a str, &'a [u8], &'a [u8], Vec<u8>);

    // a module over one memory, defined or imported as env.mem, exporting each function
    fn memory_module(memory: &[u8], imported: bool, funcs: &[TestFunc<'_>]) -> Vec<u8> {
        let index = |i: usize| {
            let mut out = Vec::new();
            leb_u32(i as u32, &mut out);
            out
        };
        let types: Vec<_> = funcs.iter().map(|f| func_type(f.1, f.2)).collect();
        let mut sections = vec![section(1, &vec_bytes(&types))];
        if imported {
            let mut import = name_bytes("env");
            import.extend(name_bytes("mem"));
            import.push(0x02);
            import.extend_from_slice(memory);
            sections.push(section(2, &vec_bytes(&[import])));
        }
        let indices: Vec<_> = (0..funcs.len()).map(index).collect();
        sections.push(section(3, &vec_bytes(&indices)));
        if !imported {
            sections.push(section(5, &vec_bytes(&[memory.to_vec()])));
        }
        let exports: Vec<_> = funcs
            .iter()
            .enumerate()
            .map(|(i, f)| export_entry(f.0, 0, i as u32))
            .collect();
        sections.push(section(7, &vec_bytes(&exports)));
        let bodies: Vec<_> = funcs.iter().map(|f| body_bytes(&[], &f.3)).collect();
        sections.push(section(10, &vec_bytes(&bodies)));
        assemble(&sections)
    }

    const I32: u8 = 0x7f;
    const I64: u8 = 0x7e;
    const SHARED_ONE_PAGE: [u8; 3] = [0x03, 1, 1];

    #[test]
    fn integer_inputs_and_writes_preserve_stack_order_across_control_boundaries() {
        let inputs = |index, value| {
            [
                vec![0x20, index],
                vec![0x41, value],
                vec![0x02, I32, 0x20, index, 0x0b],
            ]
        };
        let run = |code| {
            let bytes = memory_module(&[0, 1], false, &[("f", &[I32, I32], &[I32], code)]);
            let m = Module::instantiate(&bytes).unwrap();
            m.call("f", &[Val::I32(19), Val::I32(7)]).unwrap()
        };
        for a in inputs(0, 19) {
            for b in inputs(1, 7) {
                for write in [
                    vec![],
                    vec![0x21, 0, 0x20, 0],
                    vec![0x22, 1, 0x22, 0, 0x1a, 0x20, 1],
                ] {
                    let sub = [a.as_slice(), &b, &[0x6b], &write].concat();
                    assert_eq!(run(sub), [Val::I32(12)]);
                }
                let store = [a.as_slice(), &b, &[0x36, 0, 3], &a, &[0x28, 0, 3]].concat();
                assert_eq!(run(store), [Val::I32(7)]);
            }
        }
    }

    #[test]
    fn reused_call_frames_reset_local_values() {
        let increment = body_bytes(&[(1, I32)], &[0x20, 0, 0x41, 1, 0x6a, 0x22, 0, 0x0f]);
        let caller = body_bytes(&[], &[0x10, 0, 0x10, 0, 0x6a]);
        let bytes = assemble(&[
            section(1, &vec_bytes(&[func_type(&[], &[I32])])),
            section(3, &[2, 0, 0]),
            section(7, &vec_bytes(&[export_entry("sum", 0, 1)])),
            section(10, &vec_bytes(&[increment, caller])),
        ]);
        let m = Module::instantiate(&bytes).unwrap();
        assert_eq!(m.call("sum", &[]).unwrap(), [Val::I32(2)]);
    }

    fn thread_funcs() -> Vec<TestFunc<'static>> {
        vec![
            ("load8", &[I32], &[I32], vec![0x20, 0, 0xfe, 0x12, 0, 0]),
            ("load16", &[I32], &[I32], vec![0x20, 0, 0xfe, 0x13, 1, 0]),
            (
                "store64",
                &[I32, I64],
                &[],
                vec![0x20, 0, 0x20, 1, 0xfe, 0x18, 3, 0],
            ),
            (
                "wait32",
                &[I32, I32, I64],
                &[I32],
                vec![0x20, 0, 0x20, 1, 0x20, 2, 0xfe, 0x01, 2, 0],
            ),
            (
                "wait64",
                &[I32, I64, I64],
                &[I32],
                vec![0x20, 0, 0x20, 1, 0x20, 2, 0xfe, 0x02, 3, 0],
            ),
            (
                "notify",
                &[I32, I32],
                &[I32],
                vec![0x20, 0, 0x20, 1, 0xfe, 0x00, 2, 0],
            ),
            ("fence", &[], &[], vec![0xfe, 0x03, 0]),
            ("grow", &[I32], &[I32], vec![0x20, 0, 0x40, 0]),
            ("size", &[], &[I32], vec![0x3f, 0]),
            ("load32", &[I32], &[I32], vec![0x20, 0, 0x28, 2, 0]),
            (
                "store32",
                &[I32, I32],
                &[],
                vec![0x20, 0, 0x20, 1, 0x36, 2, 0],
            ),
            (
                "fill",
                &[I32, I32, I32],
                &[],
                vec![0x20, 0, 0x20, 1, 0x20, 2, 0xfc, 0x0b, 0],
            ),
            (
                "copy",
                &[I32, I32, I32],
                &[],
                vec![0x20, 0, 0x20, 1, 0x20, 2, 0xfc, 0x0a, 0, 0],
            ),
            // adds one to the word at 0, atomically, as many times as its argument says
            (
                "add_loop",
                &[I32],
                &[],
                vec![
                    0x03, 0x40, 0x41, 0, 0x41, 1, 0xfe, 0x1e, 2, 0, 0x1a, 0x20, 0, 0x41, 1, 0x6b,
                    0x22, 0, 0x0d, 0, 0x0b,
                ],
            ),
            (
                "spin",
                &[],
                &[],
                vec![
                    0x03, 0x40, 0x41, 0, 0x41, 1, 0xfe, 0x1e, 2, 0, 0x1a, 0x0c, 0, 0x0b,
                ],
            ),
        ]
    }

    #[test]
    fn every_atomic_access_matches_its_plain_form_on_shared_and_unshared_memory() {
        let families = [
            (0x10, AtomicOp::Load),
            (0x17, AtomicOp::Store),
            (0x1e, AtomicOp::Add),
            (0x25, AtomicOp::Sub),
            (0x2c, AtomicOp::And),
            (0x33, AtomicOp::Or),
            (0x3a, AtomicOp::Xor),
            (0x41, AtomicOp::Exchange),
            (0x48, AtomicOp::CompareExchange),
        ];
        let forms = [
            (false, 4usize),
            (true, 8),
            (false, 1),
            (false, 2),
            (true, 1),
            (true, 2),
            (true, 4),
        ];
        let mut ops = Vec::new();
        for (first, op) in families {
            for (form, (wide, width)) in forms.into_iter().enumerate() {
                let mut code = vec![0x20, 0];
                if op != AtomicOp::Load {
                    code.extend([0x20, 1]);
                }
                if op == AtomicOp::CompareExchange {
                    code.extend([0x20, 2]);
                }
                code.extend([0xfe, first + form as u8, width.trailing_zeros() as u8, 0]);
                // a store leaves nothing, so its function hands back the operand
                if op == AtomicOp::Store {
                    code.extend([0x20, 1]);
                }
                ops.push((
                    format!("op{:02x}", first + form as u8),
                    op,
                    wide,
                    width,
                    code,
                ));
            }
        }
        let funcs: Vec<TestFunc<'_>> = ops
            .iter()
            .map(|(name, _, wide, _, code)| {
                let (params, results): (&[u8], &[u8]) = if *wide {
                    (&[I32, I64, I64], &[I64])
                } else {
                    (&[I32, I32, I32], &[I32])
                };
                (name.as_str(), params, results, code.clone())
            })
            .collect();
        assert_eq!(funcs.len(), 63);
        let seed = 0x8877_6655_4433_2211_u64;
        let replacement = 0x0123_4567_89ab_cdef_u64;
        for memory in [&[0x00, 1][..], &SHARED_ONE_PAGE] {
            let m = Module::instantiate(&memory_module(memory, false, &funcs))
                .expect("every atomic instruction validates");
            for (name, op, wide, width, _) in &ops {
                // the second round hands compareExchange the value it will find
                for operand in [0xf0e1_d2c3_b4a5_9687_u64, seed] {
                    let typed = |value: u64| {
                        if *wide {
                            Val::I64(value as i64)
                        } else {
                            Val::I32(value as u32 as i32)
                        }
                    };
                    m.write_memory(0, 16, &seed.to_le_bytes()).unwrap();
                    let mut model = seed.to_le_bytes();
                    let held = plain_atomic(&mut model[..*width], *op, operand, replacement);
                    let expected = if *op == AtomicOp::Store {
                        operand
                    } else {
                        held
                    };
                    let result = m
                        .call(name, &[Val::I32(16), typed(operand), typed(replacement)])
                        .unwrap();
                    assert_eq!(result, vec![typed(expected)], "{name} {op:?} {width}");
                    assert_eq!(m.read_memory(0, 16, 8).unwrap(), model, "{name} {op:?}");
                }
            }
        }
    }

    #[test]
    fn atomic_accesses_trap_when_unaligned_or_out_of_bounds_and_reject_other_alignments() {
        for memory in [&[0x00, 1][..], &SHARED_ONE_PAGE] {
            let m = Module::instantiate(&memory_module(memory, false, &thread_funcs())).unwrap();
            let trap = |name: &str, arguments: &[Val]| m.call(name, arguments).unwrap_err();
            assert_eq!(m.call("load8", &[Val::I32(65535)]), Ok(vec![Val::I32(0)]));
            assert!(trap("load16", &[Val::I32(3)]).contains("unaligned atomic"));
            assert!(trap("store64", &[Val::I32(4), Val::I64(1)]).contains("unaligned atomic"));
            assert!(trap("notify", &[Val::I32(2), Val::I32(1)]).contains("unaligned atomic"));
            let wait = [Val::I32(6), Val::I32(0), Val::I64(0)];
            assert!(trap("wait32", &wait).contains("unaligned atomic"));
            assert!(trap("load8", &[Val::I32(65536)]).contains("out of bounds"));
            assert!(trap("load16", &[Val::I32(-2)]).contains("out of bounds"));
            assert!(trap("store64", &[Val::I32(65536), Val::I64(1)]).contains("out of bounds"));
            assert!(trap("notify", &[Val::I32(65536), Val::I32(1)]).contains("out of bounds"));
            let wait = [Val::I32(65536), Val::I64(0), Val::I64(0)];
            assert!(trap("wait64", &wait).contains("out of bounds"));
            assert_eq!(m.call("fence", &[]), Ok(vec![]));
            let spun = m.call_with_fuel("spin", &[], 500).unwrap_err();
            assert!(spun.contains("fuel exhausted"), "unexpected error: {spun}");
        }
        let invalid = |code: Vec<u8>| {
            Module::instantiate(&memory_module(
                &SHARED_ONE_PAGE,
                false,
                &[("f", &[I32], &[I32], code)],
            ))
            .err()
            .expect("the function must not validate")
        };
        for align in [0, 2] {
            let error = invalid(vec![0x20, 0, 0xfe, 0x13, align, 0]);
            assert!(
                error.contains("atomic alignment"),
                "unexpected error: {error}"
            );
        }
        assert!(invalid(vec![0x20, 0, 0xfe, 0x4f, 2, 0]).contains("0xfe sub-opcode 79"));
        assert!(invalid(vec![0x20, 0, 0xfe, 0x03, 1]).contains("reserved byte"));
        // the operand of a 64-bit store is not an i32
        assert!(
            Module::instantiate(&memory_module(
                &SHARED_ONE_PAGE,
                false,
                &[(
                    "f",
                    &[I32, I32],
                    &[],
                    vec![0x20, 0, 0x20, 1, 0xfe, 0x18, 3, 0]
                )],
            ))
            .is_err()
        );
        let no_memory = assemble(&[
            section(1, &vec_bytes(&[func_type(&[I32], &[I32])])),
            section(3, &vec_bytes(&[vec![0]])),
            section(
                10,
                &vec_bytes(&[body_bytes(&[], &[0x20, 0, 0xfe, 0x10, 2, 0])]),
            ),
        ]);
        assert!(Module::instantiate(&no_memory).is_err());
    }

    #[test]
    fn shared_memory_needs_a_maximum_and_links_only_to_shared_imports() {
        let define = |memory: &[u8]| Module::instantiate(&memory_module(memory, false, &[]));
        assert!(
            define(&[0x02, 1])
                .err()
                .unwrap()
                .contains("must declare a maximum")
        );
        assert!(
            define(&[0x03, 2, 1])
                .err()
                .unwrap()
                .contains("minimum exceeds maximum")
        );
        assert!(
            define(&[0x04, 1])
                .err()
                .unwrap()
                .contains("limits flag 0x04")
        );
        let shared_table = assemble(&[section(4, &vec_bytes(&[vec![0x70, 0x03, 1, 1]]))]);
        assert!(
            Module::instantiate(&shared_table)
                .err()
                .unwrap()
                .contains("limits flag 0x03")
        );
        assert!(Memory::new_shared(Limits { min: 1, max: None }).is_err());

        let limits = Limits {
            min: 1,
            max: Some(2),
        };
        let link = |memory: &[u8], given: Memory| {
            let mut imports = Imports::default();
            imports.add_memory("env", "mem", Rc::new(RefCell::new(given)));
            Module::instantiate_with_imports(
                &memory_module(memory, true, &thread_funcs()),
                &imports,
            )
        };
        let unshared_given = link(&[0x03, 1, 2], Memory::new(limits).unwrap());
        assert!(
            unshared_given
                .err()
                .unwrap()
                .contains("memory sharing incompatible")
        );
        let shared_given = link(&[0x01, 1, 2], Memory::new_shared(limits).unwrap());
        assert!(
            shared_given
                .err()
                .unwrap()
                .contains("memory sharing incompatible")
        );
        let too_small = link(&[0x03, 2, 2], Memory::new_shared(limits).unwrap());
        assert!(
            too_small
                .err()
                .unwrap()
                .contains("memory limits incompatible")
        );

        let m = link(&[0x03, 1, 2], Memory::new_shared(limits).unwrap()).unwrap();
        assert_eq!(m.call("grow", &[Val::I32(1)]), Ok(vec![Val::I32(1)]));
        assert_eq!(m.call("grow", &[Val::I32(1)]), Ok(vec![Val::I32(-1)]));
        assert_eq!(m.call("size", &[]), Ok(vec![Val::I32(2)]));
        // plain and bulk accesses reach the grown page of the shared store
        m.call("store32", &[Val::I32(131068), Val::I32(0x0403_0201)])
            .unwrap();
        m.call("fill", &[Val::I32(8), Val::I32(7), Val::I32(4)])
            .unwrap();
        m.call("copy", &[Val::I32(10), Val::I32(131068), Val::I32(4)])
            .unwrap();
        assert_eq!(
            m.call("load32", &[Val::I32(131068)]),
            Ok(vec![Val::I32(0x0403_0201)])
        );
        assert_eq!(m.read_memory(0, 8, 6).unwrap(), [7, 7, 1, 2, 3, 4]);
        assert!(
            m.call("load32", &[Val::I32(131069)])
                .unwrap_err()
                .contains("out of bounds")
        );
        assert!(
            m.call("fill", &[Val::I32(131070), Val::I32(1), Val::I32(3)])
                .is_err()
        );

        // an active data segment lands in a shared memory the module defines
        let mut data = vec![0x00, 0x41, 3, 0x0b];
        data.extend(vec_bytes(&[vec![9], vec![8]]));
        let with_data = assemble(&[
            section(5, &vec_bytes(&[SHARED_ONE_PAGE.to_vec()])),
            section(11, &vec_bytes(&[data])),
        ]);
        let m = Module::instantiate(&with_data).unwrap();
        assert_eq!(m.read_memory(0, 2, 4).unwrap(), [0, 9, 8, 0]);
    }

    #[test]
    fn waits_trap_on_unshared_memory_and_on_a_thread_that_may_not_block() {
        let unshared = Module::instantiate(&memory_module(&[0x00, 1], false, &thread_funcs()));
        let unshared = unshared.unwrap();
        let wait32 = [Val::I32(8), Val::I32(0), Val::I64(0)];
        let wait64 = [Val::I32(8), Val::I64(0), Val::I64(0)];
        for (name, arguments) in [("wait32", &wait32), ("wait64", &wait64)] {
            let trap = unshared.call(name, arguments).unwrap_err();
            assert!(
                trap.contains("expected shared memory"),
                "unexpected error: {trap}"
            );
        }
        assert_eq!(
            unshared.call("notify", &[Val::I32(8), Val::I32(9)]),
            Ok(vec![Val::I32(0)])
        );
        // a test thread stands for the window thread here, having never asked to block
        let shared = Module::instantiate(&memory_module(&SHARED_ONE_PAGE, false, &thread_funcs()));
        let trap = shared.unwrap().call("wait32", &wait32).unwrap_err();
        assert!(
            trap.contains("cannot block this thread"),
            "unexpected error: {trap}"
        );
    }

    #[test]
    fn threads_share_one_memory_for_atomic_adds_and_wake_each_other() {
        use crate::shared_bytes::allow_blocking;
        use std::sync::atomic::AtomicBool;
        const ADDS: i32 = 20_000;
        let limits = Limits {
            min: 1,
            max: Some(1),
        };
        let store = Memory::new_shared(limits)
            .unwrap()
            .shared_store()
            .expect("a shared memory has a store")
            .clone();
        let bytes = memory_module(&SHARED_ONE_PAGE, true, &thread_funcs());
        let instantiate = |store: &Arc<SharedBytes>| {
            let memory = Memory::from_shared(store.clone(), 1);
            let mut imports = Imports::default();
            imports.add_memory("env", "mem", Rc::new(RefCell::new(memory)));
            Module::instantiate_with_imports(&bytes, &imports).expect("the module links")
        };
        let stop = Arc::new(AtomicBool::new(false));
        std::thread::scope(|scope| {
            let adders: Vec<_> = (0..2)
                .map(|_| {
                    scope.spawn(|| {
                        let m = instantiate(&store);
                        m.call("add_loop", &[Val::I32(ADDS)]).unwrap();
                    })
                })
                .collect();
            for adder in adders {
                adder.join().expect("an adding thread finishes");
            }
            let main = instantiate(&store);
            assert_eq!(
                main.call("load32", &[Val::I32(0)]),
                Ok(vec![Val::I32(2 * ADDS)])
            );

            let sleeper = scope.spawn(|| {
                allow_blocking(stop.clone());
                let m = instantiate(&store);
                // a result is the code the wait left, or the message of its trap
                let wait = |name: &str, addr: i32, expected: Val, timeout: i64| {
                    let arguments = [Val::I32(addr), expected, Val::I64(timeout)];
                    match m.call(name, &arguments).as_deref() {
                        Ok([Val::I32(code)]) => Ok(*code),
                        Ok(other) => Err(format!("unexpected results {other:?}")),
                        Err(trap) => Err(trap.to_string()),
                    }
                };
                // the timed wait sits at an address the other thread never notifies
                let results = [
                    wait("wait32", 8, Val::I32(1), -1),
                    wait("wait64", 16, Val::I64(0), 1_000_000),
                    wait("wait32", 8, Val::I32(0), -1),
                ];
                // only the stop flag ends this last wait
                let stopped = wait("wait64", 8, Val::I64(0), -1);
                (results, stopped)
            });
            while main.call("notify", &[Val::I32(8), Val::I32(1)]) != Ok(vec![Val::I32(1)]) {
                std::thread::sleep(Duration::from_millis(1));
            }
            stop.store(true, Ordering::Release);
            let (results, stopped) = sleeper.join().expect("the sleeping thread finishes");
            assert_eq!(results, [Ok(1), Ok(2), Ok(0)]);
            assert!(stopped.unwrap_err().contains("ended with its thread"));
        });
    }
}
