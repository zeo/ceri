// ArrayBuffer, the typed array views over it and DataView: views share one byte buffer and
// read and write elements in little-endian order with the spec's numeric conversions

use super::arrays::ArrayMethod;
use super::object::{ArrayIteration, ArrayIterationKind, JsObject, ObjectClass, new_object};
use super::operations::is_callable;
use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ElementKind {
    Int8,
    Uint8,
    Uint8Clamped,
    Int16,
    Uint16,
    Int32,
    Uint32,
    Float16,
    Float32,
    Float64,
    BigInt64,
    BigUint64,
}

pub(super) const ELEMENT_KINDS: &[(ElementKind, &str)] = &[
    (ElementKind::Int8, "Int8Array"),
    (ElementKind::Uint8, "Uint8Array"),
    (ElementKind::Uint8Clamped, "Uint8ClampedArray"),
    (ElementKind::Int16, "Int16Array"),
    (ElementKind::Uint16, "Uint16Array"),
    (ElementKind::Int32, "Int32Array"),
    (ElementKind::Uint32, "Uint32Array"),
    (ElementKind::Float16, "Float16Array"),
    (ElementKind::Float32, "Float32Array"),
    (ElementKind::Float64, "Float64Array"),
    (ElementKind::BigInt64, "BigInt64Array"),
    (ElementKind::BigUint64, "BigUint64Array"),
];

impl ElementKind {
    pub(super) fn size(self) -> usize {
        match self {
            ElementKind::Int8 | ElementKind::Uint8 | ElementKind::Uint8Clamped => 1,
            ElementKind::Int16 | ElementKind::Uint16 | ElementKind::Float16 => 2,
            ElementKind::Int32 | ElementKind::Uint32 | ElementKind::Float32 => 4,
            ElementKind::Float64 | ElementKind::BigInt64 | ElementKind::BigUint64 => 8,
        }
    }

    pub(super) fn name(self) -> &'static str {
        ELEMENT_KINDS
            .iter()
            .find(|(kind, _)| *kind == self)
            .map_or("TypedArray", |(_, name)| name)
    }

    pub(super) fn is_bigint(self) -> bool {
        matches!(self, ElementKind::BigInt64 | ElementKind::BigUint64)
    }

    // an element as a script value: a Number, or a BigInt for the 64-bit integer kinds
    pub(super) fn read_value(self, bytes: &[u8]) -> Value {
        let word = || u64::from_le_bytes(bytes[..8].try_into().expect("eight bytes"));
        match self {
            ElementKind::BigInt64 => {
                Value::BigInt(Rc::new(super::bigint::BigInt::from_i64(word() as i64)))
            }
            ElementKind::BigUint64 => {
                Value::BigInt(Rc::new(super::bigint::BigInt::from_u64(word())))
            }
            numeric => Value::Number(numeric.read(bytes)),
        }
    }

    // the bytes for a value already converted to a Number or, for the 64-bit kinds, a BigInt
    pub(super) fn encode_value(self, value: &Value) -> Vec<u8> {
        match (self, value) {
            (ElementKind::BigInt64 | ElementKind::BigUint64, Value::BigInt(value)) => {
                value.to_u64().to_le_bytes().to_vec()
            }
            (kind, Value::Number(number)) => kind.encode(*number),
            (kind, _) => vec![0; kind.size()],
        }
    }

    pub(super) fn read(self, bytes: &[u8]) -> f64 {
        match self {
            ElementKind::Int8 => f64::from(bytes[0] as i8),
            ElementKind::Uint8 | ElementKind::Uint8Clamped => f64::from(bytes[0]),
            ElementKind::Int16 => f64::from(i16::from_le_bytes([bytes[0], bytes[1]])),
            ElementKind::Uint16 => f64::from(u16::from_le_bytes([bytes[0], bytes[1]])),
            ElementKind::Int32 => f64::from(i32::from_le_bytes(
                bytes[..4].try_into().expect("four bytes"),
            )),
            ElementKind::Uint32 => f64::from(u32::from_le_bytes(
                bytes[..4].try_into().expect("four bytes"),
            )),
            ElementKind::Float16 => half_value(u16::from_le_bytes([bytes[0], bytes[1]])),
            ElementKind::Float32 => f64::from(f32::from_le_bytes(
                bytes[..4].try_into().expect("four bytes"),
            )),
            ElementKind::Float64 => f64::from_le_bytes(bytes[..8].try_into().expect("eight bytes")),
            ElementKind::BigInt64 => {
                i64::from_le_bytes(bytes[..8].try_into().expect("eight bytes")) as f64
            }
            ElementKind::BigUint64 => {
                u64::from_le_bytes(bytes[..8].try_into().expect("eight bytes")) as f64
            }
        }
    }

    // the element bytes for a number, with ToInt8 and friends or clamping
    pub(super) fn encode(self, number: f64) -> Vec<u8> {
        self.encode_word(number)[..self.size()].to_vec()
    }

    // the same bytes at the front of a word
    fn encode_word(self, number: f64) -> [u8; 8] {
        let integer = |number: f64| -> u64 {
            if number.abs() < 9_007_199_254_740_992.0 {
                number as i64 as u64
            } else if number.is_finite() {
                (number.trunc() as i128).rem_euclid(1 << 32) as u64
            } else {
                0
            }
        };
        let bits = match self {
            ElementKind::Int8
            | ElementKind::Uint8
            | ElementKind::Int16
            | ElementKind::Uint16
            | ElementKind::Int32
            | ElementKind::Uint32 => integer(number),
            ElementKind::Uint8Clamped => {
                if number.is_nan() {
                    0
                } else {
                    // round half to even, then clamp
                    let clamped = number.clamp(0.0, 255.0);
                    let floor = clamped.floor();
                    let difference = clamped - floor;
                    if difference > 0.5 || (difference == 0.5 && floor % 2.0 != 0.0) {
                        floor as u64 + 1
                    } else {
                        floor as u64
                    }
                }
            }
            ElementKind::Float16 => u64::from(half_bits(number)),
            ElementKind::Float32 => u64::from((number as f32).to_bits()),
            ElementKind::Float64 => number.to_bits(),
            ElementKind::BigInt64 | ElementKind::BigUint64 => number as i64 as u64,
        };
        bits.to_le_bytes()
    }
}

// binary16 bits for a number, rounded once to the nearest half with ties to even
pub(super) fn half_bits(number: f64) -> u16 {
    if number.is_nan() {
        return 0x7e00;
    }
    let rounded = super::numbers::f16_round(number);
    let sign = if rounded.is_sign_negative() {
        0x8000
    } else {
        0
    };
    let magnitude = rounded.abs();
    if magnitude.is_infinite() {
        return sign | 0x7c00;
    }
    if magnitude < 2f64.powi(-14) {
        // subnormal halves are whole multiples of 2^-24
        return sign | (magnitude * 2f64.powi(24)) as u16;
    }
    let bits = magnitude.to_bits();
    let exponent = ((bits >> 52) & 0x7ff) as i32 - 1023;
    sign | (((exponent + 15) as u16) << 10) | ((bits >> 42) & 0x3ff) as u16
}

pub(super) fn half_value(bits: u16) -> f64 {
    let sign = if bits & 0x8000 != 0 { -1.0 } else { 1.0 };
    let exponent = i32::from((bits >> 10) & 0x1f);
    let fraction = f64::from(bits & 0x3ff);
    sign * match exponent {
        0 => fraction * 2f64.powi(-24),
        31 if fraction == 0.0 => f64::INFINITY,
        31 => f64::NAN,
        _ => (1.0 + fraction / 1024.0) * 2f64.powi(exponent - 15),
    }
}

// CanonicalNumericIndexString: a key that is the text of a number, such as "1", "-0" or
// "1.5", which a typed array answers itself instead of looking along its prototypes
pub(super) fn canonical_numeric_index(key: &str) -> Option<f64> {
    if key == "-0" {
        return Some(-0.0);
    }
    if super::object::is_symbol_key(key) {
        return None;
    }
    let number = super::operations::string_to_number(key);
    (super::operations::number_to_string(number) == key).then_some(number)
}

// the element a numeric key names, none when it is not a valid integer index
pub(super) fn valid_index(array: &TypedArrayData, number: f64) -> Option<usize> {
    let whole = number.fract() == 0.0 && !(number == 0.0 && number.is_sign_negative());
    (whole && number >= 0.0 && number < element_count(array) as f64).then_some(number as usize)
}

// the bytes a view covers now: a tracking view follows its buffer's length, and a view whose
// buffer was detached or shrank past it is out of bounds
pub(super) fn view_range(
    buffer: &ByteBuffer,
    start: usize,
    end: usize,
    tracking: bool,
    size: usize,
) -> Option<(usize, usize)> {
    if buffer.detached {
        return None;
    }
    let length = buffer.len();
    if tracking {
        (start <= length).then(|| (start, start + (length - start) / size * size))
    } else {
        (end <= length).then_some((start, end))
    }
}

pub(super) fn typed_range(array: &TypedArrayData) -> Option<(usize, usize)> {
    view_range(
        &array.buffer.borrow(),
        array.start,
        array.end,
        array.tracking,
        array.kind.size(),
    )
}

pub(super) fn byte_range(array: &TypedArrayData) -> std::ops::Range<usize> {
    typed_range(array).map_or(0..0, |(start, end)| start..end)
}

pub(super) fn element_count(array: &TypedArrayData) -> usize {
    byte_range(array).len() / array.kind.size()
}

pub(super) fn read_element(array: &TypedArrayData, index: usize) -> Option<Value> {
    if index >= element_count(array) {
        return None;
    }
    let size = array.kind.size();
    let offset = array.start + index * size;
    let buffer = array.buffer.borrow();
    match buffer.bytes.get(offset..offset + size) {
        Some(bytes) => Some(array.kind.read_value(bytes)),
        None => buffer
            .read_word(offset, size)
            .map(|word| array.kind.read_value(&word[..size])),
    }
}

pub(super) fn write_element(array: &TypedArrayData, index: usize, value: &Value) {
    if index >= element_count(array) {
        return;
    }
    let size = array.kind.size();
    let offset = array.start + index * size;
    let word = match (array.kind, value) {
        (ElementKind::BigInt64 | ElementKind::BigUint64, Value::BigInt(value)) => {
            value.to_u64().to_le_bytes()
        }
        (kind, Value::Number(number)) => kind.encode_word(*number),
        _ => [0; 8],
    };
    let bytes = &word[..size];
    let mut buffer = array.buffer.borrow_mut();
    match buffer.bytes.get_mut(offset..offset + size) {
        Some(slot) => slot.copy_from_slice(bytes),
        None => {
            buffer.write(offset, bytes);
        }
    }
}

// where the element a whole number names begins in the bytes a buffer keeps itself, none for
// one that is elsewhere or missing
#[inline(always)]
fn held_place(array: &TypedArrayData, buffer: &ByteBuffer, number: f64) -> Option<usize> {
    let index = number as usize;
    let end = match array.tracking {
        true => buffer.bytes.len(),
        false => array.end,
    };
    let offset = index
        .checked_mul(array.kind.size())?
        .checked_add(array.start)?;
    let inside = index as f64 == number
        && !buffer.detached
        && end <= buffer.bytes.len()
        && offset
            .checked_add(array.kind.size())
            .is_some_and(|after| after <= end);
    inside.then_some(offset)
}

// an element that is a Number, where the common case needs no more than a load
#[cfg(all(
    target_arch = "x86_64",
    any(target_os = "windows", target_os = "linux")
))]
#[inline]
pub(super) fn held_number(array: &TypedArrayHandle, number: f64) -> Option<f64> {
    let array = array.borrow();
    let buffer = array.buffer.borrow();
    let offset = held_place(&array, &buffer, number)?;
    (!array.kind.is_bigint()).then(|| array.kind.read(&buffer.bytes[offset..]))
}

// writes such an element of a buffer that may change, and says whether it did
#[cfg(all(
    target_arch = "x86_64",
    any(target_os = "windows", target_os = "linux")
))]
#[inline]
pub(super) fn hold_number(array: &TypedArrayHandle, number: f64, value: f64) -> bool {
    let array = array.borrow();
    let mut buffer = array.buffer.borrow_mut();
    let Some(offset) = held_place(&array, &buffer, number) else {
        return false;
    };
    if array.kind.is_bigint() {
        return false;
    }
    let size = array.kind.size();
    let word = array.kind.encode_word(value);
    buffer.bytes[offset..offset + size].copy_from_slice(&word[..size]);
    true
}

// the element a whole number names, None for any other number
pub(super) fn plain_read(array: &TypedArrayData, number: f64) -> Option<Value> {
    (number >= 0.0 && number.fract() == 0.0)
        .then(|| read_element(array, number as usize).unwrap_or(Value::Undefined))
}

pub(super) fn elements(array: &TypedArrayData) -> Vec<Value> {
    (0..element_count(array))
        .filter_map(|index| read_element(array, index))
        .collect()
}

pub(super) fn uint8_array(bytes: Vec<u8>) -> Value {
    let length = bytes.len();
    new_typed(
        ElementKind::Uint8,
        Rc::new(RefCell::new(bytes.into())),
        0,
        length,
    )
}

pub(super) fn new_typed(kind: ElementKind, buffer: BytesHandle, start: usize, end: usize) -> Value {
    Value::TypedArray(Rc::new(RefCell::new(TypedArrayData {
        buffer,
        start,
        end,
        tracking: false,
        kind,
        object: None,
    })))
}

#[derive(Clone, Copy, Debug)]
pub(super) enum TypedMethod {
    Constructor(ElementKind),
    AbstractConstructor,
    From,
    Of,
    Buffer,
    ByteLength,
    ByteOffset,
    Length,
    Set,
    Subarray,
    Values,
    Keys,
    Entries,
    ToStringTag,
    // array algorithms run over a copy of the elements
    Read(ArrayMethod),
    // array algorithms whose result becomes a typed array of the same kind
    Derive(ArrayMethod),
    // array algorithms that rewrite the elements in place
    Mutate(ArrayMethod),
    BufferConstructor,
    BufferIsView,
    BufferByteLength,
    BufferMaxByteLength,
    BufferResizable,
    BufferDetached,
    BufferImmutable,
    BufferResize,
    // transfer when true keeps the buffer resizable, transferToFixedLength when false
    BufferTransfer(bool),
    BufferTransferImmutable,
    BufferSlice,
    BufferSliceImmutable,
    SharedBufferConstructor,
    SharedBufferByteLength,
    SharedBufferMaxByteLength,
    SharedBufferGrowable,
    SharedBufferGrow,
    SharedBufferSlice,
    ViewConstructor,
    ViewBuffer,
    ViewByteLength,
    ViewByteOffset,
    ViewGet(ElementKind),
    ViewSet(ElementKind),
    // the base64 and hex methods only Uint8Array has
    Text(super::base64::TextMethod),
}

pub(super) const TYPED_METHODS: &[(&str, TypedMethod, u32)] = &[
    ("set", TypedMethod::Set, 1),
    ("subarray", TypedMethod::Subarray, 2),
    ("keys", TypedMethod::Keys, 0),
    ("entries", TypedMethod::Entries, 0),
    ("at", TypedMethod::Read(ArrayMethod::At), 1),
    ("every", TypedMethod::Read(ArrayMethod::Every), 1),
    ("find", TypedMethod::Read(ArrayMethod::Find), 1),
    ("findIndex", TypedMethod::Read(ArrayMethod::FindIndex), 1),
    ("findLast", TypedMethod::Read(ArrayMethod::FindLast), 1),
    (
        "findLastIndex",
        TypedMethod::Read(ArrayMethod::FindLastIndex),
        1,
    ),
    ("forEach", TypedMethod::Read(ArrayMethod::ForEach), 1),
    ("includes", TypedMethod::Read(ArrayMethod::Includes), 1),
    ("indexOf", TypedMethod::Read(ArrayMethod::IndexOf), 1),
    ("join", TypedMethod::Read(ArrayMethod::Join), 1),
    (
        "lastIndexOf",
        TypedMethod::Read(ArrayMethod::LastIndexOf),
        1,
    ),
    ("reduce", TypedMethod::Read(ArrayMethod::Reduce), 1),
    (
        "reduceRight",
        TypedMethod::Read(ArrayMethod::ReduceRight),
        1,
    ),
    ("some", TypedMethod::Read(ArrayMethod::Some), 1),
    (
        "toLocaleString",
        TypedMethod::Read(ArrayMethod::ToLocaleString),
        0,
    ),
    ("filter", TypedMethod::Derive(ArrayMethod::Filter), 1),
    ("map", TypedMethod::Derive(ArrayMethod::Map), 1),
    ("slice", TypedMethod::Derive(ArrayMethod::Slice), 2),
    (
        "toReversed",
        TypedMethod::Derive(ArrayMethod::ToReversed),
        0,
    ),
    ("toSorted", TypedMethod::Derive(ArrayMethod::ToSorted), 1),
    ("with", TypedMethod::Derive(ArrayMethod::With), 2),
    (
        "copyWithin",
        TypedMethod::Mutate(ArrayMethod::CopyWithin),
        2,
    ),
    ("fill", TypedMethod::Mutate(ArrayMethod::Fill), 1),
    ("reverse", TypedMethod::Mutate(ArrayMethod::Reverse), 0),
    ("sort", TypedMethod::Mutate(ArrayMethod::Sort), 1),
];

pub(super) const VIEW_ACCESSORS: &[(&str, ElementKind)] = &[
    ("Int8", ElementKind::Int8),
    ("Uint8", ElementKind::Uint8),
    ("Int16", ElementKind::Int16),
    ("Uint16", ElementKind::Uint16),
    ("Int32", ElementKind::Int32),
    ("Uint32", ElementKind::Uint32),
    ("Float16", ElementKind::Float16),
    ("Float32", ElementKind::Float32),
    ("Float64", ElementKind::Float64),
    ("BigInt64", ElementKind::BigInt64),
    ("BigUint64", ElementKind::BigUint64),
];

fn argument(arguments: &[Value], index: usize) -> Value {
    arguments.get(index).cloned().unwrap_or(Value::Undefined)
}

// a relative offset argument clamped into 0..=length
fn relative(value: f64, length: usize) -> usize {
    let length = length as f64;
    (if value < 0.0 {
        (length + value).max(0.0)
    } else {
        value.min(length)
    }) as usize
}

// zeroed bytes, or none where there is no memory for them, which a page may ask for and live
fn zeroed_bytes(length: usize) -> Option<Vec<u8>> {
    if length == 0 {
        return Some(Vec::new());
    }
    let layout = std::alloc::Layout::array::<u8>(length).ok()?;
    // safety: the layout is not empty
    let start = unsafe { std::alloc::alloc_zeroed(layout) };
    // safety: the allocator a Vec takes its memory from made this block, all of it written
    (!start.is_null()).then(|| unsafe { Vec::from_raw_parts(start, length, length) })
}

impl ScriptRuntime {
    fn this_typed(&mut self, this: &Value) -> Result<TypedArrayHandle, ScriptError> {
        match this {
            Value::TypedArray(array) => Ok(array.clone()),
            _ => Err(self.type_error("this is not a typed array")),
        }
    }

    // ValidateTypedArray: a typed array whose buffer is detached or too short throws
    fn valid_typed(&mut self, value: &Value) -> Result<TypedArrayHandle, ScriptError> {
        let array = self.this_typed(value)?;
        if typed_range(&array.borrow()).is_none() {
            return Err(self.type_error(
                "Cannot perform this operation on a typed array whose buffer is detached or out of bounds",
            ));
        }
        Ok(array)
    }

    fn valid_typed_write(&mut self, value: &Value) -> Result<TypedArrayHandle, ScriptError> {
        let array = self.this_typed(value)?;
        if self.is_immutable_buffer(&array.borrow().buffer) {
            return Err(
                self.type_error("Cannot modify a typed array backed by an immutable ArrayBuffer")
            );
        }
        if typed_range(&array.borrow()).is_none() {
            return Err(self.type_error(
                "Cannot perform this operation on a typed array whose buffer is detached or out of bounds",
            ));
        }
        Ok(array)
    }

    fn this_array_buffer(&mut self, this: &Value) -> Result<BytesHandle, ScriptError> {
        match this {
            Value::Bytes(buffer) if !self.is_shared_buffer(buffer) => Ok(buffer.clone()),
            _ => Err(self.type_error("this is not an ArrayBuffer")),
        }
    }

    fn this_shared_buffer(&mut self, this: &Value) -> Result<BytesHandle, ScriptError> {
        match this {
            Value::Bytes(buffer) if self.is_shared_buffer(buffer) => Ok(buffer.clone()),
            _ => Err(self.type_error("this is not a SharedArrayBuffer")),
        }
    }

    // to index: integer in 0..=2^53-1
    fn coerce_index_u64(&mut self, value: Value, label: &str) -> Result<u64, ScriptError> {
        let number = match value {
            Value::Undefined => 0.0,
            other => self.coerce_number(other)?,
        };
        let number = if number.is_nan() { 0.0 } else { number.trunc() };
        if number < 0.0 || number > 9_007_199_254_740_991.0 {
            return Err(self.range_error(format!("Invalid {label}")));
        }
        Ok(number as u64)
    }

    fn allocate_u64(&mut self, bytes: u64) -> Result<BytesHandle, ScriptError> {
        let zeroed = (bytes <= MAX_TYPED_ARRAY_BYTES as u64)
            .then(|| zeroed_bytes(bytes as usize))
            .flatten();
        match zeroed {
            Some(zeroed) => Ok(Rc::new(RefCell::new(zeroed.into()))),
            None => Err(self.range_error("Array buffer allocation failed")),
        }
    }

    // a SharedArrayBuffer's store is made at its maximum, since its bytes may never move
    fn allocate_shared(
        &mut self,
        bytes: u64,
        max: Option<usize>,
    ) -> Result<BytesHandle, ScriptError> {
        let store = (bytes <= MAX_TYPED_ARRAY_BYTES as u64)
            .then(|| SharedBytes::new(bytes as usize, max.unwrap_or(bytes as usize)))
            .flatten();
        match store {
            Some(store) => Ok(Rc::new(RefCell::new(ByteBuffer::shared(store, max, None)))),
            None => Err(self.range_error("Array buffer allocation failed")),
        }
    }

    fn allocate(&mut self, bytes: usize) -> Result<BytesHandle, ScriptError> {
        self.allocate_u64(bytes as u64)
    }

    fn species_constructor(
        &mut self,
        object: &Value,
        default: super::object::ObjectHandle,
    ) -> Result<Value, ScriptError> {
        let constructor = self.get_property(object, "constructor")?;
        if matches!(constructor, Value::Undefined) {
            return Ok(Value::Object(default));
        }
        if super::operations::is_primitive(&constructor) {
            return Err(self.type_error("constructor property is not an object"));
        }
        let species = self.get_property(&constructor, symbol_key!(species))?;
        if matches!(species, Value::Undefined | Value::Null) {
            return Ok(Value::Object(default));
        }
        if !Self::is_constructor(&species) {
            return Err(self.type_error("Symbol.species is not a constructor"));
        }
        Ok(species)
    }

    fn typed_array_create(
        &mut self,
        constructor: Value,
        arguments: Vec<Value>,
        for_write: bool,
    ) -> Result<Value, ScriptError> {
        let made = self.construct(constructor, arguments.clone(), None)?;
        let ta = if for_write {
            self.valid_typed_write(&made)?
        } else {
            self.valid_typed(&made)?
        };
        if arguments.len() == 1
            && let Value::Number(expected) = arguments[0]
            && (element_count(&ta.borrow()) as f64) < expected
        {
            return Err(self.type_error("Derived TypedArray constructor created too small array"));
        }
        Ok(made)
    }

    fn typed_array_species_create(
        &mut self,
        exemplar: &Value,
        kind: ElementKind,
        arguments: Vec<Value>,
        for_write: bool,
    ) -> Result<Value, ScriptError> {
        let index = ELEMENT_KINDS
            .iter()
            .position(|(candidate, _)| *candidate == kind)
            .unwrap_or(0);
        let default = self.intrinsics.typed_constructors[index].clone();
        let constructor = self.species_constructor(exemplar, default)?;
        let made = self.typed_array_create(constructor, arguments, for_write)?;
        if let Value::TypedArray(ta) = &made
            && ta.borrow().kind.is_bigint() != kind.is_bigint()
        {
            return Err(self
                .type_error("Derived TypedArray constructor returned incompatible content type"));
        }
        Ok(made)
    }

    // a typed array of a kind filled from a list of numbers
    fn typed_from_values(
        &mut self,
        kind: ElementKind,
        values: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        let buffer = self.allocate(values.len() * kind.size())?;
        let length = values.len() * kind.size();
        let array = TypedArrayData {
            buffer,
            start: 0,
            end: length,
            tracking: false,
            kind,
            object: None,
        };
        for (index, value) in values.into_iter().enumerate() {
            let converted = self.typed_element_value(kind, value)?;
            write_element(&array, index, &converted);
        }
        Ok(Value::TypedArray(Rc::new(RefCell::new(array))))
    }

    // ToNumber, or ToBigInt for the 64-bit integer kinds
    pub(super) fn typed_element_value(
        &mut self,
        kind: ElementKind,
        value: Value,
    ) -> Result<Value, ScriptError> {
        Ok(if kind.is_bigint() {
            Value::BigInt(self.coerce_bigint(value)?)
        } else {
            Value::Number(self.coerce_number(value)?)
        })
    }

    pub(super) fn typed_get(&self, array: &TypedArrayHandle, key: &str) -> Option<Value> {
        let index = super::object::array_index(key)?;
        Some(read_element(&array.borrow(), index as usize).unwrap_or(Value::Undefined))
    }

    pub(super) fn typed_set(
        &mut self,
        array: &TypedArrayHandle,
        index: usize,
        value: Value,
    ) -> Result<(), ScriptError> {
        let kind = array.borrow().kind;
        let converted = self.typed_element_value(kind, value)?;
        write_element(&array.borrow(), index, &converted);
        Ok(())
    }

    fn apply_typed_prototype(
        &self,
        made: &Value,
        prototype: super::object::ObjectHandle,
        default_proto: &super::object::ObjectHandle,
    ) {
        if (self.active_realm != 0
            || !super::object::ObjectHandle::ptr_eq(&prototype, default_proto))
            && let Value::TypedArray(array) = made
        {
            super::typed_object(array)
                .borrow_mut()
                .set_prototype(Some(prototype));
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_typed_ctor(
        &mut self,
        kind: ElementKind,
        arguments: Vec<Value>,
        new_target: Option<Value>,
    ) -> Result<Value, ScriptError> {
        let Some(nt) = new_target else {
            return Err(self.type_error(format!("Constructor {} requires 'new'", kind.name())));
        };
        let proto_index = ELEMENT_KINDS
            .iter()
            .position(|(candidate, _)| *candidate == kind)
            .unwrap_or(0);
        let default_proto = self.intrinsics.typed_prototypes[proto_index].clone();
        let first = argument(&arguments, 0);
        match &first {
            Value::Bytes(buffer) => {
                let prototype = self.prototype_from_constructor_or(&nt, &default_proto)?;
                let offset =
                    self.coerce_index_u64(argument(&arguments, 1), "typed array offset")?;
                let elem_size = kind.size() as u64;
                if !offset.is_multiple_of(elem_size) {
                    return Err(self.range_error(format!(
                        "start offset of {} should be a multiple of {}",
                        kind.name(),
                        kind.size()
                    )));
                }
                let length = match argument(&arguments, 2) {
                    Value::Undefined => None,
                    length => Some(self.coerce_index_u64(length, "typed array length")?),
                };
                if buffer.borrow().detached {
                    return Err(
                        self.type_error("Cannot construct a typed array on a detached ArrayBuffer")
                    );
                }
                let buffer_length = buffer.borrow().len() as u64;
                if length.is_none() && buffer.borrow().max.is_some() {
                    if offset > buffer_length {
                        return Err(self.range_error(format!(
                            "Start offset {offset} is outside the bounds of the buffer"
                        )));
                    }
                    let made = new_typed(
                        kind,
                        buffer.clone(),
                        offset as usize,
                        buffer_length as usize,
                    );
                    if let Value::TypedArray(array) = &made {
                        array.borrow_mut().tracking = true;
                    }
                    self.apply_typed_prototype(&made, prototype, &default_proto);
                    return Ok(made);
                }
                let end = match length {
                    None => {
                        if offset > buffer_length
                            || !(buffer_length - offset).is_multiple_of(elem_size)
                        {
                            return Err(self.range_error(format!(
                                "byte length of {} should be a multiple of {}",
                                kind.name(),
                                kind.size()
                            )));
                        }
                        buffer_length
                    }
                    Some(length) => {
                        let Some(byte_len) = length.checked_mul(elem_size) else {
                            return Err(self.range_error("Invalid typed array length"));
                        };
                        let Some(end) = offset.checked_add(byte_len) else {
                            return Err(self.range_error("Invalid typed array length"));
                        };
                        end
                    }
                };
                if offset > buffer_length || end > buffer_length {
                    return Err(self.range_error("Invalid typed array length"));
                }
                let made = new_typed(kind, buffer.clone(), offset as usize, end as usize);
                self.apply_typed_prototype(&made, prototype, &default_proto);
                Ok(made)
            }
            Value::TypedArray(_) => {
                let prototype = self.prototype_from_constructor_or(&nt, &default_proto)?;
                let source = self.valid_typed(&first)?;
                if source.borrow().kind.is_bigint() != kind.is_bigint() {
                    return Err(self.type_error(
                        "Cannot mix BigInt and other types in TypedArray constructor",
                    ));
                }
                let values = elements(&source.borrow());
                let made = self.typed_from_values(kind, values)?;
                self.apply_typed_prototype(&made, prototype, &default_proto);
                Ok(made)
            }
            Value::Object(_) | Value::Array(_) => {
                let prototype = self.prototype_from_constructor_or(&nt, &default_proto)?;
                let iter_method = self.get_property(&first, symbol_key!(iterator))?;
                let values = if !matches!(iter_method, Value::Undefined | Value::Null) {
                    if !is_callable(&iter_method) {
                        return Err(self.type_error("Symbol.iterator is not a function"));
                    }
                    let iterator = self.call_function(iter_method, first, Vec::new())?;
                    if super::operations::is_primitive(&iterator) {
                        return Err(self
                            .type_error("Result of the Symbol.iterator method is not an object"));
                    }
                    let next = self.get_property(&iterator, "next")?;
                    let mut out = Vec::new();
                    loop {
                        let step =
                            self.call_function(next.clone(), iterator.clone(), Vec::new())?;
                        if super::operations::is_primitive(&step) {
                            return Err(self.type_error("Iterator result is not an object"));
                        }
                        if super::operations::is_truthy(&self.get_property(&step, "done")?) {
                            break;
                        }
                        out.push(self.get_property(&step, "value")?);
                    }
                    out
                } else {
                    let len = self.array_like_length(&first)?;
                    if len > (MAX_TYPED_ARRAY_BYTES / std::mem::size_of::<Value>()) as u64 {
                        return Err(self.range_error("Invalid typed array length"));
                    }
                    let mut out = Vec::with_capacity(len as usize);
                    for k in 0..len {
                        out.push(self.get_property(&first, &k.to_string())?);
                    }
                    out
                };
                let made = self.typed_from_values(kind, values)?;
                self.apply_typed_prototype(&made, prototype, &default_proto);
                Ok(made)
            }
            _ => {
                let length = self.coerce_index_u64(first, "typed array length")?;
                let prototype = self.prototype_from_constructor_or(&nt, &default_proto)?;
                let Some(bytes) = length.checked_mul(kind.size() as u64) else {
                    return Err(self.range_error("Array buffer allocation failed"));
                };
                let buffer = self.allocate_u64(bytes)?;
                let made = new_typed(kind, buffer, 0, bytes as usize);
                self.apply_typed_prototype(&made, prototype, &default_proto);
                Ok(made)
            }
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_typed_read(
        &mut self,
        array_method: ArrayMethod,
        this: Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        let array = self.valid_typed(&this)?;
        let len = element_count(&array.borrow());
        let first = argument(&arguments, 0);
        match array_method {
            ArrayMethod::At => {
                let n = match first {
                    Value::Undefined => 0.0,
                    v => {
                        let n = self.coerce_number(v)?;
                        if n.is_nan() { 0.0 } else { n.trunc() }
                    }
                };
                let k = if n >= 0.0 { n } else { len as f64 + n };
                if k < 0.0 || k >= len as f64 {
                    return Ok(Value::Undefined);
                }
                Ok(read_element(&array.borrow(), k as usize).unwrap_or(Value::Undefined))
            }
            ArrayMethod::Includes => {
                if len == 0 {
                    return Ok(Value::Bool(false));
                }
                let n = match argument(&arguments, 1) {
                    Value::Undefined => 0.0,
                    v => {
                        let n = self.coerce_number(v)?;
                        if n.is_nan() { 0.0 } else { n.trunc() }
                    }
                };
                if n.is_infinite() && n > 0.0 {
                    return Ok(Value::Bool(false));
                }
                let start = if n < 0.0 {
                    (len as f64 + n).max(0.0) as usize
                } else {
                    n.min(len as f64) as usize
                };
                for k in start..len {
                    let elem = read_element(&array.borrow(), k).unwrap_or(Value::Undefined);
                    if super::operations::same_value_zero(&first, &elem) {
                        return Ok(Value::Bool(true));
                    }
                }
                Ok(Value::Bool(false))
            }
            ArrayMethod::IndexOf => {
                if len == 0 {
                    return Ok(Value::Number(-1.0));
                }
                let n = match argument(&arguments, 1) {
                    Value::Undefined => 0.0,
                    v => {
                        let n = self.coerce_number(v)?;
                        if n.is_nan() { 0.0 } else { n.trunc() }
                    }
                };
                if n.is_infinite() && n > 0.0 {
                    return Ok(Value::Number(-1.0));
                }
                let start = if n < 0.0 {
                    (len as f64 + n).max(0.0) as usize
                } else {
                    n.min(len as f64) as usize
                };
                for k in start..len {
                    if let Some(elem) = read_element(&array.borrow(), k)
                        && super::operations::strict_equals(&first, &elem)
                    {
                        return Ok(Value::Number(k as f64));
                    }
                }
                Ok(Value::Number(-1.0))
            }
            ArrayMethod::LastIndexOf => {
                if len == 0 {
                    return Ok(Value::Number(-1.0));
                }
                let n = if arguments.len() >= 2 {
                    let n = self.coerce_number(argument(&arguments, 1))?;
                    if n.is_nan() { 0.0 } else { n.trunc() }
                } else {
                    (len - 1) as f64
                };
                if n.is_infinite() && n < 0.0 {
                    return Ok(Value::Number(-1.0));
                }
                let k = if n >= 0.0 {
                    n.min((len - 1) as f64)
                } else {
                    len as f64 + n
                };
                if k < 0.0 {
                    return Ok(Value::Number(-1.0));
                }
                for i in (0..=k as usize).rev() {
                    if let Some(elem) = read_element(&array.borrow(), i)
                        && super::operations::strict_equals(&first, &elem)
                    {
                        return Ok(Value::Number(i as f64));
                    }
                }
                Ok(Value::Number(-1.0))
            }
            ArrayMethod::Join => {
                let separator = match first {
                    Value::Undefined => ",".to_string(),
                    other => self.coerce_string(other)?,
                };
                let mut out = String::new();
                for k in 0..len {
                    if k > 0 {
                        out.push_str(&separator);
                    }
                    if let Some(elem) = read_element(&array.borrow(), k) {
                        out.push_str(&self.coerce_string(elem)?);
                    }
                }
                Ok(Value::String(out.into()))
            }
            ArrayMethod::ToLocaleString => {
                let mut parts = Vec::with_capacity(len);
                for k in 0..len {
                    match read_element(&array.borrow(), k) {
                        None => parts.push(String::new()),
                        Some(elem) => {
                            let method = self.get_property(&elem, "toLocaleString")?;
                            if !is_callable(&method) {
                                return Err(self.type_error("toLocaleString is not a function"));
                            }
                            let formatted = self.call_function(method, elem, arguments.clone())?;
                            parts.push(self.coerce_string(formatted)?);
                        }
                    }
                }
                Ok(Value::String(parts.join(",").into()))
            }
            ArrayMethod::ForEach
            | ArrayMethod::Every
            | ArrayMethod::Some
            | ArrayMethod::Find
            | ArrayMethod::FindIndex => {
                let callback = argument(&arguments, 0);
                if !is_callable(&callback) {
                    return Err(self.type_error("TypedArray callback is not a function"));
                }
                let this_arg = argument(&arguments, 1);
                for index in 0..len {
                    let value = read_element(&array.borrow(), index).unwrap_or(Value::Undefined);
                    let result = self.call_function(
                        callback.clone(),
                        this_arg.clone(),
                        vec![value.clone(), Value::Number(index as f64), this.clone()],
                    )?;
                    let truthy = super::operations::is_truthy(&result);
                    match array_method {
                        ArrayMethod::Every if !truthy => return Ok(Value::Bool(false)),
                        ArrayMethod::Some if truthy => return Ok(Value::Bool(true)),
                        ArrayMethod::Find if truthy => return Ok(value),
                        ArrayMethod::FindIndex if truthy => {
                            return Ok(Value::Number(index as f64));
                        }
                        _ => {}
                    }
                }
                Ok(match array_method {
                    ArrayMethod::Every => Value::Bool(true),
                    ArrayMethod::Some => Value::Bool(false),
                    ArrayMethod::FindIndex => Value::Number(-1.0),
                    _ => Value::Undefined,
                })
            }
            ArrayMethod::FindLast | ArrayMethod::FindLastIndex => {
                let callback = argument(&arguments, 0);
                if !is_callable(&callback) {
                    return Err(self.type_error("TypedArray callback is not a function"));
                }
                let this_arg = argument(&arguments, 1);
                for index in (0..len).rev() {
                    let value = read_element(&array.borrow(), index).unwrap_or(Value::Undefined);
                    let result = self.call_function(
                        callback.clone(),
                        this_arg.clone(),
                        vec![value.clone(), Value::Number(index as f64), this.clone()],
                    )?;
                    if super::operations::is_truthy(&result) {
                        return Ok(match array_method {
                            ArrayMethod::FindLast => value,
                            _ => Value::Number(index as f64),
                        });
                    }
                }
                Ok(match array_method {
                    ArrayMethod::FindLast => Value::Undefined,
                    _ => Value::Number(-1.0),
                })
            }
            ArrayMethod::Reduce | ArrayMethod::ReduceRight => {
                let callback = argument(&arguments, 0);
                if !is_callable(&callback) {
                    return Err(self.type_error("TypedArray callback is not a function"));
                }
                let forward = matches!(array_method, ArrayMethod::Reduce);
                let mut step = 0usize;
                let mut accumulator = if arguments.len() >= 2 {
                    arguments[1].clone()
                } else {
                    if len == 0 {
                        return Err(self.type_error("Reduce of empty array with no initial value"));
                    }
                    let first_idx = if forward { 0 } else { len - 1 };
                    step = 1;
                    read_element(&array.borrow(), first_idx).unwrap_or(Value::Undefined)
                };
                while step < len {
                    let index = if forward { step } else { len - 1 - step };
                    step += 1;
                    let value = read_element(&array.borrow(), index).unwrap_or(Value::Undefined);
                    accumulator = self.call_function(
                        callback.clone(),
                        Value::Undefined,
                        vec![
                            accumulator,
                            value,
                            Value::Number(index as f64),
                            this.clone(),
                        ],
                    )?;
                }
                Ok(accumulator)
            }
            _ => {
                let copy = Self::new_array(elements(&array.borrow()));
                self.call_array_method(array_method, copy, arguments)
            }
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_typed_derive(
        &mut self,
        array_method: ArrayMethod,
        this: Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        let array = self.valid_typed(&this)?;
        let kind = array.borrow().kind;
        let first = argument(&arguments, 0);
        match array_method {
            ArrayMethod::Filter => {
                let len = element_count(&array.borrow());
                let callback = argument(&arguments, 0);
                if !is_callable(&callback) {
                    return Err(self.type_error("TypedArray callback is not a function"));
                }
                let this_arg = argument(&arguments, 1);
                let mut kept = Vec::new();
                for index in 0..len {
                    let value = read_element(&array.borrow(), index).unwrap_or(Value::Undefined);
                    let res = self.call_function(
                        callback.clone(),
                        this_arg.clone(),
                        vec![value.clone(), Value::Number(index as f64), this.clone()],
                    )?;
                    if super::operations::is_truthy(&res) {
                        kept.push(value);
                    }
                }
                let result = self.typed_array_species_create(
                    &this,
                    kind,
                    vec![Value::Number(kept.len() as f64)],
                    true,
                )?;
                for (index, value) in kept.into_iter().enumerate() {
                    self.set_index(&result, Value::Number(index as f64), value, true)?;
                }
                Ok(result)
            }
            ArrayMethod::Map => {
                let len = element_count(&array.borrow());
                let callback = argument(&arguments, 0);
                if !is_callable(&callback) {
                    return Err(self.type_error("TypedArray callback is not a function"));
                }
                let this_arg = argument(&arguments, 1);
                let result = self.typed_array_species_create(
                    &this,
                    kind,
                    vec![Value::Number(len as f64)],
                    true,
                )?;
                for index in 0..len {
                    let value = read_element(&array.borrow(), index).unwrap_or(Value::Undefined);
                    let mapped = self.call_function(
                        callback.clone(),
                        this_arg.clone(),
                        vec![value, Value::Number(index as f64), this.clone()],
                    )?;
                    self.set_index(&result, Value::Number(index as f64), mapped, true)?;
                }
                Ok(result)
            }
            ArrayMethod::Slice => {
                let len = element_count(&array.borrow());
                let start = match first {
                    Value::Undefined => 0.0,
                    value => self.coerce_number(value)?.trunc(),
                };
                let end = match argument(&arguments, 1) {
                    Value::Undefined => len as f64,
                    value => self.coerce_number(value)?.trunc(),
                };
                let start = relative(if start.is_nan() { 0.0 } else { start }, len);
                let end = relative(if end.is_nan() { 0.0 } else { end }, len);
                let count = end.saturating_sub(start);
                let result = self.typed_array_species_create(
                    &this,
                    kind,
                    vec![Value::Number(count as f64)],
                    true,
                )?;
                if count > 0 {
                    self.valid_typed(&this)?;
                    let current_len = element_count(&array.borrow());
                    let copy_end = end.min(current_len);
                    for offset in 0..copy_end.saturating_sub(start) {
                        let value = read_element(&array.borrow(), start + offset)
                            .unwrap_or(Value::Undefined);
                        self.set_index(&result, Value::Number(offset as f64), value, true)?;
                    }
                }
                Ok(result)
            }
            ArrayMethod::With => {
                let len = element_count(&array.borrow());
                let relative_index = match first {
                    Value::Undefined => 0.0,
                    v => {
                        let n = self.coerce_number(v)?;
                        if n.is_nan() { 0.0 } else { n.trunc() }
                    }
                };
                let actual = if relative_index < 0.0 {
                    len as f64 + relative_index
                } else {
                    relative_index
                };
                let value = self.typed_element_value(kind, argument(&arguments, 1))?;
                let valid = typed_range(&array.borrow()).is_some()
                    && actual >= 0.0
                    && actual < element_count(&array.borrow()) as f64;
                if !valid {
                    return Err(self.range_error("Invalid index"));
                }
                let actual_idx = actual as usize;
                let buffer = self.allocate(len * kind.size())?;
                let out_ta = TypedArrayData {
                    buffer,
                    start: 0,
                    end: len * kind.size(),
                    tracking: false,
                    kind,
                    object: None,
                };
                for k in 0..len {
                    let elem = if k == actual_idx {
                        value.clone()
                    } else {
                        let raw = read_element(&array.borrow(), k).unwrap_or(Value::Undefined);
                        self.typed_element_value(kind, raw)?
                    };
                    write_element(&out_ta, k, &elem);
                }
                Ok(Value::TypedArray(Rc::new(RefCell::new(out_ta))))
            }
            _ => {
                let copy = Self::new_array(elements(&array.borrow()));
                // numbers sort numerically in typed arrays
                let arguments = if matches!(array_method, ArrayMethod::ToSorted)
                    && matches!(first, Value::Undefined)
                {
                    vec![self.numeric_comparator()]
                } else {
                    arguments
                };
                let result = self.call_array_method(array_method, copy, arguments)?;
                let values = match result {
                    Value::Array(values) => values.borrow().to_vec(),
                    other => vec![other],
                };
                self.typed_from_values(kind, values)
            }
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_typed_mutate(
        &mut self,
        array_method: ArrayMethod,
        this: Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        let first = argument(&arguments, 0);
        if matches!(array_method, ArrayMethod::Sort)
            && !matches!(first, Value::Undefined)
            && !is_callable(&first)
        {
            return Err(
                self.type_error("The comparison function must be either a function or undefined")
            );
        }
        let array = self.valid_typed_write(&this)?;
        let len = element_count(&array.borrow());
        match array_method {
            ArrayMethod::Fill => {
                let kind = array.borrow().kind;
                let value = self.typed_element_value(kind, first)?;
                let start = match argument(&arguments, 1) {
                    Value::Undefined => 0.0,
                    v => self.coerce_number(v)?.trunc(),
                };
                let end = match argument(&arguments, 2) {
                    Value::Undefined => len as f64,
                    v => self.coerce_number(v)?.trunc(),
                };
                let start = relative(if start.is_nan() { 0.0 } else { start }, len);
                let end = relative(if end.is_nan() { 0.0 } else { end }, len);
                if typed_range(&array.borrow()).is_none() {
                    return Err(self.type_error(
                        "Cannot perform %TypedArray%.prototype.fill on a typed array whose buffer is detached or out of bounds",
                    ));
                }
                let current_len = element_count(&array.borrow());
                let final_end = end.min(current_len);
                let borrowed = array.borrow();
                for k in start..final_end {
                    write_element(&borrowed, k, &value);
                }
                Ok(this)
            }
            ArrayMethod::CopyWithin => {
                let to = match first {
                    Value::Undefined => 0.0,
                    v => self.coerce_number(v)?.trunc(),
                };
                let start = match argument(&arguments, 1) {
                    Value::Undefined => 0.0,
                    v => self.coerce_number(v)?.trunc(),
                };
                let end = match argument(&arguments, 2) {
                    Value::Undefined => len as f64,
                    v => self.coerce_number(v)?.trunc(),
                };
                let to = relative(if to.is_nan() { 0.0 } else { to }, len);
                let start = relative(if start.is_nan() { 0.0 } else { start }, len);
                let end = relative(if end.is_nan() { 0.0 } else { end }, len);
                let mut count = end.saturating_sub(start).min(len.saturating_sub(to));
                if count > 0 {
                    if typed_range(&array.borrow()).is_none() {
                        return Err(self.type_error(
                            "Cannot perform %TypedArray%.prototype.copyWithin on a typed array whose buffer is detached or out of bounds",
                        ));
                    }
                    let current_len = element_count(&array.borrow());
                    count = count
                        .min(current_len.saturating_sub(start))
                        .min(current_len.saturating_sub(to));
                    if count > 0 {
                        let borrowed = array.borrow();
                        let size = borrowed.kind.size();
                        let src_start = borrowed.start + start * size;
                        let src_end = src_start + count * size;
                        let dst_start = borrowed.start + to * size;
                        borrowed.buffer.borrow_mut().copy_within(
                            src_start,
                            dst_start,
                            src_end - src_start,
                        );
                    }
                }
                Ok(this)
            }
            ArrayMethod::Reverse => {
                let borrowed = array.borrow();
                let size = borrowed.kind.size();
                let base = borrowed.start;
                let mut buffer = borrowed.buffer.borrow_mut();
                for i in 0..(len / 2) {
                    let lo = base + i * size;
                    let hi = base + (len - 1 - i) * size;
                    if let (Some(low), Some(high)) =
                        (buffer.read_word(lo, size), buffer.read_word(hi, size))
                    {
                        buffer.write(lo, &high[..size]);
                        buffer.write(hi, &low[..size]);
                    }
                }
                Ok(this)
            }
            _ => {
                let copy = Self::new_array(elements(&array.borrow()));
                let arguments = if matches!(array_method, ArrayMethod::Sort)
                    && matches!(first, Value::Undefined)
                {
                    vec![self.numeric_comparator()]
                } else {
                    arguments
                };
                self.call_array_method(array_method, copy.clone(), arguments)?;
                if let Value::Array(values) = copy {
                    let values = values.borrow().clone();
                    for (index, value) in values.into_iter().enumerate() {
                        self.typed_set(&array, index, value)?;
                    }
                }
                Ok(this)
            }
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_typed_buffer(
        &mut self,
        method: TypedMethod,
        this: Value,
        arguments: Vec<Value>,
        new_target: Option<Value>,
    ) -> Result<Value, ScriptError> {
        use TypedMethod as M;
        let first = argument(&arguments, 0);
        match method {
            M::BufferConstructor | M::SharedBufferConstructor => {
                let shared = matches!(method, M::SharedBufferConstructor);
                let Some(nt) = new_target else {
                    return Err(self.type_error(if shared {
                        "Constructor SharedArrayBuffer requires 'new'"
                    } else {
                        "Constructor ArrayBuffer requires 'new'"
                    }));
                };
                let length = self.coerce_index_u64(first, "array buffer length")?;
                let options = argument(&arguments, 1);
                let max = if !super::operations::is_primitive(&options) {
                    match self.get_property(&options, "maxByteLength")? {
                        Value::Undefined => None,
                        max => Some(self.coerce_index_u64(max, "array buffer max length")?),
                    }
                } else {
                    None
                };
                if max.is_some_and(|max| length > max) {
                    return Err(self.range_error(
                        "Invalid array buffer length: larger than its maxByteLength",
                    ));
                }
                let default_proto = if shared {
                    self.intrinsics.shared_array_buffer_prototype.clone()
                } else {
                    self.intrinsics.array_buffer_prototype.clone()
                };
                let prototype = self.prototype_from_constructor_or(&nt, &default_proto)?;
                if max.is_some_and(|max| max > MAX_TYPED_ARRAY_BYTES as u64) {
                    return Err(self.range_error("Invalid array buffer max length"));
                }
                let max = max.map(|max| max as usize);
                let buffer = if shared {
                    self.allocate_shared(length, max)?
                } else {
                    let buffer = self.allocate_u64(length)?;
                    buffer.borrow_mut().max = max;
                    buffer
                };
                if self.active_realm != 0
                    || !super::object::ObjectHandle::ptr_eq(&prototype, &default_proto)
                {
                    self.buffer_object(&buffer)
                        .borrow_mut()
                        .set_prototype(Some(prototype));
                }
                Ok(Value::Bytes(buffer))
            }
            M::BufferByteLength => {
                let buffer = self.this_array_buffer(&this)?;
                let buffer = buffer.borrow();
                Ok(Value::Number(if buffer.detached {
                    0.0
                } else {
                    buffer.len() as f64
                }))
            }
            M::BufferMaxByteLength => {
                let buffer = self.this_array_buffer(&this)?;
                let buffer = buffer.borrow();
                Ok(Value::Number(if buffer.detached {
                    0.0
                } else {
                    buffer.max.unwrap_or(buffer.len()) as f64
                }))
            }
            M::BufferResizable => Ok(Value::Bool(
                self.this_array_buffer(&this)?.borrow().max.is_some(),
            )),
            M::BufferDetached => Ok(Value::Bool(
                self.this_array_buffer(&this)?.borrow().detached,
            )),
            M::BufferImmutable => {
                let buffer = self.this_array_buffer(&this)?;
                Ok(Value::Bool(self.is_immutable_buffer(&buffer)))
            }
            M::BufferResize => {
                let buffer = self.this_array_buffer(&this)?;
                let Some(max) = buffer.borrow().max else {
                    return Err(self.type_error(
                        "Method ArrayBuffer.prototype.resize called on a fixed-length buffer",
                    ));
                };
                let length = self.coerce_index_u64(first, "array buffer length")?;
                if buffer.borrow().detached {
                    return Err(self.type_error("Cannot resize a detached ArrayBuffer"));
                }
                if length > max as u64 {
                    return Err(
                        self.range_error("ArrayBuffer.prototype.resize: Invalid length parameter")
                    );
                }
                let mut buffer = buffer.borrow_mut();
                buffer.bytes.resize(length as usize, 0);
                buffer.held = heap::Held::new(length as usize);
                Ok(Value::Undefined)
            }
            M::BufferTransfer(_) | M::BufferTransferImmutable => {
                let to_immutable = matches!(method, M::BufferTransferImmutable);
                let keep_resizable = matches!(method, M::BufferTransfer(true));
                let buffer = self.this_array_buffer(&this)?;
                let length = match first {
                    Value::Undefined => buffer.borrow().len() as u64,
                    value => self.coerce_index_u64(value, "array buffer length")?,
                };
                if buffer.borrow().detached {
                    return Err(self.type_error("Cannot transfer a detached ArrayBuffer"));
                }
                if buffer.borrow().wasm.is_some() {
                    return Err(self.type_error("Cannot transfer a WebAssembly memory buffer"));
                }
                if self.is_immutable_buffer(&buffer) {
                    return Err(self.type_error("Cannot transfer an immutable ArrayBuffer"));
                }
                let max = if !to_immutable && keep_resizable {
                    buffer.borrow().max
                } else {
                    None
                };
                if max.is_some_and(|max| length > max as u64) {
                    return Err(self.range_error(
                        "Invalid array buffer length: larger than its maxByteLength",
                    ));
                }
                if length > MAX_TYPED_ARRAY_BYTES as u64 {
                    return Err(self.range_error("Array buffer allocation failed"));
                }
                let held = buffer.borrow().len();
                let mut bytes = buffer.borrow_mut().detach();
                if (bytes.try_reserve_exact((length as usize).saturating_sub(held))).is_err() {
                    return Err(self.range_error("Array buffer allocation failed"));
                }
                bytes.resize(length as usize, 0);
                let made = Rc::new(RefCell::new(ByteBuffer {
                    max,
                    ..bytes.into()
                }));
                if to_immutable {
                    self.set_buffer_flag(&made, super::realm::BUFFER_FLAG_IMMUTABLE);
                }
                Ok(Value::Bytes(made))
            }
            M::BufferIsView => Ok(Value::Bool(
                matches!(first, Value::TypedArray(_))
                    || matches!(&first, Value::Object(object) if matches!(object.borrow().class, ObjectClass::DataView(_))),
            )),
            M::BufferSlice => {
                let bytes = self.this_array_buffer(&this)?;
                if bytes.borrow().detached {
                    return Err(self.type_error("Cannot slice a detached ArrayBuffer"));
                }
                let length = bytes.borrow().len();
                let start = match first {
                    Value::Undefined => 0.0,
                    value => self.coerce_number(value)?.trunc(),
                };
                let end = match argument(&arguments, 1) {
                    Value::Undefined => length as f64,
                    value => self.coerce_number(value)?.trunc(),
                };
                let start = relative(if start.is_nan() { 0.0 } else { start }, length);
                let end = relative(if end.is_nan() { 0.0 } else { end }, length).max(start);
                let new_len = end - start;
                let ctor = self
                    .species_constructor(&this, self.intrinsics.array_buffer_constructor.clone())?;
                let made = self.construct(ctor, vec![Value::Number(new_len as f64)], None)?;
                let Value::Bytes(new_bytes) = &made else {
                    return Err(
                        self.type_error("ArrayBuffer species did not return an ArrayBuffer")
                    );
                };
                if self.is_shared_buffer(new_bytes) {
                    return Err(self.type_error("ArrayBuffer species returned a SharedArrayBuffer"));
                }
                if new_bytes.borrow().detached {
                    return Err(self.type_error("ArrayBuffer species returned a detached buffer"));
                }
                if self.is_immutable_buffer(new_bytes) {
                    return Err(self.type_error("ArrayBuffer species returned an immutable buffer"));
                }
                if Rc::ptr_eq(new_bytes, &bytes) {
                    return Err(self.type_error("ArrayBuffer species returned the same buffer"));
                }
                if new_bytes.borrow().len() < new_len {
                    return Err(self.type_error("ArrayBuffer species returned too small buffer"));
                }
                if bytes.borrow().detached {
                    return Err(self.type_error("Cannot slice a detached ArrayBuffer"));
                }
                let src = bytes.borrow();
                let copy_end = end.min(src.len());
                let copy_len = copy_end.saturating_sub(start);
                if let Some(copied) = src.slice(start..start + copy_len) {
                    new_bytes.borrow_mut().write(0, &copied);
                }
                Ok(made)
            }
            M::BufferSliceImmutable => {
                let bytes = self.this_array_buffer(&this)?;
                if bytes.borrow().detached {
                    return Err(self.type_error("Cannot slice a detached ArrayBuffer"));
                }
                let length = bytes.borrow().len();
                let start = match first {
                    Value::Undefined => 0.0,
                    value => self.coerce_number(value)?.trunc(),
                };
                let end = match argument(&arguments, 1) {
                    Value::Undefined => length as f64,
                    value => self.coerce_number(value)?.trunc(),
                };
                let start = relative(if start.is_nan() { 0.0 } else { start }, length);
                let end = relative(if end.is_nan() { 0.0 } else { end }, length).max(start);
                let new_len = end - start;
                if bytes.borrow().detached {
                    return Err(self.type_error("Cannot slice a detached ArrayBuffer"));
                }
                let src = bytes.borrow();
                if start > src.len() || start + new_len > src.len() {
                    return Err(self.range_error("ArrayBuffer shrank below slice range"));
                }
                let copied = src.bytes[start..start + new_len].to_vec();
                drop(src);
                let made = Rc::new(RefCell::new(ByteBuffer::from(copied)));
                self.set_buffer_flag(&made, super::realm::BUFFER_FLAG_IMMUTABLE);
                Ok(Value::Bytes(made))
            }
            M::SharedBufferByteLength => {
                let buffer = self.this_shared_buffer(&this)?;
                Ok(Value::Number(buffer.borrow().len() as f64))
            }
            M::SharedBufferMaxByteLength => {
                let buffer = self.this_shared_buffer(&this)?;
                let buffer = buffer.borrow();
                Ok(Value::Number(buffer.max.unwrap_or(buffer.len()) as f64))
            }
            M::SharedBufferGrowable => Ok(Value::Bool(
                self.this_shared_buffer(&this)?.borrow().max.is_some(),
            )),
            M::SharedBufferGrow => {
                let buffer = self.this_shared_buffer(&this)?;
                let Some(max) = buffer.borrow().max else {
                    return Err(self.type_error(
                        "Method SharedArrayBuffer.prototype.grow called on a fixed-length buffer",
                    ));
                };
                let length = self.coerce_index_u64(first, "shared array buffer length")?;
                let current = buffer.borrow().len() as u64;
                if length < current || length > max as u64 {
                    return Err(self.range_error(
                        "SharedArrayBuffer.prototype.grow: Invalid length parameter",
                    ));
                }
                if let Some(view) = &buffer.borrow().shared {
                    view.store.grow_to(length as usize);
                }
                Ok(Value::Undefined)
            }
            M::SharedBufferSlice => {
                let bytes = self.this_shared_buffer(&this)?;
                let length = bytes.borrow().len();
                let start = match first {
                    Value::Undefined => 0.0,
                    value => self.coerce_number(value)?.trunc(),
                };
                let end = match argument(&arguments, 1) {
                    Value::Undefined => length as f64,
                    value => self.coerce_number(value)?.trunc(),
                };
                let start = relative(if start.is_nan() { 0.0 } else { start }, length);
                let end = relative(if end.is_nan() { 0.0 } else { end }, length).max(start);
                let new_len = end - start;
                let ctor = self.species_constructor(
                    &this,
                    self.intrinsics.shared_array_buffer_constructor.clone(),
                )?;
                let made = self.construct(ctor, vec![Value::Number(new_len as f64)], None)?;
                let Value::Bytes(new_bytes) = &made else {
                    return Err(self.type_error(
                        "SharedArrayBuffer species did not return a SharedArrayBuffer",
                    ));
                };
                if !self.is_shared_buffer(new_bytes) {
                    return Err(self.type_error(
                        "SharedArrayBuffer species did not return a SharedArrayBuffer",
                    ));
                }
                if Rc::ptr_eq(new_bytes, &bytes) {
                    return Err(
                        self.type_error("SharedArrayBuffer species returned the same buffer")
                    );
                }
                if new_bytes.borrow().len() < new_len {
                    return Err(
                        self.type_error("SharedArrayBuffer species returned too small buffer")
                    );
                }
                let src = bytes.borrow();
                let copy_end = end.min(src.len());
                let copy_len = copy_end.saturating_sub(start);
                if let Some(copied) = src.slice(start..start + copy_len) {
                    new_bytes.borrow_mut().write(0, &copied);
                }
                Ok(made)
            }
            _ => unreachable!("non-buffer method"),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_typed_view(
        &mut self,
        method: TypedMethod,
        this: Value,
        arguments: Vec<Value>,
        new_target: Option<Value>,
    ) -> Result<Value, ScriptError> {
        use TypedMethod as M;
        let first = argument(&arguments, 0);
        if matches!(method, M::ViewConstructor) {
            let Some(nt) = new_target else {
                return Err(self.type_error("Constructor DataView requires 'new'"));
            };
            let Value::Bytes(buffer) = &first else {
                return Err(self
                    .type_error("First argument to DataView constructor must be an ArrayBuffer"));
            };
            let offset = self.coerce_index_u64(argument(&arguments, 1), "DataView offset")?;
            if buffer.borrow().detached {
                return Err(
                    self.type_error("Cannot construct a DataView on a detached ArrayBuffer")
                );
            }
            let buffer_len = buffer.borrow().len() as u64;
            if offset > buffer_len {
                return Err(self.range_error("Invalid DataView offset"));
            }
            let view_length = match argument(&arguments, 2) {
                Value::Undefined => None,
                value => {
                    let len = self.coerce_index_u64(value, "DataView length")?;
                    if offset.checked_add(len).is_none_or(|end| end > buffer_len) {
                        return Err(self.range_error("Invalid DataView length"));
                    }
                    Some(len)
                }
            };
            let default_proto = self.intrinsics.data_view_prototype.clone();
            let prototype = self.prototype_from_constructor_or(&nt, &default_proto)?;
            if buffer.borrow().detached {
                return Err(
                    self.type_error("Cannot construct a DataView on a detached ArrayBuffer")
                );
            }
            let length = buffer.borrow().len() as u64;
            if offset > length {
                return Err(self.range_error("Invalid DataView offset"));
            }
            let tracking = view_length.is_none() && buffer.borrow().max.is_some();
            let end = match view_length {
                None => length,
                Some(vl) => match offset.checked_add(vl) {
                    Some(end) if end <= length => end,
                    _ => return Err(self.range_error("Invalid DataView length")),
                },
            };
            return Ok(Value::Object(new_object(JsObject::with_prototype(
                Some(prototype),
                ObjectClass::DataView(Box::new(crate::script::object::DataViewRange {
                    buffer: buffer.clone(),
                    start: offset as usize,
                    end: end as usize,
                    tracking,
                })),
            ))));
        }
        let view = match &this {
            Value::Object(object) => match &object.borrow().class {
                ObjectClass::DataView(view) => {
                    Some((view.buffer.clone(), view.start, view.end, view.tracking))
                }
                _ => None,
            },
            _ => None,
        };
        let Some((buffer, start, end, tracking)) = view else {
            return Err(self.type_error("this is not a DataView"));
        };
        let range = || view_range(&buffer.borrow(), start, end, tracking, 1);
        let out_of_bounds = "Cannot read a DataView whose buffer is detached or out of bounds";
        match method {
            M::ViewBuffer => Ok(Value::Bytes(buffer)),
            M::ViewByteLength | M::ViewByteOffset => match range() {
                Some((start, end)) => Ok(Value::Number(if matches!(method, M::ViewByteLength) {
                    end - start
                } else {
                    start
                } as f64)),
                None => Err(self.type_error(out_of_bounds)),
            },
            M::ViewGet(kind) | M::ViewSet(kind) => {
                if matches!(method, M::ViewSet(_)) && self.is_immutable_buffer(&buffer) {
                    return Err(self.type_error(
                        "Cannot write to a DataView backed by an immutable ArrayBuffer",
                    ));
                }
                let offset = self.coerce_index_u64(first, "offset")?;
                let size = kind.size();
                let converted = match method {
                    M::ViewSet(_) => Some(self.typed_element_value(kind, argument(&arguments, 1))?),
                    _ => None,
                };
                let Some((start, end)) = range() else {
                    return Err(self.type_error(out_of_bounds));
                };
                let Some(end_pos) = (start as u64)
                    .checked_add(offset)
                    .and_then(|p| p.checked_add(size as u64))
                else {
                    return Err(self.range_error("Offset is outside the bounds of the DataView"));
                };
                if end_pos > end as u64 {
                    return Err(self.range_error("Offset is outside the bounds of the DataView"));
                }
                let little = super::operations::is_truthy(&argument(
                    &arguments,
                    if matches!(method, M::ViewGet(_)) {
                        1
                    } else {
                        2
                    },
                ));
                let position = start + offset as usize;
                if let M::ViewGet(_) = method {
                    let mut bytes = buffer
                        .borrow()
                        .slice(position..position + size)
                        .unwrap_or_default()
                        .into_owned();
                    if !little {
                        bytes.reverse();
                    }
                    Ok(kind.read_value(&bytes))
                } else {
                    let converted = converted.expect("converted above");
                    let mut bytes = kind.encode_value(&converted);
                    if !little {
                        bytes.reverse();
                    }
                    buffer.borrow_mut().write(position, &bytes);
                    Ok(Value::Undefined)
                }
            }
            _ => unreachable!("matched above"),
        }
    }

    pub(super) fn call_typed(
        &mut self,
        method: TypedMethod,
        this: Value,
        arguments: Vec<Value>,
        new_target: Option<Value>,
    ) -> Result<Value, ScriptError> {
        use TypedMethod as M;
        let first = argument(&arguments, 0);
        match method {
            M::Text(method) => self.call_uint8_text(method, this, arguments),
            M::Constructor(kind) => self.call_typed_ctor(kind, arguments, new_target),
            M::AbstractConstructor => {
                Err(self.type_error("Abstract class TypedArray not directly constructable"))
            }
            M::Of => {
                if !Self::is_constructor(&this) {
                    return Err(self.type_error("TypedArray.of called on non-constructor"));
                }
                let len = arguments.len();
                let made = self.typed_array_create(this, vec![Value::Number(len as f64)], true)?;
                for (index, value) in arguments.into_iter().enumerate() {
                    self.set_index(&made, Value::Number(index as f64), value, true)?;
                }
                Ok(made)
            }
            M::From => {
                if !Self::is_constructor(&this) {
                    return Err(self.type_error("TypedArray.from called on non-constructor"));
                }
                let mapper = argument(&arguments, 1);
                let mapping = !matches!(mapper, Value::Undefined);
                if mapping && !is_callable(&mapper) {
                    return Err(self.type_error("TypedArray.from mapper is not a function"));
                }
                let this_arg = argument(&arguments, 2);
                if matches!(first, Value::Undefined | Value::Null) {
                    return Err(self
                        .type_error("TypedArray.from requires an array-like or iterable object"));
                }
                let iter_method = self.get_property(&first, symbol_key!(iterator))?;
                if !matches!(iter_method, Value::Undefined | Value::Null) {
                    if !is_callable(&iter_method) {
                        return Err(self.type_error("Symbol.iterator is not a function"));
                    }
                    let iterator = self.call_function(iter_method, first, Vec::new())?;
                    if super::operations::is_primitive(&iterator) {
                        return Err(self
                            .type_error("Result of the Symbol.iterator method is not an object"));
                    }
                    let next = self.get_property(&iterator, "next")?;
                    let mut values = Vec::new();
                    loop {
                        let step =
                            self.call_function(next.clone(), iterator.clone(), Vec::new())?;
                        if super::operations::is_primitive(&step) {
                            return Err(self.type_error("Iterator result is not an object"));
                        }
                        if super::operations::is_truthy(&self.get_property(&step, "done")?) {
                            break;
                        }
                        values.push(self.get_property(&step, "value")?);
                    }
                    let len = values.len();
                    let target =
                        self.typed_array_create(this, vec![Value::Number(len as f64)], true)?;
                    for (k, value) in values.into_iter().enumerate() {
                        let mapped = if mapping {
                            self.call_function(
                                mapper.clone(),
                                this_arg.clone(),
                                vec![value, Value::Number(k as f64)],
                            )?
                        } else {
                            value
                        };
                        self.set_index(&target, Value::Number(k as f64), mapped, true)?;
                    }
                    return Ok(target);
                }
                let array_like = self.coerce_object(first)?;
                let len = self.array_like_length(&array_like)?;
                let target =
                    self.typed_array_create(this, vec![Value::Number(len as f64)], true)?;
                for k in 0..len {
                    let value = self.get_property(&array_like, &k.to_string())?;
                    let mapped = if mapping {
                        self.call_function(
                            mapper.clone(),
                            this_arg.clone(),
                            vec![value, Value::Number(k as f64)],
                        )?
                    } else {
                        value
                    };
                    self.set_index(&target, Value::Number(k as f64), mapped, true)?;
                }
                Ok(target)
            }
            M::Buffer => Ok(Value::Bytes(
                self.this_typed(&this)?.borrow().buffer.clone(),
            )),
            M::ByteLength => {
                let array = self.this_typed(&this)?;
                Ok(Value::Number(byte_range(&array.borrow()).len() as f64))
            }
            M::ByteOffset => {
                let array = self.this_typed(&this)?;
                let array = array.borrow();
                Ok(Value::Number(
                    typed_range(&array).map_or(0, |_| array.start) as f64,
                ))
            }
            M::Length => Ok(Value::Number(
                element_count(&self.this_typed(&this)?.borrow()) as f64,
            )),
            M::ToStringTag => Ok(match &this {
                Value::TypedArray(array) => Value::String(array.borrow().kind.name().into()),
                _ => Value::Undefined,
            }),
            M::Set => {
                let array = self.this_typed(&this)?;
                if self.is_immutable_buffer(&array.borrow().buffer) {
                    return Err(self.type_error(
                        "Cannot perform %TypedArray%.prototype.set on an immutable ArrayBuffer",
                    ));
                }
                let target_offset = match argument(&arguments, 1) {
                    Value::Undefined => 0.0,
                    v => {
                        let n = self.coerce_number(v)?;
                        if n.is_nan() { 0.0 } else { n.trunc() }
                    }
                };
                if target_offset < 0.0 {
                    return Err(self.range_error("offset is out of bounds"));
                }
                if typed_range(&array.borrow()).is_none() {
                    return Err(self.type_error(
                        "Cannot perform %TypedArray%.prototype.set on a detached or out of bounds typed array",
                    ));
                }
                let target_len = element_count(&array.borrow());
                if target_offset.is_infinite() {
                    return Err(self.range_error("offset is out of bounds"));
                }
                let offset = target_offset as u64;
                if let Value::TypedArray(_) = &first {
                    let src = self.valid_typed(&first)?;
                    let src_kind = src.borrow().kind;
                    let dst_kind = array.borrow().kind;
                    if src_kind.is_bigint() != dst_kind.is_bigint() {
                        return Err(
                            self.type_error("Cannot mix BigInt and other types in TypedArray.set")
                        );
                    }
                    let values = elements(&src.borrow());
                    if offset.saturating_add(values.len() as u64) > target_len as u64 {
                        return Err(self.range_error("offset is out of bounds"));
                    }
                    for (index, value) in values.into_iter().enumerate() {
                        self.typed_set(&array, offset as usize + index, value)?;
                    }
                    return Ok(Value::Undefined);
                }
                let src = self.coerce_object(first)?;
                let src_len = self.array_like_length(&src)?;
                if offset.saturating_add(src_len) > target_len as u64 {
                    return Err(self.range_error("offset is out of bounds"));
                }
                let kind = array.borrow().kind;
                for index in 0..src_len {
                    let value = self.get_property(&src, &index.to_string())?;
                    let converted = self.typed_element_value(kind, value)?;
                    let borrowed = array.borrow();
                    if typed_range(&borrowed).is_some() {
                        write_element(&borrowed, offset as usize + index as usize, &converted);
                    }
                }
                Ok(Value::Undefined)
            }
            M::Subarray => {
                let array = self.this_typed(&this)?;
                let (kind, buffer, start, count, tracking) = {
                    let array = array.borrow();
                    (
                        array.kind,
                        array.buffer.clone(),
                        array.start,
                        element_count(&array),
                        array.tracking,
                    )
                };
                let follows = tracking && matches!(argument(&arguments, 1), Value::Undefined);
                let begin = match first {
                    Value::Undefined => 0.0,
                    value => self.coerce_number(value)?.trunc(),
                };
                let end = match argument(&arguments, 1) {
                    Value::Undefined => count as f64,
                    value => self.coerce_number(value)?.trunc(),
                };
                let begin = relative(if begin.is_nan() { 0.0 } else { begin }, count);
                let end = relative(if end.is_nan() { 0.0 } else { end }, count).max(begin);
                let byte_offset = start + begin * kind.size();
                let args = if follows {
                    vec![Value::Bytes(buffer), Value::Number(byte_offset as f64)]
                } else {
                    vec![
                        Value::Bytes(buffer),
                        Value::Number(byte_offset as f64),
                        Value::Number((end - begin) as f64),
                    ]
                };
                self.typed_array_species_create(&this, kind, args, false)
            }
            M::Values | M::Keys | M::Entries => {
                self.valid_typed(&this)?;
                let kind = match method {
                    M::Values => ArrayIterationKind::Values,
                    M::Keys => ArrayIterationKind::Keys,
                    _ => ArrayIterationKind::Entries,
                };
                let iteration = ArrayIteration {
                    target: this,
                    index: 0,
                    kind,
                    done: false,
                };
                Ok(Value::Object(new_object(JsObject::with_prototype(
                    Some(self.intrinsics.array_iterator_prototype.clone()),
                    ObjectClass::ArrayIterator(Rc::new(RefCell::new(iteration))),
                ))))
            }
            M::Read(array_method) => self.call_typed_read(array_method, this, arguments),
            M::Derive(array_method) => self.call_typed_derive(array_method, this, arguments),
            M::Mutate(array_method) => self.call_typed_mutate(array_method, this, arguments),
            M::BufferConstructor
            | M::BufferIsView
            | M::BufferByteLength
            | M::BufferMaxByteLength
            | M::BufferResizable
            | M::BufferDetached
            | M::BufferImmutable
            | M::BufferResize
            | M::BufferTransfer(_)
            | M::BufferTransferImmutable
            | M::BufferSlice
            | M::BufferSliceImmutable
            | M::SharedBufferConstructor
            | M::SharedBufferByteLength
            | M::SharedBufferMaxByteLength
            | M::SharedBufferGrowable
            | M::SharedBufferGrow
            | M::SharedBufferSlice => self.call_typed_buffer(method, this, arguments, new_target),
            M::ViewConstructor
            | M::ViewBuffer
            | M::ViewByteLength
            | M::ViewByteOffset
            | M::ViewGet(_)
            | M::ViewSet(_) => self.call_typed_view(method, this, arguments, new_target),
        }
    }

    fn numeric_comparator(&self) -> Value {
        Value::builtin(Builtin::native(Native::NumericCompare))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffers_resize_transfer_and_leave_views_out_of_bounds() {
        let document =
            crate::dom::Document::parse(r#"<p id="out"></p>"#).expect("document should parse");
        let document = Rc::new(RefCell::new(document));
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime
            .execute(
                r#"
                const seen = [];
                const buffer = new ArrayBuffer(4, { maxByteLength: 16 });
                const follows = new Uint16Array(buffer);
                const fixed = new Uint8Array(buffer, 0, 4);
                const view = new DataView(buffer);
                seen.push(buffer.resizable, buffer.maxByteLength, follows.length);
                buffer.resize(10);
                follows[4] = 513;
                seen.push(follows.length, view.byteLength, view.getUint16(8, true), fixed.length);
                buffer.resize(2);
                seen.push(follows.length, fixed.length, fixed.byteOffset, fixed[0]);
                try { fixed.fill(1); } catch (error) { seen.push(error.name); }
                try { buffer.resize(17); } catch (error) { seen.push(error.name); }
                try { new ArrayBuffer(2).resize(1); } catch (error) { seen.push(error.name); }
                const moved = buffer.transfer(6);
                seen.push(buffer.detached, buffer.byteLength, buffer.maxByteLength, moved.byteLength, moved.resizable);
                seen.push(follows.length, follows[0], view.buffer === buffer);
                try { view.getUint8(0); } catch (error) { seen.push(error.name); }
                try { buffer.slice(0); } catch (error) { seen.push(error.name); }
                const fixedCopy = moved.transferToFixedLength();
                seen.push(fixedCopy.resizable, fixedCopy.byteLength, new Float16Array([1.5])[0]);
                document.getElementById("out").textContent = seen.join("|");
                "#,
            )
            .expect("script should run");
        let out = document.borrow().find_element_by_id("out").unwrap();
        assert_eq!(
            document.borrow().element_text_content(out).as_deref(),
            Some(
                "true|16|2|5|10|513|4|1|0|0||TypeError|RangeError|TypeError|true|0|0|6|true|\
                 0||true|TypeError|TypeError|false|6|1.5"
            )
        );
    }

    #[test]
    fn elements_convert_like_the_spec() {
        assert_eq!(ElementKind::Int8.encode(200.0), vec![200u8]);
        assert_eq!(ElementKind::Int8.read(&[200]), -56.0);
        assert_eq!(ElementKind::Uint8.encode(-1.0), vec![255]);
        assert_eq!(ElementKind::Uint8Clamped.encode(300.0), vec![255]);
        assert_eq!(ElementKind::Uint8Clamped.encode(2.5), vec![2]);
        assert_eq!(ElementKind::Uint8Clamped.encode(3.5), vec![4]);
        assert_eq!(ElementKind::Float16.encode(1.0), vec![0x00, 0x3c]);
        assert_eq!(ElementKind::Float16.encode(-0.0), vec![0x00, 0x80]);
        assert_eq!(ElementKind::Float16.encode(65504.0), vec![0xff, 0x7b]);
        assert_eq!(ElementKind::Float16.encode(1e6), vec![0x00, 0x7c]);
        assert_eq!(
            ElementKind::Float16.encode(2f64.powi(-24)),
            vec![0x01, 0x00]
        );
        assert_eq!(ElementKind::Float16.read(&[0x00, 0x3c]), 1.0);
        assert_eq!(ElementKind::Float16.read(&[0x01, 0x00]), 2f64.powi(-24));
        assert!(ElementKind::Float16.read(&[0x01, 0x7c]).is_nan());
        assert_eq!(
            ElementKind::Float16.read(&ElementKind::Float16.encode(1.337)),
            1.3369140625
        );
        assert_eq!(
            ElementKind::Uint16.read(&ElementKind::Uint16.encode(70000.0)),
            4464.0
        );
        assert_eq!(
            ElementKind::Int32.read(&ElementKind::Int32.encode(-1.0)),
            -1.0
        );
        assert_eq!(
            ElementKind::Float32.read(&ElementKind::Float32.encode(0.1)),
            f64::from(0.1f32)
        );
        assert!(
            ElementKind::Float64
                .read(&ElementKind::Float64.encode(f64::NAN))
                .is_nan()
        );
    }

    #[test]
    fn typed_arrays_keep_named_properties_and_subclass_prototypes() {
        let document =
            crate::dom::Document::parse(r#"<p id="out"></p>"#).expect("document should parse");
        let document = Rc::new(RefCell::new(document));
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime
            .execute(
                r#"
                const bytes = new Uint8Array(2);
                bytes.label = "kept";
                Object.defineProperty(bytes, "twice", { get() { return this[0] * 2; } });
                bytes[0] = 21;
                class Pixels extends Uint8ClampedArray { sum() { return this.reduce((a, b) => a + b, 0); } }
                const pixels = new Pixels([1, 2, 3]);
                const seen = [bytes.label, bytes.twice, pixels instanceof Pixels, pixels.sum(), bytes["-0"], Object.keys(bytes).join()];
                seen.push(Reflect.defineProperty(bytes, "0", { value: 7, writable: false }), Reflect.defineProperty(bytes, "5", { value: 1 }), bytes[0]);
                try { Object.freeze(bytes); } catch (error) { seen.push(error.name); }
                document.getElementById("out").textContent = seen.join("|");
                "#,
            )
            .expect("script should run");
        let out = document.borrow().find_element_by_id("out").unwrap();
        assert_eq!(
            document.borrow().element_text_content(out).as_deref(),
            Some("kept|42|true|6||0,1,label|false|false|21|TypeError")
        );
    }

    #[test]
    fn typed_arrays_and_buffers_follow_species_expandos_and_live_callbacks() {
        let document =
            crate::dom::Document::parse(r#"<p id="out"></p>"#).expect("document should parse");
        let document = Rc::new(RefCell::new(document));
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime
            .execute(
                r#"
                const seen = [];
                class MyBuf extends ArrayBuffer {}
                const mb = new MyBuf(8);
                mb.tag = "ok";
                seen.push(mb instanceof MyBuf, mb.tag, mb.slice(0, 4) instanceof MyBuf);
                seen.push(ArrayBuffer.prototype.transfer.length, ArrayBuffer.prototype.transferToFixedLength.length);
                const ta = new Uint8Array([1, 2, 3, 4]);
                ta.constructor = { [Symbol.species]: Uint16Array };
                const mapped = ta.map(function (v, i, arr) {
                    if (i === 0) arr[1] = 20;
                    return v + 1;
                });
                seen.push(mapped instanceof Uint16Array, mapped.join(), ta.slice(1) instanceof Uint16Array);
                const sub = ta.subarray(2, 3);
                seen.push(sub instanceof Uint16Array, sub.length);
                document.getElementById("out").textContent = seen.join("|");
                "#,
            )
            .expect("script should run");
        let out = document.borrow().find_element_by_id("out").unwrap();
        assert_eq!(
            document.borrow().element_text_content(out).as_deref(),
            Some("true|ok|true|0|0|true|2,21,4,5|true|true|1")
        );
    }

    #[test]
    fn typed_array_internals_from_of_with_and_dataview_proto() {
        let document =
            crate::dom::Document::parse(r#"<p id="out"></p>"#).expect("document should parse");
        let document = Rc::new(RefCell::new(document));
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime
            .execute(
                r#"
                "use strict";
                const seen = [];
                const a = Uint8Array.from({ length: 2, 0: 5, 1: 6 }, function(v) { return v + this.d; }, { d: 10 });
                seen.push(a.join());
                try { delete a[0]; } catch (e) { seen.push(e.name); }
                seen.push(delete a["-0"], delete a[9]);
                let coerced = false;
                try {
                    a.with(99, { valueOf() { coerced = true; return 1; } });
                } catch (e) {
                    seen.push(coerced, e.name);
                }
                try { new Uint8Array(new BigInt64Array(0)); } catch (e) { seen.push(e.name); }
                class CustomView extends DataView {}
                const dv = new CustomView(new ArrayBuffer(8), 2, 4);
                seen.push(dv instanceof CustomView, dv.byteOffset, dv.byteLength);
                document.getElementById("out").textContent = seen.join("|");
                "#,
            )
            .expect("script should run");
        let out = document.borrow().find_element_by_id("out").unwrap();
        assert_eq!(
            document.borrow().element_text_content(out).as_deref(),
            Some("15,16|TypeError|true|true|true|RangeError|TypeError|true|2|4")
        );
    }

    #[test]
    fn shared_immutable_buffers_and_typed_array_prototype_set() {
        let document =
            crate::dom::Document::parse(r#"<p id="out"></p>"#).expect("document should parse");
        let document = Rc::new(RefCell::new(document));
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime
            .execute(
                r#"
                const seen = [];
                const sab = new SharedArrayBuffer(4, { maxByteLength: 8 });
                seen.push(sab.byteLength, sab.maxByteLength, sab.growable, Object.prototype.toString.call(sab));
                sab.grow(8);
                seen.push(sab.byteLength);
                try { ArrayBuffer.prototype.slice.call(sab); } catch (e) { seen.push(e.name); }
                const ab = new ArrayBuffer(4);
                new Uint8Array(ab).set([1, 2, 3, 4]);
                const imm = ab.transferToImmutable();
                seen.push(ab.detached, ab.immutable, imm.immutable, imm.byteLength);
                const iv = new Uint8Array(imm);
                const d0 = Object.getOwnPropertyDescriptor(iv, 0);
                seen.push(d0.value, d0.writable, d0.configurable);
                try { iv.fill(9); } catch (e) { seen.push(e.name); }
                try { new DataView(imm).setUint8(0, 1); } catch (e) { seen.push(e.name); }
                const sliced = imm.sliceToImmutable(1, 3);
                seen.push(sliced.immutable, new Uint8Array(sliced).join());
                const ta = new Uint8Array([10, 20]);
                const child = Object.create(ta);
                let coerced = 0;
                const val = { valueOf() { coerced++; return 7; } };
                child[0] = val;
                child[5] = val;
                seen.push(ta[0], child[0] === val, Object.prototype.hasOwnProperty.call(child, "5"), coerced);
                seen.push(new DataView(new Uint8Array([0, 0, 0, 0, 0, 0, 0, 255]).buffer).getBigInt64(0, 0n));
                seen.push(Uint8Array.prototype.toString === Array.prototype.toString);
                document.getElementById("out").textContent = seen.join("|");
                "#,
            )
            .expect("script should run");
        let out = document.borrow().find_element_by_id("out").unwrap();
        assert_eq!(
            document.borrow().element_text_content(out).as_deref(),
            Some(
                "4|8|true|[object SharedArrayBuffer]|8|TypeError|true|false|true|4|1|false|false|TypeError|TypeError|true|2,3|10|true|false|0|255|true"
            )
        );
    }
    #[test]
    fn views_over_a_shared_buffer_read_and_write_its_store() {
        let document =
            crate::dom::Document::parse(r#"<p id="out"></p>"#).expect("document should parse");
        let document = Rc::new(RefCell::new(document));
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime
            .execute(
                r#"
                const seen = [];
                const sab = new SharedArrayBuffer(8, { maxByteLength: 16 });
                const bytes = new Uint8Array(sab);
                const words = new Uint32Array(sab, 0, 2);
                words[0] = 0x04030201;
                bytes.set([9, 8], 4);
                seen.push(bytes.join(), words[1], bytes.length);
                sab.grow(12);
                seen.push(bytes.length, words.length, bytes[11]);
                bytes.copyWithin(1, 0, 3);
                bytes.subarray(4, 8).reverse();
                seen.push(bytes.slice(0, 8).join(), new Uint8Array(sab.slice(1, 3)).join());
                const view = new DataView(sab, 4);
                view.setUint16(6, 0x1234);
                seen.push(view.getUint16(6), view.getUint8(7), view.byteLength);
                seen.push(Atomics.add(words, 0, 1), Atomics.compareExchange(bytes, 10, 0x12, 7), bytes[10]);
                seen.push(new TextDecoder().decode(new Uint8Array(sab, 0, 1)).length, new Blob([bytes]).size);
                const text = new Uint8Array(new SharedArrayBuffer(4));
                seen.push(new TextEncoder().encodeInto("hi", text).written, text.join());
                for (const call of [() => sab.grow(4), () => new SharedArrayBuffer(1, { maxByteLength: 1e12 }),
                                    () => crypto.getRandomValues(bytes)]) {
                    try { call(); } catch (error) { seen.push(error.name); }
                }
                document.getElementById("out").textContent = seen.join("|");
                "#,
            )
            .expect("script should run");
        let out = document.borrow().find_element_by_id("out").unwrap();
        assert_eq!(
            document.borrow().element_text_content(out).as_deref(),
            Some(
                "1,2,3,4,9,8,0,0|2057|8|12|2|0|1,1,2,3,0,0,8,9|1,2|4660|52|8|50462977|18|7\
                 |1|12|2|104,105,0,0|RangeError|RangeError|TypeError"
            )
        );
    }
}
