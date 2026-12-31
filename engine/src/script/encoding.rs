// TextEncoder and TextDecoder, with fatal mode, BOM handling and streaming decodes that carry
// incomplete sequences between calls

use super::object::{JsObject, ObjectClass, new_object};
use super::typed::{ElementKind, new_typed};
use super::*;
use crate::encoding::Decoder;

pub(super) struct DecoderState {
    encoding: Encoding,
    decoder: Decoder,
    fatal: bool,
    ignore_bom: bool,
    // the first bytes of a stream while they may still be a BOM
    held: Vec<u8>,
    // whether the start of the stream (where a BOM may appear) has been passed
    started: bool,
}

impl DecoderState {
    fn new(encoding: Encoding, fatal: bool, ignore_bom: bool) -> Self {
        Self {
            encoding,
            decoder: Decoder::new(encoding),
            fatal,
            ignore_bom,
            held: Vec::new(),
            started: false,
        }
    }

    fn decode(&mut self, input: Vec<u8>, stream: bool) -> Option<String> {
        let mut bytes = std::mem::take(&mut self.held);
        bytes.extend(input);
        // the byte order mark is consumed once, at the start of the stream
        if !self.started && !self.ignore_bom {
            let mark: &[u8] = match self.encoding {
                Encoding::Utf8 => &[0xef, 0xbb, 0xbf],
                Encoding::Utf16Le => &[0xff, 0xfe],
                Encoding::Utf16Be => &[0xfe, 0xff],
                _ => &[],
            };
            if stream && bytes.len() < mark.len() && mark.starts_with(&bytes) {
                self.held = bytes;
                return Some(String::new());
            }
            if bytes.starts_with(mark) {
                bytes.drain(..mark.len());
                self.started = true;
            }
        }
        self.started |= !bytes.is_empty();
        let decoded = self.decoder.decode(&bytes, !stream, self.fatal);
        if !stream || decoded.is_err() {
            *self = Self::new(self.encoding, self.fatal, self.ignore_bom);
        }
        decoded.ok()
    }
}

fn argument(arguments: &[Value], index: usize) -> Value {
    arguments.get(index).cloned().unwrap_or(Value::Undefined)
}

#[derive(Clone, Copy, Debug)]
pub(super) enum CodecMethod {
    EncoderConstructor,
    Encode,
    EncodeInto,
    EncoderEncoding,
    DecoderConstructor,
    Decode,
    DecoderEncoding,
    DecoderFatal,
    DecoderIgnoreBom,
}

impl ScriptRuntime {
    // the bytes of an ArrayBuffer or any view over one
    pub(super) fn buffer_source_bytes(&mut self, value: &Value) -> Result<Vec<u8>, ScriptError> {
        match value {
            Value::Undefined => Ok(Vec::new()),
            Value::Bytes(bytes) => Ok(bytes.borrow().to_vec()),
            Value::TypedArray(array) => {
                let array = array.borrow();
                let buffer = array.buffer.borrow();
                let bytes = buffer.slice(super::typed::byte_range(&array));
                Ok(bytes.unwrap_or_default().into_owned())
            }
            Value::Object(object) => match &object.borrow().class {
                ObjectClass::DataView(view) => {
                    let crate::script::object::DataViewRange {
                        buffer,
                        start,
                        end,
                        tracking,
                    } = &**view;
                    let buffer = buffer.borrow();
                    let range = super::typed::view_range(&buffer, *start, *end, *tracking, 1);
                    let bytes = range.and_then(|(start, end)| buffer.slice(start..end));
                    Ok(bytes.unwrap_or_default().into_owned())
                }
                _ => Err(runtime_error(
                    "The provided value is not of type '(ArrayBuffer or ArrayBufferView)'",
                )),
            }
            .map_err(|error| self.type_error(error.message)),
            _ => Err(self.type_error(
                "The provided value is not of type '(ArrayBuffer or ArrayBufferView)'",
            )),
        }
    }

    fn decoder_state(&mut self, this: &Value) -> Result<Rc<RefCell<DecoderState>>, ScriptError> {
        if let Value::Object(object) = this
            && let ObjectClass::TextDecoder(state) = &object.borrow().class
        {
            return Ok(state.clone());
        }
        Err(self.type_error("Illegal invocation"))
    }

    pub(super) fn call_codec(
        &mut self,
        method: CodecMethod,
        this: Value,
        arguments: Vec<Value>,
        new_target: Option<Value>,
    ) -> Result<Value, ScriptError> {
        use CodecMethod as M;
        let first = argument(&arguments, 0);
        match method {
            M::EncoderConstructor => {
                if new_target.is_none() {
                    return Err(self.type_error("Constructor TextEncoder requires 'new'"));
                }
                let prototype = self.intrinsics.text_encoder_prototype.clone();
                Ok(Value::Object(new_object(JsObject::with_prototype(
                    Some(prototype),
                    ObjectClass::Ordinary,
                ))))
            }
            M::EncoderEncoding => Ok(Value::String("utf-8".into())),
            M::Encode => {
                let text = match first {
                    Value::Undefined => String::new(),
                    other => self.coerce_string(other)?,
                };
                let bytes = text.into_bytes();
                let length = bytes.len();
                Ok(new_typed(
                    ElementKind::Uint8,
                    Rc::new(RefCell::new(bytes.into())),
                    0,
                    length,
                ))
            }
            M::EncodeInto => {
                let text = self.coerce_string(first)?;
                let Value::TypedArray(destination) = argument(&arguments, 1) else {
                    return Err(self.type_error("The destination must be a Uint8Array"));
                };
                let destination = destination.borrow();
                if destination.kind != ElementKind::Uint8 {
                    return Err(self.type_error("The destination must be a Uint8Array"));
                }
                let buffer = &destination.buffer;
                if self.is_immutable_buffer(buffer) {
                    return Err(self.type_error("The destination is immutable"));
                }
                if buffer.borrow().max.is_some() && !buffer.borrow().detached {
                    return Err(self.type_error("The destination must have a fixed-size buffer"));
                }
                let range = super::typed::byte_range(&destination);
                let written = text.floor_char_boundary(range.len());
                let prefix = &text[..written];
                let read = if prefix.is_ascii() {
                    written
                } else {
                    prefix.encode_utf16().count()
                };
                buffer.borrow_mut().write(range.start, prefix.as_bytes());
                Ok(self.object_from_entries(vec![
                    ("read".to_string(), Value::Number(read as f64)),
                    ("written".to_string(), Value::Number(written as f64)),
                ]))
            }
            M::DecoderConstructor => {
                if new_target.is_none() {
                    return Err(self.type_error("Constructor TextDecoder requires 'new'"));
                }
                let label = match first {
                    Value::Undefined => "utf-8".to_string(),
                    other => self.coerce_string(other)?,
                };
                let encoding = Encoding::for_label(&label);
                let Some(encoding) = encoding.filter(|&it| it != Encoding::Replacement) else {
                    return Err(self.range_error(format!(
                        "The encoding label provided ('{label}') is invalid."
                    )));
                };
                let options = argument(&arguments, 1);
                let (fatal, ignore_bom) = if super::operations::is_primitive(&options) {
                    (false, false)
                } else {
                    (
                        self.get_property(&options, "fatal")?.truthy(),
                        self.get_property(&options, "ignoreBOM")?.truthy(),
                    )
                };
                let prototype = self.intrinsics.text_decoder_prototype.clone();
                Ok(Value::Object(new_object(JsObject::with_prototype(
                    Some(prototype),
                    ObjectClass::TextDecoder(Rc::new(RefCell::new(DecoderState::new(
                        encoding, fatal, ignore_bom,
                    )))),
                ))))
            }
            M::DecoderEncoding => {
                let state = self.decoder_state(&this)?;
                let name = state.borrow().encoding.name().to_ascii_lowercase();
                Ok(Value::String(name.into()))
            }
            M::DecoderFatal => Ok(Value::Bool(self.decoder_state(&this)?.borrow().fatal)),
            M::DecoderIgnoreBom => Ok(Value::Bool(self.decoder_state(&this)?.borrow().ignore_bom)),
            M::Decode => {
                let state = self.decoder_state(&this)?;
                let options = argument(&arguments, 1);
                let stream = !super::operations::is_primitive(&options)
                    && self.get_property(&options, "stream")?.truthy();
                let input = self.buffer_source_bytes(&first)?;
                let decoded = state.borrow_mut().decode(input, stream);
                match decoded {
                    Some(text) => Ok(Value::String(text.into())),
                    None => Err(self.type_error("The encoded data was not valid.")),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_into_checks_the_view_after_converting_the_source() {
        let doc = crate::dom::Document::parse("<body></body>").unwrap();
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(doc)));
        runtime.execute(r#"
            const encoder = new TextEncoder();
            const text = 'A\u{1f310}\u00e9x';
            const expected = encoder.encode(text);
            for (const [size, units, bytes] of [[0,0,0],[4,1,1],[5,3,5],[6,3,5],[7,4,7],[8,5,8],[9,5,8]]) {
                const target = new Uint8Array(size + 2).fill(64);
                const result = encoder.encodeInto(text, target.subarray(1, size + 1));
                if (result.read !== units || result.written !== bytes) throw new Error('size ' + size);
                for (let i=0; i<target.length; i++) {
                    if (target[i] !== (i>0 && i<=bytes ? expected[i-1] : 64)) throw new Error('offset');
                }
            }
            const destination = new Uint8Array(8);
            const detached = encoder.encodeInto({
                toString() { structuredClone(destination.buffer, {transfer:[destination.buffer]}); return 'abc'; }
            }, destination);
            if (detached.read || detached.written) throw new Error('detached');
            for (const target of [new Int8Array(4), new Uint8ClampedArray(4),
                     new Uint16Array(4), new Float32Array(2),
                     new Uint8Array(new ArrayBuffer(4, {maxByteLength:8})),
                     new Uint8Array(new ArrayBuffer(4).transferToImmutable())]) {
                let called = false;
                try {
                    encoder.encodeInto({toString(){ called = true; return 'abc'; }}, target);
                    throw new Error('accepted ' + target.constructor.name);
                } catch (error) {
                    if (!called || error.name !== 'TypeError' || target[0] !== 0) throw error;
                }
            }
        "#).unwrap();
    }

    #[test]
    fn decoders_read_every_label_in_pieces() {
        let doc = crate::dom::Document::parse("<body></body>").unwrap();
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(doc)));
        runtime
            .execute(
                r#"
            const read = (label, bytes, options) =>
                new TextDecoder(label, options).decode(new Uint8Array(bytes));
            const expect = (got, wanted) => {
                if (got !== wanted) throw new Error(JSON.stringify([got, wanted]));
            };
            expect(new TextDecoder(" Shift-JIS ").encoding, "shift_jis");
            expect(new TextDecoder("latin1").encoding, "windows-1252");
            expect(read("sjis", [0x93, 0xfa, 0x96, 0x7b, 0xb1]), "日本ｱ");
            expect(read("cp1251", [0xc2, 0xca]), "ВК");
            expect(read("utf-8", [0x68, 0xff, 0x69]), "h�i");
            const pieces = new TextDecoder("gb18030");
            expect(pieces.decode(new Uint8Array([0x81]), { stream: true }), "");
            expect(pieces.decode(new Uint8Array([0x30, 0x81]), { stream: true }), "");
            expect(pieces.decode(new Uint8Array([0x30, 0x41]), { stream: true }), "A");
            expect(pieces.decode(new Uint8Array([0xc4])), "�");
            const marked = new TextDecoder();
            expect(marked.decode(new Uint8Array([0xef, 0xbb]), { stream: true }), "");
            expect(marked.decode(new Uint8Array([0xbf, 0x41]), { stream: true }), "A");
            expect(marked.decode(new Uint8Array([0xef, 0xbb, 0xbf])), "﻿");
            expect(read("utf-16", [0xff, 0xfe, 0x41, 0]), "A");
            expect(read("utf-16", [0xff, 0xfe, 0x41, 0], { ignoreBOM: true }), "﻿A");
            for (const wrong of [
                () => read("euc-kr", [0xb0], { fatal: true }),
                () => new TextDecoder("iso-2022-kr"),
                () => new TextDecoder("nonsense"),
            ]) {
                let failed = false;
                try { wrong(); } catch { failed = true; }
                expect(failed, true);
            }
        "#,
            )
            .unwrap();
    }
}
