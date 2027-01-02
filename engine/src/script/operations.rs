// abstract operations from the language specification: type conversion, the operators,
// property access across ordinary objects and host values, globals and the iteration protocol

use super::ast::BinaryOperator;
use super::object::{
    ATTR_ACCESSOR, ATTR_DATA, JsObject, ObjectClass, ObjectHandle, PRIVATE_PREFIX, Property, Shape,
    Slot, array_index, new_object,
};
use super::vm::{DelegateResult, ResumeMode};
use super::*;

// how the vm names a value it starts iterating, as v8's call printer finds it
pub(super) enum Callsite {
    // the whole not-iterable message, from the iterated source
    Source(JsStr),
    // the source of a spread call argument
    Argument(JsStr),
}

// the iteration state behind for-of, spread and destructuring; host collections iterate a
// snapshot, arrays read live by index, and other objects go through next()
pub(super) enum VmIterator {
    Array {
        array: ArrayHandle,
        index: usize,
    },
    List {
        values: Vec<Value>,
        index: usize,
    },
    // a node list read again at each step, since a live one changes as the loop runs
    Nodes {
        list: super::NodeListHandle,
        index: usize,
    },
    Keys {
        keys: Rc<[JsStr]>,
        index: usize,
        object: Value,
        cached_shape_id: u32,
    },
    Object {
        iterator: Value,
        next: Value,
    },
    AsyncFromSync(Box<VmIterator>),
    Done,
}

impl VmIterator {
    pub(super) fn trace(&self, tracer: &mut super::heap::Tracer) {
        match self {
            Self::Array { array, .. } => tracer.mark_array(array.clone()),
            Self::List { values, .. } => {
                for value in values {
                    tracer.trace_value(value);
                }
            }
            Self::Nodes { list, .. } => tracer.trace_value(&Value::NodeList(list.clone())),
            Self::Keys { object, .. } => tracer.trace_value(object),
            Self::Object { iterator, next } => {
                tracer.trace_value(iterator);
                tracer.trace_value(next);
            }
            Self::AsyncFromSync(inner) => inner.trace(tracer),
            Self::Done => {}
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Hint {
    Default,
    Number,
    String,
}

// a plain object holding the given data properties in order, inheriting from Object.prototype
pub(super) fn plain_object(entries: impl IntoIterator<Item = (String, Value)>) -> Value {
    Value::Object(new_object(entries.into_iter().collect()))
}

pub(super) fn is_primitive(value: &Value) -> bool {
    matches!(
        value,
        Value::Undefined
            | Value::Null
            | Value::Bool(_)
            | Value::Number(_)
            | Value::String(_)
            | Value::Symbol(_)
            | Value::BigInt(_)
            | Value::Uninitialized
    )
}

pub(super) fn is_callable(value: &Value) -> bool {
    match value {
        Value::Object(object) => object.borrow().is_callable(),
        Value::Binding(cell) | Value::ConstBinding(cell) => is_callable(&cell.borrow()),
        Value::Builtin(_) => true,
        _ => false,
    }
}

const JS_WHITESPACE: fn(char) -> bool =
    |character| character.is_whitespace() || character == '\u{feff}';

// Number::toString(10): the shortest digits that round-trip, laid out as the spec describes
pub(super) fn number_to_string(value: f64) -> String {
    if value.is_nan() {
        return "NaN".to_string();
    }
    if value == 0.0 {
        return "0".to_string();
    }
    if value.is_infinite() {
        return if value > 0.0 { "Infinity" } else { "-Infinity" }.to_string();
    }
    // fast base-10 formatting for exact integers within the non-exponential spec range
    if value.fract() == 0.0 && (-9_007_199_254_740_991.0..=9_007_199_254_740_991.0).contains(&value)
    {
        let n = value as i64;
        let mut buf = [0u8; 24];
        let mut pos = buf.len();
        let mut mag = n.unsigned_abs();
        while mag > 0 {
            pos -= 1;
            buf[pos] = b'0' + (mag % 10) as u8;
            mag /= 10;
        }
        if n < 0 {
            pos -= 1;
            buf[pos] = b'-';
        }
        // safety: buf[pos..] contains only ASCII '-' and '0'..='9'
        return unsafe { std::str::from_utf8_unchecked(&buf[pos..]) }.to_owned();
    }
    if value < 0.0 {
        return format!("-{}", number_to_string(-value));
    }
    let formatted = super::numbers::shortest_text(value);
    let (mantissa, exponent) = formatted.split_once('e').expect("exponential form");
    let exponent: i32 = exponent.parse().expect("exponent digits");
    let digits: String = mantissa
        .chars()
        .filter(|character| *character != '.')
        .collect();
    let k = digits.len() as i32;
    let n = exponent + 1;
    if k <= n && n <= 21 {
        format!("{digits}{}", "0".repeat((n - k) as usize))
    } else if 0 < n && n <= 21 {
        format!("{}.{}", &digits[..n as usize], &digits[n as usize..])
    } else if -6 < n && n <= 0 {
        format!("0.{}{digits}", "0".repeat((-n) as usize))
    } else {
        let sign = if n - 1 < 0 { '-' } else { '+' };
        let power = (n - 1).abs();
        if k == 1 {
            format!("{digits}e{sign}{power}")
        } else {
            format!("{}.{}e{sign}{power}", &digits[..1], &digits[1..])
        }
    }
}

// StringToNumber: decimal literals, Infinity, and 0x, 0o and 0b integers, after trimming
pub(super) fn string_to_number(text: &str) -> f64 {
    let text = text.trim_matches(JS_WHITESPACE);
    if text.is_empty() {
        return 0.0;
    }
    match text {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    let radix = match text.get(..2) {
        Some("0x" | "0X") => Some(16),
        Some("0o" | "0O") => Some(8),
        Some("0b" | "0B") => Some(2),
        _ => None,
    };
    if let Some(radix) = radix {
        let digits = &text[2..];
        if digits.is_empty() {
            return f64::NAN;
        }
        let mut value = 0.0;
        for character in digits.chars() {
            let Some(digit) = character.to_digit(radix) else {
                return f64::NAN;
            };
            value = value * f64::from(radix) + f64::from(digit);
        }
        return value;
    }
    let decimal = text
        .bytes()
        .all(|byte| byte.is_ascii_digit() || matches!(byte, b'.' | b'e' | b'E' | b'+' | b'-'));
    if !decimal {
        return f64::NAN;
    }
    text.parse::<f64>().unwrap_or(f64::NAN)
}

// what an operator makes of two numbers, for the ones that need nothing else
#[inline(always)]
pub(super) fn number_binary(operator: BinaryOperator, a: f64, b: f64) -> Option<Value> {
    use BinaryOperator as B;
    Some(match operator {
        B::Add => Value::Number(a + b),
        B::Subtract => Value::Number(a - b),
        B::Multiply => Value::Number(a * b),
        B::Divide => Value::Number(a / b),
        B::Less => Value::Bool(a < b),
        B::LessEqual => Value::Bool(a <= b),
        B::Greater => Value::Bool(a > b),
        B::GreaterEqual => Value::Bool(a >= b),
        B::StrictEqual | B::Equal => Value::Bool(a == b),
        B::StrictNotEqual | B::NotEqual => Value::Bool(a != b),
        B::BitOr => Value::Number(f64::from(to_int32_number(a) | to_int32_number(b))),
        B::BitAnd => Value::Number(f64::from(to_int32_number(a) & to_int32_number(b))),
        B::BitXor => Value::Number(f64::from(to_int32_number(a) ^ to_int32_number(b))),
        _ => return None,
    })
}

#[inline]
pub(super) fn to_int32_number(value: f64) -> i32 {
    // a number that is already a 32-bit integer, as nearly all are, converts as it stands
    let whole = value as i32;
    if f64::from(whole) == value {
        return whole;
    }
    to_uint32_number(value) as i32
}

pub(super) fn to_uint32_number(value: f64) -> u32 {
    if !value.is_finite() {
        return 0;
    }
    value.trunc().rem_euclid(4_294_967_296.0) as u32
}

// the description a symbol was created with; well-known symbols read as Symbol.name
pub(super) fn symbol_description(key: &str) -> Option<String> {
    let rest = key.strip_prefix(super::object::SYMBOL_PREFIX)?;
    rest.split_once(':')
        .map(|(_, description)| description.to_string())
}

pub(super) fn display_key(key: &str) -> String {
    if super::object::is_symbol_key(key) {
        format!("Symbol({})", symbol_description(key).unwrap_or_default())
    } else if let Some(rest) = key.strip_prefix(PRIVATE_PREFIX) {
        format!("#{}", rest.split_once(':').map_or(rest, |(_, name)| name))
    } else {
        key.to_string()
    }
}

// the string a typeof answers, made once per kind instead of once per typeof
pub(super) fn type_name(kind: &'static str) -> JsStr {
    thread_local! {
        static NAMES: RefCell<Vec<(&'static str, JsStr)>> = const { RefCell::new(Vec::new()) };
    }
    NAMES.with(|names| {
        let mut names = names.borrow_mut();
        if let Some((_, name)) = names.iter().find(|(known, _)| *known == kind) {
            return name.clone();
        }
        let name: JsStr = kind.into();
        names.push((kind, name.clone()));
        name
    })
}

pub(super) fn is_missing_property(error: &ScriptError) -> bool {
    error.message.contains(" has no property ")
}

impl ScriptRuntime {
    // ---- errors ----

    pub(super) fn make_error(&self, kind: &str, message: &str) -> Value {
        let mut object =
            JsObject::with_prototype(Some(self.error_prototype(kind)), ObjectClass::Error);
        object.define(
            "message".to_string(),
            Property::hidden(Value::String(message.to_string().into())),
        );
        self.with_stack(object)
    }

    // an error object with its stack: what it shows as its name and message, then the frames
    // running as it is made
    pub(super) fn with_stack(&self, object: JsObject) -> Value {
        let object = new_object(object);
        let mut stack = super::object_display(&object);
        self.write_stack(&mut stack);
        super::heap::set_error_stack(&object, stack.into());
        Value::Object(object)
    }

    pub(super) fn error_prototype(&self, kind: &str) -> ObjectHandle {
        let intrinsics = &self.intrinsics;
        match kind {
            "TypeError" => intrinsics.type_error_prototype.clone(),
            "RangeError" => intrinsics.range_error_prototype.clone(),
            "SyntaxError" => intrinsics.syntax_error_prototype.clone(),
            "ReferenceError" => intrinsics.reference_error_prototype.clone(),
            "EvalError" => intrinsics.eval_error_prototype.clone(),
            "URIError" => intrinsics.uri_error_prototype.clone(),
            "AggregateError" => intrinsics.aggregate_error_prototype.clone(),
            "SuppressedError" => intrinsics.suppressed_error_prototype.clone(),
            "CompileError" => intrinsics.wasm.compile_error_prototype.clone(),
            "LinkError" => intrinsics.wasm.link_error_prototype.clone(),
            "RuntimeError" => intrinsics.wasm.runtime_error_prototype.clone(),
            _ => intrinsics.error_prototype.clone(),
        }
    }

    // the message carried by a thrown value, for the Rust-side error
    pub(super) fn thrown_message(&self, value: &Value) -> String {
        match value {
            Value::Object(object) => {
                let mut current = Some(object.clone());
                while let Some(object) = current {
                    let object = object.borrow();
                    if let Some(Value::String(message)) = object.get("message") {
                        return message.to_string();
                    }
                    current = object.prototype_or(&self.intrinsics);
                }
                "[object Object]".to_string()
            }
            Value::Error(error) => error.message.clone(),
            other => other.string_value(),
        }
    }

    // the name an error object carries through its prototype chain, empty for other values
    fn thrown_name(&self, value: &Value) -> String {
        let Value::Object(object) = value else {
            return String::new();
        };
        let mut current = Some(object.clone());
        let mut ctor_name = None;
        while let Some(object) = current {
            let object = object.borrow();
            if let Some(Value::String(name)) = object.get("name") {
                return name.to_string();
            }
            if ctor_name.is_none()
                && let Some(Value::Object(ctor)) = object.get("constructor")
                && let Some(Value::String(name)) = ctor.borrow().get("name")
                && !name.is_empty()
                && &**name != "Object"
            {
                ctor_name = Some(name.to_string());
            }
            current = object.prototype_or(&self.intrinsics);
        }
        ctor_name.unwrap_or_default()
    }

    // an exception of the platform keeps the stack it was first thrown with
    pub(super) fn note_stack(&self, value: &Value) {
        if let Value::Error(error) = value
            && let Some(object) = self.wrapper_object(value)
            && super::heap::get_error_stack(&object).is_none()
        {
            let mut stack = error.header();
            self.write_stack(&mut stack);
            super::heap::set_error_stack(&object, stack.into());
        }
    }

    pub(super) fn throw_value(&mut self, value: Value) -> ScriptError {
        self.note_stack(&value);
        let message = self.thrown_message(&value);
        let name = self.thrown_name(&value);
        self.pending_exception = Some((value, message.clone()));
        ScriptError {
            name,
            ..runtime_error(message)
        }
    }

    pub(super) fn throw_error(&mut self, kind: &str, message: impl Into<String>) -> ScriptError {
        let error = self.make_error(kind, &message.into());
        self.throw_value(error)
    }

    pub(super) fn type_error(&mut self, message: impl Into<String>) -> ScriptError {
        self.throw_error("TypeError", message)
    }

    pub(super) fn range_error(&mut self, message: impl Into<String>) -> ScriptError {
        self.throw_error("RangeError", message)
    }

    pub(super) fn reference_error(&mut self, message: impl Into<String>) -> ScriptError {
        self.throw_error("ReferenceError", message)
    }

    // the JavaScript value behind a Rust error: the thrown value, or, for a host API that
    // failed without one, the TypeError a browser raises for misuse
    pub(super) fn take_thrown(&mut self, error: ScriptError) -> Value {
        match self.pending_exception.take() {
            Some((value, message)) if message == error.message => value,
            _ if error.name == "DataCloneError" => dom_exception(&error.name, &error.message),
            _ => {
                let name = error.name.clone();
                self.make_error(&name, &error.message)
            }
        }
    }

    // ---- conversions ----

    pub(super) fn coerce_primitive(
        &mut self,
        value: Value,
        hint: Hint,
    ) -> Result<Value, ScriptError> {
        match &value {
            Value::Object(_)
            | Value::Array(_)
            | Value::Window
            | Value::TypedArray(_)
            | Value::Bytes(_)
            | Value::Element(_)
            | Value::Document
            | Value::Event(_)
            | Value::Range(_)
            | Value::Selection(_)
            | Value::Response(_)
            | Value::Request(_)
            | Value::Headers(_)
            | Value::FormData(_)
            | Value::Blob(_)
            | Value::File(_)
            | Value::AbortController(_)
            | Value::AbortSignal(_)
            | Value::Promise(_) => {
                let exotic = self.get_property(&value, symbol_key!(toPrimitive))?;
                if !matches!(exotic, Value::Undefined | Value::Null) {
                    let hint_name = match hint {
                        Hint::Default => "default",
                        Hint::Number => "number",
                        Hint::String => "string",
                    };
                    let result = self.call_function(
                        exotic,
                        value.clone(),
                        vec![Value::String(hint_name.to_string().into())],
                    )?;
                    if !is_primitive(&result) {
                        return Err(self.type_error("Cannot convert object to primitive value"));
                    }
                    return Ok(result);
                }
                let order = if hint == Hint::String {
                    ["toString", "valueOf"]
                } else {
                    ["valueOf", "toString"]
                };
                for name in order {
                    let method = self.get_property(&value, name)?;
                    if is_callable(&method) {
                        let result = self.call_function(method, value.clone(), Vec::new())?;
                        if is_primitive(&result) {
                            return Ok(result);
                        }
                    }
                }
                Err(self.type_error("Cannot convert object to primitive value"))
            }
            Value::Binding(cell) | Value::ConstBinding(cell) => {
                let inner = cell.borrow().clone();
                self.coerce_primitive(inner, hint)
            }
            Value::Error(error) => Ok(Value::String(if error.message.is_empty() {
                error.name.as_str().into()
            } else {
                format!("{}: {}", error.name, error.message).into()
            })),
            value if is_primitive(value) => Ok(value.clone()),
            other => {
                let method = self.get_property(other, "toString")?;
                if is_callable(&method) {
                    let result = self.call_function(method, value.clone(), Vec::new())?;
                    if is_primitive(&result) {
                        return Ok(result);
                    }
                }
                Ok(Value::String(other.string_value().into()))
            }
        }
    }

    pub(super) fn join_array(
        &mut self,
        array: &ArrayHandle,
        separator: &str,
    ) -> Result<String, ScriptError> {
        if self
            .joining
            .iter()
            .any(|joining| ArrayHandle::ptr_eq(joining, array))
        {
            return Ok(String::new());
        }
        self.joining.push(array.clone());
        let values = array.borrow().clone();
        let mut parts = Vec::with_capacity(values.len());
        let mut outcome = Ok(());
        for value in values {
            match value {
                Value::Undefined | Value::Null | Value::Uninitialized => parts.push(String::new()),
                value => match self.coerce_string(value) {
                    Ok(part) => parts.push(part),
                    Err(error) => {
                        outcome = Err(error);
                        break;
                    }
                },
            }
        }
        self.joining.pop();
        outcome.map(|()| parts.join(separator))
    }

    pub(super) fn coerce_number(&mut self, value: Value) -> Result<f64, ScriptError> {
        match value {
            Value::Number(number) => Ok(number),
            Value::Undefined => Ok(f64::NAN),
            Value::Null => Ok(0.0),
            Value::Bool(value) => Ok(if value { 1.0 } else { 0.0 }),
            Value::String(text) => Ok(string_to_number(&text)),
            Value::Symbol(_) => Err(self.type_error("Cannot convert a Symbol value to a number")),
            Value::BigInt(_) => Err(self.type_error("Cannot convert a BigInt value to a number")),
            other => {
                let primitive = self.coerce_primitive(other, Hint::Number)?;
                self.coerce_number(primitive)
            }
        }
    }

    // ToNumeric: a Number or a BigInt
    pub(super) fn coerce_numeric(&mut self, value: Value) -> Result<Value, ScriptError> {
        match value {
            Value::Number(_) | Value::BigInt(_) => Ok(value),
            other => match self.coerce_primitive(other, Hint::Number)? {
                Value::BigInt(value) => Ok(Value::BigInt(value)),
                primitive => Ok(Value::Number(self.coerce_number(primitive)?)),
            },
        }
    }

    pub(super) fn negate_numeric(&mut self, value: Value) -> Result<Value, ScriptError> {
        Ok(match self.coerce_numeric(value)? {
            Value::BigInt(value) => Value::BigInt(Rc::new(value.negate())),
            numeric => Value::Number(-self.coerce_number(numeric)?),
        })
    }

    // ToBigInt
    pub(super) fn coerce_bigint(
        &mut self,
        value: Value,
    ) -> Result<Rc<super::bigint::BigInt>, ScriptError> {
        match value {
            Value::BigInt(value) => Ok(value),
            Value::Bool(flag) => Ok(Rc::new(super::bigint::BigInt::from_i64(i64::from(flag)))),
            Value::String(text) => {
                match super::bigint::BigInt::parse(&text) {
                    Some(value) => Ok(Rc::new(value)),
                    None => Err(self
                        .throw_error("SyntaxError", format!("Cannot convert {text} to a BigInt"))),
                }
            }
            Value::Number(number) => Err(self.type_error(format!(
                "Cannot convert {} to a BigInt",
                number_to_string(number)
            ))),
            Value::Undefined | Value::Null | Value::Symbol(_) | Value::Uninitialized => Err(self
                .type_error(format!(
                    "Cannot convert {} to a BigInt",
                    value.string_value()
                ))),
            other => {
                let primitive = self.coerce_primitive(other, Hint::Number)?;
                self.coerce_bigint(primitive)
            }
        }
    }

    fn bigint_binary(
        &mut self,
        operator: BinaryOperator,
        left: &super::bigint::BigInt,
        right: &super::bigint::BigInt,
    ) -> Result<Value, ScriptError> {
        use BinaryOperator as B;
        let result = match operator {
            B::Add => left.add(right),
            B::Subtract => left.sub(right),
            B::Multiply => left.mul(right),
            B::Divide | B::Remainder => match left.divmod(right) {
                Some((quotient, remainder)) => {
                    if matches!(operator, B::Divide) {
                        quotient
                    } else {
                        remainder
                    }
                }
                None => return Err(self.range_error("Division by zero")),
            },
            B::Exponent => match left.pow(right) {
                Some(value) => value,
                None if right.is_negative() => {
                    return Err(self.range_error("Exponent must be non-negative"));
                }
                None => return Err(self.range_error("Maximum BigInt size exceeded")),
            },
            B::BitAnd => left.bitwise(right, |a, b| a & b),
            B::BitOr => left.bitwise(right, |a, b| a | b),
            B::BitXor => left.bitwise(right, |a, b| a ^ b),
            B::ShiftLeft | B::ShiftRight => {
                let count = right
                    .to_i128()
                    .and_then(|count| i64::try_from(count).ok())
                    .unwrap_or(if right.is_negative() {
                        i64::MIN
                    } else {
                        i64::MAX
                    });
                let count = if matches!(operator, B::ShiftLeft) {
                    count
                } else {
                    count.saturating_neg()
                };
                match left.shift(count) {
                    Some(value) => value,
                    None => return Err(self.range_error("Maximum BigInt size exceeded")),
                }
            }
            B::ShiftRightUnsigned => {
                return Err(self.type_error("BigInts have no unsigned right shift, use >> instead"));
            }
            _ => unreachable!("only arithmetic reaches here"),
        };
        Ok(Value::BigInt(Rc::new(result)))
    }

    // the numeric operators once both sides are numeric: BigInts only combine with BigInts
    fn numeric_binary(
        &mut self,
        operator: BinaryOperator,
        left: Value,
        right: Value,
    ) -> Result<Value, ScriptError> {
        use BinaryOperator as B;
        let left = self.coerce_numeric(left)?;
        let right = self.coerce_numeric(right)?;
        match (&left, &right) {
            (Value::BigInt(a), Value::BigInt(b)) => {
                let (a, b) = (a.clone(), b.clone());
                self.bigint_binary(operator, &a, &b)
            }
            (Value::BigInt(_), _) | (_, Value::BigInt(_)) => {
                Err(self.type_error("Cannot mix BigInt and other types, use explicit conversions"))
            }
            _ => {
                let a = self.coerce_number(left)?;
                let b = self.coerce_number(right)?;
                Ok(Value::Number(match operator {
                    B::Add => a + b,
                    B::Subtract => a - b,
                    B::Multiply => a * b,
                    B::Divide => a / b,
                    B::Remainder => a % b,
                    B::Exponent => power(a, b),
                    B::ShiftLeft => {
                        f64::from(to_int32_number(a).wrapping_shl(to_uint32_number(b) & 31))
                    }
                    B::ShiftRight => f64::from(to_int32_number(a) >> (to_uint32_number(b) & 31)),
                    B::ShiftRightUnsigned => {
                        f64::from(to_uint32_number(a) >> (to_uint32_number(b) & 31))
                    }
                    B::BitAnd => f64::from(to_int32_number(a) & to_int32_number(b)),
                    B::BitOr => f64::from(to_int32_number(a) | to_int32_number(b)),
                    B::BitXor => f64::from(to_int32_number(a) ^ to_int32_number(b)),
                    _ => unreachable!("only arithmetic reaches here"),
                }))
            }
        }
    }

    pub(super) fn coerce_js_str(&mut self, value: Value) -> Result<JsStr, ScriptError> {
        match value {
            Value::String(text) => Ok(text),
            Value::Number(number) => Ok(number_to_string(number).into()),
            Value::Undefined | Value::Uninitialized => Ok("undefined".into()),
            Value::Null => Ok("null".into()),
            Value::Bool(value) => Ok((if value { "true" } else { "false" }).into()),
            Value::Symbol(_) => Err(self.type_error("Cannot convert a Symbol value to a string")),
            Value::BigInt(value) => Ok(value.to_string_radix(10).into()),
            Value::ClassList(handle) => Ok(self
                .element_attribute(&handle, "class")
                .unwrap_or_default()
                .into()),
            other => {
                let primitive = self.coerce_primitive(other, Hint::String)?;
                self.coerce_js_str(primitive)
            }
        }
    }

    pub(super) fn coerce_string(&mut self, value: Value) -> Result<String, ScriptError> {
        match value {
            Value::String(text) => Ok(text.to_string()),
            Value::Number(number) => Ok(number_to_string(number)),
            Value::Undefined | Value::Uninitialized => Ok("undefined".to_string()),
            Value::Null => Ok("null".to_string()),
            Value::Bool(value) => Ok(value.to_string()),
            Value::Symbol(_) => Err(self.type_error("Cannot convert a Symbol value to a string")),
            Value::BigInt(value) => Ok(value.to_string_radix(10)),
            Value::ClassList(handle) => {
                Ok(self.element_attribute(&handle, "class").unwrap_or_default())
            }
            Value::TokenList(list) => Ok(self
                .element_attribute(&list.0, list.1.attr_name())
                .unwrap_or_default()),
            other => {
                let primitive = self.coerce_primitive(other, Hint::String)?;
                self.coerce_string(primitive)
            }
        }
    }

    pub(super) fn coerce_key(&mut self, value: Value) -> Result<String, ScriptError> {
        match value {
            Value::String(text) => Ok(text.to_string()),
            Value::Symbol(key) => Ok(key.to_string()),
            Value::Number(number) => Ok(number_to_string(number)),
            other => {
                let primitive = self.coerce_primitive(other, Hint::String)?;
                match primitive {
                    Value::Symbol(key) => Ok(key.to_string()),
                    other => self.coerce_string(other),
                }
            }
        }
    }

    pub(super) fn coerce_int32(&mut self, value: Value) -> Result<i32, ScriptError> {
        Ok(to_int32_number(self.coerce_number(value)?))
    }

    pub(super) fn coerce_uint32(&mut self, value: Value) -> Result<u32, ScriptError> {
        Ok(to_uint32_number(self.coerce_number(value)?))
    }

    // wraps primitives in their object form; host values are already objects
    pub(super) fn coerce_object(&mut self, value: Value) -> Result<Value, ScriptError> {
        let (prototype, class) = match &value {
            Value::Undefined | Value::Null => {
                return Err(self.type_error("Cannot convert undefined or null to object"));
            }
            Value::Bool(value) => (
                self.intrinsics.boolean_prototype.clone(),
                ObjectClass::Boolean(*value),
            ),
            Value::Number(value) => (
                self.intrinsics.number_prototype.clone(),
                ObjectClass::Number(*value),
            ),
            Value::String(value) => (
                self.intrinsics.string_prototype.clone(),
                ObjectClass::String(value.clone()),
            ),
            Value::Symbol(value) => (
                self.intrinsics.symbol_prototype.clone(),
                ObjectClass::Symbol(value.clone()),
            ),
            Value::BigInt(value) => (
                self.intrinsics.bigint_prototype.clone(),
                ObjectClass::BigInt(value.clone()),
            ),
            _ => return Ok(value),
        };
        Ok(Value::Object(new_object(JsObject::with_prototype(
            Some(prototype),
            class,
        ))))
    }

    pub(super) fn type_of(&self, value: &Value) -> &'static str {
        value_typeof(value)
    }

    // ---- operators ----

    pub(super) fn binary(
        &mut self,
        operator: BinaryOperator,
        left: Value,
        right: Value,
    ) -> Result<Value, ScriptError> {
        use BinaryOperator as B;
        if let (Value::Number(a), Value::Number(b)) = (&left, &right)
            && let Some(value) = number_binary(operator, *a, *b)
        {
            // two numbers own nothing, so there is nothing to drop
            std::mem::forget(left);
            std::mem::forget(right);
            return Ok(value);
        }
        Ok(match operator {
            B::Add => {
                let left = self.coerce_primitive(left, Hint::Default)?;
                let right = self.coerce_primitive(right, Hint::Default)?;
                if matches!(left, Value::String(_)) || matches!(right, Value::String(_)) {
                    let left_s = match left {
                        Value::String(s) => s,
                        other => JsStr::from(self.coerce_string(other)?),
                    };
                    let right_s = match right {
                        Value::String(s) => s,
                        other => JsStr::from(self.coerce_string(other)?),
                    };
                    if left_s.len() + right_s.len() > MAX_JOINED_STRING_BYTES {
                        return Err(self.range_error("Invalid string length"));
                    }
                    Value::String(JsStr::concat_owned(left_s, &right_s))
                } else {
                    self.numeric_binary(operator, left, right)?
                }
            }
            B::Subtract
            | B::Multiply
            | B::Divide
            | B::Remainder
            | B::Exponent
            | B::ShiftLeft
            | B::ShiftRight
            | B::ShiftRightUnsigned
            | B::BitAnd
            | B::BitOr
            | B::BitXor => self.numeric_binary(operator, left, right)?,
            B::StrictEqual => Value::Bool(strict_equals(&left, &right)),
            B::StrictNotEqual => Value::Bool(!strict_equals(&left, &right)),
            B::Equal => Value::Bool(self.loose_equals(left, right)?),
            B::NotEqual => Value::Bool(!self.loose_equals(left, right)?),
            B::Less => Value::Bool(self.less_than(left, right, true)? == Some(true)),
            B::Greater => Value::Bool(self.less_than(right, left, false)? == Some(true)),
            B::LessEqual => Value::Bool(self.less_than(right, left, false)? == Some(false)),
            B::GreaterEqual => Value::Bool(self.less_than(left, right, true)? == Some(false)),
            B::InstanceOf => Value::Bool(self.instance_of(&left, &right)?),
            B::In => {
                if is_primitive(&right) {
                    return Err(self.type_error(format!(
                        "Cannot use 'in' operator to search for '{}' in {}",
                        left.string_value(),
                        right.string_value()
                    )));
                }
                if let Value::String(key) = &left {
                    return Ok(Value::Bool(self.has_property(&right, key)?));
                }
                let key = self.coerce_key(left)?;
                Value::Bool(self.has_property(&right, &key)?)
            }
        })
    }

    // IsLessThan; None stands for undefined, when either side is NaN
    fn less_than(
        &mut self,
        left: Value,
        right: Value,
        left_first: bool,
    ) -> Result<Option<bool>, ScriptError> {
        let (left, right) = if left_first {
            let left = self.coerce_primitive(left, Hint::Number)?;
            (left, self.coerce_primitive(right, Hint::Number)?)
        } else {
            let right = self.coerce_primitive(right, Hint::Number)?;
            (self.coerce_primitive(left, Hint::Number)?, right)
        };
        if let (Value::String(left), Value::String(right)) = (&left, &right) {
            return Ok(Some(left.cmp_utf16(right) == std::cmp::Ordering::Less));
        }
        match (&left, &right) {
            (Value::BigInt(a), Value::BigInt(b)) => {
                return Ok(Some(a.compare(b) == std::cmp::Ordering::Less));
            }
            (Value::BigInt(a), Value::String(text)) => {
                return Ok(super::bigint::BigInt::parse(text)
                    .map(|b| a.compare(&b) == std::cmp::Ordering::Less));
            }
            (Value::String(text), Value::BigInt(b)) => {
                return Ok(super::bigint::BigInt::parse(text)
                    .map(|a| a.compare(b) == std::cmp::Ordering::Less));
            }
            (Value::BigInt(a), _) => {
                let b = self.coerce_number(right.clone())?;
                return Ok(a
                    .compare_f64(b)
                    .map(|order| order == std::cmp::Ordering::Less));
            }
            (_, Value::BigInt(b)) => {
                let a = self.coerce_number(left.clone())?;
                return Ok(b
                    .compare_f64(a)
                    .map(|order| order == std::cmp::Ordering::Greater));
            }
            _ => {}
        }
        let left = self.coerce_number(left)?;
        let right = self.coerce_number(right)?;
        if left.is_nan() || right.is_nan() {
            return Ok(None);
        }
        Ok(Some(left < right))
    }

    pub(super) fn loose_equals(&mut self, left: Value, right: Value) -> Result<bool, ScriptError> {
        let left = left.resolve_owned();
        let right = right.resolve_owned();
        Ok(match (&left, &right) {
            (Value::Undefined | Value::Null, Value::Undefined | Value::Null) => true,
            (Value::Undefined | Value::Null, Value::NodeList(list))
            | (Value::NodeList(list), Value::Undefined | Value::Null) => list.passes_as_undefined(),
            (Value::Undefined | Value::Null, _) | (_, Value::Undefined | Value::Null) => false,
            (Value::BigInt(a), Value::Number(b)) | (Value::Number(b), Value::BigInt(a)) => {
                a.compare_f64(*b) == Some(std::cmp::Ordering::Equal)
            }
            (Value::BigInt(a), Value::String(text)) | (Value::String(text), Value::BigInt(a)) => {
                super::bigint::BigInt::parse(text).is_some_and(|b| **a == b)
            }
            (Value::Number(_), Value::String(text)) => {
                strict_equals(&left, &Value::Number(string_to_number(text)))
            }
            (Value::String(text), Value::Number(_)) => {
                strict_equals(&Value::Number(string_to_number(text)), &right)
            }
            (Value::Bool(value), _) => {
                return self.loose_equals(Value::Number(if *value { 1.0 } else { 0.0 }), right);
            }
            (_, Value::Bool(value)) => {
                return self.loose_equals(left, Value::Number(if *value { 1.0 } else { 0.0 }));
            }
            (Value::Number(_) | Value::String(_) | Value::Symbol(_) | Value::BigInt(_), other)
                if !is_primitive(other) =>
            {
                let primitive = self.coerce_primitive(right, Hint::Default)?;
                return self.loose_equals(left, primitive);
            }
            (other, Value::Number(_) | Value::String(_) | Value::Symbol(_) | Value::BigInt(_))
                if !is_primitive(other) =>
            {
                let primitive = self.coerce_primitive(left, Hint::Default)?;
                return self.loose_equals(primitive, right);
            }
            _ => strict_equals(&left, &right),
        })
    }

    pub(super) fn instance_of(
        &mut self,
        value: &Value,
        constructor: &Value,
    ) -> Result<bool, ScriptError> {
        if is_primitive(constructor) {
            return Err(self.type_error("Right-hand side of 'instanceof' is not an object"));
        }
        if matches!(constructor, Value::Object(_)) {
            let checker = self.get_property(constructor, symbol_key!(hasInstance))?;
            if !matches!(checker, Value::Undefined | Value::Null)
                && !self.is_default_has_instance(&checker)
            {
                let result =
                    self.call_function(checker, constructor.clone(), vec![value.clone()])?;
                return Ok(result.truthy());
            }
        }
        self.ordinary_has_instance(constructor, value)
    }

    pub(super) fn is_default_has_instance(&self, checker: &Value) -> bool {
        matches!(checker, Value::Object(object) if matches!(object.borrow().class, ObjectClass::Native(ref native) if matches!(**native, Native::FunctionHasInstance)))
    }

    pub(super) fn ordinary_has_instance(
        &mut self,
        constructor: &Value,
        value: &Value,
    ) -> Result<bool, ScriptError> {
        if !is_callable(constructor) {
            return Err(self.type_error("Right-hand side of 'instanceof' is not callable"));
        }
        if let Value::Object(object) = constructor
            && let ObjectClass::Bound(bound) = &object.borrow().class
        {
            let target = bound.target.clone();
            return self.instance_of(value, &target);
        }
        if !matches!(constructor, Value::Object(_)) {
            return Ok(false);
        }
        if is_primitive(value) {
            return Ok(false);
        }
        let target_proto = match self.get_property(constructor, "prototype")? {
            Value::Object(prototype) => prototype,
            Value::Array(array) => self.array_prototype_wrapper(&array),
            _ => {
                return Err(
                    self.type_error("Function has non-object prototype in instanceof check")
                );
            }
        };
        let mut current = self.prototype_of_value(value)?;
        while let Some(object) = current {
            if Self::prototypes_equal(&object, &target_proto) {
                return Ok(true);
            }
            current = self.prototype_of_value(&Value::Object(object))?;
        }
        Ok(false)
    }

    pub(super) fn array_prototype_wrapper(&self, array: &ArrayHandle) -> ObjectHandle {
        new_object(JsObject::with_prototype(
            Some(self.array_prototype_in(array.borrow().realm)),
            ObjectClass::ArrayProto(array.clone()),
        ))
    }

    fn array_prototype_in(&self, realm: u16) -> ObjectHandle {
        self.intrinsics_of(realm).array_prototype.clone()
    }

    pub(super) fn typed_prototype_wrapper(&self, array: &TypedArrayHandle) -> ObjectHandle {
        new_object(JsObject::with_prototype(
            None,
            ObjectClass::TypedArrayProto(array.clone()),
        ))
    }

    // what a prototype chain holds for a value; none for a primitive
    pub(super) fn prototype_object(&mut self, value: &Value) -> Option<ObjectHandle> {
        Some(match value {
            Value::Object(object) => object.clone(),
            Value::Array(array) => self.array_prototype_wrapper(array),
            Value::TypedArray(array) => self.typed_prototype_wrapper(array),
            value if is_primitive(value) => return None,
            value => {
                self.has_proxies = true;
                let handler = new_object(JsObject::with_prototype(None, ObjectClass::Ordinary));
                let proxy = Rc::new(super::reflect::ProxyData {
                    target: RefCell::new(Some(value.clone())),
                    handler: RefCell::new(Some(Value::Object(handler))),
                    callable: false,
                    constructor: false,
                    stand_in: true,
                    styles_of: None,
                });
                new_object(JsObject::with_prototype(None, ObjectClass::Proxy(proxy)))
            }
        })
    }

    pub(super) fn prototype_argument(
        &mut self,
        value: &Value,
    ) -> Result<Option<ObjectHandle>, ScriptError> {
        if matches!(value, Value::Null) {
            return Ok(None);
        }
        match self.prototype_object(value) {
            Some(prototype) => Ok(Some(prototype)),
            None => Err(self.type_error("Object prototype may only be an Object or null")),
        }
    }

    pub(super) fn prototype_value(prototype: Option<ObjectHandle>) -> Value {
        let Some(object) = prototype else {
            return Value::Null;
        };
        let unwrapped = match &object.borrow().class {
            ObjectClass::ArrayProto(array) => Some(Value::Array(array.clone())),
            ObjectClass::TypedArrayProto(array) => Some(Value::TypedArray(array.clone())),
            ObjectClass::Proxy(proxy) if proxy.stand_in => proxy.target.borrow().clone(),
            _ => None,
        };
        unwrapped.unwrap_or(Value::Object(object))
    }

    pub(super) fn prototypes_equal(a: &ObjectHandle, b: &ObjectHandle) -> bool {
        if ObjectHandle::ptr_eq(a, b) {
            return true;
        }
        match (&a.borrow().class, &b.borrow().class) {
            (ObjectClass::ArrayProto(x), ObjectClass::ArrayProto(y)) => ArrayHandle::ptr_eq(x, y),
            (ObjectClass::TypedArrayProto(x), ObjectClass::TypedArrayProto(y)) => Rc::ptr_eq(x, y),
            (ObjectClass::Proxy(x), ObjectClass::Proxy(y)) if x.stand_in && y.stand_in => {
                match (&*x.target.borrow(), &*y.target.borrow()) {
                    (Some(x), Some(y)) => same_value(x, y),
                    _ => false,
                }
            }
            (ObjectClass::TypedArrayProto(ta), _) => ta
                .borrow()
                .object
                .as_ref()
                .is_some_and(|obj| ObjectHandle::ptr_eq(obj, b)),
            (_, ObjectClass::TypedArrayProto(ta)) => ta
                .borrow()
                .object
                .as_ref()
                .is_some_and(|obj| ObjectHandle::ptr_eq(obj, a)),
            _ => false,
        }
    }

    pub(super) fn parse_array_length(&mut self, value: Value) -> Result<u32, ScriptError> {
        let uint_len = to_uint32_number(self.coerce_number(value.clone())?);
        let number_len = self.coerce_number(value)?;
        if !same_value_zero(
            &Value::Number(f64::from(uint_len)),
            &Value::Number(number_len),
        ) {
            return Err(self.range_error("Invalid array length"));
        }
        Ok(uint_len)
    }

    // returns false if refused by read-only length or non-configurable element
    pub(super) fn apply_array_length(
        &mut self,
        array: &ArrayHandle,
        wanted: u32,
        new_writable: Option<bool>,
    ) -> Result<bool, ScriptError> {
        let (old_len, integrity, fixed) = {
            let borrowed = array.borrow();
            (
                borrowed.logical_len(),
                borrowed.integrity(),
                borrowed.fixed_length(),
            )
        };
        let writable = !fixed && integrity != super::Integrity::Frozen;
        if !writable {
            return Ok(new_writable != Some(true) && (wanted as usize) == old_len);
        }
        let wanted = wanted as usize;
        let make_readonly = new_writable == Some(false);
        if wanted >= old_len {
            let mut borrowed = array.borrow_mut();
            if !borrowed.is_sparse()
                && wanted <= MAX_RUNTIME_ARRAY_LENGTH
                && wanted
                    <= borrowed
                        .values
                        .len()
                        .saturating_add(super::SPARSE_ARRAY_GAP)
            {
                borrowed.values.resize(wanted, Value::Uninitialized);
            } else if wanted > borrowed.values.len() {
                borrowed.extra_mut().sparse_len = Some(wanted as u32);
            }
            if make_readonly {
                borrowed.extra_mut().fixed_length = true;
            }
            return Ok(true);
        }
        let mut borrowed = array.borrow_mut();
        let mut kept: Option<usize> = borrowed
            .properties()
            .iter()
            .filter(|(name, property)| {
                (!property.configurable || integrity >= super::Integrity::Sealed)
                    && array_index(name).is_some_and(|index| index as usize >= wanted)
            })
            .filter_map(|(name, _)| array_index(name).map(|index| index as usize))
            .max();
        if integrity >= super::Integrity::Sealed {
            let dense_end = old_len.min(borrowed.values.len());
            for index in (wanted..dense_end).rev() {
                if !matches!(borrowed.values[index], Value::Uninitialized) {
                    kept = Some(kept.map_or(index, |prev| prev.max(index)));
                    break;
                }
            }
        }
        let final_len = kept.map_or(wanted, |index| index + 1);
        if let Some(extra) = borrowed.extra.as_mut() {
            extra.properties.retain(|(name, _)| {
                array_index(name).is_none_or(|index| (index as usize) < final_len)
            });
        }
        if final_len <= borrowed.values.len() {
            borrowed.values.truncate(final_len);
            if let Some(extra) = borrowed.extra.as_mut() {
                extra.sparse_len = None;
            }
        } else {
            borrowed.extra_mut().sparse_len = Some(final_len as u32);
        }
        if make_readonly {
            borrowed.extra_mut().fixed_length = true;
        }
        Ok(kept.is_none())
    }

    // [[GetPrototypeOf]], consulting a proxy's trap
    pub(super) fn prototype_of_value(
        &mut self,
        value: &Value,
    ) -> Result<Option<ObjectHandle>, ScriptError> {
        if self.has_proxies
            && let Value::Object(object) = value
            && let Some(proxy) = super::reflect::proxy_of(object)
        {
            return self.proxy_prototype(&proxy);
        }
        Ok(self.prototype_of(value))
    }

    // ---- prototypes and properties ----

    // the [[Prototype]] of any value, with host values linked to the matching intrinsic
    pub(super) fn prototype_of(&self, value: &Value) -> Option<ObjectHandle> {
        let intrinsics = &self.intrinsics;
        Some(match value {
            Value::Undefined | Value::Null | Value::Uninitialized => return None,
            Value::Object(object) => {
                return object.borrow().prototype_or(&self.intrinsics);
            }
            Value::Element(_)
            | Value::Document
            | Value::Event(_)
            | Value::Range(_)
            | Value::Selection(_)
            | Value::AbortSignal(_)
            | Value::Promise(_) => {
                let object = self
                    .wrapper_object(value)
                    .expect("nodes and events have wrappers");
                return object.borrow().prototype_or(&self.intrinsics);
            }
            Value::Window => self.global_prototype(),
            Value::Binding(cell) | Value::ConstBinding(cell) => {
                return self.prototype_of(&cell.borrow());
            }
            Value::Bool(_) => intrinsics.boolean_prototype.clone(),
            Value::Number(_) => intrinsics.number_prototype.clone(),
            Value::String(_) => intrinsics.string_prototype.clone(),
            Value::Symbol(_) => intrinsics.symbol_prototype.clone(),
            Value::BigInt(_) => intrinsics.bigint_prototype.clone(),
            Value::Array(array) => match array.borrow().prototype() {
                None => self.array_prototype_in(array.borrow().realm),
                Some(prototype) => return prototype.clone(),
            },
            Value::Iterator(_) => intrinsics.iterator_prototype.clone(),
            Value::TypedArray(array) if array.borrow().object.is_some() => {
                return super::typed_object(array)
                    .borrow()
                    .prototype_or(&self.intrinsics);
            }
            Value::TypedArray(array) => {
                let kind = array.borrow().kind;
                let index = super::typed::ELEMENT_KINDS
                    .iter()
                    .position(|(candidate, _)| *candidate == kind)
                    .unwrap_or(0);
                intrinsics.typed_prototypes[index].clone()
            }
            Value::Bytes(bytes) => match self.existing_buffer_object(bytes) {
                Some(object) => return object.borrow().prototype_or(&self.intrinsics),
                None => self.default_buffer_prototype(bytes),
            },
            Value::Navigator => match &self.worker_scope {
                Some(scope) => scope.navigator.clone(),
                None => intrinsics.hosts["Navigator"].clone(),
            },
            Value::Crypto => intrinsics.hosts["Crypto"].clone(),
            Value::SubtleCrypto => intrinsics.hosts["SubtleCrypto"].clone(),
            Value::Validity(_) => intrinsics.hosts["ValidityState"].clone(),
            Value::History(_) => intrinsics.hosts["History"].clone(),
            Value::Location(_) => match &self.worker_scope {
                Some(scope) => scope.location.clone(),
                None => intrinsics.hosts["Location"].clone(),
            },
            Value::Storage(_) => intrinsics.hosts["Storage"].clone(),
            Value::ClassList(_) | Value::TokenList(..) => intrinsics.hosts["DOMTokenList"].clone(),
            Value::NodeList(list) if list.is_collection() => {
                intrinsics.hosts[self.collection_interface(list)].clone()
            }
            Value::NodeList(list) if list.is_radio_list() => {
                intrinsics.hosts["RadioNodeList"].clone()
            }
            Value::NodeList(_) => intrinsics.hosts["NodeList"].clone(),
            Value::Dataset(_) => intrinsics.hosts["DOMStringMap"].clone(),
            Value::AnimatedClass(_) => intrinsics.hosts["SVGAnimatedString"].clone(),
            Value::Style(_) => intrinsics.hosts["CSSStyleDeclaration"].clone(),
            Value::FileList(_) => intrinsics.hosts["FileList"].clone(),
            value if let Some((interface, held)) = value.host_interface() => {
                match self.existing_host_object(&held) {
                    Some(object) => return object.borrow().prototype_or(&self.intrinsics),
                    None => intrinsics.hosts[interface].clone(),
                }
            }
            value if is_callable(value) => intrinsics.function_prototype.clone(),
            _ => intrinsics.object_prototype.clone(),
        })
    }

    pub(super) fn get_property(&mut self, value: &Value, key: &str) -> Result<Value, ScriptError> {
        match value {
            Value::Object(object) => self.ordinary_get(object.clone(), key, value),
            Value::Element(_)
            | Value::Document
            | Value::Event(_)
            | Value::Range(_)
            | Value::Selection(_)
            | Value::AbortSignal(_)
            | Value::Promise(_) => {
                if let Value::Element(handle) = value
                    && let Some(control) = self.control_property(handle.id, key)
                {
                    return Ok(control);
                }
                let object = self
                    .wrapper_object(value)
                    .expect("nodes and events have wrappers");
                self.ordinary_get(object, key, value)
            }
            Value::Bytes(bytes) => {
                let object = self
                    .existing_buffer_object(bytes)
                    .unwrap_or_else(|| self.default_buffer_prototype(bytes));
                self.ordinary_get(object, key, value)
            }
            Value::Undefined | Value::Null | Value::Uninitialized => Err(self.type_error(format!(
                "Cannot read properties of {} (reading '{}')",
                value.string_value(),
                display_key(key)
            ))),
            Value::Binding(cell) | Value::ConstBinding(cell) => {
                let inner = cell.borrow().clone();
                self.get_property(&inner, key)
            }
            Value::Window => self.with_realm(0, |page| page.window_get(key)),
            Value::String(text) => {
                if key == "length" {
                    return Ok(Value::Number(text.utf16_len() as f64));
                }
                if let Some(index) = array_index(key) {
                    return Ok(
                        super::strings::unit_at(text, index as usize).unwrap_or(Value::Undefined)
                    );
                }
                self.host_get(value, key)
            }
            Value::Bool(_) | Value::Number(_) | Value::Symbol(_) | Value::BigInt(_) => {
                if let Value::Symbol(symbol) = value
                    && key == "description"
                {
                    return Ok(symbol_description(symbol)
                        .map(|text| Value::String(text.into()))
                        .unwrap_or(Value::Undefined));
                }
                let prototype = self
                    .prototype_of(value)
                    .expect("primitives have prototypes");
                self.ordinary_get(prototype, key, value)
            }
            Value::TypedArray(array) => match self.typed_get(array, key) {
                Some(element) => Ok(element),
                None if super::typed::canonical_numeric_index(key).is_some() => {
                    Ok(Value::Undefined)
                }
                None => self.ordinary_get(super::typed_object(array), key, value),
            },
            Value::Builtin(builtin) => {
                if let Some(prop) = super::realm::builtin_own_property(builtin, key)
                    && let Some(val) = prop.slot.value()
                {
                    return Ok(val.clone());
                }
                self.host_get(value, key)
            }
            _ => self.host_get(value, key),
        }
    }

    #[inline(always)]
    pub(super) fn array_protos_clean(&self, heap: &super::heap::Heap) -> bool {
        let ap_ok = unsafe { heap.object_ref(&self.intrinsics.array_prototype) }.is_some_and(|o| {
            (o.shape_id() == self.intrinsics.array_proto_shape || o.has_no_indexed_keys())
                && o.own_prototype()
                    .is_some_and(|p| ObjectHandle::ptr_eq(p, &self.intrinsics.object_prototype))
        });
        if !ap_ok {
            return false;
        }
        unsafe { heap.object_ref(&self.intrinsics.object_prototype) }.is_some_and(|o| {
            (o.shape_id() == self.intrinsics.object_proto_shape || o.has_no_indexed_keys())
                && o.own_prototype().is_none()
        })
    }

    fn host_get(&mut self, value: &Value, key: &str) -> Result<Value, ScriptError> {
        if let Value::TypedArray(array) = value
            && let Some(element) = self.typed_get(array, key)
        {
            return Ok(element);
        }
        if let Value::Array(array) = value {
            if let Some(found) = self.array_property_get(array, key, value)? {
                return Ok(found);
            }
            if key == "length" {
                return Ok(Value::Number(array.borrow().logical_len() as f64));
            }
            if let Some(index) = array_index(key)
                && let Some(found) = array
                    .borrow()
                    .get(index as usize)
                    .filter(|v| !matches!(v, Value::Uninitialized))
                    .cloned()
            {
                return Ok(found);
            }
            return match self.prototype_of(value) {
                Some(prototype) => self.ordinary_get(prototype, key, value),
                None => Ok(Value::Undefined),
            };
        }
        if !self.builtins_only.get()
            && let Some(property) = self.added_property(value, key)
        {
            return match property.slot {
                Slot::Data(found) => Ok(found.resolve()),
                Slot::Accessor(accessors) => match accessors.get.clone() {
                    Some(getter) => self.call_function(getter, value.clone(), Vec::new()),
                    None => Ok(Value::Undefined),
                },
            };
        }
        // a page's own properties, a subclass's methods and a patched prototype come first
        if !self.builtins_only.get()
            && let Some((interface, held)) = value.host_interface()
        {
            let object = self
                .existing_host_object(&held)
                .unwrap_or_else(|| self.intrinsics.hosts[interface].clone());
            return self.ordinary_get(object, key, value);
        }
        match self.member(value.clone(), key) {
            // a method is the one on the prototype, which a page may have replaced
            Ok(found)
                if is_callable(&found)
                    && !self.builtins_only.get()
                    && matches!(
                        value,
                        Value::History(_)
                            | Value::Navigator
                            | Value::Crypto
                            | Value::SubtleCrypto
                            | Value::Storage(_)
                    )
                    && let Some(prototype) = self.prototype_of(value)
                    && prototype.borrow().contains_key(key) =>
            {
                self.ordinary_get(prototype, key, value)
            }
            Ok(found) => Ok(found),
            Err(error) if is_missing_property(&error) => {
                let found = match self.prototype_of(value) {
                    Some(prototype) => self.ordinary_get(prototype, key, value)?,
                    None => Value::Undefined,
                };
                Ok(match value {
                    Value::NodeList(list)
                        if matches!(found, Value::Undefined) && list.is_collection() =>
                    {
                        self.named_item(list, key).unwrap_or(found)
                    }
                    _ => found,
                })
            }
            Err(error) => Err(error),
        }
    }

    fn global_prototype(&self) -> ObjectHandle {
        match &self.worker_scope {
            Some(scope) => scope.global.clone(),
            None => self.intrinsics_of(0).dom.prototype("Window"),
        }
    }

    fn window_get(&mut self, key: &str) -> Result<Value, ScriptError> {
        if self.worker_sender.is_none()
            && let Some(index) = super::runtime_array_property_index(key)
            && let Some(&node) = self.element_lists()[5].get(index)
        {
            return self.frame_content(node, false);
        }
        if key.starts_with(GLOBAL_LEXICAL_PREFIX) {
            return Ok(Value::Undefined);
        }
        if let Some(value) = self.get_global_accessor(key) {
            return value;
        }
        if let Some(value) = self.global.borrow().values.get(key) {
            return Ok(value.resolve());
        }
        match self.member(Value::Window, key) {
            Ok(value) => Ok(value),
            Err(error) if is_missing_property(&error) => {
                let prototype = self.global_prototype();
                if !self.has_property(&Value::Object(prototype.clone()), key)?
                    && let Some(named) = self.window_named_property(key)
                {
                    return Ok(named);
                }
                self.ordinary_get(prototype, key, &Value::Window)
            }
            Err(error) => Err(error),
        }
    }
}

// result of a property read whose getter or proxy trap can run as a tail call on the VM frame stack
pub(super) enum GetOutcome {
    Value(Value),
    Call {
        callee: Value,
        this: Value,
        arguments: Vec<Value>,
    },
}

impl ScriptRuntime {
    pub(super) fn get_property_tail(
        &mut self,
        value: &Value,
        key: &str,
    ) -> Result<GetOutcome, ScriptError> {
        match value {
            Value::Object(object) => self.ordinary_get_tail(object.clone(), key, value),
            Value::Element(_)
            | Value::Event(_)
            | Value::Range(_)
            | Value::Selection(_)
            | Value::AbortSignal(_)
            | Value::Promise(_) => {
                if let Value::Element(handle) = value
                    && let Some(control) = self.control_property(handle.id, key)
                {
                    return Ok(GetOutcome::Value(control));
                }
                let object = self
                    .wrapper_object(value)
                    .expect("nodes and events have wrappers");
                self.ordinary_get_tail(object, key, value)
            }
            Value::Bytes(bytes) => {
                let object = self
                    .existing_buffer_object(bytes)
                    .unwrap_or_else(|| self.default_buffer_prototype(bytes));
                self.ordinary_get_tail(object, key, value)
            }
            Value::Binding(cell) | Value::ConstBinding(cell) => {
                let inner = cell.borrow().clone();
                self.get_property_tail(&inner, key)
            }
            Value::Bool(_) | Value::Number(_) | Value::Symbol(_) | Value::BigInt(_) => {
                if let Value::Symbol(symbol) = value
                    && key == "description"
                {
                    return Ok(GetOutcome::Value(
                        symbol_description(symbol)
                            .map(|text| Value::String(text.into()))
                            .unwrap_or(Value::Undefined),
                    ));
                }
                let prototype = self
                    .prototype_of(value)
                    .expect("primitives have prototypes");
                self.ordinary_get_tail(prototype, key, value)
            }
            // a method of all strings, unlike a character or the length of this one
            Value::String(_)
                if key != "length"
                    && array_index(key).is_none()
                    && self.intrinsics.string_prototype.borrow().contains_key(key) =>
            {
                let prototype = self.intrinsics.string_prototype.clone();
                self.ordinary_get_tail(prototype, key, value)
            }
            _ => self.get_property(value, key).map(GetOutcome::Value),
        }
    }

    pub(super) fn ordinary_get(
        &mut self,
        object: ObjectHandle,
        key: &str,
        receiver: &Value,
    ) -> Result<Value, ScriptError> {
        match self.ordinary_get_tail(object, key, receiver)? {
            GetOutcome::Value(value) => Ok(value),
            GetOutcome::Call {
                callee,
                this,
                arguments,
            } => self.call_function(callee, this, arguments),
        }
    }

    pub(super) fn ordinary_get_tail(
        &mut self,
        object: ObjectHandle,
        key: &str,
        receiver: &Value,
    ) -> Result<GetOutcome, ScriptError> {
        enum Found {
            Data(Value),
            Getter(Option<Value>),
            Next(Option<ObjectHandle>),
        }
        let heap = unsafe { &*super::heap::heap_ptr(self.heap_id) };
        let mask = super::object::key_bloom_mask(key);
        let mut current = object;
        loop {
            let found = {
                // safety: non-reentrant read of plain prototype chain objects before any getter runs
                if let Some(borrowed) = unsafe { heap.object_ref(&current) }
                    && (borrowed.jit_flags & super::object::JIT_FLAG_NO_PROTO_IC) == 0
                {
                    match borrowed.slot_ref_with_mask(key, mask) {
                        Some(Slot::Data(value)) => Found::Data(value.resolve()),
                        Some(Slot::Accessor(accessors)) => Found::Getter(accessors.get.clone()),
                        None => Found::Next(borrowed.prototype_or(&self.intrinsics)),
                    }
                } else {
                    let borrowed = current.borrow();
                    if (borrowed.jit_flags & super::object::JIT_FLAG_NO_PROTO_IC) == 0 {
                        match borrowed.slot_ref_with_mask(key, mask) {
                            Some(Slot::Data(value)) => Found::Data(value.resolve()),
                            Some(Slot::Accessor(accessors)) => Found::Getter(accessors.get.clone()),
                            None => Found::Next(borrowed.prototype_or(&self.intrinsics)),
                        }
                    } else if let ObjectClass::Proxy(proxy) = &borrowed.class {
                        let proxy = proxy.clone();
                        drop(borrowed);
                        return self.proxy_get_tail(&proxy, key, receiver);
                    } else if let ObjectClass::Svg(_)
                    | ObjectClass::Transfer(_)
                    | ObjectClass::CssRule(_)
                    | ObjectClass::MediaList(_)
                    | ObjectClass::NamedNodeMap(_) = &borrowed.class
                    {
                        let indexed = match &borrowed.class {
                            ObjectClass::Svg(list) => self.svg_index(list, key),
                            ObjectClass::Transfer(object) => object.index(key),
                            ObjectClass::CssRule(_) | ObjectClass::MediaList(_) => {
                                self.css_index(&current, key)
                            }
                            ObjectClass::NamedNodeMap(_) => self.map_attribute(&current, key),
                            _ => None,
                        };
                        if let Some(value) = indexed {
                            Found::Data(value)
                        } else {
                            match borrowed.slot_ref_with_mask(key, mask) {
                                Some(Slot::Data(value)) => Found::Data(value.resolve()),
                                Some(Slot::Accessor(accessors)) => {
                                    Found::Getter(accessors.get.clone())
                                }
                                None => Found::Next(borrowed.prototype_or(&self.intrinsics)),
                            }
                        }
                    } else if let ObjectClass::ArrayProto(array) = &borrowed.class {
                        let array_borrowed = array.borrow();
                        if let Some(property) = array_borrowed.own(key) {
                            match &property.slot {
                                Slot::Data(value) => Found::Data(value.resolve()),
                                Slot::Accessor(accessors) => Found::Getter(accessors.get.clone()),
                            }
                        } else if key == "length" {
                            Found::Data(Value::Number(array_borrowed.logical_len() as f64))
                        } else if let Some(index) = array_index(key)
                            && let Some(value) = array_borrowed.get(index as usize)
                            && !matches!(value, Value::Uninitialized)
                        {
                            Found::Data(value.clone())
                        } else {
                            Found::Next(borrowed.prototype_or(&self.intrinsics))
                        }
                    } else if let ObjectClass::TypedArrayProto(array) = &borrowed.class {
                        if let Some(number) = super::typed::canonical_numeric_index(key) {
                            let ta_borrowed = array.borrow();
                            let value = super::typed::valid_index(&ta_borrowed, number)
                                .and_then(|index| super::typed::read_element(&ta_borrowed, index))
                                .unwrap_or(Value::Undefined);
                            Found::Data(value)
                        } else if let Some(obj) = array.borrow().object.clone() {
                            match obj.borrow().property(key) {
                                Some(property) => match property.slot {
                                    Slot::Data(value) => Found::Data(value.resolve()),
                                    Slot::Accessor(accessors) => {
                                        Found::Getter(accessors.get.clone())
                                    }
                                },
                                None => Found::Next(borrowed.prototype_or(&self.intrinsics)),
                            }
                        } else {
                            Found::Next(borrowed.prototype_or(&self.intrinsics))
                        }
                    } else if matches!(borrowed.class, ObjectClass::ModuleNamespace) {
                        match borrowed.property(key) {
                            Some(property) => match property.slot {
                                Slot::Data(value) => {
                                    let resolved = value.resolve();
                                    if matches!(resolved, Value::Uninitialized) {
                                        drop(borrowed);
                                        return Err(self.reference_error(format!(
                                            "Cannot access '{key}' before initialization"
                                        )));
                                    }
                                    Found::Data(resolved)
                                }
                                Slot::Accessor(accessors) => Found::Getter(accessors.get.clone()),
                            },
                            None => Found::Next(None),
                        }
                    } else if let ObjectClass::DeferredModuleNamespace(module_key) = &borrowed.class
                    {
                        if key == "then" {
                            Found::Data(Value::Undefined)
                        } else if super::object::is_symbol_key(key) {
                            match borrowed.property(key) {
                                Some(property) => match property.slot {
                                    Slot::Data(value) => Found::Data(value.resolve()),
                                    Slot::Accessor(accessors) => {
                                        Found::Getter(accessors.get.clone())
                                    }
                                },
                                None => Found::Next(None),
                            }
                        } else {
                            let module_key = module_key.clone();
                            drop(borrowed);
                            self.ensure_deferred_evaluated(&module_key)?;
                            let borrowed = current.borrow();
                            match borrowed.property(key) {
                                Some(property) => match property.slot {
                                    Slot::Data(value) => {
                                        let resolved = value.resolve();
                                        if matches!(resolved, Value::Uninitialized) {
                                            drop(borrowed);
                                            return Err(self.reference_error(format!(
                                                "Cannot access '{key}' before initialization"
                                            )));
                                        }
                                        Found::Data(resolved)
                                    }
                                    Slot::Accessor(accessors) => {
                                        Found::Getter(accessors.get.clone())
                                    }
                                },
                                None => Found::Next(None),
                            }
                        }
                    } else if let ObjectClass::Arguments(Some(mapped)) = &borrowed.class
                        && let Some((_, slot)) = mapped.slot_for(key)
                    {
                        Found::Data(mapped.scope.borrow().slots[slot as usize].clone())
                    } else {
                        match borrowed.property(key) {
                            Some(property) => match property.slot {
                                Slot::Data(value) => Found::Data(value.resolve()),
                                Slot::Accessor(accessors) => Found::Getter(accessors.get.clone()),
                            },
                            None => match exotic_own(&borrowed, key) {
                                Some(value) => Found::Data(value),
                                None => Found::Next(borrowed.prototype_or(&self.intrinsics)),
                            },
                        }
                    }
                }
            };
            match found {
                Found::Data(value) => return Ok(GetOutcome::Value(value)),
                Found::Getter(Some(getter)) => {
                    if (key == "caller" || key == "arguments")
                        && is_throw_type_error(&getter)
                        && is_sloppy_normal_function(receiver)
                    {
                        let value = if key == "caller" {
                            self.sloppy_caller_of(receiver)
                        } else {
                            Value::Null
                        };
                        return Ok(GetOutcome::Value(value));
                    }
                    return Ok(GetOutcome::Call {
                        callee: getter,
                        this: receiver.clone(),
                        arguments: Vec::new(),
                    });
                }
                Found::Getter(None) => return Ok(GetOutcome::Value(Value::Undefined)),
                Found::Next(Some(next)) => current = next,
                Found::Next(None) => return Ok(GetOutcome::Value(Value::Undefined)),
            }
        }
    }

    pub(super) fn set_property(
        &mut self,
        target: &Value,
        key: &str,
        value: Value,
        strict: bool,
    ) -> Result<(), ScriptError> {
        match target {
            Value::Object(object) => self.ordinary_set(object.clone(), key, value, target, strict),
            Value::ClassList(_) | Value::TokenList(_) if array_index(key).is_some() => {
                if strict {
                    return Err(self.type_error(format!("Cannot set token list index '{key}'")));
                }
                Ok(())
            }
            Value::Element(handle) if array_index(key).is_some() && self.is_select(handle.id) => {
                let index = array_index(key).expect("checked above");
                self.set_option_at(handle.id, index, value)
            }
            Value::NodeList(list) => {
                let list = list.clone();
                self.set_list_member(&list, key, value, strict)
            }
            Value::Element(_)
            | Value::Document
            | Value::Event(_)
            | Value::Range(_)
            | Value::Selection(_)
            | Value::Promise(_)
            | Value::Response(_)
            | Value::Request(_)
            | Value::Headers(_)
            | Value::FormData(_)
            | Value::Blob(_)
            | Value::File(_)
            | Value::Error(_)
            | Value::AbortController(_)
            | Value::AbortSignal(_)
            | Value::Bytes(_) => {
                let object = self
                    .wrapper_object(target)
                    .expect("nodes and events have wrappers");
                self.ordinary_set(object, key, value, target, strict)
            }
            Value::Undefined | Value::Null | Value::Uninitialized => Err(self.type_error(format!(
                "Cannot set properties of {} (setting '{}')",
                target.string_value(),
                display_key(key)
            ))),
            Value::Binding(cell) | Value::ConstBinding(cell) => {
                let inner = cell.borrow().clone();
                self.set_property(&inner, key, value, strict)
            }
            Value::Window => self.with_realm(0, |page| page.window_set(key, value, strict)),
            Value::Bool(_)
            | Value::Number(_)
            | Value::String(_)
            | Value::Symbol(_)
            | Value::BigInt(_) => {
                let own_readonly = matches!(target, Value::String(text)
                    if key == "length"
                        || array_index(key)
                            .is_some_and(|i| (i as usize) < super::strings::utf16_length(text)));
                if !own_readonly && let Some(proto) = self.prototype_of(target) {
                    return self.ordinary_set(proto, key, value, target, strict);
                }
                if strict {
                    return Err(self.type_error(format!(
                        "Cannot create property '{}' on {} '{}'",
                        display_key(key),
                        value_typeof(target),
                        target.string_value()
                    )));
                }
                Ok(())
            }
            Value::TypedArray(array) => {
                if let Some(number) = super::typed::canonical_numeric_index(key) {
                    if self.is_immutable_buffer(&array.borrow().buffer) {
                        if strict {
                            return Err(self.type_error(
                                "Cannot assign to read only property of an immutable typed array",
                            ));
                        }
                        return Ok(());
                    }
                    let kind = array.borrow().kind;
                    let converted = self.typed_element_value(kind, value)?;
                    let borrowed = array.borrow();
                    if let Some(index) = super::typed::valid_index(&borrowed, number) {
                        super::typed::write_element(&borrowed, index, &converted);
                    }
                    return Ok(());
                }
                self.ordinary_set(super::typed_object(array), key, value, target, strict)
            }
            Value::Array(array) if key == "length" => {
                let wanted = self.parse_array_length(value)?;
                if !self.apply_array_length(array, wanted, None)? && strict {
                    return Err(self.type_error(
                        "Cannot assign to read only property 'length' of object '[object Array]'",
                    ));
                }
                Ok(())
            }
            Value::Array(array) if key != "length" => {
                if self.array_property_set(array, key, value.clone(), strict)? {
                    return Ok(());
                }
                let present_elem = array_index(key).is_some_and(|index| {
                    array
                        .borrow()
                        .get(index as usize)
                        .is_some_and(|v| !matches!(v, Value::Uninitialized))
                });
                if !present_elem && self.array_inherited_set(target, key, &value, strict)? {
                    return Ok(());
                }
                if let Some(index) = array_index(key) {
                    if let Some(refusal) = array_write_refusal(array, index as usize) {
                        return if strict {
                            Err(self.type_error(refusal))
                        } else {
                            Ok(())
                        };
                    }
                    return set_array_element(array, index as usize, value);
                }
                if array.borrow().integrity() != super::Integrity::Open {
                    return if strict {
                        Err(self.type_error(format!(
                            "Cannot add property {}, object is not extensible",
                            display_key(key)
                        )))
                    } else {
                        Ok(())
                    };
                }
                self.set_array_expando(array, key, value);
                Ok(())
            }
            _ => {
                if self.set_added(target, key, &value, strict)? {
                    return Ok(());
                }
                self.assign_member(target.clone(), key, value)
            }
        }
    }

    pub(super) fn set_array_expando(&mut self, array: &ArrayHandle, key: &str, value: Value) {
        let mut array = array.borrow_mut();
        let properties = &mut array.extra_mut().properties;
        match properties.iter_mut().find(|(name, _)| name == key) {
            Some((_, property)) => property.slot = Slot::Data(value),
            None => properties.push((key.to_string(), Property::data(value))),
        }
    }

    // returns true if a prototype accessor or read-only data property handled the set
    fn array_inherited_set(
        &mut self,
        receiver: &Value,
        key: &str,
        value: &Value,
        strict: bool,
    ) -> Result<bool, ScriptError> {
        let mut current = self.prototype_of(receiver);
        while let Some(proto) = current {
            if self.has_proxies
                && let Some(proxy) = super::reflect::proxy_of(&proto)
            {
                self.proxy_set(&proxy, key, value.clone(), receiver, strict)?;
                return Ok(true);
            }
            let typed_proto = match &proto.borrow().class {
                ObjectClass::TypedArrayProto(ta) => Some(ta.clone()),
                _ => None,
            };
            if let Some(ta) = typed_proto {
                let ok = self.typed_set_with_receiver(&ta, key, value.clone(), receiver)?;
                if !ok && strict {
                    return Err(self.type_error(format!(
                        "Cannot assign to read only property '{}' of object",
                        display_key(key)
                    )));
                }
                return Ok(true);
            }
            enum Found {
                Accessor(Option<Value>),
                ReadOnly,
                Writable,
                Next(Option<ObjectHandle>),
            }
            let found = {
                let borrowed = proto.borrow();
                match borrowed.property(key) {
                    Some(property) => match property.slot {
                        Slot::Accessor(accessors) => Found::Accessor(accessors.set.clone()),
                        Slot::Data(_) if !property.writable => Found::ReadOnly,
                        Slot::Data(_) => Found::Writable,
                    },
                    None => Found::Next(borrowed.prototype_or(&self.intrinsics)),
                }
            };
            match found {
                Found::Accessor(Some(setter)) => {
                    self.call_function(setter, receiver.clone(), vec![value.clone()])?;
                    return Ok(true);
                }
                Found::Accessor(None) => {
                    if strict {
                        return Err(self.type_error(format!(
                            "Cannot set property {} of [object Array] which has only a getter",
                            display_key(key)
                        )));
                    }
                    return Ok(true);
                }
                Found::ReadOnly => {
                    if strict {
                        return Err(self.type_error(format!(
                            "Cannot assign to read only property '{}' of object '[object Array]'",
                            display_key(key)
                        )));
                    }
                    return Ok(true);
                }
                Found::Writable => return Ok(false),
                Found::Next(next) => current = next,
            }
        }
        Ok(false)
    }

    // what an array's own property list holds for a key, read as a get would: a getter runs
    // with the array as this
    fn array_property_get(
        &mut self,
        array: &ArrayHandle,
        key: &str,
        receiver: &Value,
    ) -> Result<Option<Value>, ScriptError> {
        let slot = match array.borrow().own(key) {
            Some(property) => property.slot.clone(),
            None => return Ok(None),
        };
        Ok(Some(match slot {
            Slot::Data(value) => value,
            Slot::Accessor(accessors) => match accessors.get {
                Some(getter) => self.call_function(getter, receiver.clone(), Vec::new())?,
                None => Value::Undefined,
            },
        }))
    }

    // a write to an array through its own property list; false when the key is not there
    fn array_property_set(
        &mut self,
        array: &ArrayHandle,
        key: &str,
        value: Value,
        strict: bool,
    ) -> Result<bool, ScriptError> {
        let found = array
            .borrow()
            .own(key)
            .map(|property| (property.slot.clone(), property.writable));
        let Some((slot, writable)) = found else {
            return Ok(false);
        };
        match slot {
            Slot::Accessor(accessors) => match accessors.set {
                Some(setter) => {
                    self.call_function(setter, Value::Array(array.clone()), vec![value])?;
                }
                None if strict => {
                    return Err(self.type_error(format!(
                        "Cannot set property {} of [object Array] which has only a getter",
                        display_key(key)
                    )));
                }
                None => {}
            },
            Slot::Data(_)
                if !writable || array.borrow().integrity() == super::Integrity::Frozen =>
            {
                if strict {
                    return Err(self.type_error(format!(
                        "Cannot assign to read only property '{}' of object '[object Array]'",
                        display_key(key)
                    )));
                }
            }
            Slot::Data(_) => self.set_array_expando(array, key, value),
        }
        Ok(true)
    }

    pub(super) fn window_set(
        &mut self,
        key: &str,
        value: Value,
        strict: bool,
    ) -> Result<(), ScriptError> {
        if key.starts_with(GLOBAL_LEXICAL_PREFIX) {
            return Ok(());
        }
        let in_window = self.worker_sender.is_none();
        let host_property = key == "location" && in_window || self.is_worker_handler(key);
        if host_property {
            return self.assign_member(Value::Window, key, value);
        }
        self.set_global_property(key, value, strict, true)
    }

    pub(super) fn ordinary_set(
        &mut self,
        object: ObjectHandle,
        key: &str,
        value: Value,
        receiver: &Value,
        strict: bool,
    ) -> Result<(), ScriptError> {
        self.ordinary_set_inner(object, key, value, receiver, strict, strict)
            .map(|_| ())
    }

    pub(super) fn ordinary_set_bool(
        &mut self,
        object: ObjectHandle,
        key: &str,
        value: Value,
        receiver: &Value,
    ) -> Result<bool, ScriptError> {
        self.ordinary_set_inner(object, key, value, receiver, false, false)
    }

    fn ordinary_set_inner(
        &mut self,
        object: ObjectHandle,
        key: &str,
        value: Value,
        receiver: &Value,
        strict: bool,
        throw_on_false: bool,
    ) -> Result<bool, ScriptError> {
        enum Found {
            Accessor(Option<Value>),
            ReadOnly,
            Writable,
            Next(Option<ObjectHandle>),
        }
        let mut current = object;
        loop {
            if self.has_proxies
                && let Some(proxy) = super::reflect::proxy_of(&current)
            {
                return if throw_on_false {
                    self.proxy_set(&proxy, key, value, receiver, strict)
                        .map(|_| true)
                } else {
                    self.proxy_set_bool(&proxy, key, value, receiver)
                };
            }
            let found = {
                let borrowed = current.borrow();
                if matches!(
                    borrowed.class,
                    ObjectClass::ModuleNamespace | ObjectClass::DeferredModuleNamespace(_)
                ) {
                    Found::ReadOnly
                } else if let ObjectClass::ArrayProto(array) = &borrowed.class {
                    let array_borrowed = array.borrow();
                    if let Some(property) = array_borrowed.own(key) {
                        match &property.slot {
                            Slot::Accessor(accessors) => Found::Accessor(accessors.set.clone()),
                            Slot::Data(_)
                                if !property.writable
                                    || array_borrowed.integrity() == super::Integrity::Frozen =>
                            {
                                Found::ReadOnly
                            }
                            Slot::Data(_) => Found::Writable,
                        }
                    } else if key == "length" {
                        if array_borrowed.fixed_length()
                            || array_borrowed.integrity() == super::Integrity::Frozen
                        {
                            Found::ReadOnly
                        } else {
                            Found::Writable
                        }
                    } else if let Some(index) = array_index(key)
                        && array_borrowed
                            .get(index as usize)
                            .is_some_and(|v| !matches!(v, Value::Uninitialized))
                    {
                        if array_borrowed.integrity() == super::Integrity::Frozen {
                            Found::ReadOnly
                        } else {
                            Found::Writable
                        }
                    } else {
                        Found::Next(borrowed.prototype_or(&self.intrinsics))
                    }
                } else if let ObjectClass::TypedArrayProto(array) = &borrowed.class {
                    if super::typed::canonical_numeric_index(key).is_some() {
                        let array = array.clone();
                        drop(borrowed);
                        let ok = self.typed_set_with_receiver(&array, key, value, receiver)?;
                        if !ok && throw_on_false {
                            return Err(self.type_error(format!(
                                "Cannot assign to property '{}' of {}",
                                display_key(key),
                                receiver_label(receiver)
                            )));
                        }
                        return Ok(ok);
                    }
                    if let Some(obj) = array.borrow().object.clone() {
                        match obj.borrow().property(key) {
                            Some(property) => match property.slot {
                                Slot::Accessor(accessors) => Found::Accessor(accessors.set.clone()),
                                Slot::Data(_) if !property.writable => Found::ReadOnly,
                                Slot::Data(_) => Found::Writable,
                            },
                            None => Found::Next(borrowed.prototype_or(&self.intrinsics)),
                        }
                    } else {
                        Found::Next(borrowed.prototype_or(&self.intrinsics))
                    }
                } else if let ObjectClass::Arguments(Some(mapped)) = &borrowed.class
                    && matches!(receiver, Value::Object(r) if ObjectHandle::ptr_eq(&current, r))
                    && let Some((_, slot)) = mapped.slot_for(key)
                {
                    let scope = mapped.scope.clone();
                    drop(borrowed);
                    scope.borrow_mut().slots[slot as usize] = value.clone();
                    if let Some(Slot::Data(existing)) = current.borrow_mut().slot_mut(key) {
                        *existing = value;
                    }
                    return Ok(true);
                } else {
                    match borrowed.property(key) {
                        Some(property) => match property.slot {
                            Slot::Accessor(accessors) => Found::Accessor(accessors.set.clone()),
                            Slot::Data(_) if !property.writable => Found::ReadOnly,
                            Slot::Data(_) => Found::Writable,
                        },
                        None => {
                            if exotic_own(&borrowed, key).is_some()
                                || self.map_attribute(&current, key).is_some()
                            {
                                Found::ReadOnly
                            } else {
                                Found::Next(borrowed.prototype_or(&self.intrinsics))
                            }
                        }
                    }
                }
            };
            match found {
                Found::Accessor(setter) => {
                    return match setter {
                        Some(setter)
                            if (key == "caller" || key == "arguments")
                                && is_throw_type_error(&setter)
                                && is_sloppy_normal_function(receiver) =>
                        {
                            Ok(true)
                        }
                        Some(setter) => self
                            .call_function(setter, receiver.clone(), vec![value])
                            .map(|_| true),
                        None if throw_on_false => Err(self.type_error(format!(
                            "Cannot set property {} of {} which has only a getter",
                            display_key(key),
                            receiver_label(receiver)
                        ))),
                        None => Ok(false),
                    };
                }
                Found::ReadOnly => {
                    return if throw_on_false {
                        Err(self.type_error(format!(
                            "Cannot assign to read only property '{}' of {}",
                            display_key(key),
                            receiver_label(receiver)
                        )))
                    } else {
                        Ok(false)
                    };
                }
                Found::Writable => break,
                Found::Next(Some(next)) => current = next,
                Found::Next(None) => break,
            }
        }
        let receiver_handle = match receiver {
            Value::Object(object) => object.clone(),
            Value::TypedArray(array) => super::typed_object(array),
            other if is_primitive(other) => {
                if throw_on_false {
                    return Err(self.type_error(format!(
                        "Cannot create property '{}' on {} '{}'",
                        display_key(key),
                        value_typeof(other),
                        other.string_value()
                    )));
                }
                return Ok(false);
            }
            // its prototypes had their say on the way here, so only its own property is left
            Value::Array(_) => {
                let existing = self.own_property_of(receiver, key)?;
                let writable = existing.as_ref().is_none_or(|property| {
                    property.writable && matches!(property.slot, Slot::Data(_))
                });
                if !writable {
                    return if throw_on_false {
                        Err(self.type_error(format!(
                            "Cannot assign to read only property '{}' of {}",
                            display_key(key),
                            receiver_label(receiver)
                        )))
                    } else {
                        Ok(false)
                    };
                }
                let new = existing.is_none();
                return match self.apply_property_descriptor(
                    receiver,
                    key.to_string(),
                    Property::data(value),
                    [new, new, true, new, false, false],
                ) {
                    Ok(()) => Ok(true),
                    Err(error) if throw_on_false => Err(error),
                    Err(_) => {
                        self.pending_exception = None;
                        Ok(false)
                    }
                };
            }
            other => match self.wrapper_object(other) {
                Some(object) => object,
                None => {
                    return self
                        .set_property(receiver, key, value, strict)
                        .map(|_| true);
                }
            },
        };
        let receiver_object = &receiver_handle;
        // a proxy receiver takes the write through its defineProperty path
        if self.has_proxies
            && let Some(proxy) = super::reflect::proxy_of(receiver_object)
        {
            let existing = self.proxy_own_property(&proxy, key)?;
            let mut entries = vec![("value".to_string(), value)];
            if existing.is_none() {
                for attribute in ["writable", "enumerable", "configurable"] {
                    entries.push((attribute.to_string(), Value::Bool(true)));
                }
            }
            let descriptor = self.object_from_entries(entries);
            let defined = self.proxy_define(&proxy, key, &descriptor)?;
            if !defined && throw_on_false {
                return Err(self.type_error(format!(
                    "'defineProperty' on proxy: trap returned falsish for property '{}'",
                    display_key(key)
                )));
            }
            return Ok(defined);
        }
        if matches!(
            receiver_object.borrow().class,
            ObjectClass::ModuleNamespace | ObjectClass::DeferredModuleNamespace(_)
        ) {
            let existing = self.own_property_of(receiver, key)?;
            let ok = if let Some(prop) = existing {
                matches!(prop.slot, Slot::Data(ref current) if same_value(current, &value))
            } else {
                false
            };
            if !ok && throw_on_false {
                return Err(self.type_error(format!(
                    "Cannot assign to read only property '{}' of {}",
                    display_key(key),
                    receiver_label(receiver)
                )));
            }
            return Ok(ok);
        }
        let mut receiver_object = receiver_object.borrow_mut();
        if let Some(prop) = receiver_object.property(key) {
            if matches!(prop.slot, Slot::Accessor(_)) || !prop.writable {
                drop(receiver_object);
                if throw_on_false {
                    return Err(self.type_error(format!(
                        "Cannot assign to read only property '{}' of {}",
                        display_key(key),
                        receiver_label(receiver)
                    )));
                }
                return Ok(false);
            }
            let mapped_target = if let ObjectClass::Arguments(Some(mapped)) = &receiver_object.class
            {
                mapped
                    .slot_for(key)
                    .map(|(_, slot)| (mapped.scope.clone(), slot))
            } else {
                None
            };
            if let Some(Slot::Data(existing)) = receiver_object.slot_mut(key) {
                match existing {
                    Value::Binding(cell) => *cell.borrow_mut() = value.clone(),
                    _ => *existing = value.clone(),
                }
            }
            drop(receiver_object);
            if let Some((scope, slot)) = mapped_target {
                scope.borrow_mut().slots[slot as usize] = value;
            }
            return Ok(true);
        }
        if !receiver_object.extensible {
            drop(receiver_object);
            if throw_on_false {
                return Err(self.type_error(format!(
                    "Cannot add property {}, object is not extensible",
                    display_key(key)
                )));
            }
            return Ok(false);
        }
        receiver_object.define(key.to_string(), Property::data(value));
        drop(receiver_object);
        if ObjectHandle::ptr_eq(&receiver_handle, &self.intrinsics.array_prototype) {
            self.sync_array_prototype_length(key);
        }
        Ok(true)
    }

    // integer-indexed exotic [[Set]] with arbitrary receiver
    pub(super) fn typed_set_with_receiver(
        &mut self,
        array: &TypedArrayHandle,
        key: &str,
        value: Value,
        receiver: &Value,
    ) -> Result<bool, ScriptError> {
        // two typed arrays may stand on each other's prototype chain through a proxy
        if crate::stack::below(8) == Some(true) {
            return Err(self.range_error("Maximum call stack size exceeded"));
        }
        if let Some(number) = super::typed::canonical_numeric_index(key) {
            let same = matches!(receiver, Value::TypedArray(other) if Rc::ptr_eq(array, other));
            if same {
                if self.is_immutable_buffer(&array.borrow().buffer) {
                    return Ok(false);
                }
                let kind = array.borrow().kind;
                let converted = self.typed_element_value(kind, value)?;
                let borrowed = array.borrow();
                if let Some(index) = super::typed::valid_index(&borrowed, number) {
                    super::typed::write_element(&borrowed, index, &converted);
                }
                return Ok(true);
            }
            if super::typed::valid_index(&array.borrow(), number).is_none() {
                return Ok(true);
            }
            if self.is_immutable_buffer(&array.borrow().buffer) {
                return Ok(false);
            }
            if is_primitive(receiver) {
                return Ok(false);
            }
            let existing = self.own_property_of(receiver, key)?;
            let create = match existing {
                Some(prop) => {
                    if matches!(prop.slot, Slot::Accessor(_)) || !prop.writable {
                        return Ok(false);
                    }
                    false
                }
                None => true,
            };
            if self.has_proxies
                && let Value::Object(obj) = receiver
                && let Some(proxy) = super::reflect::proxy_of(obj)
            {
                let mut entries = vec![("value".to_string(), value)];
                if create {
                    for attr in ["writable", "enumerable", "configurable"] {
                        entries.push((attr.to_string(), Value::Bool(true)));
                    }
                }
                let descriptor = self.object_from_entries(entries);
                return self.proxy_define(&proxy, key, &descriptor);
            }
            let present = if create {
                [true, true, true, true, false, false]
            } else {
                [false, false, true, false, false, false]
            };
            return match self.apply_property_descriptor(
                receiver,
                key.to_string(),
                Property::data(value),
                present,
            ) {
                Ok(()) => Ok(true),
                Err(error) => {
                    let thrown = self.take_thrown(error);
                    let is_type_error = matches!(&thrown, Value::Object(object) if object.borrow().prototype_or(&self.intrinsics).is_some_and(|prototype| ObjectHandle::ptr_eq(&prototype, &self.intrinsics.type_error_prototype)));
                    if is_type_error {
                        Ok(false)
                    } else {
                        Err(self.throw_value(thrown))
                    }
                }
            };
        }
        match self.ordinary_set(super::typed_object(array), key, value, receiver, true) {
            Ok(()) => Ok(true),
            Err(error) => {
                let thrown = self.take_thrown(error);
                let is_type_error = matches!(&thrown, Value::Object(object) if object.borrow().prototype_or(&self.intrinsics).is_some_and(|prototype| ObjectHandle::ptr_eq(&prototype, &self.intrinsics.type_error_prototype)));
                if is_type_error {
                    Ok(false)
                } else {
                    Err(self.throw_value(thrown))
                }
            }
        }
    }

    pub(super) fn get_index(&mut self, object: &Value, key: Value) -> Result<Value, ScriptError> {
        match self.get_index_tail(object, key)? {
            GetOutcome::Value(value) => Ok(value),
            GetOutcome::Call {
                callee,
                this,
                arguments,
            } => self.call_function(callee, this, arguments),
        }
    }

    pub(super) fn get_index_tail(
        &mut self,
        object: &Value,
        key: Value,
    ) -> Result<GetOutcome, ScriptError> {
        if let Value::Number(number) = key {
            match object {
                Value::Array(array) => {
                    if number >= 0.0 && number.fract() == 0.0 {
                        let index = number as usize;
                        let own = array.borrow().get(index).cloned();
                        if let Some(value) = own
                            && !matches!(value, Value::Uninitialized)
                        {
                            return Ok(GetOutcome::Value(value));
                        }
                        // an index the array does not have is read from its prototypes
                        if (index as f64) == number {
                            let key = index.to_string();
                            if let Some(found) = self.array_property_get(array, &key, object)? {
                                return Ok(GetOutcome::Value(found));
                            }
                            if !self.inherits(object, &key) {
                                return Ok(GetOutcome::Value(Value::Undefined));
                            }
                            let Some(prototype) = self.prototype_of(object) else {
                                return Ok(GetOutcome::Value(Value::Undefined));
                            };
                            return self.ordinary_get_tail(prototype, &key, object);
                        }
                    }
                }
                Value::Object(_) | Value::Window | Value::Undefined | Value::Null => {}
                Value::String(_) | Value::NodeList(_) | Value::FileList(_) | Value::Bytes(_) => {
                    if number >= 0.0 && number.fract() == 0.0 {
                        return self
                            .index(object.clone(), Value::Number(number))
                            .map(GetOutcome::Value);
                    }
                }
                Value::TypedArray(array) if number >= 0.0 && number.fract() == 0.0 => {
                    let value = super::typed::read_element(&array.borrow(), number as usize);
                    return Ok(GetOutcome::Value(value.unwrap_or(Value::Undefined)));
                }
                _ => {}
            }
        }
        if matches!(
            object,
            Value::Undefined | Value::Null | Value::Uninitialized
        ) {
            return Err(self.type_error(format!(
                "Cannot read properties of {}",
                object.string_value()
            )));
        }
        if let Value::String(s) = key {
            return self.get_property_tail(object, &s);
        }
        let key = self.coerce_key(key)?;
        self.get_property_tail(object, &key)
    }

    pub(super) fn set_index(
        &mut self,
        object: &Value,
        key: Value,
        value: Value,
        strict: bool,
    ) -> Result<(), ScriptError> {
        if matches!(
            object,
            Value::Undefined | Value::Null | Value::Uninitialized
        ) {
            return Err(self.type_error(format!(
                "Cannot set properties of {}",
                object.string_value()
            )));
        }
        if let Value::Number(number) = key
            && number >= 0.0
            && number.fract() == 0.0
        {
            match object {
                Value::Array(array) if number < 4_294_967_295.0 => {
                    let index = number as usize;
                    // an index only needs the named-property path when the array has some
                    if !array.borrow().properties().is_empty()
                        && self.array_property_set(
                            array,
                            &index.to_string(),
                            value.clone(),
                            strict,
                        )?
                    {
                        return Ok(());
                    }
                    let custom_proto = array
                        .borrow()
                        .extra
                        .as_ref()
                        .is_some_and(|extra| extra.prototype.is_some());
                    let dirty_protos = custom_proto
                        || !self
                            .array_protos_clean(unsafe { &*super::heap::heap_ptr(self.heap_id) });
                    if dirty_protos {
                        let present = array
                            .borrow()
                            .get(index)
                            .is_some_and(|v| !matches!(v, Value::Uninitialized));
                        if !present
                            && self.array_inherited_set(
                                object,
                                &index.to_string(),
                                &value,
                                strict,
                            )?
                        {
                            return Ok(());
                        }
                    }
                    if let Some(refusal) = array_write_refusal(array, index) {
                        return if strict {
                            Err(self.type_error(refusal))
                        } else {
                            Ok(())
                        };
                    }
                    return set_array_element(array, index, value);
                }
                Value::TypedArray(array) => {
                    if self.is_immutable_buffer(&array.borrow().buffer) {
                        if strict {
                            return Err(self.type_error(
                                "Cannot assign to read only property of an immutable typed array",
                            ));
                        }
                        return Ok(());
                    }
                    return self.typed_set(array, number as usize, value);
                }
                _ => {}
            }
        }
        let key = self.coerce_key(key)?;
        self.set_property(object, &key, value, strict)
    }

    pub(super) fn delete_property(
        &mut self,
        target: &Value,
        key: &str,
        strict: bool,
    ) -> Result<bool, ScriptError> {
        if matches!(target, Value::ClassList(_) | Value::TokenList(_))
            && let Some(index) = array_index(key)
        {
            if index as usize >= self.token_items(target).len() {
                return Ok(true);
            }
            if strict {
                return Err(self.type_error(format!("Cannot delete token list index '{key}'")));
            }
            return Ok(false);
        }
        if let Value::Element(handle) = target
            && self.option_property(handle.id, key).is_some()
        {
            if strict {
                return Err(self.type_error(format!("Cannot delete option '{key}'")));
            }
            return Ok(false);
        }
        if let Some(object) = self.wrapper_object(target) {
            return self.delete_property(&Value::Object(object), key, strict);
        }
        if self.added_property(target, key).is_some()
            && let Some(added) = self.added_object(target)
        {
            return self.delete_property(&Value::Object(added), key, strict);
        }
        if let Value::TypedArray(array) = target {
            if let Some(number) = super::typed::canonical_numeric_index(key) {
                if super::typed::valid_index(&array.borrow(), number).is_some() {
                    if strict {
                        return Err(self.type_error(format!(
                            "Cannot delete property '{key}' of [object {}]",
                            array.borrow().kind.name()
                        )));
                    }
                    return Ok(false);
                }
                return Ok(true);
            }
            let object = Value::Object(super::typed_object(array));
            return self.delete_property(&object, key, strict);
        }
        match target {
            Value::Object(object)
                if self.has_proxies && super::reflect::proxy_of(object).is_some() =>
            {
                let proxy = super::reflect::proxy_of(object).expect("checked above");
                self.proxy_delete(&proxy, key, strict)
            }
            Value::Object(object) => {
                let deferred_key = match &object.borrow().class {
                    ObjectClass::DeferredModuleNamespace(k) => Some(k.clone()),
                    _ => None,
                };
                if let Some(module_key) = deferred_key {
                    if key == "then" {
                        return Ok(true);
                    }
                    if !super::object::is_symbol_key(key) {
                        self.ensure_deferred_evaluated(&module_key)?;
                    }
                }
                if let ObjectClass::String(text) = &object.borrow().class {
                    let non_config = key == "length"
                        || array_index(key)
                            .is_some_and(|idx| (idx as usize) < super::strings::utf16_length(text));
                    if non_config {
                        if strict {
                            return Err(self.type_error(format!(
                                "Cannot delete property '{key}' of [object String]"
                            )));
                        }
                        return Ok(false);
                    }
                }
                let configurable = object
                    .borrow()
                    .property(key)
                    .map(|property| property.configurable);
                match configurable {
                    None => Ok(true),
                    Some(true) => {
                        let mut borrowed = object.borrow_mut();
                        borrowed.remove(key);
                        if let ObjectClass::Arguments(Some(mapped)) = &mut borrowed.class
                            && let Some((idx, _)) = mapped.slot_for(key)
                        {
                            mapped.slots[idx] = None;
                        }
                        Ok(true)
                    }
                    Some(false) if strict => Err(self.type_error(format!(
                        "Cannot delete property '{}' of {}",
                        display_key(key),
                        receiver_label(target)
                    ))),
                    Some(false) => Ok(false),
                }
            }
            Value::Undefined | Value::Null => Err(self.type_error(format!(
                "Cannot convert undefined or null to object (deleting '{}')",
                display_key(key)
            ))),
            Value::Array(_) if key == "length" => {
                if strict {
                    return Err(
                        self.type_error("Cannot delete property 'length' of [object Array]")
                    );
                }
                Ok(false)
            }
            Value::Array(array) => {
                let configurable = {
                    let borrowed = array.borrow();
                    borrowed.own(key).map(|property| {
                        property.configurable && borrowed.integrity() < super::Integrity::Sealed
                    })
                };
                match configurable {
                    Some(true) => {
                        if let Some(extra) = array.borrow_mut().extra.as_mut() {
                            extra.properties.retain(|(name, _)| name != key);
                        }
                        return Ok(true);
                    }
                    Some(false) if strict => {
                        return Err(self.type_error(format!(
                            "Cannot delete property '{}' of [object Array]",
                            display_key(key)
                        )));
                    }
                    Some(false) => return Ok(false),
                    None => {}
                }
                if let Some(index) = array_index(key) {
                    let present = array
                        .borrow()
                        .get(index as usize)
                        .is_some_and(|value| !matches!(value, Value::Uninitialized));
                    if present && array.borrow().integrity() >= super::Integrity::Sealed {
                        return if strict {
                            Err(self.type_error(format!(
                                "Cannot delete property '{key}' of [object Array]"
                            )))
                        } else {
                            Ok(false)
                        };
                    }
                    let mut array = array.borrow_mut();
                    if let Some(slot) = array.get_mut(index as usize) {
                        *slot = Value::Uninitialized;
                    }
                }
                Ok(true)
            }
            Value::Window => {
                if key.starts_with(GLOBAL_LEXICAL_PREFIX) {
                    return Ok(true);
                }
                let mut global = self.page_global().borrow_mut();
                if global
                    .accessors
                    .get(key)
                    .is_some_and(|property| !property.configurable)
                {
                    drop(global);
                    if strict {
                        return Err(self.type_error(format!(
                            "Cannot delete property '{}' of [object Window]",
                            display_key(key)
                        )));
                    }
                    return Ok(false);
                }
                global.accessors.remove(key);
                global.values.remove(key);
                global.hidden.remove(key);
                Ok(true)
            }
            Value::Storage(storage) => {
                let key = Value::String(key.into());
                self.call_builtin(
                    Rc::new(super::Builtin::StorageRemoveItem(storage.clone())),
                    vec![key],
                )?;
                Ok(true)
            }
            // a name dataset does not list, such as one with a hyphen before a letter, names no
            // attribute
            Value::Dataset(handle) => {
                if self.dataset_has(target, key) {
                    self.remove_element_attribute(handle, &super::dataset_attribute_name(key));
                    if self.has_custom_elements() {
                        self.run_element_reactions()?;
                    }
                }
                Ok(true)
            }
            _ => Ok(true),
        }
    }

    pub(super) fn has_property(&mut self, target: &Value, key: &str) -> Result<bool, ScriptError> {
        if let Value::Element(handle) = target
            && self.control_property(handle.id, key).is_some()
        {
            return Ok(true);
        }
        if let Some(object) = self.wrapper_object(target) {
            return self.has_property(&Value::Object(object), key);
        }
        if self.added_property(target, key).is_some() {
            return Ok(true);
        }
        match target {
            Value::Object(object) => {
                let mut current = Some(object.clone());
                while let Some(object) = current {
                    let borrowed = object.borrow();
                    if (borrowed.jit_flags & super::object::JIT_FLAG_NO_PROTO_IC) == 0 {
                        if borrowed.contains_key(key) {
                            return Ok(true);
                        }
                        current = borrowed.prototype_or(&self.intrinsics);
                        continue;
                    }
                    if let ObjectClass::Proxy(proxy) = &borrowed.class {
                        let proxy = proxy.clone();
                        drop(borrowed);
                        return self.proxy_has(&proxy, key);
                    }
                    if let ObjectClass::ArrayProto(array) = &borrowed.class {
                        let array_borrowed = array.borrow();
                        let has_own = key == "length"
                            || array_borrowed.own(key).is_some()
                            || array_index(key).is_some_and(|index| {
                                array_borrowed
                                    .get(index as usize)
                                    .is_some_and(|v| !matches!(v, Value::Uninitialized))
                            });
                        if has_own {
                            return Ok(true);
                        }
                        current = borrowed.prototype_or(&self.intrinsics);
                        continue;
                    }
                    if let ObjectClass::TypedArrayProto(array) = &borrowed.class {
                        if let Some(number) = super::typed::canonical_numeric_index(key) {
                            return Ok(super::typed::valid_index(&array.borrow(), number).is_some());
                        }
                        if array
                            .borrow()
                            .object
                            .as_ref()
                            .is_some_and(|obj| obj.borrow().contains_key(key))
                        {
                            return Ok(true);
                        }
                        current = borrowed.prototype_or(&self.intrinsics);
                        continue;
                    }
                    if let ObjectClass::DeferredModuleNamespace(module_key) = &borrowed.class {
                        if key == "then" {
                            return Ok(false);
                        }
                        if super::object::is_symbol_key(key) {
                            return Ok(borrowed.contains_key(key));
                        }
                        let module_key = module_key.clone();
                        drop(borrowed);
                        self.ensure_deferred_evaluated(&module_key)?;
                        return Ok(object.borrow().contains_key(key));
                    }
                    if borrowed.contains_key(key)
                        || exotic_own(&borrowed, key).is_some()
                        || self.map_attribute(&object, key).is_some()
                    {
                        return Ok(true);
                    }
                    current = borrowed.prototype_or(&self.intrinsics);
                }
                Ok(false)
            }
            Value::TypedArray(array) => {
                if let Some(number) = super::typed::canonical_numeric_index(key) {
                    return Ok(super::typed::valid_index(&array.borrow(), number).is_some());
                }
                let object = super::typed_object(array);
                self.has_property(&Value::Object(object), key)
            }
            Value::Dataset(_) => {
                if self.dataset_has(target, key) {
                    return Ok(true);
                }
                match self.prototype_of(target) {
                    Some(proto) => self.has_property(&Value::Object(proto), key),
                    None => Ok(false),
                }
            }
            Value::Array(array) => {
                if key == "length" || array.borrow().own(key).is_some() {
                    return Ok(true);
                }
                // an index nothing was put at is no property of the array, though one of its
                // prototypes may have it
                let own = array_index(key).is_some_and(|index| {
                    (array.borrow().get(index as usize))
                        .is_some_and(|value| !matches!(value, Value::Uninitialized))
                });
                if own {
                    return Ok(true);
                }
                match self.prototype_of(target) {
                    Some(proto) => self.has_property(&Value::Object(proto), key),
                    None => Ok(false),
                }
            }
            Value::Window => {
                if key.starts_with(GLOBAL_LEXICAL_PREFIX) {
                    return Ok(false);
                }
                let own = {
                    let global = self.page_global().borrow();
                    global.values.contains_key(key) || global.accessors.contains_key(key)
                };
                if own {
                    return Ok(true);
                }
                self.host_has(target, key)
            }
            Value::AnimatedClass(_) => Ok(self.inherits(target, key)),
            _ => self.host_has(target, key),
        }
    }

    // the items of a storage area that show as its properties: those whose key names nothing
    // the area inherits, such as getItem or length
    pub(super) fn storage_items(&self, area: &Value) -> Vec<(String, String)> {
        let Value::Storage(storage) = area else {
            return Vec::new();
        };
        storage
            .borrow()
            .values
            .iter()
            .filter(|(key, _)| !self.inherits(area, key))
            .map(|(key, item)| (key.clone(), item.clone()))
            .collect()
    }

    fn dataset_has(&self, dataset: &Value, key: &str) -> bool {
        self.dataset_items(dataset)
            .iter()
            .any(|(name, _)| name == key)
    }

    // an element's data attributes as its dataset names them, in attribute order
    pub(super) fn dataset_items(&self, dataset: &Value) -> Vec<(String, String)> {
        let Value::Dataset(handle) = dataset else {
            return Vec::new();
        };
        let document = self.document.borrow();
        let Some(element) = document.element(handle.id) else {
            return Vec::new();
        };
        element
            .attrs
            .iter()
            .filter_map(|(name, value)| {
                let rest = name.strip_prefix("data-")?;
                if rest.bytes().any(|byte| byte.is_ascii_uppercase()) {
                    return None;
                }
                let mut key = String::with_capacity(rest.len());
                let mut characters = rest.chars().peekable();
                while let Some(character) = characters.next() {
                    match characters.peek() {
                        Some(next) if character == '-' && next.is_ascii_lowercase() => {
                            key.push(next.to_ascii_uppercase());
                            characters.next();
                        }
                        _ => key.push(character),
                    }
                }
                Some((key, value.clone()))
            })
            .collect()
    }

    // whether one of the value's prototypes has the property
    pub(super) fn inherits(&self, target: &Value, key: &str) -> bool {
        let mut current = self.prototype_of(target);
        while let Some(object) = current {
            let borrowed = object.borrow();
            if let ObjectClass::ArrayProto(array) = &borrowed.class {
                let array_borrowed = array.borrow();
                if key == "length"
                    || array_borrowed.own(key).is_some()
                    || array_index(key).is_some_and(|index| {
                        array_borrowed
                            .get(index as usize)
                            .is_some_and(|v| !matches!(v, Value::Uninitialized))
                    })
                {
                    return true;
                }
            } else if let ObjectClass::TypedArrayProto(array) = &borrowed.class {
                if let Some(number) = super::typed::canonical_numeric_index(key) {
                    return super::typed::valid_index(&array.borrow(), number).is_some();
                }
                if array
                    .borrow()
                    .object
                    .as_ref()
                    .is_some_and(|obj| obj.borrow().contains_key(key))
                {
                    return true;
                }
            } else if borrowed.contains_key(key) {
                return true;
            }
            current = borrowed.prototype_or(&self.intrinsics);
        }
        false
    }

    fn host_has(&mut self, target: &Value, key: &str) -> Result<bool, ScriptError> {
        match self.member(target.clone(), key) {
            Ok(_) => Ok(true),
            Err(_) if matches!(target, Value::NodeList(list) if list.is_collection() && self.named_item(list, key).is_some()) => {
                Ok(true)
            }
            Err(error) if is_missing_property(&error) => {
                let mut current = self.prototype_of(target);
                while let Some(object) = current {
                    let borrowed = object.borrow();
                    if borrowed.contains_key(key) {
                        return Ok(true);
                    }
                    current = borrowed.prototype_or(&self.intrinsics);
                }
                Ok(matches!(target, Value::Window) && self.window_named_property(key).is_some())
            }
            Err(error) => Err(error),
        }
    }

    pub(super) fn super_base(&mut self, home: &Value) -> Result<Value, ScriptError> {
        let Value::Object(home) = home else {
            return Err(self.reference_error("'super' keyword unexpected here"));
        };
        Ok(match home.borrow().prototype_or(&self.intrinsics) {
            Some(proto) => Value::Object(proto),
            None => Value::Null,
        })
    }

    pub(super) fn get_private(&mut self, object: &Value, key: &str) -> Result<Value, ScriptError> {
        let slot = self.backing_object(object).and_then(|handle| {
            handle
                .borrow()
                .property(key)
                .map(|property| property.slot.clone())
        });
        match slot {
            Some(Slot::Data(value)) => Ok(value),
            Some(Slot::Accessor(accessors)) => match accessors.get {
                Some(getter) => self.call_function(getter, object.clone(), Vec::new()),
                None => Err(self.type_error(format!(
                    "'{}' was defined without a getter",
                    display_key(key)
                ))),
            },
            None => Err(self.type_error(format!(
                "Cannot read private member {} from an object whose class did not declare it",
                display_key(key)
            ))),
        }
    }

    pub(super) fn set_private(
        &mut self,
        object: &Value,
        key: &str,
        value: Value,
    ) -> Result<(), ScriptError> {
        let Some(handle) = self.backing_object(object) else {
            return Err(self.type_error(format!(
                "Cannot write private member {} to an object whose class did not declare it",
                display_key(key)
            )));
        };
        let slot = handle
            .borrow()
            .property(key)
            .map(|property| (property.slot.clone(), property.writable));
        match slot {
            Some((Slot::Data(_), true)) => {
                handle.borrow_mut().insert(key.to_string(), value);
                Ok(())
            }
            Some((Slot::Data(_), false)) => Err(self.type_error(format!(
                "Private method {} is not writable",
                display_key(key)
            ))),
            Some((Slot::Accessor(accessors), _)) => match accessors.set {
                Some(setter) => self
                    .call_function(setter, object.clone(), vec![value])
                    .map(|_| ()),
                None => Err(self.type_error(format!(
                    "'{}' was defined without a setter",
                    display_key(key)
                ))),
            },
            None => Err(self.type_error(format!(
                "Cannot write private member {} to an object whose class did not declare it",
                display_key(key)
            ))),
        }
    }

    // CreateDataPropertyOrThrow, used by class fields
    pub(super) fn define_own(
        &mut self,
        object: &ObjectHandle,
        key: String,
        property: Property,
    ) -> Result<(), ScriptError> {
        let (existing, extensible) = {
            let borrowed = object.borrow();
            (
                borrowed
                    .property(&key)
                    .map(|existing| existing.configurable),
                borrowed.extensible,
            )
        };
        match existing {
            Some(false) => {
                Err(self.type_error(format!("Cannot redefine property: {}", display_key(&key))))
            }
            None if !extensible => Err(self.type_error(format!(
                "Cannot define property {}, object is not extensible",
                display_key(&key)
            ))),
            _ => {
                object.borrow_mut().define(key, property);
                Ok(())
            }
        }
    }

    pub(super) fn new_plain_object(&self) -> ObjectHandle {
        new_object(JsObject::with_prototype(
            Some(self.intrinsics.object_prototype.clone()),
            ObjectClass::Ordinary,
        ))
    }

    pub(super) fn new_array(values: Vec<Value>) -> Value {
        Value::Array(super::heap::alloc_array(values.into()))
    }

    // own enumerable properties, string and symbol keyed, as object spread copies them
    pub(super) fn own_enumerable_entries(
        &mut self,
        source: &Value,
    ) -> Result<Vec<(String, Value)>, ScriptError> {
        self.enumerable_own_properties(source, true, true)
    }

    // keys alone are read without calling getters, as Object.keys does
    pub(super) fn enumerable_own_properties(
        &mut self,
        source: &Value,
        with_values: bool,
        include_symbols: bool,
    ) -> Result<Vec<(String, Value)>, ScriptError> {
        if let Value::Element(handle) = source
            && let Some(options) = self.indexed_options(handle.id)
        {
            let mut entries: Vec<_> = options
                .iter()
                .copied()
                .enumerate()
                .map(|(index, id)| {
                    let value = if with_values {
                        self.node_value(id)
                    } else {
                        Value::Undefined
                    };
                    (index.to_string(), value)
                })
                .collect();
            entries.extend(self.enumerable_own_properties(
                &Value::Object(handle.object.clone()),
                with_values,
                include_symbols,
            )?);
            return Ok(entries);
        }
        if let Some(object) = self.wrapper_object(source) {
            return self.enumerable_own_properties(
                &Value::Object(object),
                with_values,
                include_symbols,
            );
        }
        if let Some(added) = self.added_object(source) {
            let mut entries = self.member_entries(source, with_values, include_symbols)?;
            let keys = if include_symbols {
                self.all_own_property_keys(&Value::Object(added.clone()))?
            } else {
                self.own_property_keys(&Value::Object(added.clone()), false)?
            };
            for key in keys {
                let listed = added
                    .borrow()
                    .property(&key)
                    .is_some_and(|property| property.enumerable);
                entries.retain(|(name, _)| *name != key);
                if listed {
                    let value = if with_values {
                        self.get_property(source, &key)?
                    } else {
                        Value::Undefined
                    };
                    entries.push((key, value));
                }
            }
            return Ok(entries);
        }
        self.member_entries(source, with_values, include_symbols)
    }

    fn member_entries(
        &mut self,
        source: &Value,
        with_values: bool,
        include_symbols: bool,
    ) -> Result<Vec<(String, Value)>, ScriptError> {
        match source {
            Value::Object(object)
                if self.has_proxies && super::reflect::proxy_of(object).is_some() =>
            {
                let proxy = super::reflect::proxy_of(object).expect("checked above");
                let keys = self.proxy_own_keys(&proxy)?;
                let mut entries = Vec::new();
                for key in keys {
                    if !include_symbols && super::object::is_symbol_key(&key) {
                        continue;
                    }
                    let enumerable = self
                        .proxy_own_property(&proxy, &key)?
                        .is_some_and(|property| property.enumerable);
                    if enumerable {
                        let value = if with_values {
                            self.proxy_get(&proxy, &key, source)?
                        } else {
                            Value::Undefined
                        };
                        entries.push((key, value));
                    }
                }
                Ok(entries)
            }
            Value::Object(object) => {
                let deferred_key = match &object.borrow().class {
                    ObjectClass::DeferredModuleNamespace(k) => Some(k.clone()),
                    _ => None,
                };
                if let Some(module_key) = deferred_key {
                    self.ensure_deferred_evaluated(&module_key)?;
                }
                let keys: Vec<String> = {
                    let borrowed = object.borrow();
                    let mut keys = Vec::new();
                    keys.extend((0..self.index_count(&borrowed)).map(|index| index.to_string()));
                    borrowed.collect_enumerable_keys(include_symbols, &mut keys);
                    keys
                };
                if keys.len() > MAX_RUNTIME_OBJECT_PROPERTIES {
                    return Err(runtime_error(
                        "object property count exceeds the deterministic limit",
                    ));
                }
                let is_namespace = matches!(
                    object.borrow().class,
                    ObjectClass::ModuleNamespace | ObjectClass::DeferredModuleNamespace(_)
                );
                let is_deferred = matches!(
                    object.borrow().class,
                    ObjectClass::DeferredModuleNamespace(_)
                );
                let mut entries = Vec::with_capacity(keys.len());
                for key in keys {
                    if is_deferred && key == "then" {
                        continue;
                    }
                    let value = if with_values {
                        self.ordinary_get(object.clone(), &key, source)?
                    } else {
                        if is_namespace {
                            let _ = self.own_property_of(source, &key)?;
                        }
                        Value::Undefined
                    };
                    entries.push((key, value));
                }
                Ok(entries)
            }
            // an array with named properties or set-apart elements answers through its keys
            // and descriptors; a plain list of elements takes the quick path below
            Value::Array(array) if !array.borrow().properties().is_empty() => {
                let keys = if include_symbols {
                    self.all_own_property_keys(source)?
                } else {
                    self.own_property_keys(source, false)?
                };
                let mut entries = Vec::new();
                for key in keys {
                    if !self
                        .own_property_of(source, &key)?
                        .is_some_and(|property| property.enumerable)
                    {
                        continue;
                    }
                    let value = if with_values {
                        self.get_property(source, &key)?
                    } else {
                        Value::Undefined
                    };
                    entries.push((key, value));
                }
                Ok(entries)
            }
            Value::Window | Value::NodeList(_) | Value::Location(_) => {
                let keys = if include_symbols {
                    self.all_own_property_keys(source)?
                } else {
                    self.own_property_keys(source, false)?
                };
                let mut entries = Vec::new();
                for key in keys {
                    if !self
                        .own_property_of(source, &key)?
                        .is_some_and(|property| property.enumerable)
                    {
                        continue;
                    }
                    let value = if with_values {
                        self.get_property(source, &key)?
                    } else {
                        Value::Undefined
                    };
                    entries.push((key, value));
                }
                Ok(entries)
            }
            Value::TypedArray(array) => {
                let mut entries: Vec<(String, Value)> = {
                    let array = array.borrow();
                    (0..super::typed::element_count(&array))
                        .map(|index| {
                            let value = with_values
                                .then(|| super::typed::read_element(&array, index))
                                .flatten()
                                .unwrap_or(Value::Undefined);
                            (index.to_string(), value)
                        })
                        .collect()
                };
                if array.borrow().object.is_some() {
                    let object = Value::Object(super::typed_object(array));
                    entries.extend(self.enumerable_own_properties(
                        &object,
                        with_values,
                        include_symbols,
                    )?);
                }
                Ok(entries)
            }
            Value::Storage(_) => Ok(self
                .storage_items(source)
                .into_iter()
                .map(|(key, item)| (key, Value::String(item.into())))
                .collect()),
            Value::Dataset(_) => Ok(self
                .dataset_items(source)
                .into_iter()
                .map(|(key, item)| (key, Value::String(item.into())))
                .collect()),
            Value::ClassList(_) | Value::TokenList(_) => Ok(self
                .token_items(source)
                .into_iter()
                .enumerate()
                .map(|(index, token)| (index.to_string(), token))
                .collect()),
            Value::Style(handle) => Ok(self.style_entries(handle)),
            other => enumerable_object_properties(other.clone()),
        }
    }

    // own enumerable string keys in property order, as JSON.stringify and Object.keys see them
    pub(super) fn own_enumerable_keys(
        &mut self,
        value: &Value,
    ) -> Result<Vec<String>, ScriptError> {
        Ok(self
            .enumerable_own_properties(value, false, false)?
            .into_iter()
            .map(|(key, _)| key)
            .filter(|key| !super::object::is_symbol_key(key))
            .collect())
    }

    // for-in visits enumerable string keys along the prototype chain, each name once
    pub(super) fn for_in_prepare(&mut self, value: Value) -> Result<VmIterator, ScriptError> {
        if let Value::Object(object) = &value
            && !matches!(
                object.borrow().class,
                ObjectClass::ModuleNamespace
                    | ObjectClass::DeferredModuleNamespace(_)
                    | ObjectClass::Proxy(_)
            )
        {
            let mut proto_has_enumerable = false;
            let mut walk = object.borrow().prototype_or(&self.intrinsics);
            while let Some(proto) = walk {
                let borrowed = proto.borrow();
                if borrowed.has_enumerable()
                    || (borrowed.jit_flags & super::object::JIT_FLAG_NO_PROTO_IC) != 0
                {
                    proto_has_enumerable = true;
                    break;
                }
                walk = borrowed.prototype_or(&self.intrinsics);
            }
            if !proto_has_enumerable {
                let borrowed = object.borrow();
                let shape_id = if (borrowed.jit_flags & super::object::JIT_FLAG_NO_PROTO_IC) == 0 {
                    borrowed.shape_id
                } else {
                    0
                };
                let keys: Rc<[JsStr]> = if exotic_length(&borrowed) > 0 {
                    let mut keys: Vec<JsStr> = (0..exotic_length(&borrowed))
                        .map(|index| JsStr::from(index.to_string()))
                        .collect();
                    borrowed.visit_for_in_keys(|key, enumerable| {
                        if enumerable {
                            keys.push(JsStr::new(key));
                        }
                    });
                    Rc::from(keys)
                } else {
                    borrowed.own_enumerable_jsstr_rc()
                };
                drop(borrowed);
                return Ok(VmIterator::Keys {
                    keys,
                    index: 0,
                    object: value,
                    cached_shape_id: shape_id,
                });
            }
        }
        let keys: Rc<[JsStr]> = self
            .for_in_keys(&value)?
            .into_iter()
            .map(JsStr::from)
            .collect::<Vec<_>>()
            .into();
        Ok(VmIterator::Keys {
            keys,
            index: 0,
            object: value,
            cached_shape_id: 0,
        })
    }

    pub(super) fn for_in_keys(&mut self, value: &Value) -> Result<Vec<String>, ScriptError> {
        if let Some(object) = self.wrapper_object(value) {
            let keys = self.for_in_keys(&Value::Object(object))?;
            return Ok(self.option_keys(value, keys));
        }
        if self.has_proxies
            && let Value::Object(object) = value
            && super::reflect::proxy_of(object).is_some()
        {
            return self.own_enumerable_keys(value);
        }
        match value {
            Value::Object(object) => {
                // fast path: if no prototype in the chain has enumerable keys (the common case
                // with Object.prototype), no shadowing is possible and no HashSet is needed
                let mut proto_has_enumerable = false;
                let mut walk = object.borrow().prototype_or(&self.intrinsics);
                while let Some(proto) = walk {
                    let borrowed = proto.borrow();
                    if borrowed.has_enumerable()
                        || matches!(
                            borrowed.class,
                            ObjectClass::String(_)
                                | ObjectClass::ArrayProto(_)
                                | ObjectClass::TypedArrayProto(_)
                        )
                    {
                        proto_has_enumerable = true;
                        break;
                    }
                    walk = borrowed.prototype_or(&self.intrinsics);
                }
                if !proto_has_enumerable {
                    let deferred_key = match &object.borrow().class {
                        ObjectClass::DeferredModuleNamespace(k) => Some(k.clone()),
                        _ => None,
                    };
                    if let Some(module_key) = deferred_key {
                        self.ensure_deferred_evaluated(&module_key)?;
                    }
                    let is_namespace = matches!(
                        object.borrow().class,
                        ObjectClass::ModuleNamespace | ObjectClass::DeferredModuleNamespace(_)
                    );
                    let is_deferred = matches!(
                        object.borrow().class,
                        ObjectClass::DeferredModuleNamespace(_)
                    );
                    let borrowed = object.borrow();
                    let mut keys = Vec::new();
                    keys.extend((0..self.index_count(&borrowed)).map(|index| index.to_string()));
                    borrowed.collect_enumerable_keys(false, &mut keys);
                    drop(borrowed);
                    if is_deferred {
                        keys.retain(|k| k != "then");
                    }
                    if is_namespace {
                        for key in &keys {
                            let _ = self.own_property_of(value, key)?;
                        }
                    }
                    return Ok(keys);
                }
                let mut seen = HashSet::default();
                let mut keys = Vec::new();
                let mut current = Some(object.clone());
                while let Some(object) = current {
                    let borrowed = object.borrow();
                    if let ObjectClass::ArrayProto(array) = &borrowed.class {
                        Self::collect_array_for_in_keys(array, &mut seen, &mut keys);
                        current = borrowed.prototype_or(&self.intrinsics);
                        continue;
                    }
                    if let ObjectClass::TypedArrayProto(array) = &borrowed.class {
                        Self::collect_typed_for_in_keys(array, &mut seen, &mut keys);
                        current = borrowed.prototype_or(&self.intrinsics);
                        continue;
                    }
                    for index in 0..self.index_count(&borrowed) {
                        let key = index.to_string();
                        if seen.insert(key.clone()) {
                            keys.push(key);
                        }
                    }
                    borrowed.visit_for_in_keys(|key, enumerable| {
                        if seen.insert(key.to_string()) && enumerable {
                            keys.push(key.to_string());
                        }
                    });
                    current = borrowed.prototype_or(&self.intrinsics);
                }
                Ok(keys)
            }
            Value::TypedArray(array) => {
                let mut seen = HashSet::default();
                let mut keys = Vec::new();
                Self::collect_typed_for_in_keys(array, &mut seen, &mut keys);
                let mut current = self.prototype_of(value);
                while let Some(object) = current {
                    let borrowed = object.borrow();
                    if let ObjectClass::ArrayProto(proto_array) = &borrowed.class {
                        Self::collect_array_for_in_keys(proto_array, &mut seen, &mut keys);
                        current = borrowed.prototype_or(&self.intrinsics);
                        continue;
                    }
                    if let ObjectClass::TypedArrayProto(proto_array) = &borrowed.class {
                        Self::collect_typed_for_in_keys(proto_array, &mut seen, &mut keys);
                        current = borrowed.prototype_or(&self.intrinsics);
                        continue;
                    }
                    for index in 0..self.index_count(&borrowed) {
                        let key = index.to_string();
                        if seen.insert(key.clone()) {
                            keys.push(key);
                        }
                    }
                    borrowed.visit_for_in_keys(|key, enumerable| {
                        if seen.insert(key.to_string()) && enumerable {
                            keys.push(key.to_string());
                        }
                    });
                    current = borrowed.prototype_or(&self.intrinsics);
                }
                Ok(keys)
            }
            Value::Array(array) => {
                let mut seen = HashSet::default();
                let mut keys = Vec::new();
                Self::collect_array_for_in_keys(array, &mut seen, &mut keys);
                let mut current = self.prototype_of(value);
                while let Some(object) = current {
                    let borrowed = object.borrow();
                    if let ObjectClass::ArrayProto(proto_array) = &borrowed.class {
                        Self::collect_array_for_in_keys(proto_array, &mut seen, &mut keys);
                        current = borrowed.prototype_or(&self.intrinsics);
                        continue;
                    }
                    if let ObjectClass::TypedArrayProto(proto_array) = &borrowed.class {
                        Self::collect_typed_for_in_keys(proto_array, &mut seen, &mut keys);
                        current = borrowed.prototype_or(&self.intrinsics);
                        continue;
                    }
                    for index in 0..self.index_count(&borrowed) {
                        let key = index.to_string();
                        if seen.insert(key.clone()) {
                            keys.push(key);
                        }
                    }
                    borrowed.visit_for_in_keys(|key, enumerable| {
                        if seen.insert(key.to_string()) && enumerable {
                            keys.push(key.to_string());
                        }
                    });
                    current = borrowed.prototype_or(&self.intrinsics);
                }
                Ok(keys)
            }
            Value::Undefined | Value::Null => Ok(Vec::new()),
            _ => {
                let mut seen = HashSet::default();
                let mut keys = Vec::new();
                for key in self.own_enumerable_keys(value)? {
                    if seen.insert(key.clone()) {
                        keys.push(key);
                    }
                }
                for key in self.own_property_keys(value, false)? {
                    seen.insert(key);
                }
                let mut current = self.prototype_of(value);
                while let Some(object) = current {
                    let borrowed = object.borrow();
                    borrowed.visit_for_in_keys(|key, enumerable| {
                        if seen.insert(key.to_string()) && enumerable {
                            keys.push(key.to_string());
                        }
                    });
                    current = borrowed.prototype_or(&self.intrinsics);
                }
                Ok(keys)
            }
        }
    }

    fn collect_typed_for_in_keys(
        array: &TypedArrayHandle,
        seen: &mut HashSet<String>,
        keys: &mut Vec<String>,
    ) {
        let count = super::typed::element_count(&array.borrow());
        for index in 0..count {
            let key = index.to_string();
            if seen.insert(key.clone()) {
                keys.push(key);
            }
        }
        if let Some(object) = array.borrow().object.clone() {
            object.borrow().visit_for_in_keys(|key, enumerable| {
                if seen.insert(key.to_string()) && enumerable {
                    keys.push(key.to_string());
                }
            });
        }
    }

    fn collect_array_for_in_keys(
        array: &ArrayHandle,
        seen: &mut HashSet<String>,
        keys: &mut Vec<String>,
    ) {
        let borrowed = array.borrow();
        let mut indices: Vec<(u32, String, bool)> = Vec::new();
        for (index, value) in borrowed.iter().enumerate() {
            if !matches!(value, Value::Uninitialized) {
                indices.push((index as u32, index.to_string(), true));
            }
        }
        let mut strings: Vec<(String, bool)> = Vec::new();
        for (name, property) in borrowed.properties() {
            if super::object::is_symbol_key(name) || super::object::is_private_key(name) {
                continue;
            }
            if let Some(index) = array_index(name) {
                indices.push((index, name.clone(), property.enumerable));
            } else {
                strings.push((name.clone(), property.enumerable));
            }
        }
        indices.sort_unstable_by_key(|(index, _, _)| *index);
        for (_, key, enumerable) in indices {
            if seen.insert(key.clone()) && enumerable {
                keys.push(key);
            }
        }
        seen.insert("length".to_string());
        for (key, enumerable) in strings {
            if seen.insert(key.clone()) && enumerable {
                keys.push(key);
            }
        }
    }

    pub(super) fn for_in_step(&mut self, iterator: &Value) -> Result<Option<JsStr>, ScriptError> {
        let Value::VmIterator(state) = iterator else {
            return Ok(None);
        };
        loop {
            let (key, object) = {
                let mut state = state.borrow_mut();
                let VmIterator::Keys {
                    keys,
                    index,
                    object,
                    cached_shape_id,
                } = &mut *state
                else {
                    return Ok(None);
                };
                let Some(key) = keys.get(*index).cloned() else {
                    return Ok(None);
                };
                *index += 1;
                if *cached_shape_id != 0
                    && let Value::Object(obj) = object
                    && obj.borrow().shape_id == *cached_shape_id
                {
                    return Ok(Some(key));
                }
                (key, object.clone())
            };
            // keys deleted during the loop are skipped
            if matches!(object, Value::Object(_)) && !self.has_property(&object, &key)? {
                continue;
            }
            return Ok(Some(key));
        }
    }

    fn sloppy_caller_of(&self, receiver: &Value) -> Value {
        let Value::Object(target) = receiver else {
            return Value::Null;
        };
        let mut found = false;
        for frame in self.frames.iter().rev() {
            if frame.is_eval() {
                continue;
            }
            let func = frame.function_value(&self.vm_stack);
            if !found {
                if matches!(func, Value::Object(ref obj) if ObjectHandle::ptr_eq(obj, target)) {
                    found = true;
                }
            } else {
                return if is_sloppy_normal_function(&func) {
                    func
                } else {
                    Value::Null
                };
            }
        }
        Value::Null
    }

    pub(super) fn arguments_object(
        &mut self,
        arguments: Vec<Value>,
        callee: Option<Value>,
        mapped: Option<super::object::MappedArguments>,
    ) -> Value {
        const CACHED_LENGTHS: usize = 9;
        let length = arguments.len();
        let has_callee = callee.is_some();
        let callee = callee.map_or_else(
            || {
                Slot::accessor(
                    Some(self.intrinsics.throw_type_error.clone()),
                    Some(self.intrinsics.throw_type_error.clone()),
                )
            },
            Slot::Data,
        );
        // every arguments object of a length has the same keys, so their shape is made once
        let cached = length * 2 + usize::from(has_callee);
        let shape = match self.arguments_shapes.get(cached) {
            Some(Some(shape)) => shape.clone(),
            _ => {
                let mut shape = Shape::root();
                for index in 0..length {
                    shape = shape.with_key_attrs(&index.to_string(), ATTR_DATA);
                }
                let hidden = Property::hidden(Value::Undefined).attrs();
                shape = shape.with_key_attrs("length", hidden);
                shape = shape.with_key_attrs(symbol_key!(iterator), hidden);
                shape =
                    shape.with_key_attrs("callee", if has_callee { hidden } else { ATTR_ACCESSOR });
                if length < CACHED_LENGTHS {
                    self.arguments_shapes.resize(CACHED_LENGTHS * 2, None);
                    self.arguments_shapes[cached] = Some(shape.clone());
                }
                shape
            }
        };
        let mut slots = Vec::with_capacity(length + 3);
        slots.extend(arguments.into_iter().map(Slot::Data));
        slots.push(Slot::Data(Value::Number(length as f64)));
        slots.push(Slot::Data(self.intrinsics.array_values.clone()));
        slots.push(callee);
        let has_mapping = mapped.is_some();
        let mut object = JsObject::from_shape_with_class(
            shape,
            slots,
            Some(self.intrinsics.object_prototype.clone()),
            ObjectClass::Arguments(mapped.map(Box::new)),
        );
        if has_mapping {
            object.disable_ic();
        }
        Value::Object(new_object(object))
    }

    pub(super) fn template_object(&mut self, code: &Rc<compiler::Code>, index: usize) -> Value {
        let key = (Rc::as_ptr(code) as usize, index);
        if let Some((_, value)) = self.template_cache.get(&key) {
            return value.clone();
        }
        let site = &code.templates[index];
        let cooked = site
            .cooked
            .iter()
            .map(|part| {
                part.as_ref().map_or(Value::Undefined, |part| {
                    Value::String(part.to_string().into())
                })
            })
            .collect();
        let raw = site
            .raw
            .iter()
            .map(|part| Value::String(part.to_string().into()))
            .collect();
        let strings = Self::new_array(cooked);
        let raw = Self::frozen_array(raw);
        if let Value::Array(array) = &strings {
            let mut borrowed = array.borrow_mut();
            let extra = borrowed.extra_mut();
            extra.properties.push((
                "raw".to_string(),
                Property {
                    slot: Slot::Data(raw),
                    enumerable: false,
                    writable: false,
                    configurable: false,
                },
            ));
            extra.integrity = super::Integrity::Frozen;
        }
        self.template_cache
            .insert(key, (code.clone(), strings.clone()));
        strings
    }

    pub(super) fn dynamic_import_promise(
        &mut self,
        base: Option<ScriptBase>,
        specifier: Value,
        options: Value,
        phase: u8,
    ) -> Value {
        let source_phase = phase == 1;
        let defer_phase = phase == 2;
        let parsed = (|| -> Result<(String, Option<Value>), ScriptError> {
            let specifier_str = self.coerce_string(specifier)?;
            let mut type_attribute: Option<Value> = None;
            if !matches!(options, Value::Undefined) {
                if is_primitive(&options) {
                    return Err(self.type_error("import options must be an object"));
                }
                let with_val = self.get_property(&options, "with")?;
                if !matches!(with_val, Value::Undefined) {
                    if is_primitive(&with_val) {
                        return Err(self.type_error("import attributes must be an object"));
                    }
                    let keys = self.all_own_property_keys(&with_val)?;
                    let mut unknown = None;
                    for key in keys {
                        if super::object::is_symbol_key(&key) {
                            continue;
                        }
                        if let Some(prop) = self.own_property_of(&with_val, &key)?
                            && prop.enumerable
                        {
                            let val = self.get_property(&with_val, &key)?;
                            if !matches!(val, Value::String(_)) {
                                return Err(
                                    self.type_error("import attribute value must be a string")
                                );
                            }
                            match key == "type" {
                                true => type_attribute = Some(val),
                                false => unknown = Some(key),
                            }
                        }
                    }
                    if let Some(key) = unknown {
                        return Err(self.type_error(format!("Invalid attribute key \"{key}\".")));
                    }
                }
            }
            // what is not known fails before anything is fetched, as style sheets do in a worker
            if let Some(Value::String(kind)) = &type_attribute
                && !matches!(&**kind, "json" | "text" | "bytes")
                && (&**kind != "css" || self.worker_sender.is_some())
            {
                return Err(self.type_error(format!("unsupported dynamic import type {kind}")));
            }
            if matches!(base, Some(ScriptBase::Opaque))
                && crate::weburl::Url::parse(&specifier_str, None).is_none()
            {
                return Err(self.type_error("cannot resolve a relative module without a base URL"));
            }
            Ok((specifier_str, type_attribute))
        })();
        match parsed {
            Ok((specifier, type_attribute)) => {
                let result = Self::pending_promise();
                let base_url = match base {
                    Some(ScriptBase::Address(url)) => Some((*url).clone()),
                    _ => self.base_url.clone(),
                };
                let pending = Rc::new(super::modules::PendingDynamicImport {
                    base_url,
                    specifier,
                    type_attribute,
                    source_phase,
                    defer_phase,
                    result: result.clone(),
                });
                let id = self.read_import_ahead(&pending);
                let callback = self.native_function(
                    super::realm::Native::Promise(Rc::new(
                        super::promises::PromiseFunction::DynamicImportRun(pending),
                    )),
                    "",
                    0,
                );
                // the module loads as a task, as a fetch would, so it cannot preempt the module
                // graph being evaluated nor the scripts that run once parsing ends
                self.schedule_after(id, None, false, callback);
                Value::Promise(result)
            }
            Err(error) => {
                let reason = self.take_thrown(error);
                Value::Promise(self.rejected_promise_value(reason))
            }
        }
    }

    pub(super) fn namespace_shell(&self, key: &str) -> ModuleNamespace {
        let object = JsObject::with_prototype(None, ObjectClass::ModuleNamespace);
        let ns = ModuleNamespace::with_key(key, BTreeMap::new());
        *ns.object.borrow_mut() = Some(Value::Object(new_object(object)));
        ns
    }

    pub(super) fn deferred_namespace_object(&self, namespace: &ModuleNamespace) -> Value {
        if let Some(existing) = namespace.deferred_object.borrow().as_ref() {
            return existing.clone();
        }
        let mut object = JsObject::with_prototype(
            None,
            ObjectClass::DeferredModuleNamespace(namespace.key.clone()),
        );
        let mut sorted: Vec<(&String, &Value)> = namespace.values.iter().collect();
        sorted.sort_by(|(a, _), (b, _)| a.encode_utf16().cmp(b.encode_utf16()));
        for (name, value) in sorted {
            object.define(
                name.clone(),
                Property {
                    slot: Slot::Data(value.clone()),
                    enumerable: true,
                    writable: true,
                    configurable: false,
                },
            );
        }
        object.define(
            symbol_key!(toStringTag).to_string(),
            Property {
                slot: Slot::Data(Value::String("Deferred Module".to_string().into())),
                enumerable: false,
                writable: false,
                configurable: false,
            },
        );
        object.extensible = false;
        let value = Value::Object(new_object(object));
        *namespace.deferred_object.borrow_mut() = Some(value.clone());
        value
    }

    pub(super) fn populate_namespace_object(
        &self,
        namespace: &mut ModuleNamespace,
        values: BTreeMap<String, Value>,
    ) {
        let mut sorted: Vec<(&String, &Value)> = values.iter().collect();
        sorted.sort_by(|(a, _), (b, _)| a.encode_utf16().cmp(b.encode_utf16()));
        if let Some(Value::Object(handle)) = namespace.object.borrow().as_ref() {
            let mut object = handle.borrow_mut();
            for (name, value) in sorted {
                object.define(
                    name.clone(),
                    Property {
                        slot: Slot::Data(value.clone()),
                        enumerable: true,
                        writable: true,
                        configurable: false,
                    },
                );
            }
            object.define(
                symbol_key!(toStringTag).to_string(),
                Property {
                    slot: Slot::Data(Value::String("Module".to_string().into())),
                    enumerable: false,
                    writable: false,
                    configurable: false,
                },
            );
            object.extensible = false;
        }
        namespace.values = values;
    }

    pub(super) fn namespace_object(&self, namespace: &ModuleNamespace) -> Value {
        if let Some(existing) = namespace.object.borrow().as_ref() {
            return existing.clone();
        }
        let mut object = JsObject::with_prototype(None, ObjectClass::ModuleNamespace);
        let mut sorted: Vec<(&String, &Value)> = namespace.values.iter().collect();
        sorted.sort_by(|(a, _), (b, _)| a.encode_utf16().cmp(b.encode_utf16()));
        for (name, value) in sorted {
            object.define(
                name.clone(),
                Property {
                    slot: Slot::Data(value.clone()),
                    enumerable: true,
                    writable: true,
                    configurable: false,
                },
            );
        }
        object.define(
            symbol_key!(toStringTag).to_string(),
            Property {
                slot: Slot::Data(Value::String("Module".to_string().into())),
                enumerable: false,
                writable: false,
                configurable: false,
            },
        );
        object.extensible = false;
        let value = Value::Object(new_object(object));
        *namespace.object.borrow_mut() = Some(value.clone());
        value
    }

    // ---- globals ----

    pub(super) fn has_global_binding(&self, name: &str) -> bool {
        if self.global.borrow().lexicals.contains(name) {
            return true;
        }
        if let Some(global_obj) = self.active_global_object() {
            let mut current = Some(global_obj);
            while let Some(object) = current {
                let borrowed = object.borrow();
                if borrowed.property(name).is_some() {
                    return true;
                }
                current = borrowed.prototype_or(&self.intrinsics);
            }
            return false;
        }
        {
            let global = self.global.borrow();
            if global.values.contains_key(name) || global.accessors.contains_key(name) {
                return true;
            }
        }
        self.lookup_global(name).is_some()
    }

    pub(super) fn lookup_global(&self, name: &str) -> Option<Value> {
        if let Some(global_obj) = self.active_global_object() {
            let mut current = Some(global_obj);
            while let Some(object) = current {
                let borrowed = object.borrow();
                if let Some(property) = borrowed.property(name) {
                    return match &property.slot {
                        Slot::Data(value) => Some(value.resolve()),
                        Slot::Accessor(_) => None,
                    };
                }
                current = borrowed.prototype_or(&self.intrinsics);
            }
            return None;
        }
        if let Some(value) = self.global.borrow().values.get(name) {
            return Some(value.resolve());
        }
        if let Ok(value) = self.member(Value::Window, name) {
            return Some(value);
        }
        // what window inherits is in scope as well: addEventListener, toString
        let mut current = Some(self.intrinsics.dom.prototype("EventTarget"));
        while let Some(object) = current {
            let borrowed = object.borrow();
            if let Some(property) = borrowed.property(name)
                && let Slot::Data(value) = &property.slot
            {
                return Some(value.resolve());
            }
            current = borrowed.prototype_or(&self.intrinsics);
        }
        self.window_named_property(name)
    }

    // the getter a global accessor runs, or undefined when it has none
    pub(super) fn get_global_accessor(&mut self, name: &str) -> Option<Result<Value, ScriptError>> {
        let property = self.global.borrow().accessors.get(name).cloned()?;
        Some(match property.slot {
            Slot::Accessor(accessors) => match accessors.get {
                Some(getter) => self.call_function(getter, Value::Window, Vec::new()),
                None => Ok(Value::Undefined),
            },
            Slot::Data(value) => Ok(value),
        })
    }

    pub(super) fn get_global(&mut self, name: &str) -> Result<Value, ScriptError> {
        let is_lex = {
            let global = self.global.borrow();
            !global.lexicals.is_empty() && global.lexicals.contains(name)
        };
        if is_lex {
            let key = global_lexical_key(name);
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
            return self
                .frame_named_property(self.active_realm, name)
                .ok_or_else(|| self.reference_error(format!("{name} is not defined")));
        }
        if let Some(value) = self.get_global_accessor(name) {
            return value;
        }
        match self.lookup_global(name) {
            Some(Value::Uninitialized) => {
                Err(self.reference_error(format!("Cannot access '{name}' before initialization")))
            }
            Some(value) => Ok(value),
            None => Err(self.reference_error(format!("{name} is not defined"))),
        }
    }

    pub(super) fn set_global(
        &mut self,
        name: &str,
        value: Value,
        strict: bool,
    ) -> Result<(), ScriptError> {
        let is_lex = {
            let global = self.global.borrow();
            !global.lexicals.is_empty() && global.lexicals.contains(name)
        };
        if is_lex {
            let key = global_lexical_key(name);
            let existing = self.global.borrow().values.get(&key).cloned();
            return match existing {
                Some(Value::Uninitialized) | None => {
                    Err(self
                        .reference_error(format!("Cannot access '{name}' before initialization")))
                }
                Some(Value::ConstBinding(_)) => {
                    Err(self.type_error(format!("Assignment to constant variable '{name}'")))
                }
                Some(Value::Binding(cell)) => {
                    *cell.borrow_mut() = value;
                    Ok(())
                }
                Some(_) => {
                    self.global.borrow_mut().values.insert(key, value);
                    Ok(())
                }
            };
        }
        self.set_global_property(name, value, strict, false)
    }

    fn set_global_property(
        &mut self,
        name: &str,
        value: Value,
        strict: bool,
        allow_create: bool,
    ) -> Result<(), ScriptError> {
        if let Some(global_obj) = self.active_global_object() {
            let target = Value::Object(global_obj);
            if strict && !allow_create && !self.has_property(&target, name)? {
                return Err(self.reference_error(format!("{name} is not defined")));
            }
            return self.set_property(&target, name, value, strict);
        }
        let in_window = self.worker_sender.is_none();
        if name == "location" && in_window {
            return self.request_location_navigation(value.string_value(), false);
        }
        if self.is_worker_handler(name) {
            return self.assign_member(Value::Window, name, value);
        }
        // an event handler holds a callable object or nothing
        let value = if in_window
            && let Some(event) = name.strip_prefix("on")
            && super::interfaces::is_window_handler(name)
        {
            self.window_handler_set(event, &value);
            if is_primitive(&value) {
                Value::Null
            } else {
                value
            }
        } else {
            value
        };
        let accessor = self.global.borrow().accessors.get(name).cloned();
        if let Some(property) = accessor {
            return match property.slot {
                Slot::Accessor(accessors) if accessors.set.is_some() => self
                    .call_function(
                        accessors.set.expect("a setter was just seen"),
                        Value::Window,
                        vec![value],
                    )
                    .map(drop),
                Slot::Data(_) if property.writable => {
                    self.global.overwrite_property(name, value);
                    Ok(())
                }
                Slot::Data(_) if strict => Err(self.type_error(format!(
                    "Cannot assign to read only property '{name}' of object '#<Window>'"
                ))),
                _ if strict => Err(self.type_error(format!(
                    "Cannot set property {name} of #<Window> which has only a getter"
                ))),
                _ => Ok(()),
            };
        }
        let (read_only, global) = match in_window {
            true => (super::realm::is_read_only_window_member(name), "Window"),
            false => (
                super::workers::is_read_only_member(name),
                "WorkerGlobalScope",
            ),
        };
        if read_only {
            return match strict {
                true => Err(self.type_error(format!(
                    "Cannot set property {name} of #<{global}> which has only a getter"
                ))),
                false => Ok(()),
            };
        }
        let value = match value {
            text @ Value::String(_) => text,
            other if in_window && super::realm::is_window_text(name) => {
                Value::String(self.coerce_js_str(other)?)
            }
            other => other,
        };
        let existing = self.global.borrow().values.get(name).cloned();
        match existing {
            Some(Value::Uninitialized) => {
                Err(self.reference_error(format!("Cannot access '{name}' before initialization")))
            }
            Some(Value::Binding(cell)) => {
                *cell.borrow_mut() = value;
                Ok(())
            }
            Some(Value::ConstBinding(_)) => {
                Err(self.type_error(format!("Assignment to constant variable '{name}'")))
            }
            Some(_) => {
                self.global.overwrite_property(name, value);
                Ok(())
            }
            // the window keeps its name when the page in it goes
            None if name == "name" && self.worker_sender.is_none() => {
                let name = self.coerce_string(value)?;
                self.link.rename(name);
                Ok(())
            }
            None if strict && !allow_create && self.member(Value::Window, name).is_err() => {
                Err(self.reference_error(format!("{name} is not defined")))
            }
            None => {
                if !self.global.borrow().extensible {
                    if strict {
                        return Err(self.type_error(format!(
                            "Cannot add property {name}, object is not extensible"
                        )));
                    }
                    return Ok(());
                }
                self.global
                    .borrow_mut()
                    .values
                    .insert(name.to_string(), value);
                Ok(())
            }
        }
    }

    // ---- iteration ----

    pub(super) fn iterator_result(&self, value: Value, done: bool) -> Value {
        let object = self.new_plain_object();
        {
            let mut object = object.borrow_mut();
            object.insert("value".to_string(), value);
            object.insert("done".to_string(), Value::Bool(done));
        }
        Value::Object(object)
    }

    pub(super) fn get_iterator(&mut self, value: Value) -> Result<Value, ScriptError> {
        let state = self.iterator_state(value)?;
        Ok(Value::VmIterator(Rc::new(RefCell::new(state))))
    }

    fn iterator_state(&mut self, value: Value) -> Result<VmIterator, ScriptError> {
        // taken first, so an iteration the lookup itself runs reports in its own words
        let callsite = self.iterable_callsite.take();
        let plain = self.iterates_plainly(&value)?;
        match &value {
            Value::Array(array) if plain => Ok(VmIterator::Array {
                array: array.clone(),
                index: 0,
            }),
            Value::Array(_)
            | Value::Object(_)
            | Value::TypedArray(_)
            | Value::Bool(_)
            | Value::Number(_)
            | Value::Symbol(_)
            | Value::BigInt(_) => {
                let method = self.get_property(&value, symbol_key!(iterator))?;
                if !is_callable(&method) {
                    return Err(self.not_iterable(callsite, &value));
                }
                let iterator = self.call_function(method, value.clone(), Vec::new())?;
                if is_primitive(&iterator) {
                    return Err(
                        self.type_error("Result of the Symbol.iterator method is not an object")
                    );
                }
                let next = self.get_property(&iterator, "next")?;
                Ok(VmIterator::Object { iterator, next })
            }
            Value::Undefined | Value::Null => Err(self.not_iterable(callsite, &value)),
            Value::ClassList(handle) => Ok(VmIterator::List {
                values: self.token_list_values(handle, "class"),
                index: 0,
            }),
            Value::TokenList(list) => Ok(VmIterator::List {
                values: self.token_list_values(&list.0, list.1.attr_name()),
                index: 0,
            }),
            Value::Style(handle) => Ok(VmIterator::List {
                values: self.style_names(handle),
                index: 0,
            }),
            Value::NodeList(list) => Ok(VmIterator::Nodes {
                list: list.clone(),
                index: 0,
            }),
            other => match host_iterable_values(other) {
                Some(values) => Ok(VmIterator::List { values, index: 0 }),
                None => Err(self.not_iterable(callsite, other)),
            },
        }
    }

    // v8's wording: the source where the call printer found it, otherwise the value's type
    fn not_iterable(&mut self, callsite: Option<Callsite>, value: &Value) -> ScriptError {
        let nullish = matches!(value, Value::Undefined | Value::Null);
        self.type_error(match callsite {
            Some(Callsite::Source(message)) => message.to_string(),
            Some(Callsite::Argument(site)) if nullish => {
                format!("{site} is not iterable (cannot read property null)")
            }
            Some(Callsite::Argument(_)) => {
                "Spread syntax requires ...iterable[Symbol.iterator] to be a function".to_string()
            }
            None => {
                let shown = match value {
                    Value::Null => " null".to_string(),
                    Value::Bool(value) => format!(" {value}"),
                    Value::Number(value) => format!(" {}", number_to_string(*value)),
                    _ => String::new(),
                };
                format!(
                    "{}{shown} is not iterable (cannot read property Symbol(Symbol.iterator))",
                    self.type_of(value)
                )
            }
        })
    }

    pub(super) fn get_async_iterator(&mut self, value: Value) -> Result<Value, ScriptError> {
        if !matches!(value, Value::Undefined | Value::Null) {
            let method = self.get_property(&value, symbol_key!(asyncIterator))?;
            if !matches!(method, Value::Undefined | Value::Null) {
                if !is_callable(&method) {
                    return Err(self.type_error("Symbol.asyncIterator is not a function"));
                }
                let iterator = self.call_function(method, value.clone(), Vec::new())?;
                if is_primitive(&iterator) {
                    return Err(self
                        .type_error("Result of the Symbol.asyncIterator method is not an object"));
                }
                let next = self.get_property(&iterator, "next")?;
                return Ok(Value::VmIterator(Rc::new(RefCell::new(
                    VmIterator::Object { iterator, next },
                ))));
            }
        }
        let state = self.iterator_state(value)?;
        Ok(Value::VmIterator(Rc::new(RefCell::new(
            VmIterator::AsyncFromSync(Box::new(state)),
        ))))
    }

    pub(super) fn iterator_step(&mut self, iterator: &Value) -> Result<Option<Value>, ScriptError> {
        let Value::VmIterator(state) = iterator else {
            return Err(self.type_error("value is not an iterator"));
        };
        step_state(self, state)
    }

    pub(super) fn close_iterator_object(&mut self, iterator: &Value) -> Result<(), ScriptError> {
        let method = self.get_property(iterator, "return")?;
        if matches!(method, Value::Undefined | Value::Null) {
            return Ok(());
        }
        let result = self.call_function(method, iterator.clone(), Vec::new())?;
        if is_primitive(&result) {
            return Err(self.type_error("iterator result is not an object"));
        }
        Ok(())
    }

    pub(super) fn iterator_close(&mut self, iterator: &Value) -> Result<(), ScriptError> {
        let Value::VmIterator(state) = iterator else {
            return Ok(());
        };
        let previous = std::mem::replace(&mut *state.borrow_mut(), VmIterator::Done);
        let target = match previous {
            VmIterator::Object { iterator, .. } => iterator,
            VmIterator::AsyncFromSync(inner) => match *inner {
                VmIterator::Object { iterator, .. } => iterator,
                _ => return Ok(()),
            },
            _ => return Ok(()),
        };
        let method = self.get_property(&target, "return")?;
        if matches!(method, Value::Undefined | Value::Null) {
            return Ok(());
        }
        let result = self.call_function(method, target, Vec::new())?;
        if is_primitive(&result) {
            return Err(self.type_error("iterator result is not an object"));
        }
        Ok(())
    }

    // the next result of a for-await loop, which the loop then awaits
    pub(super) fn async_iterator_next(&mut self, iterator: &Value) -> Result<Value, ScriptError> {
        let Value::VmIterator(state) = iterator else {
            return Err(self.type_error("value is not an async iterator"));
        };
        let object = match &*state.borrow() {
            VmIterator::Object { iterator, next } => Some((iterator.clone(), next.clone())),
            _ => None,
        };
        if let Some((iterator, next)) = object {
            return self.call_function(next, iterator, Vec::new());
        }
        let stepped = {
            let mut borrowed = state.borrow_mut();
            match &mut *borrowed {
                VmIterator::AsyncFromSync(inner) => {
                    let inner = std::mem::replace(&mut **inner, VmIterator::Done);
                    drop(borrowed);
                    let holder = Rc::new(RefCell::new(inner));
                    let result = step_state(self, &holder);
                    let inner = std::mem::replace(&mut *holder.borrow_mut(), VmIterator::Done);
                    if let VmIterator::AsyncFromSync(slot) = &mut *state.borrow_mut() {
                        **slot = inner;
                    }
                    result?
                }
                _ => None,
            }
        };
        let (done, value) = match stepped {
            Some(value) => (false, value),
            None => (true, Value::Undefined),
        };
        let value_wrapper = match self.promise_resolve_intrinsic(value) {
            Ok(Value::Promise(promise)) => promise,
            Ok(other) => self.fulfilled_promise(other),
            Err(error) => {
                let reason = self.take_thrown(error);
                if !done {
                    let saved = self.pending_exception.take();
                    if self.iterator_close(iterator).is_err() {
                        self.pending_exception = None;
                    }
                    self.pending_exception = saved;
                }
                return Ok(Value::Promise(self.rejected_promise_value(reason)));
            }
        };
        let wrap = Value::builtin(Builtin::native(Native::IterResultWrap(done)));
        self.promise_then(value_wrapper, Some(&wrap), None)
    }

    // one step of a synchronous yield*, forwarding next, throw or return to the inner iterator
    pub(super) fn delegate_resume(
        &mut self,
        iterator: &Value,
        mode: ResumeMode,
        sent: Value,
    ) -> Result<DelegateResult, ScriptError> {
        let Value::VmIterator(state) = iterator else {
            return Err(self.type_error("yield* needs an iterator"));
        };
        let object = match &*state.borrow() {
            VmIterator::Object { iterator, next } => Some((iterator.clone(), next.clone())),
            _ => None,
        };
        let Some((target, next)) = object else {
            return match mode {
                ResumeMode::Next => Ok(match step_state(self, state)? {
                    Some(value) => DelegateResult::Yielded(value),
                    None => DelegateResult::Done(Value::Undefined),
                }),
                ResumeMode::Return => Ok(DelegateResult::Returned(sent)),
                ResumeMode::Throw => {
                    *state.borrow_mut() = VmIterator::Done;
                    Err(self.type_error("The iterator does not provide a 'throw' method"))
                }
            };
        };
        let result = match mode {
            ResumeMode::Next => self.call_function(next, target, vec![sent])?,
            ResumeMode::Throw => {
                let method = self.get_property(&target, "throw")?;
                if matches!(method, Value::Undefined | Value::Null) {
                    self.iterator_close(iterator)?;
                    return Err(self.type_error("The iterator does not provide a 'throw' method"));
                }
                self.call_function(method, target, vec![sent])?
            }
            ResumeMode::Return => {
                let method = self.get_property(&target, "return")?;
                if matches!(method, Value::Undefined | Value::Null) {
                    return Ok(DelegateResult::Returned(sent));
                }
                self.call_function(method, target, vec![sent])?
            }
        };
        if is_primitive(&result) {
            return Err(self.type_error("iterator result is not an object"));
        }
        let done = is_truthy(&self.get_property(&result, "done")?);
        if !done {
            return Ok(DelegateResult::YieldRaw(result));
        }
        let value = self.get_property(&result, "value")?;
        Ok(match mode {
            ResumeMode::Return => DelegateResult::Returned(value),
            _ => DelegateResult::Done(value),
        })
    }

    fn wrap_iter_result_promise(&mut self, value: Value, done: bool) -> Result<Value, ScriptError> {
        let promise = self.promise_resolve(value)?;
        let wrap = Value::builtin(Builtin::native(Native::IterResultWrap(done)));
        self.promise_then(promise, Some(&wrap), None)
    }

    fn async_from_sync_continuation(&mut self, result: Value) -> Result<Value, ScriptError> {
        if is_primitive(&result) {
            return Err(self.type_error("iterator result is not an object"));
        }
        let done = is_truthy(&self.get_property(&result, "done")?);
        let value = self.get_property(&result, "value")?;
        self.wrap_iter_result_promise(value, done)
    }

    // the async form of a yield* step: calls the method and leaves its promise to be awaited
    pub(super) fn delegate_call(
        &mut self,
        iterator: &Value,
        mode: ResumeMode,
        sent: Value,
    ) -> Result<Value, ScriptError> {
        let Value::VmIterator(state) = iterator else {
            return Err(self.type_error("yield* needs an async iterator"));
        };
        let (object, from_sync) = match &*state.borrow() {
            VmIterator::Object { iterator, next } => {
                (Some((iterator.clone(), next.clone())), false)
            }
            VmIterator::AsyncFromSync(inner) => match &**inner {
                VmIterator::Object { iterator, next } => {
                    (Some((iterator.clone(), next.clone())), true)
                }
                _ => (None, true),
            },
            _ => (None, false),
        };
        let Some((target, next)) = object else {
            return match mode {
                ResumeMode::Next => self.async_iterator_next(iterator),
                ResumeMode::Return => self.wrap_iter_result_promise(sent, true),
                ResumeMode::Throw => {
                    Err(self.type_error("The iterator does not provide a 'throw' method"))
                }
            };
        };
        let result = match mode {
            ResumeMode::Next => self.call_function(next, target, vec![sent])?,
            ResumeMode::Throw => {
                let method = self.get_property(&target, "throw")?;
                if matches!(method, Value::Undefined | Value::Null) {
                    self.iterator_close(iterator)?;
                    return Err(self.type_error("The iterator does not provide a 'throw' method"));
                }
                self.call_function(method, target, vec![sent])?
            }
            ResumeMode::Return => {
                let method = self.get_property(&target, "return")?;
                if matches!(method, Value::Undefined | Value::Null) {
                    return self.wrap_iter_result_promise(sent, true);
                }
                self.call_function(method, target, vec![sent])?
            }
        };
        if from_sync {
            self.async_from_sync_continuation(result)
        } else {
            Ok(result)
        }
    }

    // walks an iterable one value at a time; when the visitor fails, the iterator is closed
    // and the visitor's error wins, so a throwing return method cannot mask it
    pub(super) fn for_each_iterated(
        &mut self,
        iterable: Value,
        mut visit: impl FnMut(&mut Self, Value) -> Result<(), ScriptError>,
    ) -> Result<(), ScriptError> {
        let iterator = self.get_iterator(iterable)?;
        while let Some(item) = self.iterator_step(&iterator)? {
            if let Err(error) = visit(self, item) {
                let thrown = self.pending_exception.take();
                if self.iterator_close(&iterator).is_err() {
                    self.pending_exception = None;
                }
                self.pending_exception = thrown;
                return Err(error);
            }
        }
        Ok(())
    }

    // whether an array still iterates through the built-in values(), so its elements can be
    // read directly instead of through a replaced Symbol.iterator
    pub(super) fn iterates_plainly(&mut self, value: &Value) -> Result<bool, ScriptError> {
        let Value::Array(array) = value else {
            return Ok(false);
        };
        if !array.borrow().properties().is_empty() {
            return Ok(false);
        }
        let method = self.get_property(value, symbol_key!(iterator))?;
        if !matches!(&method, Value::Object(object) if matches!(object.borrow().class, ObjectClass::Native(ref native) if matches!(**native, Native::ArrayValues)))
        {
            return Ok(false);
        }
        let next = self
            .intrinsics
            .array_iterator_prototype
            .borrow()
            .property("next")
            .and_then(|p| p.value().cloned());
        Ok(matches!(
            &next,
            Some(Value::Object(object))
                if matches!(object.borrow().class, ObjectClass::Native(ref native) if matches!(**native, Native::ArrayIteratorNext))
        ))
    }

    pub(super) fn frozen_array(values: Vec<Value>) -> Value {
        let array = Self::new_array(values);
        if let Value::Array(array) = &array {
            array.borrow_mut().extra_mut().integrity = super::Integrity::Frozen;
        }
        array
    }

    pub(super) fn iterate_to_vec(&mut self, value: Value) -> Result<Vec<Value>, ScriptError> {
        match &value {
            Value::Array(array) if self.iterates_plainly(&value)? => {
                return Ok(array.borrow().iter().cloned().map(Value::filled).collect());
            }
            Value::Array(_) => {}
            Value::NodeList(list) => {
                return Ok(self
                    .list_nodes(list)
                    .iter()
                    .cloned()
                    .map(Value::Element)
                    .collect());
            }
            other if !matches!(other, Value::Object(_)) => {
                if let Some(values) = host_iterable_values(other) {
                    return Ok(values);
                }
            }
            _ => {}
        }
        let iterator = self.get_iterator(value)?;
        let mut values = Vec::new();
        while let Some(value) = self.iterator_step(&iterator)? {
            if values.len() == MAX_USER_ITERATOR_VALUES {
                return Err(
                    self.range_error("user-defined iterator exceeded the deterministic limit")
                );
            }
            values.push(value);
        }
        Ok(values)
    }
}

fn step_state(
    runtime: &mut ScriptRuntime,
    state: &Rc<RefCell<VmIterator>>,
) -> Result<Option<Value>, ScriptError> {
    let object = {
        let mut borrowed = state.borrow_mut();
        match &mut *borrowed {
            VmIterator::Array { array, index } => {
                let value = array.borrow().get(*index).cloned().map(Value::filled);
                return Ok(match value {
                    Some(value) => {
                        *index += 1;
                        Some(value)
                    }
                    None => {
                        *borrowed = VmIterator::Done;
                        None
                    }
                });
            }
            VmIterator::List { values, index } => {
                let value = values.get(*index).cloned();
                return Ok(match value {
                    Some(value) => {
                        *index += 1;
                        Some(value)
                    }
                    None => {
                        *borrowed = VmIterator::Done;
                        None
                    }
                });
            }
            VmIterator::Nodes { list, index } => {
                let node = runtime.list_nodes(list).get(*index).cloned();
                return Ok(match node {
                    Some(node) => {
                        *index += 1;
                        Some(Value::Element(node))
                    }
                    None => {
                        *borrowed = VmIterator::Done;
                        None
                    }
                });
            }
            VmIterator::Object { iterator, next } => (iterator.clone(), next.clone()),
            VmIterator::Keys { .. } | VmIterator::AsyncFromSync(_) | VmIterator::Done => {
                return Ok(None);
            }
        }
    };
    let (iterator, next) = object;
    // the object a map or set iterator would answer with is one that nobody sees
    if let (Value::Object(next), Value::Object(iterator)) = (&next, &iterator)
        && next.borrow().realm == runtime.active_realm
        && let ObjectClass::Native(native) = &next.borrow().class
        && matches!(
            **native,
            Native::Collection(super::collections::CollectionMethod::CursorNext)
        )
        && let ObjectClass::Cursor(cursor) = &iterator.borrow().class
    {
        let item = ScriptRuntime::cursor_step(cursor);
        if item.is_none() {
            *state.borrow_mut() = VmIterator::Done;
        }
        return Ok(item);
    }
    let result = match runtime.call_function(next, iterator, Vec::new()) {
        Ok(result) => result,
        Err(error) => {
            *state.borrow_mut() = VmIterator::Done;
            return Err(error);
        }
    };
    if is_primitive(&result) {
        *state.borrow_mut() = VmIterator::Done;
        return Err(runtime.type_error("iterator result is not an object"));
    }
    let done = match runtime.get_property(&result, "done") {
        Ok(value) => is_truthy(&value),
        Err(error) => {
            *state.borrow_mut() = VmIterator::Done;
            return Err(error);
        }
    };
    if done {
        *state.borrow_mut() = VmIterator::Done;
        return Ok(None);
    }
    match runtime.get_property(&result, "value") {
        Ok(value) => Ok(Some(value)),
        Err(error) => {
            *state.borrow_mut() = VmIterator::Done;
            Err(error)
        }
    }
}

// how many indices an object answers from its internal slot
pub(super) fn exotic_length(object: &JsObject) -> usize {
    match &object.class {
        ObjectClass::String(text) => super::strings::utf16_length(text),
        ObjectClass::RuleList(array) => array.borrow().values.len(),
        _ => 0,
    }
}

// own properties computed from an object's internal slot rather than stored
pub(super) fn exotic_own(object: &JsObject, key: &str) -> Option<Value> {
    match &object.class {
        ObjectClass::String(text) => {
            if key == "length" {
                return Some(Value::Number(text.utf16_len() as f64));
            }
            let index = array_index(key)?;
            super::strings::unit_at(text, index as usize)
        }
        ObjectClass::RuleList(array) => {
            let index = array_index(key)?;
            array.borrow().values.get(index as usize).cloned()
        }
        _ => None,
    }
}

fn receiver_label(value: &Value) -> String {
    match value {
        Value::Object(object) => match &object.borrow().class {
            ObjectClass::Function(closure) => format!("function '{}'", closure.code.name),
            _ => "object".to_string(),
        },
        Value::Array(_) => "array".to_string(),
        other => other.string_value(),
    }
}

pub(super) const GLOBAL_LEXICAL_PREFIX: &str = "\0lex:";

pub(super) fn global_lexical_key(name: &str) -> String {
    format!("{GLOBAL_LEXICAL_PREFIX}{name}")
}

#[inline(always)]
pub(super) fn is_truthy(value: &Value) -> bool {
    match value {
        Value::BigInt(number) => !number.is_zero(),
        other => other.truthy(),
    }
}

#[inline]
pub(super) fn strict_equals(left: &Value, right: &Value) -> bool {
    values_equal(left, right)
}

// SameValueZero: like === except NaN equals itself
pub(super) fn same_value_zero(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Number(left), Value::Number(right)) if left.is_nan() && right.is_nan() => true,
        _ => strict_equals(left, right),
    }
}

pub(super) fn same_value(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Number(left), Value::Number(right)) => {
            (left.is_nan() && right.is_nan())
                || (left == right && left.is_sign_negative() == right.is_sign_negative())
        }
        _ => strict_equals(left, right),
    }
}

fn power(base: f64, exponent: f64) -> f64 {
    if exponent.is_nan() || (base.abs() == 1.0 && exponent.is_infinite()) {
        return f64::NAN;
    }
    base.powf(exponent)
}

// the values a host collection yields when iterated
fn host_iterable_values(value: &Value) -> Option<Vec<Value>> {
    let pair = |first: Value, second: Value| {
        Value::Array(super::heap::alloc_array(vec![first, second].into()))
    };
    Some(match value {
        Value::Array(values) => values.borrow().iter().cloned().map(Value::filled).collect(),
        Value::String(string) => {
            if let Some(units) = string.surrogate_units() {
                let mut out = Vec::with_capacity(units.len());
                let mut i = 0usize;
                while i < units.len() {
                    let u = units[i];
                    if (0xd800..0xdc00).contains(&u)
                        && let Some(&low) = units.get(i + 1)
                        && (0xdc00..0xe000).contains(&low)
                    {
                        out.push(Value::String(JsStr::from_utf16(&[u, low])));
                        i += 2;
                    } else {
                        out.push(Value::String(JsStr::from_utf16(&[u])));
                        i += 1;
                    }
                }
                out
            } else {
                string
                    .chars()
                    .map(|character| Value::String(character.to_string().into()))
                    .collect()
            }
        }
        Value::TypedArray(array) => super::typed::elements(&array.borrow()),
        Value::Iterator(iterator) => {
            let mut iterator = iterator.borrow_mut();
            let values = iterator.values[iterator.index..].to_vec();
            iterator.index = iterator.values.len();
            values
        }
        Value::FormData(form_data) => form_data
            .borrow()
            .pairs
            .iter()
            .map(|(name, value)| {
                pair(
                    Value::String(name.clone().into()),
                    form_data_entry_value(value),
                )
            })
            .collect(),
        Value::FileList(files) => files.iter().cloned().map(Value::File).collect(),
        Value::Headers(headers) => headers
            .borrow()
            .iter_pairs()
            .into_iter()
            .map(|(name, value)| pair(Value::String(name.into()), Value::String(value.into())))
            .collect(),
        _ => return None,
    })
}

fn is_throw_type_error(value: &Value) -> bool {
    let Value::Object(object) = value else {
        return false;
    };
    matches!(
        &object.borrow().class,
        ObjectClass::Native(native) if matches!(native.as_ref(), super::realm::Native::ThrowTypeError)
    )
}

fn is_sloppy_normal_function(value: &Value) -> bool {
    let Value::Object(object) = value else {
        return false;
    };
    matches!(
        &object.borrow().class,
        ObjectClass::Function(closure)
            if !closure.code.strict
                && closure.code.kind == super::ast::FunctionKind::Normal
                && !closure.code.is_async
                && !closure.code.is_generator
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_format_like_number_to_string() {
        for (value, expected) in [
            (0.1 + 0.2, "0.30000000000000004"),
            (1e21, "1e+21"),
            (1e20, "100000000000000000000"),
            (123.456, "123.456"),
            (1e-7, "1e-7"),
            (0.000001, "0.000001"),
            (-0.0, "0"),
            (2.5e-10, "2.5e-10"),
            (f64::MAX, "1.7976931348623157e+308"),
            (5e-324, "5e-324"),
            (42.0, "42"),
            (-1.5, "-1.5"),
        ] {
            assert_eq!(number_to_string(value), expected);
        }
    }

    #[test]
    fn values_stay_small_enough_to_move_cheaply() {
        // the VM copies values on and off its stack constantly
        assert!(
            std::mem::size_of::<Value>() <= 32,
            "{}",
            std::mem::size_of::<Value>()
        );
    }

    #[test]
    fn strings_convert_to_numbers_like_the_spec() {
        assert_eq!(string_to_number("  12.5\n"), 12.5);
        assert_eq!(string_to_number(""), 0.0);
        assert_eq!(string_to_number("0x1F"), 31.0);
        assert_eq!(string_to_number("0b101"), 5.0);
        assert_eq!(string_to_number("-Infinity"), f64::NEG_INFINITY);
        assert_eq!(string_to_number(".5"), 0.5);
        assert!(string_to_number("inf").is_nan());
        assert!(string_to_number("12px").is_nan());
        assert!(string_to_number("-0x10").is_nan());
        assert_eq!(to_int32_number(4_294_967_295.0), -1);
        assert_eq!(to_uint32_number(-1.0), 4_294_967_295);
    }
}
