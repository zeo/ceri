// the inside of a service worker: a thread of its own that the host starts for an event, with the
// events it answers, the pages it can reach and what keeps it running until its work is done

use super::events::{EventRecord, ListenerTarget};
use super::object::{JsObject, ObjectClass, ObjectHandle, new_object};
use super::operations::is_primitive;
use super::realm::Native;
use super::service_worker::{define, keep, kept};
use super::streams::{Readable, Reader};
use super::workers::{ParentLink, WorkerEvent, WorkerScriptType, worker_source};
use super::*;
use crate::navigation::{PacketSink, ServiceWorkerLine, WorkerPacket, origin_folders};
use serde_json::{Value as Json, json};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

// a name, what it extends, its getters and its methods with their lengths
type Members = &'static [(
    &'static str,
    &'static str,
    &'static [&'static str],
    &'static [(&'static str, u32)],
)];

const EVENTS: Members = &[
    ("ExtendableEvent", "Event", &[], &[("waitUntil", 1)]),
    (
        "FetchEvent",
        "ExtendableEvent",
        &[
            "clientId",
            "handled",
            "preloadResponse",
            "replacesClientId",
            "request",
            "resultingClientId",
        ],
        &[("respondWith", 1)],
    ),
    (
        "ExtendableMessageEvent",
        "ExtendableEvent",
        &["data", "lastEventId", "origin", "ports", "source"],
        &[],
    ),
];

const CLIENTS: Members = &[
    (
        "Client",
        "",
        &["frameType", "id", "type", "url"],
        &[("postMessage", 1)],
    ),
    (
        "WindowClient",
        "Client",
        &["focused", "visibilityState"],
        &[("focus", 0), ("navigate", 1)],
    ),
    (
        "Clients",
        "",
        &[],
        &[("claim", 0), ("get", 1), ("matchAll", 0), ("openWindow", 1)],
    ),
];

// what a dedicated worker has and a service worker does not
const NOT_HERE: &[&str] = &[
    "DedicatedWorkerGlobalScope",
    "FileReaderSync",
    "Worker",
    "XMLHttpRequest",
    "XMLHttpRequestEventTarget",
    "XMLHttpRequestUpload",
    "cancelAnimationFrame",
    "close",
    "name",
    "postMessage",
    "requestAnimationFrame",
];

pub(super) fn is_handler(name: &str) -> bool {
    matches!(
        name,
        "onactivate" | "onfetch" | "oninstall" | "onmessage" | "onmessageerror"
    )
}

#[derive(Clone, Copy, PartialEq)]
enum Respond {
    Unasked,
    Waiting,
    Done,
}

// an event the host waits for the end of
struct Extended {
    event: Rc<EventRecord>,
    dispatching: bool,
    fetch: bool,
    respond: Respond,
    pending: usize,
    failed: bool,
    preload: Option<PromiseHandle>,
    handled: Option<PromiseHandle>,
    // that of the request, and the body of the answer while it is on its way
    signal: Option<AbortSignalHandle>,
    body: Option<Rc<RefCell<Readable>>>,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Settled {
    // a promise given to waitUntil, and whether it was kept
    Work(u64, bool),
    Released(u64, bool),
    Response(u64, bool),
}

// how much of a body goes into one packet
const PIECE: usize = 1024 * 1024;

// a response whose body goes to the host as it is read
pub(super) struct Reading {
    id: u64,
    reader: Rc<RefCell<Reader>>,
}

pub(super) struct Scope {
    events: BTreeMap<u64, Extended>,
    prototypes: BTreeMap<&'static str, ObjectHandle>,
}

impl Scope {
    pub(super) fn trace(&self, tracer: &mut heap::Tracer) {
        for prototype in self.prototypes.values() {
            tracer.mark_object(prototype.clone());
        }
        for extended in self.events.values() {
            tracer.trace_event(&extended.event);
            for promise in extended.preload.iter().chain(&extended.handled) {
                tracer.trace_promise(promise);
            }
            if let Some(signal) = &extended.signal {
                tracer.trace_abort_signal(signal);
            }
            if let Some(body) = &extended.body {
                super::streams::trace_readable(body, tracer);
            }
        }
    }
}

// what the host hands a thread that is to run a worker
pub struct ServiceWorkerStart {
    // the script and its policy headers, the registration and the worker's place in it, and
    // where the origin keeps its storage
    pub packet: WorkerPacket,
    pub provider: Rc<dyn ResourceProvider>,
    // raised to end a script that would not end by itself
    pub stop: Arc<AtomicBool>,
}

fn one_of(value: &str, names: &[&'static str], default: &'static str) -> &'static str {
    names
        .iter()
        .find(|name| **name == value)
        .copied()
        .unwrap_or(default)
}

fn headers_of(value: &Json) -> BTreeMap<String, String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|pair| {
            let name = pair[0].as_str()?.to_string();
            Some((name, pair[1].as_str()?.to_string()))
        })
        .collect()
}

// runs a service worker until the host lets go of `packets` or raises the stop flag; what it has
// to say goes to `report`
pub fn run_service_worker(
    start: ServiceWorkerStart,
    wake: Sender<WorkerPacket>,
    packets: &Receiver<WorkerPacket>,
    report: PacketSink,
) {
    let ServiceWorkerStart {
        packet,
        provider,
        stop,
    } = start;
    crate::shared_bytes::allow_blocking(stop.clone());
    let started = ScriptRuntime::start_service_worker(packet, provider, wake, &report);
    let mut worker = match started {
        Ok(worker) => worker,
        Err(error) => {
            report(WorkerPacket::new(json!({"failed": error.message})));
            return;
        }
    };
    let fetches = worker.runtime.listens_for("fetch");
    report(WorkerPacket::new(
        json!({"started": true, "fetch": fetches}),
    ));
    worker.run(packets, &stop, &report);
}

struct Running {
    runtime: ScriptRuntime,
    storage: Option<StorageHandle>,
    errors: Receiver<WorkerEvent>,
}

impl Running {
    fn run(&mut self, packets: &Receiver<WorkerPacket>, stop: &AtomicBool, report: &PacketSink) {
        let mut last = Instant::now();
        let mut worked = true;
        while !stop.load(Ordering::Acquire) {
            let wait = match worked {
                true => Some(Duration::ZERO),
                false => {
                    (self.runtime.worker_wait()).map(|wait| wait.saturating_sub(last.elapsed()))
                }
            };
            let packet = match wait {
                Some(wait) => packets.recv_timeout(wait),
                None => packets.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };
            worked = false;
            match packet {
                Err(RecvTimeoutError::Disconnected) => break,
                Ok(packet) if !packet.head.is_null() => {
                    worked = true;
                    let _heap = heap::enter(self.runtime.heap_id);
                    let taken = self
                        .runtime
                        .take_scope_news(packet)
                        .and_then(|()| self.runtime.drain_microtasks());
                    if let Err(error) = taken {
                        self.runtime.report_exception(error);
                    }
                }
                Ok(_) | Err(RecvTimeoutError::Timeout) => {}
            }
            let elapsed = last.elapsed().as_millis() as u64;
            last += Duration::from_millis(elapsed);
            if let Err(error) = self
                .runtime
                .advance_tick(elapsed)
                .and_then(|_| self.runtime.pump())
            {
                self.runtime.report_exception(error);
            }
            if let Some(storage) = &self.storage
                && let Err(error) = storage.borrow().persist_shared()
            {
                self.runtime
                    .report(format!("the storage could not be written: {error}"));
            }
            self.tell_errors(report);
        }
    }

    fn tell_errors(&self, report: &PacketSink) {
        while let Ok(event) = self.errors.try_recv() {
            if let WorkerEvent::Error { message, .. } = event {
                report(WorkerPacket::new(
                    json!({"console": "error", "message": message}),
                ));
            }
        }
    }
}

impl StorageData {
    // the databases and caches, which a service worker shares with the pages of its origin
    pub(super) fn persist_shared(&self) -> io::Result<()> {
        if let Some(directory) = self.persistence_path.as_deref().and_then(Path::parent) {
            self.databases.persist(directory)?;
        }
        self.caches.persist()
    }
}

impl ScriptRuntime {
    fn start_service_worker(
        packet: WorkerPacket,
        provider: Rc<dyn ResourceProvider>,
        wake: Sender<WorkerPacket>,
        report: &PacketSink,
    ) -> Result<Running, ScriptError> {
        let head = packet.head;
        let address = head["script"].as_str().unwrap_or_default().to_string();
        let url = AppUrl::parse_web(&address).map_err(|error| runtime_error(error.to_string()))?;
        let source = worker_source(packet.body, &address)?;
        let headers = headers_of(&head["headers"]);
        let mut document = Document::parse("").map_err(|error| runtime_error(error.to_string()))?;
        let mut policies = Policies::default();
        policies.set_self_origin(url.origin());
        if let Some(policy) = headers.get("content-security-policy") {
            policies.add(policy);
        }
        document.set_content_security_policy(Rc::new(policies));
        let storage = head["storage"].as_str().map(|root| {
            let key = head["key"].as_str().unwrap_or(url.origin());
            let data = origin_folders::storage(Path::new(root), key);
            Rc::new(RefCell::new(data))
        });
        let mut runtime = ScriptRuntime::with_context(
            Rc::new(RefCell::new(document)),
            None,
            Some(provider),
            Some(url.clone()),
            storage.clone(),
            None,
            None,
        );
        let _heap = heap::enter(runtime.heap_id);
        let (sender, errors) = channel();
        runtime.worker_sender = Some(ParentLink::new(sender));
        let module = head["type"] == "module";
        runtime.worker_script_type = Some(match module {
            true => WorkerScriptType::Module,
            false => WorkerScriptType::Classic,
        });
        if let Some(agent) = head["agent"].as_str() {
            runtime.user_agent = Arc::from(agent);
        }
        let mut policy = PagePolicy::default();
        policy.embedder = crate::navigation::isolation::Embedder::from_headers(&headers);
        runtime.set_web_policy(policy, true);
        let waker: crate::bridge::Waker = Arc::new(move || {
            let _ = wake.send(WorkerPacket::default());
        });
        runtime.set_media_decoder(None, Some(waker.clone()));
        runtime.set_socket_waker(Some(waker));
        runtime.follow_real_time();
        let report = report.clone();
        let line: ServiceWorkerLine = Box::new(move |packet| report(packet));
        runtime.service_worker.line = Some(line);
        runtime.enter_service_scope(&head)?;
        let caches = runtime.caches.clone();
        runtime.expose_caches(caches);
        if module {
            let provider = runtime.resource_provider.clone();
            let resources = ResourceBundle::default();
            let mut loader = ModuleLoader {
                resources: &resources,
                provider: provider.as_deref(),
                policies: &runtime.content_security_policy(),
                page: runtime.cors_page(),
                failed: false,
            };
            runtime.execute_module_graph(&source, url, None, &mut loader)?;
        } else {
            runtime.set_script_origin(address, 0, 0);
            runtime.execute(&source)?;
            runtime.clear_script_origin();
        }
        drop(_heap);
        Ok(Running {
            runtime,
            storage,
            errors,
        })
    }

    fn enter_service_scope(&mut self, head: &Json) -> Result<(), ScriptError> {
        self.service_worker.scope = Some(Box::new(Scope {
            events: BTreeMap::new(),
            prototypes: BTreeMap::new(),
        }));
        self.enter_worker_globals(String::new());
        let build = self.builder();
        let object = self.intrinsics.object_prototype.clone();
        let mut made: BTreeMap<&'static str, ObjectHandle> = BTreeMap::new();
        let mut globals = Vec::new();
        for &(name, parent, getters, methods) in EVENTS.iter().chain(CLIENTS) {
            let parent = match parent {
                "" => object.clone(),
                "Event" => self.intrinsics.events.prototype("Event"),
                parent => made[parent].clone(),
            };
            let prototype = define(&build, &parent, name, getters, methods);
            let native = match name.ends_with("Event") {
                true => Native::ServiceEventConstructor(name),
                false => Native::IllegalConstructor,
            };
            let constructor = build.constructor(native, name, 0, &prototype);
            globals.push((name, Value::Object(constructor)));
            made.insert(name, prototype);
        }
        let clients = new_object(JsObject::with_prototype(
            Some(made["Clients"].clone()),
            ObjectClass::Ordinary,
        ));
        globals.push(("clients", Value::Object(clients)));
        let skip = Native::ServiceWorker("ServiceWorkerGlobalScope", "skipWaiting");
        globals.push((
            "skipWaiting",
            Value::Object(build.function(skip, "skipWaiting", 0)),
        ));
        self.service_worker
            .scope
            .as_mut()
            .expect("entered above")
            .prototypes = made;
        let registration = self.take_registration(&head["registration"])?;
        globals.push(("registration", registration));
        globals.push(("serviceWorker", self.worker_object(&head["worker"])));
        let mut global = self.global.borrow_mut();
        let global = &mut *global;
        for name in NOT_HERE {
            global.values.remove(*name);
        }
        for (name, value) in globals {
            global.values.insert(name.to_string(), value);
            if name.starts_with(char::is_uppercase) {
                global.hidden.insert(name.to_string());
            }
        }
        Ok(())
    }

    fn listens_for(&self, event: &str) -> bool {
        self.window_listens(event)
            || (self.global.borrow())
                .handler(&format!("on{event}"))
                .is_some()
    }

    fn scope(&mut self) -> &mut Scope {
        self.service_worker
            .scope
            .as_mut()
            .expect("only a service worker has these events")
    }

    pub(super) fn client_object(&mut self, shown: &Json) -> Value {
        let Some(scope) = &self.service_worker.scope else {
            return Value::Null;
        };
        let interface = match shown["type"].as_str() {
            Some("window") => "WindowClient",
            _ => "Client",
        };
        let object = new_object(JsObject::with_prototype(
            Some(scope.prototypes[interface].clone()),
            ObjectClass::Ordinary,
        ));
        for key in ["id", "url", "type", "frameType", "visibilityState"] {
            let text = shown[key].as_str().unwrap_or_default();
            keep(&object, key, Value::String(text.into()));
        }
        keep(
            &object,
            "focused",
            Value::Bool(shown["focused"] == Json::Bool(true)),
        );
        Value::Object(object)
    }

    // none for a member that pages have too
    pub(super) fn scope_member(
        &mut self,
        interface: &'static str,
        name: &'static str,
        this: &Value,
        arguments: &[Value],
    ) -> Option<Result<Value, ScriptError>> {
        let failed = format!("Failed to execute '{name}' on '{interface}': ");
        let outcome = match (interface, name) {
            ("ServiceWorkerGlobalScope", _) => Ok(Value::Promise(
                self.ask_host(json!({"do": "skipWaiting"}), Vec::new()),
            )),
            ("Clients", _) => self.clients_member(name, arguments, &failed),
            ("Client" | "WindowClient", _) => {
                let Some(Value::String(id)) = kept(this, "id") else {
                    return Some(Err(self.type_error(format!("{failed}Illegal invocation"))));
                };
                let id = id.to_string();
                match name {
                    "postMessage" => {
                        let head = json!({"do": "postClient", "client": id});
                        let to = json!({"client": id});
                        return Some(
                            self.post_packet(head, to, arguments, &failed)
                                .map(|()| Value::Undefined),
                        );
                    }
                    "focus" => Err(self.throw_value(dom_exception(
                        "InvalidAccessError",
                        "Not allowed to focus a window.",
                    ))),
                    "navigate" => self.navigate_client(&id, arguments, &failed),
                    _ => return Some(Ok(kept(this, name).unwrap_or(Value::Undefined))),
                }
            }
            ("ExtendableEvent" | "FetchEvent" | "ExtendableMessageEvent", _) => {
                return Some(self.extendable_member(name, this, arguments, &failed));
            }
            _ => return None,
        };
        Some(self.promised(outcome))
    }

    fn navigate_client(
        &mut self,
        id: &str,
        arguments: &[Value],
        failed: &str,
    ) -> Result<Value, ScriptError> {
        let Some(reference) = arguments.first() else {
            return Err(
                self.type_error(format!("{failed}1 argument required, but only 0 present."))
            );
        };
        let reference = self.coerce_string(reference.clone())?;
        let base = self.location.borrow().clone();
        match base.resolve(&reference) {
            Ok(url) if url.is_web() => Ok(Value::Promise(self.ask_host(
                json!({"do": "navigate", "client": id, "url": url.to_string()}),
                Vec::new(),
            ))),
            _ => Err(self.type_error(format!("{failed}'{reference}' is not a valid URL."))),
        }
    }

    fn clients_member(
        &mut self,
        name: &str,
        arguments: &[Value],
        failed: &str,
    ) -> Result<Value, ScriptError> {
        let first = arguments.first().map_or(Value::Undefined, Value::resolve);
        let ask = match name {
            "claim" => json!({"do": "claim"}),
            "matchAll" => {
                let (mut kind, mut uncontrolled) = ("window".to_string(), false);
                if !matches!(first, Value::Undefined | Value::Null) {
                    if is_primitive(&first) {
                        return Err(self.type_error(format!(
                            "{failed}The provided value is not of type 'ClientQueryOptions'."
                        )));
                    }
                    uncontrolled = self.get_property(&first, "includeUncontrolled")?.truthy();
                    match self.get_property(&first, "type")? {
                        Value::Undefined => {}
                        value => kind = self.coerce_string(value)?,
                    }
                    if !["window", "worker", "sharedworker", "all"].contains(&kind.as_str()) {
                        return Err(self.type_error(format!(
                            "{failed}Failed to read the 'type' property from 'ClientQueryOptions': The provided value '{kind}' is not a valid enum value of type ClientType."
                        )));
                    }
                }
                json!({"do": "clients", "uncontrolled": uncontrolled, "type": kind})
            }
            _ if arguments.is_empty() => {
                return Err(
                    self.type_error(format!("{failed}1 argument required, but only 0 present."))
                );
            }
            "get" => json!({"do": "client", "client": self.coerce_string(first)?}),
            // only a click on a notification would allow it, and none is shown yet
            _ => {
                return Err(self.throw_value(dom_exception(
                    "InvalidAccessError",
                    "Not allowed to open a window.",
                )));
            }
        };
        Ok(Value::Promise(self.ask_host(ask, Vec::new())))
    }

    pub(super) fn construct_service_event(
        &mut self,
        interface: &'static str,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let Some(kind) = arguments.first() else {
            return Err(self.type_error(format!(
                "Failed to construct '{interface}': 1 argument required, but only 0 present."
            )));
        };
        let kind = self.coerce_string(kind.clone())?;
        let init = arguments.get(1).map_or(Value::Undefined, Value::resolve);
        let prototype = self.scope().prototypes[interface].clone();
        let event = self.new_event_with_prototype(prototype, kind, false);
        if !is_primitive(&init) {
            let bubbles = self.get_property(&init, "bubbles")?.truthy();
            let cancelable = self.get_property(&init, "cancelable")?.truthy();
            event.set_course(bubbles, cancelable);
            let getters = EVENTS.iter().find(|event| event.0 == interface);
            for &name in getters.into_iter().flat_map(|event| event.2) {
                match self.get_property(&init, name)? {
                    Value::Undefined => {}
                    value => event.set_field(name, value),
                }
            }
        }
        if interface == "FetchEvent" && !matches!(event.field("request"), Some(Value::Request(_))) {
            return Err(self.type_error(
                "Failed to construct 'FetchEvent': Failed to read the 'request' property from 'FetchEventInit': Required member is undefined.",
            ));
        }
        Ok(Value::Event(event))
    }

    fn extendable_member(
        &mut self,
        name: &'static str,
        this: &Value,
        arguments: &[Value],
        failed: &str,
    ) -> Result<Value, ScriptError> {
        let Value::Event(event) = this.resolve() else {
            return Err(self.type_error(format!("{failed}Illegal invocation")));
        };
        if !matches!(name, "waitUntil" | "respondWith") {
            return Ok(event.field(name).unwrap_or_else(|| match name {
                "source" | "data" => Value::Null,
                "ports" => Self::frozen_array(Vec::new()),
                "handled" | "preloadResponse" => {
                    let promise = Value::Promise(self.fulfilled_promise(Value::Undefined));
                    event.set_field(name, promise.clone());
                    promise
                }
                _ => Value::String("".into()),
            }));
        }
        let Some(work) = arguments.first().cloned() else {
            return Err(
                self.type_error(format!("{failed}1 argument required, but only 0 present."))
            );
        };
        let id = self
            .scope()
            .events
            .iter()
            .find(|(_, extended)| Rc::ptr_eq(&extended.event, &event))
            .map(|(id, _)| *id);
        let refused = |runtime: &mut Self, reason: &str| {
            Err(runtime.throw_value(dom_exception(
                "InvalidStateError",
                &format!("{failed}{reason}"),
            )))
        };
        let Some(id) = id else {
            return refused(
                self,
                "The event handler is already finished and no extend lifetime promises are outstanding.",
            );
        };
        let extended = self.scope().events.get_mut(&id).expect("found above");
        if name == "waitUntil" {
            if !extended.dispatching && extended.pending == 0 {
                return refused(
                    self,
                    "The event handler is already finished and no extend lifetime promises are outstanding.",
                );
            }
            extended.pending += 1;
            let promise = self.promise_resolve(work)?;
            self.when_settled(promise, Settled::Work(id, true), Settled::Work(id, false))?;
            return Ok(Value::Undefined);
        }
        if !extended.fetch || !extended.dispatching {
            return refused(self, "The event handler is already finished.");
        }
        if extended.respond != Respond::Unasked {
            return refused(self, "respondWith() was already called.");
        }
        extended.respond = Respond::Waiting;
        event.stop_at_once();
        let promise = self.promise_resolve(work)?;
        self.when_settled(
            promise,
            Settled::Response(id, true),
            Settled::Response(id, false),
        )?;
        Ok(Value::Undefined)
    }

    fn when_settled(
        &mut self,
        promise: PromiseHandle,
        kept: Settled,
        broken: Settled,
    ) -> Result<(), ScriptError> {
        let [kept, broken] = [kept, broken]
            .map(|settled| self.native_function(Native::ServiceWorkerSettled(settled), "", 1));
        self.promise_then(promise, Some(&kept), Some(&broken))?;
        Ok(())
    }

    pub(super) fn service_worker_settled(
        &mut self,
        settled: Settled,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let value = arguments.first().cloned().unwrap_or(Value::Undefined);
        match settled {
            Settled::Work(id, kept) => {
                if !kept {
                    let reason = self.describe_reason(&value);
                    self.report(format!("Uncaught (in promise) {reason}"));
                }
                // one more turn, so that a reaction of the page's own may still extend the event
                let done = self.fulfilled_promise(Value::Undefined);
                self.when_settled(
                    done,
                    Settled::Released(id, kept),
                    Settled::Released(id, kept),
                )?;
            }
            Settled::Released(id, kept) => {
                if let Some(extended) = self.scope().events.get_mut(&id) {
                    extended.pending -= 1;
                    extended.failed |= !kept;
                }
                self.finish_event(id);
            }
            Settled::Response(id, true) => match value.resolve() {
                Value::Response(response) => self.answer_fetch(id, &response)?,
                _ => self.fail_response(
                    id,
                    "an object that was not a Response was passed to respondWith().",
                ),
            },
            Settled::Response(id, false) => {
                let reason = self.describe_reason(&value);
                self.report(format!("Uncaught (in promise) {reason}"));
                self.fail_response(id, "the promise was rejected.");
            }
        }
        Ok(Value::Undefined)
    }

    fn describe_reason(&mut self, reason: &Value) -> String {
        self.coerce_string(reason.clone()).unwrap_or_default()
    }

    fn answer_fetch(&mut self, id: u64, response: &ResponseHandle) -> Result<(), ScriptError> {
        if response.response_type == "error" {
            self.fail_response(
                id,
                "a Response whose type is \"error\" was passed to respondWith().",
            );
            return Ok(());
        }
        if Self::unusable_response(response) {
            self.fail_response(
                id,
                "a Response whose \"bodyUsed\" is \"true\" cannot be used to respond to a request.",
            );
            return Ok(());
        }
        let shown = |headers: &BTreeMap<String, String>| -> Vec<(String, String)> {
            headers
                .iter()
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect()
        };
        let mut head = json!({
            "answered": id,
            "kind": response.response_type,
            "url": response.url,
            "redirected": response.redirected,
            "status": response.status,
            "statusText": response.status_text,
            "mime": response.mime_type,
        });
        if let Some(hidden) = &response.hidden {
            head["url"] = hidden.url.as_str().into();
            head["status"] = hidden.status.into();
            head["mime"] = hidden.mime_type.as_str().into();
            head["headers"] = json!(shown(&hidden.headers));
            self.send_response(id, head, hidden.body.clone());
            return Ok(());
        }
        head["headers"] = json!(shown(&response.headers.borrow().values));
        let Some(stream) = Self::script_body(&response.stream) else {
            let body = self.consume_response_body(response)?;
            self.send_response(id, head, body);
            return Ok(());
        };
        // the page gets what there is while the rest is still to come
        let reader = self.take_reader(&stream)?;
        head["more"] = true.into();
        self.tell_host(head);
        self.settle_handled(id, true);
        if let Some(extended) = self.scope().events.get_mut(&id) {
            extended.body = Some(stream);
        }
        self.read_on(&Rc::new(Reading { id, reader }))
    }

    fn read_on(&mut self, reading: &Rc<Reading>) -> Result<(), ScriptError> {
        let read = self.read_from(&reading.reader)?;
        let [came, broken] = [true, false].map(|came| {
            self.native_function(Native::ServiceWorkerBody(reading.clone(), came), "", 1)
        });
        self.promise_then(read, Some(&came), Some(&broken))?;
        Ok(())
    }

    pub(super) fn service_worker_body(
        &mut self,
        reading: &Rc<Reading>,
        came: bool,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let id = reading.id;
        let wanted = (self.scope().events.get(&id)).is_some_and(|extended| extended.body.is_some());
        if !wanted {
            return Ok(Value::Undefined);
        }
        let read = arguments.first().cloned().unwrap_or(Value::Undefined);
        let broken = if !came {
            Some("its body could not be read")
        } else if self.get_property(&read, "done")?.truthy() {
            None
        } else {
            let chunk = self.get_property(&read, "value")?;
            if matches!(chunk, Value::TypedArray(_) | Value::Bytes(_)) {
                let bytes = self.buffer_source_bytes(&chunk)?;
                self.send_pieces(id, &bytes);
                self.read_on(reading)?;
                return Ok(Value::Undefined);
            }
            Some("its body holds something else than bytes")
        };
        self.release_reader(&reading.reader);
        self.end_body(id, broken);
        Ok(Value::Undefined)
    }

    fn send_pieces(&self, id: u64, bytes: &[u8]) {
        if let Some(line) = &self.service_worker.line {
            for piece in bytes.chunks(PIECE) {
                line(WorkerPacket::with_body(
                    json!({"piece": id}),
                    piece.to_vec(),
                ));
            }
        }
    }

    fn end_body(&mut self, id: u64, broken: Option<&str>) {
        self.tell_host(json!({"piece": id, "end": true, "error": broken}));
        self.end_response(id, true);
    }

    fn send_response(&mut self, id: u64, mut head: Json, body: Vec<u8>) {
        if body.len() > PIECE {
            head["more"] = true.into();
            self.tell_host(head);
            self.send_pieces(id, &body);
            return self.end_body(id, None);
        }
        if let Some(line) = &self.service_worker.line {
            line(WorkerPacket::with_body(head, body));
        }
        self.end_response(id, true);
    }

    fn fail_response(&mut self, id: u64, reason: &str) {
        self.tell_host(json!({"answered": id, "error": reason}));
        self.end_response(id, false);
    }

    // a page that went on, or that called its request off, waits for no answer
    fn give_up(&mut self, id: u64) -> Result<(), ScriptError> {
        let Some(extended) = self.scope().events.get_mut(&id) else {
            return Ok(());
        };
        let (signal, body) = (extended.signal.clone(), extended.body.take());
        if let Some(signal) = signal {
            self.abort_signal(signal, abort_error_value())?;
        }
        if let Some(body) = body {
            let canceled = self.cancel_readable(&body, abort_error_value())?;
            canceled.borrow_mut().handled = true;
            self.end_response(id, true);
        }
        Ok(())
    }

    fn settle_handled(&mut self, id: u64, given: bool) {
        let handled = (self.scope().events.get_mut(&id)).and_then(|it| it.handled.take());
        if let Some(handled) = handled {
            let outcome = match given {
                true => PromiseOutcome::Fulfilled(Value::Undefined),
                false => PromiseOutcome::Rejected(self.make_error("TypeError", "Failed to fetch")),
            };
            // nobody has to listen for it
            handled.borrow_mut().handled = true;
            self.settle_promise(&handled, outcome);
        }
    }

    fn end_response(&mut self, id: u64, given: bool) {
        self.settle_handled(id, given);
        if let Some(extended) = self.scope().events.get_mut(&id) {
            extended.respond = Respond::Done;
            extended.body = None;
        }
        self.finish_event(id);
    }

    // tells the host once nothing keeps an event going
    fn finish_event(&mut self, id: u64) {
        let scope = self.scope();
        let over = scope.events.get(&id).is_some_and(|extended| {
            !extended.dispatching && extended.pending == 0 && extended.respond != Respond::Waiting
        });
        if over && let Some(extended) = scope.events.remove(&id) {
            self.tell_host(json!({"done": id, "ok": !extended.failed}));
        }
    }

    fn take_scope_news(&mut self, packet: WorkerPacket) -> Result<(), ScriptError> {
        if let Some(id) = packet.head["event"].as_u64() {
            return self.take_event(id, packet);
        }
        if let Some(id) = packet.head["preload"]
            .as_u64()
            .filter(|_| packet.head["answer"].is_null())
        {
            return self.take_preload(id, packet);
        }
        if let Some(id) = packet.head["unwanted"].as_u64() {
            return self.give_up(id);
        }
        self.take_news(packet)
    }

    fn take_preload(&mut self, id: u64, packet: WorkerPacket) -> Result<(), ScriptError> {
        let Some(promise) = self
            .scope()
            .events
            .get_mut(&id)
            .and_then(|extended| extended.preload.take())
        else {
            return Ok(());
        };
        let head = &packet.head;
        let outcome = match head["status"].as_u64() {
            None => PromiseOutcome::Rejected(dom_exception(
                "NetworkError",
                "The service worker navigation preload request failed with a network error.",
            )),
            Some(status) => {
                let status = status as u16;
                let text = |key: &str| head[key].as_str().unwrap_or_default().to_string();
                let headers = headers_of(&head["headers"]);
                let response = match crate::navigation::is_http_redirect(status) {
                    true => cors::Filtered::opaque(
                        "opaqueredirect".to_string(),
                        HiddenResponse {
                            url: text("url"),
                            status,
                            mime_type: text("mime"),
                            headers,
                            body: packet.body,
                        },
                    ),
                    false => Value::Response(Rc::new(response_data(
                        text("url"),
                        status,
                        String::new(),
                        text("mime"),
                        headers_handle(headers, false),
                        Some(packet.body),
                        ResponseMetadata {
                            redirected: false,
                            response_type: "basic".to_string(),
                        },
                    ))),
                };
                PromiseOutcome::Fulfilled(response)
            }
        };
        promise.borrow_mut().handled = true;
        self.settle_promise(&promise, outcome);
        Ok(())
    }

    fn take_event(&mut self, id: u64, packet: WorkerPacket) -> Result<(), ScriptError> {
        let kind = packet.text("kind").to_string();
        let interface = match kind.as_str() {
            "fetch" => "FetchEvent",
            "message" => "ExtendableMessageEvent",
            _ => "ExtendableEvent",
        };
        let prototype = self.scope().prototypes[interface].clone();
        let event = self.new_event_with_prototype(prototype, kind.clone(), true);
        let mut extended = Extended {
            event: event.clone(),
            dispatching: true,
            fetch: kind == "fetch",
            respond: Respond::Unasked,
            pending: 0,
            failed: false,
            preload: None,
            handled: None,
            signal: None,
            body: None,
        };
        match kind.as_str() {
            "fetch" => {
                event.set_course(false, true);
                let signal = self.new_abort_signal();
                extended.signal = Some(signal.clone());
                let request = self.shown_request(&packet, signal)?;
                event.set_field("request", Value::Request(request));
                for key in ["clientId", "resultingClientId"] {
                    let text = packet.head[key].as_str().unwrap_or_default();
                    event.set_field(key, Value::String(text.into()));
                }
                let handled = Self::pending_promise();
                event.set_field("handled", Value::Promise(handled.clone()));
                extended.handled = Some(handled);
                if packet.head["preloads"] == Json::Bool(true) {
                    let preload = Self::pending_promise();
                    event.set_field("preloadResponse", Value::Promise(preload.clone()));
                    extended.preload = Some(preload);
                }
            }
            "message" => {
                let from = packet.head["from"].clone();
                let (source, to) = match from["client"].is_object() {
                    true => (
                        self.client_object(&from["client"]),
                        json!({"client": from["client"]["id"]}),
                    ),
                    false => (
                        self.worker_object(&from["worker"]),
                        json!({"worker": from["worker"]["id"]}),
                    ),
                };
                let message = self
                    .unpack_message(&packet, to)
                    .map_err(|error| runtime_error(error.to_string()))?;
                let (data, ports) = self.incoming_message(message)?;
                event.set_field("data", data);
                event.set_field("ports", Self::frozen_array(ports));
                event.set_field("source", source);
                let origin = self.location.borrow().origin().to_string();
                event.set_field("origin", Value::String(origin.into()));
            }
            _ => {}
        }
        self.scope().events.insert(id, extended);
        let heard = self.dispatch(&event, ListenerTarget::Window);
        let canceled = event.canceled();
        let mut unanswered = false;
        if let Some(extended) = self.scope().events.get_mut(&id) {
            extended.dispatching = false;
            unanswered = extended.fetch && extended.respond == Respond::Unasked;
        }
        if unanswered {
            match canceled {
                true => self.fail_response(
                    id,
                    "the event handler called preventDefault() without calling respondWith().",
                ),
                false => {
                    self.tell_host(json!({"answered": id, "none": true}));
                    self.end_response(id, true);
                }
            }
        } else {
            self.finish_event(id);
        }
        heard.map(drop)
    }

    fn shown_request(
        &self,
        packet: &WorkerPacket,
        signal: AbortSignalHandle,
    ) -> Result<RequestHandle, ScriptError> {
        let shown = &packet.head["request"];
        let text = |key: &str| shown[key].as_str().unwrap_or_default();
        let url =
            AppUrl::parse_web(text("url")).map_err(|error| runtime_error(error.to_string()))?;
        let policy = cors::RequestPolicy {
            held: None,
            mode: one_of(
                text("mode"),
                &["navigate", "same-origin", "no-cors", "cors"],
                "no-cors",
            ),
            credentials: one_of(
                text("credentials"),
                &["omit", "same-origin", "include"],
                "same-origin",
            ),
            referrer: text("referrer").to_string(),
            referrer_policy: "",
            integrity: text("integrity").to_string(),
            keepalive: shown["keepalive"] == Json::Bool(true),
            cache: match text("cache") {
                "no-store" => ResourceCacheMode::NoStore,
                "reload" => ResourceCacheMode::Reload,
                "no-cache" => ResourceCacheMode::NoCache,
                "force-cache" => ResourceCacheMode::ForceCache,
                "only-if-cached" => ResourceCacheMode::OnlyIfCached,
                _ => ResourceCacheMode::Default,
            },
            redirect: match text("redirect") {
                "manual" => FetchRedirectMode::Manual,
                "error" => FetchRedirectMode::Error,
                _ => FetchRedirectMode::Follow,
            },
            destination: one_of(
                text("destination"),
                &[
                    "audio", "document", "font", "iframe", "image", "manifest", "script", "style",
                    "track", "video", "worker",
                ],
                "",
            ),
            reload: shown["reload"] == Json::Bool(true),
        };
        let request = request_handle(
            url,
            text("method").to_string(),
            headers_of(&shown["headers"]),
            packet.body.clone(),
            policy,
            Some(signal),
        );
        request.headers.borrow_mut().mutable = false;
        Ok(request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::navigation::{NavigationError, Resource};
    use std::sync::Mutex;

    // what a worker imports and fetches
    struct Files;

    impl ResourceProvider for Files {
        fn provide(&self, url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
            Ok(match url.path() {
                "/lib.js" => Some(Resource::new("text/javascript", "self.lib = 'lib'")),
                "/data" => Some(Resource::new("text/plain", "data")),
                _ => None,
            })
        }
    }

    struct Worker {
        packets: Sender<WorkerPacket>,
        said: Receiver<WorkerPacket>,
    }

    impl Worker {
        fn run(source: &str) -> Self {
            let (packets, incoming) = channel();
            let (sender, said) = channel();
            let sender = Mutex::new(sender);
            let report: PacketSink = Arc::new(move |packet| {
                let _ = sender.lock().unwrap().send(packet);
            });
            let head = json!({
                "script": "https://site.test/app/sw.js",
                "type": "classic",
                "headers": [],
                "key": "https://site.test",
                "worker": {"id": 2, "script": "https://site.test/app/sw.js", "state": "parsed"},
                "registration": {"id": 1, "scope": "https://site.test/app/", "updateViaCache": "imports",
                    "installing": null, "waiting": null, "active": null},
            });
            let packet = WorkerPacket::with_body(head, source.as_bytes().to_vec());
            let wake = packets.clone();
            std::thread::Builder::new()
                .stack_size(crate::host::ENGINE_STACK)
                .spawn(move || {
                    let start = ServiceWorkerStart {
                        packet,
                        provider: Rc::new(Files),
                        stop: Arc::new(AtomicBool::new(false)),
                    };
                    run_service_worker(start, wake, &incoming, report);
                })
                .unwrap();
            Self { packets, said }
        }

        fn send(&self, head: Json) {
            self.packets.send(WorkerPacket::new(head)).unwrap();
        }

        // the next thing it says that has the key
        fn hear(&self, key: &str) -> WorkerPacket {
            loop {
                let packet = self
                    .said
                    .recv_timeout(Duration::from_secs(20))
                    .unwrap_or_else(|_| panic!("the worker never said {key}"));
                if !packet.head[key].is_null() {
                    return packet;
                }
            }
        }

        fn fetch(&self, id: u64, path: &str) -> WorkerPacket {
            self.send(json!({
                "event": id, "kind": "fetch", "clientId": "a", "resultingClientId": "",
                "request": {"url": format!("https://site.test/app/{path}"), "method": "GET", "headers": [["x-a", "1"]],
                    "mode": "cors", "credentials": "same-origin", "redirect": "follow", "destination": "script",
                    "referrer": "", "integrity": "", "keepalive": false, "cache": "default"},
            }));
            self.hear("answered")
        }
    }

    #[test]
    fn a_worker_has_the_globals_of_a_service_worker_and_not_of_others() {
        let worker = Worker::run(
            r#"
            importScripts("/lib.js");
            const seen = [lib, self instanceof ServiceWorkerGlobalScope, "onfetch" in self, onfetch,
                typeof postMessage, typeof XMLHttpRequest, typeof window, typeof localStorage,
                registration.scope, registration instanceof ServiceWorkerRegistration,
                serviceWorker.state, clients instanceof Clients, typeof skipWaiting,
                new ExtendableEvent("x") instanceof Event, FetchEvent.name];
            try { new ExtendableEvent("x").waitUntil(1); } catch (error) { seen.push(error.name); }
            onfetch = event => event.respondWith(new Response(seen.join(" ")));
            "#,
        );
        assert_eq!(worker.hear("started").head["fetch"], true);
        let body = worker.fetch(1, "x").body;
        assert_eq!(
            String::from_utf8(body).unwrap(),
            "lib true true  undefined undefined undefined undefined https://site.test/app/ true parsed true function true FetchEvent InvalidStateError"
        );
    }

    #[test]
    fn a_fetch_event_is_answered_once_and_ends_when_its_work_does() {
        let worker = Worker::run(
            r#"
            addEventListener("fetch", event => {
                const path = event.request.url.split("/").pop();
                if (path === "none") return;
                if (path === "held") return event.preventDefault();
                if (path === "wait") {
                    event.waitUntil(new Promise(done => setTimeout(done, 30)));
                    event.waitUntil(Promise.reject(1));
                }
                event.respondWith((async () => {
                    const { request } = event;
                    const data = await (await fetch("/data")).text();
                    return new Response([data, request.destination, request.mode, request.headers.get("x-a"),
                        event.clientId].join(), { headers: { "X-B": "2" } });
                })());
            });
            "#,
        );
        worker.hear("started");
        assert_eq!(worker.fetch(1, "none").head["none"], true);
        assert_eq!(worker.hear("done").head["ok"], true);
        assert!(worker.fetch(2, "held").head["error"].is_string());
        worker.hear("done");
        let answer = worker.fetch(3, "wait");
        assert_eq!(
            String::from_utf8(answer.body).unwrap(),
            "data,script,cors,1,a"
        );
        assert_eq!(answer.head["kind"], "default");
        let done = worker.hear("done").head;
        assert_eq!(
            (done["done"].as_u64(), done["ok"].as_bool()),
            (Some(3), Some(false))
        );
    }

    #[test]
    fn a_script_that_throws_never_becomes_a_worker() {
        let worker = Worker::run("throw new TypeError('at once')");
        let failed = worker.hear("failed").head["failed"].clone();
        assert!(failed.as_str().unwrap().contains("at once"), "{failed}");
        assert!(Worker::run("let x = ;").hear("failed").head["failed"].is_string());
    }

    #[test]
    fn ports_reach_across_processes_in_both_directions() {
        let mut page = ScriptRuntime::new(Rc::new(RefCell::new(Document::parse("<p>").unwrap())));
        let worker = Worker::run(
            r#"onmessage = event => {
                const [port] = event.ports;
                port.onmessage = ({ data }) => { port.postMessage(data.map(x => x * 2)); port.close(); };
                port.postMessage(event.data.port === port);
            }"#,
        );
        worker.hear("started");
        let packets = worker.packets.clone();
        page.service_worker.line = Some(Box::new(move |mut packet| {
            if packet.head["do"] == "test" {
                packet.head = json!({"event": 1, "kind": "message", "ports": packet.head["ports"],
                    "from": {"client": {"id": "a", "type": "window"}}});
            } else {
                packet.head["news"] = "port".into();
            }
            let _ = packets.send(packet);
        }));
        page.execute(
            r#"
            globalThis.channel = new MessageChannel();
            globalThis.message = { port: channel.port2 };
            channel.port1.onmessage = ({ data }) => {
                console.log(JSON.stringify(data));
                if (data === true) channel.port1.postMessage([1, 2]);
            };
            "#,
        )
        .unwrap();
        let message = page.lookup_global("message").unwrap();
        let channel = page.lookup_global("channel").unwrap();
        let port = page.get_property(&channel, "port2").unwrap();
        let transfer = ScriptRuntime::new_array(vec![port]);
        page.post_packet(
            json!({"do": "test"}),
            json!({"worker": 2}),
            &[message, transfer],
            "",
        )
        .unwrap();
        let started = Instant::now();
        while page.logs().len() < 2 && started.elapsed() < Duration::from_secs(20) {
            if let Ok(mut packet) = worker.said.recv_timeout(Duration::from_millis(5))
                && packet.head["do"] == "port"
            {
                packet.head["news"] = "port".into();
                page.take_news(packet).unwrap();
            }
            page.pump().unwrap();
            page.advance_time(1).unwrap();
        }
        assert_eq!(page.logs(), ["true", "[2,4]"]);
    }
}
