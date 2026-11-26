use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

const MAX_WASM_BYTES: usize = 16 * 1024 * 1024;
const MAX_WASM_VECTOR: u32 = 100_000;
const MAX_WASM_FUNCTIONS: usize = 10_000;
const MAX_WASM_LOCALS: usize = 100_000;
const MAX_WASM_CALL_DEPTH: usize = 256;
const MAX_WASM_STACK: usize = 1_000_000;
const MAX_WASM_TABLES: usize = 100;
const MAX_WASM_TABLE_ELEMENTS: u32 = 100_000;
const MAX_WASM_MEMORY_PAGES: u32 = 1024;
const SPEC_MAX_MEMORY_PAGES: u32 = 65_536;
const PAGE_SIZE: usize = 65_536;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ValueType {
    I32,
    I64,
    F32,
    F64,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Val {
    I32(i32),
    I64(i64),
    F32(f32),
    F64(f64),
}

impl Val {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn val_type(self) -> ValueType {
        match self {
            Self::I32(_) => ValueType::I32,
            Self::I64(_) => ValueType::I64,
            Self::F32(_) => ValueType::F32,
            Self::F64(_) => ValueType::F64,
        }
    }

    fn default_for(value_type: ValueType) -> Self {
        match value_type {
            ValueType::I32 => Self::I32(0),
            ValueType::I64 => Self::I64(0),
            ValueType::F32 => Self::F32(0.0),
            ValueType::F64 => Self::F64(0.0),
        }
    }
}

impl PartialEq for Val {
    fn eq(&self, other: &Self) -> bool {
        match (*self, *other) {
            (Self::I32(a), Self::I32(b)) => a == b,
            (Self::I64(a), Self::I64(b)) => a == b,
            (Self::F32(a), Self::F32(b)) => a.to_bits() == b.to_bits(),
            (Self::F64(a), Self::F64(b)) => a.to_bits() == b.to_bits(),
            _ => false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FuncType {
    pub(crate) params: Vec<ValueType>,
    pub(crate) results: Vec<ValueType>,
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
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TableType {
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

#[derive(Clone)]
pub(crate) struct Memory {
    data: Vec<u8>,
    max_pages: Option<u32>,
}

impl Memory {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn new(limits: Limits) -> Result<Self, String> {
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
        let byte_len = (limits.min as usize)
            .checked_mul(PAGE_SIZE)
            .ok_or_else(|| "WebAssembly memory size overflowed".to_string())?;
        Ok(Self {
            data: vec![0; byte_len],
            max_pages: limits.max,
        })
    }

    fn limits(&self) -> Limits {
        Limits {
            min: self.pages(),
            max: self.max_pages,
        }
    }

    fn pages(&self) -> u32 {
        (self.data.len() / PAGE_SIZE) as u32
    }

    fn grow(&mut self, delta: u32) -> i32 {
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
        self.data.resize(new_len, 0);
        old as i32
    }

    fn slice(&self, addr: u64, len: usize) -> Result<&[u8], String> {
        let end = addr
            .checked_add(len as u64)
            .ok_or_else(|| "WebAssembly memory access out of bounds".to_string())?;
        if end > self.data.len() as u64 {
            return Err("WebAssembly memory access out of bounds".to_string());
        }
        let start = addr as usize;
        Ok(&self.data[start..start + len])
    }

    fn slice_mut(&mut self, addr: u64, len: usize) -> Result<&mut [u8], String> {
        let end = addr
            .checked_add(len as u64)
            .ok_or_else(|| "WebAssembly memory access out of bounds".to_string())?;
        if end > self.data.len() as u64 {
            return Err("WebAssembly memory access out of bounds".to_string());
        }
        let start = addr as usize;
        Ok(&mut self.data[start..start + len])
    }
}

#[derive(Clone)]
pub(crate) struct Table {
    elements: Vec<Option<u32>>,
    max: Option<u32>,
}

impl Table {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn new(limits: Limits) -> Result<Self, String> {
        if limits.max.is_some_and(|max| limits.min > max) {
            return Err("WebAssembly table minimum exceeds maximum".to_string());
        }
        if limits.min > MAX_WASM_TABLE_ELEMENTS {
            return Err("WebAssembly table initial size exceeds host limit".to_string());
        }
        Ok(Self {
            elements: vec![None; limits.min as usize],
            max: limits.max,
        })
    }

    fn limits(&self) -> Limits {
        Limits {
            min: self.elements.len() as u32,
            max: self.max,
        }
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
                func_type: FuncType { params, results },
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
}

#[derive(Clone)]
enum FuncEntry {
    Imported { type_index: u32, callback: HostFn },
    Defined(DefinedFunction),
}

impl FuncEntry {
    fn type_index(&self) -> u32 {
        match self {
            Self::Imported { type_index, .. } => *type_index,
            Self::Defined(func) => func.type_index,
        }
    }
}

#[derive(Clone)]
struct DefinedFunction {
    type_index: u32,
    locals: Vec<ValueType>,
    code: Vec<Instr>,
}

struct Store {
    memories: Vec<Rc<RefCell<Memory>>>,
    tables: Vec<Rc<RefCell<Table>>>,
    globals: Vec<Rc<RefCell<Global>>>,
    data_segments: Vec<Vec<u8>>,
    elem_segments: Vec<Vec<Option<u32>>>,
}

#[derive(Clone)]
pub(crate) struct Module {
    types: Vec<FuncType>,
    functions: Vec<FuncEntry>,
    exports: BTreeMap<String, ExportKind>,
    store: Rc<RefCell<Store>>,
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
}

#[derive(Clone, Debug)]
enum Instr {
    Unreachable,
    Nop,
    Block {
        params: u32,
        results: u32,
        end_pc: usize,
    },
    Loop {
        params: u32,
    },
    If {
        params: u32,
        results: u32,
        else_pc: Option<usize>,
        end_pc: usize,
    },
    Else {
        end_pc: usize,
    },
    End,
    Br(u32),
    BrIf(u32),
    BrTable {
        targets: Vec<u32>,
        default: u32,
    },
    Return,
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
    I32Eq,
    I32Ne,
    I32LtS,
    I32LtU,
    I32GtS,
    I32GtU,
    I32LeS,
    I32LeU,
    I32GeS,
    I32GeU,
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
    I32Add,
    I32Sub,
    I32Mul,
    I32DivS,
    I32DivU,
    I32RemS,
    I32RemU,
    I32And,
    I32Or,
    I32Xor,
    I32Shl,
    I32ShrS,
    I32ShrU,
    I32Rotl,
    I32Rotr,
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
}

enum ImportDesc {
    Function(u32),
    Table(TableType),
    Memory(MemoryType),
    Global(GlobalType),
}

struct ParsedImport {
    module: String,
    name: String,
    desc: ImportDesc,
}

#[derive(Clone, Copy)]
enum ConstExpr {
    I32(i32),
    I64(i64),
    F32(f32),
    F64(f64),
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
    mode: ElemMode,
    funcs: Vec<u32>,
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

impl Module {
    pub(crate) fn exported_functions(&self) -> impl Iterator<Item = (&str, u32)> {
        self.exports.iter().filter_map(|(name, kind)| match *kind {
            ExportKind::Function(index) => Some((name.as_str(), index)),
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
        if bytes.len() > MAX_WASM_BYTES {
            return Err("WebAssembly module exceeds the 16 MiB limit".to_string());
        }
        let mut reader = Reader::new(bytes);
        if reader.read_bytes::<4>()? != *b"\0asm" {
            return Err("WebAssembly module has an invalid header".to_string());
        }
        if reader.read_bytes::<4>()? != [1, 0, 0, 0] {
            return Err("only WebAssembly version 1 is supported".to_string());
        }

        let mut types = Vec::new();
        let mut parsed_imports = Vec::new();
        let mut defined_func_types = Vec::new();
        let mut defined_tables = Vec::new();
        let mut defined_memories = Vec::new();
        let mut defined_globals = Vec::new();
        let mut exports = BTreeMap::new();
        let mut start_func: Option<u32> = None;
        let mut parsed_elems = Vec::new();
        let mut data_count: Option<u32> = None;
        let mut raw_bodies = Vec::new();
        let mut parsed_data = Vec::new();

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
                    // custom sections must still start with a valid utf-8 name
                    let _ = section.read_name()?;
                }
                1 => parse_type_section(&mut section, &mut types)?,
                2 => parse_import_section(&mut section, &mut parsed_imports)?,
                3 => parse_function_section(&mut section, &mut defined_func_types)?,
                4 => parse_table_section(&mut section, &mut defined_tables)?,
                5 => parse_memory_section(&mut section, &mut defined_memories)?,
                6 => parse_global_section(&mut section, &mut defined_globals)?,
                7 => parse_export_section(&mut section, &mut exports)?,
                8 => start_func = Some(section.read_u32()?),
                9 => parse_element_section(&mut section, &mut parsed_elems)?,
                12 => data_count = Some(section.read_u32()?),
                10 => parse_code_section(&mut section, &mut raw_bodies)?,
                11 => parse_data_section(&mut section, &mut parsed_data)?,
                _ => return Err(format!("unknown WebAssembly section {section_id}")),
            }
            if section_id != 0 && !section.is_empty() {
                return Err(format!(
                    "WebAssembly section {section_id} has trailing bytes"
                ));
            }
        }

        if defined_func_types.len() != raw_bodies.len() {
            return Err(
                "WebAssembly function and code sections have different lengths".to_string(),
            );
        }
        if let Some(expected_data) = data_count
            && expected_data as usize != parsed_data.len()
        {
            return Err(
                "WebAssembly data count section does not match data section length".to_string(),
            );
        }

        // build index spaces and validate module-level declarations before linking imports
        let mut func_type_indices: Vec<u32> = Vec::new();
        let mut table_types: Vec<TableType> = Vec::new();
        let mut memory_types: Vec<MemoryType> = Vec::new();
        let mut global_types: Vec<GlobalType> = Vec::new();
        let mut imported_global_count = 0usize;

        for import in &parsed_imports {
            match import.desc {
                ImportDesc::Function(type_index) => {
                    if types.get(type_index as usize).is_none() {
                        return Err(
                            "WebAssembly imported function refers to a missing type".to_string()
                        );
                    }
                    func_type_indices.push(type_index);
                }
                ImportDesc::Table(table_type) => {
                    table_types.push(table_type);
                }
                ImportDesc::Memory(memory_type) => {
                    memory_types.push(memory_type);
                }
                ImportDesc::Global(global_type) => {
                    global_types.push(global_type);
                    imported_global_count += 1;
                }
            }
        }

        for &type_index in &defined_func_types {
            if types.get(type_index as usize).is_none() {
                return Err("WebAssembly function refers to a missing type".to_string());
            }
            func_type_indices.push(type_index);
        }
        if func_type_indices.len() > MAX_WASM_FUNCTIONS {
            return Err("WebAssembly module has too many functions".to_string());
        }

        table_types.extend_from_slice(&defined_tables);
        if table_types.len() > MAX_WASM_TABLES {
            return Err("WebAssembly module has too many tables".to_string());
        }

        memory_types.extend_from_slice(&defined_memories);
        if memory_types.len() > 1 {
            return Err("WebAssembly 1.0 allows at most one memory".to_string());
        }

        for global in &defined_globals {
            validate_const_expr(
                global.init,
                global.ty.value_type,
                &global_types[..imported_global_count],
            )?;
            global_types.push(global.ty);
        }

        for elem in &parsed_elems {
            if let ElemMode::Active {
                table_index,
                offset,
            } = elem.mode
            {
                if table_types.get(table_index as usize).is_none() {
                    return Err("WebAssembly element segment refers to a missing table".to_string());
                }
                validate_const_expr(offset, ValueType::I32, &global_types)?;
            }
            for &func_idx in &elem.funcs {
                if func_type_indices.get(func_idx as usize).is_none() {
                    return Err(
                        "WebAssembly element segment refers to a missing function".to_string()
                    );
                }
            }
        }

        for data in &parsed_data {
            if let DataMode::Active { mem_index, offset } = data.mode {
                if memory_types.get(mem_index as usize).is_none() {
                    return Err("WebAssembly data segment refers to a missing memory".to_string());
                }
                validate_const_expr(offset, ValueType::I32, &global_types)?;
            }
        }

        for &kind in exports.values() {
            match kind {
                ExportKind::Function(idx) if func_type_indices.get(idx as usize).is_none() => {
                    return Err("WebAssembly export refers to a missing function".to_string());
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

        if let Some(start_idx) = start_func {
            let Some(&type_index) = func_type_indices.get(start_idx as usize) else {
                return Err("WebAssembly start function is out of range".to_string());
            };
            let func_type = &types[type_index as usize];
            if !func_type.params.is_empty() || !func_type.results.is_empty() {
                return Err("WebAssembly start function must have type [] -> []".to_string());
            }
        }

        // decode and statically type-validate every defined function body
        let validation_ctx = ValidationCtx {
            types: &types,
            func_type_indices: &func_type_indices,
            table_count: table_types.len(),
            memory_count: memory_types.len(),
            global_types: &global_types,
            elem_count: parsed_elems.len(),
            data_count,
        };
        let mut defined_functions = Vec::with_capacity(raw_bodies.len());
        for (body, type_index) in raw_bodies.into_iter().zip(defined_func_types) {
            let code = decode_and_validate(&body, type_index, &validation_ctx)?;
            defined_functions.push(DefinedFunction {
                type_index,
                locals: body.locals,
                code,
            });
        }

        // link imports against the validated declarations
        let mut functions = Vec::with_capacity(func_type_indices.len());
        let mut tables = Vec::with_capacity(table_types.len());
        let mut memories = Vec::with_capacity(memory_types.len());
        let mut globals = Vec::with_capacity(global_types.len());

        for import in parsed_imports {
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
                    if *func_type != types[type_index as usize] {
                        return Err(format!(
                            "WebAssembly import {}.{} function signature mismatch",
                            import.module, import.name
                        ));
                    }
                    functions.push(FuncEntry::Imported {
                        type_index,
                        callback: callback.clone(),
                    });
                }
                (ImportDesc::Table(required), ImportValue::Table(table)) => {
                    if !table.borrow().limits().matches(&required.limits) {
                        return Err(format!(
                            "WebAssembly import {}.{} table limits incompatible",
                            import.module, import.name
                        ));
                    }
                    tables.push(table.clone());
                }
                (ImportDesc::Memory(required), ImportValue::Memory(memory)) => {
                    if !memory.borrow().limits().matches(&required.limits) {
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

        for func in defined_functions {
            functions.push(FuncEntry::Defined(func));
        }
        for table_type in defined_tables {
            tables.push(Rc::new(RefCell::new(Table::new(table_type.limits)?)));
        }
        for memory_type in defined_memories {
            memories.push(Rc::new(RefCell::new(Memory::new(memory_type.limits)?)));
        }
        for global in defined_globals {
            let value = eval_const_expr(global.init, &globals)?;
            globals.push(Rc::new(RefCell::new(Global {
                ty: global.ty,
                value,
            })));
        }

        // evaluate all active segment offsets and check bounds before mutating tables/memories
        let mut active_elems = Vec::new();
        let mut elem_segments = Vec::with_capacity(parsed_elems.len());
        for elem in parsed_elems {
            match elem.mode {
                ElemMode::Active {
                    table_index,
                    offset,
                } => {
                    let base = eval_const_i32(offset, &globals)? as u32 as u64;
                    let table_len = tables[table_index as usize].borrow().elements.len() as u64;
                    let end = base
                        .checked_add(elem.funcs.len() as u64)
                        .ok_or_else(|| "WebAssembly element segment out of bounds".to_string())?;
                    if end > table_len {
                        return Err("WebAssembly element segment out of bounds".to_string());
                    }
                    active_elems.push((table_index as usize, base as usize, elem.funcs));
                    // active element segments are dropped after instantiation
                    elem_segments.push(Vec::new());
                }
                ElemMode::Passive => {
                    elem_segments.push(elem.funcs.into_iter().map(Some).collect());
                }
                ElemMode::Declarative => {
                    elem_segments.push(Vec::new());
                }
            }
        }

        let mut active_data = Vec::new();
        let mut data_segments = Vec::with_capacity(parsed_data.len());
        for data in parsed_data {
            match data.mode {
                DataMode::Active { mem_index, offset } => {
                    let base = eval_const_i32(offset, &globals)? as u32 as u64;
                    let mem_len = memories[mem_index as usize].borrow().data.len() as u64;
                    let end = base
                        .checked_add(data.bytes.len() as u64)
                        .ok_or_else(|| "WebAssembly data segment out of bounds".to_string())?;
                    if end > mem_len {
                        return Err("WebAssembly data segment out of bounds".to_string());
                    }
                    active_data.push((mem_index as usize, base as usize, data.bytes));
                    // active data segments are dropped after instantiation
                    data_segments.push(Vec::new());
                }
                DataMode::Passive => {
                    data_segments.push(data.bytes);
                }
            }
        }

        for (table_index, base, funcs) in active_elems {
            let mut table = tables[table_index].borrow_mut();
            for (slot, func_idx) in funcs.into_iter().enumerate() {
                table.elements[base + slot] = Some(func_idx);
            }
        }
        for (mem_index, base, bytes) in active_data {
            let mut memory = memories[mem_index].borrow_mut();
            memory.data[base..base + bytes.len()].copy_from_slice(&bytes);
        }

        let module = Self {
            types,
            functions,
            exports,
            store: Rc::new(RefCell::new(Store {
                memories,
                tables,
                globals,
                data_segments,
                elem_segments,
            })),
        };

        if let Some(start_idx) = start_func {
            let _ = module.invoke_values(start_idx, &[])?;
        }
        Ok(module)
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
        self.execute(function_index, arguments, 0)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn call(&self, export_name: &str, arguments: &[Val]) -> Result<Vec<Val>, String> {
        match self.exports.get(export_name) {
            Some(ExportKind::Function(index)) => self.invoke_values(*index, arguments),
            Some(_) => Err(format!(
                "WebAssembly export {export_name} is not a function"
            )),
            None => Err(format!("WebAssembly export {export_name} not found")),
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn export(&self, name: &str) -> Option<ExportKind> {
        self.exports.get(name).copied()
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
        let mem = mem.borrow();
        Ok(mem.slice(u64::from(offset), len)?.to_vec())
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn write_memory(&self, index: u32, offset: u32, data: &[u8]) -> Result<(), String> {
        let store = self.store.borrow();
        let mem = store
            .memories
            .get(index as usize)
            .ok_or_else(|| "WebAssembly memory index out of range".to_string())?;
        let mut mem = mem.borrow_mut();
        mem.slice_mut(u64::from(offset), data.len())?
            .copy_from_slice(data);
        Ok(())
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
        let Some(ExportKind::Global(index)) = self.exports.get(export_name) else {
            return Err(format!("WebAssembly global export {export_name} not found"));
        };
        let store = self.store.borrow();
        Ok(store.globals[*index as usize].borrow().value)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn set_global(&self, export_name: &str, value: Val) -> Result<(), String> {
        let Some(ExportKind::Global(index)) = self.exports.get(export_name) else {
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

    fn execute(
        &self,
        function_index: u32,
        arguments: &[Val],
        depth: usize,
    ) -> Result<Vec<Val>, String> {
        if depth > MAX_WASM_CALL_DEPTH {
            return Err("WebAssembly call stack limit exceeded".to_string());
        }
        let entry = self
            .functions
            .get(function_index as usize)
            .ok_or_else(|| "WebAssembly call refers to a missing function".to_string())?;
        let func_type = &self.types[entry.type_index() as usize];
        if arguments.len() != func_type.params.len() {
            return Err(format!(
                "WebAssembly function expected {} arguments, received {}",
                func_type.params.len(),
                arguments.len()
            ));
        }
        for (arg, &expected) in arguments.iter().zip(&func_type.params) {
            if arg.val_type() != expected {
                return Err("WebAssembly argument type mismatch".to_string());
            }
        }

        let initial_func = match entry {
            FuncEntry::Imported { callback, .. } => {
                let results = callback(arguments)?;
                if results.len() != func_type.results.len()
                    || results
                        .iter()
                        .zip(&func_type.results)
                        .any(|(val, &expected)| val.val_type() != expected)
                {
                    return Err(
                        "WebAssembly host function returned invalid result types".to_string()
                    );
                }
                return Ok(results);
            }
            FuncEntry::Defined(func) => func,
        };

        let mut func_index = function_index;
        let mut code: &[Instr] = &initial_func.code;
        let mut locals = Vec::with_capacity(arguments.len() + initial_func.locals.len());
        locals.extend_from_slice(arguments);
        locals.extend(initial_func.locals.iter().copied().map(Val::default_for));

        let mut stack: Vec<Val> = Vec::new();
        let mut labels: Vec<ExecLabel> = vec![ExecLabel {
            kind: FrameKind::Function,
            branch_pc: code.len(),
            branch_arity: func_type.results.len(),
            stack_height: 0,
        }];
        let mut frames: Vec<ExecFrame> = Vec::new();
        let mut pc = 0usize;

        let branch =
            |depth_idx: u32, stack: &mut Vec<Val>, labels: &mut Vec<ExecLabel>, pc: &mut usize| {
                let target_idx = labels.len() - 1 - depth_idx as usize;
                let target = labels[target_idx];
                let keep_start = stack.len() - target.branch_arity;
                if keep_start != target.stack_height {
                    for i in 0..target.branch_arity {
                        stack[target.stack_height + i] = stack[keep_start + i];
                    }
                    stack.truncate(target.stack_height + target.branch_arity);
                }
                if target.kind == FrameKind::Loop {
                    labels.truncate(target_idx + 1);
                } else {
                    labels.truncate(target_idx);
                }
                *pc = target.branch_pc;
            };

        loop {
            while pc < code.len() {
                match &code[pc] {
                    Instr::Unreachable => {
                        return Err("WebAssembly unreachable instruction trapped".to_string());
                    }
                    Instr::Nop => pc += 1,
                    Instr::Block {
                        params,
                        results,
                        end_pc,
                    } => {
                        let stack_height = stack.len() - *params as usize;
                        labels.push(ExecLabel {
                            kind: FrameKind::Block,
                            branch_pc: *end_pc + 1,
                            branch_arity: *results as usize,
                            stack_height,
                        });
                        pc += 1;
                    }
                    Instr::Loop { params } => {
                        let stack_height = stack.len() - *params as usize;
                        labels.push(ExecLabel {
                            kind: FrameKind::Loop,
                            branch_pc: pc + 1,
                            branch_arity: *params as usize,
                            stack_height,
                        });
                        pc += 1;
                    }
                    Instr::If {
                        params,
                        results,
                        else_pc,
                        end_pc,
                    } => {
                        let cond = pop_i32(&mut stack);
                        let stack_height = stack.len() - *params as usize;
                        if cond != 0 {
                            labels.push(ExecLabel {
                                kind: FrameKind::If,
                                branch_pc: *end_pc + 1,
                                branch_arity: *results as usize,
                                stack_height,
                            });
                            pc += 1;
                        } else if let Some(else_idx) = else_pc {
                            labels.push(ExecLabel {
                                kind: FrameKind::If,
                                branch_pc: *end_pc + 1,
                                branch_arity: *results as usize,
                                stack_height,
                            });
                            pc = *else_idx + 1;
                        } else {
                            pc = *end_pc + 1;
                        }
                    }
                    Instr::Else { end_pc } => {
                        labels.pop();
                        pc = *end_pc + 1;
                    }
                    Instr::End => {
                        labels.pop();
                        pc += 1;
                    }
                    Instr::Br(target) => {
                        branch(*target, &mut stack, &mut labels, &mut pc);
                    }
                    Instr::BrIf(target) => {
                        if pop_i32(&mut stack) != 0 {
                            branch(*target, &mut stack, &mut labels, &mut pc);
                        } else {
                            pc += 1;
                        }
                    }
                    Instr::BrTable { targets, default } => {
                        let selector = pop_i32(&mut stack) as u32 as usize;
                        let target = targets.get(selector).copied().unwrap_or(*default);
                        branch(target, &mut stack, &mut labels, &mut pc);
                    }
                    Instr::Return => {
                        let top = (labels.len() - 1) as u32;
                        branch(top, &mut stack, &mut labels, &mut pc);
                    }
                    Instr::Call(target) => {
                        let callee_index = *target;
                        let mut active = ExecFrame {
                            func_index,
                            locals: std::mem::take(&mut locals),
                            labels: std::mem::take(&mut labels),
                            pc,
                        };
                        if let Some(next_code) = self.call_callee(
                            callee_index,
                            depth,
                            &mut stack,
                            &mut frames,
                            &mut active,
                        )? {
                            code = next_code;
                        }
                        func_index = active.func_index;
                        locals = active.locals;
                        labels = active.labels;
                        pc = active.pc;
                    }
                    Instr::CallIndirect {
                        type_index,
                        table_index,
                    } => {
                        let elem_index = pop_i32(&mut stack) as u32 as usize;
                        let callee_index = {
                            let store = self.store.borrow();
                            let table = store.tables[*table_index as usize].borrow();
                            let slot = table.elements.get(elem_index).ok_or_else(|| {
                                "WebAssembly indirect call index out of bounds".to_string()
                            })?;
                            slot.ok_or_else(|| {
                                "WebAssembly indirect call hit uninitialized table element"
                                    .to_string()
                            })?
                        };
                        let expected_type = &self.types[*type_index as usize];
                        let actual_type = &self.types
                            [self.functions[callee_index as usize].type_index() as usize];
                        if actual_type != expected_type {
                            return Err("WebAssembly indirect call signature mismatch".to_string());
                        }
                        let mut active = ExecFrame {
                            func_index,
                            locals: std::mem::take(&mut locals),
                            labels: std::mem::take(&mut labels),
                            pc,
                        };
                        if let Some(next_code) = self.call_callee(
                            callee_index,
                            depth,
                            &mut stack,
                            &mut frames,
                            &mut active,
                        )? {
                            code = next_code;
                        }
                        func_index = active.func_index;
                        locals = active.locals;
                        labels = active.labels;
                        pc = active.pc;
                    }
                    Instr::Drop => {
                        stack.pop();
                        pc += 1;
                    }
                    Instr::Select => {
                        let cond = pop_i32(&mut stack);
                        let val2 = stack.pop().expect("validated stack");
                        let val1 = stack.pop().expect("validated stack");
                        push_val(&mut stack, if cond != 0 { val1 } else { val2 })?;
                        pc += 1;
                    }
                    Instr::LocalGet(idx) => {
                        push_val(&mut stack, locals[*idx as usize])?;
                        pc += 1;
                    }
                    Instr::LocalSet(idx) => {
                        locals[*idx as usize] = stack.pop().expect("validated stack");
                        pc += 1;
                    }
                    Instr::LocalTee(idx) => {
                        locals[*idx as usize] = *stack.last().expect("validated stack");
                        pc += 1;
                    }
                    Instr::GlobalGet(idx) => {
                        let val = self.store.borrow().globals[*idx as usize].borrow().value;
                        push_val(&mut stack, val)?;
                        pc += 1;
                    }
                    Instr::GlobalSet(idx) => {
                        let val = stack.pop().expect("validated stack");
                        self.store.borrow().globals[*idx as usize]
                            .borrow_mut()
                            .value = val;
                        pc += 1;
                    }
                    Instr::I32Load(arg) => {
                        let addr = effective_addr(pop_i32(&mut stack), arg.offset);
                        let val = i32::from_le_bytes(self.load_array(addr)?);
                        push_val(&mut stack, Val::I32(val))?;
                        pc += 1;
                    }
                    Instr::I64Load(arg) => {
                        let addr = effective_addr(pop_i32(&mut stack), arg.offset);
                        let val = i64::from_le_bytes(self.load_array(addr)?);
                        push_val(&mut stack, Val::I64(val))?;
                        pc += 1;
                    }
                    Instr::F32Load(arg) => {
                        let addr = effective_addr(pop_i32(&mut stack), arg.offset);
                        let val = f32::from_le_bytes(self.load_array(addr)?);
                        push_val(&mut stack, Val::F32(val))?;
                        pc += 1;
                    }
                    Instr::F64Load(arg) => {
                        let addr = effective_addr(pop_i32(&mut stack), arg.offset);
                        let val = f64::from_le_bytes(self.load_array(addr)?);
                        push_val(&mut stack, Val::F64(val))?;
                        pc += 1;
                    }
                    Instr::I32Load8S(arg) => {
                        let addr = effective_addr(pop_i32(&mut stack), arg.offset);
                        let [b] = self.load_array(addr)?;
                        push_val(&mut stack, Val::I32(i32::from(b as i8)))?;
                        pc += 1;
                    }
                    Instr::I32Load8U(arg) => {
                        let addr = effective_addr(pop_i32(&mut stack), arg.offset);
                        let [b] = self.load_array(addr)?;
                        push_val(&mut stack, Val::I32(i32::from(b)))?;
                        pc += 1;
                    }
                    Instr::I32Load16S(arg) => {
                        let addr = effective_addr(pop_i32(&mut stack), arg.offset);
                        let val = i32::from(i16::from_le_bytes(self.load_array(addr)?));
                        push_val(&mut stack, Val::I32(val))?;
                        pc += 1;
                    }
                    Instr::I32Load16U(arg) => {
                        let addr = effective_addr(pop_i32(&mut stack), arg.offset);
                        let val = i32::from(u16::from_le_bytes(self.load_array(addr)?));
                        push_val(&mut stack, Val::I32(val))?;
                        pc += 1;
                    }
                    Instr::I64Load8S(arg) => {
                        let addr = effective_addr(pop_i32(&mut stack), arg.offset);
                        let [b] = self.load_array(addr)?;
                        push_val(&mut stack, Val::I64(i64::from(b as i8)))?;
                        pc += 1;
                    }
                    Instr::I64Load8U(arg) => {
                        let addr = effective_addr(pop_i32(&mut stack), arg.offset);
                        let [b] = self.load_array(addr)?;
                        push_val(&mut stack, Val::I64(i64::from(b)))?;
                        pc += 1;
                    }
                    Instr::I64Load16S(arg) => {
                        let addr = effective_addr(pop_i32(&mut stack), arg.offset);
                        let val = i64::from(i16::from_le_bytes(self.load_array(addr)?));
                        push_val(&mut stack, Val::I64(val))?;
                        pc += 1;
                    }
                    Instr::I64Load16U(arg) => {
                        let addr = effective_addr(pop_i32(&mut stack), arg.offset);
                        let val = i64::from(u16::from_le_bytes(self.load_array(addr)?));
                        push_val(&mut stack, Val::I64(val))?;
                        pc += 1;
                    }
                    Instr::I64Load32S(arg) => {
                        let addr = effective_addr(pop_i32(&mut stack), arg.offset);
                        let val = i64::from(i32::from_le_bytes(self.load_array(addr)?));
                        push_val(&mut stack, Val::I64(val))?;
                        pc += 1;
                    }
                    Instr::I64Load32U(arg) => {
                        let addr = effective_addr(pop_i32(&mut stack), arg.offset);
                        let val = i64::from(u32::from_le_bytes(self.load_array(addr)?));
                        push_val(&mut stack, Val::I64(val))?;
                        pc += 1;
                    }
                    Instr::I32Store(arg) => {
                        let val = pop_i32(&mut stack);
                        let addr = effective_addr(pop_i32(&mut stack), arg.offset);
                        self.store_bytes(addr, &val.to_le_bytes())?;
                        pc += 1;
                    }
                    Instr::I64Store(arg) => {
                        let val = pop_i64(&mut stack);
                        let addr = effective_addr(pop_i32(&mut stack), arg.offset);
                        self.store_bytes(addr, &val.to_le_bytes())?;
                        pc += 1;
                    }
                    Instr::F32Store(arg) => {
                        let val = pop_f32(&mut stack);
                        let addr = effective_addr(pop_i32(&mut stack), arg.offset);
                        self.store_bytes(addr, &val.to_le_bytes())?;
                        pc += 1;
                    }
                    Instr::F64Store(arg) => {
                        let val = pop_f64(&mut stack);
                        let addr = effective_addr(pop_i32(&mut stack), arg.offset);
                        self.store_bytes(addr, &val.to_le_bytes())?;
                        pc += 1;
                    }
                    Instr::I32Store8(arg) => {
                        let val = pop_i32(&mut stack);
                        let addr = effective_addr(pop_i32(&mut stack), arg.offset);
                        self.store_bytes(addr, &[val as u8])?;
                        pc += 1;
                    }
                    Instr::I32Store16(arg) => {
                        let val = pop_i32(&mut stack);
                        let addr = effective_addr(pop_i32(&mut stack), arg.offset);
                        self.store_bytes(addr, &(val as u16).to_le_bytes())?;
                        pc += 1;
                    }
                    Instr::I64Store8(arg) => {
                        let val = pop_i64(&mut stack);
                        let addr = effective_addr(pop_i32(&mut stack), arg.offset);
                        self.store_bytes(addr, &[val as u8])?;
                        pc += 1;
                    }
                    Instr::I64Store16(arg) => {
                        let val = pop_i64(&mut stack);
                        let addr = effective_addr(pop_i32(&mut stack), arg.offset);
                        self.store_bytes(addr, &(val as u16).to_le_bytes())?;
                        pc += 1;
                    }
                    Instr::I64Store32(arg) => {
                        let val = pop_i64(&mut stack);
                        let addr = effective_addr(pop_i32(&mut stack), arg.offset);
                        self.store_bytes(addr, &(val as u32).to_le_bytes())?;
                        pc += 1;
                    }
                    Instr::MemorySize(mem_idx) => {
                        let pages = self.store.borrow().memories[*mem_idx as usize]
                            .borrow()
                            .pages();
                        push_val(&mut stack, Val::I32(pages as i32))?;
                        pc += 1;
                    }
                    Instr::MemoryGrow(mem_idx) => {
                        let delta = pop_i32(&mut stack) as u32;
                        let old = self.store.borrow().memories[*mem_idx as usize]
                            .borrow_mut()
                            .grow(delta);
                        push_val(&mut stack, Val::I32(old))?;
                        pc += 1;
                    }
                    Instr::I32Const(v) => {
                        push_val(&mut stack, Val::I32(*v))?;
                        pc += 1;
                    }
                    Instr::I64Const(v) => {
                        push_val(&mut stack, Val::I64(*v))?;
                        pc += 1;
                    }
                    Instr::F32Const(v) => {
                        push_val(&mut stack, Val::F32(*v))?;
                        pc += 1;
                    }
                    Instr::F64Const(v) => {
                        push_val(&mut stack, Val::F64(*v))?;
                        pc += 1;
                    }
                    Instr::I32Eqz => {
                        let v = pop_i32(&mut stack);
                        push_val(&mut stack, Val::I32(i32::from(v == 0)))?;
                        pc += 1;
                    }
                    Instr::I32Eq => bin_i32_cmp(&mut stack, &mut pc, |a, b| a == b)?,
                    Instr::I32Ne => bin_i32_cmp(&mut stack, &mut pc, |a, b| a != b)?,
                    Instr::I32LtS => bin_i32_cmp(&mut stack, &mut pc, |a, b| a < b)?,
                    Instr::I32LtU => {
                        bin_i32_cmp(&mut stack, &mut pc, |a, b| (a as u32) < (b as u32))?
                    }
                    Instr::I32GtS => bin_i32_cmp(&mut stack, &mut pc, |a, b| a > b)?,
                    Instr::I32GtU => {
                        bin_i32_cmp(&mut stack, &mut pc, |a, b| (a as u32) > (b as u32))?
                    }
                    Instr::I32LeS => bin_i32_cmp(&mut stack, &mut pc, |a, b| a <= b)?,
                    Instr::I32LeU => {
                        bin_i32_cmp(&mut stack, &mut pc, |a, b| (a as u32) <= (b as u32))?
                    }
                    Instr::I32GeS => bin_i32_cmp(&mut stack, &mut pc, |a, b| a >= b)?,
                    Instr::I32GeU => {
                        bin_i32_cmp(&mut stack, &mut pc, |a, b| (a as u32) >= (b as u32))?
                    }
                    Instr::I64Eqz => {
                        let v = pop_i64(&mut stack);
                        push_val(&mut stack, Val::I32(i32::from(v == 0)))?;
                        pc += 1;
                    }
                    Instr::I64Eq => bin_i64_cmp(&mut stack, &mut pc, |a, b| a == b)?,
                    Instr::I64Ne => bin_i64_cmp(&mut stack, &mut pc, |a, b| a != b)?,
                    Instr::I64LtS => bin_i64_cmp(&mut stack, &mut pc, |a, b| a < b)?,
                    Instr::I64LtU => {
                        bin_i64_cmp(&mut stack, &mut pc, |a, b| (a as u64) < (b as u64))?
                    }
                    Instr::I64GtS => bin_i64_cmp(&mut stack, &mut pc, |a, b| a > b)?,
                    Instr::I64GtU => {
                        bin_i64_cmp(&mut stack, &mut pc, |a, b| (a as u64) > (b as u64))?
                    }
                    Instr::I64LeS => bin_i64_cmp(&mut stack, &mut pc, |a, b| a <= b)?,
                    Instr::I64LeU => {
                        bin_i64_cmp(&mut stack, &mut pc, |a, b| (a as u64) <= (b as u64))?
                    }
                    Instr::I64GeS => bin_i64_cmp(&mut stack, &mut pc, |a, b| a >= b)?,
                    Instr::I64GeU => {
                        bin_i64_cmp(&mut stack, &mut pc, |a, b| (a as u64) >= (b as u64))?
                    }
                    Instr::F32Eq => bin_f32_cmp(&mut stack, &mut pc, |a, b| a == b)?,
                    Instr::F32Ne => bin_f32_cmp(&mut stack, &mut pc, |a, b| a != b)?,
                    Instr::F32Lt => bin_f32_cmp(&mut stack, &mut pc, |a, b| a < b)?,
                    Instr::F32Gt => bin_f32_cmp(&mut stack, &mut pc, |a, b| a > b)?,
                    Instr::F32Le => bin_f32_cmp(&mut stack, &mut pc, |a, b| a <= b)?,
                    Instr::F32Ge => bin_f32_cmp(&mut stack, &mut pc, |a, b| a >= b)?,
                    Instr::F64Eq => bin_f64_cmp(&mut stack, &mut pc, |a, b| a == b)?,
                    Instr::F64Ne => bin_f64_cmp(&mut stack, &mut pc, |a, b| a != b)?,
                    Instr::F64Lt => bin_f64_cmp(&mut stack, &mut pc, |a, b| a < b)?,
                    Instr::F64Gt => bin_f64_cmp(&mut stack, &mut pc, |a, b| a > b)?,
                    Instr::F64Le => bin_f64_cmp(&mut stack, &mut pc, |a, b| a <= b)?,
                    Instr::F64Ge => bin_f64_cmp(&mut stack, &mut pc, |a, b| a >= b)?,
                    Instr::I32Clz => un_i32(&mut stack, &mut pc, |v| v.leading_zeros() as i32)?,
                    Instr::I32Ctz => un_i32(&mut stack, &mut pc, |v| v.trailing_zeros() as i32)?,
                    Instr::I32Popcnt => un_i32(&mut stack, &mut pc, |v| v.count_ones() as i32)?,
                    Instr::I32Add => bin_i32(&mut stack, &mut pc, i32::wrapping_add)?,
                    Instr::I32Sub => bin_i32(&mut stack, &mut pc, i32::wrapping_sub)?,
                    Instr::I32Mul => bin_i32(&mut stack, &mut pc, i32::wrapping_mul)?,
                    Instr::I32DivS => {
                        let b = pop_i32(&mut stack);
                        let a = pop_i32(&mut stack);
                        if b == 0 {
                            return Err("WebAssembly i32.div_s divided by zero".to_string());
                        }
                        if a == i32::MIN && b == -1 {
                            return Err("WebAssembly i32.div_s overflowed".to_string());
                        }
                        push_val(&mut stack, Val::I32(a.wrapping_div(b)))?;
                        pc += 1;
                    }
                    Instr::I32DivU => {
                        let b = pop_i32(&mut stack) as u32;
                        let a = pop_i32(&mut stack) as u32;
                        if b == 0 {
                            return Err("WebAssembly i32.div_u divided by zero".to_string());
                        }
                        push_val(&mut stack, Val::I32((a / b) as i32))?;
                        pc += 1;
                    }
                    Instr::I32RemS => {
                        let b = pop_i32(&mut stack);
                        let a = pop_i32(&mut stack);
                        if b == 0 {
                            return Err("WebAssembly i32.rem_s divided by zero".to_string());
                        }
                        // wasm spec defines i32.rem_s(i32::min, -1) == 0 without trapping
                        let r = if a == i32::MIN && b == -1 {
                            0
                        } else {
                            a.wrapping_rem(b)
                        };
                        push_val(&mut stack, Val::I32(r))?;
                        pc += 1;
                    }
                    Instr::I32RemU => {
                        let b = pop_i32(&mut stack) as u32;
                        let a = pop_i32(&mut stack) as u32;
                        if b == 0 {
                            return Err("WebAssembly i32.rem_u divided by zero".to_string());
                        }
                        push_val(&mut stack, Val::I32((a % b) as i32))?;
                        pc += 1;
                    }
                    Instr::I32And => bin_i32(&mut stack, &mut pc, |a, b| a & b)?,
                    Instr::I32Or => bin_i32(&mut stack, &mut pc, |a, b| a | b)?,
                    Instr::I32Xor => bin_i32(&mut stack, &mut pc, |a, b| a ^ b)?,
                    Instr::I32Shl => bin_i32(&mut stack, &mut pc, |a, b| a.wrapping_shl(b as u32))?,
                    Instr::I32ShrS => {
                        bin_i32(&mut stack, &mut pc, |a, b| a.wrapping_shr(b as u32))?
                    }
                    Instr::I32ShrU => bin_i32(&mut stack, &mut pc, |a, b| {
                        ((a as u32).wrapping_shr(b as u32)) as i32
                    })?,
                    Instr::I32Rotl => {
                        bin_i32(&mut stack, &mut pc, |a, b| a.rotate_left((b as u32) & 31))?
                    }
                    Instr::I32Rotr => {
                        bin_i32(&mut stack, &mut pc, |a, b| a.rotate_right((b as u32) & 31))?
                    }
                    Instr::I64Clz => un_i64(&mut stack, &mut pc, |v| i64::from(v.leading_zeros()))?,
                    Instr::I64Ctz => {
                        un_i64(&mut stack, &mut pc, |v| i64::from(v.trailing_zeros()))?
                    }
                    Instr::I64Popcnt => un_i64(&mut stack, &mut pc, |v| i64::from(v.count_ones()))?,
                    Instr::I64Add => bin_i64(&mut stack, &mut pc, i64::wrapping_add)?,
                    Instr::I64Sub => bin_i64(&mut stack, &mut pc, i64::wrapping_sub)?,
                    Instr::I64Mul => bin_i64(&mut stack, &mut pc, i64::wrapping_mul)?,
                    Instr::I64DivS => {
                        let b = pop_i64(&mut stack);
                        let a = pop_i64(&mut stack);
                        if b == 0 {
                            return Err("WebAssembly i64.div_s divided by zero".to_string());
                        }
                        if a == i64::MIN && b == -1 {
                            return Err("WebAssembly i64.div_s overflowed".to_string());
                        }
                        push_val(&mut stack, Val::I64(a.wrapping_div(b)))?;
                        pc += 1;
                    }
                    Instr::I64DivU => {
                        let b = pop_i64(&mut stack) as u64;
                        let a = pop_i64(&mut stack) as u64;
                        if b == 0 {
                            return Err("WebAssembly i64.div_u divided by zero".to_string());
                        }
                        push_val(&mut stack, Val::I64((a / b) as i64))?;
                        pc += 1;
                    }
                    Instr::I64RemS => {
                        let b = pop_i64(&mut stack);
                        let a = pop_i64(&mut stack);
                        if b == 0 {
                            return Err("WebAssembly i64.rem_s divided by zero".to_string());
                        }
                        // wasm spec defines i64.rem_s(i64::min, -1) == 0 without trapping
                        let r = if a == i64::MIN && b == -1 {
                            0
                        } else {
                            a.wrapping_rem(b)
                        };
                        push_val(&mut stack, Val::I64(r))?;
                        pc += 1;
                    }
                    Instr::I64RemU => {
                        let b = pop_i64(&mut stack) as u64;
                        let a = pop_i64(&mut stack) as u64;
                        if b == 0 {
                            return Err("WebAssembly i64.rem_u divided by zero".to_string());
                        }
                        push_val(&mut stack, Val::I64((a % b) as i64))?;
                        pc += 1;
                    }
                    Instr::I64And => bin_i64(&mut stack, &mut pc, |a, b| a & b)?,
                    Instr::I64Or => bin_i64(&mut stack, &mut pc, |a, b| a | b)?,
                    Instr::I64Xor => bin_i64(&mut stack, &mut pc, |a, b| a ^ b)?,
                    Instr::I64Shl => bin_i64(&mut stack, &mut pc, |a, b| a.wrapping_shl(b as u32))?,
                    Instr::I64ShrS => {
                        bin_i64(&mut stack, &mut pc, |a, b| a.wrapping_shr(b as u32))?
                    }
                    Instr::I64ShrU => bin_i64(&mut stack, &mut pc, |a, b| {
                        ((a as u64).wrapping_shr(b as u32)) as i64
                    })?,
                    Instr::I64Rotl => {
                        bin_i64(&mut stack, &mut pc, |a, b| a.rotate_left((b as u32) & 63))?
                    }
                    Instr::I64Rotr => {
                        bin_i64(&mut stack, &mut pc, |a, b| a.rotate_right((b as u32) & 63))?
                    }
                    Instr::F32Abs => un_f32(&mut stack, &mut pc, f32::abs)?,
                    Instr::F32Neg => un_f32(&mut stack, &mut pc, |v| -v)?,
                    Instr::F32Ceil => un_f32(&mut stack, &mut pc, f32::ceil)?,
                    Instr::F32Floor => un_f32(&mut stack, &mut pc, f32::floor)?,
                    Instr::F32Trunc => un_f32(&mut stack, &mut pc, f32::trunc)?,
                    Instr::F32Nearest => un_f32(&mut stack, &mut pc, f32::round_ties_even)?,
                    Instr::F32Sqrt => un_f32(&mut stack, &mut pc, f32::sqrt)?,
                    Instr::F32Add => bin_f32(&mut stack, &mut pc, |a, b| a + b)?,
                    Instr::F32Sub => bin_f32(&mut stack, &mut pc, |a, b| a - b)?,
                    Instr::F32Mul => bin_f32(&mut stack, &mut pc, |a, b| a * b)?,
                    Instr::F32Div => bin_f32(&mut stack, &mut pc, |a, b| a / b)?,
                    Instr::F32Min => bin_f32(&mut stack, &mut pc, wasm_min_f32)?,
                    Instr::F32Max => bin_f32(&mut stack, &mut pc, wasm_max_f32)?,
                    Instr::F32Copysign => bin_f32(&mut stack, &mut pc, f32::copysign)?,
                    Instr::F64Abs => un_f64(&mut stack, &mut pc, f64::abs)?,
                    Instr::F64Neg => un_f64(&mut stack, &mut pc, |v| -v)?,
                    Instr::F64Ceil => un_f64(&mut stack, &mut pc, f64::ceil)?,
                    Instr::F64Floor => un_f64(&mut stack, &mut pc, f64::floor)?,
                    Instr::F64Trunc => un_f64(&mut stack, &mut pc, f64::trunc)?,
                    Instr::F64Nearest => un_f64(&mut stack, &mut pc, f64::round_ties_even)?,
                    Instr::F64Sqrt => un_f64(&mut stack, &mut pc, f64::sqrt)?,
                    Instr::F64Add => bin_f64(&mut stack, &mut pc, |a, b| a + b)?,
                    Instr::F64Sub => bin_f64(&mut stack, &mut pc, |a, b| a - b)?,
                    Instr::F64Mul => bin_f64(&mut stack, &mut pc, |a, b| a * b)?,
                    Instr::F64Div => bin_f64(&mut stack, &mut pc, |a, b| a / b)?,
                    Instr::F64Min => bin_f64(&mut stack, &mut pc, wasm_min_f64)?,
                    Instr::F64Max => bin_f64(&mut stack, &mut pc, wasm_max_f64)?,
                    Instr::F64Copysign => bin_f64(&mut stack, &mut pc, f64::copysign)?,
                    Instr::I32WrapI64 => {
                        let v = pop_i64(&mut stack);
                        push_val(&mut stack, Val::I32(v as i32))?;
                        pc += 1;
                    }
                    Instr::I32TruncF32S => {
                        let v = pop_f32(&mut stack);
                        push_val(&mut stack, Val::I32(trunc_f32_to_i32_s(v)?))?;
                        pc += 1;
                    }
                    Instr::I32TruncF32U => {
                        let v = pop_f32(&mut stack);
                        push_val(&mut stack, Val::I32(trunc_f32_to_i32_u(v)? as i32))?;
                        pc += 1;
                    }
                    Instr::I32TruncF64S => {
                        let v = pop_f64(&mut stack);
                        push_val(&mut stack, Val::I32(trunc_f64_to_i32_s(v)?))?;
                        pc += 1;
                    }
                    Instr::I32TruncF64U => {
                        let v = pop_f64(&mut stack);
                        push_val(&mut stack, Val::I32(trunc_f64_to_i32_u(v)? as i32))?;
                        pc += 1;
                    }
                    Instr::I64ExtendI32S => {
                        let v = pop_i32(&mut stack);
                        push_val(&mut stack, Val::I64(i64::from(v)))?;
                        pc += 1;
                    }
                    Instr::I64ExtendI32U => {
                        let v = pop_i32(&mut stack);
                        push_val(&mut stack, Val::I64(i64::from(v as u32)))?;
                        pc += 1;
                    }
                    Instr::I64TruncF32S => {
                        let v = pop_f32(&mut stack);
                        push_val(&mut stack, Val::I64(trunc_f32_to_i64_s(v)?))?;
                        pc += 1;
                    }
                    Instr::I64TruncF32U => {
                        let v = pop_f32(&mut stack);
                        push_val(&mut stack, Val::I64(trunc_f32_to_i64_u(v)? as i64))?;
                        pc += 1;
                    }
                    Instr::I64TruncF64S => {
                        let v = pop_f64(&mut stack);
                        push_val(&mut stack, Val::I64(trunc_f64_to_i64_s(v)?))?;
                        pc += 1;
                    }
                    Instr::I64TruncF64U => {
                        let v = pop_f64(&mut stack);
                        push_val(&mut stack, Val::I64(trunc_f64_to_i64_u(v)? as i64))?;
                        pc += 1;
                    }
                    Instr::F32ConvertI32S => {
                        let v = pop_i32(&mut stack);
                        push_val(&mut stack, Val::F32(v as f32))?;
                        pc += 1;
                    }
                    Instr::F32ConvertI32U => {
                        let v = pop_i32(&mut stack);
                        push_val(&mut stack, Val::F32((v as u32) as f32))?;
                        pc += 1;
                    }
                    Instr::F32ConvertI64S => {
                        let v = pop_i64(&mut stack);
                        push_val(&mut stack, Val::F32(v as f32))?;
                        pc += 1;
                    }
                    Instr::F32ConvertI64U => {
                        let v = pop_i64(&mut stack);
                        push_val(&mut stack, Val::F32((v as u64) as f32))?;
                        pc += 1;
                    }
                    Instr::F32DemoteF64 => {
                        let v = pop_f64(&mut stack);
                        push_val(&mut stack, Val::F32(v as f32))?;
                        pc += 1;
                    }
                    Instr::F64ConvertI32S => {
                        let v = pop_i32(&mut stack);
                        push_val(&mut stack, Val::F64(f64::from(v)))?;
                        pc += 1;
                    }
                    Instr::F64ConvertI32U => {
                        let v = pop_i32(&mut stack);
                        push_val(&mut stack, Val::F64(f64::from(v as u32)))?;
                        pc += 1;
                    }
                    Instr::F64ConvertI64S => {
                        let v = pop_i64(&mut stack);
                        push_val(&mut stack, Val::F64(v as f64))?;
                        pc += 1;
                    }
                    Instr::F64ConvertI64U => {
                        let v = pop_i64(&mut stack);
                        push_val(&mut stack, Val::F64((v as u64) as f64))?;
                        pc += 1;
                    }
                    Instr::F64PromoteF32 => {
                        let v = pop_f32(&mut stack);
                        push_val(&mut stack, Val::F64(f64::from(v)))?;
                        pc += 1;
                    }
                    Instr::I32ReinterpretF32 => {
                        let v = pop_f32(&mut stack);
                        push_val(&mut stack, Val::I32(v.to_bits() as i32))?;
                        pc += 1;
                    }
                    Instr::I64ReinterpretF64 => {
                        let v = pop_f64(&mut stack);
                        push_val(&mut stack, Val::I64(v.to_bits() as i64))?;
                        pc += 1;
                    }
                    Instr::F32ReinterpretI32 => {
                        let v = pop_i32(&mut stack);
                        push_val(&mut stack, Val::F32(f32::from_bits(v as u32)))?;
                        pc += 1;
                    }
                    Instr::F64ReinterpretI64 => {
                        let v = pop_i64(&mut stack);
                        push_val(&mut stack, Val::F64(f64::from_bits(v as u64)))?;
                        pc += 1;
                    }
                    Instr::I32Extend8S => un_i32(&mut stack, &mut pc, |v| i32::from(v as i8))?,
                    Instr::I32Extend16S => un_i32(&mut stack, &mut pc, |v| i32::from(v as i16))?,
                    Instr::I64Extend8S => un_i64(&mut stack, &mut pc, |v| i64::from(v as i8))?,
                    Instr::I64Extend16S => un_i64(&mut stack, &mut pc, |v| i64::from(v as i16))?,
                    Instr::I64Extend32S => un_i64(&mut stack, &mut pc, |v| i64::from(v as i32))?,
                    Instr::I32TruncSatF32S => {
                        let v = pop_f32(&mut stack);
                        push_val(&mut stack, Val::I32(v as i32))?;
                        pc += 1;
                    }
                    Instr::I32TruncSatF32U => {
                        let v = pop_f32(&mut stack);
                        push_val(&mut stack, Val::I32((v as u32) as i32))?;
                        pc += 1;
                    }
                    Instr::I32TruncSatF64S => {
                        let v = pop_f64(&mut stack);
                        push_val(&mut stack, Val::I32(v as i32))?;
                        pc += 1;
                    }
                    Instr::I32TruncSatF64U => {
                        let v = pop_f64(&mut stack);
                        push_val(&mut stack, Val::I32((v as u32) as i32))?;
                        pc += 1;
                    }
                    Instr::I64TruncSatF32S => {
                        let v = pop_f32(&mut stack);
                        push_val(&mut stack, Val::I64(v as i64))?;
                        pc += 1;
                    }
                    Instr::I64TruncSatF32U => {
                        let v = pop_f32(&mut stack);
                        push_val(&mut stack, Val::I64((v as u64) as i64))?;
                        pc += 1;
                    }
                    Instr::I64TruncSatF64S => {
                        let v = pop_f64(&mut stack);
                        push_val(&mut stack, Val::I64(v as i64))?;
                        pc += 1;
                    }
                    Instr::I64TruncSatF64U => {
                        let v = pop_f64(&mut stack);
                        push_val(&mut stack, Val::I64((v as u64) as i64))?;
                        pc += 1;
                    }
                    Instr::MemoryInit {
                        data_index,
                        mem_index,
                    } => {
                        let n = pop_i32(&mut stack) as u32 as u64;
                        let s = pop_i32(&mut stack) as u32 as u64;
                        let d = pop_i32(&mut stack) as u32 as u64;
                        let store = self.store.borrow();
                        let seg = &store.data_segments[*data_index as usize];
                        let mut mem = store.memories[*mem_index as usize].borrow_mut();
                        let s_end = s
                            .checked_add(n)
                            .ok_or_else(|| "WebAssembly memory.init out of bounds".to_string())?;
                        let d_end = d
                            .checked_add(n)
                            .ok_or_else(|| "WebAssembly memory.init out of bounds".to_string())?;
                        if s_end > seg.len() as u64 || d_end > mem.data.len() as u64 {
                            return Err("WebAssembly memory.init out of bounds".to_string());
                        }
                        mem.data[d as usize..d_end as usize]
                            .copy_from_slice(&seg[s as usize..s_end as usize]);
                        pc += 1;
                    }
                    Instr::DataDrop(data_index) => {
                        self.store.borrow_mut().data_segments[*data_index as usize].clear();
                        pc += 1;
                    }
                    Instr::MemoryCopy { dst_mem, src_mem } => {
                        let n = pop_i32(&mut stack) as u32 as u64;
                        let s = pop_i32(&mut stack) as u32 as u64;
                        let d = pop_i32(&mut stack) as u32 as u64;
                        let store = self.store.borrow();
                        if dst_mem == src_mem {
                            let mut mem = store.memories[*dst_mem as usize].borrow_mut();
                            let s_end = s.checked_add(n).ok_or_else(|| {
                                "WebAssembly memory.copy out of bounds".to_string()
                            })?;
                            let d_end = d.checked_add(n).ok_or_else(|| {
                                "WebAssembly memory.copy out of bounds".to_string()
                            })?;
                            if s_end > mem.data.len() as u64 || d_end > mem.data.len() as u64 {
                                return Err("WebAssembly memory.copy out of bounds".to_string());
                            }
                            mem.data.copy_within(s as usize..s_end as usize, d as usize);
                        } else {
                            let src = store.memories[*src_mem as usize].borrow();
                            let mut dst = store.memories[*dst_mem as usize].borrow_mut();
                            let s_end = s.checked_add(n).ok_or_else(|| {
                                "WebAssembly memory.copy out of bounds".to_string()
                            })?;
                            let d_end = d.checked_add(n).ok_or_else(|| {
                                "WebAssembly memory.copy out of bounds".to_string()
                            })?;
                            if s_end > src.data.len() as u64 || d_end > dst.data.len() as u64 {
                                return Err("WebAssembly memory.copy out of bounds".to_string());
                            }
                            dst.data[d as usize..d_end as usize]
                                .copy_from_slice(&src.data[s as usize..s_end as usize]);
                        }
                        pc += 1;
                    }
                    Instr::MemoryFill(mem_index) => {
                        let n = pop_i32(&mut stack) as u32 as u64;
                        let val = pop_i32(&mut stack) as u8;
                        let d = pop_i32(&mut stack) as u32 as u64;
                        let store = self.store.borrow();
                        let mut mem = store.memories[*mem_index as usize].borrow_mut();
                        let d_end = d
                            .checked_add(n)
                            .ok_or_else(|| "WebAssembly memory.fill out of bounds".to_string())?;
                        if d_end > mem.data.len() as u64 {
                            return Err("WebAssembly memory.fill out of bounds".to_string());
                        }
                        mem.data[d as usize..d_end as usize].fill(val);
                        pc += 1;
                    }
                    Instr::TableInit {
                        elem_index,
                        table_index,
                    } => {
                        let n = pop_i32(&mut stack) as u32 as u64;
                        let s = pop_i32(&mut stack) as u32 as u64;
                        let d = pop_i32(&mut stack) as u32 as u64;
                        let store = self.store.borrow();
                        let seg = &store.elem_segments[*elem_index as usize];
                        let mut table = store.tables[*table_index as usize].borrow_mut();
                        let s_end = s
                            .checked_add(n)
                            .ok_or_else(|| "WebAssembly table.init out of bounds".to_string())?;
                        let d_end = d
                            .checked_add(n)
                            .ok_or_else(|| "WebAssembly table.init out of bounds".to_string())?;
                        if s_end > seg.len() as u64 || d_end > table.elements.len() as u64 {
                            return Err("WebAssembly table.init out of bounds".to_string());
                        }
                        table.elements[d as usize..d_end as usize]
                            .copy_from_slice(&seg[s as usize..s_end as usize]);
                        pc += 1;
                    }
                    Instr::ElemDrop(elem_index) => {
                        self.store.borrow_mut().elem_segments[*elem_index as usize].clear();
                        pc += 1;
                    }
                    Instr::TableCopy {
                        dst_table,
                        src_table,
                    } => {
                        let n = pop_i32(&mut stack) as u32 as u64;
                        let s = pop_i32(&mut stack) as u32 as u64;
                        let d = pop_i32(&mut stack) as u32 as u64;
                        let store = self.store.borrow();
                        if dst_table == src_table {
                            let mut table = store.tables[*dst_table as usize].borrow_mut();
                            let s_end = s.checked_add(n).ok_or_else(|| {
                                "WebAssembly table.copy out of bounds".to_string()
                            })?;
                            let d_end = d.checked_add(n).ok_or_else(|| {
                                "WebAssembly table.copy out of bounds".to_string()
                            })?;
                            if s_end > table.elements.len() as u64
                                || d_end > table.elements.len() as u64
                            {
                                return Err("WebAssembly table.copy out of bounds".to_string());
                            }
                            table
                                .elements
                                .copy_within(s as usize..s_end as usize, d as usize);
                        } else {
                            let src = store.tables[*src_table as usize].borrow();
                            let mut dst = store.tables[*dst_table as usize].borrow_mut();
                            let s_end = s.checked_add(n).ok_or_else(|| {
                                "WebAssembly table.copy out of bounds".to_string()
                            })?;
                            let d_end = d.checked_add(n).ok_or_else(|| {
                                "WebAssembly table.copy out of bounds".to_string()
                            })?;
                            if s_end > src.elements.len() as u64
                                || d_end > dst.elements.len() as u64
                            {
                                return Err("WebAssembly table.copy out of bounds".to_string());
                            }
                            dst.elements[d as usize..d_end as usize]
                                .copy_from_slice(&src.elements[s as usize..s_end as usize]);
                        }
                        pc += 1;
                    }
                }
            }
            match frames.pop() {
                Some(caller) => {
                    func_index = caller.func_index;
                    locals = caller.locals;
                    labels = caller.labels;
                    pc = caller.pc;
                    code = match &self.functions[func_index as usize] {
                        FuncEntry::Defined(func) => &func.code,
                        FuncEntry::Imported { .. } => unreachable!("caller is defined"),
                    };
                }
                None => return Ok(stack),
            }
        }
    }

    fn call_callee<'a>(
        &'a self,
        callee_index: u32,
        depth: usize,
        stack: &mut Vec<Val>,
        frames: &mut Vec<ExecFrame>,
        active: &mut ExecFrame,
    ) -> Result<Option<&'a [Instr]>, String> {
        if depth + frames.len() + 1 > MAX_WASM_CALL_DEPTH {
            return Err("WebAssembly call stack limit exceeded".to_string());
        }
        let callee_entry = &self.functions[callee_index as usize];
        let callee_type = &self.types[callee_entry.type_index() as usize];
        let arg_count = callee_type.params.len();
        let base_stack = stack.len() - arg_count;
        match callee_entry {
            FuncEntry::Imported { callback, .. } => {
                let args = stack.split_off(base_stack);
                let results = callback(&args)?;
                if results.len() != callee_type.results.len()
                    || results
                        .iter()
                        .zip(&callee_type.results)
                        .any(|(val, &expected)| val.val_type() != expected)
                {
                    return Err(
                        "WebAssembly host function returned invalid result types".to_string()
                    );
                }
                for val in results {
                    push_val(stack, val)?;
                }
                active.pc += 1;
                Ok(None)
            }
            FuncEntry::Defined(callee_func) => {
                let mut new_locals = Vec::with_capacity(arg_count + callee_func.locals.len());
                new_locals.extend(stack.drain(base_stack..));
                new_locals.extend(callee_func.locals.iter().copied().map(Val::default_for));
                let next = ExecFrame {
                    func_index: callee_index,
                    locals: new_locals,
                    labels: vec![ExecLabel {
                        kind: FrameKind::Function,
                        branch_pc: callee_func.code.len(),
                        branch_arity: callee_type.results.len(),
                        stack_height: base_stack,
                    }],
                    pc: 0,
                };
                active.pc += 1;
                let caller = std::mem::replace(active, next);
                frames.push(caller);
                Ok(Some(&callee_func.code))
            }
        }
    }

    fn load_array<const N: usize>(&self, addr: u64) -> Result<[u8; N], String> {
        let store = self.store.borrow();
        let mem = store.memories[0].borrow();
        let slice = mem.slice(addr, N)?;
        Ok(slice.try_into().expect("exact slice length"))
    }

    fn store_bytes(&self, addr: u64, bytes: &[u8]) -> Result<(), String> {
        let store = self.store.borrow();
        let mut mem = store.memories[0].borrow_mut();
        mem.slice_mut(addr, bytes.len())?.copy_from_slice(bytes);
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct ExecLabel {
    kind: FrameKind,
    branch_pc: usize,
    branch_arity: usize,
    stack_height: usize,
}

struct ExecFrame {
    func_index: u32,
    locals: Vec<Val>,
    labels: Vec<ExecLabel>,
    pc: usize,
}

fn effective_addr(base: i32, offset: u32) -> u64 {
    u64::from(base as u32) + u64::from(offset)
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

fn un_i32(stack: &mut Vec<Val>, pc: &mut usize, f: fn(i32) -> i32) -> Result<(), String> {
    let v = pop_i32(stack);
    push_val(stack, Val::I32(f(v)))?;
    *pc += 1;
    Ok(())
}

fn bin_i32(stack: &mut Vec<Val>, pc: &mut usize, f: fn(i32, i32) -> i32) -> Result<(), String> {
    let b = pop_i32(stack);
    let a = pop_i32(stack);
    push_val(stack, Val::I32(f(a, b)))?;
    *pc += 1;
    Ok(())
}

fn bin_i32_cmp(
    stack: &mut Vec<Val>,
    pc: &mut usize,
    f: fn(i32, i32) -> bool,
) -> Result<(), String> {
    let b = pop_i32(stack);
    let a = pop_i32(stack);
    push_val(stack, Val::I32(i32::from(f(a, b))))?;
    *pc += 1;
    Ok(())
}

fn un_i64(stack: &mut Vec<Val>, pc: &mut usize, f: fn(i64) -> i64) -> Result<(), String> {
    let v = pop_i64(stack);
    push_val(stack, Val::I64(f(v)))?;
    *pc += 1;
    Ok(())
}

fn bin_i64(stack: &mut Vec<Val>, pc: &mut usize, f: fn(i64, i64) -> i64) -> Result<(), String> {
    let b = pop_i64(stack);
    let a = pop_i64(stack);
    push_val(stack, Val::I64(f(a, b)))?;
    *pc += 1;
    Ok(())
}

fn bin_i64_cmp(
    stack: &mut Vec<Val>,
    pc: &mut usize,
    f: fn(i64, i64) -> bool,
) -> Result<(), String> {
    let b = pop_i64(stack);
    let a = pop_i64(stack);
    push_val(stack, Val::I32(i32::from(f(a, b))))?;
    *pc += 1;
    Ok(())
}

fn un_f32(stack: &mut Vec<Val>, pc: &mut usize, f: fn(f32) -> f32) -> Result<(), String> {
    let v = pop_f32(stack);
    push_val(stack, Val::F32(f(v)))?;
    *pc += 1;
    Ok(())
}

fn bin_f32(stack: &mut Vec<Val>, pc: &mut usize, f: fn(f32, f32) -> f32) -> Result<(), String> {
    let b = pop_f32(stack);
    let a = pop_f32(stack);
    push_val(stack, Val::F32(f(a, b)))?;
    *pc += 1;
    Ok(())
}

fn bin_f32_cmp(
    stack: &mut Vec<Val>,
    pc: &mut usize,
    f: fn(f32, f32) -> bool,
) -> Result<(), String> {
    let b = pop_f32(stack);
    let a = pop_f32(stack);
    push_val(stack, Val::I32(i32::from(f(a, b))))?;
    *pc += 1;
    Ok(())
}

fn un_f64(stack: &mut Vec<Val>, pc: &mut usize, f: fn(f64) -> f64) -> Result<(), String> {
    let v = pop_f64(stack);
    push_val(stack, Val::F64(f(v)))?;
    *pc += 1;
    Ok(())
}

fn bin_f64(stack: &mut Vec<Val>, pc: &mut usize, f: fn(f64, f64) -> f64) -> Result<(), String> {
    let b = pop_f64(stack);
    let a = pop_f64(stack);
    push_val(stack, Val::F64(f(a, b)))?;
    *pc += 1;
    Ok(())
}

fn bin_f64_cmp(
    stack: &mut Vec<Val>,
    pc: &mut usize,
    f: fn(f64, f64) -> bool,
) -> Result<(), String> {
    let b = pop_f64(stack);
    let a = pop_f64(stack);
    push_val(stack, Val::I32(i32::from(f(a, b))))?;
    *pc += 1;
    Ok(())
}

// wasm min/max propagate nan and distinguish -0.0 from +0.0 unlike rust f32::min/max
fn wasm_min_f32(a: f32, b: f32) -> f32 {
    if a.is_nan() || b.is_nan() {
        f32::NAN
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
        f32::NAN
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
        f64::NAN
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
        f64::NAN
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
    table_count: usize,
    memory_count: usize,
    global_types: &'a [GlobalType],
    elem_count: usize,
    data_count: Option<u32>,
}

struct CtrlFrame {
    kind: FrameKind,
    params: Vec<ValueType>,
    results: Vec<ValueType>,
    height: usize,
    unreachable: bool,
    start_pc: usize,
    else_pc: Option<usize>,
}

impl CtrlFrame {
    fn label_types(&self) -> &[ValueType] {
        if self.kind == FrameKind::Loop {
            &self.params
        } else {
            &self.results
        }
    }
}

struct Validator<'a> {
    ctx: &'a ValidationCtx<'a>,
    locals: Vec<ValueType>,
    vals: Vec<Option<ValueType>>,
    ctrl: Vec<CtrlFrame>,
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

    fn label_types(&self, depth: u32) -> Result<Vec<ValueType>, String> {
        let depth = depth as usize;
        if depth >= self.ctrl.len() {
            return Err("WebAssembly branch label out of range".to_string());
        }
        Ok(self.ctrl[self.ctrl.len() - 1 - depth]
            .label_types()
            .to_vec())
    }

    fn read_memarg(&self, reader: &mut Reader<'_>, max_align: u32) -> Result<MemArg, String> {
        if self.ctx.memory_count == 0 {
            return Err("WebAssembly memory instruction without a declared memory".to_string());
        }
        let align = reader.read_u32()?;
        let offset = reader.read_u32()?;
        if align > max_align {
            return Err("WebAssembly memory alignment exceeds natural width".to_string());
        }
        Ok(MemArg { offset })
    }

    fn validate_load(
        &mut self,
        reader: &mut Reader<'_>,
        max_align: u32,
        result: ValueType,
        ctor: fn(MemArg) -> Instr,
    ) -> Result<(), String> {
        let arg = self.read_memarg(reader, max_align)?;
        self.pop_expect(ValueType::I32)?;
        self.push_val(Some(result));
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
        let arg = self.read_memarg(reader, max_align)?;
        self.pop_expect(val_type)?;
        self.pop_expect(ValueType::I32)?;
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
}

fn decode_and_validate(
    body: &RawBody,
    type_index: u32,
    ctx: &ValidationCtx<'_>,
) -> Result<Vec<Instr>, String> {
    let func_type = &ctx.types[type_index as usize];
    let mut locals = Vec::with_capacity(func_type.params.len() + body.locals.len());
    locals.extend_from_slice(&func_type.params);
    locals.extend_from_slice(&body.locals);

    let mut v = Validator {
        ctx,
        locals,
        vals: Vec::new(),
        ctrl: vec![CtrlFrame {
            kind: FrameKind::Function,
            params: func_type.params.clone(),
            results: func_type.results.clone(),
            height: 0,
            unreachable: false,
            start_pc: 0,
            else_pc: None,
        }],
        code: Vec::new(),
    };

    let mut reader = Reader::new(&body.code);
    while !reader.is_empty() {
        let opcode = reader.read_u8()?;
        match opcode {
            0x00 => {
                v.code.push(Instr::Unreachable);
                v.mark_unreachable()?;
            }
            0x01 => v.code.push(Instr::Nop),
            0x02..=0x04 => {
                let (params, results) = read_block_type(&mut reader, ctx.types)?;
                if opcode == 0x04 {
                    v.pop_expect(ValueType::I32)?;
                }
                v.pop_types(&params)?;
                let height = v.vals.len();
                v.push_types(&params);
                let start_pc = v.code.len();
                let (kind, placeholder) = match opcode {
                    0x02 => (
                        FrameKind::Block,
                        Instr::Block {
                            params: params.len() as u32,
                            results: results.len() as u32,
                            end_pc: 0,
                        },
                    ),
                    0x03 => (
                        FrameKind::Loop,
                        Instr::Loop {
                            params: params.len() as u32,
                        },
                    ),
                    _ => (
                        FrameKind::If,
                        Instr::If {
                            params: params.len() as u32,
                            results: results.len() as u32,
                            else_pc: None,
                            end_pc: 0,
                        },
                    ),
                };
                v.code.push(placeholder);
                v.ctrl.push(CtrlFrame {
                    kind,
                    params,
                    results,
                    height,
                    unreachable: false,
                    start_pc,
                    else_pc: None,
                });
            }
            0x05 => {
                let (results, params, height, start_pc) = {
                    let frame = v
                        .ctrl
                        .last()
                        .ok_or_else(|| "unexpected WebAssembly else instruction".to_string())?;
                    if frame.kind != FrameKind::If || frame.else_pc.is_some() {
                        return Err("unexpected WebAssembly else instruction".to_string());
                    }
                    (
                        frame.results.clone(),
                        frame.params.clone(),
                        frame.height,
                        frame.start_pc,
                    )
                };
                v.pop_types(&results)?;
                if v.vals.len() != height {
                    return Err("WebAssembly if branch left extra values on the stack".to_string());
                }
                let else_pc = v.code.len();
                v.code.push(Instr::Else { end_pc: 0 });
                if let Instr::If { else_pc: slot, .. } = &mut v.code[start_pc] {
                    *slot = Some(else_pc);
                }
                let frame = v.ctrl.last_mut().expect("if frame");
                frame.unreachable = false;
                frame.else_pc = Some(else_pc);
                v.push_types(&params);
            }
            0x0b => {
                let frame = v
                    .ctrl
                    .pop()
                    .ok_or_else(|| "unexpected WebAssembly end instruction".to_string())?;
                // verify block results and exact stack height at frame exit
                let results = frame.results.clone();
                let height = frame.height;
                let unreachable = frame.unreachable;
                if frame.kind == FrameKind::If
                    && frame.else_pc.is_none()
                    && frame.params != frame.results
                {
                    return Err(
                        "WebAssembly if without else must have identical param and result types"
                            .to_string(),
                    );
                }
                // temporarily re-push frame so pop_types honors its height & unreachable flag
                v.ctrl.push(CtrlFrame {
                    kind: frame.kind,
                    params: frame.params,
                    results: results.clone(),
                    height,
                    unreachable,
                    start_pc: frame.start_pc,
                    else_pc: frame.else_pc,
                });
                v.pop_types(&results)?;
                if v.vals.len() != height {
                    return Err("WebAssembly function left values on the stack".to_string());
                }
                let popped = v.ctrl.pop().expect("frame");
                let end_pc = v.code.len();
                v.code.push(Instr::End);
                match popped.kind {
                    FrameKind::Block => {
                        if let Instr::Block { end_pc: slot, .. } = &mut v.code[popped.start_pc] {
                            *slot = end_pc;
                        }
                    }
                    FrameKind::Loop => {}
                    FrameKind::If => {
                        if let Instr::If { end_pc: slot, .. } = &mut v.code[popped.start_pc] {
                            *slot = end_pc;
                        }
                        if let Some(else_idx) = popped.else_pc
                            && let Instr::Else { end_pc: slot } = &mut v.code[else_idx]
                        {
                            *slot = end_pc;
                        }
                    }
                    FrameKind::Function => {
                        if !reader.is_empty() {
                            return Err(
                                "WebAssembly function body has trailing instructions after end"
                                    .to_string(),
                            );
                        }
                    }
                }
                v.push_types(&results);
            }
            0x0c => {
                let target = reader.read_u32()?;
                let expected = v.label_types(target)?;
                v.pop_types(&expected)?;
                v.code.push(Instr::Br(target));
                v.mark_unreachable()?;
            }
            0x0d => {
                let target = reader.read_u32()?;
                let expected = v.label_types(target)?;
                v.pop_expect(ValueType::I32)?;
                v.pop_types(&expected)?;
                v.push_types(&expected);
                v.code.push(Instr::BrIf(target));
            }
            0x0e => {
                let count = reader.read_vector_length()?;
                let mut targets = Vec::with_capacity(count as usize);
                for _ in 0..count {
                    targets.push(reader.read_u32()?);
                }
                let default = reader.read_u32()?;
                v.pop_expect(ValueType::I32)?;
                let expected = v.label_types(default)?;
                for &target in &targets {
                    let target_types = v.label_types(target)?;
                    if target_types != expected {
                        return Err(
                            "WebAssembly br_table targets have mismatched label types".to_string()
                        );
                    }
                }
                v.pop_types(&expected)?;
                v.code.push(Instr::BrTable { targets, default });
                v.mark_unreachable()?;
            }
            0x0f => {
                let expected = v.ctrl[0].results.clone();
                v.pop_types(&expected)?;
                v.code.push(Instr::Return);
                v.mark_unreachable()?;
            }
            0x10 => {
                let target = reader.read_u32()?;
                let &callee_type_idx = ctx
                    .func_type_indices
                    .get(target as usize)
                    .ok_or_else(|| "WebAssembly call refers to a missing function".to_string())?;
                let callee_type = &ctx.types[callee_type_idx as usize];
                v.pop_types(&callee_type.params)?;
                v.push_types(&callee_type.results);
                v.code.push(Instr::Call(target));
            }
            0x11 => {
                let type_index = reader.read_u32()?;
                let table_index = reader.read_u32()?;
                if table_index as usize >= ctx.table_count {
                    return Err("WebAssembly call_indirect refers to a missing table".to_string());
                }
                let callee_type = ctx.types.get(type_index as usize).ok_or_else(|| {
                    "WebAssembly call_indirect refers to a missing type".to_string()
                })?;
                v.pop_expect(ValueType::I32)?;
                v.pop_types(&callee_type.params)?;
                v.push_types(&callee_type.results);
                v.code.push(Instr::CallIndirect {
                    type_index,
                    table_index,
                });
            }
            0x1a => {
                v.pop_any()?;
                v.code.push(Instr::Drop);
            }
            0x1b => {
                v.pop_expect(ValueType::I32)?;
                let t2 = v.pop_any()?;
                let t1 = v.pop_any()?;
                let out = match (t1, t2) {
                    (Some(a), Some(b)) if a != b => {
                        return Err("WebAssembly select operands have mismatched types".to_string());
                    }
                    (Some(a), _) | (_, Some(a)) => Some(a),
                    (None, None) => None,
                };
                v.push_val(out);
                v.code.push(Instr::Select);
            }
            0x1c => {
                let types = read_value_types(&mut reader)?;
                if types.len() != 1 {
                    return Err("WebAssembly typed select must specify one value type".to_string());
                }
                let ty = types[0];
                v.pop_expect(ValueType::I32)?;
                v.pop_expect(ty)?;
                v.pop_expect(ty)?;
                v.push_val(Some(ty));
                v.code.push(Instr::Select);
            }
            0x20 => {
                let index = reader.read_u32()?;
                let &ty = v
                    .locals
                    .get(index as usize)
                    .ok_or_else(|| "WebAssembly local.get index is out of range".to_string())?;
                v.push_val(Some(ty));
                v.code.push(Instr::LocalGet(index));
            }
            0x21 => {
                let index = reader.read_u32()?;
                let &ty = v
                    .locals
                    .get(index as usize)
                    .ok_or_else(|| "WebAssembly local.set index is out of range".to_string())?;
                v.pop_expect(ty)?;
                v.code.push(Instr::LocalSet(index));
            }
            0x22 => {
                let index = reader.read_u32()?;
                let &ty = v
                    .locals
                    .get(index as usize)
                    .ok_or_else(|| "WebAssembly local.tee index is out of range".to_string())?;
                v.pop_expect(ty)?;
                v.push_val(Some(ty));
                v.code.push(Instr::LocalTee(index));
            }
            0x23 => {
                let index = reader.read_u32()?;
                let global = ctx
                    .global_types
                    .get(index as usize)
                    .ok_or_else(|| "WebAssembly global.get index is out of range".to_string())?;
                v.push_val(Some(global.value_type));
                v.code.push(Instr::GlobalGet(index));
            }
            0x24 => {
                let index = reader.read_u32()?;
                let global = ctx
                    .global_types
                    .get(index as usize)
                    .ok_or_else(|| "WebAssembly global.set index is out of range".to_string())?;
                if !global.mutable {
                    return Err("WebAssembly global.set targets an immutable global".to_string());
                }
                v.pop_expect(global.value_type)?;
                v.code.push(Instr::GlobalSet(index));
            }
            0x28 => v.validate_load(&mut reader, 2, ValueType::I32, Instr::I32Load)?,
            0x29 => v.validate_load(&mut reader, 3, ValueType::I64, Instr::I64Load)?,
            0x2a => v.validate_load(&mut reader, 2, ValueType::F32, Instr::F32Load)?,
            0x2b => v.validate_load(&mut reader, 3, ValueType::F64, Instr::F64Load)?,
            0x2c => v.validate_load(&mut reader, 0, ValueType::I32, Instr::I32Load8S)?,
            0x2d => v.validate_load(&mut reader, 0, ValueType::I32, Instr::I32Load8U)?,
            0x2e => v.validate_load(&mut reader, 1, ValueType::I32, Instr::I32Load16S)?,
            0x2f => v.validate_load(&mut reader, 1, ValueType::I32, Instr::I32Load16U)?,
            0x30 => v.validate_load(&mut reader, 0, ValueType::I64, Instr::I64Load8S)?,
            0x31 => v.validate_load(&mut reader, 0, ValueType::I64, Instr::I64Load8U)?,
            0x32 => v.validate_load(&mut reader, 1, ValueType::I64, Instr::I64Load16S)?,
            0x33 => v.validate_load(&mut reader, 1, ValueType::I64, Instr::I64Load16U)?,
            0x34 => v.validate_load(&mut reader, 2, ValueType::I64, Instr::I64Load32S)?,
            0x35 => v.validate_load(&mut reader, 2, ValueType::I64, Instr::I64Load32U)?,
            0x36 => v.validate_store(&mut reader, 2, ValueType::I32, Instr::I32Store)?,
            0x37 => v.validate_store(&mut reader, 3, ValueType::I64, Instr::I64Store)?,
            0x38 => v.validate_store(&mut reader, 2, ValueType::F32, Instr::F32Store)?,
            0x39 => v.validate_store(&mut reader, 3, ValueType::F64, Instr::F64Store)?,
            0x3a => v.validate_store(&mut reader, 0, ValueType::I32, Instr::I32Store8)?,
            0x3b => v.validate_store(&mut reader, 1, ValueType::I32, Instr::I32Store16)?,
            0x3c => v.validate_store(&mut reader, 0, ValueType::I64, Instr::I64Store8)?,
            0x3d => v.validate_store(&mut reader, 1, ValueType::I64, Instr::I64Store16)?,
            0x3e => v.validate_store(&mut reader, 2, ValueType::I64, Instr::I64Store32)?,
            0x3f => {
                let mem_idx = reader.read_u32()?;
                if mem_idx as usize >= ctx.memory_count {
                    return Err("WebAssembly memory.size refers to a missing memory".to_string());
                }
                v.push_val(Some(ValueType::I32));
                v.code.push(Instr::MemorySize(mem_idx));
            }
            0x40 => {
                let mem_idx = reader.read_u32()?;
                if mem_idx as usize >= ctx.memory_count {
                    return Err("WebAssembly memory.grow refers to a missing memory".to_string());
                }
                v.pop_expect(ValueType::I32)?;
                v.push_val(Some(ValueType::I32));
                v.code.push(Instr::MemoryGrow(mem_idx));
            }
            0x41 => {
                let val = reader.read_i32()?;
                v.push_val(Some(ValueType::I32));
                v.code.push(Instr::I32Const(val));
            }
            0x42 => {
                let val = reader.read_i64()?;
                v.push_val(Some(ValueType::I64));
                v.code.push(Instr::I64Const(val));
            }
            0x43 => {
                let val = f32::from_le_bytes(reader.read_bytes::<4>()?);
                v.push_val(Some(ValueType::F32));
                v.code.push(Instr::F32Const(val));
            }
            0x44 => {
                let val = f64::from_le_bytes(reader.read_bytes::<8>()?);
                v.push_val(Some(ValueType::F64));
                v.code.push(Instr::F64Const(val));
            }
            0x45 => v.validate_unary(ValueType::I32, ValueType::I32, Instr::I32Eqz)?,
            0x46 => v.validate_binary(ValueType::I32, ValueType::I32, Instr::I32Eq)?,
            0x47 => v.validate_binary(ValueType::I32, ValueType::I32, Instr::I32Ne)?,
            0x48 => v.validate_binary(ValueType::I32, ValueType::I32, Instr::I32LtS)?,
            0x49 => v.validate_binary(ValueType::I32, ValueType::I32, Instr::I32LtU)?,
            0x4a => v.validate_binary(ValueType::I32, ValueType::I32, Instr::I32GtS)?,
            0x4b => v.validate_binary(ValueType::I32, ValueType::I32, Instr::I32GtU)?,
            0x4c => v.validate_binary(ValueType::I32, ValueType::I32, Instr::I32LeS)?,
            0x4d => v.validate_binary(ValueType::I32, ValueType::I32, Instr::I32LeU)?,
            0x4e => v.validate_binary(ValueType::I32, ValueType::I32, Instr::I32GeS)?,
            0x4f => v.validate_binary(ValueType::I32, ValueType::I32, Instr::I32GeU)?,
            0x50 => v.validate_unary(ValueType::I64, ValueType::I32, Instr::I64Eqz)?,
            0x51 => v.validate_binary(ValueType::I64, ValueType::I32, Instr::I64Eq)?,
            0x52 => v.validate_binary(ValueType::I64, ValueType::I32, Instr::I64Ne)?,
            0x53 => v.validate_binary(ValueType::I64, ValueType::I32, Instr::I64LtS)?,
            0x54 => v.validate_binary(ValueType::I64, ValueType::I32, Instr::I64LtU)?,
            0x55 => v.validate_binary(ValueType::I64, ValueType::I32, Instr::I64GtS)?,
            0x56 => v.validate_binary(ValueType::I64, ValueType::I32, Instr::I64GtU)?,
            0x57 => v.validate_binary(ValueType::I64, ValueType::I32, Instr::I64LeS)?,
            0x58 => v.validate_binary(ValueType::I64, ValueType::I32, Instr::I64LeU)?,
            0x59 => v.validate_binary(ValueType::I64, ValueType::I32, Instr::I64GeS)?,
            0x5a => v.validate_binary(ValueType::I64, ValueType::I32, Instr::I64GeU)?,
            0x5b => v.validate_binary(ValueType::F32, ValueType::I32, Instr::F32Eq)?,
            0x5c => v.validate_binary(ValueType::F32, ValueType::I32, Instr::F32Ne)?,
            0x5d => v.validate_binary(ValueType::F32, ValueType::I32, Instr::F32Lt)?,
            0x5e => v.validate_binary(ValueType::F32, ValueType::I32, Instr::F32Gt)?,
            0x5f => v.validate_binary(ValueType::F32, ValueType::I32, Instr::F32Le)?,
            0x60 => v.validate_binary(ValueType::F32, ValueType::I32, Instr::F32Ge)?,
            0x61 => v.validate_binary(ValueType::F64, ValueType::I32, Instr::F64Eq)?,
            0x62 => v.validate_binary(ValueType::F64, ValueType::I32, Instr::F64Ne)?,
            0x63 => v.validate_binary(ValueType::F64, ValueType::I32, Instr::F64Lt)?,
            0x64 => v.validate_binary(ValueType::F64, ValueType::I32, Instr::F64Gt)?,
            0x65 => v.validate_binary(ValueType::F64, ValueType::I32, Instr::F64Le)?,
            0x66 => v.validate_binary(ValueType::F64, ValueType::I32, Instr::F64Ge)?,
            0x67 => v.validate_unary(ValueType::I32, ValueType::I32, Instr::I32Clz)?,
            0x68 => v.validate_unary(ValueType::I32, ValueType::I32, Instr::I32Ctz)?,
            0x69 => v.validate_unary(ValueType::I32, ValueType::I32, Instr::I32Popcnt)?,
            0x6a => v.validate_binary(ValueType::I32, ValueType::I32, Instr::I32Add)?,
            0x6b => v.validate_binary(ValueType::I32, ValueType::I32, Instr::I32Sub)?,
            0x6c => v.validate_binary(ValueType::I32, ValueType::I32, Instr::I32Mul)?,
            0x6d => v.validate_binary(ValueType::I32, ValueType::I32, Instr::I32DivS)?,
            0x6e => v.validate_binary(ValueType::I32, ValueType::I32, Instr::I32DivU)?,
            0x6f => v.validate_binary(ValueType::I32, ValueType::I32, Instr::I32RemS)?,
            0x70 => v.validate_binary(ValueType::I32, ValueType::I32, Instr::I32RemU)?,
            0x71 => v.validate_binary(ValueType::I32, ValueType::I32, Instr::I32And)?,
            0x72 => v.validate_binary(ValueType::I32, ValueType::I32, Instr::I32Or)?,
            0x73 => v.validate_binary(ValueType::I32, ValueType::I32, Instr::I32Xor)?,
            0x74 => v.validate_binary(ValueType::I32, ValueType::I32, Instr::I32Shl)?,
            0x75 => v.validate_binary(ValueType::I32, ValueType::I32, Instr::I32ShrS)?,
            0x76 => v.validate_binary(ValueType::I32, ValueType::I32, Instr::I32ShrU)?,
            0x77 => v.validate_binary(ValueType::I32, ValueType::I32, Instr::I32Rotl)?,
            0x78 => v.validate_binary(ValueType::I32, ValueType::I32, Instr::I32Rotr)?,
            0x79 => v.validate_unary(ValueType::I64, ValueType::I64, Instr::I64Clz)?,
            0x7a => v.validate_unary(ValueType::I64, ValueType::I64, Instr::I64Ctz)?,
            0x7b => v.validate_unary(ValueType::I64, ValueType::I64, Instr::I64Popcnt)?,
            0x7c => v.validate_binary(ValueType::I64, ValueType::I64, Instr::I64Add)?,
            0x7d => v.validate_binary(ValueType::I64, ValueType::I64, Instr::I64Sub)?,
            0x7e => v.validate_binary(ValueType::I64, ValueType::I64, Instr::I64Mul)?,
            0x7f => v.validate_binary(ValueType::I64, ValueType::I64, Instr::I64DivS)?,
            0x80 => v.validate_binary(ValueType::I64, ValueType::I64, Instr::I64DivU)?,
            0x81 => v.validate_binary(ValueType::I64, ValueType::I64, Instr::I64RemS)?,
            0x82 => v.validate_binary(ValueType::I64, ValueType::I64, Instr::I64RemU)?,
            0x83 => v.validate_binary(ValueType::I64, ValueType::I64, Instr::I64And)?,
            0x84 => v.validate_binary(ValueType::I64, ValueType::I64, Instr::I64Or)?,
            0x85 => v.validate_binary(ValueType::I64, ValueType::I64, Instr::I64Xor)?,
            0x86 => v.validate_binary(ValueType::I64, ValueType::I64, Instr::I64Shl)?,
            0x87 => v.validate_binary(ValueType::I64, ValueType::I64, Instr::I64ShrS)?,
            0x88 => v.validate_binary(ValueType::I64, ValueType::I64, Instr::I64ShrU)?,
            0x89 => v.validate_binary(ValueType::I64, ValueType::I64, Instr::I64Rotl)?,
            0x8a => v.validate_binary(ValueType::I64, ValueType::I64, Instr::I64Rotr)?,
            0x8b => v.validate_unary(ValueType::F32, ValueType::F32, Instr::F32Abs)?,
            0x8c => v.validate_unary(ValueType::F32, ValueType::F32, Instr::F32Neg)?,
            0x8d => v.validate_unary(ValueType::F32, ValueType::F32, Instr::F32Ceil)?,
            0x8e => v.validate_unary(ValueType::F32, ValueType::F32, Instr::F32Floor)?,
            0x8f => v.validate_unary(ValueType::F32, ValueType::F32, Instr::F32Trunc)?,
            0x90 => v.validate_unary(ValueType::F32, ValueType::F32, Instr::F32Nearest)?,
            0x91 => v.validate_unary(ValueType::F32, ValueType::F32, Instr::F32Sqrt)?,
            0x92 => v.validate_binary(ValueType::F32, ValueType::F32, Instr::F32Add)?,
            0x93 => v.validate_binary(ValueType::F32, ValueType::F32, Instr::F32Sub)?,
            0x94 => v.validate_binary(ValueType::F32, ValueType::F32, Instr::F32Mul)?,
            0x95 => v.validate_binary(ValueType::F32, ValueType::F32, Instr::F32Div)?,
            0x96 => v.validate_binary(ValueType::F32, ValueType::F32, Instr::F32Min)?,
            0x97 => v.validate_binary(ValueType::F32, ValueType::F32, Instr::F32Max)?,
            0x98 => v.validate_binary(ValueType::F32, ValueType::F32, Instr::F32Copysign)?,
            0x99 => v.validate_unary(ValueType::F64, ValueType::F64, Instr::F64Abs)?,
            0x9a => v.validate_unary(ValueType::F64, ValueType::F64, Instr::F64Neg)?,
            0x9b => v.validate_unary(ValueType::F64, ValueType::F64, Instr::F64Ceil)?,
            0x9c => v.validate_unary(ValueType::F64, ValueType::F64, Instr::F64Floor)?,
            0x9d => v.validate_unary(ValueType::F64, ValueType::F64, Instr::F64Trunc)?,
            0x9e => v.validate_unary(ValueType::F64, ValueType::F64, Instr::F64Nearest)?,
            0x9f => v.validate_unary(ValueType::F64, ValueType::F64, Instr::F64Sqrt)?,
            0xa0 => v.validate_binary(ValueType::F64, ValueType::F64, Instr::F64Add)?,
            0xa1 => v.validate_binary(ValueType::F64, ValueType::F64, Instr::F64Sub)?,
            0xa2 => v.validate_binary(ValueType::F64, ValueType::F64, Instr::F64Mul)?,
            0xa3 => v.validate_binary(ValueType::F64, ValueType::F64, Instr::F64Div)?,
            0xa4 => v.validate_binary(ValueType::F64, ValueType::F64, Instr::F64Min)?,
            0xa5 => v.validate_binary(ValueType::F64, ValueType::F64, Instr::F64Max)?,
            0xa6 => v.validate_binary(ValueType::F64, ValueType::F64, Instr::F64Copysign)?,
            0xa7 => v.validate_unary(ValueType::I64, ValueType::I32, Instr::I32WrapI64)?,
            0xa8 => v.validate_unary(ValueType::F32, ValueType::I32, Instr::I32TruncF32S)?,
            0xa9 => v.validate_unary(ValueType::F32, ValueType::I32, Instr::I32TruncF32U)?,
            0xaa => v.validate_unary(ValueType::F64, ValueType::I32, Instr::I32TruncF64S)?,
            0xab => v.validate_unary(ValueType::F64, ValueType::I32, Instr::I32TruncF64U)?,
            0xac => v.validate_unary(ValueType::I32, ValueType::I64, Instr::I64ExtendI32S)?,
            0xad => v.validate_unary(ValueType::I32, ValueType::I64, Instr::I64ExtendI32U)?,
            0xae => v.validate_unary(ValueType::F32, ValueType::I64, Instr::I64TruncF32S)?,
            0xaf => v.validate_unary(ValueType::F32, ValueType::I64, Instr::I64TruncF32U)?,
            0xb0 => v.validate_unary(ValueType::F64, ValueType::I64, Instr::I64TruncF64S)?,
            0xb1 => v.validate_unary(ValueType::F64, ValueType::I64, Instr::I64TruncF64U)?,
            0xb2 => v.validate_unary(ValueType::I32, ValueType::F32, Instr::F32ConvertI32S)?,
            0xb3 => v.validate_unary(ValueType::I32, ValueType::F32, Instr::F32ConvertI32U)?,
            0xb4 => v.validate_unary(ValueType::I64, ValueType::F32, Instr::F32ConvertI64S)?,
            0xb5 => v.validate_unary(ValueType::I64, ValueType::F32, Instr::F32ConvertI64U)?,
            0xb6 => v.validate_unary(ValueType::F64, ValueType::F32, Instr::F32DemoteF64)?,
            0xb7 => v.validate_unary(ValueType::I32, ValueType::F64, Instr::F64ConvertI32S)?,
            0xb8 => v.validate_unary(ValueType::I32, ValueType::F64, Instr::F64ConvertI32U)?,
            0xb9 => v.validate_unary(ValueType::I64, ValueType::F64, Instr::F64ConvertI64S)?,
            0xba => v.validate_unary(ValueType::I64, ValueType::F64, Instr::F64ConvertI64U)?,
            0xbb => v.validate_unary(ValueType::F32, ValueType::F64, Instr::F64PromoteF32)?,
            0xbc => v.validate_unary(ValueType::F32, ValueType::I32, Instr::I32ReinterpretF32)?,
            0xbd => v.validate_unary(ValueType::F64, ValueType::I64, Instr::I64ReinterpretF64)?,
            0xbe => v.validate_unary(ValueType::I32, ValueType::F32, Instr::F32ReinterpretI32)?,
            0xbf => v.validate_unary(ValueType::I64, ValueType::F64, Instr::F64ReinterpretI64)?,
            0xc0 => v.validate_unary(ValueType::I32, ValueType::I32, Instr::I32Extend8S)?,
            0xc1 => v.validate_unary(ValueType::I32, ValueType::I32, Instr::I32Extend16S)?,
            0xc2 => v.validate_unary(ValueType::I64, ValueType::I64, Instr::I64Extend8S)?,
            0xc3 => v.validate_unary(ValueType::I64, ValueType::I64, Instr::I64Extend16S)?,
            0xc4 => v.validate_unary(ValueType::I64, ValueType::I64, Instr::I64Extend32S)?,
            0xfc => {
                let sub = reader.read_u32()?;
                match sub {
                    0 => {
                        v.validate_unary(ValueType::F32, ValueType::I32, Instr::I32TruncSatF32S)?
                    }
                    1 => {
                        v.validate_unary(ValueType::F32, ValueType::I32, Instr::I32TruncSatF32U)?
                    }
                    2 => {
                        v.validate_unary(ValueType::F64, ValueType::I32, Instr::I32TruncSatF64S)?
                    }
                    3 => {
                        v.validate_unary(ValueType::F64, ValueType::I32, Instr::I32TruncSatF64U)?
                    }
                    4 => {
                        v.validate_unary(ValueType::F32, ValueType::I64, Instr::I64TruncSatF32S)?
                    }
                    5 => {
                        v.validate_unary(ValueType::F32, ValueType::I64, Instr::I64TruncSatF32U)?
                    }
                    6 => {
                        v.validate_unary(ValueType::F64, ValueType::I64, Instr::I64TruncSatF64S)?
                    }
                    7 => {
                        v.validate_unary(ValueType::F64, ValueType::I64, Instr::I64TruncSatF64U)?
                    }
                    8 => {
                        let data_index = reader.read_u32()?;
                        let mem_index = reader.read_u32()?;
                        let count = ctx.data_count.ok_or_else(|| {
                            "WebAssembly memory.init requires a data count section".to_string()
                        })?;
                        if data_index >= count {
                            return Err(
                                "WebAssembly memory.init data index out of range".to_string()
                            );
                        }
                        if mem_index as usize >= ctx.memory_count {
                            return Err(
                                "WebAssembly memory.init memory index out of range".to_string()
                            );
                        }
                        v.pop_types(&[ValueType::I32, ValueType::I32, ValueType::I32])?;
                        v.code.push(Instr::MemoryInit {
                            data_index,
                            mem_index,
                        });
                    }
                    9 => {
                        let data_index = reader.read_u32()?;
                        let count = ctx.data_count.ok_or_else(|| {
                            "WebAssembly data.drop requires a data count section".to_string()
                        })?;
                        if data_index >= count {
                            return Err("WebAssembly data.drop index out of range".to_string());
                        }
                        v.code.push(Instr::DataDrop(data_index));
                    }
                    10 => {
                        let dst_mem = reader.read_u32()?;
                        let src_mem = reader.read_u32()?;
                        if dst_mem as usize >= ctx.memory_count
                            || src_mem as usize >= ctx.memory_count
                        {
                            return Err(
                                "WebAssembly memory.copy memory index out of range".to_string()
                            );
                        }
                        v.pop_types(&[ValueType::I32, ValueType::I32, ValueType::I32])?;
                        v.code.push(Instr::MemoryCopy { dst_mem, src_mem });
                    }
                    11 => {
                        let mem_index = reader.read_u32()?;
                        if mem_index as usize >= ctx.memory_count {
                            return Err(
                                "WebAssembly memory.fill memory index out of range".to_string()
                            );
                        }
                        v.pop_types(&[ValueType::I32, ValueType::I32, ValueType::I32])?;
                        v.code.push(Instr::MemoryFill(mem_index));
                    }
                    12 => {
                        let elem_index = reader.read_u32()?;
                        let table_index = reader.read_u32()?;
                        if elem_index as usize >= ctx.elem_count {
                            return Err(
                                "WebAssembly table.init element index out of range".to_string()
                            );
                        }
                        if table_index as usize >= ctx.table_count {
                            return Err(
                                "WebAssembly table.init table index out of range".to_string()
                            );
                        }
                        v.pop_types(&[ValueType::I32, ValueType::I32, ValueType::I32])?;
                        v.code.push(Instr::TableInit {
                            elem_index,
                            table_index,
                        });
                    }
                    13 => {
                        let elem_index = reader.read_u32()?;
                        if elem_index as usize >= ctx.elem_count {
                            return Err("WebAssembly elem.drop index out of range".to_string());
                        }
                        v.code.push(Instr::ElemDrop(elem_index));
                    }
                    14 => {
                        let dst_table = reader.read_u32()?;
                        let src_table = reader.read_u32()?;
                        if dst_table as usize >= ctx.table_count
                            || src_table as usize >= ctx.table_count
                        {
                            return Err(
                                "WebAssembly table.copy table index out of range".to_string()
                            );
                        }
                        v.pop_types(&[ValueType::I32, ValueType::I32, ValueType::I32])?;
                        v.code.push(Instr::TableCopy {
                            dst_table,
                            src_table,
                        });
                    }
                    other => {
                        return Err(format!("unsupported WebAssembly 0xfc sub-opcode {other}"));
                    }
                }
            }
            other => return Err(format!("unsupported WebAssembly opcode 0x{other:02x}")),
        }
    }

    if !v.ctrl.is_empty() {
        return Err("WebAssembly function body has unclosed control block".to_string());
    }
    Ok(v.code)
}

fn read_block_type(
    reader: &mut Reader<'_>,
    types: &[FuncType],
) -> Result<(Vec<ValueType>, Vec<ValueType>), String> {
    let first = reader.peek_u8()?;
    match first {
        0x40 => {
            reader.read_u8()?;
            Ok((Vec::new(), Vec::new()))
        }
        0x7c..=0x7f => {
            let ty = read_value_type(reader)?;
            Ok((Vec::new(), vec![ty]))
        }
        _ => {
            let index = reader.read_s33()?;
            if index < 0 {
                return Err(format!("invalid WebAssembly block type {index}"));
            }
            let func_type = types
                .get(index as usize)
                .ok_or_else(|| "WebAssembly block refers to a missing type".to_string())?;
            Ok((func_type.params.clone(), func_type.results.clone()))
        }
    }
}

fn validate_const_expr(
    expr: ConstExpr,
    expected: ValueType,
    globals: &[GlobalType],
) -> Result<(), String> {
    let actual = match expr {
        ConstExpr::I32(_) => ValueType::I32,
        ConstExpr::I64(_) => ValueType::I64,
        ConstExpr::F32(_) => ValueType::F32,
        ConstExpr::F64(_) => ValueType::F64,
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

fn eval_const_expr(expr: ConstExpr, globals: &[Rc<RefCell<Global>>]) -> Result<Val, String> {
    Ok(match expr {
        ConstExpr::I32(v) => Val::I32(v),
        ConstExpr::I64(v) => Val::I64(v),
        ConstExpr::F32(v) => Val::F32(v),
        ConstExpr::F64(v) => Val::F64(v),
        ConstExpr::GlobalGet(idx) => {
            globals
                .get(idx as usize)
                .ok_or_else(|| "WebAssembly const expr global index out of range".to_string())?
                .borrow()
                .value
        }
    })
}

fn eval_const_i32(expr: ConstExpr, globals: &[Rc<RefCell<Global>>]) -> Result<i32, String> {
    match eval_const_expr(expr, globals)? {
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
    match reader.read_u8()? {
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
    let elem_type = reader.read_u8()?;
    if elem_type != 0x70 {
        return Err(format!(
            "unsupported WebAssembly table element type 0x{elem_type:02x}"
        ));
    }
    let limits = parse_limits(reader)?;
    Ok(TableType { limits })
}

fn parse_memory_type(reader: &mut Reader<'_>) -> Result<MemoryType, String> {
    let limits = parse_limits(reader)?;
    if limits.min > SPEC_MAX_MEMORY_PAGES
        || limits.max.is_some_and(|max| max > SPEC_MAX_MEMORY_PAGES)
    {
        return Err("WebAssembly memory limits exceed 65536 pages".to_string());
    }
    Ok(MemoryType { limits })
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
        types.push(FuncType { params, results });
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
    exports: &mut BTreeMap<String, ExportKind>,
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
        if exports.insert(name.clone(), kind).is_some() {
            return Err(format!("WebAssembly export {name} is duplicated"));
        }
    }
    Ok(())
}

fn parse_element_section(
    reader: &mut Reader<'_>,
    elems: &mut Vec<ParsedElem>,
) -> Result<(), String> {
    let count = reader.read_vector_length()?;
    elems.reserve(count as usize);
    for _ in 0..count {
        let flags = reader.read_u32()?;
        let (mode, read_kind) = match flags {
            0 => (
                ElemMode::Active {
                    table_index: 0,
                    offset: parse_const_expr(reader)?,
                },
                false,
            ),
            1 => (ElemMode::Passive, true),
            2 => {
                let table_index = reader.read_u32()?;
                let offset = parse_const_expr(reader)?;
                (
                    ElemMode::Active {
                        table_index,
                        offset,
                    },
                    true,
                )
            }
            3 => (ElemMode::Declarative, true),
            other => {
                return Err(format!(
                    "unsupported WebAssembly element segment flags {other}"
                ));
            }
        };
        if read_kind {
            let elemkind = reader.read_u8()?;
            if elemkind != 0x00 {
                return Err(format!(
                    "unsupported WebAssembly element kind 0x{elemkind:02x}"
                ));
            }
        }
        let func_count = reader.read_vector_length()?;
        let mut funcs = Vec::with_capacity(func_count as usize);
        for _ in 0..func_count {
            funcs.push(reader.read_u32()?);
        }
        elems.push(ParsedElem { mode, funcs });
    }
    Ok(())
}

fn parse_code_section(reader: &mut Reader<'_>, bodies: &mut Vec<RawBody>) -> Result<(), String> {
    let count = reader.read_vector_length()?;
    if count as usize > MAX_WASM_FUNCTIONS {
        return Err("WebAssembly module has too many functions".to_string());
    }
    bodies.reserve(count as usize);
    for _ in 0..count {
        let body_size = reader.read_u32()? as usize;
        let mut body = reader.take(body_size)?;
        let declaration_count = body.read_vector_length()?;
        let mut locals = Vec::new();
        for _ in 0..declaration_count {
            let count = body.read_u32()? as usize;
            let value_type = read_value_type(&mut body)?;
            if locals.len().saturating_add(count) > MAX_WASM_LOCALS {
                return Err("WebAssembly function has too many locals".to_string());
            }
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
    (0..count).map(|_| read_value_type(reader)).collect()
}

fn read_value_type(reader: &mut Reader<'_>) -> Result<ValueType, String> {
    match reader.read_u8()? {
        0x7f => Ok(ValueType::I32),
        0x7e => Ok(ValueType::I64),
        0x7d => Ok(ValueType::F32),
        0x7c => Ok(ValueType::F64),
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
}
