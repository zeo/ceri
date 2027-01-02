// XMLHttpRequest over the same request path as fetch: the response is resolved when send()
// runs, and an asynchronous request reports it from a task, as the network would

use super::object::{JsObject, ObjectClass, ObjectHandle, Property, Slot, new_object};
use super::operations::plain_object;
use super::realm::{Builder, Native};
use super::*;
use crate::encoding::declared_encoding;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum XhrMember {
    Open,
    SetRequestHeader,
    Send,
    Abort,
    GetResponseHeader,
    GetAllResponseHeaders,
    OverrideMimeType,
    ReadyState,
    Status,
    StatusText,
    ResponseText,
    ResponseXml,
    Response,
    ResponseUrl,
    ResponseType,
    SetResponseType,
    Timeout,
    SetTimeout,
    WithCredentials,
    SetWithCredentials,
    Upload,
}

const METHODS: &[(&str, XhrMember, u32)] = &[
    ("open", XhrMember::Open, 2),
    ("setRequestHeader", XhrMember::SetRequestHeader, 2),
    ("send", XhrMember::Send, 0),
    ("abort", XhrMember::Abort, 0),
    ("getResponseHeader", XhrMember::GetResponseHeader, 1),
    ("getAllResponseHeaders", XhrMember::GetAllResponseHeaders, 0),
    ("overrideMimeType", XhrMember::OverrideMimeType, 1),
];

const ACCESSORS: &[(&str, XhrMember, Option<XhrMember>)] = &[
    ("readyState", XhrMember::ReadyState, None),
    ("status", XhrMember::Status, None),
    ("statusText", XhrMember::StatusText, None),
    ("responseText", XhrMember::ResponseText, None),
    ("response", XhrMember::Response, None),
    ("responseURL", XhrMember::ResponseUrl, None),
    ("responseXML", XhrMember::ResponseXml, None),
    (
        "responseType",
        XhrMember::ResponseType,
        Some(XhrMember::SetResponseType),
    ),
    ("timeout", XhrMember::Timeout, Some(XhrMember::SetTimeout)),
    (
        "withCredentials",
        XhrMember::WithCredentials,
        Some(XhrMember::SetWithCredentials),
    ),
    ("upload", XhrMember::Upload, None),
];

const STATES: &[(&str, f64)] = &[
    ("UNSENT", 0.0),
    ("OPENED", 1.0),
    ("HEADERS_RECEIVED", 2.0),
    ("LOADING", 3.0),
    ("DONE", 4.0),
];

pub(super) struct XhrInterfaces {
    pub(super) request: ObjectHandle,
    upload: ObjectHandle,
}

pub(super) fn create(
    build: &Builder,
    event_target: &ObjectHandle,
    globals: &mut Vec<(&'static str, Value)>,
) -> XhrInterfaces {
    // the interface a request and its upload share, which pages test them against
    let shared = new_object(JsObject::with_prototype(
        Some(event_target.clone()),
        ObjectClass::Ordinary,
    ));
    shared.borrow_mut().define(
        symbol_key!(toStringTag).to_string(),
        Property::hidden(Value::String("XMLHttpRequestEventTarget".into())),
    );
    globals.push((
        "XMLHttpRequestEventTarget",
        Value::Object(build.constructor(
            Native::IllegalConstructor,
            "XMLHttpRequestEventTarget",
            0,
            &shared,
        )),
    ));
    let request = new_object(JsObject::with_prototype(
        Some(shared.clone()),
        ObjectClass::Ordinary,
    ));
    for &(name, member, length) in METHODS {
        let function = build.function(Native::Xhr(member), name, length);
        request.borrow_mut().define(
            name.to_string(),
            Property {
                enumerable: true,
                ..Property::data(Value::Object(function))
            },
        );
    }
    for &(name, getter, setter) in ACCESSORS {
        let get = Value::Object(build.function(Native::Xhr(getter), &format!("get {name}"), 0));
        let set = setter.map(|setter| {
            Value::Object(build.function(Native::Xhr(setter), &format!("set {name}"), 1))
        });
        request.borrow_mut().define(
            name.to_string(),
            Property {
                slot: Slot::accessor(Some(get), set),
                enumerable: true,
                writable: false,
                configurable: true,
            },
        );
    }
    request.borrow_mut().define(
        symbol_key!(toStringTag).to_string(),
        Property::hidden(Value::String("XMLHttpRequest".into())),
    );
    let constructor = build.constructor(Native::XhrConstructor, "XMLHttpRequest", 0, &request);
    for &(name, value) in STATES {
        for target in [&constructor, &request] {
            target.borrow_mut().define(
                name.to_string(),
                Property {
                    slot: Slot::Data(Value::Number(value)),
                    enumerable: true,
                    writable: false,
                    configurable: false,
                },
            );
        }
    }
    globals.push(("XMLHttpRequest", Value::Object(constructor)));
    let upload = new_object(JsObject::with_prototype(
        Some(shared),
        ObjectClass::Ordinary,
    ));
    upload.borrow_mut().define(
        symbol_key!(toStringTag).to_string(),
        Property::hidden(Value::String("XMLHttpRequestUpload".into())),
    );
    let constructor = build.constructor(
        Native::IllegalConstructor,
        "XMLHttpRequestUpload",
        0,
        &upload,
    );
    globals.push(("XMLHttpRequestUpload", Value::Object(constructor)));
    XhrInterfaces { request, upload }
}

// what a request answered with, captured when send() ran
struct XhrResponse {
    url: String,
    status: u16,
    status_text: String,
    mime_type: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
    held: super::heap::Held,
    // what the body became, once the page asked: a document or null, or the buffer or blob that
    // took its bytes
    object: Option<Value>,
}

// what has come of an answer since the page last heard of it
#[derive(Default)]
struct Arriving {
    head: Option<XhrResponse>,
    body: Vec<u8>,
    // whether all of it came
    end: Option<bool>,
    // when the page is told next, and when it last was
    due: Option<u64>,
    told: u64,
}

// how far apart a page hears of a body that keeps coming, in milliseconds
const PROGRESS_INTERVAL: u64 = 50;

#[derive(Default)]
pub(super) struct XhrState {
    method: String,
    url: String,
    asynchronous: bool,
    headers: Vec<(String, String)>,
    ready_state: u8,
    sending: bool,
    response_type: String,
    mime_override: Option<String>,
    timeout: f64,
    with_credentials: bool,
    upload: Option<ObjectHandle>,
    // the answer waiting for its task, whole or as it comes in, or what the page now sees
    pending: Option<Result<XhrResponse, ()>>,
    arriving: Arriving,
    response: Option<XhrResponse>,
    // when the request was sent, and how much of it the page has yet to hear that it arrived
    sent_at: u64,
    uploading: Option<u64>,
    // bumped by open() and abort(), so a stale delivery task does nothing
    generation: u64,
}

impl XhrState {
    pub(super) fn trace(&self, tracer: &mut super::heap::Tracer) {
        if let Some(upload) = &self.upload {
            tracer.mark_object(upload.clone());
        }
        if let Some(object) = self
            .response
            .as_ref()
            .and_then(|answer| answer.object.as_ref())
        {
            tracer.trace_value(object);
        }
    }
}

// the start of a text in utf-8 that ends with a whole character, while the rest is on its way
fn whole_characters(bytes: &[u8]) -> &[u8] {
    let tail = bytes.len().saturating_sub(3);
    let last = (tail..bytes.len())
        .rev()
        .find(|&at| bytes[at] & 0xc0 != 0x80);
    match last {
        Some(at) => {
            let wanted = match bytes[at] {
                0xc2..=0xdf => 2,
                0xe0..=0xef => 3,
                0xf0..=0xf4 => 4,
                _ => 1,
            };
            &bytes[..if at + wanted > bytes.len() {
                at
            } else {
                bytes.len()
            }]
        }
        None => bytes,
    }
}

fn is_xml_type(kind: &str) -> bool {
    let kind = kind.to_ascii_lowercase();
    matches!(kind.as_str(), "text/xml" | "application/xml") || kind.ends_with("+xml")
}

impl ScriptRuntime {
    pub(super) fn construct_xhr(&mut self, new_target: Value) -> Result<Value, ScriptError> {
        let prototype = match new_target {
            Value::Object(_) => self.prototype_from_constructor(&new_target)?,
            _ => self.intrinsics.xhr.request.clone(),
        };
        let object = self.new_event_target(prototype);
        let ObjectClass::EventTarget(id) = object.borrow().class else {
            unreachable!("new_event_target makes event targets")
        };
        self.xhr.insert(id, XhrState::default());
        Ok(Value::Object(object))
    }

    fn this_xhr(&mut self, this: &Value) -> Result<(u32, ObjectHandle), ScriptError> {
        if let Value::Object(object) = this
            && let ObjectClass::EventTarget(id) = object.borrow().class
            && self.xhr.contains_key(&id)
        {
            return Ok((id, object.clone()));
        }
        Err(self.type_error("Illegal invocation"))
    }

    fn xhr_failure(&mut self, name: &str, message: &str) -> ScriptError {
        self.throw_value(dom_exception(name, message))
    }

    // fires readystatechange or a progress event at the request, with how much is here and how
    // much there will be where that is known
    fn xhr_event(
        &mut self,
        id: u32,
        event_type: &str,
        progress: Option<(u64, Option<u64>)>,
    ) -> Result<(), ScriptError> {
        let interface = if progress.is_some() {
            "ProgressEvent"
        } else {
            "Event"
        };
        let event = self.new_event(interface, event_type.to_string(), false, false, false, true);
        if let Some((loaded, total)) = progress {
            event.set_field("loaded", Value::Number(loaded as f64));
            event.set_field("total", Value::Number(total.unwrap_or_default() as f64));
            event.set_field("lengthComputable", Value::Bool(total.is_some()));
        }
        self.dispatch(&event, events::ListenerTarget::Object(id))?;
        Ok(())
    }

    // tells the page's upload object how what was sent fared
    fn upload_events(
        &mut self,
        id: u32,
        kinds: &[&str],
        progress: (u64, Option<u64>),
    ) -> Result<(), ScriptError> {
        let upload = self.xhr.get(&id).and_then(|xhr| xhr.upload.clone());
        let Some(ObjectClass::EventTarget(target)) = upload.map(|it| it.borrow().class.clone())
        else {
            return Ok(());
        };
        for kind in kinds {
            self.xhr_event(target, kind, Some(progress))?;
        }
        Ok(())
    }

    fn upload_ends(&mut self, id: u32, kind: &str) -> Result<(), ScriptError> {
        let Some(size) = self.xhr.get_mut(&id).and_then(|xhr| xhr.uploading.take()) else {
            return Ok(());
        };
        match kind {
            "load" => self.upload_events(id, &["progress", "load", "loadend"], (size, Some(size))),
            kind => self.upload_events(id, &[kind, "loadend"], (0, None)),
        }
    }

    // whether a request is still the one it was, which a listener may have changed
    fn is_same_xhr(&self, id: u32, generation: u64) -> bool {
        (self.xhr.get(&id)).is_some_and(|xhr| xhr.generation == generation)
    }

    fn set_ready_state(&mut self, id: u32, state: u8) -> Result<(), ScriptError> {
        if let Some(xhr) = self.xhr.get_mut(&id) {
            xhr.ready_state = state;
        }
        self.xhr_event(id, "readystatechange", None)
    }

    // sends the request; the answer waits in the state until it is reported, and is none while
    // the request is still out
    fn perform_xhr(&mut self, id: u32, body: Value) -> Option<Result<XhrResponse, ()>> {
        let xhr = &self.xhr[&id];
        let asker = xhr
            .asynchronous
            .then_some(super::netfetch::Asker::Xhr(id, xhr.generation));
        let headers = plain_object(
            xhr.headers
                .iter()
                .map(|(name, value)| (name.clone(), Value::String(value.clone().into()))),
        );
        let mut init = vec![
            (
                "method".to_string(),
                Value::String(xhr.method.clone().into()),
            ),
            ("headers".to_string(), headers),
            (
                "credentials".to_string(),
                Value::String(
                    if xhr.with_credentials {
                        "include"
                    } else {
                        "same-origin"
                    }
                    .into(),
                ),
            ),
        ];
        if !matches!(body, Value::Undefined | Value::Null)
            && !matches!(xhr.method.as_str(), "GET" | "HEAD")
        {
            init.push(("body".to_string(), body));
        }
        let url = Value::String(xhr.url.clone().into());
        let promise = self.fetch_for(
            &[url, plain_object(init)],
            crate::csp::Directive::Connect,
            "XHR",
            None,
            asker,
        );
        let answer = match &promise.borrow().outcome {
            PromiseOutcome::Fulfilled(response) => Some(response.clone()),
            PromiseOutcome::Rejected(_) => None,
            PromiseOutcome::Pending => return None,
        };
        Some(Self::xhr_response(answer))
    }

    fn xhr_response(answer: Option<Value>) -> Result<XhrResponse, ()> {
        match answer {
            Some(Value::Response(response)) => Ok(Self::xhr_answer(&response)),
            _ => Err(()),
        }
    }

    fn xhr_answer(response: &ResponseData) -> XhrResponse {
        let body = response.body.borrow().bytes.clone();
        let mut headers = response.headers.borrow().values.clone();
        // packaged resources carry their type beside the headers rather than in them
        if !response.mime_type.is_empty()
            && !headers
                .keys()
                .any(|name| name.eq_ignore_ascii_case("content-type"))
        {
            headers.insert("content-type".to_string(), response.mime_type.clone());
        }
        XhrResponse {
            url: response.url.clone(),
            status: response.status,
            status_text: response.status_text.clone(),
            mime_type: response.mime_type.clone(),
            headers,
            held: super::heap::Held::new(body.len()),
            body,
            object: None,
        }
    }

    // reports a captured answer the way the network would: headers, body, then done
    fn finish_xhr(
        &mut self,
        id: u32,
        answer: Result<XhrResponse, ()>,
        asynchronous: bool,
    ) -> Result<(), ScriptError> {
        let Some(xhr) = self.xhr.get_mut(&id) else {
            return Ok(());
        };
        xhr.sending = false;
        let generation = xhr.generation;
        match answer {
            Ok(response) => {
                let length = response.body.len() as u64;
                let progress = Some((length, Some(length)));
                xhr.response = Some(response);
                if asynchronous {
                    self.upload_ends(id, "load")?;
                    for state in [2, 3] {
                        if self.is_same_xhr(id, generation) {
                            self.set_ready_state(id, state)?;
                        }
                    }
                    if self.is_same_xhr(id, generation) {
                        self.xhr_event(id, "progress", progress)?;
                    }
                }
                if self.is_same_xhr(id, generation) {
                    self.set_ready_state(id, 4)?;
                    self.last_events(id, generation, "load", progress)?;
                }
            }
            Err(()) if asynchronous => self.fail_xhr(id, "error")?,
            Err(()) => {
                xhr.response = None;
                xhr.ready_state = 4;
                self.check_interrupt()?;
                return Err(self.xhr_failure(
                    "NetworkError",
                    "Failed to execute 'send' on 'XMLHttpRequest'.",
                ));
            }
        }
        Ok(())
    }

    fn last_events(
        &mut self,
        id: u32,
        generation: u64,
        kind: &str,
        progress: Option<(u64, Option<u64>)>,
    ) -> Result<(), ScriptError> {
        for kind in [kind, "loadend"] {
            // a listener that sends the request again has the rest of the events to itself
            if self.is_same_xhr(id, generation) {
                self.xhr_event(id, kind, progress)?;
            }
        }
        Ok(())
    }

    // ends a request that gets no answer, for the reason its event is named after
    fn fail_xhr(&mut self, id: u32, kind: &str) -> Result<(), ScriptError> {
        let Some(xhr) = self.xhr.get_mut(&id) else {
            return Ok(());
        };
        xhr.sending = false;
        xhr.response = None;
        let generation = xhr.generation;
        self.set_ready_state(id, 4)?;
        if self.is_same_xhr(id, generation) {
            self.upload_ends(id, kind)?;
        }
        self.last_events(id, generation, kind, Some((0, None)))
    }

    // an answer that came while the page went on, reported from a task of its own
    pub(super) fn xhr_answered(&mut self, id: u32, generation: u64, answer: Option<Value>) {
        if let Some(xhr) = (self.xhr.get_mut(&id)).filter(|xhr| xhr.generation == generation) {
            xhr.pending = Some(Self::xhr_response(answer));
        }
        self.schedule_native_task(Native::XhrDeliver(id, generation));
    }

    // the head of an answer, with the body still to come
    pub(super) fn xhr_begins(&mut self, id: u32, generation: u64, response: ResponseHandle) {
        self.xhr_arrives(id, generation, |arriving| {
            arriving.head = Some(Self::xhr_answer(&response));
        });
    }

    pub(super) fn xhr_grows(&mut self, id: u32, generation: u64, bytes: Vec<u8>) {
        self.xhr_arrives(id, generation, |arriving| arriving.body.extend(bytes));
    }

    pub(super) fn xhr_ends(&mut self, id: u32, generation: u64, whole: bool) {
        self.xhr_arrives(id, generation, |arriving| arriving.end = Some(whole));
    }

    // notes what came and has a task tell the page, at once for the head and the end, and a
    // while after the last time for a body that keeps coming
    fn xhr_arrives(&mut self, id: u32, generation: u64, note: impl FnOnce(&mut Arriving)) {
        let now = self.clock;
        let Some(xhr) = (self.xhr.get_mut(&id)).filter(|xhr| xhr.generation == generation) else {
            return;
        };
        let arriving = &mut xhr.arriving;
        note(arriving);
        let due = match arriving.head.is_some() || arriving.end.is_some() {
            true => now,
            false => now.max(arriving.told + PROGRESS_INTERVAL),
        };
        if arriving.due.is_some_and(|told| told <= due) {
            return;
        }
        arriving.due = Some(due);
        let callback = Value::builtin(Builtin::native(Native::XhrDeliver(id, generation)));
        self.enqueue_task(due, callback, Vec::new(), TaskKind::Timeout, None);
    }

    // tells the page what has come of an answer since the last time
    fn tell_arrived(&mut self, id: u32, generation: u64) -> Result<(), ScriptError> {
        let now = self.clock;
        let xhr = self.xhr.get_mut(&id).expect("the caller has it");
        let Arriving {
            head, body, end, ..
        } = std::mem::replace(
            &mut xhr.arriving,
            Arriving {
                told: now,
                ..Arriving::default()
            },
        );
        if let Some(head) = head {
            xhr.response = Some(head);
            self.upload_ends(id, "load")?;
            if self.is_same_xhr(id, generation) {
                self.set_ready_state(id, 2)?;
            }
        }
        if !self.is_same_xhr(id, generation) {
            return Ok(());
        }
        let xhr = self.xhr.get_mut(&id).expect("checked by is_same_xhr");
        let Some(response) = &mut xhr.response else {
            return Ok(());
        };
        let grew = !body.is_empty();
        response.body.extend(body);
        response.held = super::heap::Held::new(response.body.len());
        let loaded = response.body.len() as u64;
        let total = (response.headers.iter())
            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
            .and_then(|(_, length)| length.trim().parse::<u64>().ok())
            .filter(|total| *total >= loaded);
        let progress = Some((loaded, total));
        if grew {
            // fired for every piece, though the state stays what it is
            self.set_ready_state(id, 3)?;
            if self.is_same_xhr(id, generation) {
                self.xhr_event(id, "progress", progress)?;
            }
        }
        if !self.is_same_xhr(id, generation) {
            return Ok(());
        }
        match end {
            None => Ok(()),
            Some(true) => {
                self.xhr.get_mut(&id).expect("checked above").sending = false;
                self.set_ready_state(id, 4)?;
                self.last_events(id, generation, "load", progress)
            }
            Some(false) => self.fail_xhr(id, "error"),
        }
    }

    // the task an asynchronous send() or a part of its answer queued
    pub(super) fn deliver_xhr(&mut self, id: u32, generation: u64) -> Result<Value, ScriptError> {
        let mut reported = Ok(());
        if let Some(xhr) = self.xhr.get_mut(&id)
            && xhr.generation == generation
        {
            if let Some(answer) = xhr.pending.take() {
                reported = self.finish_xhr(id, answer, true);
            } else if xhr.arriving.due.is_some_and(|due| due <= self.clock) {
                reported = self.tell_arrived(id, generation);
            }
        }
        self.release_xhr(id);
        reported.map(|()| Value::Undefined)
    }

    // the time the page gave a request has run out
    pub(super) fn time_out_xhr(&mut self, id: u32, generation: u64) -> Result<Value, ScriptError> {
        let over = self.xhr.get(&id).is_some_and(|xhr| {
            xhr.generation == generation
                && xhr.sending
                && xhr.timeout > 0.0
                && self.clock >= xhr.sent_at + xhr.timeout as u64
        });
        if over {
            self.forget_xhr_fetch(id);
            let failed = self.fail_xhr(id, "timeout");
            self.release_xhr(id);
            failed?;
        }
        Ok(Value::Undefined)
    }

    fn schedule_xhr_timeout(&mut self, id: u32) {
        let xhr = &self.xhr[&id];
        if xhr.sending && xhr.timeout > 0.0 {
            let due = xhr.sent_at.saturating_add(xhr.timeout as u64);
            let native = Native::XhrTimeout(id, xhr.generation);
            let callback = Value::builtin(Builtin::native(native));
            self.enqueue_task(due, callback, Vec::new(), TaskKind::Timeout, None);
        }
    }

    // once nothing is left to report only the page keeps a request alive, unless a listener sent
    // it again
    fn release_xhr(&mut self, id: u32) {
        if !self.xhr.get(&id).is_some_and(|xhr| xhr.sending) {
            self.held_targets.remove(&id);
        }
    }

    // the buffer or blob a finished response became, the same one each time it is asked for
    fn response_object(&mut self, id: u32, make: impl FnOnce(Vec<u8>, String) -> Value) -> Value {
        let xhr = self.xhr.get_mut(&id).expect("checked by this_xhr");
        let Some(response) = &mut xhr.response else {
            return Value::Null;
        };
        let object = response.object.get_or_insert_with(|| {
            response.held = super::heap::Held::default();
            let mime = xhr.mime_override.as_ref().unwrap_or(&response.mime_type);
            make(std::mem::take(&mut response.body), mime.clone())
        });
        object.clone()
    }

    fn response_text(&self, xhr: &XhrState) -> String {
        let Some(response) = &xhr.response else {
            return String::new();
        };
        let kind = xhr.mime_override.as_ref().unwrap_or(&response.mime_type);
        let kind = kind.split(';').next().unwrap_or_default().trim();
        let served = (xhr.mime_override.as_deref())
            .and_then(Encoding::of_type)
            .or_else(|| Encoding::of_type(response.headers.get("content-type")?));
        let says_itself = match xhr.response_type.as_str() {
            "" => is_xml_type(kind),
            "document" => is_xml_type(kind) || kind.eq_ignore_ascii_case("text/html"),
            _ => false,
        };
        let encoding = served
            .or_else(|| says_itself.then(|| declared_encoding(&response.body))?)
            .unwrap_or_default();
        let here = match xhr.ready_state {
            3 if encoding == Encoding::default() => whole_characters(&response.body),
            _ => &response.body,
        };
        encoding.decode(here).0
    }

    fn response_document(&mut self, id: u32) -> Value {
        let xhr = &self.xhr[&id];
        let Some(response) = xhr.response.as_ref().filter(|_| xhr.ready_state == 4) else {
            return Value::Null;
        };
        if let Some(document) = &response.object {
            return document.clone();
        }
        let kind = xhr.mime_override.as_ref().unwrap_or(&response.mime_type);
        let kind = kind.split(';').next().unwrap_or_default().trim();
        let kind = kind.to_ascii_lowercase();
        let html = kind == "text/html";
        let readable = if html {
            xhr.response_type == "document"
        } else {
            kind.is_empty() || is_xml_type(&kind)
        };
        let text = readable.then(|| self.response_text(xhr));
        let url = response.url.clone();
        let root = text.and_then(|text| {
            if html {
                return Some(self.document.borrow_mut().parse_inert_document(&text));
            }
            let mime = if kind.is_empty() { "text/xml" } else { &kind };
            let parsed = self.parse_xml(&text, mime).ok()?;
            (!parsed.malformed).then(|| self.hold_xml(parsed, Some(url)))
        });
        let document = root.map_or(Value::Null, |root| self.node_value(root));
        if let Some(response) = self.xhr.get_mut(&id).and_then(|xhr| xhr.response.as_mut()) {
            response.object = Some(document.clone());
        }
        document
    }

    pub(super) fn call_xhr(
        &mut self,
        member: XhrMember,
        this: Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        let (id, object) = self.this_xhr(&this)?;
        let first = arguments.first().cloned().unwrap_or(Value::Undefined);
        let state = |runtime: &Self| runtime.xhr[&id].ready_state;
        Ok(match member {
            XhrMember::Open => {
                if arguments.len() < 2 {
                    let failed = "Failed to execute 'open' on 'XMLHttpRequest'";
                    return Err(self.too_few_arguments(failed, 2, arguments.len()));
                }
                let method = self.coerce_string(first)?;
                let url =
                    self.coerce_string(arguments.get(1).cloned().unwrap_or(Value::Undefined))?;
                if method.is_empty() || !method.bytes().all(crate::navigation::is_http_token_byte) {
                    return Err(self.xhr_failure(
                        "SyntaxError",
                        &format!("Failed to execute 'open' on 'XMLHttpRequest': '{method}' is not a valid HTTP method."),
                    ));
                }
                let asynchronous = arguments.get(2).is_none_or(Value::truthy);
                let upper = method.to_ascii_uppercase();
                if matches!(upper.as_str(), "CONNECT" | "TRACE" | "TRACK") {
                    return Err(self.xhr_failure(
                        "SecurityError",
                        &format!("'{method}' HTTP method is unsupported."),
                    ));
                }
                let normalized = match upper.as_str() {
                    "DELETE" | "GET" | "HEAD" | "OPTIONS" | "POST" | "PUT" | "PATCH" => upper,
                    _ => method,
                };
                let xhr = self.xhr.get_mut(&id).expect("checked by this_xhr");
                xhr.method = normalized;
                xhr.url = url;
                xhr.asynchronous = asynchronous;
                xhr.headers.clear();
                xhr.sending = false;
                xhr.response = None;
                xhr.pending = None;
                xhr.arriving = Arriving::default();
                xhr.uploading = None;
                xhr.generation += 1;
                self.forget_xhr_fetch(id);
                if state(self) != 1 {
                    self.set_ready_state(id, 1)?;
                }
                Value::Undefined
            }
            XhrMember::SetRequestHeader => {
                let failed = "Failed to execute 'setRequestHeader' on 'XMLHttpRequest'";
                if arguments.len() < 2 {
                    return Err(self.too_few_arguments(failed, 2, arguments.len()));
                }
                let name = self.coerce_string(first)?;
                let value = self.coerce_string(arguments[1].clone())?;
                let xhr = &self.xhr[&id];
                if xhr.ready_state != 1 || xhr.sending {
                    return Err(
                        self.xhr_failure("InvalidStateError", "The object's state must be OPENED.")
                    );
                }
                if name.is_empty() || !name.bytes().all(crate::navigation::is_http_token_byte) {
                    return Err(self.xhr_failure(
                        "SyntaxError",
                        &format!("{failed}: '{name}' is not a valid HTTP header field name."),
                    ));
                }
                if value.contains(['\r', '\n', '\0']) {
                    return Err(self.xhr_failure(
                        "SyntaxError",
                        &format!("{failed}: '{value}' is not a valid HTTP header field value."),
                    ));
                }
                let xhr = self.xhr.get_mut(&id).expect("checked by this_xhr");
                let value = value.trim().to_string();
                match xhr
                    .headers
                    .iter_mut()
                    .find(|(existing, _)| existing.eq_ignore_ascii_case(&name))
                {
                    Some((_, existing)) => {
                        existing.push_str(", ");
                        existing.push_str(&value);
                    }
                    None => xhr.headers.push((name, value)),
                }
                Value::Undefined
            }
            XhrMember::Send => {
                let xhr = &self.xhr[&id];
                if xhr.ready_state != 1 || xhr.sending {
                    return Err(
                        self.xhr_failure("InvalidStateError", "The object's state must be OPENED.")
                    );
                }
                let asynchronous = xhr.asynchronous;
                let answer = self.perform_xhr(id, first);
                if asynchronous {
                    let xhr = self.xhr.get_mut(&id).expect("checked by this_xhr");
                    xhr.sending = true;
                    let answered = answer.is_some();
                    xhr.pending = answer;
                    xhr.arriving = Arriving::default();
                    xhr.sent_at = self.clock;
                    let generation = xhr.generation;
                    let size = self.xhr_upload_size(id, generation) as u64;
                    if size > 0 {
                        self.xhr
                            .get_mut(&id)
                            .expect("checked by this_xhr")
                            .uploading = Some(size);
                    }
                    // a request in flight keeps its object alive until it reports
                    self.held_targets.insert(id, object);
                    self.schedule_xhr_timeout(id);
                    self.xhr_event(id, "loadstart", Some((0, None)))?;
                    if size > 0 {
                        self.upload_events(id, &["loadstart"], (0, Some(size)))?;
                    }
                    if answered {
                        self.schedule_native_task(Native::XhrDeliver(id, generation));
                    }
                } else {
                    self.finish_xhr(id, answer.unwrap_or(Err(())), false)?;
                }
                Value::Undefined
            }
            XhrMember::Abort => {
                let current = state(self);
                let sending = self.xhr[&id].sending;
                let xhr = self.xhr.get_mut(&id).expect("checked by this_xhr");
                xhr.generation += 1;
                xhr.pending = None;
                xhr.arriving = Arriving::default();
                xhr.response = None;
                xhr.sending = false;
                self.forget_xhr_fetch(id);
                if (current == 1 && sending) || current == 2 || current == 3 {
                    self.fail_xhr(id, "abort")?;
                }
                if state(self) == 4 {
                    self.xhr
                        .get_mut(&id)
                        .expect("checked by this_xhr")
                        .ready_state = 0;
                }
                self.release_xhr(id);
                Value::Undefined
            }
            XhrMember::GetResponseHeader => {
                let name = self.coerce_string(first)?.to_ascii_lowercase();
                self.xhr[&id]
                    .response
                    .as_ref()
                    .and_then(|response| {
                        response
                            .headers
                            .iter()
                            .find(|(key, _)| key.eq_ignore_ascii_case(&name))
                    })
                    .map_or(Value::Null, |(_, value)| {
                        Value::String(value.clone().into())
                    })
            }
            XhrMember::GetAllResponseHeaders => {
                let text = self.xhr[&id]
                    .response
                    .as_ref()
                    .map(|response| {
                        response
                            .headers
                            .iter()
                            .map(|(name, value)| {
                                format!("{}: {value}\r\n", name.to_ascii_lowercase())
                            })
                            .collect::<String>()
                    })
                    .unwrap_or_default();
                Value::String(text.into())
            }
            XhrMember::OverrideMimeType => {
                let mime = self.coerce_string(first)?;
                self.xhr
                    .get_mut(&id)
                    .expect("checked by this_xhr")
                    .mime_override = Some(mime);
                Value::Undefined
            }
            XhrMember::ReadyState => Value::Number(f64::from(state(self))),
            XhrMember::Status => Value::Number(
                self.xhr[&id]
                    .response
                    .as_ref()
                    .filter(|_| state(self) >= 2)
                    .map_or(0.0, |response| f64::from(response.status)),
            ),
            XhrMember::StatusText => Value::String(
                self.xhr[&id]
                    .response
                    .as_ref()
                    .map(|response| response.status_text.clone())
                    .unwrap_or_default()
                    .into(),
            ),
            XhrMember::ResponseUrl => Value::String(
                self.xhr[&id]
                    .response
                    .as_ref()
                    .map(|response| response.url.clone())
                    .unwrap_or_default()
                    .into(),
            ),
            XhrMember::ResponseText => {
                let xhr = &self.xhr[&id];
                if !matches!(xhr.response_type.as_str(), "" | "text") {
                    return Err(self.xhr_failure(
                        "InvalidStateError",
                        "The value is only accessible if the object's 'responseType' is '' or 'text'.",
                    ));
                }
                Value::String(self.response_text(xhr).into())
            }
            XhrMember::Response => {
                let xhr = &self.xhr[&id];
                if state(self) != 4 && !matches!(xhr.response_type.as_str(), "" | "text") {
                    return Ok(Value::Null);
                }
                match xhr.response_type.as_str() {
                    "" | "text" => Value::String(self.response_text(xhr).into()),
                    "json" => {
                        let body = xhr.response.as_ref().map(|response| response.body.clone());
                        body.map_or(Value::Null, |body| {
                            self.parse_json(&utf8_text(body)).unwrap_or(Value::Null)
                        })
                    }
                    "arraybuffer" => self.response_object(id, |bytes, _| {
                        Value::Bytes(Rc::new(RefCell::new(bytes.into())))
                    }),
                    "blob" => self.response_object(id, |bytes, mime_type| {
                        Value::Blob(Rc::new(BlobData { bytes, mime_type }))
                    }),
                    _ => self.response_document(id),
                }
            }
            XhrMember::ResponseXml => {
                let kind = self.xhr[&id].response_type.clone();
                if !matches!(kind.as_str(), "" | "document") {
                    return Err(self.xhr_failure(
                        "InvalidStateError",
                        &format!(
                            "Failed to read the 'responseXML' property from 'XMLHttpRequest': The value is only accessible if the object's 'responseType' is '' or 'document' (was '{kind}')."
                        ),
                    ));
                }
                self.response_document(id)
            }
            XhrMember::ResponseType => Value::String(self.xhr[&id].response_type.clone().into()),
            XhrMember::SetResponseType => {
                let kind = self.coerce_string(first)?;
                // a worker has no documents, and goes on with the type it had
                let known = match kind.as_str() {
                    "document" => self.worker_sender.is_none(),
                    "" | "text" | "json" | "arraybuffer" | "blob" => true,
                    _ => false,
                };
                if !known {
                    return Ok(Value::Undefined);
                }
                if matches!(state(self), 3 | 4) {
                    return Err(self.xhr_failure(
                        "InvalidStateError",
                        "The response type cannot be set if the object's state is LOADING or DONE.",
                    ));
                }
                self.xhr
                    .get_mut(&id)
                    .expect("checked by this_xhr")
                    .response_type = kind;
                Value::Undefined
            }
            XhrMember::Timeout => Value::Number(self.xhr[&id].timeout),
            XhrMember::SetTimeout => {
                let timeout = self.coerce_number(first)?;
                self.xhr.get_mut(&id).expect("checked by this_xhr").timeout = if timeout.is_finite()
                {
                    timeout.max(0.0).trunc()
                } else {
                    0.0
                };
                self.schedule_xhr_timeout(id);
                Value::Undefined
            }
            XhrMember::WithCredentials => Value::Bool(self.xhr[&id].with_credentials),
            XhrMember::SetWithCredentials => {
                self.xhr
                    .get_mut(&id)
                    .expect("checked by this_xhr")
                    .with_credentials = first.truthy();
                Value::Undefined
            }
            XhrMember::Upload => {
                if let Some(upload) = &self.xhr[&id].upload {
                    return Ok(Value::Object(upload.clone()));
                }
                let upload = self.new_event_target(self.intrinsics.xhr.upload.clone());
                self.xhr.get_mut(&id).expect("checked by this_xhr").upload = Some(upload.clone());
                Value::Object(upload)
            }
        })
    }
}
