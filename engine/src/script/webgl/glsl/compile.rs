// type checking and code generation in one pass: each expression gets slots of its own and
// operations that fill them for all four lanes, each statement operations that work on the
// lanes still live, and the whole shader a module of its program, its memory and its interface

mod builtins;

use super::code::{self, Host, Op, Program, Word, all};
use super::exec::{LANES, Lanes, Machine, SamplerKind};
use super::native::Native;
use super::parse::{
    Declaration, Expr, ExprKind, External, Parameter, Stmt, Storage, SwitchItem, TypeSpec,
};
use crate::hashing::HashMap;
use std::sync::Arc;
use std::sync::OnceLock;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Base {
    Float,
    Int,
    Uint,
    Bool,
}

#[derive(Debug)]
pub(crate) struct StructTy {
    pub(crate) name: String,
    // how many structures deep it is, itself included
    pub(crate) nesting: usize,
    pub(crate) fields: Vec<(String, Ty)>,
}

#[derive(Clone, Debug)]
pub(crate) enum Ty {
    Void,
    Vec(Base, u8),
    Mat(u8, u8),
    Sampler(SamplerKind, Base),
    Struct(Arc<StructTy>),
    Array(Box<Ty>, usize),
}

impl PartialEq for Ty {
    fn eq(&self, other: &Ty) -> bool {
        match (self, other) {
            (Ty::Void, Ty::Void) => true,
            (Ty::Vec(a, n), Ty::Vec(b, m)) => a == b && n == m,
            (Ty::Mat(a, b), Ty::Mat(c, d)) => a == c && b == d,
            (Ty::Sampler(a, b), Ty::Sampler(c, d)) => a == c && b == d,
            (Ty::Struct(a), Ty::Struct(b)) => Arc::ptr_eq(a, b),
            (Ty::Array(a, n), Ty::Array(b, m)) => n == m && a == b,
            _ => false,
        }
    }
}

pub(crate) const FLOAT: Ty = Ty::Vec(Base::Float, 1);
pub(crate) const INT: Ty = Ty::Vec(Base::Int, 1);
pub(crate) const UINT: Ty = Ty::Vec(Base::Uint, 1);
pub(crate) const BOOL: Ty = Ty::Vec(Base::Bool, 1);

impl Ty {
    pub(crate) fn slots(&self) -> usize {
        match self {
            Ty::Void => 0,
            Ty::Vec(_, size) => usize::from(*size),
            Ty::Mat(columns, rows) => usize::from(*columns) * usize::from(*rows),
            Ty::Sampler(..) => 1,
            Ty::Struct(def) => def.fields.iter().map(|(_, ty)| ty.slots()).sum(),
            Ty::Array(element, length) => element.slots() * length,
        }
    }

    fn nesting(&self) -> usize {
        match self {
            Ty::Struct(def) => def.nesting,
            Ty::Array(element, _) => element.nesting(),
            _ => 0,
        }
    }

    pub(crate) fn base(&self) -> Option<Base> {
        match self {
            Ty::Vec(base, _) => Some(*base),
            Ty::Mat(..) => Some(Base::Float),
            _ => None,
        }
    }

    pub(crate) fn size(&self) -> u8 {
        match self {
            Ty::Vec(_, size) => *size,
            _ => 0,
        }
    }

    pub(crate) fn is_scalar(&self) -> bool {
        matches!(self, Ty::Vec(_, 1))
    }

    pub(crate) fn has_sampler(&self) -> bool {
        match self {
            Ty::Sampler(..) => true,
            Ty::Struct(def) => def.fields.iter().any(|(_, ty)| ty.has_sampler()),
            Ty::Array(element, _) => element.has_sampler(),
            _ => false,
        }
    }

    pub(crate) fn name(&self) -> String {
        match self {
            Ty::Void => "void".into(),
            Ty::Vec(base, 1) => match base {
                Base::Float => "float",
                Base::Int => "int",
                Base::Uint => "uint",
                Base::Bool => "bool",
            }
            .into(),
            Ty::Vec(base, size) => format!(
                "{}vec{size}",
                match base {
                    Base::Float => "",
                    Base::Int => "i",
                    Base::Uint => "u",
                    Base::Bool => "b",
                }
            ),
            Ty::Mat(columns, rows) if columns == rows => format!("mat{columns}"),
            Ty::Mat(columns, rows) => format!("mat{columns}x{rows}"),
            Ty::Sampler(kind, base) => {
                let prefix = match base {
                    Base::Int => "i",
                    Base::Uint => "u",
                    _ => "",
                };
                let name = match kind {
                    SamplerKind::Two => "sampler2D",
                    SamplerKind::Cube => "samplerCube",
                    SamplerKind::Three => "sampler3D",
                    SamplerKind::TwoArray => "sampler2DArray",
                    SamplerKind::TwoShadow => "sampler2DShadow",
                    SamplerKind::CubeShadow => "samplerCubeShadow",
                    SamplerKind::TwoArrayShadow => "sampler2DArrayShadow",
                };
                format!("{prefix}{name}")
            }
            Ty::Struct(def) => def.name.clone(),
            Ty::Array(element, length) => format!("{}[{length}]", element.name()),
        }
    }

    // a built-in type by its keyword
    pub(crate) fn named(word: &str) -> Option<Ty> {
        let vector = |base: Base, digit: &str| {
            digit
                .parse::<u8>()
                .ok()
                .filter(|size| (2..=4).contains(size))
                .map(|size| Ty::Vec(base, size))
        };
        Some(match word {
            "void" => Ty::Void,
            "float" => FLOAT,
            "int" => INT,
            "uint" => UINT,
            "bool" => BOOL,
            "sampler2D" => Ty::Sampler(SamplerKind::Two, Base::Float),
            "samplerCube" => Ty::Sampler(SamplerKind::Cube, Base::Float),
            "sampler3D" => Ty::Sampler(SamplerKind::Three, Base::Float),
            "sampler2DArray" => Ty::Sampler(SamplerKind::TwoArray, Base::Float),
            "sampler2DShadow" => Ty::Sampler(SamplerKind::TwoShadow, Base::Float),
            "samplerCubeShadow" => Ty::Sampler(SamplerKind::CubeShadow, Base::Float),
            "sampler2DArrayShadow" => Ty::Sampler(SamplerKind::TwoArrayShadow, Base::Float),
            "isampler2D" => Ty::Sampler(SamplerKind::Two, Base::Int),
            "isampler3D" => Ty::Sampler(SamplerKind::Three, Base::Int),
            "isamplerCube" => Ty::Sampler(SamplerKind::Cube, Base::Int),
            "isampler2DArray" => Ty::Sampler(SamplerKind::TwoArray, Base::Int),
            "usampler2D" => Ty::Sampler(SamplerKind::Two, Base::Uint),
            "usampler3D" => Ty::Sampler(SamplerKind::Three, Base::Uint),
            "usamplerCube" => Ty::Sampler(SamplerKind::Cube, Base::Uint),
            "usampler2DArray" => Ty::Sampler(SamplerKind::TwoArray, Base::Uint),
            _ => {
                if let Some(digit) = word.strip_prefix("vec") {
                    return vector(Base::Float, digit);
                }
                if let Some(digit) = word.strip_prefix("ivec") {
                    return vector(Base::Int, digit);
                }
                if let Some(digit) = word.strip_prefix("uvec") {
                    return vector(Base::Uint, digit);
                }
                if let Some(digit) = word.strip_prefix("bvec") {
                    return vector(Base::Bool, digit);
                }
                let shape = word.strip_prefix("mat")?;
                let (columns, rows) = match shape.split_once('x') {
                    Some((columns, rows)) => {
                        (columns.parse::<u8>().ok()?, rows.parse::<u8>().ok()?)
                    }
                    None => {
                        let size = shape.parse::<u8>().ok()?;
                        (size, size)
                    }
                };
                if !(2..=4).contains(&columns) || !(2..=4).contains(&rows) {
                    return None;
                }
                Ty::Mat(columns, rows)
            }
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Stage {
    Vertex,
    Fragment,
}

// a variable of the shader's interface
#[derive(Clone, Debug)]
pub(crate) struct Interface {
    pub(crate) name: String,
    pub(crate) ty: Ty,
    pub(crate) slot: usize,
    pub(crate) location: Option<i64>,
    pub(crate) flat: bool,
    pub(crate) used: bool,
    // the uniform block it belongs to; an instance-named block is one struct-typed uniform
    pub(crate) block: Option<Arc<str>>,
}

pub(crate) struct Module {
    pub(crate) version: u32,
    pub(crate) program: Program,
    // the same program as machine code, made when it first runs, where the processor allows
    pub(crate) native: OnceLock<Option<Native>>,
    // the slots whose values are read after a run
    pub(crate) kept: code::Slots,
    pub(crate) initial: Vec<u32>,
    pub(crate) inputs: Vec<Interface>,
    pub(crate) outputs: Vec<Interface>,
    pub(crate) uniforms: Vec<Interface>,
    pub(crate) builtins: HashMap<&'static str, usize>,
    // the built-in variables the shader names, which tells gl_FragColor from gl_FragData and
    // whether gl_FragDepth is written
    pub(crate) used_builtins: Vec<&'static str>,
    // the extensions its #extension directives enabled
    pub(crate) extensions: Vec<String>,
}

#[derive(Clone)]
struct Var {
    ty: Ty,
    slot: usize,
    storage: Storage,
    constant: bool,
    builtin_readonly: bool,
}

struct Function {
    parameters: Vec<(Ty, Storage, usize)>,
    returns: Ty,
    return_slot: usize,
    // its place in the compiler's `calls` and `bodies`
    index: usize,
}

// a compiled expression: its type, where its value is, the code that puts it there, and
// whether it is a constant expression
pub(crate) struct Value {
    pub(crate) ty: Ty,
    pub(crate) slot: usize,
    pub(crate) code: Option<Op>,
    pub(crate) constant: bool,
}

// where an assignment writes: a base slot, per-lane offsets from dynamic indexes, and the
// components picked from the place
struct Place {
    ty: Ty,
    base: usize,
    dynamic: Vec<(Value, usize, usize)>,
    components: Option<Vec<usize>>,
    readonly: Option<String>,
}

impl Place {
    fn readonly(&self) -> Option<&str> {
        if let Some(picked) = &self.components
            && picked
                .iter()
                .enumerate()
                .any(|(i, item)| picked[..i].contains(item))
        {
            return Some("swizzle with repeated components");
        }
        self.readonly.as_deref()
    }
}

pub(crate) struct Compiler {
    pub(crate) stage: Stage,
    pub(crate) version: u32,
    pub(crate) extensions: Vec<String>,
    pub(crate) initial: Vec<u32>,
    scopes: Vec<HashMap<String, Var>>,
    functions: HashMap<String, Vec<Arc<Function>>>,
    // per function: its name and line, the functions it calls, and its body once defined
    declared: Vec<(String, u32)>,
    calls: Vec<Vec<usize>>,
    bodies: Vec<Option<Op>>,
    // the function being compiled
    inside: Option<usize>,
    // words copied by code that takes no slots for them
    copied: usize,
    structs: Vec<HashMap<String, Arc<StructTy>>>,
    returns: Option<(Ty, usize)>,
    loops: usize,
    switches: usize,
    inputs: Vec<Interface>,
    outputs: Vec<Interface>,
    uniforms: Vec<Interface>,
    builtins: HashMap<&'static str, usize>,
    used_builtins: Vec<&'static str>,
    pub(crate) line: u32,
    // the slots of words that operations need, by the word
    words: HashMap<u32, usize>,
}

pub(crate) type Result<T> = std::result::Result<T, String>;

// the words all of a shader's variables and values may take, many times what the uniform
// limits let a real one use
const MOST_SLOTS: usize = 1 << 20;
// how deep WebGL lets structures hold one another
const MOST_STRUCT_NESTING: usize = 4;

impl Value {
    // the value with work to do before its own
    fn after(mut self, first: Option<Op>) -> Value {
        self.code = all([first, self.code]);
        self
    }
}

pub(crate) fn as_f32(word: u32) -> f32 {
    f32::from_bits(word)
}

pub(crate) fn of_f32(value: f32) -> u32 {
    value.to_bits()
}

// a value converted from one base to another, as constructors do
fn convert(word: u32, from: Base, to: Base) -> u32 {
    match (from, to) {
        (Base::Float, Base::Uint) => {
            let value = as_f32(word);
            if value < 0.0 {
                (value as i32) as u32
            } else {
                value as u32
            }
        }
        (Base::Uint, Base::Float) => of_f32(word as f32),
        _ => word,
    }
}

impl Compiler {
    pub(crate) fn fail<T>(&self, message: impl Into<String>) -> Result<T> {
        Err(format!("ERROR: 0:{}: {}", self.line, message.into()))
    }

    // fails once the shader needs more memory than a real one would. no type is larger than
    // the limit, so checking after each variable and expression keeps the total near it
    fn check_memory(&self) -> Result<()> {
        if self.initial.len() / LANES > MOST_SLOTS || self.copied > code::MOST_STEPS {
            return self.fail("shader needs too much memory");
        }
        Ok(())
    }

    fn array_of(&self, element: Ty, length: usize) -> Result<Ty> {
        if matches!(element, Ty::Void) {
            return self.fail("illegal use of type 'void'");
        }
        if element
            .slots()
            .checked_mul(length)
            .is_none_or(|slots| slots > MOST_SLOTS)
        {
            return self.fail(format!(
                "'{}[{length}]' : array is too large",
                element.name()
            ));
        }
        Ok(Ty::Array(Box::new(element), length))
    }

    fn structure(&self, name: String, fields: Vec<(String, Ty)>) -> Result<Arc<StructTy>> {
        if fields.iter().any(|(_, ty)| matches!(ty, Ty::Void)) {
            return self.fail("illegal use of type 'void'");
        }
        if fields.iter().map(|(_, ty)| ty.slots()).sum::<usize>() > MOST_SLOTS {
            return self.fail(format!("'{name}' : structure is too large"));
        }
        Ok(Arc::new(StructTy {
            name,
            nesting: 1 + fields.iter().map(|(_, ty)| ty.nesting()).max().unwrap_or(0),
            fields,
        }))
    }

    pub(crate) fn allocate(&mut self, count: usize) -> usize {
        let slot = self.initial.len() / LANES;
        self.initial
            .resize(self.initial.len() + count.max(1) * LANES, 0);
        slot
    }

    // a constant of a type, stored once in the initial memory
    pub(crate) fn constant(&mut self, ty: Ty, words: &[u32]) -> Value {
        let slot = self.allocate(words.len());
        for (index, word) in words.iter().enumerate() {
            for lane in 0..LANES {
                self.initial[(slot + index) * LANES + lane] = *word;
            }
        }
        Value {
            ty,
            slot,
            code: None,
            constant: true,
        }
    }

    // the slot of a word that is the same in every lane
    pub(crate) fn word(&mut self, word: u32) -> usize {
        if let Some(slot) = self.words.get(&word) {
            return *slot;
        }
        let slot = self.constant(UINT, &[word]).slot;
        self.words.insert(word, slot);
        slot
    }

    pub(crate) fn float(&mut self, value: f32) -> usize {
        self.word(of_f32(value))
    }

    // one operation into a slot of its own, added to a list
    pub(crate) fn step(&mut self, ops: &mut Vec<Op>, word: Word, from: [usize; 3]) -> usize {
        let out = self.allocate(1);
        ops.push(Op::Word(word, out, from));
        out
    }

    // work for the engine itself, from slots to slots
    pub(crate) fn host(
        reads: Vec<(usize, usize)>,
        writes: Vec<(usize, usize)>,
        run: impl Fn(&mut Machine) + Send + Sync + 'static,
    ) -> Op {
        Op::Host(Arc::new(Host {
            run: Box::new(move |m, _| run(m)),
            reads,
            writes,
        }))
    }

    // converts a slot from one base to another into a slot already there
    fn converted(&mut self, ops: &mut Vec<Op>, from: usize, base: Base, to: Base, out: usize) {
        match (base, to) {
            (a, b) if a == b => ops.push(copy(from, out)),
            (Base::Float, Base::Int) => {
                let limit = self.float(2_147_483_648.0);
                ops.push(Op::Word(Word::ToInt, out, [from, limit, 0]));
            }
            (Base::Int, Base::Float) => ops.push(Op::Word(Word::FromInt, out, [from, 0, 0])),
            (Base::Float, Base::Uint) | (Base::Uint, Base::Float) => {
                ops.push(Self::host(vec![(from, 1)], vec![(out, 1)], move |m| {
                    for lane in 0..LANES {
                        let word = convert(m.get(from, lane), base, to);
                        m.set(out, lane, word);
                    }
                }));
            }
            (Base::Bool, Base::Float) | (_, Base::Bool) | (Base::Bool, _) => {
                let zero = self.word(0);
                let one = if to == Base::Float {
                    self.float(1.0)
                } else {
                    self.word(1)
                };
                let equal = if base == Base::Float {
                    Word::Equal
                } else {
                    Word::IntEqual
                };
                let clear = self.step(ops, equal, [from, zero, 0]);
                ops.push(Op::Word(Word::Without, out, [clear, one, 0]));
            }
            _ => ops.push(copy(from, out)),
        }
    }

    // a bool from a mask
    pub(crate) fn truth(&mut self, ops: &mut Vec<Op>, mask: usize, out: usize) {
        let one = self.word(1);
        ops.push(Op::Word(Word::And, out, [mask, one, 0]));
    }

    // the words of a constant expression, run on a scratch machine over the initial memory
    pub(crate) fn evaluate(&mut self, value: &Value) -> Option<Vec<u32>> {
        if !value.constant {
            return None;
        }
        let Some(code) = &value.code else {
            let words = self.initial[value.slot * LANES..].chunks(LANES);
            return Some(words.take(value.ty.slots()).map(|lanes| lanes[0]).collect());
        };
        let (ones, zero) = (self.word(u32::MAX), self.word(0));
        // no call of the shader's own functions is constant
        let functions = code::Functions::default();
        let program = code::lower(code, &functions, self.initial.len() / LANES, ones, zero)?;
        let textures = super::exec::NoTextures;
        let mut machine = Machine {
            memory: memory(&self.initial, program.slots),
            textures: &textures,
            budget: 1 << 20,
        };
        program.run(&mut machine);
        Some(
            (0..value.ty.slots())
                .map(|index| machine.get(value.slot + index, 0))
                .collect(),
        )
    }

    fn lookup(&self, name: &str) -> Option<&Var> {
        self.scopes.iter().rev().find_map(|scope| scope.get(name))
    }

    fn lookup_struct(&self, name: &str) -> Option<Arc<StructTy>> {
        self.structs
            .iter()
            .rev()
            .find_map(|scope| scope.get(name).cloned())
    }

    fn declare(&mut self, name: &str, var: Var) -> Result<()> {
        if name.starts_with("gl_") {
            return self.fail(format!(
                "'{name}' : identifiers starting with gl_ are reserved"
            ));
        }
        let scope = self.scopes.last_mut().expect("a scope");
        if scope.contains_key(name) {
            return self.fail(format!("'{name}' : redefinition"));
        }
        scope.insert(name.to_string(), var);
        Ok(())
    }

    pub(crate) fn resolve_type(&mut self, spec: &TypeSpec) -> Result<Ty> {
        match spec {
            TypeSpec::Named(word) => {
                if let Some(def) = self.lookup_struct(word) {
                    return Ok(Ty::Struct(def));
                }
                match Ty::named(word) {
                    Some(ty) => {
                        if self.version < 300
                            && matches!(
                                &ty,
                                Ty::Vec(Base::Uint, _) | Ty::Mat(_, _) | Ty::Sampler(_, _)
                            )
                            && !matches!(&ty, Ty::Mat(a, b) if a == b && !word.contains('x'))
                            && !matches!(
                                &ty,
                                Ty::Sampler(SamplerKind::Two | SamplerKind::Cube, Base::Float)
                            )
                        {
                            return self.fail(format!("'{word}' : not supported in GLSL ES 1.00"));
                        }
                        Ok(ty)
                    }
                    None => self.fail(format!("'{word}' : unknown type")),
                }
            }
            TypeSpec::Struct(def) => {
                let mut fields = Vec::new();
                for (ty, type_array, name, array) in &def.fields {
                    let mut ty = self.resolve_type(ty)?;
                    if let Some(size) = type_array {
                        let length = self.array_size(size)?;
                        ty = self.array_of(ty, length)?;
                    }
                    if let Some(size) = array {
                        let length = self.array_size(size)?;
                        ty = self.array_of(ty, length)?;
                    }
                    if fields
                        .iter()
                        .any(|(existing, _): &(String, Ty)| existing == name)
                    {
                        return self.fail(format!("'{name}' : duplicate field name in structure"));
                    }
                    fields.push((name.clone(), ty));
                }
                let name = def
                    .name
                    .clone()
                    .unwrap_or_else(|| format!("__anonymous{}", self.initial.len()));
                let made = self.structure(name.clone(), fields)?;
                if made.nesting > MOST_STRUCT_NESTING {
                    return self.fail(format!("'{name}' : structures are nested too deeply"));
                }
                if def.name.is_some() {
                    self.structs
                        .last_mut()
                        .expect("a scope")
                        .insert(name, made.clone());
                }
                Ok(Ty::Struct(made))
            }
        }
    }

    fn array_size(&mut self, size: &Expr) -> Result<usize> {
        let value = self.expression(size)?;
        if !matches!(value.ty, Ty::Vec(Base::Int | Base::Uint, 1)) {
            return self.fail("array size must be a constant integer expression");
        }
        match self.evaluate(&value) {
            Some(words) if (words[0] as i32) > 0 => Ok(words[0] as i32 as usize),
            Some(_) => self.fail("array size must be greater than zero"),
            None => self.fail("array size must be a constant integer expression"),
        }
    }

    // reads of a place into a value of its own slots
    fn load(&mut self, place: Place) -> Value {
        let size = place.ty.slots();
        if place.dynamic.is_empty() && place.components.is_none() {
            return Value {
                ty: place.ty,
                slot: place.base,
                code: None,
                constant: false,
            };
        }
        let out = self.allocate(size);
        let Place {
            ty,
            base,
            dynamic,
            components,
            ..
        } = place;
        let picked = components.unwrap_or_else(|| (0..size).collect());
        if dynamic.is_empty() {
            return Value {
                ty,
                slot: out,
                code: all(picked
                    .iter()
                    .enumerate()
                    .map(|(target, component)| Some(copy(base + component, out + target)))),
                constant: false,
            };
        }
        let mut indexes = Indexes::new(base, dynamic, &picked);
        let codes = std::mem::take(&mut indexes.codes);
        let mut reads = indexes.slots();
        reads.push((base, indexes.reach));
        let read = Self::host(reads, vec![(out, size)], move |m| {
            for lane in 0..LANES {
                let from = indexes.at(m, lane);
                for (target, component) in picked.iter().enumerate() {
                    let word = m.get(from + component, lane);
                    m.set(out + target, lane, word);
                }
            }
        });
        let code = all(codes.into_iter().chain([Some(read)]));
        Value {
            ty,
            slot: out,
            code,
            constant: false,
        }
    }

    // a place split in two: one that computes its indexes, for the read that comes first, and one
    // that reuses them, for the write after
    fn split(place: Place) -> (Place, Place) {
        let reuse = place
            .dynamic
            .iter()
            .map(|(index, stride, length)| {
                (
                    Value {
                        ty: index.ty.clone(),
                        slot: index.slot,
                        code: None,
                        constant: false,
                    },
                    *stride,
                    *length,
                )
            })
            .collect();
        let writing = Place {
            ty: place.ty.clone(),
            base: place.base,
            dynamic: reuse,
            components: place.components.clone(),
            readonly: place.readonly.clone(),
        };
        (place, writing)
    }

    // a store into a place, for the lanes alive in the mask
    fn store(place: Place, value_slot: usize) -> Op {
        let Place {
            ty,
            base,
            dynamic,
            components,
            ..
        } = place;
        let size = ty.slots();
        if dynamic.is_empty() {
            return match components {
                Some(components) => Op::All(
                    components
                        .iter()
                        .enumerate()
                        .map(|(source, component)| Op::Store {
                            from: value_slot + source,
                            to: base + component,
                            count: 1,
                        })
                        .collect(),
                ),
                None => Op::Store {
                    from: value_slot,
                    to: base,
                    count: size,
                },
            };
        }
        let picked = components.unwrap_or_else(|| (0..size).collect());
        let mut indexes = Indexes::new(base, dynamic, &picked);
        let mut codes = std::mem::take(&mut indexes.codes);
        let mut reads = indexes.slots();
        // whatever the store leaves alone keeps its value, so all of the place counts as read
        reads.extend([(value_slot, size), (base, indexes.reach)]);
        let writes = vec![(base, indexes.reach)];
        codes.push(Some(Op::Host(Arc::new(Host {
            run: Box::new(move |m, live| {
                for lane in (0..LANES).filter(|lane| live >> lane & 1 != 0) {
                    let to = indexes.at(m, lane);
                    for (source, component) in picked.iter().enumerate() {
                        let word = m.get(value_slot + source, lane);
                        m.set(to + component, lane, word);
                    }
                }
            }),
            reads,
            writes,
        }))));
        Op::All(codes.into_iter().flatten().collect())
    }

    fn has_place(expr: &Expr) -> bool {
        match &expr.kind {
            ExprKind::Ident(_) => true,
            ExprKind::Field(inner, _) | ExprKind::Index(inner, _) => Self::has_place(inner),
            _ => false,
        }
    }

    fn place(&mut self, expr: &Expr) -> Result<Place> {
        self.line = expr.line;
        match &expr.kind {
            ExprKind::Ident(name) => {
                let Some(var) = self.lookup(name).cloned() else {
                    return self.fail(format!("'{name}' : undeclared identifier"));
                };
                self.note_reference(var.slot);
                let readonly = match var.storage {
                    _ if var.constant || var.builtin_readonly => Some(name.clone()),
                    Storage::Uniform | Storage::Attribute => Some(name.clone()),
                    Storage::Varying | Storage::In
                        if self.stage == Stage::Fragment || var.storage == Storage::In =>
                    {
                        Some(name.clone())
                    }
                    _ => None,
                };
                Ok(Place {
                    ty: var.ty,
                    base: var.slot,
                    dynamic: Vec::new(),
                    components: None,
                    readonly,
                })
            }
            ExprKind::Index(inner, index) => {
                let mut place = self.place(inner)?;
                let index_value = self.expression(index)?;
                if !matches!(index_value.ty, Ty::Vec(Base::Int | Base::Uint, 1)) {
                    return self.fail("array index must be an integer");
                }
                let (element, stride, length) = match &place.ty {
                    Ty::Array(element, length) => ((**element).clone(), element.slots(), *length),
                    Ty::Mat(columns, rows) => (
                        Ty::Vec(Base::Float, *rows),
                        usize::from(*rows),
                        usize::from(*columns),
                    ),
                    Ty::Vec(base, size) if *size > 1 => (Ty::Vec(*base, 1), 1, usize::from(*size)),
                    _ => {
                        return self
                            .fail("'[' : left of '[' is not of type array, matrix, or vector");
                    }
                };
                if let Some(words) = self.evaluate(&index_value) {
                    let at = words[0] as i32;
                    if at < 0 || at as usize >= length {
                        return self.fail(format!("'[' : index {at} out of range"));
                    }
                    let offset = place
                        .components
                        .take()
                        .map_or(at as usize * stride, |picked| picked[at as usize]);
                    place.base += offset;
                } else if let Some(picked) = place.components.take() {
                    // index a vector of component offsets once, before the value is read or written
                    let reach = picked.iter().max().unwrap() + 1;
                    let offsets: Vec<u32> = picked.into_iter().map(|n| n as u32).collect();
                    let map = self.constant(Ty::Vec(Base::Int, length as u8), &offsets);
                    let offset = self
                        .load(Place {
                            ty: INT,
                            base: map.slot,
                            dynamic: vec![(index_value, 1, length)],
                            components: None,
                            readonly: None,
                        })
                        .after(map.code);
                    place.dynamic.push((offset, 1, reach));
                } else {
                    place.dynamic.push((index_value, stride, length));
                }
                place.ty = element;
                Ok(place)
            }
            ExprKind::Field(inner, field) => {
                let mut place = self.place(inner)?;
                match place.ty.clone() {
                    Ty::Struct(def) => {
                        if place.components.is_some() {
                            return self.fail("cannot select a field of a swizzle");
                        }
                        let mut offset = 0;
                        for (name, ty) in &def.fields {
                            if name == field {
                                place.base += offset;
                                place.ty = ty.clone();
                                return Ok(place);
                            }
                            offset += ty.slots();
                        }
                        self.fail(format!("'{field}' : no such field in structure"))
                    }
                    Ty::Vec(base, size) => {
                        let picked = self.swizzle(field, size)?;
                        place.ty = Ty::Vec(base, picked.len() as u8);
                        place.components = Some(match &place.components {
                            Some(existing) => picked.iter().map(|&index| existing[index]).collect(),
                            None => picked,
                        });
                        Ok(place)
                    }
                    other => self.fail(format!(
                        "'.' : field selection requires structure or vector, not {}",
                        other.name()
                    )),
                }
            }
            _ => self.fail("l-value required"),
        }
    }

    fn swizzle(&self, field: &str, size: u8) -> Result<Vec<usize>> {
        let sets = ["xyzw", "rgba", "stpq"];
        let Some(set) = sets
            .iter()
            .find(|set| field.chars().all(|c| set.contains(c)))
        else {
            return self.fail(format!("'{field}' : illegal vector field selection"));
        };
        if field.is_empty() || field.len() > 4 {
            return self.fail(format!("'{field}' : illegal vector field selection"));
        }
        let picked: Vec<usize> = field
            .chars()
            .map(|c| set.find(c).expect("checked above"))
            .collect();
        if picked.iter().any(|&index| index >= usize::from(size)) {
            return self.fail(format!("'{field}' : vector field selection out of range"));
        }
        Ok(picked)
    }

    fn index_value(&mut self, value: Value, index: &Expr) -> Result<Value> {
        let index_value = self.expression(index)?;
        if !matches!(index_value.ty, Ty::Vec(Base::Int | Base::Uint, 1)) {
            return self.fail("array index must be an integer");
        }
        let (element, stride, length) = match &value.ty {
            Ty::Array(element, length) => ((**element).clone(), element.slots(), *length),
            Ty::Mat(columns, rows) => (
                Ty::Vec(Base::Float, *rows),
                usize::from(*rows),
                usize::from(*columns),
            ),
            Ty::Vec(base, size) if *size > 1 => (Ty::Vec(*base, 1), 1, usize::from(*size)),
            _ => return self.fail("'[' : left of '[' is not of type array, matrix, or vector"),
        };
        let constant = value.constant && index_value.constant;
        let place = Place {
            ty: element,
            base: value.slot,
            dynamic: vec![(index_value, stride, length)],
            components: None,
            readonly: None,
        };
        let inner = value.code;
        let mut loaded = self.load(place).after(inner);
        loaded.constant = constant;
        Ok(loaded)
    }

    pub(crate) fn expression(&mut self, expr: &Expr) -> Result<Value> {
        let value = self.operation(expr)?;
        self.check_memory()?;
        Ok(value)
    }

    fn operation(&mut self, expr: &Expr) -> Result<Value> {
        self.line = expr.line;
        match &expr.kind {
            ExprKind::Int(value, unsigned) => {
                if *unsigned && self.version < 300 {
                    return self.fail("unsigned integers need GLSL ES 3.00");
                }
                if !*unsigned && self.version < 300 && *value > i32::MAX as u32 + 1 {
                    return self.fail("integer constant overflow");
                }
                Ok(self.constant(if *unsigned { UINT } else { INT }, &[*value]))
            }
            ExprKind::Float(value) => Ok(self.constant(FLOAT, &[of_f32(*value)])),
            ExprKind::Bool(value) => Ok(self.constant(BOOL, &[u32::from(*value)])),
            ExprKind::Ident(name) => {
                let Some(var) = self.lookup(name).cloned() else {
                    return self.fail(format!("'{name}' : undeclared identifier"));
                };
                self.note_reference(var.slot);
                Ok(Value {
                    ty: var.ty,
                    slot: var.slot,
                    code: None,
                    constant: var.constant,
                })
            }
            ExprKind::Field(inner, field) => {
                let value = self.expression(inner)?;
                match value.ty.clone() {
                    Ty::Struct(def) => {
                        let mut offset = 0;
                        for (name, ty) in &def.fields {
                            if name == field {
                                return Ok(Value {
                                    ty: ty.clone(),
                                    slot: value.slot + offset,
                                    code: value.code,
                                    constant: value.constant,
                                });
                            }
                            offset += ty.slots();
                        }
                        self.fail(format!("'{field}' : no such field in structure"))
                    }
                    Ty::Vec(base, size) => {
                        let picked = self.swizzle(field, size)?;
                        let out = self.allocate(picked.len());
                        let source = value.slot;
                        let copies = picked.iter().enumerate().map(|(target, component)| {
                            Some(copy(source + component, out + target))
                        });
                        Ok(Value {
                            ty: Ty::Vec(base, picked.len() as u8),
                            slot: out,
                            constant: value.constant,
                            code: all([value.code].into_iter().chain(copies)),
                        })
                    }
                    other => self.fail(format!(
                        "'.' : field selection requires structure or vector, not {}",
                        other.name()
                    )),
                }
            }
            ExprKind::Index(inner, index) => {
                let value = self.expression(inner)?;
                let index_value = self.expression(index)?;
                if let (Some(words), true) = (
                    self.evaluate(&index_value),
                    matches!(value.ty, Ty::Array(..) | Ty::Mat(..) | Ty::Vec(_, 2..=4)),
                ) {
                    let at = words[0] as i32;
                    let (element, stride, length) = match &value.ty {
                        Ty::Array(element, length) => {
                            ((**element).clone(), element.slots(), *length)
                        }
                        Ty::Mat(columns, rows) => (
                            Ty::Vec(Base::Float, *rows),
                            usize::from(*rows),
                            usize::from(*columns),
                        ),
                        Ty::Vec(base, size) => (Ty::Vec(*base, 1), 1, usize::from(*size)),
                        _ => unreachable!("checked above"),
                    };
                    if at < 0 || at as usize >= length {
                        return self.fail(format!("'[' : index {at} out of range"));
                    }
                    return Ok(Value {
                        ty: element,
                        slot: value.slot + at as usize * stride,
                        code: value.code,
                        constant: value.constant,
                    });
                }
                self.index_value(value, index)
            }
            ExprKind::Length(inner) => {
                let value = self.expression(inner)?;
                let length = match &value.ty {
                    Ty::Array(_, length) => *length,
                    Ty::Vec(_, size) if *size > 1 => usize::from(*size),
                    Ty::Mat(columns, _) => usize::from(*columns),
                    _ => return self.fail("length() needs an array, vector or matrix"),
                };
                Ok(self.constant(INT, &[length as u32]))
            }
            ExprKind::Comma(left, right) => {
                let left = self.expression(left)?;
                let right = self.expression(right)?;
                let constant = left.constant && right.constant;
                let mut right = right.after(left.code);
                right.constant = constant;
                Ok(right)
            }
            ExprKind::Ternary(condition, then, otherwise) => {
                let condition = self.expression(condition)?;
                if condition.ty != BOOL {
                    return self.fail("'?:' : boolean expression expected");
                }
                let then = self.expression(then)?;
                let otherwise = self.expression(otherwise)?;
                if then.ty != otherwise.ty {
                    return self.fail("'?:' : wrong operand types");
                }
                let size = then.ty.slots();
                let out = self.allocate(size);
                let constant = condition.constant && then.constant && otherwise.constant;
                let mut ops = Vec::new();
                ops.extend(condition.code);
                let zero = self.word(0);
                let failing = self.step(&mut ops, Word::IntEqual, [condition.slot, zero, 0]);
                if then.code.is_some() || otherwise.code.is_some() {
                    ops.push(Op::If {
                        test: condition.slot,
                        then: then.code.map(Box::new),
                        otherwise: otherwise.code.map(Box::new),
                    });
                }
                for index in 0..size {
                    ops.push(Op::Word(
                        Word::Choose,
                        out + index,
                        [failing, otherwise.slot + index, then.slot + index],
                    ));
                }
                Ok(Value {
                    ty: then.ty,
                    slot: out,
                    constant,
                    code: Some(Op::All(ops)),
                })
            }
            ExprKind::Assign(op, target, source) => self.assignment(op, target, source),
            ExprKind::Unary(op, operand) => self.unary(op, operand),
            ExprKind::Postfix(op, operand) => self.increment(op, operand, true),
            ExprKind::Binary(op, left, right) => {
                if matches!(*op, "&&" | "||") {
                    return self.logical(op, left, right);
                }
                let left = self.expression(left)?;
                let right = self.expression(right)?;
                self.binary(op, left, right)
            }
            ExprKind::Call(name, array, arguments) => self.call(name, array.as_ref(), arguments),
        }
    }

    fn logical(&mut self, op: &str, left: &Expr, right: &Expr) -> Result<Value> {
        let left = self.expression(left)?;
        let right = self.expression(right)?;
        if left.ty != BOOL || right.ty != BOOL {
            return self.fail(format!("'{op}' : wrong operand types"));
        }
        let constant = left.constant && right.constant;
        let mut ops = Vec::new();
        ops.extend(left.code);
        let zero = self.word(0);
        let failed = self.step(&mut ops, Word::IntEqual, [left.slot, zero, 0]);
        let out = self.allocate(1);
        let right_code = right.code.map(Box::new);
        let and = op == "&&";
        if right_code.is_some() {
            let (then, otherwise) = if and {
                (right_code, None)
            } else {
                (None, right_code)
            };
            ops.push(Op::If {
                test: left.slot,
                then,
                otherwise,
            });
        }
        let fails = self.step(&mut ops, Word::IntEqual, [right.slot, zero, 0]);
        let word = if and { Word::Or } else { Word::And };
        let failed = self.step(&mut ops, word, [failed, fails, 0]);
        let one = self.word(1);
        ops.push(Op::Word(Word::Without, out, [failed, one, 0]));
        Ok(Value {
            ty: BOOL,
            slot: out,
            constant,
            code: Some(Op::All(ops)),
        })
    }

    fn assignment(&mut self, op: &'static str, target: &Expr, source: &Expr) -> Result<Value> {
        let place = self.place(target)?;
        if let Some(name) = place.readonly() {
            return self.fail(format!(
                "'{op}' : l-value required ({name} cannot be assigned)"
            ));
        }
        let source = self.expression(source)?;
        self.copied += place.ty.slots();
        let value = if op == "=" {
            if place.ty != source.ty {
                return self.fail(format!(
                    "'=' : cannot convert from '{}' to '{}'",
                    source.ty.name(),
                    place.ty.name()
                ));
            }
            source
        } else {
            let (reading, writing) = Self::split(place);
            let current = self.load(reading);
            let combined = self.binary(&op[..op.len() - 1], current, source)?;
            if combined.ty != writing.ty {
                return self.fail(format!(
                    "'{op}' : cannot convert from '{}' to '{}'",
                    combined.ty.name(),
                    writing.ty.name()
                ));
            }
            let ty = writing.ty.clone();
            let out = combined.slot;
            let compute = combined.code;
            let store = Self::store(writing, out);
            return Ok(Value {
                ty,
                slot: out,
                constant: false,
                code: all([compute, Some(store)]),
            });
        };
        let ty = place.ty.clone();
        let out = value.slot;
        let compute = value.code;
        let store = Self::store(place, out);
        Ok(Value {
            ty,
            slot: out,
            constant: false,
            code: all([compute, Some(store)]),
        })
    }

    fn increment(&mut self, op: &'static str, operand: &Expr, postfix: bool) -> Result<Value> {
        let place = self.place(operand)?;
        if let Some(name) = place.readonly() {
            return self.fail(format!(
                "'{op}' : l-value required ({name} cannot be modified)"
            ));
        }
        let Some(base) = place.ty.base().filter(|base| *base != Base::Bool) else {
            return self.fail(format!("'{op}' : wrong operand type"));
        };
        let ty = place.ty.clone();
        let size = ty.slots();
        let (reading, writing) = Self::split(place);
        let current = self.load(reading);
        let old = self.allocate(size);
        let new = self.allocate(size);
        let one = if base == Base::Float {
            self.float(1.0)
        } else {
            self.word(1)
        };
        let word = match (base, op) {
            (Base::Float, "++") => Word::Add,
            (Base::Float, _) => Word::Sub,
            (_, "++") => Word::IntAdd,
            _ => Word::IntSub,
        };
        let mut ops = Vec::new();
        ops.extend(current.code);
        for index in 0..size {
            ops.push(copy(current.slot + index, old + index));
            ops.push(Op::Word(word, new + index, [old + index, one, 0]));
        }
        ops.push(Self::store(writing, new));
        Ok(Value {
            ty,
            slot: if postfix { old } else { new },
            constant: false,
            code: Some(Op::All(ops)),
        })
    }

    fn unary(&mut self, op: &'static str, operand: &Expr) -> Result<Value> {
        if matches!(op, "++" | "--") {
            return self.increment(op, operand, false);
        }
        let value = self.expression(operand)?;
        let ty = value.ty.clone();
        let size = ty.slots();
        let Some(base) = ty.base() else {
            return self.fail(format!("'{op}' : wrong operand type"));
        };
        match (op, base) {
            ("!", Base::Bool) if ty.is_scalar() => {}
            ("~", Base::Int | Base::Uint) if self.version >= 300 => {}
            ("+" | "-", Base::Float | Base::Int | Base::Uint) => {}
            _ => return self.fail(format!("'{op}' : wrong operand type '{}'", ty.name())),
        }
        let out = self.allocate(size);
        let source = value.slot;
        let mut ops = Vec::new();
        ops.extend(value.code);
        let (word, with) = match (op, base) {
            ("+", _) => (Word::Copy, 0),
            ("-", Base::Float) => (Word::Xor, self.word(1 << 31)),
            ("-", _) => (Word::IntSub, self.word(0)),
            ("!", _) => (Word::IntEqual, self.word(0)),
            _ => (Word::Xor, self.word(u32::MAX)),
        };
        for index in 0..size {
            let from = source + index;
            let from = match word {
                Word::IntSub => [with, from, 0],
                _ => [from, with, 0],
            };
            ops.push(Op::Word(word, out + index, from));
        }
        if op == "!" {
            self.truth(&mut ops, out, out);
        }
        Ok(Value {
            ty,
            slot: out,
            constant: value.constant,
            code: Some(Op::All(ops)),
        })
    }

    // the binary operators: componentwise on vectors, with a scalar spread over a vector or
    // matrix, and linear algebra for * between matrices and vectors
    pub(crate) fn binary(&mut self, op: &str, left: Value, right: Value) -> Result<Value> {
        let (lt, rt) = (left.ty.clone(), right.ty.clone());
        let fail = |compiler: &Compiler| {
            compiler.fail::<Value>(format!("'{op}' : wrong operand types - no operation '{op}' exists that takes a left-hand operand of type '{}' and a right operand of type '{}' (or there is no acceptable conversion)", lt.name(), rt.name()))
        };
        let constant = left.constant && right.constant;
        let (a, b) = (left.slot, right.slot);
        let mut ops = Vec::new();
        ops.extend(left.code);
        ops.extend(right.code);
        if matches!(op, "==" | "!=") {
            if lt != rt || lt.has_sampler() || matches!(lt, Ty::Void) {
                return fail(self);
            }
            let out = self.allocate(1);
            let floats = float_mask(&lt);
            let mut same = self.word(u32::MAX);
            for (index, float) in floats.into_iter().enumerate() {
                let word = if float { Word::Equal } else { Word::IntEqual };
                let one = self.step(&mut ops, word, [a + index, b + index, 0]);
                same = if index == 0 {
                    one
                } else {
                    self.step(&mut ops, Word::And, [same, one, 0])
                };
            }
            let one = self.word(1);
            let word = if op == "==" { Word::And } else { Word::Without };
            ops.push(Op::Word(word, out, [same, one, 0]));
            return Ok(Value {
                ty: BOOL,
                slot: out,
                constant,
                code: Some(Op::All(ops)),
            });
        }
        if op == "^^" {
            if lt != BOOL || rt != BOOL {
                return fail(self);
            }
            let out = self.allocate(1);
            let zero = self.word(0);
            let first = self.step(&mut ops, Word::IntEqual, [a, zero, 0]);
            let second = self.step(&mut ops, Word::IntEqual, [b, zero, 0]);
            let differ = self.step(&mut ops, Word::Xor, [first, second, 0]);
            self.truth(&mut ops, differ, out);
            return Ok(Value {
                ty: BOOL,
                slot: out,
                constant,
                code: Some(Op::All(ops)),
            });
        }
        if matches!(op, "<" | ">" | "<=" | ">=") {
            let (Ty::Vec(base, 1), Ty::Vec(other, 1)) = (&lt, &rt) else {
                return fail(self);
            };
            if base != other || *base == Base::Bool {
                return fail(self);
            }
            let base = *base;
            let out = self.allocate(1);
            let mask = self.compare(&mut ops, op, base, a, b);
            self.truth(&mut ops, mask, out);
            return Ok(Value {
                ty: BOOL,
                slot: out,
                constant,
                code: Some(Op::All(ops)),
            });
        }
        // linear algebra
        if op == "*" {
            match (&lt, &rt) {
                (Ty::Mat(columns, rows), Ty::Vec(Base::Float, size)) if *size == *columns => {
                    let (columns, rows) = (usize::from(*columns), usize::from(*rows));
                    let out = self.allocate(rows);
                    for row in 0..rows {
                        self.products(
                            &mut ops,
                            (0..columns).map(|column| (a + column * rows + row, b + column)),
                            out + row,
                        );
                    }
                    return Ok(Value {
                        ty: Ty::Vec(Base::Float, rows as u8),
                        slot: out,
                        constant,
                        code: Some(Op::All(ops)),
                    });
                }
                (Ty::Vec(Base::Float, size), Ty::Mat(columns, rows)) if *size == *rows => {
                    let (columns, rows) = (usize::from(*columns), usize::from(*rows));
                    let out = self.allocate(columns);
                    for column in 0..columns {
                        self.products(
                            &mut ops,
                            (0..rows).map(|row| (a + row, b + column * rows + row)),
                            out + column,
                        );
                    }
                    return Ok(Value {
                        ty: Ty::Vec(Base::Float, columns as u8),
                        slot: out,
                        constant,
                        code: Some(Op::All(ops)),
                    });
                }
                (Ty::Mat(left_columns, left_rows), Ty::Mat(right_columns, right_rows))
                    if left_columns == right_rows =>
                {
                    let (inner, rows, columns) = (
                        usize::from(*left_columns),
                        usize::from(*left_rows),
                        usize::from(*right_columns),
                    );
                    let out = self.allocate(rows * columns);
                    for column in 0..columns {
                        for row in 0..rows {
                            self.products(
                                &mut ops,
                                (0..inner).map(|k| (a + k * rows + row, b + column * inner + k)),
                                out + column * rows + row,
                            );
                        }
                    }
                    return Ok(Value {
                        ty: Ty::Mat(columns as u8, rows as u8),
                        slot: out,
                        constant,
                        code: Some(Op::All(ops)),
                    });
                }
                _ => {}
            }
        }
        // componentwise, with a scalar spread over the other side
        let (base, result) = match (&lt, &rt) {
            (Ty::Vec(x, n), Ty::Vec(y, m)) if x == y && (n == m || *n == 1 || *m == 1) => {
                (*x, Ty::Vec(*x, (*n).max(*m)))
            }
            (Ty::Mat(c, r), Ty::Mat(c2, r2)) if c == c2 && r == r2 && op != "*" => {
                (Base::Float, lt.clone())
            }
            (Ty::Mat(..), Ty::Vec(Base::Float, 1)) => (Base::Float, lt.clone()),
            (Ty::Vec(Base::Float, 1), Ty::Mat(..)) => (Base::Float, rt.clone()),
            _ => return fail(self),
        };
        let valid = match op {
            "+" | "-" | "*" | "/" => base != Base::Bool,
            "%" | "&" | "|" | "^" | "<<" | ">>" => {
                matches!(base, Base::Int | Base::Uint) && self.version >= 300
            }
            _ => false,
        };
        let shift = matches!(op, "<<" | ">>");
        let integers = matches!(lt.base(), Some(Base::Int | Base::Uint))
            && matches!(rt.base(), Some(Base::Int | Base::Uint));
        if !(valid || shift && integers && self.version >= 300) {
            return fail(self);
        }
        let size = result.slots();
        let (left_spread, right_spread) = (lt.slots() == 1, rt.slots() == 1);
        let out = self.allocate(size);
        for index in 0..size {
            let x = a + if left_spread { 0 } else { index };
            let y = b + if right_spread { 0 } else { index };
            ops.push(component(op, base, x, y, out + index));
        }
        Ok(Value {
            ty: result,
            slot: out,
            constant,
            code: Some(Op::All(ops)),
        })
    }

    // a mask of where two slots compare as the operator asks
    pub(crate) fn compare(
        &mut self,
        ops: &mut Vec<Op>,
        op: &str,
        base: Base,
        a: usize,
        b: usize,
    ) -> usize {
        let (a, b) = if op.starts_with('>') { (b, a) } else { (a, b) };
        let or_equal = op.ends_with('=');
        if base == Base::Float {
            let word = if or_equal {
                Word::LessEqual
            } else {
                Word::Less
            };
            return self.step(ops, word, [a, b, 0]);
        }
        let (mut a, mut b) = (a, b);
        if base == Base::Uint {
            let top = self.word(1 << 31);
            a = self.step(ops, Word::Xor, [a, top, 0]);
            b = self.step(ops, Word::Xor, [b, top, 0]);
        }
        if or_equal {
            let more = self.step(ops, Word::IntLess, [b, a, 0]);
            let ones = self.word(u32::MAX);
            return self.step(ops, Word::Without, [more, ones, 0]);
        }
        self.step(ops, Word::IntLess, [a, b, 0])
    }

    // the sum of products of pairs of slots
    pub(crate) fn products(
        &mut self,
        ops: &mut Vec<Op>,
        pairs: impl Iterator<Item = (usize, usize)>,
        out: usize,
    ) {
        let mut sum = None;
        for (a, b) in pairs {
            let product = self.step(ops, Word::Mul, [a, b, 0]);
            sum = Some(match sum {
                Some(sum) => self.step(ops, Word::Add, [sum, product, 0]),
                None => product,
            });
        }
        ops.extend(sum.map(|sum| copy(sum, out)));
    }
}

fn copy(from: usize, to: usize) -> Op {
    Op::Word(Word::Copy, to, [from, 0, 0])
}

// a machine's memory: the shader's own slots, then the ones its program adds
pub(crate) fn memory(words: &[u32], slots: usize) -> Vec<Lanes> {
    let mut memory: Vec<Lanes> = words
        .as_chunks()
        .0
        .iter()
        .map(|lanes| Lanes(*lanes))
        .collect();
    memory.resize(slots, Lanes([0; LANES]));
    memory
}

// the indexes of a place that only a run knows, held inside its bounds
struct Indexes {
    base: usize,
    codes: Vec<Option<Op>>,
    // the slot of each index, how far apart its elements are, and how many there are
    steps: Vec<(usize, usize, usize)>,
    // how many slots from the base the place can cover
    reach: usize,
}

impl Indexes {
    fn new(base: usize, dynamic: Vec<(Value, usize, usize)>, picked: &[usize]) -> Indexes {
        let mut codes = Vec::new();
        let mut steps = Vec::new();
        let mut reach = picked.iter().max().map_or(0, |last| last + 1);
        for (index, stride, length) in dynamic {
            steps.push((index.slot, stride, length));
            codes.push(index.code);
            reach += stride * (length - 1);
        }
        Indexes {
            base,
            codes,
            steps,
            reach,
        }
    }

    fn slots(&self) -> Vec<(usize, usize)> {
        self.steps.iter().map(|(slot, ..)| (*slot, 1)).collect()
    }

    fn at(&self, m: &Machine, lane: usize) -> usize {
        self.steps
            .iter()
            .fold(self.base, |at, (slot, stride, length)| {
                at + (m.get(*slot, lane) as i32).clamp(0, *length as i32 - 1) as usize * stride
            })
    }
}

fn float_mask(ty: &Ty) -> Vec<bool> {
    match ty {
        Ty::Vec(base, size) => vec![*base == Base::Float; usize::from(*size)],
        Ty::Mat(..) => vec![true; ty.slots()],
        Ty::Struct(def) => def
            .fields
            .iter()
            .flat_map(|(_, ty)| float_mask(ty))
            .collect(),
        Ty::Array(element, length) => (0..*length).flat_map(|_| float_mask(element)).collect(),
        _ => vec![false; ty.slots()],
    }
}

// a binary operator on one component
fn component(op: &str, base: Base, x: usize, y: usize, out: usize) -> Op {
    let word = match (base, op) {
        (Base::Float, "+") => Word::Add,
        (Base::Float, "-") => Word::Sub,
        (Base::Float, "*") => Word::Mul,
        (Base::Float, _) => Word::Div,
        (_, "+") => Word::IntAdd,
        (_, "-") => Word::IntSub,
        (_, "*") => Word::IntMul,
        (_, "&") => Word::And,
        (_, "|") => Word::Or,
        (_, "^") => Word::Xor,
        _ => {
            let operation: fn(u32, u32) -> u32 = match (base, op) {
                (Base::Int, "/") => |x, y| {
                    if y == 0 {
                        0
                    } else {
                        (x as i32).wrapping_div(y as i32) as u32
                    }
                },
                (Base::Int, "%") => |x, y| {
                    if y == 0 {
                        0
                    } else {
                        (x as i32).wrapping_rem(y as i32) as u32
                    }
                },
                (Base::Int, ">>") => |x, y| (x as i32).wrapping_shr(y) as u32,
                (_, "/") => |x, y| x.checked_div(y).unwrap_or(0),
                (_, "%") => |x, y| x.checked_rem(y).unwrap_or(0),
                (_, "<<") => u32::wrapping_shl,
                _ => u32::wrapping_shr,
            };
            return Compiler::host(vec![(x, 1), (y, 1)], vec![(out, 1)], move |m| {
                for lane in 0..LANES {
                    let word = operation(m.get(x, lane), m.get(y, lane));
                    m.set(out, lane, word);
                }
            });
        }
    };
    Op::Word(word, out, [x, y, 0])
}

impl Compiler {
    // a call: a constructor when the name is a type, else a user function or a built-in
    fn call(
        &mut self,
        name: &str,
        array: Option<&Option<Box<Expr>>>,
        arguments: &[Expr],
    ) -> Result<Value> {
        let line = self.line;
        let mut values = Vec::new();
        let mut places = Vec::new();
        let user = self.functions.get(name).cloned();
        for (index, argument) in arguments.iter().enumerate() {
            let modf = user.is_none() && name == "modf" && self.version >= 300 && index == 1;
            let out_parameter = user.as_ref().is_some_and(|overloads| {
                overloads.iter().any(|function| {
                    function.parameters.len() == arguments.len()
                        && matches!(function.parameters[index].1, Storage::Out | Storage::InOut)
                })
            });
            // overloads of the same arity can disagree on the direction of an argument
            if modf || (out_parameter && Self::has_place(argument)) {
                let place = self.place(argument)?;
                if modf && let Some(name) = place.readonly() {
                    return self.fail(format!("'{name}' : l-value required for an out parameter"));
                }
                let (reading, writing) = Self::split(place);
                places.push(Some(writing));
                let mut loaded = self.load(reading);
                loaded.constant = false;
                values.push(loaded);
            } else {
                places.push(None);
                values.push(self.expression(argument)?);
            }
        }
        self.line = line;
        let struct_type = self.lookup_struct(name);
        if Ty::named(name).is_some() || struct_type.is_some() {
            let mut ty = match struct_type {
                Some(def) => Ty::Struct(def),
                None => self.resolve_type(&TypeSpec::Named(name.to_string()))?,
            };
            if let Some(size) = array {
                let length = match size {
                    Some(size) => self.array_size(size)?,
                    None => values.len(),
                };
                ty = self.array_of(ty, length)?;
            }
            return self.construct(ty, values);
        }
        if let Some(overloads) = user {
            let Some(function) = overloads.iter().find(|function| {
                function.parameters.len() == values.len()
                    && function
                        .parameters
                        .iter()
                        .zip(&values)
                        .all(|((ty, ..), value)| *ty == value.ty)
            }) else {
                return self.fail(format!("'{name}' : no matching overloaded function found"));
            };
            let function = function.clone();
            for ((_, storage, _), place) in function.parameters.iter().zip(&mut places) {
                if !matches!(storage, Storage::Out | Storage::InOut) {
                    *place = None;
                } else if place
                    .as_ref()
                    .is_none_or(|place| place.readonly().is_some())
                {
                    return self.fail(format!("'{name}' : l-value required for an out parameter"));
                }
            }
            return Ok(self.user_call(function, values, places));
        }
        if let Some(whole) = places.pop().flatten() {
            return self.modf(values, whole);
        }
        self.builtin(name, values)
    }

    fn user_call(
        &mut self,
        function: Arc<Function>,
        values: Vec<Value>,
        places: Vec<Option<Place>>,
    ) -> Value {
        let size = function.returns.slots();
        let out = self.allocate(size);
        let returns = function.returns.clone();
        let mut ops = Vec::new();
        let mut copies_in = Vec::new();
        let mut copies_out = Vec::new();
        for (((ty, storage, slot), value), place) in
            function.parameters.iter().zip(values).zip(places)
        {
            self.copied += ty.slots();
            ops.extend(value.code);
            if *storage != Storage::Out {
                copies_in
                    .extend((0..ty.slots()).map(|index| copy(value.slot + index, slot + index)));
            }
            if let Some(place) = place {
                copies_out.push(Self::store(place, *slot));
            }
        }
        ops.extend(copies_in);
        if let Some(caller) = self.inside {
            self.calls[caller].push(function.index);
        }
        ops.push(Op::User(function.index));
        ops.extend(copies_out);
        ops.extend((0..size).map(|index| copy(function.return_slot + index, out + index)));
        Value {
            ty: returns,
            slot: out,
            constant: false,
            code: Some(Op::All(ops)),
        }
    }

    // constructors: conversions, vectors and matrices from components, structs and arrays
    fn construct(&mut self, ty: Ty, values: Vec<Value>) -> Result<Value> {
        let constant = values.iter().all(|value| value.constant);
        let size = ty.slots();
        let out = self.allocate(size);
        let mut values = values;
        let mut ops: Vec<Op> = values
            .iter_mut()
            .filter_map(|value| value.code.take())
            .collect();
        let fail = |compiler: &Compiler| {
            compiler.fail::<Value>(format!("'{}' : constructor has wrong arguments", ty.name()))
        };
        if values.is_empty() {
            return fail(self);
        }
        // each output word as (source slot, source base, or a fixed word)
        enum Source {
            Slot(usize, Base),
            Word(u32),
        }
        let mut sources: Vec<Source> = Vec::new();
        match &ty {
            Ty::Vec(base, count) => {
                let count = usize::from(*count);
                if values.len() == 1 && values[0].ty.slots() == 1 {
                    for _ in 0..count {
                        sources.push(Source::Slot(
                            values[0].slot,
                            values[0].ty.base().unwrap_or(*base),
                        ));
                    }
                } else {
                    for value in &values {
                        let Some(from) = value.ty.base() else {
                            return fail(self);
                        };
                        for index in 0..value.ty.slots() {
                            if sources.len() < count {
                                sources.push(Source::Slot(value.slot + index, from));
                            }
                        }
                    }
                    if sources.len() < count {
                        return fail(self);
                    }
                }
                let target = *base;
                for (index, source) in sources.into_iter().enumerate() {
                    if let Source::Slot(slot, base) = source {
                        self.converted(&mut ops, slot, base, target, out + index);
                    }
                }
                return Ok(Value {
                    ty,
                    slot: out,
                    constant,
                    code: Some(Op::All(ops)),
                });
            }
            Ty::Mat(columns, rows) => {
                let (columns, rows) = (usize::from(*columns), usize::from(*rows));
                if values.len() == 1 && values[0].ty.slots() == 1 {
                    for column in 0..columns {
                        for row in 0..rows {
                            sources.push(if column == row {
                                Source::Slot(
                                    values[0].slot,
                                    values[0].ty.base().unwrap_or(Base::Float),
                                )
                            } else {
                                Source::Word(0)
                            });
                        }
                    }
                } else if values.len() == 1
                    && let Ty::Mat(from_columns, from_rows) = values[0].ty
                {
                    let (from_columns, from_rows) =
                        (usize::from(from_columns), usize::from(from_rows));
                    for column in 0..columns {
                        for row in 0..rows {
                            sources.push(if column < from_columns && row < from_rows {
                                Source::Slot(values[0].slot + column * from_rows + row, Base::Float)
                            } else {
                                Source::Word(of_f32(if column == row { 1.0 } else { 0.0 }))
                            });
                        }
                    }
                } else {
                    for value in &values {
                        let Some(from) =
                            value.ty.base().filter(|_| matches!(value.ty, Ty::Vec(..)))
                        else {
                            return fail(self);
                        };
                        for index in 0..value.ty.slots() {
                            sources.push(Source::Slot(value.slot + index, from));
                        }
                    }
                    if sources.len() != columns * rows {
                        return fail(self);
                    }
                }
            }
            Ty::Struct(def) => {
                if values.len() != def.fields.len()
                    || def
                        .fields
                        .iter()
                        .zip(&values)
                        .any(|((_, ty), value)| *ty != value.ty)
                {
                    return fail(self);
                }
                for value in &values {
                    for index in 0..value.ty.slots() {
                        sources.push(Source::Slot(value.slot + index, Base::Uint));
                    }
                }
            }
            Ty::Array(element, length) => {
                if values.len() != *length || values.iter().any(|value| value.ty != **element) {
                    return fail(self);
                }
                for value in &values {
                    for index in 0..value.ty.slots() {
                        sources.push(Source::Slot(value.slot + index, Base::Uint));
                    }
                }
            }
            _ => return fail(self),
        }
        let target = ty.base().unwrap_or(Base::Uint);
        for (index, source) in sources.into_iter().enumerate() {
            let out = out + index;
            match source {
                Source::Slot(slot, base) if target == Base::Float => {
                    self.converted(&mut ops, slot, base, Base::Float, out);
                }
                Source::Slot(slot, _) => ops.push(copy(slot, out)),
                Source::Word(word) => {
                    let from = self.word(word);
                    ops.push(copy(from, out));
                }
            }
        }
        Ok(Value {
            ty,
            slot: out,
            constant,
            code: Some(Op::All(ops)),
        })
    }
}

impl Compiler {
    fn declare_variables(&mut self, declaration: &Declaration) -> Result<Option<Op>> {
        let base_ty = self.resolve_type(&declaration.ty)?;
        let storage = declaration.qualifiers.storage;
        let mut codes: Vec<Op> = Vec::new();
        for variable in &declaration.variables {
            self.line = variable.line;
            let mut ty = base_ty.clone();
            if let Some(size) = &declaration.type_array {
                let length = match size {
                    Some(size) => self.array_size(size)?,
                    None => return self.fail("unsized array declaration"),
                };
                ty = self.array_of(ty, length)?;
            }
            let init = match &variable.init {
                Some(init) => Some(self.expression(init)?),
                None => None,
            };
            if let Some(size) = &variable.array {
                let length = match size {
                    Some(size) => self.array_size(size)?,
                    None => match &init {
                        Some(Value {
                            ty: Ty::Array(_, length),
                            ..
                        }) => *length,
                        _ => return self.fail("unsized array declaration"),
                    },
                };
                ty = self.array_of(ty, length)?;
            }
            if matches!(ty, Ty::Void) {
                return self.fail(format!("'{}' : illegal use of type 'void'", variable.name));
            }
            if ty.has_sampler() && !matches!(storage, Storage::Uniform) {
                return self.fail(format!("'{}' : samplers must be uniform", variable.name));
            }
            let slot = self.allocate(ty.slots());
            self.check_memory()?;
            let constant = storage == Storage::Const;
            if let Some(init) = init {
                if init.ty != ty {
                    return self.fail(format!(
                        "'=' : cannot convert from '{}' to '{}'",
                        init.ty.name(),
                        ty.name()
                    ));
                }
                if matches!(
                    storage,
                    Storage::Uniform
                        | Storage::Attribute
                        | Storage::Varying
                        | Storage::In
                        | Storage::Out
                ) {
                    return self.fail(format!(
                        "'{}' : cannot initialize this type of qualifier",
                        variable.name
                    ));
                }
                if constant {
                    let Some(words) = self.evaluate(&init) else {
                        return self.fail(format!(
                            "'{}' : assigning non-constant to 'const'",
                            variable.name
                        ));
                    };
                    for (index, word) in words.iter().enumerate() {
                        for lane in 0..LANES {
                            self.initial[(slot + index) * LANES + lane] = *word;
                        }
                    }
                } else {
                    let size = ty.slots();
                    let from = init.slot;
                    let compute = init.code;
                    codes.extend(compute);
                    // no lane saw the variable before, so all of them may take the value
                    codes.extend((0..size).map(|index| copy(from + index, slot + index)));
                }
            } else if constant {
                return self.fail(format!(
                    "'{}' : variables with qualifier 'const' must be initialized",
                    variable.name
                ));
            }
            let interface = Interface {
                name: variable.name.clone(),
                ty: ty.clone(),
                slot,
                location: declaration.qualifiers.location,
                flat: declaration.qualifiers.flat,
                used: false,
                block: None,
            };
            match (storage, self.stage) {
                (Storage::Uniform, _) => self.uniforms.push(interface),
                (Storage::Attribute, Stage::Vertex) | (Storage::In, Stage::Vertex) => {
                    self.inputs.push(interface)
                }
                (Storage::Varying, Stage::Vertex) | (Storage::Out, _) => {
                    self.outputs.push(interface)
                }
                (Storage::Varying, Stage::Fragment) | (Storage::In, Stage::Fragment) => {
                    self.inputs.push(interface)
                }
                (Storage::Attribute, Stage::Fragment) => {
                    return self.fail("'attribute' : supported in vertex shaders only");
                }
                _ => {}
            }
            self.declare(
                &variable.name,
                Var {
                    ty,
                    slot,
                    storage,
                    constant,
                    builtin_readonly: false,
                },
            )?;
        }
        Ok(all(codes.into_iter().map(Some)))
    }

    fn statements(&mut self, statements: &[Stmt]) -> Result<Option<Op>> {
        let mut codes = Vec::new();
        for statement in statements {
            if let Some(code) = self.statement(statement)? {
                codes.push(code);
            }
        }
        Ok(match codes.len() {
            0 | 1 => codes.pop(),
            _ => Some(Op::Steps(codes)),
        })
    }

    fn condition(&mut self, expr: &Expr) -> Result<Value> {
        let value = self.expression(expr)?;
        if value.ty != BOOL {
            return self.fail("boolean expression expected");
        }
        Ok(value)
    }

    fn statement(&mut self, statement: &Stmt) -> Result<Option<Op>> {
        match statement {
            Stmt::Empty => Ok(None),
            Stmt::Expr(expr) => Ok(self.expression(expr)?.code),
            Stmt::Declare(declaration) => {
                if declaration.variables.is_empty() {
                    if let TypeSpec::Struct(_) = &declaration.ty {
                        self.resolve_type(&declaration.ty)?;
                    }
                    return Ok(None);
                }
                self.declare_variables(declaration)
            }
            Stmt::Block(statements) => {
                self.scopes.push(HashMap::default());
                self.structs.push(HashMap::default());
                let code = self.statements(statements);
                self.scopes.pop();
                self.structs.pop();
                code
            }
            Stmt::If(condition, then, otherwise) => {
                let condition = self.condition(condition)?;
                self.scopes.push(HashMap::default());
                let then = self.statement(then)?;
                self.scopes.pop();
                self.scopes.push(HashMap::default());
                let otherwise = match otherwise {
                    Some(otherwise) => self.statement(otherwise)?,
                    None => None,
                };
                self.scopes.pop();
                let branch = Op::If {
                    test: condition.slot,
                    then: then.map(Box::new),
                    otherwise: otherwise.map(Box::new),
                };
                Ok(all([condition.code, Some(branch)]))
            }
            Stmt::While(condition, body) => self.looping(None, Some(condition), None, body, false),
            Stmt::DoWhile(body, condition) => self.looping(None, Some(condition), None, body, true),
            Stmt::For(init, condition, step, body) => {
                self.scopes.push(HashMap::default());
                let init = match init {
                    Some(init) => self.statement(init)?,
                    None => None,
                };
                let looped = self.looping(init, condition.as_ref(), step.as_ref(), body, false);
                self.scopes.pop();
                looped
            }
            Stmt::Break => {
                if self.loops == 0 && self.switches == 0 {
                    return self.fail(
                        "'break' : break statement only allowed in loops and switch statements",
                    );
                }
                Ok(Some(Op::Break))
            }
            Stmt::Continue => {
                if self.loops == 0 {
                    return self.fail("'continue' : continue statement only allowed in loops");
                }
                Ok(Some(Op::Continue))
            }
            Stmt::Discard => {
                if self.stage != Stage::Fragment {
                    return self.fail("'discard' : supported in fragment shaders only");
                }
                Ok(Some(Op::Discard))
            }
            Stmt::Return(value, line) => {
                self.line = *line;
                let Some((returns, slot)) = self.returns.clone() else {
                    return self.fail("'return' : outside a function");
                };
                let value = match value {
                    Some(value) => Some(self.expression(value)?),
                    None => None,
                };
                match &value {
                    None if returns != Ty::Void => {
                        return self.fail("'return' : non-void function must return a value");
                    }
                    Some(value) if value.ty != returns => {
                        return self.fail("'return' : function return is not matching type");
                    }
                    _ => {}
                }
                let size = returns.slots();
                let (from, compute) = value
                    .map(|value| (value.slot, value.code))
                    .unwrap_or((0, None));
                let leave = Op::Return {
                    from,
                    to: slot,
                    count: size,
                };
                Ok(all([compute, Some(leave)]))
            }
            Stmt::Switch(selector, items) => self.switch(selector, items),
        }
    }

    fn looping(
        &mut self,
        init: Option<Op>,
        condition: Option<&Expr>,
        step: Option<&Expr>,
        body: &Stmt,
        test_after: bool,
    ) -> Result<Option<Op>> {
        let condition = match condition {
            Some(condition) => Some(self.condition(condition)?),
            None => None,
        };
        let step = match step {
            Some(step) => self.expression(step)?.code,
            None => None,
        };
        self.loops += 1;
        self.scopes.push(HashMap::default());
        let body = self.statement(body)?;
        self.scopes.pop();
        self.loops -= 1;
        let looped = Op::Loop {
            test: condition.map(|condition| (condition.slot, condition.code.map(Box::new))),
            step: step.map(Box::new),
            body: body.map(Box::new),
            test_after,
        };
        Ok(all([init, Some(looped)]))
    }

    fn switch(&mut self, selector: &Expr, items: &[SwitchItem]) -> Result<Option<Op>> {
        let selector = self.expression(selector)?;
        if !matches!(selector.ty, Ty::Vec(Base::Int | Base::Uint, 1)) {
            return self
                .fail("'switch' : init-expression in a switch statement must be a scalar integer");
        }
        self.switches += 1;
        self.scopes.push(HashMap::default());
        // each case label and the statements from it to the next
        let mut labels: Vec<(Option<usize>, usize)> = Vec::new();
        let mut bodies: Vec<Option<Op>> = Vec::new();
        for item in items {
            match item {
                SwitchItem::Case(value) => {
                    let value = self.expression(value)?;
                    let Some(words) = self.evaluate(&value) else {
                        return self
                            .fail("'case' : case label must be a constant integer expression");
                    };
                    labels.push((Some(self.word(words[0])), bodies.len()));
                }
                SwitchItem::Default => labels.push((None, bodies.len())),
                SwitchItem::Stmt(statement) => bodies.push(self.statement(statement)?),
            }
        }
        self.scopes.pop();
        self.switches -= 1;
        let switch = Op::Switch {
            selector: selector.slot,
            labels,
            bodies,
        };
        Ok(all([selector.code, Some(switch)]))
    }

    fn function_definition(&mut self, function: &super::parse::Function) -> Result<()> {
        self.line = function.line;
        let returns = self.resolve_type(&function.returns)?;
        let mut parameters = Vec::new();
        for Parameter {
            storage, ty, array, ..
        } in &function.parameters
        {
            let mut ty = self.resolve_type(ty)?;
            if let Some(size) = array {
                let length = self.array_size(size)?;
                ty = self.array_of(ty, length)?;
            }
            parameters.push((ty, *storage));
        }
        if function.name == "main" && (returns != Ty::Void || !parameters.is_empty()) {
            return self.fail("'main' : function must have no parameters and return void");
        }
        let existing = self.functions.get(&function.name).and_then(|overloads| {
            overloads
                .iter()
                .find(|found| {
                    found.parameters.len() == parameters.len()
                        && found
                            .parameters
                            .iter()
                            .zip(&parameters)
                            .all(|((a, ..), (b, _))| a == b)
                })
                .cloned()
        });
        let declared = match existing {
            Some(found) => {
                if found.returns != returns {
                    return self.fail(format!(
                        "'{}' : overloaded functions must have the same return type",
                        function.name
                    ));
                }
                found
            }
            None => {
                let mut slotted = Vec::new();
                for (ty, storage) in &parameters {
                    let slot = self.allocate(ty.slots());
                    self.check_memory()?;
                    slotted.push((ty.clone(), *storage, slot));
                }
                let return_slot = self.allocate(returns.slots());
                self.check_memory()?;
                self.declared.push((function.name.clone(), function.line));
                self.calls.push(Vec::new());
                self.bodies.push(None);
                let made = Arc::new(Function {
                    parameters: slotted,
                    returns: returns.clone(),
                    return_slot,
                    index: self.bodies.len() - 1,
                });
                self.functions
                    .entry(function.name.clone())
                    .or_default()
                    .push(made.clone());
                made
            }
        };
        let Some(body) = &function.body else {
            return Ok(());
        };
        if self.bodies[declared.index].is_some() {
            return self.fail(format!("'{}' : function already has a body", function.name));
        }
        self.scopes.push(HashMap::default());
        self.structs.push(HashMap::default());
        for (parameter, (ty, storage, slot)) in function.parameters.iter().zip(&declared.parameters)
        {
            if let Some(name) = &parameter.name {
                self.declare(
                    name,
                    Var {
                        ty: ty.clone(),
                        slot: *slot,
                        storage: if *storage == Storage::In {
                            Storage::Local
                        } else {
                            *storage
                        },
                        constant: parameter.constant,
                        builtin_readonly: false,
                    },
                )?;
            }
        }
        self.returns = Some((returns, declared.return_slot));
        self.inside = Some(declared.index);
        let code = self.statements(body)?;
        self.inside = None;
        self.returns = None;
        self.scopes.pop();
        self.structs.pop();
        let code: Op = match code {
            Some(code) => code,
            None => Op::Steps(Vec::new()),
        };
        self.bodies[declared.index] = Some(code);
        Ok(())
    }

    // every function after those it calls, or a failure where one leads back to itself
    fn call_order(&mut self) -> Result<Vec<usize>> {
        let mut callers = vec![Vec::new(); self.calls.len()];
        for (caller, callees) in self.calls.iter().enumerate() {
            callees
                .iter()
                .for_each(|&callee| callers[callee].push(caller));
        }
        let mut waiting: Vec<usize> = self.calls.iter().map(Vec::len).collect();
        let mut order: Vec<usize> = (0..waiting.len()).filter(|&at| waiting[at] == 0).collect();
        let mut next = 0;
        while let Some(&callee) = order.get(next) {
            next += 1;
            for &caller in &callers[callee] {
                waiting[caller] -= 1;
                if waiting[caller] == 0 {
                    order.push(caller);
                }
            }
        }
        // each function left calls another left, so following them ends up on a cycle
        let left = |callees: &[usize]| callees.iter().copied().find(|&at| waiting[at] > 0);
        if let Some(mut at) = (0..waiting.len()).find(|&at| waiting[at] > 0) {
            for _ in 0..waiting.len() {
                at = left(&self.calls[at]).unwrap_or(at);
            }
            let (name, line) = self.declared[at].clone();
            self.line = line;
            return self.fail(format!("'{name}' : recursive function call"));
        }
        Ok(order)
    }

    fn builtin_variables(&mut self) {
        let add = |compiler: &mut Compiler, name: &'static str, ty: Ty, readonly: bool| {
            let slot = compiler.allocate(ty.slots());
            compiler.builtins.insert(name, slot);
            compiler.scopes[0].insert(
                name.to_string(),
                Var {
                    ty,
                    slot,
                    storage: Storage::Local,
                    constant: false,
                    builtin_readonly: readonly,
                },
            );
        };
        match self.stage {
            Stage::Vertex => {
                add(self, "gl_Position", Ty::Vec(Base::Float, 4), false);
                add(self, "gl_PointSize", FLOAT, false);
                if self.version >= 300 {
                    add(self, "gl_VertexID", INT, true);
                    add(self, "gl_InstanceID", INT, true);
                }
            }
            Stage::Fragment => {
                add(self, "gl_FragCoord", Ty::Vec(Base::Float, 4), true);
                add(self, "gl_FrontFacing", BOOL, true);
                add(self, "gl_PointCoord", Ty::Vec(Base::Float, 2), true);
                if self.version >= 300 {
                    add(self, "gl_FragDepth", FLOAT, false);
                } else {
                    add(self, "gl_FragColor", Ty::Vec(Base::Float, 4), false);
                    let draw_buffers = if self
                        .extensions
                        .iter()
                        .any(|name| name == "GL_EXT_draw_buffers")
                    {
                        8
                    } else {
                        1
                    };
                    add(
                        self,
                        "gl_FragData",
                        Ty::Array(Box::new(Ty::Vec(Base::Float, 4)), draw_buffers),
                        false,
                    );
                    if self
                        .extensions
                        .iter()
                        .any(|name| name == "GL_EXT_frag_depth")
                    {
                        add(self, "gl_FragDepthEXT", FLOAT, false);
                    }
                }
            }
        }
        let limits: [(&str, u32); 9] = [
            ("gl_MaxVertexAttribs", 16),
            ("gl_MaxVertexUniformVectors", 4096),
            ("gl_MaxVaryingVectors", 30),
            ("gl_MaxVertexTextureImageUnits", 16),
            ("gl_MaxCombinedTextureImageUnits", 32),
            ("gl_MaxTextureImageUnits", 16),
            ("gl_MaxFragmentUniformVectors", 1024),
            ("gl_MaxDrawBuffers", 8),
            ("gl_MinProgramTexelOffset", (-8_i32) as u32),
        ];
        for (name, value) in limits {
            let constant = self.constant(INT, &[value]);
            self.scopes[0].insert(
                name.to_string(),
                Var {
                    ty: INT,
                    slot: constant.slot,
                    storage: Storage::Const,
                    constant: true,
                    builtin_readonly: true,
                },
            );
        }
    }
}

// compiles a shader's source into a module, or fails with an info log in the style drivers
// write
pub(crate) fn compile(source: &str, stage: Stage, extensions_allowed: &[&str]) -> Result<Module> {
    let preprocessed = super::lex::preprocess(source, extensions_allowed)
        .map_err(|message| format!("ERROR: 0:{message}\n"))?;
    let mut parser = super::parse::Parser::new(preprocessed.tokens);
    let externals = parser
        .translation_unit()
        .map_err(|message| format!("ERROR: 0:{message}\n"))?;
    let mut compiler = Compiler {
        stage,
        version: preprocessed.version,
        extensions: preprocessed.extensions,
        initial: Vec::new(),
        scopes: vec![HashMap::default()],
        functions: HashMap::default(),
        declared: Vec::new(),
        calls: Vec::new(),
        bodies: Vec::new(),
        inside: None,
        copied: 0,
        structs: vec![HashMap::default()],
        returns: None,
        loops: 0,
        switches: 0,
        inputs: Vec::new(),
        outputs: Vec::new(),
        uniforms: Vec::new(),
        builtins: HashMap::default(),
        used_builtins: Vec::new(),
        line: 1,
        words: HashMap::default(),
    };
    compiler.builtin_variables();
    compiler.scopes.push(HashMap::default());
    let mut global_code: Vec<Op> = Vec::new();
    let result: Result<()> = (|| {
        for external in &externals {
            match external {
                External::Function(function) => compiler.function_definition(function)?,
                External::Declare(declaration) => {
                    if declaration.variables.is_empty() {
                        if let TypeSpec::Struct(_) = &declaration.ty {
                            compiler.resolve_type(&declaration.ty)?;
                        }
                        continue;
                    }
                    if matches!(declaration.qualifiers.storage, Storage::In | Storage::Out)
                        && compiler.version < 300
                    {
                        return compiler.fail("'in'/'out' qualifiers on globals need GLSL ES 3.00");
                    }
                    if matches!(
                        declaration.qualifiers.storage,
                        Storage::Attribute | Storage::Varying
                    ) && compiler.version >= 300
                    {
                        return compiler
                            .fail("'attribute'/'varying' are not allowed in GLSL ES 3.00");
                    }
                    if let Some(code) = compiler.declare_variables(declaration)? {
                        global_code.push(code);
                    }
                }
                External::Block(block) => compiler.uniform_block(block)?,
            }
        }
        Ok(())
    })();
    result.map_err(|message| format!("{message}\n"))?;
    let main = compiler
        .functions
        .get("main")
        .and_then(|overloads| overloads.first().cloned())
        .filter(|main| compiler.bodies[main.index].is_some());
    let Some(main) = main else {
        return Err("ERROR: 0:0: 'main' : function not defined\n".into());
    };
    let (ones, zero) = (compiler.word(u32::MAX), compiler.word(0));
    let order = compiler
        .call_order()
        .map_err(|message| format!("{message}\n"))?;
    let functions = code::Functions::new(std::mem::take(&mut compiler.bodies), &order);
    global_code.push(Op::User(main.index));
    let slots = compiler.initial.len() / LANES;
    let Some(mut program) = code::lower(&Op::All(global_code), &functions, slots, ones, zero)
    else {
        return Err("ERROR: 0:0: 'main' : shader too complex\n".into());
    };
    let mut kept = code::Slots::new(program.slots);
    let mut varying = code::Slots::new(program.slots);
    for var in compiler
        .builtins
        .keys()
        .filter_map(|name| compiler.scopes[0].get(*name))
    {
        (var.slot..var.slot + var.ty.slots()).for_each(|slot| {
            kept.insert(slot);
            varying.insert(slot);
        });
    }
    for output in &compiler.outputs {
        (output.slot..output.slot + output.ty.slots()).for_each(|slot| kept.insert(slot));
    }
    for input in &compiler.inputs {
        (input.slot..input.slot + input.ty.slots()).for_each(|slot| varying.insert(slot));
    }
    program.settle(&kept, &varying);
    Ok(Module {
        used_builtins: compiler.used_builtins,
        extensions: compiler.extensions,
        version: compiler.version,
        program,
        native: OnceLock::new(),
        kept,
        initial: compiler.initial,
        inputs: compiler.inputs,
        outputs: compiler.outputs,
        uniforms: compiler.uniforms,
        builtins: compiler.builtins,
    })
}

impl Compiler {
    fn note_reference(&mut self, slot: usize) {
        if let Some(interface) = self
            .inputs
            .iter_mut()
            .chain(self.uniforms.iter_mut())
            .chain(self.outputs.iter_mut())
            .find(|interface| interface.slot == slot)
        {
            interface.used = true;
        }
        if let Some((&name, _)) = self.builtins.iter().find(|(_, found)| **found == slot)
            && !self.used_builtins.contains(&name)
        {
            self.used_builtins.push(name);
        }
    }

    // a uniform block: its members become uniforms, under the instance name when it has one
    fn uniform_block(&mut self, block: &super::parse::Block) -> Result<()> {
        if block.storage != Storage::Uniform {
            return self.fail("only uniform blocks are supported");
        }
        let mut fields = Vec::new();
        for (ty, name, array) in &block.members {
            let mut ty = self.resolve_type(ty)?;
            if let Some(size) = array {
                let length = self.array_size(size)?;
                ty = self.array_of(ty, length)?;
            }
            fields.push((name.clone(), ty));
        }
        match &block.instance {
            Some((instance, _)) => {
                let ty = Ty::Struct(self.structure(block.name.clone(), fields)?);
                let slot = self.allocate(ty.slots());
                self.check_memory()?;
                self.uniforms.push(Interface {
                    name: instance.clone(),
                    ty: ty.clone(),
                    slot,
                    location: None,
                    flat: false,
                    used: false,
                    block: Some(block.name.as_str().into()),
                });
                self.declare(
                    instance,
                    Var {
                        ty,
                        slot,
                        storage: Storage::Uniform,
                        constant: false,
                        builtin_readonly: false,
                    },
                )
            }
            None => {
                for (name, ty) in fields {
                    let slot = self.allocate(ty.slots());
                    self.check_memory()?;
                    self.uniforms.push(Interface {
                        name: name.clone(),
                        ty: ty.clone(),
                        slot,
                        location: None,
                        flat: false,
                        used: false,
                        block: Some(block.name.as_str().into()),
                    });
                    self.declare(
                        &name,
                        Var {
                            ty,
                            slot,
                            storage: Storage::Uniform,
                            constant: false,
                            builtin_readonly: false,
                        },
                    )?;
                }
                Ok(())
            }
        }
    }
}
