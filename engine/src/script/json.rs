// JSON.parse per ECMA-404, a strict recursive descent that builds plain objects in source
// order, plus the reviver walk and JSON.stringify with toJSON, replacers and indentation

use super::heap::{Heap, ObjectHandle};
use super::object::{JsObject, ObjectClass, SHARED_KEYS, Shape, Slot, is_symbol_key, new_object};
use super::operations::{is_callable, is_primitive};
use super::*;
use std::borrow::Cow;
use std::mem::MaybeUninit;

// exception-safe stack buffer for up to 4 parsed values without zero/undefined initialization
struct Init4 {
    vals: [MaybeUninit<Value>; 4],
    len: usize,
}

impl Init4 {
    #[inline(always)]
    fn new() -> Self {
        Self {
            vals: [const { MaybeUninit::uninit() }; 4],
            len: 0,
        }
    }

    #[inline(always)]
    fn push(&mut self, value: Value) {
        debug_assert!(self.len < 4);
        unsafe {
            self.vals.get_unchecked_mut(self.len).write(value);
        }
        self.len += 1;
    }

    #[inline(always)]
    fn as_ptr(&self) -> *const Value {
        self.vals.as_ptr().cast::<Value>()
    }

    #[inline(always)]
    fn into_vec(mut self, cap: usize) -> Vec<Value> {
        let mut out = Vec::with_capacity(cap.max(self.len));
        for i in 0..self.len {
            out.push(unsafe { self.vals.get_unchecked(i).assume_init_read() });
        }
        self.len = 0;
        out
    }

    #[inline(always)]
    fn take_count(mut self) -> usize {
        let len = self.len;
        self.len = 0;
        len
    }
}

impl Drop for Init4 {
    fn drop(&mut self) {
        for i in 0..self.len {
            unsafe {
                self.vals.get_unchecked_mut(i).assume_init_drop();
            }
        }
    }
}

const MAX_DEPTH: usize = 512;

// powers of 10 representable exactly in binary64 (10^0..=10^15)
const POW10: [f64; 16] = [
    1.0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15,
];

struct JsonParser<'a> {
    bytes: &'a [u8],
    source: &'a str,
    position: usize,
    heap: Option<&'a Heap>,
    object_proto: Option<&'a ObjectHandle>,
    root_shape: Rc<Shape>,
    prev_shape: Option<Rc<Shape>>,
    str_pool: super::jsstr::StrPoolBatch,
}

pub(super) fn parse(source: &str) -> Result<Value, String> {
    parse_with(source, None, None)
}

fn parse_with(
    source: &str,
    heap: Option<&Heap>,
    object_proto: Option<&ObjectHandle>,
) -> Result<Value, String> {
    let mut parser = JsonParser {
        bytes: source.as_bytes(),
        source,
        position: 0,
        heap,
        object_proto,
        root_shape: Shape::root(),
        prev_shape: None,
        str_pool: super::jsstr::StrPoolBatch::take(),
    };
    parser.skip_whitespace();
    let value = parser.value(0)?;
    parser.skip_whitespace();
    if parser.position < parser.bytes.len() {
        return Err(parser.unexpected());
    }
    Ok(value)
}

#[inline]
fn hex_nibble(byte: u8) -> Option<u16> {
    match byte {
        b'0'..=b'9' => Some((byte - b'0') as u16),
        b'a'..=b'f' => Some((byte - b'a' + 10) as u16),
        b'A'..=b'F' => Some((byte - b'A' + 10) as u16),
        _ => None,
    }
}

#[inline]
fn reserve_slots(slots: &mut Vec<Slot>, shape: &Shape) {
    let len = slots.len();
    if len == slots.capacity() {
        let wanted = if len == 0 {
            shape.longest().clamp(1, 16)
        } else {
            let doubled = (len * 2).max(4);
            shape.longest().clamp(len + 1, doubled)
        };
        slots.reserve_exact(wanted - len);
    }
}

impl<'a> JsonParser<'a> {
    #[inline]
    fn skip_whitespace(&mut self) {
        let bytes = self.bytes;
        let len = bytes.len();
        let mut pos = self.position;
        while pos < len && matches!(bytes[pos], b' ' | b'\t' | b'\n' | b'\r') {
            pos += 1;
        }
        self.position = pos;
    }

    #[cold]
    fn unexpected(&self) -> String {
        match self.source[self.position..].chars().next() {
            Some(character) => format!(
                "Unexpected token '{character}' in JSON at position {}",
                self.position
            ),
            None => "Unexpected end of JSON input".to_string(),
        }
    }

    #[inline]
    fn expect(&mut self, byte: u8) -> Result<(), String> {
        if self.bytes.get(self.position) == Some(&byte) {
            self.position += 1;
            Ok(())
        } else {
            Err(self.unexpected())
        }
    }

    #[inline]
    fn literal(&mut self, word: &[u8], value: Value) -> Result<Value, String> {
        if self.bytes[self.position..].starts_with(word) {
            self.position += word.len();
            Ok(value)
        } else {
            Err(self.unexpected())
        }
    }

    #[inline]
    fn build_object(&self, shape: Rc<Shape>, slots: Vec<Slot>) -> JsObject {
        match self.object_proto {
            Some(proto) => JsObject::from_shape(shape, slots, Some(proto.clone())),
            None => JsObject::from_shape_orphan(shape, slots),
        }
    }

    #[inline]
    fn build_object_inline4(&self, shape: Rc<Shape>, values: Init4) -> JsObject {
        if let (Some(heap), Some(proto)) = (self.heap, self.object_proto) {
            let ptr = values.as_ptr();
            let len = values.take_count();
            debug_assert_eq!(len, shape.len());
            return unsafe {
                JsObject::from_shape_raw_up_to4(heap, shape, ptr, Some(proto.clone()))
            };
        }
        let slots = values
            .into_vec(shape.len())
            .into_iter()
            .map(Slot::Data)
            .collect();
        self.build_object(shape, slots)
    }

    #[inline]
    fn alloc_object(&self, object: JsObject) -> Value {
        match self.heap {
            Some(heap) => Value::Object(heap.alloc_object_fast(object)),
            None => Value::Object(new_object(object)),
        }
    }

    #[inline]
    fn alloc_array(&self, values: Vec<Value>) -> Value {
        match self.heap {
            Some(heap) => Value::Array(heap.alloc_array_fast(values.into())),
            None => Value::Array(super::heap::alloc_array(values.into())),
        }
    }

    #[inline]
    fn alloc_array_inline4(&self, values: Init4) -> Value {
        if let Some(heap) = self.heap {
            let ptr = values.as_ptr();
            let len = values.take_count();
            let data = unsafe { ArrayVec::from_raw_up_to4(heap, ptr, len) };
            return Value::Array(heap.alloc_array_fast(ArrayData::from(data)));
        }
        self.alloc_array(values.into_vec(4))
    }

    fn value(&mut self, depth: usize) -> Result<Value, String> {
        if depth > MAX_DEPTH {
            return Err("JSON nesting exceeds the depth limit".to_string());
        }
        match self.bytes.get(self.position) {
            Some(b'{') => self.object(depth),
            Some(b'[') => self.array(depth),
            Some(b'"') => {
                let (text, ascii) = self.scan_str_ascii()?;
                Ok(match text {
                    Cow::Borrowed(slice) if ascii => Value::String(self.str_pool.new_ascii(slice)),
                    Cow::Borrowed(slice) => Value::String(self.str_pool.new_str(slice)),
                    Cow::Owned(owned) => Value::String(JsStr::from(owned)),
                })
            }
            Some(b't') => self.literal(b"true", Value::Bool(true)),
            Some(b'f') => self.literal(b"false", Value::Bool(false)),
            Some(b'n') => self.literal(b"null", Value::Null),
            Some(b'-' | b'0'..=b'9') => self.number(),
            _ => Err(self.unexpected()),
        }
    }

    fn object(&mut self, depth: usize) -> Result<Value, String> {
        self.position += 1;
        self.skip_whitespace();
        if self.bytes.get(self.position) == Some(&b'}') {
            self.position += 1;
            let object = self.build_object(self.root_shape.clone(), Vec::new());
            return Ok(self.alloc_object(object));
        }
        if let Some(target) = self
            .prev_shape
            .as_ref()
            .filter(|s| (1..=4).contains(&s.len()))
            .cloned()
        {
            return self.object_predicted(depth, target);
        }
        self.object_general(depth, self.root_shape.clone(), Vec::new(), None)
    }

    fn object_predicted(&mut self, depth: usize, target: Rc<Shape>) -> Result<Value, String> {
        let expected = target.len();
        let mut vals = Init4::new();
        let mut first = true;
        loop {
            if !first && self.bytes.get(self.position) != Some(&b'"') {
                self.skip_whitespace();
            }
            first = false;
            if self.bytes.get(self.position) != Some(&b'"') {
                return Err(self.unexpected());
            }
            // raw prefix match is equivalent to scan_str only when the key has no quote,
            // backslash, or control byte that json would escape or reject
            let unmatched_key = if vals.len < expected {
                let expected_key = target.keys[vals.len].as_bytes();
                let rest = &self.bytes[self.position + 1..];
                if rest.starts_with(expected_key)
                    && rest.get(expected_key.len()) == Some(&b'"')
                    && !expected_key
                        .iter()
                        .any(|&b| b == b'"' || b == b'\\' || b < 0x20)
                {
                    self.position += 1 + expected_key.len() + 1;
                    None
                } else {
                    Some(self.scan_str()?)
                }
            } else {
                Some(self.scan_str()?)
            };
            if self.bytes.get(self.position) == Some(&b':') {
                self.position += 1;
            } else {
                self.skip_whitespace();
                self.expect(b':')?;
            }
            if self
                .bytes
                .get(self.position)
                .is_some_and(|&b| matches!(b, b' ' | b'\t' | b'\n' | b'\r'))
            {
                self.skip_whitespace();
            }
            let value = self.value(depth + 1)?;
            if let Some(key) = unmatched_key {
                if vals.len < expected && target.keys[vals.len].as_ref() == key.as_ref() {
                    vals.push(value);
                } else {
                    let (shape, slots) = self.replay_prefix(&target, vals, expected + 1);
                    return self.object_general(depth, shape, slots, Some((key, value)));
                }
            } else {
                vals.push(value);
            }
            let next = match self.bytes.get(self.position) {
                Some(b @ (b',' | b'}')) => Some(*b),
                _ => {
                    self.skip_whitespace();
                    self.bytes.get(self.position).copied()
                }
            };
            match next {
                Some(b',') => self.position += 1,
                Some(b'}') => {
                    self.position += 1;
                    if vals.len == expected {
                        let object = self.build_object_inline4(target, vals);
                        return Ok(self.alloc_object(object));
                    }
                    let count = vals.len;
                    let (shape, slots) = self.replay_prefix(&target, vals, count);
                    if shape.len() <= 4 {
                        self.prev_shape = Some(shape.clone());
                    }
                    let object = self.build_object(shape, slots);
                    return Ok(self.alloc_object(object));
                }
                _ => return Err(self.unexpected()),
            }
        }
    }

    #[cold]
    fn replay_prefix(&self, target: &Shape, vals: Init4, cap: usize) -> (Rc<Shape>, Vec<Slot>) {
        let mut shape = self.root_shape.clone();
        let values = vals.into_vec(cap);
        let mut slots = Vec::with_capacity(cap.max(values.len()));
        for (i, v) in values.into_iter().enumerate() {
            let k = target.keys[i].as_ref();
            shape = shape
                .transition_data_existing(k)
                .unwrap_or_else(|| shape.transition_data(k));
            slots.push(Slot::Data(v));
        }
        (shape, slots)
    }

    fn object_general(
        &mut self,
        depth: usize,
        shape: Rc<Shape>,
        slots: Vec<Slot>,
        pending: Option<(Cow<'a, str>, Value)>,
    ) -> Result<Value, String> {
        enum ObjBuilder {
            Shared(Rc<Shape>, Vec<Slot>),
            Own(JsObject),
        }
        let mut builder = ObjBuilder::Shared(shape, slots);
        let insert_kv = |this: &Self, builder: &mut ObjBuilder, key: Cow<'a, str>, value: Value| {
            match builder {
                ObjBuilder::Shared(shape, slots) => {
                    if shape.len() < SHARED_KEYS
                        && let Some(next) = shape.transition_data_existing(&key)
                    {
                        *shape = next;
                        reserve_slots(slots, shape);
                        slots.push(Slot::Data(value));
                    } else if let Some(pos) = shape.key_position(&key) {
                        slots[pos] = Slot::Data(value);
                    } else if shape.len() < SHARED_KEYS {
                        *shape = shape.transition_data(&key);
                        reserve_slots(slots, shape);
                        slots.push(Slot::Data(value));
                    } else {
                        let owned_shape = shape.clone();
                        let owned_slots = std::mem::take(slots);
                        let mut object = this.build_object(owned_shape, owned_slots);
                        object.insert(key.into_owned(), value);
                        *builder = ObjBuilder::Own(object);
                    }
                }
                ObjBuilder::Own(object) => {
                    object.insert(key.into_owned(), value);
                }
            }
        };
        let mut first = true;
        if let Some((key, value)) = pending {
            insert_kv(self, &mut builder, key, value);
            first = false;
            self.skip_whitespace();
            match self.bytes.get(self.position) {
                Some(b',') => self.position += 1,
                Some(b'}') => {
                    self.position += 1;
                    let object = match builder {
                        ObjBuilder::Shared(shape, slots) => {
                            if shape.len() <= 4 {
                                self.prev_shape = Some(shape.clone());
                            }
                            self.build_object(shape, slots)
                        }
                        ObjBuilder::Own(object) => object,
                    };
                    return Ok(self.alloc_object(object));
                }
                _ => return Err(self.unexpected()),
            }
        }
        loop {
            if !first {
                self.skip_whitespace();
            }
            first = false;
            if self.bytes.get(self.position) != Some(&b'"') {
                return Err(self.unexpected());
            }
            let key = self.scan_str()?;
            self.skip_whitespace();
            self.expect(b':')?;
            self.skip_whitespace();
            let value = self.value(depth + 1)?;
            insert_kv(self, &mut builder, key, value);
            self.skip_whitespace();
            match self.bytes.get(self.position) {
                Some(b',') => self.position += 1,
                Some(b'}') => {
                    self.position += 1;
                    let object = match builder {
                        ObjBuilder::Shared(shape, slots) => {
                            if shape.len() <= 4 {
                                self.prev_shape = Some(shape.clone());
                            }
                            self.build_object(shape, slots)
                        }
                        ObjBuilder::Own(object) => object,
                    };
                    return Ok(self.alloc_object(object));
                }
                _ => return Err(self.unexpected()),
            }
        }
    }

    fn array(&mut self, depth: usize) -> Result<Value, String> {
        self.position += 1;
        self.skip_whitespace();
        if self.bytes.get(self.position) == Some(&b']') {
            self.position += 1;
            return Ok(self.alloc_array(Vec::new()));
        }
        let mut small = Init4::new();
        let mut large: Option<Vec<Value>> = None;
        let mut first = true;
        loop {
            if !first {
                self.skip_whitespace();
            }
            first = false;
            let value = self.value(depth + 1)?;
            if let Some(vec) = large.as_mut() {
                // 4x power-of-two jumps in the mid range halve reallocs without bloating small arrays
                if vec.len() == vec.capacity() && (64..=65536).contains(&vec.capacity()) {
                    vec.reserve_exact(vec.capacity() * 3);
                }
                vec.push(value);
            } else if small.len < 4 {
                small.push(value);
            } else {
                let mut vec = std::mem::replace(&mut small, Init4::new()).into_vec(8);
                vec.push(value);
                large = Some(vec);
            }
            self.skip_whitespace();
            match self.bytes.get(self.position) {
                Some(b',') => self.position += 1,
                Some(b']') => {
                    self.position += 1;
                    return Ok(match large {
                        Some(vec) => self.alloc_array(vec),
                        None => self.alloc_array_inline4(small),
                    });
                }
                _ => return Err(self.unexpected()),
            }
        }
    }

    fn hex4(&mut self) -> Result<u16, String> {
        let bytes = self
            .bytes
            .get(self.position..self.position + 4)
            .ok_or_else(|| "Bad Unicode escape in JSON".to_string())?;
        let (Some(a), Some(b), Some(c), Some(d)) = (
            hex_nibble(bytes[0]),
            hex_nibble(bytes[1]),
            hex_nibble(bytes[2]),
            hex_nibble(bytes[3]),
        ) else {
            return Err("Bad Unicode escape in JSON".to_string());
        };
        self.position += 4;
        Ok((a << 12) | (b << 8) | (c << 4) | d)
    }

    #[inline]
    fn scan_str(&mut self) -> Result<Cow<'a, str>, String> {
        self.position += 1;
        let start = self.position;
        let bytes = self.bytes;
        let len = bytes.len();
        let mut pos = start;
        while pos < len {
            let byte = bytes[pos];
            if byte == b'"' {
                let slice = &self.source[start..pos];
                self.position = pos + 1;
                return Ok(Cow::Borrowed(slice));
            }
            if byte == b'\\' || byte < 0x20 {
                self.position = pos;
                if byte < 0x20 {
                    return Err("Bad control character in string literal in JSON".to_string());
                }
                return self.scan_str_escaped(start);
            }
            pos += 1;
        }
        self.position = pos;
        Err("Unterminated string in JSON".to_string())
    }

    #[inline]
    fn scan_str_ascii(&mut self) -> Result<(Cow<'a, str>, bool), String> {
        self.position += 1;
        let start = self.position;
        let bytes = self.bytes;
        let len = bytes.len();
        let mut pos = start;
        let mut non_ascii = 0u8;
        while pos < len {
            let byte = bytes[pos];
            if byte == b'"' {
                let slice = &self.source[start..pos];
                self.position = pos + 1;
                return Ok((Cow::Borrowed(slice), non_ascii < 0x80));
            }
            if byte == b'\\' || byte < 0x20 {
                self.position = pos;
                if byte < 0x20 {
                    return Err("Bad control character in string literal in JSON".to_string());
                }
                return self.scan_str_escaped(start).map(|text| (text, false));
            }
            non_ascii |= byte;
            pos += 1;
        }
        self.position = pos;
        Err("Unterminated string in JSON".to_string())
    }

    #[cold]
    fn scan_str_escaped(&mut self, start: usize) -> Result<Cow<'a, str>, String> {
        let mut text = String::with_capacity((self.position - start) + 16);
        text.push_str(&self.source[start..self.position]);
        loop {
            match self.bytes.get(self.position) {
                Some(b'"') => {
                    self.position += 1;
                    return Ok(Cow::Owned(text));
                }
                Some(b'\\') => {
                    self.position += 1;
                    let escape = self.bytes.get(self.position).copied();
                    self.position += 1;
                    match escape {
                        Some(b'"') => text.push('"'),
                        Some(b'\\') => text.push('\\'),
                        Some(b'/') => text.push('/'),
                        Some(b'b') => text.push('\u{8}'),
                        Some(b'f') => text.push('\u{c}'),
                        Some(b'n') => text.push('\n'),
                        Some(b'r') => text.push('\r'),
                        Some(b't') => text.push('\t'),
                        Some(b'u') => {
                            let unit = self.hex4()?;
                            if (0xd800..0xdc00).contains(&unit) {
                                if self.bytes[self.position..].starts_with(b"\\u") {
                                    let saved = self.position;
                                    self.position += 2;
                                    let low = self.hex4()?;
                                    if (0xdc00..0xe000).contains(&low) {
                                        let scalar = 0x10000
                                            + (((unit as u32 - 0xd800) << 10)
                                                | (low as u32 - 0xdc00));
                                        text.push(
                                            char::from_u32(scalar)
                                                .unwrap_or(char::REPLACEMENT_CHARACTER),
                                        );
                                    } else {
                                        self.position = saved;
                                        text.push(char::REPLACEMENT_CHARACTER);
                                    }
                                } else {
                                    text.push(char::REPLACEMENT_CHARACTER);
                                }
                            } else if (0xdc00..0xe000).contains(&unit) {
                                text.push(char::REPLACEMENT_CHARACTER);
                            } else {
                                text.push(
                                    char::from_u32(unit as u32)
                                        .unwrap_or(char::REPLACEMENT_CHARACTER),
                                );
                            }
                        }
                        _ => {
                            self.position -= 1;
                            return Err("Bad escaped character in JSON".to_string());
                        }
                    }
                }
                Some(_) => {
                    return Err("Bad control character in string literal in JSON".to_string());
                }
                None => return Err("Unterminated string in JSON".to_string()),
            }
            let chunk_start = self.position;
            let bytes = self.bytes;
            let len = bytes.len();
            let mut pos = chunk_start;
            while pos < len {
                let byte = bytes[pos];
                if byte == b'"' || byte == b'\\' || byte < 0x20 {
                    break;
                }
                pos += 1;
            }
            self.position = pos;
            if pos > chunk_start {
                text.push_str(&self.source[chunk_start..pos]);
            }
        }
    }

    fn number(&mut self) -> Result<Value, String> {
        let start = self.position;
        let bytes = self.bytes;
        let len = bytes.len();
        let mut pos = start;
        let neg = if pos < len && bytes[pos] == b'-' {
            pos += 1;
            true
        } else {
            false
        };
        let mut mantissa: u64 = 0;
        let mut digits: usize;
        match bytes.get(pos) {
            Some(b'0') => {
                pos += 1;
                digits = 1;
            }
            Some(&b @ b'1'..=b'9') => {
                mantissa = (b - b'0') as u64;
                digits = 1;
                pos += 1;
                while pos < len && bytes[pos].is_ascii_digit() {
                    if digits < 16 {
                        mantissa = mantissa * 10 + (bytes[pos] - b'0') as u64;
                    }
                    digits += 1;
                    pos += 1;
                }
            }
            _ => {
                self.position = pos;
                return Err(self.unexpected());
            }
        }
        let mut frac_digits: usize = 0;
        let mut has_exp = false;
        if pos < len && bytes[pos] == b'.' {
            pos += 1;
            if pos >= len || !bytes[pos].is_ascii_digit() {
                self.position = pos;
                return Err(self.unexpected());
            }
            while pos < len && bytes[pos].is_ascii_digit() {
                if digits < 16 {
                    mantissa = mantissa * 10 + (bytes[pos] - b'0') as u64;
                }
                digits += 1;
                frac_digits += 1;
                pos += 1;
            }
        }
        if pos < len && matches!(bytes[pos], b'e' | b'E') {
            has_exp = true;
            pos += 1;
            if pos < len && matches!(bytes[pos], b'+' | b'-') {
                pos += 1;
            }
            if pos >= len || !bytes[pos].is_ascii_digit() {
                self.position = pos;
                return Err(self.unexpected());
            }
            while pos < len && bytes[pos].is_ascii_digit() {
                pos += 1;
            }
        }
        self.position = pos;
        // single ieee-754 division is bit-exact when mantissa < 2^53 and 10^frac <= 10^15
        if !has_exp && digits <= 15 && frac_digits <= 15 {
            let value = if frac_digits == 0 {
                mantissa as f64
            } else {
                (mantissa as f64) / POW10[frac_digits]
            };
            return Ok(Value::Number(if neg { -value } else { value }));
        }
        self.source[start..self.position]
            .parse::<f64>()
            .map(Value::Number)
            .map_err(|_| self.unexpected())
    }
}

// JSON.stringify's string quoting
pub(crate) fn quote(text: &str) -> String {
    let mut quoted = String::with_capacity(text.len() + 2);
    quote_to(&mut quoted, text);
    quoted
}

fn quote_to(out: &mut String, text: &str) {
    out.push('"');
    let mut copied = 0;
    for (at, byte) in text.bytes().enumerate() {
        if byte >= 0x20 && byte != b'"' && byte != b'\\' {
            continue;
        }
        out.push_str(&text[copied..at]);
        push_escaped(out, char::from(byte));
        copied = at + 1;
    }
    out.push_str(&text[copied..]);
    out.push('"');
}

fn push_escaped(out: &mut String, character: char) {
    match character {
        '"' => out.push_str("\\\""),
        '\\' => out.push_str("\\\\"),
        '\u{8}' => out.push_str("\\b"),
        '\u{c}' => out.push_str("\\f"),
        '\n' => out.push_str("\\n"),
        '\r' => out.push_str("\\r"),
        '\t' => out.push_str("\\t"),
        character if (character as u32) < 0x20 => {
            out.push_str(&format!("\\u{:04x}", character as u32));
        }
        character => out.push(character),
    }
}

fn quote_js_to(out: &mut String, text: &JsStr) {
    let Some(units) = text.surrogate_units() else {
        return quote_to(out, text);
    };
    out.push('"');
    for unit in char::decode_utf16(units.iter().copied()) {
        match unit {
            Ok(character) => push_escaped(out, character),
            Err(alone) => out.push_str(&format!("\\u{:04x}", alone.unpaired_surrogate())),
        }
    }
    out.push('"');
}

// what a value is held by, spelled out only for the code that asks for its name
#[derive(Clone, Copy)]
enum Key<'a> {
    Name(&'a str),
    Index(usize),
}

impl Key<'_> {
    fn value(self) -> Value {
        match self {
            Self::Name(name) => Value::String(name.into()),
            Self::Index(index) => Value::String(index.to_string().into()),
        }
    }
}

struct Stringifier {
    out: String,
    replacer: Option<Value>,
    allowed: Option<Vec<String>>,
    gap: String,
    indent: String,
    stack: Vec<usize>,
}

impl Stringifier {
    fn separate(&mut self, follows: bool) {
        if follows {
            self.out.push(',');
        }
        self.break_line();
    }

    fn break_line(&mut self) {
        if !self.gap.is_empty() {
            self.out.push('\n');
            self.out.push_str(&self.indent);
        }
    }
}

fn identity(value: &Value) -> Option<usize> {
    match value {
        Value::Object(object) => Some(object.id()),
        Value::Array(array) => Some(array.id()),
        _ => None,
    }
}

enum ParseRecord {
    Primitive(Value, String),
    Array(Value, Vec<ParseRecord>),
    Object(Value, Vec<(String, ParseRecord)>),
}

impl ParseRecord {
    fn value(&self) -> &Value {
        match self {
            Self::Primitive(value, _) | Self::Array(value, _) | Self::Object(value, _) => value,
        }
    }
}

fn parse_with_records(
    source: &str,
    heap: Option<&Heap>,
    object_proto: Option<&ObjectHandle>,
) -> Result<(Value, ParseRecord), String> {
    let mut parser = JsonParser {
        bytes: source.as_bytes(),
        source,
        position: 0,
        heap,
        object_proto,
        root_shape: Shape::root(),
        prev_shape: None,
        str_pool: super::jsstr::StrPoolBatch::take(),
    };
    parser.skip_whitespace();
    let (value, record) = parser.value_with_record(0)?;
    parser.skip_whitespace();
    if parser.position < parser.bytes.len() {
        return Err(parser.unexpected());
    }
    Ok((value, record))
}

impl<'a> JsonParser<'a> {
    fn value_with_record(&mut self, depth: usize) -> Result<(Value, ParseRecord), String> {
        if depth > MAX_DEPTH {
            return Err("JSON nesting exceeds the depth limit".to_string());
        }
        match self.bytes.get(self.position) {
            Some(b'{') => {
                self.position += 1;
                self.skip_whitespace();
                let mut entries: Vec<(String, ParseRecord)> = Vec::new();
                let mut object =
                    JsObject::with_prototype(self.object_proto.cloned(), ObjectClass::Ordinary);
                if self.bytes.get(self.position) == Some(&b'}') {
                    self.position += 1;
                    let val = self.alloc_object(object);
                    return Ok((val.clone(), ParseRecord::Object(val, entries)));
                }
                loop {
                    self.skip_whitespace();
                    if self.bytes.get(self.position) != Some(&b'"') {
                        return Err(self.unexpected());
                    }
                    let key = self.scan_str()?.into_owned();
                    self.skip_whitespace();
                    self.expect(b':')?;
                    self.skip_whitespace();
                    let (val, rec) = self.value_with_record(depth + 1)?;
                    object.insert(key.clone(), val);
                    if let Some((_, existing)) = entries.iter_mut().find(|(k, _)| *k == key) {
                        *existing = rec;
                    } else {
                        entries.push((key, rec));
                    }
                    self.skip_whitespace();
                    match self.bytes.get(self.position) {
                        Some(b',') => self.position += 1,
                        Some(b'}') => {
                            self.position += 1;
                            let val = self.alloc_object(object);
                            return Ok((val.clone(), ParseRecord::Object(val, entries)));
                        }
                        _ => return Err(self.unexpected()),
                    }
                }
            }
            Some(b'[') => {
                self.position += 1;
                let mut values = Vec::new();
                let mut records = Vec::new();
                self.skip_whitespace();
                if self.bytes.get(self.position) == Some(&b']') {
                    self.position += 1;
                    let val = self.alloc_array(values);
                    return Ok((val.clone(), ParseRecord::Array(val, records)));
                }
                loop {
                    self.skip_whitespace();
                    let (val, rec) = self.value_with_record(depth + 1)?;
                    values.push(val);
                    records.push(rec);
                    self.skip_whitespace();
                    match self.bytes.get(self.position) {
                        Some(b',') => self.position += 1,
                        Some(b']') => {
                            self.position += 1;
                            let val = self.alloc_array(values);
                            return Ok((val.clone(), ParseRecord::Array(val, records)));
                        }
                        _ => return Err(self.unexpected()),
                    }
                }
            }
            _ => {
                let start = self.position;
                let value = self.value(depth)?;
                let raw = self.source[start..self.position].to_string();
                Ok((value.clone(), ParseRecord::Primitive(value, raw)))
            }
        }
    }
}

impl ScriptRuntime {
    pub(super) fn parse_json_str(&mut self, source: &str) -> Result<Value, ScriptError> {
        let _heap = super::heap::enter(self.heap_id);
        let heap = unsafe { &*super::heap::heap_ptr(self.heap_id) };
        parse_with(source, Some(heap), Some(&self.intrinsics.object_prototype))
            .map_err(|message| self.throw_error("SyntaxError", message))
    }

    pub(super) fn json_parse(&mut self, text: Value, reviver: Value) -> Result<Value, ScriptError> {
        let _heap = super::heap::enter(self.heap_id);
        let heap = unsafe { &*super::heap::heap_ptr(self.heap_id) };
        if !is_callable(&reviver) {
            let parsed = match text {
                Value::String(text) => {
                    parse_with(&text, Some(heap), Some(&self.intrinsics.object_prototype))
                }
                other => {
                    let text = self.coerce_string(other)?;
                    parse_with(&text, Some(heap), Some(&self.intrinsics.object_prototype))
                }
            };
            return parsed.map_err(|message| self.throw_error("SyntaxError", message));
        }
        let source = match text {
            Value::String(text) => text.to_string(),
            other => self.coerce_string(other)?,
        };
        let (value, record) =
            parse_with_records(&source, Some(heap), Some(&self.intrinsics.object_prototype))
                .map_err(|message| self.throw_error("SyntaxError", message))?;
        let root = self.new_plain_object();
        root.borrow_mut().insert(String::new(), value);
        self.internalize(Value::Object(root), String::new(), &reviver, Some(&record))
    }

    fn internalize(
        &mut self,
        holder: Value,
        key: String,
        reviver: &Value,
        record: Option<&ParseRecord>,
    ) -> Result<Value, ScriptError> {
        let value = self.get_property(&holder, &key)?;
        let matched = record.filter(|rec| super::operations::same_value(&value, rec.value()));
        let context = self.new_plain_object();
        match &value {
            Value::Array(_) => {
                let length = self.array_like_length(&value)?;
                for index in 0..length {
                    let name = index.to_string();
                    let child = matched.and_then(|rec| match rec {
                        ParseRecord::Array(_, items) => items.get(index as usize),
                        _ => None,
                    });
                    let element = self.internalize(value.clone(), name.clone(), reviver, child)?;
                    if matches!(element, Value::Undefined) {
                        self.delete_property(&value, &name, false)?;
                    } else if self
                        .create_data_property_or_throw(&value, name, element)
                        .is_err()
                    {
                        self.pending_exception = None;
                    }
                }
            }
            // an array behind a proxy is walked by index too, as IsArray sees through proxies
            Value::Object(_) if self.is_array(&value)? => {
                let length = self.array_like_length(&value)?;
                for index in 0..length {
                    let name = index.to_string();
                    let child = matched.and_then(|rec| match rec {
                        ParseRecord::Array(_, items) => items.get(index as usize),
                        _ => None,
                    });
                    let element = self.internalize(value.clone(), name.clone(), reviver, child)?;
                    if matches!(element, Value::Undefined) {
                        self.delete_property(&value, &name, false)?;
                    } else if let Value::Object(obj) = &value
                        && let Some(proxy) = super::reflect::proxy_of(obj)
                    {
                        let desc = self.object_from_entries(vec![
                            ("value".to_string(), element),
                            ("writable".to_string(), Value::Bool(true)),
                            ("enumerable".to_string(), Value::Bool(true)),
                            ("configurable".to_string(), Value::Bool(true)),
                        ]);
                        let _ = self.proxy_define(&proxy, &name, &desc)?;
                    } else if self
                        .create_data_property_or_throw(&value, name, element)
                        .is_err()
                    {
                        self.pending_exception = None;
                    }
                }
            }
            Value::Object(_) => {
                let keys: Vec<String> = self
                    .own_enumerable_entries(&value)?
                    .into_iter()
                    .map(|(key, _)| key)
                    .filter(|key| !is_symbol_key(key))
                    .collect();
                for name in keys {
                    let child = matched.and_then(|rec| match rec {
                        ParseRecord::Object(_, entries) => {
                            entries.iter().find(|(k, _)| *k == name).map(|(_, r)| r)
                        }
                        _ => None,
                    });
                    let element = self.internalize(value.clone(), name.clone(), reviver, child)?;
                    if matches!(element, Value::Undefined) {
                        self.delete_property(&value, &name, false)?;
                    } else if let Value::Object(obj) = &value
                        && let Some(proxy) = super::reflect::proxy_of(obj)
                    {
                        let desc = self.object_from_entries(vec![
                            ("value".to_string(), element),
                            ("writable".to_string(), Value::Bool(true)),
                            ("enumerable".to_string(), Value::Bool(true)),
                            ("configurable".to_string(), Value::Bool(true)),
                        ]);
                        let _ = self.proxy_define(&proxy, &name, &desc)?;
                    } else if self
                        .create_data_property_or_throw(&value, name, element)
                        .is_err()
                    {
                        self.pending_exception = None;
                    }
                }
            }
            _ => {
                if let Some(ParseRecord::Primitive(_, raw)) = matched {
                    context.borrow_mut().define(
                        "source".to_string(),
                        super::object::Property::data(Value::String(raw.clone().into())),
                    );
                }
            }
        }
        self.call_function(
            reviver.clone(),
            holder,
            vec![Value::String(key.into()), value, Value::Object(context)],
        )
    }

    // JSON.stringify; None is the undefined result for values JSON cannot represent
    pub(super) fn json_stringify(
        &mut self,
        value: Value,
        replacer: Value,
        space: Value,
    ) -> Result<Option<String>, ScriptError> {
        let mut stringifier = Stringifier {
            out: String::new(),
            replacer: None,
            allowed: None,
            gap: String::new(),
            indent: String::new(),
            stack: Vec::new(),
        };
        if is_callable(&replacer) {
            stringifier.replacer = Some(replacer);
        } else if self.is_array(&replacer)? {
            let mut allowed = Vec::new();
            let len = self.array_like_length(&replacer)?;
            let limit = len.min(MAX_RUNTIME_ARRAY_LENGTH as u64);
            for k in 0..limit {
                let item = self.get_property(&replacer, &k.to_string())?;
                let wrapped = matches!(&item, Value::Object(object) if matches!(object.borrow().class, ObjectClass::String(_) | ObjectClass::Number(_)));
                let key = match &item {
                    Value::String(text) => Some(text.to_string()),
                    Value::Number(number) => Some(number_to_string(*number)),
                    _ if wrapped => Some(self.coerce_string(item.clone())?),
                    _ => None,
                };
                if let Some(key) = key
                    && !allowed.contains(&key)
                {
                    allowed.push(key);
                }
            }
            stringifier.allowed = Some(allowed);
        }
        let space_kind = match &space {
            Value::Object(object) => match &object.borrow().class {
                ObjectClass::Number(_) => 1u8,
                ObjectClass::String(_) => 2,
                _ => 0,
            },
            _ => 0,
        };
        let space = match space_kind {
            1 => Value::Number(self.coerce_number(space)?),
            2 => Value::String(self.coerce_string(space)?.into()),
            _ => space,
        };
        stringifier.gap = match space {
            Value::Number(number) => " ".repeat(number.clamp(0.0, 10.0) as usize),
            Value::String(text) => text.chars().take(10).collect(),
            _ => String::new(),
        };
        let wrapper = self.new_plain_object();
        wrapper.borrow_mut().insert(String::new(), value);
        let written =
            self.serialize_property(&mut stringifier, Key::Name(""), &Value::Object(wrapper))?;
        Ok(written.then_some(stringifier.out))
    }

    // a frozen, prototype-less object holding JSON text for a primitive, as JSON.rawJSON gives
    pub(super) fn raw_json(&mut self, text: Value) -> Result<Value, ScriptError> {
        let text = self.coerce_string(text)?;
        let padded = |character: Option<char>| matches!(character, Some('\t' | '\n' | '\r' | ' '));
        if text.is_empty() || padded(text.chars().next()) || padded(text.chars().last()) {
            return Err(self.throw_error("SyntaxError", "Invalid value for JSON.rawJSON"));
        }
        let parsed = self.json_parse(Value::String(text.as_str().into()), Value::Undefined)?;
        if !is_primitive(&parsed) {
            return Err(self.throw_error(
                "SyntaxError",
                "JSON.rawJSON cannot hold an object or an array",
            ));
        }
        let mut object = JsObject::with_prototype(None, ObjectClass::RawJson);
        object.insert("rawJSON".to_string(), Value::String(text.into()));
        object.freeze(false);
        Ok(Value::Object(new_object(object)))
    }

    // writes the text of a property, or nothing for one JSON has no text for
    fn serialize_property(
        &mut self,
        state: &mut Stringifier,
        key: Key<'_>,
        holder: &Value,
    ) -> Result<bool, ScriptError> {
        let mut value = match key {
            Key::Name(name) => self.get_property(holder, name)?,
            Key::Index(index) => self.get_index(holder, Value::Number(index as f64))?,
        };
        if !is_primitive(&value) || matches!(value, Value::BigInt(_)) {
            let to_json = self.get_property(&value, "toJSON")?;
            if is_callable(&to_json) {
                value = self.call_function(to_json, value, vec![key.value()])?;
            }
        }
        if let Some(replacer) = state.replacer.clone() {
            value = self.call_function(replacer, holder.clone(), vec![key.value(), value])?;
        }
        let unwrapped = match &value {
            Value::Object(object) => match &object.borrow().class {
                ObjectClass::Number(_) => Some(1),
                ObjectClass::String(_) => Some(2),
                ObjectClass::Boolean(_) => Some(3),
                ObjectClass::BigInt(_) => Some(4),
                _ => None,
            },
            _ => None,
        };
        value = match unwrapped {
            Some(1) => Value::Number(self.coerce_number(value)?),
            Some(2) => Value::String(self.coerce_string(value)?.into()),
            Some(3) => match &value {
                Value::Object(object) => match &object.borrow().class {
                    ObjectClass::Boolean(flag) => Value::Bool(*flag),
                    _ => Value::Undefined,
                },
                _ => Value::Undefined,
            },
            Some(_) => match &value {
                Value::Object(object) => match &object.borrow().class {
                    ObjectClass::BigInt(bigint) => Value::BigInt(bigint.clone()),
                    _ => Value::Undefined,
                },
                _ => Value::Undefined,
            },
            None => value,
        };
        if let Value::Object(object) = &value
            && matches!(object.borrow().class, ObjectClass::RawJson)
        {
            let text = self.get_property(&value, "rawJSON")?;
            state.out.push_str(&self.coerce_string(text)?);
            return Ok(true);
        }
        match value {
            Value::Null => state.out.push_str("null"),
            Value::Bool(flag) => state.out.push_str(if flag { "true" } else { "false" }),
            Value::String(text) => quote_js_to(&mut state.out, &text),
            Value::Number(number) if number.is_finite() => {
                state.out.push_str(&number_to_string(number));
            }
            Value::Number(_) => state.out.push_str("null"),
            Value::Undefined | Value::Symbol(_) | Value::Uninitialized => return Ok(false),
            Value::BigInt(_) => {
                return Err(self.type_error("Do not know how to serialize a BigInt"));
            }
            ref callable if is_callable(callable) => return Ok(false),
            ref array if self.is_array(array)? => self.serialize_array(state, array)?,
            ref object => self.serialize_object(state, object)?,
        }
        Ok(true)
    }

    fn enter(&mut self, state: &mut Stringifier, value: &Value) -> Result<(), ScriptError> {
        if let Some(address) = identity(value) {
            if state.stack.contains(&address) {
                return Err(self.type_error("Converting circular structure to JSON"));
            }
            state.stack.push(address);
        }
        if state.stack.len() > 1000 {
            return Err(self.range_error("JSON nesting exceeds the depth limit"));
        }
        Ok(())
    }

    fn serialize_object(
        &mut self,
        state: &mut Stringifier,
        value: &Value,
    ) -> Result<(), ScriptError> {
        self.enter(state, value)?;
        let outer = state.indent.len();
        state.indent.push_str(&state.gap);
        let keys: Vec<String> = match &state.allowed {
            Some(allowed) => allowed.clone(),
            None => self.own_enumerable_keys(value)?,
        };
        state.out.push('{');
        let mut any = false;
        for key in &keys {
            let before = state.out.len();
            state.separate(any);
            quote_to(&mut state.out, key);
            state
                .out
                .push_str(if state.gap.is_empty() { ":" } else { ": " });
            if self.serialize_property(state, Key::Name(key), value)? {
                any = true;
            } else {
                state.out.truncate(before);
            }
        }
        state.indent.truncate(outer);
        if any {
            state.break_line();
        }
        state.out.push('}');
        if identity(value).is_some() {
            state.stack.pop();
        }
        Ok(())
    }

    fn serialize_array(
        &mut self,
        state: &mut Stringifier,
        value: &Value,
    ) -> Result<(), ScriptError> {
        self.enter(state, value)?;
        let outer = state.indent.len();
        state.indent.push_str(&state.gap);
        let length = match value {
            Value::Array(array) => array.borrow().len(),
            proxy => {
                let length = self.get_property(proxy, "length")?;
                let length = self.coerce_number(length)?;
                if length.is_nan() || length <= 0.0 {
                    0
                } else {
                    length.min(MAX_RUNTIME_ARRAY_LENGTH as f64) as usize
                }
            }
        };
        state.out.push('[');
        for index in 0..length {
            state.separate(index > 0);
            if !self.serialize_property(state, Key::Index(index), value)? {
                state.out.push_str("null");
            }
        }
        state.indent.truncate(outer);
        if length > 0 {
            state.break_line();
        }
        state.out.push(']');
        state.stack.pop();
        Ok(())
    }

    // JSON text for host APIs such as Response.json() and history state snapshots
    pub(super) fn json_text(&mut self, value: &Value) -> Result<String, ScriptError> {
        match self.json_stringify(value.clone(), Value::Undefined, Value::Undefined)? {
            Some(text) => Ok(text),
            None => Err(self.type_error("Value is not JSON serializable")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nested_values_in_source_order() {
        let value =
            parse(r#" {"b": [1, -2.5e2, true, null], "a": "x\u00e9\ud83d\ude00\n"} "#).unwrap();
        let Value::Object(object) = value else {
            panic!("expected an object");
        };
        let object = object.borrow();
        assert_eq!(object.keys().collect::<Vec<_>>(), ["b", "a"]);
        assert!(
            matches!(object.get("a"), Some(Value::String(text)) if &**text == "x\u{e9}\u{1f600}\n")
        );
        let Some(Value::Array(array)) = object.get("b") else {
            panic!("expected an array");
        };
        assert!(matches!(array.borrow()[1], Value::Number(number) if number == -250.0));
    }

    #[test]
    fn rejects_what_json_does_not_allow() {
        for text in [
            "",
            "01",
            "1.",
            "'a'",
            "[1,]",
            "{\"a\":1,}",
            "tru",
            "\"\\x\"",
            "[1] 2",
            "NaN",
        ] {
            assert!(parse(text).is_err(), "{text} should not parse");
        }
    }

    #[test]
    fn fast_json_parser_handles_shapes_numbers_duplicates_and_surrogates() {
        // repeated schema objects share the exact same shape id
        let rows = parse(r#"[{"id":1,"name":"a"},{"id":2,"name":"b"},{"id":3,"name":"c"}]"#)
            .expect("rows");
        let Value::Array(arr) = rows else {
            panic!("expected array");
        };
        let arr_ref = arr.borrow();
        let shape_ids: Vec<u32> = arr_ref
            .iter()
            .map(|v| match v {
                Value::Object(o) => o.borrow().shape_id,
                _ => panic!("expected object"),
            })
            .collect();
        assert_ne!(shape_ids[0], 0);
        assert_eq!(shape_ids[0], shape_ids[1]);
        assert_eq!(shape_ids[1], shape_ids[2]);

        // duplicate keys overwrite in place without changing key order
        let dup = parse(r#"{"a":1,"b":2,"a":3,"__proto__":9}"#).expect("dup");
        let Value::Object(dup_obj) = dup else {
            panic!("expected object");
        };
        let dup_ref = dup_obj.borrow();
        assert_eq!(dup_ref.keys().collect::<Vec<_>>(), ["a", "b", "__proto__"]);
        assert!(matches!(dup_ref.get("a"), Some(Value::Number(n)) if *n == 3.0));
        assert!(matches!(dup_ref.get("__proto__"), Some(Value::Number(n)) if *n == 9.0));

        // >64 keys transitions cleanly to own shape without losing keys
        let big_entries: Vec<String> = (0..80).map(|i| format!(r#""k{i}":{i}"#)).collect();
        let big_json = format!("{{{}}}", big_entries.join(","));
        let big = parse(&big_json).expect("big object");
        let Value::Object(big_obj) = big else {
            panic!("expected object");
        };
        let big_ref = big_obj.borrow();
        assert_eq!(big_ref.keys().count(), 80);
        assert!(matches!(big_ref.get("k0"), Some(Value::Number(n)) if *n == 0.0));
        assert!(matches!(big_ref.get("k79"), Some(Value::Number(n)) if *n == 79.0));

        // negative zero, fast integers, exact decimals, and fallback exponents
        for (src, check_neg_zero) in [
            ("-0", true),
            ("-0.0", true),
            ("0", false),
            ("0.1", false),
            ("12.345", false),
            ("-0.0005", false),
            ("999999999999999", false),
            ("9007199254740993", false),
            ("0.0000000000000001", false),
            ("1.23e-10", false),
        ] {
            let Value::Number(actual) = parse(src).expect(src) else {
                panic!("expected number for {src}");
            };
            let expected: f64 = src.parse().unwrap();
            assert_eq!(actual.to_bits(), expected.to_bits(), "mismatch on {src}");
            if check_neg_zero {
                assert!(actual.is_sign_negative());
            }
        }

        // surrogate pairs and unpaired surrogates
        let Value::String(s) =
            parse(r#""\ud83d\ude00|\ud800|\udc00|\ud800\u0041""#).expect("surrogates")
        else {
            panic!("expected string");
        };
        assert_eq!(&*s, "\u{1f600}|\u{fffd}|\u{fffd}|\u{fffd}A");

        // runtime JSON.parse attaches real Object.prototype and enables JIT missing ICs
        let document = crate::dom::Document::parse("<p id='out'></p>").expect("doc");
        let document = Rc::new(RefCell::new(document));
        let mut rt = ScriptRuntime::new(document.clone());
        rt.execute(
            r#"
            const raw = '[{"a":1,"b":"ok"},{"a":2,"b":"yes","__proto__":7}]';
            let hits = 0;
            for (let i = 0; i < 30; i++) {
                const parsed = JSON.parse(raw);
                if (Object.getPrototypeOf(parsed[0]) !== Object.prototype) throw new Error("proto0");
                if (Object.getPrototypeOf(parsed[1]) !== Object.prototype) throw new Error("proto1");
                if (parsed[1]["__proto__"] !== 7) throw new Error("ownproto");
                if (parsed[0].missing !== undefined) throw new Error("missing");
                hits += parsed[0].a + parsed[1].a;
            }
            document.getElementById("out").textContent = String(hits);
            "#,
        )
        .expect("runtime json parse");
        let out = document.borrow().find_element_by_id("out").unwrap();
        assert_eq!(
            document.borrow().element_text_content(out).as_deref(),
            Some("90")
        );
    }

    #[test]
    fn stringify_writes_what_the_spec_does() {
        let document = crate::dom::Document::parse("<p id='out'></p>").expect("doc");
        let document = Rc::new(RefCell::new(document));
        let mut rt = ScriptRuntime::new(document.clone());
        rt.execute(
            r#"
            const bad = [];
            const same = (value, wanted, ...rest) => {
                const got = JSON.stringify(value, ...rest);
                if (got !== wanted) bad.push(String(got) + " is not " + wanted);
            };
            const none = { a: undefined, b() {}, c: Symbol("c") };
            same({ a: 1, u: undefined, f() {}, b: [undefined, () => 1, null, , true], c: {}, d: [] },
                '{"a":1,"b":[null,null,null,null,true],"c":{},"d":[]}');
            same({ a: 1, u: undefined, b: [1, [], {}, { x: "y" }], n: none },
                '{\n  "a": 1,\n  "b": [\n    1,\n    [],\n    {},\n    {\n      "x": "y"\n    }\n  ],\n  "n": {}\n}', null, 2);
            same([none, { ...none, z: 1 }], '[\n-{},\n-{\n--"z": 1\n-}\n]', null, "-");
            same(undefined, undefined);
            same(none.b, undefined);
            same('a"\\\b\f\n\r\t\u0001\u001f\u007f\u00e9\u{1f600}/',
                '"a\\"\\\\\\b\\f\\n\\r\\t\\u0001\\u001f\u007f\u00e9\u{1f600}/"');
            same('\ud800"\u{1f600}\n\udc00', '"\\ud800\\"\u{1f600}\\n\\udc00"');
            same({ 'k"\n\u00e9': -0, big: 1e21, nan: NaN, half: 0.5 },
                '{"k\\"\\n\u00e9":0,"big":1e+21,"nan":null,"half":0.5}');
            const names = [];
            const named = { toJSON(key) { names.push(typeof key + key); return key; } };
            same({ a: named, l: [named, named] }, '{"a":"a","l":["0","1"]}');
            same([5, { b: 6, c: 7 }], '[6,{"b":7}]', function (key, value) {
                names.push(typeof key + key);
                return key === "c" ? undefined : typeof value === "number" ? value + 1 : value;
            });
            if (names.join() !== "stringa,string0,string1,string,string0,string1,stringb,stringc") bad.push(names.join());
            same({ a: { b: 1, c: 2 }, c: 3 }, '{"c":3,"a":{"c":2}}', ["c", "a"]);
            same(new Proxy([1, undefined, { a: 1 }], {}), '[1,null,{"a":1}]');
            same(new Proxy({ a: 1, b: undefined }, {}), '{"a":1}');
            Array.prototype[1] = "from the prototype";
            same([1, , 3], '[1,"from the prototype",3]');
            delete Array.prototype[1];
            const round = { a: [] };
            round.a.push(round);
            try { JSON.stringify(round); bad.push("no error"); } catch (error) { if (!(error instanceof TypeError)) bad.push(String(error)); }
            document.getElementById("out").textContent = bad.join("; ");
            "#,
        )
        .expect("runtime json stringify");
        let out = document.borrow().find_element_by_id("out").unwrap();
        assert_eq!(
            document.borrow().element_text_content(out).as_deref(),
            Some("")
        );
    }

    #[test]
    fn repeated_small_objects_own_their_text() {
        let document = crate::dom::Document::parse("<p id='out'></p>").expect("a document");
        let mut runtime = ScriptRuntime::new(Rc::new(std::cell::RefCell::new(document)));
        runtime
            .execute(
                r#"
                const source = Array.from({ length: 200 }, (_, i) => ({ id: i, name: 'the name ' + i }));
                const rows = JSON.parse(JSON.stringify(source));
                const more = JSON.parse('[' + JSON.stringify(source[0]) + ',{"id":"other text","a":"b"}]');
                rows.forEach((row, i) => {
                    row.name += '!';
                    if (row.name !== 'the name ' + i + '!') throw new Error(row.name);
                });
                if (more[1].id !== 'other text') throw new Error(more[1].id);
                "#,
            )
            .unwrap();
    }

    #[test]
    fn arrays_and_objects_of_one_number_are_no_cycle() {
        let document = crate::dom::Document::parse("<p></p>").unwrap();
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
        runtime
            .execute(
                r#"
                const all = [];
                for (let i = 0; i < 3000; i++) all.push([{ id: i, list: [i] }]);
                const text = JSON.stringify(all);
                if (JSON.stringify(JSON.parse(text)) !== text) throw new Error("changed");
                const list = [];
                for (let i = 0; i < 3000; i++) list[i] = { id: i };
                if (JSON.parse(JSON.stringify(list)).length !== 3000) throw new Error("length");
                list[7].list = list;
                try { JSON.stringify(list); } catch (error) { list.error = error.name; }
                if (list.error !== "TypeError") throw new Error("a cycle passed");
                "#,
            )
            .unwrap();
    }

    #[test]
    fn predicted_keys_handle_escapes_duplicates_controls_and_large_arrays() {
        // escaped key matching predicted shape stays valid and preserves values
        let Value::Array(arr) =
            parse(r#"[{"a":1,"é":2},{"\u0061":3,"é":4},{"é":5,"a":6},{"a":7,"a":8}]"#)
                .expect("predicted escape/order/dup")
        else {
            panic!("expected array");
        };
        let items = arr.borrow();
        assert_eq!(items.len(), 4);
        let obj = |i: usize| match &items[i] {
            Value::Object(o) => o.clone(),
            _ => panic!("expected object at {i}"),
        };
        assert!(matches!(obj(1).borrow().get("a"), Some(Value::Number(n)) if *n == 3.0));
        assert!(matches!(obj(1).borrow().get("é"), Some(Value::Number(n)) if *n == 4.0));
        assert!(matches!(obj(2).borrow().get("a"), Some(Value::Number(n)) if *n == 6.0));
        assert!(matches!(obj(2).borrow().get("é"), Some(Value::Number(n)) if *n == 5.0));
        assert!(matches!(obj(3).borrow().get("a"), Some(Value::Number(n)) if *n == 8.0));

        // keys containing quotes, backslashes, or control bytes must not match raw unescaped input
        assert!(parse(r#"[{"a\"b":1},{"a"b":2}]"#).is_err());
        assert!(parse("[{\"a\\nb\":1},{\"a\nb\":2}]").is_err());
        assert!(parse(r#"[{"a\"b":1},{"a\"b":2}]"#).is_ok());
        let Value::Array(bs) = parse(r#"[{"a\\b":1},{"a\b":2}]"#).expect("escaped backslash key")
        else {
            panic!("expected array");
        };
        let bs_items = bs.borrow();
        let Value::Object(bs1) = &bs_items[1] else {
            panic!("expected object");
        };
        assert!(matches!(bs1.borrow().get("a\u{8}"), Some(Value::Number(n)) if *n == 2.0));
        assert!(bs1.borrow().get(r"a\b").is_none());

        // large array spans the 4x reserve growth path above 64 elements
        let nums: Vec<String> = (0..300).map(|i| i.to_string()).collect();
        let Value::Array(big) = parse(&format!("[{}]", nums.join(","))).expect("large array")
        else {
            panic!("expected array");
        };
        assert_eq!(big.borrow().len(), 300);
        assert!(matches!(big.borrow()[299], Value::Number(n) if n == 299.0));
    }
}
