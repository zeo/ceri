// what a page hands fetch, Request, Response and Headers, read the way the idl of each reads it:
// members through getters and prototypes, names and texts through the page's own toString. what
// comes out holds only strings, bytes and the engine's own objects

use super::object::{JsObject, ObjectClass, new_object};
use super::operations::is_primitive;
use super::*;

const REQUEST_TEXTS: [&str; 9] = [
    "method",
    "referrer",
    "referrerPolicy",
    "mode",
    "credentials",
    "cache",
    "redirect",
    "integrity",
    "priority",
];

fn pair(name: String, value: String) -> Value {
    ScriptRuntime::new_array(vec![
        Value::String(name.into()),
        Value::String(value.into()),
    ])
}

impl ScriptRuntime {
    fn init_members(
        &mut self,
        init: &Value,
        names: &[&'static str],
    ) -> Result<Vec<(&'static str, Value)>, ScriptError> {
        let mut members = Vec::new();
        for &name in names {
            let value = self.get_property(init, name)?.resolve();
            if !matches!(value, Value::Undefined) {
                members.push((name, value));
            }
        }
        Ok(members)
    }

    // the init of a request, as an object of plain values
    pub(super) fn request_init(
        &mut self,
        init: Option<&Value>,
        failed: &str,
    ) -> Result<Value, ScriptError> {
        let init = init.map_or(Value::Undefined, Value::resolve);
        if matches!(init, Value::Undefined | Value::Null) {
            return Ok(Value::Undefined);
        }
        if is_primitive(&init) {
            return Err(self.type_error(format!(
                "{failed}: The provided value is not of type 'RequestInit'."
            )));
        }
        let mut held = JsObject::default();
        for (name, value) in self.init_members(&init, &REQUEST_TEXTS)? {
            let text = Value::String(self.coerce_string(value)?.into());
            held.insert(name.to_string(), text);
        }
        for (name, value) in self.init_members(&init, &["headers", "keepalive", "duplex"])? {
            let value = match name {
                "headers" => self.headers_init(value, failed)?,
                _ => value,
            };
            held.insert(name.to_string(), value);
        }
        // a request standing in for its init lends its body as it is
        let body = match &init {
            Value::Request(request) => {
                let bytes = request_body_snapshot(&request.body)?;
                let holds = !bytes.is_empty() || !matches!(request.method.as_str(), "GET" | "HEAD");
                holds.then(|| Value::Bytes(Rc::new(RefCell::new(bytes.into()))))
            }
            _ => match self.get_property(&init, "body")?.resolve() {
                Value::Undefined => None,
                body => Some(self.body_init(body)?),
            },
        };
        if let Some(body) = body {
            held.insert("body".to_string(), body);
        }
        if let Some((_, signal)) = self.init_members(&init, &["signal"])?.pop() {
            if !matches!(signal, Value::AbortSignal(_) | Value::Null) {
                return Err(self.type_error(format!(
                    "{failed}: Failed to read the 'signal' property from 'RequestInit': Failed to convert value to 'AbortSignal'."
                )));
            }
            held.insert("signal".to_string(), signal);
        }
        Ok(Value::Object(new_object(held)))
    }

    pub(super) fn response_init(
        &mut self,
        init: &Value,
        failed: &str,
    ) -> Result<Value, ScriptError> {
        let init = init.resolve();
        if matches!(init, Value::Undefined | Value::Null) {
            return Ok(Value::Undefined);
        }
        if is_primitive(&init) {
            return Err(self.type_error(format!(
                "{failed}: The provided value is not of type 'ResponseInit'."
            )));
        }
        let mut held = JsObject::default();
        for (name, value) in self.init_members(&init, &["status", "statusText", "headers"])? {
            let value = match name {
                "status" => {
                    let status = self.coerce_uint32(value)? as u16;
                    if !(200..=599).contains(&status) {
                        return Err(self.range_error(format!(
                            "{failed}: The status provided ({status}) is outside the range [200, 599]."
                        )));
                    }
                    Value::Number(f64::from(status))
                }
                "statusText" => {
                    let text = self.coerce_string(value)?;
                    if text.chars().any(|c| c as u32 > 0xff) {
                        return Err(self.type_error(format!(
                            "{failed}: Failed to read the 'statusText' property from 'ResponseInit': String contains non ISO-8859-1 code point."
                        )));
                    }
                    Value::String(text.into())
                }
                _ => self.headers_init(value, failed)?,
            };
            held.insert(name.to_string(), value);
        }
        Ok(Value::Object(new_object(held)))
    }

    // names and values from another Headers, a sequence of pairs or the members of an object
    pub(super) fn headers_init(&mut self, init: Value, failed: &str) -> Result<Value, ScriptError> {
        let init = init.resolve();
        if matches!(init, Value::Headers(_)) {
            return Ok(init);
        }
        if is_primitive(&init) {
            return Err(self.type_error(format!(
                "{failed}: The provided value is not of type '(record<ByteString, ByteString> or sequence<sequence<ByteString>>)'."
            )));
        }
        let mut pairs = Vec::new();
        if no_value(&self.get_property(&init, symbol_key!(iterator))?.resolve()) {
            for (name, value) in self.enumerable_own_properties(&init, true, false)? {
                let value = self.coerce_string(value)?;
                pairs.push(pair(name, value));
            }
            return Ok(Self::new_array(pairs));
        }
        for entry in self.iterate_to_vec(init)? {
            if is_primitive(&entry) {
                return Err(self.type_error(format!(
                    "{failed}: The provided value cannot be converted to a sequence."
                )));
            }
            let Ok([name, value]) = <[Value; 2]>::try_from(self.iterate_to_vec(entry)?) else {
                return Err(self.type_error(format!("{failed}: Invalid value")));
            };
            let name = self.coerce_string(name)?;
            let value = self.coerce_string(value)?;
            pairs.push(pair(name, value));
        }
        Ok(Self::new_array(pairs))
    }

    // a body as the engine holds one: what is none of the kinds with bytes of their own is sent
    // as its text
    pub(super) fn body_init(&mut self, body: Value) -> Result<Value, ScriptError> {
        let body = body.resolve();
        Ok(match &body {
            Value::Undefined
            | Value::Null
            | Value::String(_)
            | Value::Bytes(_)
            | Value::TypedArray(_)
            | Value::Blob(_)
            | Value::File(_)
            | Value::FormData(_) => body,
            Value::Object(object) => {
                if matches!(object.borrow().class, ObjectClass::DataView(_)) {
                    let bytes = self.buffer_source_bytes(&body)?;
                    return Ok(Value::Bytes(Rc::new(RefCell::new(bytes.into()))));
                }
                let kept = matches!(
                    object.borrow().class,
                    ObjectClass::Stream(_) | ObjectClass::UrlSearchParams(_)
                );
                match kept {
                    true => body.clone(),
                    false => Value::String(self.coerce_js_str(body.clone())?),
                }
            }
            _ => Value::String(self.coerce_js_str(body)?),
        })
    }

    // the address a page gives a request, a Request aside
    pub(super) fn request_input(&mut self, input: Option<&Value>) -> Result<Value, ScriptError> {
        Ok(match input.map_or(Value::Undefined, Value::resolve) {
            request @ (Value::Request(_) | Value::String(_)) => request,
            other => Value::String(self.coerce_js_str(other)?),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn says(source: &str) -> String {
        let document = crate::dom::Document::parse("<body></body>").unwrap();
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
        runtime.set_location(AppUrl::parse_web("https://site.test/dir/page").unwrap());
        runtime
            .eval_script_value(&format!(
                "const fails = (run) => {{ try {{ return run() }} catch (e) {{ return e.name }} }}; [{source}].map(String).join('|')"
            ))
            .unwrap()
            .string_value()
    }

    #[test]
    fn requests_read_their_init_through_getters_prototypes_and_conversions() {
        assert_eq!(
            says(
                r#"
                new Request("/x", Object.create({ method: "POST" })).method,
                new Request("/x", { get method() { return "PUT" } }).method,
                new Request("/x", { method: new String("put") }).method,
                new Request("/x", new Request("/y", { method: "POST", body: "q" })).method,
                new Request({ toString: () => "http://q/" }).url,
                new Request("/x", { method: "POST", body: 5 }).headers.get("content-type"),
                new Request("/x", { method: "POST", body: new DataView(new ArrayBuffer(2)) }).headers.get("content-type"),
                new Request("/x", { headers: new Map([["a", "b"]]) }).headers.get("a"),
                fails(() => new Request("/x", { signal: {} })), fails(() => new Request("/x", 5)),
                new Request("/x").signal.aborted, new Request("/x").body,
                new Request("/x", { method: "POST", body: "" }).body
                "#
            ),
            "POST|PUT|PUT|POST|http://q/|text/plain;charset=UTF-8|null|b|TypeError|TypeError|false|\
             null|[object ReadableStream]"
        );
    }

    #[test]
    fn responses_and_headers_convert_what_they_are_given() {
        assert_eq!(
            says(
                r#"
                new Response(5).headers.get("content-type"),
                new Response("a", Object.create({ status: 201 })).status,
                new Response("a", { status: "202" }).status,
                fails(() => new Response("a", { status: 99 })),
                fails(() => new Response("a", { statusText: "\u4e2d" })),
                fails(() => Response.redirect("/a", 200)),
                new Headers([new Set(["a", "b"])]).get("a"),
                new Headers({ a: undefined }).get("a"),
                new Headers(Object.create({ a: 1 })).get("a"),
                fails(() => new Headers(null)), fails(() => new Headers([["a"]])),
                fails(() => new Headers().append("a"))
                "#
            ),
            "text/plain;charset=UTF-8|201|202|RangeError|TypeError|RangeError|b|undefined|null|\
             TypeError|TypeError|TypeError"
        );
    }
}
