use super::bigint::BigInt;
use super::object::{JsObject, ObjectClass, ObjectHandle, Property, Slot, new_object};
use super::operations::{is_callable, is_primitive, plain_object, to_int32_number};
use super::realm::{Builder, Native};
use super::*;
use crate::wasm::{
    self, DEFAULT_WASM_FUEL, ExportKind, FuncRef, FuncType, Global, GlobalType, ImportValue,
    Imports, Limits, Memory, MemoryType, Module as WasmCoreModule, Table, TableType, Val,
    ValueType,
};

const SPEC_MAX_MEMORY_PAGES: u32 = 65_536;
const HOST_MAX_MEMORY_PAGES: u32 = 1024;
const HOST_MAX_TABLE_ELEMENTS: u32 = 100_000;
const PAGE_SIZE: usize = 65_536;
const MAX_WASM_BYTES: usize = 16 * 1024 * 1024;
const MAX_WASM_VECTOR: u32 = 100_000;
const MAX_WASM_FUNCTIONS: usize = 10_000;
const MAX_WASM_TABLES: usize = 100;
const JS_HOST_THROW_SENTINEL: &str = "__ceri_wasm_js_throw__";

thread_local! {
    // active runtime pointer for reentrant wasm -> js host callbacks during execution
    static ACTIVE_WASM_RT: Cell<*mut ScriptRuntime> = const { Cell::new(std::ptr::null_mut()) };
}

struct ActiveRuntimeGuard {
    previous: *mut ScriptRuntime,
}

impl ActiveRuntimeGuard {
    fn enter(rt: &mut ScriptRuntime) -> Self {
        let ptr = rt as *mut ScriptRuntime;
        let previous = ACTIVE_WASM_RT.with(|cell| cell.replace(ptr));
        Self { previous }
    }
}

impl Drop for ActiveRuntimeGuard {
    fn drop(&mut self) {
        ACTIVE_WASM_RT.with(|cell| cell.set(self.previous));
    }
}

pub(super) struct WasmInterfaces {
    pub(super) namespace: ObjectHandle,
    pub(super) abstract_module_source: ObjectHandle,
    pub(super) abstract_module_source_proto: ObjectHandle,
    pub(super) module: ObjectHandle,
    pub(super) instance: ObjectHandle,
    pub(super) memory: ObjectHandle,
    pub(super) table: ObjectHandle,
    pub(super) global: ObjectHandle,
    pub(super) compile_error_prototype: ObjectHandle,
    pub(super) link_error_prototype: ObjectHandle,
    pub(super) runtime_error_prototype: ObjectHandle,
}

impl WasmInterfaces {
    pub(super) fn collect_roots(&self, out: &mut Vec<ObjectHandle>) {
        out.extend([
            self.namespace.clone(),
            self.abstract_module_source.clone(),
            self.abstract_module_source_proto.clone(),
            self.module.clone(),
            self.instance.clone(),
            self.memory.clone(),
            self.table.clone(),
            self.global.clone(),
            self.compile_error_prototype.clone(),
            self.link_error_prototype.clone(),
            self.runtime_error_prototype.clone(),
        ]);
    }

    pub(super) fn matching_prototype(
        &self,
        proto: &ObjectHandle,
        other: &Self,
    ) -> Option<ObjectHandle> {
        let pairs = [
            (&self.namespace, &other.namespace),
            (&self.abstract_module_source, &other.abstract_module_source),
            (
                &self.abstract_module_source_proto,
                &other.abstract_module_source_proto,
            ),
            (&self.module, &other.module),
            (&self.instance, &other.instance),
            (&self.memory, &other.memory),
            (&self.table, &other.table),
            (&self.global, &other.global),
            (
                &self.compile_error_prototype,
                &other.compile_error_prototype,
            ),
            (&self.link_error_prototype, &other.link_error_prototype),
            (
                &self.runtime_error_prototype,
                &other.runtime_error_prototype,
            ),
        ];
        for (mine, theirs) in pairs {
            if ObjectHandle::ptr_eq(proto, mine) {
                return Some(theirs.clone());
            }
        }
        None
    }
}

#[derive(Clone)]
pub(super) enum WasmMember {
    Validate,
    Compile,
    Instantiate,
    CompileStreaming,
    InstantiateStreaming,
    StreamingArrayBuffer,
    StreamingFinish {
        instantiate: bool,
        import_obj: Rc<Value>,
    },
    ModuleConstructor,
    ModuleExports,
    ModuleImports,
    ModuleCustomSections,
    InstanceConstructor,
    InstanceExports,
    MemoryConstructor,
    MemoryBuffer,
    MemoryGrow,
    TableConstructor,
    TableLength,
    TableGet,
    TableSet,
    TableGrow,
    GlobalConstructor,
    GlobalGetValue,
    GlobalSetValue,
    GlobalValueOf,
    Function(Rc<WasmFuncState>),
}

impl WasmMember {
    pub(super) fn is_constructor(&self) -> bool {
        matches!(
            self,
            Self::ModuleConstructor
                | Self::InstanceConstructor
                | Self::MemoryConstructor
                | Self::TableConstructor
                | Self::GlobalConstructor
        )
    }

    pub(super) fn trace(&self, tracer: &mut super::heap::Tracer) {
        match self {
            Self::Function(func) if tracer.visit_rc(func) => {
                if let Some(instance) = &func.instance {
                    instance.trace(tracer);
                }
            }
            Self::StreamingFinish { import_obj, .. } if tracer.visit_rc(import_obj) => {
                tracer.trace_value(import_obj);
            }
            _ => {}
        }
    }
}

#[derive(Clone)]
pub(super) enum WasmObject {
    Module(Rc<WasmModuleState>),
    Instance(Rc<WasmInstanceState>),
    Memory(Rc<WasmMemoryState>),
    Table(Rc<WasmTableState>),
    Global(Rc<WasmGlobalState>),
}

impl WasmObject {
    pub(super) fn trace(&self, tracer: &mut super::heap::Tracer) {
        match self {
            Self::Instance(inst) => inst.trace(tracer),
            Self::Table(table) => table.trace(tracer),
            Self::Module(_) | Self::Memory(_) | Self::Global(_) => {}
        }
    }
}

#[derive(Clone)]
enum MetaImportDesc {
    Function(u32),
    Table(TableType),
    Memory(MemoryType),
    Global(GlobalType),
}

#[derive(Clone)]
struct MetaImport {
    module: String,
    name: String,
    desc: MetaImportDesc,
}

#[derive(Clone)]
struct MetaExport {
    name: String,
    kind: ExportKind,
}

#[derive(Clone)]
struct ModuleMeta {
    types: Vec<FuncType>,
    imports: Vec<MetaImport>,
    func_type_indices: Vec<u32>,
    table_types: Vec<TableType>,
    global_types: Vec<GlobalType>,
    exports: Vec<MetaExport>,
    custom_sections: Vec<(String, Vec<u8>)>,
}

pub(super) struct WasmModuleState {
    // held so that a module posted to a worker hands its bytes over without a copy
    bytes: Arc<[u8]>,
    meta: ModuleMeta,
}

pub(super) struct WasmMemoryState {
    memory: Rc<RefCell<Memory>>,
    shared: Option<Arc<SharedBytes>>,
    buffer: RefCell<BytesHandle>,
    last_pages: Cell<u32>,
    in_wasm: Cell<bool>,
}

impl WasmMemoryState {
    fn from_core(memory: Rc<RefCell<Memory>>, initial_pages: u32) -> Result<Rc<Self>, String> {
        let actual_pages = memory.borrow().pages_count();
        let shared = memory.borrow().shared_store().cloned();
        let buffer = match &shared {
            Some(store) => Self::shared_buffer(store, actual_pages),
            None => {
                let mut initial_bytes = Vec::new();
                memory.borrow_mut().swap_bytes(&mut initial_bytes);
                Rc::new(RefCell::new(ByteBuffer {
                    bytes: initial_bytes,
                    max: None,
                    detached: false,
                    shared: None,
                }))
            }
        };
        let _ = initial_pages;
        Ok(Rc::new(Self {
            memory,
            shared,
            buffer: RefCell::new(buffer),
            last_pages: Cell::new(actual_pages),
            in_wasm: Cell::new(false),
        }))
    }

    // a fixed-length SharedArrayBuffer over the pages the memory has now
    fn shared_buffer(store: &Arc<SharedBytes>, pages: u32) -> BytesHandle {
        let length = pages as usize * PAGE_SIZE;
        Rc::new(RefCell::new(ByteBuffer::shared(
            store.clone(),
            None,
            Some(length),
        )))
    }

    fn sync_js_to_wasm(&self) {
        // wasm and script both reach a shared memory in its store, so nothing moves
        if self.in_wasm.get() || self.shared.is_some() {
            return;
        }
        let expected = self.last_pages.get() as usize * PAGE_SIZE;
        let buf = self.buffer.borrow();
        let mut data = buf.borrow_mut();
        if !data.detached && data.bytes.len() == expected {
            // swap ownership of the backing buffer in o(1) instead of copying multi-megabyte wasm heaps
            self.memory.borrow_mut().swap_bytes(&mut data.bytes);
        } else if expected > 0 {
            let mut fallback = vec![0u8; expected];
            self.memory.borrow_mut().swap_bytes(&mut fallback);
        }
        self.in_wasm.set(true);
    }

    fn sync_wasm_to_js(&self) {
        if !self.in_wasm.get() {
            return;
        }
        self.in_wasm.set(false);
        let pages = self.memory.borrow().pages_count();
        let mut fresh = Vec::new();
        self.memory.borrow_mut().swap_bytes(&mut fresh);
        if pages != self.last_pages.get() {
            {
                let old = self.buffer.borrow();
                let mut old_mut = old.borrow_mut();
                old_mut.detached = true;
                old_mut.bytes.clear();
            }
            let next = Rc::new(RefCell::new(ByteBuffer {
                bytes: fresh,
                max: None,
                detached: false,
                shared: None,
            }));
            *self.buffer.borrow_mut() = next;
            self.last_pages.set(pages);
            return;
        }
        let buf = self.buffer.borrow();
        let mut data = buf.borrow_mut();
        if data.detached {
            // keep backing inside wasm if js detached the exposed arraybuffer externally
            self.memory.borrow_mut().swap_bytes(&mut fresh);
        } else {
            data.bytes = fresh;
        }
    }

    fn detach_and_replace_buffer(&self, new_pages: u32) {
        if self.shared.is_some() {
            return;
        }
        self.in_wasm.set(false);
        let mut fresh = Vec::new();
        self.memory.borrow_mut().swap_bytes(&mut fresh);
        {
            let old = self.buffer.borrow();
            let mut old_mut = old.borrow_mut();
            old_mut.detached = true;
            old_mut.bytes.clear();
        }
        let next = Rc::new(RefCell::new(ByteBuffer {
            bytes: fresh,
            max: None,
            detached: false,
            shared: None,
        }));
        *self.buffer.borrow_mut() = next;
        self.last_pages.set(new_pages);
    }

    fn current_buffer(&self) -> BytesHandle {
        if let Some(store) = &self.shared {
            // any thread may have grown the memory; the buffer handed out before keeps its
            // length and a longer one takes its place
            let pages = self.memory.borrow().pages_count();
            if pages != self.last_pages.replace(pages) {
                *self.buffer.borrow_mut() = Self::shared_buffer(store, pages);
            }
        }
        self.sync_wasm_to_js();
        self.buffer.borrow().clone()
    }
}

pub(super) struct WasmTableState {
    table: Rc<RefCell<Table>>,
    elem_type: ValueType,
    helper: WasmCoreModule,
    owner_instance: RefCell<Option<Weak<WasmInstanceState>>>,
}

impl WasmTableState {
    fn from_core(
        table: Rc<RefCell<Table>>,
        elem_type: ValueType,
        owner: Option<Weak<WasmInstanceState>>,
    ) -> Result<Rc<Self>, String> {
        let helper = build_table_helper(table.clone(), elem_type)?;
        Ok(Rc::new(Self {
            table,
            elem_type,
            helper,
            owner_instance: RefCell::new(owner),
        }))
    }

    fn trace(&self, tracer: &mut super::heap::Tracer) {
        if let Some(weak) = self.owner_instance.borrow().as_ref()
            && let Some(inst) = weak.upgrade()
        {
            inst.trace(tracer);
        }
    }
}

pub(super) struct WasmGlobalState {
    global: Rc<RefCell<Global>>,
    ty: GlobalType,
    helper: WasmCoreModule,
}

impl WasmGlobalState {
    fn from_core(global: Rc<RefCell<Global>>, ty: GlobalType) -> Result<Rc<Self>, String> {
        let helper = build_global_helper(global.clone(), ty)?;
        Ok(Rc::new(Self { global, ty, helper }))
    }
}

pub(super) struct WasmInstanceState {
    // keeps the core module store alive while table entries hold weak store references
    _module: Rc<WasmCoreModule>,
    exports: RefCell<Option<ObjectHandle>>,
    func_types: Rc<Vec<FuncType>>,
    exported_func_wrappers: RefCell<Vec<(u32, ObjectHandle)>>,
    host_callbacks: Vec<Value>,
}

impl WasmInstanceState {
    fn trace(&self, tracer: &mut super::heap::Tracer) {
        if let Some(exports) = self.exports.borrow().as_ref() {
            tracer.mark_object(exports.clone());
        }
        for (_, wrapper) in self.exported_func_wrappers.borrow().iter() {
            tracer.mark_object(wrapper.clone());
        }
        for cb in &self.host_callbacks {
            tracer.trace_value(cb);
        }
    }
}

pub(super) struct WasmFuncState {
    instance: Option<Rc<WasmInstanceState>>,
    module: Rc<WasmCoreModule>,
    func_index: u32,
    func_type: FuncType,
    export_name: Option<String>,
    funcref: RefCell<Option<FuncRef>>,
}

#[derive(Default)]
pub(super) struct WasmRuntimeState {
    memories: Vec<Weak<WasmMemoryState>>,
    externrefs: Vec<(u64, Value)>,
    next_externref_id: u64,
    funcrefs: Vec<(FuncRef, ObjectHandle)>,
    pub(super) host_exception: Option<Value>,
}

impl WasmRuntimeState {
    pub(super) fn trace(&self, tracer: &mut super::heap::Tracer) {
        for (_, value) in &self.externrefs {
            tracer.trace_value(value);
        }
        for (_, obj) in &self.funcrefs {
            tracer.mark_object(obj.clone());
        }
        if let Some(err) = &self.host_exception {
            tracer.trace_value(err);
        }
    }

    fn register_memory(&mut self, mem: &Rc<WasmMemoryState>) {
        self.memories.retain(|w| w.strong_count() > 0);
        if !self.memories.iter().any(|w| {
            w.upgrade()
                .is_some_and(|existing| Rc::ptr_eq(&existing, mem))
        }) {
            self.memories.push(Rc::downgrade(mem));
        }
    }

    fn sync_all_js_to_wasm(&mut self) {
        self.memories.retain(|w| {
            if let Some(mem) = w.upgrade() {
                mem.sync_js_to_wasm();
                true
            } else {
                false
            }
        });
    }

    fn sync_all_wasm_to_js(&mut self) {
        self.memories.retain(|w| {
            if let Some(mem) = w.upgrade() {
                mem.sync_wasm_to_js();
                true
            } else {
                false
            }
        });
    }

    fn intern_externref(&mut self, value: Value) -> u64 {
        for (id, existing) in &self.externrefs {
            if super::operations::same_value(existing, &value) {
                return *id;
            }
        }
        self.next_externref_id = self.next_externref_id.wrapping_add(1).max(1);
        let id = self.next_externref_id;
        self.externrefs.push((id, value));
        id
    }

    fn lookup_externref(&self, id: u64) -> Value {
        self.externrefs
            .iter()
            .find(|(entry_id, _)| *entry_id == id)
            .map_or(Value::Undefined, |(_, v)| v.clone())
    }

    fn lookup_funcref(&self, fr: &FuncRef) -> Option<ObjectHandle> {
        self.funcrefs
            .iter()
            .find(|(entry, _)| entry == fr)
            .map(|(_, obj)| obj.clone())
    }

    fn register_funcref(&mut self, fr: FuncRef, obj: ObjectHandle) {
        if !self.funcrefs.iter().any(|(entry, _)| entry == &fr) {
            self.funcrefs.push((fr, obj));
        }
    }
}

fn plain(prototype: &ObjectHandle) -> ObjectHandle {
    new_object(JsObject::with_prototype(
        Some(prototype.clone()),
        ObjectClass::Ordinary,
    ))
}

fn define_prop(target: &ObjectHandle, name: &str, property: Property) {
    target.borrow_mut().define(name.to_string(), property);
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn create(
    build: &Builder,
    object_prototype: &ObjectHandle,
    error_prototype: &ObjectHandle,
    error_constructor: &ObjectHandle,
    globals: &mut Vec<(&'static str, Value)>,
) -> WasmInterfaces {
    let namespace = plain(object_prototype);
    define_prop(
        &namespace,
        "@@toStringTag",
        Property {
            writable: false,
            ..Property::hidden(Value::String("WebAssembly".into()))
        },
    );

    let add_ns_fn = |name: &str, member: WasmMember, length: u32| {
        let f = build.function(Native::Wasm(member), name, length);
        define_prop(&namespace, name, Property::data(Value::Object(f)));
    };
    add_ns_fn("validate", WasmMember::Validate, 1);
    add_ns_fn("compile", WasmMember::Compile, 1);
    add_ns_fn("instantiate", WasmMember::Instantiate, 1);
    add_ns_fn("compileStreaming", WasmMember::CompileStreaming, 1);
    add_ns_fn("instantiateStreaming", WasmMember::InstantiateStreaming, 1);

    let abstract_module_source_proto = plain(object_prototype);
    let abstract_module_source = build.constructor(
        Native::IllegalConstructor,
        "AbstractModuleSource",
        0,
        &abstract_module_source_proto,
    );
    let module = plain(&abstract_module_source_proto);
    define_prop(
        &module,
        "@@toStringTag",
        Property {
            writable: false,
            ..Property::hidden(Value::String("WebAssembly.Module".into()))
        },
    );
    let module_ctor = build.constructor(
        Native::Wasm(WasmMember::ModuleConstructor),
        "Module",
        1,
        &module,
    );
    module_ctor
        .borrow_mut()
        .set_prototype(Some(abstract_module_source.clone()));
    for (name, member, len) in [
        ("exports", WasmMember::ModuleExports, 1),
        ("imports", WasmMember::ModuleImports, 1),
        ("customSections", WasmMember::ModuleCustomSections, 2),
    ] {
        let f = build.function(Native::Wasm(member), name, len);
        define_prop(&module_ctor, name, Property::data(Value::Object(f)));
    }
    define_prop(
        &namespace,
        "Module",
        Property::hidden(Value::Object(module_ctor)),
    );

    let instance = plain(object_prototype);
    define_prop(
        &instance,
        "@@toStringTag",
        Property {
            writable: false,
            ..Property::hidden(Value::String("WebAssembly.Instance".into()))
        },
    );
    let exports_get = build.function(Native::Wasm(WasmMember::InstanceExports), "get exports", 0);
    define_prop(
        &instance,
        "exports",
        Property {
            slot: Slot::accessor(Some(Value::Object(exports_get)), None),
            enumerable: true,
            writable: false,
            configurable: true,
        },
    );
    let instance_ctor = build.constructor(
        Native::Wasm(WasmMember::InstanceConstructor),
        "Instance",
        1,
        &instance,
    );
    define_prop(
        &namespace,
        "Instance",
        Property::hidden(Value::Object(instance_ctor)),
    );

    let memory = plain(object_prototype);
    define_prop(
        &memory,
        "@@toStringTag",
        Property {
            writable: false,
            ..Property::hidden(Value::String("WebAssembly.Memory".into()))
        },
    );
    let buffer_get = build.function(Native::Wasm(WasmMember::MemoryBuffer), "get buffer", 0);
    define_prop(
        &memory,
        "buffer",
        Property {
            slot: Slot::accessor(Some(Value::Object(buffer_get)), None),
            enumerable: true,
            writable: false,
            configurable: true,
        },
    );
    let mem_grow = build.function(Native::Wasm(WasmMember::MemoryGrow), "grow", 1);
    define_prop(&memory, "grow", Property::data(Value::Object(mem_grow)));
    let memory_ctor = build.constructor(
        Native::Wasm(WasmMember::MemoryConstructor),
        "Memory",
        1,
        &memory,
    );
    define_prop(
        &namespace,
        "Memory",
        Property::hidden(Value::Object(memory_ctor)),
    );

    let table = plain(object_prototype);
    define_prop(
        &table,
        "@@toStringTag",
        Property {
            writable: false,
            ..Property::hidden(Value::String("WebAssembly.Table".into()))
        },
    );
    let length_get = build.function(Native::Wasm(WasmMember::TableLength), "get length", 0);
    define_prop(
        &table,
        "length",
        Property {
            slot: Slot::accessor(Some(Value::Object(length_get)), None),
            enumerable: true,
            writable: false,
            configurable: true,
        },
    );
    for (name, member, len) in [
        ("get", WasmMember::TableGet, 1),
        ("set", WasmMember::TableSet, 1),
        ("grow", WasmMember::TableGrow, 1),
    ] {
        let f = build.function(Native::Wasm(member), name, len);
        define_prop(&table, name, Property::data(Value::Object(f)));
    }
    let table_ctor = build.constructor(
        Native::Wasm(WasmMember::TableConstructor),
        "Table",
        1,
        &table,
    );
    define_prop(
        &namespace,
        "Table",
        Property::hidden(Value::Object(table_ctor)),
    );

    let global = plain(object_prototype);
    define_prop(
        &global,
        "@@toStringTag",
        Property {
            writable: false,
            ..Property::hidden(Value::String("WebAssembly.Global".into()))
        },
    );
    let val_get = build.function(Native::Wasm(WasmMember::GlobalGetValue), "get value", 0);
    let val_set = build.function(Native::Wasm(WasmMember::GlobalSetValue), "set value", 1);
    define_prop(
        &global,
        "value",
        Property {
            slot: Slot::accessor(Some(Value::Object(val_get)), Some(Value::Object(val_set))),
            enumerable: true,
            writable: false,
            configurable: true,
        },
    );
    let val_of = build.function(Native::Wasm(WasmMember::GlobalValueOf), "valueOf", 0);
    define_prop(&global, "valueOf", Property::data(Value::Object(val_of)));
    let global_ctor = build.constructor(
        Native::Wasm(WasmMember::GlobalConstructor),
        "Global",
        1,
        &global,
    );
    define_prop(
        &namespace,
        "Global",
        Property::hidden(Value::Object(global_ctor)),
    );

    let make_error_class = |kind: &'static str| -> ObjectHandle {
        let proto = plain(error_prototype);
        define_prop(&proto, "name", Property::hidden(Value::String(kind.into())));
        define_prop(
            &proto,
            "message",
            Property::hidden(Value::String(String::new().into())),
        );
        let ctor = build.constructor(Native::ErrorConstructor(kind), kind, 1, &proto);
        ctor.borrow_mut()
            .set_prototype(Some(error_constructor.clone()));
        define_prop(&namespace, kind, Property::hidden(Value::Object(ctor)));
        proto
    };
    let compile_error_prototype = make_error_class("CompileError");
    let link_error_prototype = make_error_class("LinkError");
    let runtime_error_prototype = make_error_class("RuntimeError");

    globals.push(("WebAssembly", Value::Object(namespace.clone())));
    WasmInterfaces {
        namespace,
        abstract_module_source,
        abstract_module_source_proto,
        module,
        instance,
        memory,
        table,
        global,
        compile_error_prototype,
        link_error_prototype,
        runtime_error_prototype,
    }
}

// binary helpers for lightweight wasm metadata scanning and resource proxy modules

struct BinReader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> BinReader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn is_empty(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    fn read_u8(&mut self) -> Result<u8, String> {
        let byte = *self
            .bytes
            .get(self.pos)
            .ok_or_else(|| "unexpected end of WebAssembly module".to_string())?;
        self.pos += 1;
        Ok(byte)
    }

    fn read_bytes<const N: usize>(&mut self) -> Result<[u8; N], String> {
        let end = self
            .pos
            .checked_add(N)
            .ok_or_else(|| "WebAssembly read overflow".to_string())?;
        let slice = self
            .bytes
            .get(self.pos..end)
            .ok_or_else(|| "unexpected end of WebAssembly module".to_string())?;
        self.pos = end;
        Ok(slice.try_into().expect("slice length matches N"))
    }

    fn take(&mut self, len: usize) -> Result<BinReader<'a>, String> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| "WebAssembly section length overflow".to_string())?;
        let slice = self
            .bytes
            .get(self.pos..end)
            .ok_or_else(|| "unexpected end of WebAssembly section".to_string())?;
        self.pos = end;
        Ok(BinReader::new(slice))
    }

    fn read_u32(&mut self) -> Result<u32, String> {
        let mut result = 0u32;
        let mut shift = 0u32;
        for _ in 0..5 {
            let byte = self.read_u8()?;
            if shift == 28 && (byte & 0xf0) != 0 {
                return Err("WebAssembly LEB128 u32 overflow".to_string());
            }
            result |= u32::from(byte & 0x7f) << shift;
            if (byte & 0x80) == 0 {
                return Ok(result);
            }
            shift += 7;
        }
        Err("WebAssembly LEB128 u32 too long".to_string())
    }

    fn read_i32(&mut self) -> Result<i32, String> {
        let mut result = 0i32;
        let mut shift = 0u32;
        for _ in 0..5 {
            let byte = self.read_u8()?;
            result |= i32::from(byte & 0x7f) << shift;
            shift += 7;
            if (byte & 0x80) == 0 {
                if shift < 32 && (byte & 0x40) != 0 {
                    result |= !0i32 << shift;
                }
                return Ok(result);
            }
        }
        Err("WebAssembly LEB128 i32 too long".to_string())
    }

    fn read_i64(&mut self) -> Result<i64, String> {
        let mut result = 0i64;
        let mut shift = 0u32;
        for _ in 0..10 {
            let byte = self.read_u8()?;
            result |= i64::from(byte & 0x7f) << shift;
            shift += 7;
            if (byte & 0x80) == 0 {
                if shift < 64 && (byte & 0x40) != 0 {
                    result |= !0i64 << shift;
                }
                return Ok(result);
            }
        }
        Err("WebAssembly LEB128 i64 too long".to_string())
    }

    fn read_vec_len(&mut self) -> Result<u32, String> {
        let len = self.read_u32()?;
        if len > MAX_WASM_VECTOR {
            return Err("WebAssembly vector exceeds limit".to_string());
        }
        Ok(len)
    }

    fn read_name(&mut self) -> Result<String, String> {
        let len = self.read_vec_len()? as usize;
        let sub = self.take(len)?;
        String::from_utf8(sub.bytes.to_vec())
            .map_err(|_| "WebAssembly name is not valid UTF-8".to_string())
    }

    fn rest(&self) -> &'a [u8] {
        &self.bytes[self.pos..]
    }
}

fn value_type_byte(ty: ValueType) -> u8 {
    match ty {
        ValueType::I32 => 0x7f,
        ValueType::I64 => 0x7e,
        ValueType::F32 => 0x7d,
        ValueType::F64 => 0x7c,
        ValueType::V128 => 0x7b,
        ValueType::FuncRef => 0x70,
        ValueType::ExternRef => 0x6f,
    }
}

fn read_value_type(reader: &mut BinReader<'_>) -> Result<ValueType, String> {
    match reader.read_u8()? {
        0x7f => Ok(ValueType::I32),
        0x7e => Ok(ValueType::I64),
        0x7d => Ok(ValueType::F32),
        0x7c => Ok(ValueType::F64),
        0x7b => Ok(ValueType::V128),
        0x70 => Ok(ValueType::FuncRef),
        0x6f => Ok(ValueType::ExternRef),
        other => Err(format!("invalid WebAssembly value type 0x{other:02x}")),
    }
}

fn read_ref_type(reader: &mut BinReader<'_>) -> Result<ValueType, String> {
    match reader.read_u8()? {
        0x70 => Ok(ValueType::FuncRef),
        0x6f => Ok(ValueType::ExternRef),
        other => Err(format!("invalid WebAssembly reference type 0x{other:02x}")),
    }
}

fn read_limits(reader: &mut BinReader<'_>) -> Result<Limits, String> {
    let flag = reader.read_u8()?;
    read_flagged_limits(reader, flag)
}

fn read_flagged_limits(reader: &mut BinReader<'_>, flag: u8) -> Result<Limits, String> {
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

fn read_memory_type(reader: &mut BinReader<'_>) -> Result<MemoryType, String> {
    let flag = reader.read_u8()?;
    if flag == 0x02 {
        return Err("shared WebAssembly memory must declare a maximum".to_string());
    }
    let shared = flag == 0x03;
    let limits = read_flagged_limits(reader, if shared { 0x01 } else { flag })?;
    if limits.min > SPEC_MAX_MEMORY_PAGES
        || limits.max.is_some_and(|max| max > SPEC_MAX_MEMORY_PAGES)
    {
        return Err("WebAssembly memory limits exceed 65536 pages".to_string());
    }
    Ok(MemoryType { limits, shared })
}

fn read_table_type(reader: &mut BinReader<'_>) -> Result<TableType, String> {
    let elem_type = read_ref_type(reader)?;
    let limits = read_limits(reader)?;
    Ok(TableType { elem_type, limits })
}

fn read_global_type(reader: &mut BinReader<'_>) -> Result<GlobalType, String> {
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

fn skip_const_expr(reader: &mut BinReader<'_>) -> Result<(), String> {
    let op = reader.read_u8()?;
    match op {
        0x41 => {
            let _ = reader.read_i32()?;
        }
        0x42 => {
            let _ = reader.read_i64()?;
        }
        0x43 => {
            let _ = reader.read_bytes::<4>()?;
        }
        0x44 => {
            let _ = reader.read_bytes::<8>()?;
        }
        0x23 | 0xd2 => {
            let _ = reader.read_u32()?;
        }
        0xd0 => {
            let _ = read_ref_type(reader)?;
        }
        0xfd => {
            let sub = reader.read_u32()?;
            if sub != 0x0c {
                return Err("unsupported SIMD constant expression opcode".to_string());
            }
            let _ = reader.read_bytes::<16>()?;
        }
        other => {
            return Err(format!(
                "unsupported WebAssembly const opcode 0x{other:02x}"
            ));
        }
    }
    if reader.read_u8()? != 0x0b {
        return Err("WebAssembly constant expression missing end".to_string());
    }
    Ok(())
}

fn push_u32_leb(out: &mut Vec<u8>, mut v: u32) {
    loop {
        let mut byte = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if v == 0 {
            break;
        }
    }
}

fn push_section(out: &mut Vec<u8>, id: u8, payload: &[u8]) {
    out.push(id);
    push_u32_leb(out, payload.len() as u32);
    out.extend_from_slice(payload);
}

fn push_name(out: &mut Vec<u8>, name: &str) {
    push_u32_leb(out, name.len() as u32);
    out.extend_from_slice(name.as_bytes());
}

fn push_limits(out: &mut Vec<u8>, limits: Limits) {
    match limits.max {
        None => {
            out.push(0x00);
            push_u32_leb(out, limits.min);
        }
        Some(max) => {
            out.push(0x01);
            push_u32_leb(out, limits.min);
            push_u32_leb(out, max);
        }
    }
}

fn push_memory_type(out: &mut Vec<u8>, ty: MemoryType) {
    let flag = out.len();
    push_limits(out, ty.limits);
    if ty.shared {
        out[flag] = 0x03;
    }
}

fn section_rank(id: u8) -> Result<u8, String> {
    match id {
        1..=9 => Ok(id),
        12 => Ok(10),
        10 => Ok(11),
        11 => Ok(12),
        _ => Err(format!("unknown WebAssembly section {id}")),
    }
}

fn default_val(ty: ValueType) -> Val {
    match ty {
        ValueType::I32 => Val::I32(0),
        ValueType::I64 => Val::I64(0),
        ValueType::F32 => Val::F32(0.0),
        ValueType::F64 => Val::F64(0.0),
        ValueType::V128 => Val::V128([0; 16]),
        ValueType::FuncRef => Val::FuncRef(None),
        ValueType::ExternRef => Val::ExternRef(None),
    }
}

#[cfg_attr(debug_assertions, inline(never))]
fn parse_module_meta(bytes: &[u8]) -> Result<(ModuleMeta, Vec<u8>), String> {
    if bytes.len() > MAX_WASM_BYTES {
        return Err("WebAssembly module exceeds the 16 MiB limit".to_string());
    }
    let mut reader = BinReader::new(bytes);
    if reader.read_bytes::<4>()? != *b"\0asm" {
        return Err("WebAssembly module has an invalid header".to_string());
    }
    if reader.read_bytes::<4>()? != [1, 0, 0, 0] {
        return Err("only WebAssembly version 1 is supported".to_string());
    }
    let mut types = Vec::new();
    let mut imports = Vec::new();
    let mut func_type_indices = Vec::new();
    let mut table_types = Vec::new();
    let mut memory_count = 0usize;
    let mut global_types = Vec::new();
    let mut exports = Vec::new();
    let mut custom_sections = Vec::new();
    let mut start_func = None;

    // build a validation copy with start stripped and host-limit mins clamped after spec checks
    let mut val_bytes = Vec::with_capacity(bytes.len());
    val_bytes.extend_from_slice(b"\0asm\x01\x00\x00\x00");

    let mut last_rank = 0u8;
    while !reader.is_empty() {
        let section_id = reader.read_u8()?;
        let section_len = reader.read_u32()? as usize;
        let mut section = reader.take(section_len)?;
        let raw_payload = section.bytes;
        if section_id != 0 {
            let rank = section_rank(section_id)?;
            if rank <= last_rank {
                return Err(format!(
                    "WebAssembly section {section_id} is duplicated or out of order"
                ));
            }
            last_rank = rank;
        }
        let mut rewritten_payload: Option<Vec<u8>> = None;
        match section_id {
            0 => {
                let name = section.read_name()?;
                custom_sections.push((name, section.rest().to_vec()));
            }
            1 => {
                let count = section.read_vec_len()?;
                types.reserve(count as usize);
                for _ in 0..count {
                    if section.read_u8()? != 0x60 {
                        return Err("WebAssembly type is not a function type".to_string());
                    }
                    let p_len = section.read_vec_len()?;
                    let mut params = Vec::with_capacity(p_len as usize);
                    for _ in 0..p_len {
                        params.push(read_value_type(&mut section)?);
                    }
                    let r_len = section.read_vec_len()?;
                    let mut results = Vec::with_capacity(r_len as usize);
                    for _ in 0..r_len {
                        results.push(read_value_type(&mut section)?);
                    }
                    types.push(FuncType { params, results });
                }
            }
            2 => {
                let count = section.read_vec_len()?;
                let mut needs_clamp = false;
                imports.reserve(count as usize);
                for _ in 0..count {
                    let module = section.read_name()?;
                    let name = section.read_name()?;
                    let desc = match section.read_u8()? {
                        0x00 => {
                            let ti = section.read_u32()?;
                            func_type_indices.push(ti);
                            MetaImportDesc::Function(ti)
                        }
                        0x01 => {
                            let tt = read_table_type(&mut section)?;
                            if tt.limits.min > HOST_MAX_TABLE_ELEMENTS {
                                needs_clamp = true;
                            }
                            table_types.push(tt);
                            MetaImportDesc::Table(tt)
                        }
                        0x02 => {
                            let mt = read_memory_type(&mut section)?;
                            if mt.limits.min > HOST_MAX_MEMORY_PAGES {
                                needs_clamp = true;
                            }
                            memory_count += 1;
                            MetaImportDesc::Memory(mt)
                        }
                        0x03 => {
                            let gt = read_global_type(&mut section)?;
                            global_types.push(gt);
                            MetaImportDesc::Global(gt)
                        }
                        other => {
                            return Err(format!("invalid WebAssembly import kind 0x{other:02x}"));
                        }
                    };
                    imports.push(MetaImport { module, name, desc });
                }
                if needs_clamp {
                    let mut buf = Vec::new();
                    push_u32_leb(&mut buf, imports.len() as u32);
                    for imp in &imports {
                        push_name(&mut buf, &imp.module);
                        push_name(&mut buf, &imp.name);
                        match imp.desc {
                            MetaImportDesc::Function(ti) => {
                                buf.push(0x00);
                                push_u32_leb(&mut buf, ti);
                            }
                            MetaImportDesc::Table(mut tt) => {
                                buf.push(0x01);
                                buf.push(value_type_byte(tt.elem_type));
                                tt.limits.min = tt.limits.min.min(HOST_MAX_TABLE_ELEMENTS);
                                push_limits(&mut buf, tt.limits);
                            }
                            MetaImportDesc::Memory(mut mt) => {
                                buf.push(0x02);
                                mt.limits.min = mt.limits.min.min(HOST_MAX_MEMORY_PAGES);
                                push_memory_type(&mut buf, mt);
                            }
                            MetaImportDesc::Global(gt) => {
                                buf.push(0x03);
                                buf.push(value_type_byte(gt.value_type));
                                buf.push(u8::from(gt.mutable));
                            }
                        }
                    }
                    rewritten_payload = Some(buf);
                }
            }
            3 => {
                let count = section.read_vec_len()?;
                if count as usize > MAX_WASM_FUNCTIONS {
                    return Err("WebAssembly module has too many functions".to_string());
                }
                for _ in 0..count {
                    func_type_indices.push(section.read_u32()?);
                }
            }
            4 => {
                let count = section.read_vec_len()?;
                if count as usize > MAX_WASM_TABLES {
                    return Err("WebAssembly module has too many tables".to_string());
                }
                let mut defined = Vec::with_capacity(count as usize);
                let mut needs_clamp = false;
                for _ in 0..count {
                    let tt = read_table_type(&mut section)?;
                    if tt.limits.min > HOST_MAX_TABLE_ELEMENTS {
                        needs_clamp = true;
                    }
                    table_types.push(tt);
                    defined.push(tt);
                }
                if needs_clamp {
                    let mut buf = Vec::new();
                    push_u32_leb(&mut buf, defined.len() as u32);
                    for mut tt in defined {
                        buf.push(value_type_byte(tt.elem_type));
                        tt.limits.min = tt.limits.min.min(HOST_MAX_TABLE_ELEMENTS);
                        push_limits(&mut buf, tt.limits);
                    }
                    rewritten_payload = Some(buf);
                }
            }
            5 => {
                let count = section.read_vec_len()?;
                if count > 1 {
                    return Err("WebAssembly 1.0 allows at most one memory".to_string());
                }
                let mut defined = Vec::with_capacity(count as usize);
                let mut needs_clamp = false;
                for _ in 0..count {
                    let mt = read_memory_type(&mut section)?;
                    if mt.limits.min > HOST_MAX_MEMORY_PAGES {
                        needs_clamp = true;
                    }
                    memory_count += 1;
                    defined.push(mt);
                }
                if needs_clamp {
                    let mut buf = Vec::new();
                    push_u32_leb(&mut buf, defined.len() as u32);
                    for mut mt in defined {
                        mt.limits.min = mt.limits.min.min(HOST_MAX_MEMORY_PAGES);
                        push_memory_type(&mut buf, mt);
                    }
                    rewritten_payload = Some(buf);
                }
            }
            6 => {
                let count = section.read_vec_len()?;
                for _ in 0..count {
                    let gt = read_global_type(&mut section)?;
                    skip_const_expr(&mut section)?;
                    global_types.push(gt);
                }
            }
            7 => {
                let count = section.read_vec_len()?;
                let mut seen = BTreeSet::new();
                for _ in 0..count {
                    let name = section.read_name()?;
                    if !seen.insert(name.clone()) {
                        return Err(format!("duplicate WebAssembly export {name}"));
                    }
                    let kind = match section.read_u8()? {
                        0x00 => ExportKind::Function(section.read_u32()?),
                        0x01 => ExportKind::Table(section.read_u32()?),
                        0x02 => ExportKind::Memory(section.read_u32()?),
                        0x03 => ExportKind::Global(section.read_u32()?),
                        other => {
                            return Err(format!("invalid WebAssembly export kind 0x{other:02x}"));
                        }
                    };
                    exports.push(MetaExport { name, kind });
                }
            }
            8 => {
                start_func = Some(section.read_u32()?);
            }
            9..=12 => {}
            _ => return Err(format!("unknown WebAssembly section {section_id}")),
        }
        if section_id != 0 && !matches!(section_id, 9..=12) && !section.is_empty() {
            return Err(format!(
                "WebAssembly section {section_id} has trailing bytes"
            ));
        }
        // omit start section from validation copy so compiling never runs start
        if section_id != 8 {
            match rewritten_payload {
                Some(buf) => push_section(&mut val_bytes, section_id, &buf),
                None => push_section(&mut val_bytes, section_id, raw_payload),
            }
        }
    }

    if memory_count > 1 {
        return Err("WebAssembly 1.0 allows at most one memory".to_string());
    }
    if let Some(start_idx) = start_func {
        let Some(&type_index) = func_type_indices.get(start_idx as usize) else {
            return Err("WebAssembly start function is out of range".to_string());
        };
        let Some(ft) = types.get(type_index as usize) else {
            return Err("WebAssembly start function refers to a missing type".to_string());
        };
        if !ft.params.is_empty() || !ft.results.is_empty() {
            return Err("WebAssembly start function must have type [] -> []".to_string());
        }
    }

    Ok((
        ModuleMeta {
            types,
            imports,
            func_type_indices,
            table_types,
            global_types,
            exports,
            custom_sections,
        },
        val_bytes,
    ))
}

#[cfg_attr(debug_assertions, inline(never))]
fn validate_wasm_bytes(bytes: &[u8]) -> Result<ModuleMeta, String> {
    let (meta, val_bytes) = parse_module_meta(bytes)?;
    let mut dummy = Imports::default();
    for imp in &meta.imports {
        match imp.desc {
            MetaImportDesc::Function(ti) => {
                let Some(ft) = meta.types.get(ti as usize).cloned() else {
                    return Err(
                        "WebAssembly imported function refers to a missing type".to_string()
                    );
                };
                let results = ft.results.clone();
                dummy.add_func(
                    imp.module.clone(),
                    imp.name.clone(),
                    ft.params,
                    ft.results,
                    move |_| Ok(results.iter().copied().map(default_val).collect()),
                );
            }
            MetaImportDesc::Table(mut tt) => {
                tt.limits.min = tt.limits.min.min(HOST_MAX_TABLE_ELEMENTS);
                let table = Rc::new(RefCell::new(Table::new_typed(tt.elem_type, tt.limits)?));
                dummy.add_table(imp.module.clone(), imp.name.clone(), table);
            }
            MetaImportDesc::Memory(mut mt) => {
                mt.limits.min = mt.limits.min.min(HOST_MAX_MEMORY_PAGES);
                let mem = match mt.limits.max {
                    // validation never grows the stand-in, so it reserves no room to grow
                    Some(max) if mt.shared => {
                        let bytes = mt.limits.min as usize * PAGE_SIZE;
                        let store = SharedBytes::new(bytes, bytes).ok_or_else(|| {
                            "WebAssembly shared memory allocation failed".to_string()
                        })?;
                        Memory::from_shared(store, max)
                    }
                    _ => Memory::new(mt.limits)?,
                };
                dummy.add_memory(
                    imp.module.clone(),
                    imp.name.clone(),
                    Rc::new(RefCell::new(mem)),
                );
            }
            MetaImportDesc::Global(gt) => {
                let global = Rc::new(RefCell::new(Global::new(
                    default_val(gt.value_type),
                    gt.mutable,
                )));
                dummy.add_global(imp.module.clone(), imp.name.clone(), global);
            }
        }
    }
    match WasmCoreModule::instantiate_with_imports(&val_bytes, &dummy) {
        Ok(_) => Ok(meta),
        Err(err)
            if err == "WebAssembly element segment out of bounds"
                || err == "WebAssembly data segment out of bounds" =>
        {
            // active segment bounds checks run only after full core module validation passed
            Ok(meta)
        }
        Err(err) => Err(err),
    }
}

fn build_table_helper(
    table: Rc<RefCell<Table>>,
    elem_type: ValueType,
) -> Result<WasmCoreModule, String> {
    let tb = value_type_byte(elem_type);
    let mut bytes = Vec::from(*b"\0asm\x01\x00\x00\x00");
    // type 0: (i32) -> tb; type 1: (i32, tb) -> (); type 2: (tb, i32) -> i32
    push_section(
        &mut bytes,
        1,
        &[
            3, 0x60, 1, 0x7f, 1, tb, 0x60, 2, 0x7f, tb, 0, 0x60, 2, tb, 0x7f, 1, 0x7f,
        ],
    );
    // import "m" "t" table tb min=0
    push_section(&mut bytes, 2, &[1, 1, b'm', 1, b't', 0x01, tb, 0x00, 0x00]);
    push_section(&mut bytes, 3, &[3, 0, 1, 2]);
    push_section(
        &mut bytes,
        7,
        &[
            3, 1, b'g', 0x00, 0, // get
            1, b's', 0x00, 1, // set
            1, b'r', 0x00, 2, // grow
        ],
    );
    // code: get = local.get 0; table.get 0; set = local.get 0; local.get 1; table.set 0;
    // grow = local.get 0; local.get 1; table.grow 0
    push_section(
        &mut bytes,
        10,
        &[
            3, // 3 bodies
            6, 0, 0x20, 0, 0x25, 0, 0x0b, // get
            8, 0, 0x20, 0, 0x20, 1, 0x26, 0, 0x0b, // set
            9, 0, 0x20, 0, 0x20, 1, 0xfc, 15, 0, 0x0b, // grow
        ],
    );
    let mut imports = Imports::default();
    imports.add_table("m", "t", table);
    WasmCoreModule::instantiate_with_imports(&bytes, &imports)
}

fn build_global_helper(
    global: Rc<RefCell<Global>>,
    ty: GlobalType,
) -> Result<WasmCoreModule, String> {
    let vb = value_type_byte(ty.value_type);
    let mut bytes = Vec::from(*b"\0asm\x01\x00\x00\x00");
    if ty.mutable {
        push_section(&mut bytes, 1, &[2, 0x60, 0, 1, vb, 0x60, 1, vb, 0]);
        push_section(&mut bytes, 2, &[1, 1, b'm', 1, b'g', 0x03, vb, 0x01]);
        push_section(&mut bytes, 3, &[2, 0, 1]);
        push_section(&mut bytes, 7, &[2, 1, b'g', 0x00, 0, 1, b's', 0x00, 1]);
        push_section(
            &mut bytes,
            10,
            &[
                2, // 2 bodies
                4, 0, 0x23, 0, 0x0b, // global.get 0
                6, 0, 0x20, 0, 0x24, 0, 0x0b, // local.get 0; global.set 0
            ],
        );
    } else {
        push_section(&mut bytes, 1, &[1, 0x60, 0, 1, vb]);
        push_section(&mut bytes, 2, &[1, 1, b'm', 1, b'g', 0x03, vb, 0x00]);
        push_section(&mut bytes, 3, &[1, 0]);
        push_section(&mut bytes, 7, &[1, 1, b'g', 0x00, 0]);
        push_section(&mut bytes, 10, &[1, 4, 0, 0x23, 0, 0x0b]);
    }
    let mut imports = Imports::default();
    imports.add_global("m", "g", global);
    WasmCoreModule::instantiate_with_imports(&bytes, &imports)
}

fn extract_funcref_from_import(import: ImportValue, ft: &FuncType) -> Result<FuncRef, String> {
    let mut bytes = Vec::from(*b"\0asm\x01\x00\x00\x00");
    // type 0: ft, type 1: () -> funcref
    let mut type_sec = vec![2, 0x60];
    push_u32_leb(&mut type_sec, ft.params.len() as u32);
    for &p in &ft.params {
        type_sec.push(value_type_byte(p));
    }
    push_u32_leb(&mut type_sec, ft.results.len() as u32);
    for &r in &ft.results {
        type_sec.push(value_type_byte(r));
    }
    type_sec.extend_from_slice(&[0x60, 0, 1, 0x70]);
    push_section(&mut bytes, 1, &type_sec);
    // import "m" "f" func type 0
    push_section(&mut bytes, 2, &[1, 1, b'm', 1, b'f', 0x00, 0]);
    // func 1: type 1
    push_section(&mut bytes, 3, &[1, 1]);
    // export "r" func 1
    push_section(&mut bytes, 7, &[1, 1, b'r', 0x00, 1]);
    // elem declare func 0 (flags=3, elemkind=0, vec=[0])
    push_section(&mut bytes, 9, &[1, 3, 0, 1, 0]);
    // code: ref.func 0
    push_section(&mut bytes, 10, &[1, 4, 0, 0xd2, 0, 0x0b]);

    let mut imports = Imports::default();
    imports.add("m", "f", import);
    let helper = WasmCoreModule::instantiate_with_imports(&bytes, &imports)?;
    match helper.call("r", &[])?.into_iter().next() {
        Some(Val::FuncRef(Some(fr))) => Ok(fr),
        _ => Err("failed to obtain WebAssembly funcref".to_string()),
    }
}

fn build_funcref_trampoline(fr: FuncRef, ft: &FuncType) -> Result<WasmCoreModule, String> {
    let table = Rc::new(RefCell::new(Table::new_typed(
        ValueType::FuncRef,
        Limits {
            min: 1,
            max: Some(1),
        },
    )?));
    let tbl_helper = build_table_helper(table.clone(), ValueType::FuncRef)?;
    tbl_helper.call("s", &[Val::I32(0), Val::FuncRef(Some(fr))])?;

    let mut bytes = Vec::from(*b"\0asm\x01\x00\x00\x00");
    let mut type_sec = vec![1, 0x60];
    push_u32_leb(&mut type_sec, ft.params.len() as u32);
    for &p in &ft.params {
        type_sec.push(value_type_byte(p));
    }
    push_u32_leb(&mut type_sec, ft.results.len() as u32);
    for &r in &ft.results {
        type_sec.push(value_type_byte(r));
    }
    push_section(&mut bytes, 1, &type_sec);
    // import "m" "t" table funcref min=1
    push_section(&mut bytes, 2, &[1, 1, b'm', 1, b't', 0x01, 0x70, 0x00, 1]);
    push_section(&mut bytes, 3, &[1, 0]);
    push_section(&mut bytes, 7, &[1, 1, b'c', 0x00, 0]);
    let mut body = vec![0]; // 0 locals
    for idx in 0..ft.params.len() as u32 {
        body.push(0x20);
        push_u32_leb(&mut body, idx);
    }
    body.extend_from_slice(&[0x41, 0x00, 0x11, 0x00, 0x00, 0x0b]); // i32.const 0; call_indirect 0 0; end
    let mut code_sec = vec![1];
    push_u32_leb(&mut code_sec, body.len() as u32);
    code_sec.extend_from_slice(&body);
    push_section(&mut bytes, 10, &code_sec);

    let mut imports = Imports::default();
    imports.add_table("m", "t", table);
    WasmCoreModule::instantiate_with_imports(&bytes, &imports)
}

fn parse_funcref_debug_index(fr: &FuncRef) -> Option<u32> {
    let text = format!("{fr:?}");
    let inner = text.strip_prefix("FuncRef(")?.strip_suffix(')')?;
    let (_, idx) = inner.split_once(':')?;
    idx.parse().ok()
}

fn parse_js_value_type(name: &str) -> Option<ValueType> {
    match name {
        "i32" => Some(ValueType::I32),
        "i64" => Some(ValueType::I64),
        "f32" => Some(ValueType::F32),
        "f64" => Some(ValueType::F64),
        "v128" => Some(ValueType::V128),
        "anyfunc" | "funcref" => Some(ValueType::FuncRef),
        "externref" => Some(ValueType::ExternRef),
        _ => None,
    }
}

fn parse_js_table_element(name: &str) -> Option<ValueType> {
    match name {
        "anyfunc" | "funcref" => Some(ValueType::FuncRef),
        "externref" => Some(ValueType::ExternRef),
        _ => None,
    }
}

fn export_kind_name(kind: ExportKind) -> &'static str {
    match kind {
        ExportKind::Function(_) => "function",
        ExportKind::Table(_) => "table",
        ExportKind::Memory(_) => "memory",
        ExportKind::Global(_) => "global",
    }
}

fn import_kind_name(desc: &MetaImportDesc) -> &'static str {
    match desc {
        MetaImportDesc::Function(_) => "function",
        MetaImportDesc::Table(_) => "table",
        MetaImportDesc::Memory(_) => "memory",
        MetaImportDesc::Global(_) => "global",
    }
}

fn wasm_func_of(value: &Value) -> Option<Rc<WasmFuncState>> {
    let Value::Object(obj) = value else {
        return None;
    };
    let borrowed = obj.borrow();
    let ObjectClass::Native(native) = &borrowed.class else {
        return None;
    };
    match native.as_ref() {
        Native::Wasm(WasmMember::Function(func)) => Some(func.clone()),
        _ => None,
    }
}

// a module is cloned as its bytes and a shared memory as its store; nothing else of
// WebAssembly can cross to another thread
pub(super) fn clone_wasm_object(object: &WasmObject) -> Option<CloneValue> {
    match object {
        WasmObject::Module(module) => Some(CloneValue::WasmModule(module.bytes.clone())),
        WasmObject::Memory(memory) => Some(CloneValue::WasmMemory {
            view: SharedView {
                store: memory.shared.clone()?,
                fixed_len: None,
            },
            max_pages: memory.memory.borrow().max_pages()?,
        }),
        _ => None,
    }
}

pub(super) fn revive_wasm_module(bytes: Arc<[u8]>) -> Result<Value, ScriptError> {
    let meta = validate_wasm_bytes(&bytes).map_err(data_clone_error)?;
    let state = WasmObject::Module(Rc::new(WasmModuleState { bytes, meta }));
    Ok(Value::Object(new_object(JsObject::with_class(
        ObjectClass::Wasm(Rc::new(state)),
    ))))
}

pub(super) fn revive_wasm_memory(view: &SharedView, max_pages: u32) -> Result<Value, ScriptError> {
    let memory = Memory::from_shared(view.store.clone(), max_pages);
    let state =
        WasmMemoryState::from_core(Rc::new(RefCell::new(memory)), 0).map_err(data_clone_error)?;
    Ok(Value::Object(new_object(JsObject::with_class(
        ObjectClass::Wasm(Rc::new(WasmObject::Memory(state))),
    ))))
}

fn wasm_object_of(value: &Value) -> Option<Rc<WasmObject>> {
    let Value::Object(obj) = value else {
        return None;
    };
    let borrowed = obj.borrow();
    match &borrowed.class {
        ObjectClass::Wasm(wasm_obj) => Some(wasm_obj.clone()),
        _ => None,
    }
}

fn func_state_funcref(func: &WasmFuncState) -> Result<FuncRef, String> {
    if let Some(existing) = func.funcref.borrow().clone() {
        return Ok(existing);
    }
    let import = if let Some(name) = &func.export_name {
        func.module
            .exported_func_import(name)
            .ok_or_else(|| "WebAssembly exported function unavailable".to_string())?
    } else {
        func.module
            .exported_func_import("c")
            .ok_or_else(|| "WebAssembly function unavailable".to_string())?
    };
    let fr = extract_funcref_from_import(import, &func.func_type)?;
    *func.funcref.borrow_mut() = Some(fr.clone());
    Ok(fr)
}

type BuiltWasmImports = (Imports, Vec<Value>, Vec<Rc<WasmMemoryState>>);

impl ScriptRuntime {
    #[cfg_attr(debug_assertions, inline(never))]
    fn wasm_buffer_source_bytes(&mut self, value: &Value) -> Result<Vec<u8>, ScriptError> {
        match value.resolve() {
            Value::Bytes(bytes) => {
                if self.is_shared_buffer(&bytes) {
                    return Err(
                        self.type_error("WebAssembly buffer source cannot be a SharedArrayBuffer")
                    );
                }
                let borrowed = bytes.borrow();
                if borrowed.detached {
                    Ok(Vec::new())
                } else {
                    Ok(borrowed.bytes.clone())
                }
            }
            Value::TypedArray(array) => {
                let array = array.borrow();
                if self.is_shared_buffer(&array.buffer) {
                    return Err(self.type_error(
                        "WebAssembly buffer source cannot be backed by a SharedArrayBuffer",
                    ));
                }
                let range = super::typed::byte_range(&array);
                Ok(array.buffer.borrow().bytes[range].to_vec())
            }
            Value::Object(object) => match &object.borrow().class {
                ObjectClass::DataView(view) => {
                    if self.is_shared_buffer(&view.buffer) {
                        return Err(self.type_error(
                            "WebAssembly buffer source cannot be backed by a SharedArrayBuffer",
                        ));
                    }
                    let buffer = view.buffer.borrow();
                    let range =
                        super::typed::view_range(&buffer, view.start, view.end, view.tracking, 1);
                    Ok(range.map_or(Vec::new(), |(s, e)| buffer.bytes[s..e].to_vec()))
                }
                _ => Err(self.type_error(
                    "Argument 0 must be a buffer source (ArrayBuffer or ArrayBufferView)",
                )),
            },
            _ => Err(self
                .type_error("Argument 0 must be a buffer source (ArrayBuffer or ArrayBufferView)")),
        }
    }

    fn wasm_enforce_range_u32(&mut self, value: Value, name: &str) -> Result<u32, ScriptError> {
        let num = self.coerce_number(value)?;
        if !num.is_finite() {
            return Err(self.type_error(format!("WebAssembly {name} must be a finite integer")));
        }
        let trunc = num.trunc();
        if trunc < 0.0 || trunc > f64::from(u32::MAX) {
            return Err(self.type_error(format!(
                "WebAssembly {name} is outside the unsigned 32-bit integer range"
            )));
        }
        Ok(trunc as u32)
    }

    fn js_to_wasm_val(&mut self, value: Value, ty: ValueType) -> Result<Val, ScriptError> {
        match ty {
            ValueType::I32 => {
                let num = self.coerce_number(value)?;
                Ok(Val::I32(to_int32_number(num)))
            }
            ValueType::I64 => {
                let big = self.coerce_bigint(value)?;
                Ok(Val::I64(big.to_u64() as i64))
            }
            ValueType::F32 => {
                let num = self.coerce_number(value)?;
                Ok(Val::F32(num as f32))
            }
            ValueType::F64 => {
                let num = self.coerce_number(value)?;
                Ok(Val::F64(num))
            }
            ValueType::V128 => Err(self
                .type_error("v128 values cannot be converted between JavaScript and WebAssembly")),
            ValueType::FuncRef => match value {
                Value::Null => Ok(Val::FuncRef(None)),
                other => {
                    let Some(func) = wasm_func_of(&other) else {
                        return Err(self.type_error(
                            "WebAssembly funcref value must be null or an exported WebAssembly function",
                        ));
                    };
                    let fr = func_state_funcref(&func)
                        .map_err(|e| self.throw_error("RuntimeError", e))?;
                    if let Value::Object(obj) = other {
                        self.wasm_state.register_funcref(fr.clone(), obj);
                    }
                    Ok(Val::FuncRef(Some(fr)))
                }
            },
            ValueType::ExternRef => match value {
                Value::Null => Ok(Val::ExternRef(None)),
                other => {
                    let id = self.wasm_state.intern_externref(other);
                    Ok(Val::ExternRef(Some(id)))
                }
            },
        }
    }

    fn wasm_val_to_js(
        &mut self,
        val: Val,
        owner_hint: Option<&Rc<WasmInstanceState>>,
    ) -> Result<Value, ScriptError> {
        match val {
            Val::I32(v) => Ok(Value::Number(f64::from(v))),
            Val::I64(v) => Ok(Value::BigInt(Rc::new(BigInt::from_i64(v)))),
            Val::F32(v) => Ok(Value::Number(f64::from(v))),
            Val::F64(v) => Ok(Value::Number(v)),
            Val::V128(_) => Err(self
                .type_error("v128 values cannot be converted between WebAssembly and JavaScript")),
            Val::ExternRef(None) => Ok(Value::Null),
            Val::ExternRef(Some(id)) => Ok(self.wasm_state.lookup_externref(id)),
            Val::FuncRef(None) => Ok(Value::Null),
            Val::FuncRef(Some(fr)) => {
                if let Some(existing) = self.wasm_state.lookup_funcref(&fr) {
                    return Ok(Value::Object(existing));
                }
                if let Some(inst) = owner_hint
                    && let Some(idx) = parse_funcref_debug_index(&fr)
                {
                    if let Some((_, existing)) = inst
                        .exported_func_wrappers
                        .borrow()
                        .iter()
                        .find(|(fidx, _)| *fidx == idx)
                    {
                        self.wasm_state.register_funcref(fr, existing.clone());
                        return Ok(Value::Object(existing.clone()));
                    }
                    if let Some(ft) = inst.func_types.get(idx as usize).cloned() {
                        let trampoline = Rc::new(
                            build_funcref_trampoline(fr.clone(), &ft)
                                .map_err(|e| self.throw_error("RuntimeError", e))?,
                        );
                        let state = Rc::new(WasmFuncState {
                            instance: Some(inst.clone()),
                            module: trampoline,
                            func_index: 0,
                            func_type: ft.clone(),
                            export_name: None,
                            funcref: RefCell::new(Some(fr.clone())),
                        });
                        let obj =
                            self.make_wasm_func_object(state, &idx.to_string(), ft.params.len());
                        self.wasm_state.register_funcref(fr, obj.clone());
                        return Ok(Value::Object(obj));
                    }
                }
                Err(self.throw_error(
                    "RuntimeError",
                    "WebAssembly funcref cannot be exposed without type information",
                ))
            }
        }
    }

    fn make_wasm_func_object(
        &self,
        state: Rc<WasmFuncState>,
        name: &str,
        arity: usize,
    ) -> ObjectHandle {
        let Value::Object(obj) = self.native_function(
            Native::Wasm(WasmMember::Function(state)),
            name,
            arity as u32,
        ) else {
            unreachable!("native_function returns Object");
        };
        obj
    }

    fn compile_wasm_module(
        &mut self,
        bytes: Vec<u8>,
        prototype: Option<ObjectHandle>,
    ) -> Result<Value, ScriptError> {
        if let Err(message) = self.content_security_policy().wasm() {
            self.report(message.clone());
            return Err(self.throw_error(
                "CompileError",
                format!("WebAssembly compilation blocked by CSP: {message}"),
            ));
        }
        let meta =
            validate_wasm_bytes(&bytes).map_err(|err| self.throw_error("CompileError", err))?;
        let state = Rc::new(WasmModuleState {
            bytes: Arc::from(bytes),
            meta,
        });
        let proto = prototype.unwrap_or_else(|| self.intrinsics.wasm.module.clone());
        Ok(Value::Object(new_object(JsObject::with_prototype(
            Some(proto),
            ObjectClass::Wasm(Rc::new(WasmObject::Module(state))),
        ))))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn build_wasm_imports(
        &mut self,
        meta: &ModuleMeta,
        import_obj: Value,
    ) -> Result<BuiltWasmImports, ScriptError> {
        if !meta.imports.is_empty() && is_primitive(&import_obj) {
            return Err(self.type_error(
                "WebAssembly.Instance(): Imports argument must be present and must be an object",
            ));
        }
        if !matches!(import_obj, Value::Undefined) && is_primitive(&import_obj) {
            return Err(
                self.type_error("WebAssembly.Instance(): Imports argument must be an object")
            );
        }
        let mut imports = Imports::default();
        let mut host_callbacks = Vec::new();
        let mut imported_memories = Vec::new();

        for imp in &meta.imports {
            let ns = self.get_property(&import_obj, &imp.module)?;
            if is_primitive(&ns) {
                return Err(self.type_error(format!(
                    "WebAssembly import module '{}' is not an object",
                    imp.module
                )));
            }
            let val = self.get_property(&ns, &imp.name)?;
            match imp.desc {
                MetaImportDesc::Function(type_idx) => {
                    let ft =
                        meta.types.get(type_idx as usize).cloned().ok_or_else(|| {
                            self.throw_error("CompileError", "missing function type")
                        })?;
                    if let Some(wasm_func) = wasm_func_of(&val) {
                        if wasm_func.func_type != ft {
                            return Err(self.throw_error(
                                "LinkError",
                                format!(
                                    "WebAssembly import {}.{} function signature mismatch",
                                    imp.module, imp.name
                                ),
                            ));
                        }
                        let import_val = if let Some(name) = &wasm_func.export_name {
                            wasm_func.module.exported_func_import(name)
                        } else {
                            wasm_func.module.exported_func_import("c")
                        }
                        .ok_or_else(|| {
                            self.throw_error(
                                "LinkError",
                                "imported WebAssembly function unavailable",
                            )
                        })?;
                        host_callbacks.push(val);
                        imports.add(imp.module.clone(), imp.name.clone(), import_val);
                    } else if is_callable(&val) {
                        host_callbacks.push(val.clone());
                        let callback = make_js_host_callback(val, ft.clone());
                        imports.add(
                            imp.module.clone(),
                            imp.name.clone(),
                            ImportValue::Function {
                                func_type: ft,
                                callback,
                            },
                        );
                    } else {
                        return Err(self.throw_error(
                            "LinkError",
                            format!(
                                "WebAssembly import {}.{} must be a function",
                                imp.module, imp.name
                            ),
                        ));
                    }
                }
                MetaImportDesc::Memory(_) => {
                    let Some(obj) = wasm_object_of(&val) else {
                        return Err(self.throw_error(
                            "LinkError",
                            format!(
                                "WebAssembly import {}.{} must be a WebAssembly.Memory",
                                imp.module, imp.name
                            ),
                        ));
                    };
                    let WasmObject::Memory(mem_state) = obj.as_ref() else {
                        return Err(self.throw_error(
                            "LinkError",
                            format!(
                                "WebAssembly import {}.{} must be a WebAssembly.Memory",
                                imp.module, imp.name
                            ),
                        ));
                    };
                    imported_memories.push(mem_state.clone());
                    imports.add_memory(
                        imp.module.clone(),
                        imp.name.clone(),
                        mem_state.memory.clone(),
                    );
                }
                MetaImportDesc::Table(_) => {
                    let Some(obj) = wasm_object_of(&val) else {
                        return Err(self.throw_error(
                            "LinkError",
                            format!(
                                "WebAssembly import {}.{} must be a WebAssembly.Table",
                                imp.module, imp.name
                            ),
                        ));
                    };
                    let WasmObject::Table(table_state) = obj.as_ref() else {
                        return Err(self.throw_error(
                            "LinkError",
                            format!(
                                "WebAssembly import {}.{} must be a WebAssembly.Table",
                                imp.module, imp.name
                            ),
                        ));
                    };
                    imports.add_table(
                        imp.module.clone(),
                        imp.name.clone(),
                        table_state.table.clone(),
                    );
                }
                MetaImportDesc::Global(required) => {
                    if let Some(obj) = wasm_object_of(&val)
                        && let WasmObject::Global(global_state) = obj.as_ref()
                    {
                        if global_state.ty != required {
                            return Err(self.throw_error(
                                "LinkError",
                                format!(
                                    "WebAssembly import {}.{} global type mismatch",
                                    imp.module, imp.name
                                ),
                            ));
                        }
                        imports.add_global(
                            imp.module.clone(),
                            imp.name.clone(),
                            global_state.global.clone(),
                        );
                    } else {
                        if required.mutable {
                            return Err(self.throw_error(
                                "LinkError",
                                format!(
                                    "WebAssembly mutable global import {}.{} must be a WebAssembly.Global",
                                    imp.module, imp.name
                                ),
                            ));
                        }
                        // immutable global imports accept raw js values coerced to their type
                        let coerced = match required.value_type {
                            ValueType::I32 | ValueType::F32 | ValueType::F64 => {
                                if !matches!(val, Value::Number(_)) {
                                    return Err(self.throw_error(
                                        "LinkError",
                                        format!(
                                            "WebAssembly import {}.{} must be a number or WebAssembly.Global",
                                            imp.module, imp.name
                                        ),
                                    ));
                                }
                                self.js_to_wasm_val(val, required.value_type)?
                            }
                            ValueType::I64 => {
                                if !matches!(val, Value::BigInt(_)) {
                                    return Err(self.throw_error(
                                        "LinkError",
                                        format!(
                                            "WebAssembly import {}.{} must be a BigInt or WebAssembly.Global",
                                            imp.module, imp.name
                                        ),
                                    ));
                                }
                                self.js_to_wasm_val(val, required.value_type)?
                            }
                            ValueType::FuncRef | ValueType::ExternRef => {
                                self.js_to_wasm_val(val, required.value_type).map_err(|_| {
                                    self.throw_error(
                                        "LinkError",
                                        format!(
                                            "WebAssembly import {}.{} reference type mismatch",
                                            imp.module, imp.name
                                        ),
                                    )
                                })?
                            }
                            ValueType::V128 => {
                                return Err(self.throw_error(
                                    "LinkError",
                                    format!(
                                        "WebAssembly import {}.{} v128 global requires WebAssembly.Global",
                                        imp.module, imp.name
                                    ),
                                ));
                            }
                        };
                        let global = Rc::new(RefCell::new(Global::new(coerced, false)));
                        imports.add_global(imp.module.clone(), imp.name.clone(), global);
                    }
                }
            }
        }
        Ok((imports, host_callbacks, imported_memories))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn instantiate_wasm_module(
        &mut self,
        module_state: &Rc<WasmModuleState>,
        import_obj: Value,
        prototype: Option<ObjectHandle>,
    ) -> Result<Value, ScriptError> {
        let (imports, host_callbacks, imported_memories) =
            self.build_wasm_imports(&module_state.meta, import_obj)?;
        for mem in &imported_memories {
            self.wasm_state.register_memory(mem);
        }
        // root host callbacks during instantiation in case start invokes js and triggers gc
        let root_base = self.temp_roots.len();
        for cb in &host_callbacks {
            self.temp_roots.push(cb.clone());
        }
        self.wasm_state.sync_all_js_to_wasm();
        self.wasm_state.host_exception = None;
        let core_res = {
            let _guard = ActiveRuntimeGuard::enter(self);
            WasmCoreModule::instantiate_with_imports(&module_state.bytes, &imports)
        };
        self.wasm_state.sync_all_wasm_to_js();
        self.temp_roots.truncate(root_base);
        if let Some(thrown) = self.wasm_state.host_exception.take() {
            return Err(self.throw_value(thrown));
        }
        let core = Rc::new(core_res.map_err(|err| self.classify_instantiate_error(err))?);

        let func_types: Rc<Vec<FuncType>> = Rc::new(
            module_state
                .meta
                .func_type_indices
                .iter()
                .map(|&ti| module_state.meta.types[ti as usize].clone())
                .collect(),
        );
        let inst_state = Rc::new(WasmInstanceState {
            _module: core.clone(),
            exports: RefCell::new(None),
            func_types: func_types.clone(),
            exported_func_wrappers: RefCell::new(Vec::new()),
            host_callbacks,
        });

        let exports_obj = new_object(JsObject::with_prototype(None, ObjectClass::Ordinary));
        let mut mem_cache: Vec<(u32, ObjectHandle)> = Vec::new();
        let mut tbl_cache: Vec<(u32, ObjectHandle)> = Vec::new();
        let mut glb_cache: Vec<(u32, ObjectHandle)> = Vec::new();

        for exp in &module_state.meta.exports {
            let value = match exp.kind {
                ExportKind::Function(func_index) => {
                    if let Some((_, existing)) = inst_state
                        .exported_func_wrappers
                        .borrow()
                        .iter()
                        .find(|(idx, _)| *idx == func_index)
                    {
                        Value::Object(existing.clone())
                    } else {
                        let ft = func_types[func_index as usize].clone();
                        let arity = ft.params.len();
                        let fn_state = Rc::new(WasmFuncState {
                            instance: Some(inst_state.clone()),
                            module: core.clone(),
                            func_index,
                            func_type: ft,
                            export_name: Some(exp.name.clone()),
                            funcref: RefCell::new(None),
                        });
                        let obj =
                            self.make_wasm_func_object(fn_state, &func_index.to_string(), arity);
                        inst_state
                            .exported_func_wrappers
                            .borrow_mut()
                            .push((func_index, obj.clone()));
                        Value::Object(obj)
                    }
                }
                ExportKind::Memory(mem_idx) => {
                    if let Some((_, existing)) = mem_cache.iter().find(|(i, _)| *i == mem_idx) {
                        Value::Object(existing.clone())
                    } else {
                        let core_mem = core.exported_memory(&exp.name).ok_or_else(|| {
                            self.throw_error("RuntimeError", "missing exported memory")
                        })?;
                        // reuse existing memory wrapper if this memory was imported
                        let state = if let Some(existing) = imported_memories
                            .iter()
                            .find(|m| Rc::ptr_eq(&m.memory, &core_mem))
                        {
                            existing.clone()
                        } else {
                            let s = WasmMemoryState::from_core(core_mem, 0)
                                .map_err(|e| self.throw_error("RuntimeError", e))?;
                            self.wasm_state.register_memory(&s);
                            s
                        };
                        let obj = new_object(JsObject::with_prototype(
                            Some(self.intrinsics.wasm.memory.clone()),
                            ObjectClass::Wasm(Rc::new(WasmObject::Memory(state))),
                        ));
                        mem_cache.push((mem_idx, obj.clone()));
                        Value::Object(obj)
                    }
                }
                ExportKind::Table(tbl_idx) => {
                    if let Some((_, existing)) = tbl_cache.iter().find(|(i, _)| *i == tbl_idx) {
                        Value::Object(existing.clone())
                    } else {
                        let core_tbl = core.exported_table(&exp.name).ok_or_else(|| {
                            self.throw_error("RuntimeError", "missing exported table")
                        })?;
                        let elem_type = module_state.meta.table_types[tbl_idx as usize].elem_type;
                        let state = WasmTableState::from_core(
                            core_tbl,
                            elem_type,
                            Some(Rc::downgrade(&inst_state)),
                        )
                        .map_err(|e| self.throw_error("RuntimeError", e))?;
                        let obj = new_object(JsObject::with_prototype(
                            Some(self.intrinsics.wasm.table.clone()),
                            ObjectClass::Wasm(Rc::new(WasmObject::Table(state))),
                        ));
                        tbl_cache.push((tbl_idx, obj.clone()));
                        Value::Object(obj)
                    }
                }
                ExportKind::Global(glb_idx) => {
                    if let Some((_, existing)) = glb_cache.iter().find(|(i, _)| *i == glb_idx) {
                        Value::Object(existing.clone())
                    } else {
                        let core_glb = core.exported_global(&exp.name).ok_or_else(|| {
                            self.throw_error("RuntimeError", "missing exported global")
                        })?;
                        let ty = module_state.meta.global_types[glb_idx as usize];
                        let state = WasmGlobalState::from_core(core_glb, ty)
                            .map_err(|e| self.throw_error("RuntimeError", e))?;
                        let obj = new_object(JsObject::with_prototype(
                            Some(self.intrinsics.wasm.global.clone()),
                            ObjectClass::Wasm(Rc::new(WasmObject::Global(state))),
                        ));
                        glb_cache.push((glb_idx, obj.clone()));
                        Value::Object(obj)
                    }
                }
            };
            exports_obj.borrow_mut().define(
                exp.name.clone(),
                Property {
                    slot: Slot::Data(value),
                    enumerable: true,
                    writable: false,
                    configurable: false,
                },
            );
        }
        exports_obj.borrow_mut().extensible = false;
        *inst_state.exports.borrow_mut() = Some(exports_obj);

        let proto = prototype.unwrap_or_else(|| self.intrinsics.wasm.instance.clone());
        Ok(Value::Object(new_object(JsObject::with_prototype(
            Some(proto),
            ObjectClass::Wasm(Rc::new(WasmObject::Instance(inst_state))),
        ))))
    }

    fn classify_instantiate_error(&mut self, err: String) -> ScriptError {
        if err.contains("exceeds host limit") || err.contains("memory size overflowed") {
            self.range_error(err)
        } else if err.contains("import") || err.contains("incompatible") || err.contains("mismatch")
        {
            self.throw_error("LinkError", err)
        } else {
            self.throw_error("RuntimeError", err)
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_wasm_exported_function(
        &mut self,
        func: &Rc<WasmFuncState>,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        let mut wasm_args = Vec::with_capacity(func.func_type.params.len());
        for (i, &ty) in func.func_type.params.iter().enumerate() {
            let js_arg = arguments.get(i).cloned().unwrap_or(Value::Undefined);
            wasm_args.push(self.js_to_wasm_val(js_arg, ty)?);
        }
        for &ty in &func.func_type.results {
            if ty == ValueType::V128 {
                return Err(self.type_error(
                    "v128 values cannot be converted between WebAssembly and JavaScript",
                ));
            }
        }
        // root instance callbacks while executing in case reentrant js triggers gc
        let root_base = self.temp_roots.len();
        if let Some(inst) = &func.instance {
            if let Some(exports) = inst.exports.borrow().as_ref() {
                self.temp_roots.push(Value::Object(exports.clone()));
            }
            for cb in &inst.host_callbacks {
                self.temp_roots.push(cb.clone());
            }
        }
        self.wasm_state.sync_all_js_to_wasm();
        self.wasm_state.host_exception = None;
        let result = {
            let _guard = ActiveRuntimeGuard::enter(self);
            func.module
                .invoke_values_with_fuel(func.func_index, &wasm_args, DEFAULT_WASM_FUEL)
        };
        self.wasm_state.sync_all_wasm_to_js();
        self.temp_roots.truncate(root_base);
        if let Some(thrown) = self.wasm_state.host_exception.take() {
            return Err(self.throw_value(thrown));
        }
        let values = result.map_err(|err| {
            // script must not catch the end of its own thread and carry on
            self.interrupted |= err.contains(crate::wasm::WAIT_STOPPED);
            self.throw_error("RuntimeError", err)
        })?;
        let owner_hint = func.instance.as_ref();
        match values.len() {
            0 => Ok(Value::Undefined),
            1 => self.wasm_val_to_js(values.into_iter().next().expect("one"), owner_hint),
            _ => {
                let mut out = Vec::with_capacity(values.len());
                for val in values {
                    out.push(self.wasm_val_to_js(val, owner_hint)?);
                }
                Ok(Self::new_array(out))
            }
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    pub(super) fn call_wasm(
        &mut self,
        member: &WasmMember,
        this: Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        use WasmMember as M;
        match member {
            M::Function(func) => self.call_wasm_exported_function(func, arguments),
            M::Validate => {
                let first = arguments.first().cloned().unwrap_or(Value::Undefined);
                let bytes = self.wasm_buffer_source_bytes(&first)?;
                Ok(Value::Bool(validate_wasm_bytes(&bytes).is_ok()))
            }
            M::Compile => {
                let first = arguments.first().cloned().unwrap_or(Value::Undefined);
                let res = self
                    .wasm_buffer_source_bytes(&first)
                    .and_then(|bytes| self.compile_wasm_module(bytes, None));
                Ok(Value::Promise(match res {
                    Ok(module) => self.fulfilled_promise(module),
                    Err(err) => {
                        let reason = self.take_thrown(err);
                        self.rejected_promise_value(reason)
                    }
                }))
            }
            M::Instantiate => {
                let first = arguments.first().cloned().unwrap_or(Value::Undefined);
                let import_obj = arguments.get(1).cloned().unwrap_or(Value::Undefined);
                let res = if let Some(obj) = wasm_object_of(&first)
                    && let WasmObject::Module(mod_state) = obj.as_ref()
                {
                    self.instantiate_wasm_module(mod_state, import_obj, None)
                } else {
                    self.wasm_buffer_source_bytes(&first).and_then(|bytes| {
                        let module_val = self.compile_wasm_module(bytes, None)?;
                        let Some(obj) = wasm_object_of(&module_val) else {
                            unreachable!("compile_wasm_module returns WasmObject::Module");
                        };
                        let WasmObject::Module(mod_state) = obj.as_ref() else {
                            unreachable!("compile_wasm_module returns WasmObject::Module");
                        };
                        let instance_val =
                            self.instantiate_wasm_module(mod_state, import_obj, None)?;
                        Ok(plain_object([
                            ("module".to_string(), module_val),
                            ("instance".to_string(), instance_val),
                        ]))
                    })
                };
                Ok(Value::Promise(match res {
                    Ok(val) => self.fulfilled_promise(val),
                    Err(err) => {
                        let reason = self.take_thrown(err);
                        self.rejected_promise_value(reason)
                    }
                }))
            }
            M::CompileStreaming | M::InstantiateStreaming => {
                let instantiate = matches!(member, M::InstantiateStreaming);
                let source = arguments.first().cloned().unwrap_or(Value::Undefined);
                let import_obj = Rc::new(arguments.get(1).cloned().unwrap_or(Value::Undefined));
                let resolved = self.promise_resolve_intrinsic(source)?;
                let read_step = self.native_function(Native::Wasm(M::StreamingArrayBuffer), "", 1);
                let finish_step = self.native_function(
                    Native::Wasm(M::StreamingFinish {
                        instantiate,
                        import_obj,
                    }),
                    "",
                    1,
                );
                let buf_promise = self.invoke_then(resolved, vec![read_step])?;
                self.invoke_then(buf_promise, vec![finish_step])
            }
            M::StreamingArrayBuffer => {
                let response = arguments.first().cloned().unwrap_or(Value::Undefined);
                let Value::Response(resp_data) = response.resolve() else {
                    return Err(self.type_error(
                        "Failed to execute streaming WebAssembly: argument 1 must be a Response or Promise resolving to a Response",
                    ));
                };
                let ok = resp_data.status >= 200 && resp_data.status < 300;
                if !ok {
                    return Err(self.type_error(
                        "WebAssembly streaming response has unsuccessful HTTP status",
                    ));
                }
                let ab = self.get_property(&response, "arrayBuffer")?;
                self.call_function(ab, response, Vec::new())
            }
            M::StreamingFinish {
                instantiate,
                import_obj,
            } => {
                let bytes_val = arguments.first().cloned().unwrap_or(Value::Undefined);
                let target = if *instantiate {
                    M::Instantiate
                } else {
                    M::Compile
                };
                self.call_wasm(
                    &target,
                    Value::Undefined,
                    vec![bytes_val, (**import_obj).clone()],
                )
            }
            M::ModuleExports | M::ModuleImports | M::ModuleCustomSections => {
                self.call_wasm_module_static(member, arguments)
            }
            M::InstanceExports => {
                let Some(obj) = wasm_object_of(&this) else {
                    return Err(self.type_error("Illegal invocation: not a WebAssembly.Instance"));
                };
                let WasmObject::Instance(inst) = obj.as_ref() else {
                    return Err(self.type_error("Illegal invocation: not a WebAssembly.Instance"));
                };
                Ok(inst
                    .exports
                    .borrow()
                    .clone()
                    .map_or(Value::Undefined, Value::Object))
            }
            M::MemoryBuffer | M::MemoryGrow => self.call_wasm_memory(member, this, arguments),
            M::TableLength | M::TableGet | M::TableSet | M::TableGrow => {
                self.call_wasm_table(member, this, arguments)
            }
            M::GlobalGetValue | M::GlobalSetValue | M::GlobalValueOf => {
                self.call_wasm_global(member, this, arguments)
            }
            M::ModuleConstructor
            | M::InstanceConstructor
            | M::MemoryConstructor
            | M::TableConstructor
            | M::GlobalConstructor => {
                Err(self.type_error("WebAssembly constructor requires 'new'"))
            }
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_wasm_module_static(
        &mut self,
        member: &WasmMember,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        let first = arguments.first().cloned().unwrap_or(Value::Undefined);
        let Some(obj) = wasm_object_of(&first) else {
            return Err(self.type_error("Argument 0 must be a WebAssembly.Module"));
        };
        let WasmObject::Module(mod_state) = obj.as_ref() else {
            return Err(self.type_error("Argument 0 must be a WebAssembly.Module"));
        };
        match member {
            WasmMember::ModuleExports => {
                let list = mod_state
                    .meta
                    .exports
                    .iter()
                    .map(|exp| {
                        plain_object([
                            ("name".to_string(), Value::String(exp.name.clone().into())),
                            (
                                "kind".to_string(),
                                Value::String(export_kind_name(exp.kind).into()),
                            ),
                        ])
                    })
                    .collect();
                Ok(Self::new_array(list))
            }
            WasmMember::ModuleImports => {
                let list = mod_state
                    .meta
                    .imports
                    .iter()
                    .map(|imp| {
                        plain_object([
                            (
                                "module".to_string(),
                                Value::String(imp.module.clone().into()),
                            ),
                            ("name".to_string(), Value::String(imp.name.clone().into())),
                            (
                                "kind".to_string(),
                                Value::String(import_kind_name(&imp.desc).into()),
                            ),
                        ])
                    })
                    .collect();
                Ok(Self::new_array(list))
            }
            WasmMember::ModuleCustomSections => {
                if arguments.len() < 2 {
                    return Err(
                        self.type_error("WebAssembly.Module.customSections requires 2 arguments")
                    );
                }
                let section_name = self.coerce_string(arguments[1].clone())?;
                let list = mod_state
                    .meta
                    .custom_sections
                    .iter()
                    .filter(|(name, _)| name == &section_name)
                    .map(|(_, data)| {
                        Value::Bytes(Rc::new(RefCell::new(ByteBuffer {
                            bytes: data.clone(),
                            max: None,
                            detached: false,
                            shared: None,
                        })))
                    })
                    .collect();
                Ok(Self::new_array(list))
            }
            _ => unreachable!("non-static module member"),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_wasm_memory(
        &mut self,
        member: &WasmMember,
        this: Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        let Some(obj) = wasm_object_of(&this) else {
            return Err(self.type_error("Illegal invocation: not a WebAssembly.Memory"));
        };
        let WasmObject::Memory(mem) = obj.as_ref() else {
            return Err(self.type_error("Illegal invocation: not a WebAssembly.Memory"));
        };
        match member {
            WasmMember::MemoryBuffer => Ok(Value::Bytes(mem.current_buffer())),
            WasmMember::MemoryGrow => {
                let delta_val = arguments.first().cloned().unwrap_or(Value::Undefined);
                let delta = self.wasm_enforce_range_u32(delta_val, "Memory.grow delta")?;
                mem.sync_js_to_wasm();
                let old = mem.memory.borrow_mut().grow_pages(delta);
                if old < 0 {
                    mem.sync_wasm_to_js();
                    return Err(self
                        .range_error("WebAssembly.Memory.grow(): Unable to grow instance memory"));
                }
                let new_pages = mem.memory.borrow().pages_count();
                // per spec, even grow(0) detaches the previous array buffer
                mem.detach_and_replace_buffer(new_pages);
                Ok(Value::Number(f64::from(old as u32)))
            }
            _ => unreachable!("non-memory member"),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_wasm_table(
        &mut self,
        member: &WasmMember,
        this: Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        let Some(obj) = wasm_object_of(&this) else {
            return Err(self.type_error("Illegal invocation: not a WebAssembly.Table"));
        };
        let WasmObject::Table(table) = obj.as_ref() else {
            return Err(self.type_error("Illegal invocation: not a WebAssembly.Table"));
        };
        match member {
            WasmMember::TableLength => {
                let len = table
                    .helper
                    .table_size(0)
                    .map_err(|e| self.throw_error("RuntimeError", e))?;
                Ok(Value::Number(f64::from(len)))
            }
            WasmMember::TableGet => {
                let idx_val = arguments.first().cloned().unwrap_or(Value::Undefined);
                let idx = self.wasm_enforce_range_u32(idx_val, "Table.get index")?;
                let len = table
                    .helper
                    .table_size(0)
                    .map_err(|e| self.throw_error("RuntimeError", e))?;
                if idx >= len {
                    return Err(self.range_error("WebAssembly.Table.get(): invalid index"));
                }
                let val = table
                    .helper
                    .call("g", &[Val::I32(idx as i32)])
                    .map_err(|e| self.range_error(e))?
                    .into_iter()
                    .next()
                    .unwrap_or_else(|| default_val(table.elem_type));
                let owner = table
                    .owner_instance
                    .borrow()
                    .as_ref()
                    .and_then(Weak::upgrade);
                self.wasm_val_to_js(val, owner.as_ref())
            }
            WasmMember::TableSet => {
                let idx_val = arguments.first().cloned().unwrap_or(Value::Undefined);
                let idx = self.wasm_enforce_range_u32(idx_val, "Table.set index")?;
                let len = table
                    .helper
                    .table_size(0)
                    .map_err(|e| self.throw_error("RuntimeError", e))?;
                let elem_val = if arguments.len() >= 2 {
                    self.js_to_wasm_val(arguments[1].clone(), table.elem_type)?
                } else if table.elem_type == ValueType::ExternRef {
                    self.js_to_wasm_val(Value::Undefined, ValueType::ExternRef)?
                } else {
                    Val::FuncRef(None)
                };
                if idx >= len {
                    return Err(self.range_error("WebAssembly.Table.set(): invalid index"));
                }
                table
                    .helper
                    .call("s", &[Val::I32(idx as i32), elem_val])
                    .map_err(|e| self.range_error(e))?;
                Ok(Value::Undefined)
            }
            WasmMember::TableGrow => {
                let delta_val = arguments.first().cloned().unwrap_or(Value::Undefined);
                let delta = self.wasm_enforce_range_u32(delta_val, "Table.grow delta")?;
                let init_val = if arguments.len() >= 2 {
                    self.js_to_wasm_val(arguments[1].clone(), table.elem_type)?
                } else if table.elem_type == ValueType::ExternRef {
                    self.js_to_wasm_val(Value::Undefined, ValueType::ExternRef)?
                } else {
                    Val::FuncRef(None)
                };
                let res = table
                    .helper
                    .call("r", &[init_val, Val::I32(delta as i32)])
                    .map_err(|e| self.throw_error("RuntimeError", e))?;
                let old = match res.first() {
                    Some(Val::I32(n)) => *n,
                    _ => -1,
                };
                if old < 0 {
                    return Err(self.range_error("WebAssembly.Table.grow(): failed to grow table"));
                }
                Ok(Value::Number(f64::from(old as u32)))
            }
            _ => unreachable!("non-table member"),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_wasm_global(
        &mut self,
        member: &WasmMember,
        this: Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        let Some(obj) = wasm_object_of(&this) else {
            return Err(self.type_error("Illegal invocation: not a WebAssembly.Global"));
        };
        let WasmObject::Global(global) = obj.as_ref() else {
            return Err(self.type_error("Illegal invocation: not a WebAssembly.Global"));
        };
        match member {
            WasmMember::GlobalGetValue | WasmMember::GlobalValueOf => {
                let val = global
                    .helper
                    .call("g", &[])
                    .map_err(|e| self.throw_error("RuntimeError", e))?
                    .into_iter()
                    .next()
                    .unwrap_or_else(|| default_val(global.ty.value_type));
                self.wasm_val_to_js(val, None)
            }
            WasmMember::GlobalSetValue => {
                if !global.ty.mutable {
                    return Err(self.type_error(
                        "WebAssembly.Global.value: immutable global cannot be modified",
                    ));
                }
                let raw = arguments.first().cloned().unwrap_or(Value::Undefined);
                let val = self.js_to_wasm_val(raw, global.ty.value_type)?;
                global
                    .helper
                    .call("s", &[val])
                    .map_err(|e| self.throw_error("RuntimeError", e))?;
                Ok(Value::Undefined)
            }
            _ => unreachable!("non-global member"),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    pub(super) fn construct_wasm(
        &mut self,
        member: &WasmMember,
        arguments: Vec<Value>,
        new_target: Value,
    ) -> Result<Value, ScriptError> {
        let prototype = match &new_target {
            Value::Object(_) => Some(self.prototype_from_constructor(&new_target)?),
            _ => None,
        };
        match member {
            WasmMember::ModuleConstructor => {
                let first = arguments.first().cloned().unwrap_or(Value::Undefined);
                let bytes = self.wasm_buffer_source_bytes(&first)?;
                self.compile_wasm_module(bytes, prototype)
            }
            WasmMember::InstanceConstructor => {
                let first = arguments.first().cloned().unwrap_or(Value::Undefined);
                let import_obj = arguments.get(1).cloned().unwrap_or(Value::Undefined);
                let Some(obj) = wasm_object_of(&first) else {
                    return Err(self.type_error(
                        "WebAssembly.Instance(): Argument 0 must be a WebAssembly.Module",
                    ));
                };
                let WasmObject::Module(mod_state) = obj.as_ref() else {
                    return Err(self.type_error(
                        "WebAssembly.Instance(): Argument 0 must be a WebAssembly.Module",
                    ));
                };
                self.instantiate_wasm_module(mod_state, import_obj, prototype)
            }
            WasmMember::MemoryConstructor => self.construct_wasm_memory(arguments, prototype),
            WasmMember::TableConstructor => self.construct_wasm_table(arguments, prototype),
            WasmMember::GlobalConstructor => self.construct_wasm_global(arguments, prototype),
            _ => Err(self.type_error("Value is not a constructor")),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn construct_wasm_memory(
        &mut self,
        arguments: Vec<Value>,
        prototype: Option<ObjectHandle>,
    ) -> Result<Value, ScriptError> {
        let desc = arguments.first().cloned().unwrap_or(Value::Undefined);
        if is_primitive(&desc) {
            return Err(
                self.type_error("WebAssembly.Memory(): Argument 0 must be a descriptor object")
            );
        }
        let initial_val = self.get_property(&desc, "initial")?;
        if matches!(initial_val, Value::Undefined) {
            return Err(self.type_error("WebAssembly.Memory(): descriptor requires 'initial'"));
        }
        let initial = self.wasm_enforce_range_u32(initial_val, "Memory initial")?;
        let max_val = self.get_property(&desc, "maximum")?;
        let maximum = if matches!(max_val, Value::Undefined) {
            None
        } else {
            Some(self.wasm_enforce_range_u32(max_val, "Memory maximum")?)
        };
        if initial > SPEC_MAX_MEMORY_PAGES
            || maximum.is_some_and(|m| m > SPEC_MAX_MEMORY_PAGES || initial > m)
        {
            return Err(self.range_error("WebAssembly.Memory(): invalid memory limits"));
        }
        let shared = self.get_property(&desc, "shared")?.truthy();
        if shared && maximum.is_none() {
            return Err(self.type_error("WebAssembly.Memory(): a shared memory requires 'maximum'"));
        }
        let limits = Limits {
            min: initial,
            max: maximum,
        };
        let core_mem = if shared {
            Memory::new_shared(limits)
        } else {
            Memory::new(limits)
        }
        .map_err(|e| self.range_error(e))?;
        let state = WasmMemoryState::from_core(Rc::new(RefCell::new(core_mem)), initial)
            .map_err(|e| self.range_error(e))?;
        self.wasm_state.register_memory(&state);
        let proto = prototype.unwrap_or_else(|| self.intrinsics.wasm.memory.clone());
        Ok(Value::Object(new_object(JsObject::with_prototype(
            Some(proto),
            ObjectClass::Wasm(Rc::new(WasmObject::Memory(state))),
        ))))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn construct_wasm_table(
        &mut self,
        arguments: Vec<Value>,
        prototype: Option<ObjectHandle>,
    ) -> Result<Value, ScriptError> {
        let desc = arguments.first().cloned().unwrap_or(Value::Undefined);
        if is_primitive(&desc) {
            return Err(
                self.type_error("WebAssembly.Table(): Argument 0 must be a descriptor object")
            );
        }
        let elem_prop = self.get_property(&desc, "element")?;
        let elem_str = self.coerce_string(elem_prop)?;
        let Some(elem_type) = parse_js_table_element(&elem_str) else {
            return Err(self.type_error(format!(
                "WebAssembly.Table(): invalid element type '{elem_str}'"
            )));
        };
        let initial_val = self.get_property(&desc, "initial")?;
        if matches!(initial_val, Value::Undefined) {
            return Err(self.type_error("WebAssembly.Table(): descriptor requires 'initial'"));
        }
        let initial = self.wasm_enforce_range_u32(initial_val, "Table initial")?;
        let max_val = self.get_property(&desc, "maximum")?;
        let maximum = if matches!(max_val, Value::Undefined) {
            None
        } else {
            Some(self.wasm_enforce_range_u32(max_val, "Table maximum")?)
        };
        if maximum.is_some_and(|m| initial > m) {
            return Err(self.range_error("WebAssembly.Table(): initial exceeds maximum"));
        }
        let init_val = if arguments.len() >= 2 {
            Some(self.js_to_wasm_val(arguments[1].clone(), elem_type)?)
        } else if elem_type == ValueType::ExternRef {
            Some(self.js_to_wasm_val(Value::Undefined, ValueType::ExternRef)?)
        } else {
            None
        };
        let core_tbl = Table::new_typed(
            elem_type,
            Limits {
                min: initial,
                max: maximum,
            },
        )
        .map_err(|e| self.range_error(e))?;
        let state = WasmTableState::from_core(Rc::new(RefCell::new(core_tbl)), elem_type, None)
            .map_err(|e| self.range_error(e))?;
        if let Some(fill) = init_val {
            for idx in 0..initial {
                state
                    .helper
                    .call("s", &[Val::I32(idx as i32), fill.clone()])
                    .map_err(|e| self.range_error(e))?;
            }
        }
        let proto = prototype.unwrap_or_else(|| self.intrinsics.wasm.table.clone());
        Ok(Value::Object(new_object(JsObject::with_prototype(
            Some(proto),
            ObjectClass::Wasm(Rc::new(WasmObject::Table(state))),
        ))))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn construct_wasm_global(
        &mut self,
        arguments: Vec<Value>,
        prototype: Option<ObjectHandle>,
    ) -> Result<Value, ScriptError> {
        let desc = arguments.first().cloned().unwrap_or(Value::Undefined);
        if is_primitive(&desc) {
            return Err(
                self.type_error("WebAssembly.Global(): Argument 0 must be a descriptor object")
            );
        }
        let ty_prop = self.get_property(&desc, "value")?;
        let ty_str = self.coerce_string(ty_prop)?;
        let Some(value_type) = parse_js_value_type(&ty_str) else {
            return Err(self.type_error(format!(
                "WebAssembly.Global(): invalid value type '{ty_str}'"
            )));
        };
        let mutable_val = self.get_property(&desc, "mutable")?;
        let mutable = super::operations::is_truthy(&mutable_val);
        let init_val = if arguments.len() >= 2 && !matches!(arguments[1], Value::Undefined) {
            self.js_to_wasm_val(arguments[1].clone(), value_type)?
        } else {
            match value_type {
                ValueType::V128 => {
                    return Err(self.type_error(
                        "v128 values cannot be converted between JavaScript and WebAssembly",
                    ));
                }
                ValueType::ExternRef => {
                    self.js_to_wasm_val(Value::Undefined, ValueType::ExternRef)?
                }
                other => default_val(other),
            }
        };
        let ty = GlobalType {
            value_type,
            mutable,
        };
        let core_glb = Rc::new(RefCell::new(Global::new(init_val, mutable)));
        let state = WasmGlobalState::from_core(core_glb, ty)
            .map_err(|e| self.throw_error("RuntimeError", e))?;
        let proto = prototype.unwrap_or_else(|| self.intrinsics.wasm.global.clone());
        Ok(Value::Object(new_object(JsObject::with_prototype(
            Some(proto),
            ObjectClass::Wasm(Rc::new(WasmObject::Global(state))),
        ))))
    }
}

fn make_js_host_callback(callback: Value, func_type: FuncType) -> wasm::HostFn {
    Rc::new(move |args: &[Val]| -> Result<Vec<Val>, String> {
        let rt_ptr = ACTIVE_WASM_RT.with(Cell::get);
        if rt_ptr.is_null() {
            return Err("WebAssembly host runtime is not active".to_string());
        }
        // safety: active runtime guard guarantees exclusive access while wasm is on the call stack
        let rt = unsafe { &mut *rt_ptr };
        rt.wasm_state.sync_all_wasm_to_js();

        let mut js_args = Vec::with_capacity(args.len());
        for val in args {
            match rt.wasm_val_to_js(val.clone(), None) {
                Ok(v) => js_args.push(v),
                Err(err) => {
                    rt.wasm_state.host_exception = Some(rt.take_thrown(err));
                    rt.wasm_state.sync_all_js_to_wasm();
                    return Err(JS_HOST_THROW_SENTINEL.to_string());
                }
            }
        }
        let js_result = match rt.call_function(callback.clone(), Value::Undefined, js_args) {
            Ok(v) => v,
            Err(err) => {
                rt.wasm_state.host_exception = Some(rt.take_thrown(err));
                rt.wasm_state.sync_all_js_to_wasm();
                return Err(JS_HOST_THROW_SENTINEL.to_string());
            }
        };
        let converted = match func_type.results.as_slice() {
            [] => Ok(Vec::new()),
            [ty] => rt.js_to_wasm_val(js_result, *ty).map(|v| vec![v]),
            many => rt.iterate_to_vec(js_result).and_then(|items| {
                if items.len() != many.len() {
                    return Err(rt.type_error(format!(
                        "WebAssembly host function returned {} values, expected {}",
                        items.len(),
                        many.len()
                    )));
                }
                let mut out = Vec::with_capacity(many.len());
                for (item, &ty) in items.into_iter().zip(many) {
                    out.push(rt.js_to_wasm_val(item, ty)?);
                }
                Ok(out)
            }),
        };
        rt.wasm_state.sync_all_js_to_wasm();
        match converted {
            Ok(vals) => Ok(vals),
            Err(err) => {
                rt.wasm_state.host_exception = Some(rt.take_thrown(err));
                Err(JS_HOST_THROW_SENTINEL.to_string())
            }
        }
    })
}
