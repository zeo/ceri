// navigator.serviceWorker and the registrations and workers it hands out. all of them show what
// the host last said: it keeps the registrations, runs the workers and carries the messages

use super::events::{HostEventFields, ListenerTarget};
use super::messaging::{BridgedPort, Posting};
use super::object::{JsObject, ObjectClass, ObjectHandle, PRIVATE_PREFIX, Property, new_object};
use super::operations::{is_primitive, plain_object};
use super::realm::{Builder, Native};
use super::referrer::ClientName;
use super::service_worker_scope::Scope;
use super::*;
use crate::csp::{Directive, Initiator};
use crate::navigation::{PacketSink, ServiceWorkerLine, WorkerPacket};
use serde_json::{Value as Json, json};
use std::sync::mpsc::{Receiver, channel};

type Methods = &'static [(&'static str, u32)];

struct Interface {
    name: &'static str,
    target: bool,
    getters: &'static [&'static str],
    methods: Methods,
}

const INTERFACES: &[Interface] = &[
    Interface {
        name: "ServiceWorkerContainer",
        target: true,
        getters: &["controller", "ready"],
        methods: &[
            ("getRegistration", 0),
            ("getRegistrations", 0),
            ("register", 1),
            ("startMessages", 0),
        ],
    },
    Interface {
        name: "ServiceWorkerRegistration",
        target: true,
        getters: &[
            "active",
            "installing",
            "navigationPreload",
            "pushManager",
            "scope",
            "updateViaCache",
            "waiting",
        ],
        methods: &[
            ("getNotifications", 0),
            ("showNotification", 1),
            ("unregister", 0),
            ("update", 0),
        ],
    },
    Interface {
        name: "ServiceWorker",
        target: true,
        getters: &["scriptURL", "state"],
        methods: &[("postMessage", 1)],
    },
    Interface {
        name: "NavigationPreloadManager",
        target: false,
        getters: &[],
        methods: &[
            ("disable", 0),
            ("enable", 0),
            ("getState", 0),
            ("setHeaderValue", 1),
        ],
    },
    Interface {
        name: "PushManager",
        target: false,
        getters: &[],
        methods: &[
            ("getSubscription", 0),
            ("permissionState", 0),
            ("subscribe", 0),
        ],
    },
];

pub(super) type Prototypes = BTreeMap<&'static str, ObjectHandle>;

pub(super) fn create(
    build: &Builder,
    object_prototype: &ObjectHandle,
    event_target: &ObjectHandle,
    globals: &mut Vec<(&'static str, Value)>,
) -> Prototypes {
    let mut prototypes = Prototypes::new();
    for interface in INTERFACES {
        let parent = match interface.target {
            true => event_target,
            false => object_prototype,
        };
        let prototype = define(
            build,
            parent,
            interface.name,
            interface.getters,
            interface.methods,
        );
        let constructor =
            build.constructor(Native::IllegalConstructor, interface.name, 0, &prototype);
        if interface.name == "PushManager" {
            let encodings = ["aes128gcm", "aesgcm"].map(|name| Value::String(name.into()));
            build.value(
                &constructor,
                "supportedContentEncodings",
                ScriptRuntime::frozen_array(encodings.to_vec()),
            );
        }
        globals.push((interface.name, Value::Object(constructor)));
        prototypes.insert(interface.name, prototype);
    }
    prototypes
}

pub(super) fn define(
    build: &Builder,
    parent: &ObjectHandle,
    name: &'static str,
    getters: &[&'static str],
    methods: &[(&'static str, u32)],
) -> ObjectHandle {
    let prototype = new_object(JsObject::with_prototype(
        Some(parent.clone()),
        ObjectClass::Ordinary,
    ));
    for &key in getters {
        build.getter(&prototype, key, Native::ServiceWorker(name, key), None);
    }
    for &(key, length) in methods {
        build.method(&prototype, key, Native::ServiceWorker(name, key), length);
    }
    build.value(
        &prototype,
        symbol_key!(toStringTag),
        Value::String(name.into()),
    );
    prototype
}

struct Registration {
    object: ObjectHandle,
    // the host's last word on it
    shown: Json,
    parts: BTreeMap<&'static str, Value>,
}

struct Worker {
    object: ObjectHandle,
    script: String,
    state: String,
}

#[derive(Clone, Copy, PartialEq)]
enum Made {
    Registration(u64),
    Worker(u64),
}

#[derive(Default)]
pub(super) struct ServiceWorkerState {
    // set while a worker hears of the page's requests
    pub(super) client: ClientName,
    pub(super) line: Option<ServiceWorkerLine>,
    news: Option<Receiver<WorkerPacket>>,
    // news that came while the page was at rest
    held: RefCell<VecDeque<WorkerPacket>>,
    // what the host knows this page or worker by
    pub(super) name: Option<String>,
    asked: HashMap<u64, PromiseHandle>,
    last_ask: u64,
    controller: Option<u64>,
    registrations: HashMap<u64, Registration>,
    workers: HashMap<u64, Worker>,
    made: HashMap<u32, Made>,
    ready: Option<PromiseHandle>,
    // messages wait until the page has loaded, or a listener was set by name
    started: bool,
    waiting: Vec<WorkerPacket>,
    // the ports whose other ends are in another process, and who has those
    ports: BTreeMap<String, (BridgedPort, Json)>,
    pub(super) scope: Option<Box<Scope>>,
}

impl ServiceWorkerState {
    // the number of a question, which its answer comes back with
    pub(super) fn next_ask(&mut self) -> u64 {
        self.last_ask += 1;
        self.last_ask
    }

    pub(super) fn trace(&self, tracer: &mut heap::Tracer) {
        for promise in self.asked.values().chain(&self.ready) {
            tracer.trace_promise(promise);
        }
        for registration in self.registrations.values() {
            tracer.mark_object(registration.object.clone());
            for part in registration.parts.values() {
                tracer.trace_value(part);
            }
        }
        for worker in self.workers.values() {
            tracer.mark_object(worker.object.clone());
        }
        if let Some(scope) = &self.scope {
            scope.trace(tracer);
        }
    }
}

pub(super) fn object_id(object: &ObjectHandle) -> u32 {
    match object.borrow().class {
        ObjectClass::EventTarget(id) => id,
        _ => unreachable!("a new event target has its own class"),
    }
}

// a value kept on an object where script does not see it
pub(super) fn keep(object: &ObjectHandle, key: &str, value: Value) {
    object
        .borrow_mut()
        .define(format!("{PRIVATE_PREFIX}{key}"), Property::hidden(value));
}

pub(super) fn kept(value: &Value, key: &str) -> Option<Value> {
    let Value::Object(object) = value.resolve() else {
        return None;
    };
    object
        .borrow()
        .get(&format!("{PRIVATE_PREFIX}{key}"))
        .cloned()
}

fn text(value: &Json) -> Value {
    Value::String(value.as_str().unwrap_or_default().into())
}

// whether a member answers with a promise whatever goes wrong
fn answers_later(name: &str) -> bool {
    !matches!(
        name,
        "active"
            | "controller"
            | "installing"
            | "navigationPreload"
            | "postMessage"
            | "pushManager"
            | "scope"
            | "scriptURL"
            | "startMessages"
            | "state"
            | "updateViaCache"
            | "waiting"
    )
}

// what a page or a worker says to the host and hears of it, and what it is called there
pub(super) struct HostLine {
    line: ServiceWorkerLine,
    news: Receiver<WorkerPacket>,
    name: String,
}

impl HostLine {
    // joins the other pages and workers of the origin under the name the host gave the document,
    // or under one made from it for a worker of the page
    pub(super) fn open(
        provider: &dyn ResourceProvider,
        name: &str,
        waker: Option<crate::bridge::Waker>,
    ) -> Option<Self> {
        let (sender, news) = channel();
        let sink: PacketSink = Arc::new(move |packet| {
            if sender.send(packet).is_ok()
                && let Some(wake) = &waker
            {
                wake();
            }
        });
        Some(Self {
            line: provider.service_worker_line(name, sink)?,
            news,
            name: name.to_string(),
        })
    }
}

impl ScriptRuntime {
    // the name the host knows this document by, and the registration that controls it
    pub(crate) fn name_client(&mut self, ticket: Option<Box<str>>) {
        let Some(ticket) = ticket.and_then(|ticket| serde_json::from_str::<Json>(&ticket).ok())
        else {
            return;
        };
        let provider = self.resource_provider.as_deref();
        let Some(line) = (provider.zip(ticket["client"].as_str()))
            .and_then(|(provider, name)| HostLine::open(provider, name, self.socket_waker()))
        else {
            return;
        };
        self.take_line(line);
        self.take_stored_values(&ticket["values"]);
        if !ticket["controller"].is_null() {
            let _heap = heap::enter(self.heap_id);
            self.take_controller(&ticket);
        }
        self.tell_visibility();
    }

    pub(super) fn take_line(&mut self, line: HostLine) {
        self.service_worker.line = Some(line.line);
        self.service_worker.news = Some(line.news);
        self.service_worker.name = Some(line.name);
        self.share_databases();
    }

    pub(super) fn tell_host(&self, head: Json) {
        if let Some(line) = &self.service_worker.line {
            line(WorkerPacket::new(head));
        }
    }

    // what a worker reads of its clients
    pub(super) fn tell_visibility(&self) {
        if self.service_worker.line.is_some() && self.service_worker.scope.is_none() {
            self.tell_host(json!({
                "do": "seen",
                "visible": self.visible,
                "focused": self.window_focused,
            }));
        }
    }

    pub(super) fn tell_address(&self) {
        if self.service_worker.line.is_some() && self.service_worker.scope.is_none() {
            let url = self.location.borrow().to_string();
            self.tell_host(json!({"do": "moved", "url": url}));
        }
    }

    pub(super) fn ask_host(&mut self, mut head: Json, body: Vec<u8>) -> PromiseHandle {
        let state = &mut self.service_worker;
        let ask = state.next_ask();
        let Some(line) = &state.line else {
            return self.rejected_promise_value(dom_exception(
                "NotSupportedError",
                "There are no service workers for this page.",
            ));
        };
        head["ask"] = ask.into();
        let promise = Self::pending_promise();
        state.asked.insert(ask, promise.clone());
        line(WorkerPacket::with_body(head, body));
        promise
    }

    pub(super) fn call_service_worker(
        &mut self,
        interface: &'static str,
        name: &'static str,
        this: &Value,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        if self.service_worker.scope.is_some()
            && let Some(outcome) = self.scope_member(interface, name, this, arguments)
        {
            return outcome;
        }
        let outcome = self.service_worker_member(interface, name, this, arguments);
        if !answers_later(name) {
            return outcome;
        }
        self.promised(outcome)
    }

    pub(super) fn promised(
        &mut self,
        outcome: Result<Value, ScriptError>,
    ) -> Result<Value, ScriptError> {
        Ok(Value::Promise(match outcome {
            Ok(Value::Promise(promise)) => promise,
            Ok(value) => self.fulfilled_promise(value),
            Err(error) => {
                let reason = self.take_thrown(error);
                self.rejected_promise_value(reason)
            }
        }))
    }

    fn made_by_host(&self, this: &Value) -> Option<Made> {
        let Value::Object(object) = this.resolve() else {
            return None;
        };
        match object.borrow().class {
            ObjectClass::EventTarget(id) => self.service_worker.made.get(&id).copied(),
            _ => None,
        }
    }

    fn service_worker_member(
        &mut self,
        interface: &'static str,
        name: &'static str,
        this: &Value,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let failed = format!("Failed to execute '{name}' on '{interface}': ");
        match (interface, self.made_by_host(this)) {
            ("ServiceWorkerContainer", None) if self.is_container(this) => {
                self.container_member(name, arguments, &failed)
            }
            ("ServiceWorkerRegistration", Some(Made::Registration(id))) => {
                self.registration_member(id, name, arguments)
            }
            ("ServiceWorker", Some(Made::Worker(id))) => match name {
                "state" => Ok(Value::String(
                    self.service_worker.workers[&id].state.as_str().into(),
                )),
                "scriptURL" => Ok(Value::String(
                    self.service_worker.workers[&id].script.as_str().into(),
                )),
                _ => {
                    self.post_packet(
                        json!({"do": "post", "worker": id}),
                        json!({"worker": id}),
                        arguments,
                        &failed,
                    )?;
                    Ok(Value::Undefined)
                }
            },
            ("NavigationPreloadManager" | "PushManager", None) => {
                let Some(Value::Number(id)) = kept(this, interface) else {
                    return Err(self.type_error(format!("{failed}Illegal invocation")));
                };
                match interface {
                    "PushManager" => self.push_member(name, &failed),
                    _ => self.preload_member(id as u64, name, arguments, &failed),
                }
            }
            _ => Err(self.type_error(format!("{failed}Illegal invocation"))),
        }
    }

    fn is_container(&self, this: &Value) -> bool {
        matches!((this.resolve(), &self.service_workers), (Value::Object(object), Some(container))
            if ObjectHandle::ptr_eq(&object, container))
    }

    fn container_member(
        &mut self,
        name: &'static str,
        arguments: &[Value],
        failed: &str,
    ) -> Result<Value, ScriptError> {
        Ok(match name {
            "controller" => self
                .service_worker
                .controller
                .and_then(|id| self.service_worker.workers.get(&id))
                .map_or(Value::Null, |worker| Value::Object(worker.object.clone())),
            "ready" => {
                if self.service_worker.ready.is_none() {
                    let promise = match self.service_worker.line {
                        Some(_) => self.ask_host(json!({"do": "ready"}), Vec::new()),
                        // a page no worker can have waits for good
                        None => Self::pending_promise(),
                    };
                    self.service_worker.ready = Some(promise);
                }
                Value::Promise(self.service_worker.ready.clone().expect("made above"))
            }
            "startMessages" => {
                self.start_worker_messages()?;
                Value::Undefined
            }
            "getRegistrations" if self.service_worker.line.is_none() => {
                Self::frozen_array(Vec::new())
            }
            "getRegistration" if self.service_worker.line.is_none() => Value::Undefined,
            "getRegistrations" => {
                Value::Promise(self.ask_host(json!({"do": "registrations"}), Vec::new()))
            }
            "getRegistration" => {
                let url = match arguments.first() {
                    None | Some(Value::Undefined) => self.location.borrow().to_string(),
                    Some(reference) => {
                        let reference = self.coerce_string(reference.clone())?;
                        match self.worker_url(&reference, None) {
                            Some(url) => url.to_string(),
                            None => {
                                return Err(self.type_error(format!(
                                    "Failed to get a ServiceWorkerRegistration: The provided documentURL ('{reference}') is not valid."
                                )));
                            }
                        }
                    }
                };
                self.check_own_origin(
                    &url,
                    "Failed to get a ServiceWorkerRegistration",
                    "documentURL",
                )?;
                Value::Promise(self.ask_host(json!({"do": "registration", "url": url}), Vec::new()))
            }
            _ => self.register_worker(arguments, failed)?,
        })
    }

    fn worker_url(
        &self,
        reference: &str,
        base: Option<&crate::weburl::Url>,
    ) -> Option<crate::weburl::Url> {
        let page = self
            .document_base()
            .unwrap_or_else(|| self.location.borrow().clone());
        let page = crate::weburl::Url::parse(&page.to_string(), None);
        let mut url = crate::weburl::Url::parse(reference, base.or(page.as_ref()))?;
        url.set_hash("");
        Some(url)
    }

    fn check_own_origin(&mut self, url: &str, failed: &str, what: &str) -> Result<(), ScriptError> {
        let own = self.location.borrow().origin().to_string();
        let origin = crate::weburl::Url::parse(url, None).map(|url| url.origin());
        if origin.as_ref() == Some(&own) {
            return Ok(());
        }
        let origin = origin.unwrap_or_default();
        Err(self.throw_value(dom_exception(
            "SecurityError",
            &format!(
                "{failed}: The origin of the provided {what} ('{origin}') does not match the current origin ('{own}')."
            ),
        )))
    }

    fn register_worker(&mut self, arguments: &[Value], failed: &str) -> Result<Value, ScriptError> {
        let Some(script) = arguments.first() else {
            return Err(
                self.type_error(format!("{failed}1 argument required, but only 0 present."))
            );
        };
        let script = self.coerce_string(script.clone())?;
        let options = arguments.get(1).map_or(Value::Undefined, Value::resolve);
        let (mut scope, mut kind, mut via_cache) = (None, "classic".to_string(), "imports".into());
        if !matches!(options, Value::Undefined | Value::Null) {
            if is_primitive(&options) {
                return Err(self.type_error(format!(
                    "{failed}The provided value is not of type 'RegistrationOptions'."
                )));
            }
            let mut read = |key: &str| -> Result<Option<String>, ScriptError> {
                match self.get_property(&options, key)? {
                    Value::Undefined => Ok(None),
                    value => self.coerce_string(value).map(Some),
                }
            };
            scope = read("scope")?;
            kind = read("type")?.unwrap_or(kind);
            via_cache = read("updateViaCache")?.unwrap_or(via_cache);
            for (value, allowed, name, member) in [
                (&kind, &["classic", "module"][..], "WorkerType", "type"),
                (
                    &via_cache,
                    &["imports", "all", "none"][..],
                    "ServiceWorkerUpdateViaCache",
                    "updateViaCache",
                ),
            ] {
                if !allowed.contains(&value.as_str()) {
                    return Err(self.type_error(format!(
                        "{failed}Failed to read the '{member}' property from 'RegistrationOptions': The provided value '{value}' is not a valid enum value of type {name}."
                    )));
                }
            }
        }
        const FAILED: &str = "Failed to register a ServiceWorker";
        let Some(url) = self.worker_url(&script, None) else {
            return Err(self.type_error(format!(
                "{FAILED}: The provided scriptURL ('{script}') is not valid."
            )));
        };
        let scope = match self.worker_url(
            scope.as_deref().unwrap_or("./"),
            scope.is_none().then_some(&url),
        ) {
            Some(scope) => scope,
            None => {
                return Err(self.type_error(format!(
                    "{FAILED}: The provided scope ('{}') is not valid.",
                    scope.unwrap_or_default()
                )));
            }
        };
        for (url, what) in [(&url, "script"), (&scope, "scope")] {
            if !matches!(url.scheme(), "http" | "https") {
                return Err(self.type_error(format!(
                    "{FAILED}: The URL protocol of the {what} ('{url}') is not supported."
                )));
            }
        }
        self.check_own_origin(&url.to_string(), FAILED, "scriptURL")?;
        self.check_own_origin(&scope.to_string(), FAILED, "scope")?;
        for url in [&url, &scope] {
            let path = url.pathname().to_ascii_lowercase();
            if path.contains("%2f") || path.contains("%5c") {
                return Err(self.type_error(format!(
                    "{FAILED}: The provided scope ('{scope}') or scriptURL ('{url}') includes a disallowed escape character."
                )));
            }
        }
        let check = self.content_security_policy().url(
            Directive::Worker,
            &url.to_string(),
            Initiator::default(),
        );
        if !self.permits(check) {
            return Err(self.throw_value(dom_exception(
                "SecurityError",
                &format!(
                    "{FAILED}: The provided scriptURL ('{url}') violates the Content Security Policy."
                ),
            )));
        }
        let ask = json!({
            "do": "register",
            "script": url.to_string(),
            "scope": scope.to_string(),
            "type": kind,
            "updateViaCache": via_cache,
        });
        Ok(Value::Promise(self.ask_host(ask, Vec::new())))
    }

    fn registration_member(
        &mut self,
        id: u64,
        name: &'static str,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let shown = &self.service_worker.registrations[&id].shown;
        Ok(match name {
            "scope" | "updateViaCache" => text(&shown[name]),
            "installing" | "waiting" | "active" => shown[name]["id"]
                .as_u64()
                .and_then(|worker| self.service_worker.workers.get(&worker))
                .map_or(Value::Null, |worker| Value::Object(worker.object.clone())),
            "navigationPreload" => self.registration_part(id, "NavigationPreloadManager"),
            "pushManager" => self.registration_part(id, "PushManager"),
            "update" | "unregister" => {
                Value::Promise(self.ask_host(json!({"do": name, "registration": id}), Vec::new()))
            }
            "getNotifications" => Self::new_array(Vec::new()),
            _ => {
                if arguments.is_empty() {
                    return Err(self.type_error(
                        "Failed to execute 'showNotification' on 'ServiceWorkerRegistration': 1 argument required, but only 0 present.",
                    ));
                }
                if self.notice_permission() != "granted" {
                    return Err(self.type_error(
                        "Failed to execute 'showNotification' on 'ServiceWorkerRegistration': No notification permission has been granted for this origin.",
                    ));
                }
                self.construct_notice(arguments.to_vec(), Value::Undefined)?;
                Value::Undefined
            }
        })
    }

    fn registration_part(&mut self, id: u64, interface: &'static str) -> Value {
        let prototype = self.intrinsics.service_workers[interface].clone();
        let registration = self
            .service_worker
            .registrations
            .get_mut(&id)
            .expect("looked up by its caller");
        registration
            .parts
            .entry(interface)
            .or_insert_with(|| {
                let object = new_object(JsObject::with_prototype(
                    Some(prototype),
                    ObjectClass::Ordinary,
                ));
                keep(&object, interface, Value::Number(id as f64));
                Value::Object(object)
            })
            .clone()
    }

    // there is no push service, which reads as a permission the user never gives
    fn push_member(&mut self, name: &str, failed: &str) -> Result<Value, ScriptError> {
        match name {
            "permissionState" => Ok(Value::String("denied".into())),
            "getSubscription" => Ok(Value::Null),
            _ => Err(self.throw_value(dom_exception(
                "NotAllowedError",
                &format!("{failed}Registration failed - permission denied"),
            ))),
        }
    }

    fn preload_member(
        &mut self,
        id: u64,
        name: &'static str,
        arguments: &[Value],
        failed: &str,
    ) -> Result<Value, ScriptError> {
        let mut ask = json!({"do": "preload", "registration": id});
        match name {
            "enable" | "disable" => ask["enabled"] = (name == "enable").into(),
            "setHeaderValue" => {
                let Some(value) = arguments.first() else {
                    return Err(self
                        .type_error(format!("{failed}1 argument required, but only 0 present.")));
                };
                let value = self.coerce_string(value.clone())?;
                if value.bytes().any(|byte| matches!(byte, 0 | b'\r' | b'\n')) {
                    return Err(self.type_error(format!(
                        "{failed}The string provided to setHeaderValue ('{value}') is not a valid HTTP header field value."
                    )));
                }
                ask["header"] = value.into();
            }
            _ => ask["read"] = true.into(),
        }
        Ok(Value::Promise(self.ask_host(ask, Vec::new())))
    }

    // sends a clone of what postMessage was given; `to` is who the ports that go with it talk to
    pub(super) fn post_packet(
        &mut self,
        mut head: Json,
        to: Json,
        arguments: &[Value],
        failed: &str,
    ) -> Result<(), ScriptError> {
        if arguments.is_empty() {
            return Err(
                self.type_error(format!("{failed}1 argument required, but only 0 present."))
            );
        }
        let message = self.outgoing_message(arguments.first(), arguments.get(1), Posting::Other)?;
        let (body, ports) = self.pack_message(message, &to)?;
        head["ports"] = ports;
        if let Some(line) = &self.service_worker.line {
            line(WorkerPacket::with_body(head, body));
        }
        Ok(())
    }

    fn pack_message(
        &mut self,
        message: messaging::Message,
        to: &Json,
    ) -> Result<(Vec<u8>, Json), ScriptError> {
        let (body, ends) = message.pack().map_err(|error| {
            self.throw_value(dom_exception(
                "DataCloneError",
                &format!("The message could not be sent to another process: {error}"),
            ))
        })?;
        let mut names = Vec::new();
        for end in ends {
            let mut seed = [0; 16];
            fill_random(&mut seed).map_err(|error| runtime_error(error.to_string()))?;
            let name = uuid_v4(seed);
            let bridged = BridgedPort::new(end, self.socket_waker());
            self.service_worker
                .ports
                .insert(name.clone(), (bridged, to.clone()));
            names.push(Json::String(name));
        }
        Ok((body, Json::Array(names)))
    }

    pub(super) fn unpack_message(
        &mut self,
        packet: &WorkerPacket,
        from: Json,
    ) -> io::Result<messaging::Message> {
        let mut ends = Vec::new();
        for name in packet.head["ports"].as_array().into_iter().flatten() {
            let (bridged, end) = BridgedPort::open(self.socket_waker());
            let name = name.as_str().unwrap_or_default().to_string();
            self.service_worker
                .ports
                .insert(name, (bridged, from.clone()));
            ends.push(end);
        }
        messaging::Message::unpack(&packet.body, ends)
    }

    // what script posted to ports whose other ends are elsewhere
    pub(super) fn send_port_messages(&mut self) -> usize {
        let mut sent = 0;
        let names: Vec<String> = self.service_worker.ports.keys().cloned().collect();
        for name in names {
            let (bridged, to) = &self.service_worker.ports[&name];
            let to = to.clone();
            let closed = bridged.is_closed();
            for message in bridged.take() {
                sent += 1;
                match self.pack_message(message, &to) {
                    Ok((body, ports)) => {
                        let head = json!({"do": "port", "port": name, "to": to, "ports": ports});
                        if let Some(line) = &self.service_worker.line {
                            line(WorkerPacket::with_body(head, body));
                        }
                    }
                    Err(error) => self.report_exception(error),
                }
            }
            if closed {
                self.service_worker.ports.remove(&name);
                self.tell_host(json!({"do": "port", "port": name, "to": to, "closed": true}));
            }
        }
        sent
    }

    fn take_worker(&mut self, info: &Json, changed: &mut Vec<u64>) {
        let Some(id) = info["id"].as_u64() else {
            return;
        };
        let state = info["state"].as_str().unwrap_or_default();
        if let Some(worker) = self.service_worker.workers.get_mut(&id) {
            if worker.state != state {
                worker.state = state.to_string();
                changed.push(id);
            }
            return;
        }
        let object =
            self.new_event_target(self.intrinsics.service_workers["ServiceWorker"].clone());
        self.service_worker
            .made
            .insert(object_id(&object), Made::Worker(id));
        self.service_worker.workers.insert(
            id,
            Worker {
                object,
                script: info["script"].as_str().unwrap_or_default().to_string(),
                state: state.to_string(),
            },
        );
    }

    // brings a registration up to what the host says of it, and tells listeners what changed
    pub(super) fn take_registration(&mut self, shown: &Json) -> Result<Value, ScriptError> {
        let id = shown["id"].as_u64().unwrap_or_default();
        let mut changed = Vec::new();
        for role in ["installing", "waiting", "active"] {
            self.take_worker(&shown[role], &mut changed);
        }
        for gone in shown["redundant"].as_array().into_iter().flatten() {
            if self.knows_worker(gone) {
                self.take_worker(gone, &mut changed);
            }
        }
        let object = match self.service_worker.registrations.get_mut(&id) {
            Some(registration) => {
                registration.shown = shown.clone();
                registration.object.clone()
            }
            None => {
                let prototype =
                    self.intrinsics.service_workers["ServiceWorkerRegistration"].clone();
                let object = self.new_event_target(prototype);
                self.service_worker
                    .made
                    .insert(object_id(&object), Made::Registration(id));
                self.service_worker.registrations.insert(
                    id,
                    Registration {
                        object: object.clone(),
                        shown: shown.clone(),
                        parts: BTreeMap::new(),
                    },
                );
                object
            }
        };
        self.tell_states(changed)?;
        Ok(Value::Object(object))
    }

    fn tell_states(&mut self, changed: Vec<u64>) -> Result<(), ScriptError> {
        for id in changed {
            let target = object_id(&self.service_worker.workers[&id].object);
            self.fire(
                ListenerTarget::Object(target),
                "statechange",
                HostEventFields::default(),
            )?;
            self.drain_microtasks()?;
        }
        Ok(())
    }

    // the workers script holds of a registration it never asked for, as a page's controller is
    fn take_known_workers(&mut self, shown: &Json) -> Result<(), ScriptError> {
        let mut changed = Vec::new();
        let roles = ["installing", "waiting", "active"].map(|role| &shown[role]);
        let gone = shown["redundant"].as_array().into_iter().flatten();
        for info in roles.into_iter().chain(gone) {
            if self.knows_worker(info) {
                self.take_worker(info, &mut changed);
            }
        }
        self.tell_states(changed)
    }

    fn knows_worker(&self, info: &Json) -> bool {
        info["id"]
            .as_u64()
            .is_some_and(|id| self.service_worker.workers.contains_key(&id))
    }

    fn take_controller(&mut self, said: &Json) {
        let mut changed = Vec::new();
        self.take_worker(&said["controller"], &mut changed);
        self.service_worker.controller = said["controller"]["id"].as_u64();
        let client = said["client"]
            .as_str()
            .filter(|_| said["fetch"] == Json::Bool(true))
            .map(Arc::from);
        *self.service_worker.client.borrow_mut() = client;
    }

    pub(super) fn worker_object(&mut self, info: &Json) -> Value {
        self.take_worker(info, &mut Vec::new());
        info["id"]
            .as_u64()
            .and_then(|id| self.service_worker.workers.get(&id))
            .map_or(Value::Null, |worker| Value::Object(worker.object.clone()))
    }

    // messages for the page wait for its listeners
    pub(super) fn start_worker_messages(&mut self) -> Result<(), ScriptError> {
        self.service_worker.started = true;
        for packet in std::mem::take(&mut self.service_worker.waiting) {
            self.receive_from_worker(packet)?;
        }
        Ok(())
    }

    fn receive_from_worker(&mut self, packet: WorkerPacket) -> Result<(), ScriptError> {
        let Some(container) = self.service_workers.as_ref().map(object_id) else {
            return Ok(());
        };
        let source = self.worker_object(&packet.head["worker"]);
        let to = json!({"worker": packet.head["worker"]["id"]});
        let message = self
            .unpack_message(&packet, to)
            .map_err(|error| runtime_error(error.to_string()))?;
        let origin = self.location.borrow().origin().to_string();
        self.receive_message(
            ListenerTarget::Object(container),
            message,
            Some(origin),
            Some(source),
        )
    }

    fn next_news(&self) -> Option<WorkerPacket> {
        let state = &self.service_worker;
        (state.held.borrow_mut().pop_front())
            .or_else(|| state.news.as_ref().and_then(|news| news.try_recv().ok()))
    }

    // whether others of the origin wait for an answer, which a page at rest gives nobody
    pub(super) fn is_wanted_by_others(&self) -> bool {
        let state = &self.service_worker;
        let mut held = state.held.borrow_mut();
        held.extend(state.news.iter().flat_map(Receiver::try_iter));
        (held.iter()).any(|packet| matches!(packet.text("op"), "share" | "version"))
    }

    pub(super) fn pump_service_worker(&mut self) -> Result<usize, ScriptError> {
        if self.service_worker.line.is_none() {
            return Ok(0);
        }
        let mut heard = 0;
        while let Some(packet) = self.next_news() {
            heard += 1;
            if let Err(error) = self.take_news(packet) {
                self.report_exception(error);
            }
            self.drain_microtasks()?;
        }
        Ok(heard + self.send_port_messages())
    }

    pub(super) fn take_news(&mut self, packet: WorkerPacket) -> Result<(), ScriptError> {
        if packet.head["base"].is_string() {
            return self.database_news(packet);
        }
        if self.take_neighbor_news(&packet)? {
            return Ok(());
        }
        if let Some(ask) = packet.head["answer"].as_u64() {
            let outcome = match packet.head["error"].as_array().map(Vec::as_slice) {
                Some([name, message]) => {
                    let message = message.as_str().unwrap_or_default();
                    PromiseOutcome::Rejected(match name.as_str().unwrap_or_default() {
                        "TypeError" => self.make_error("TypeError", message),
                        name => dom_exception(name, message),
                    })
                }
                _ => PromiseOutcome::Fulfilled(self.answer_value(&packet.head)?),
            };
            if let Some(promise) = self.service_worker.asked.remove(&ask) {
                self.settle_promise(&promise, outcome);
            }
            return Ok(());
        }
        match packet.text("news") {
            "registration" => {
                let id = packet.head["registration"]["id"]
                    .as_u64()
                    .unwrap_or_default();
                // one that script never asked for has no listeners
                if let Some(known) = self.service_worker.registrations.get(&id) {
                    let target = object_id(&known.object);
                    self.take_registration(&packet.head["registration"])?;
                    if packet.head["found"] == Json::Bool(true) {
                        self.fire(
                            ListenerTarget::Object(target),
                            "updatefound",
                            HostEventFields::default(),
                        )?;
                    }
                } else {
                    self.take_known_workers(&packet.head["registration"])?;
                }
            }
            "controller" => {
                self.take_controller(&packet.head);
                if let Some(container) = self.service_workers.as_ref().map(object_id) {
                    self.fire(
                        ListenerTarget::Object(container),
                        "controllerchange",
                        HostEventFields::default(),
                    )?;
                }
            }
            "message" => match self.service_worker.started {
                true => self.receive_from_worker(packet)?,
                false => self.service_worker.waiting.push(packet),
            },
            "port" => {
                let name = packet.text("port").to_string();
                if packet.head["closed"] == Json::Bool(true) {
                    self.service_worker.ports.remove(&name);
                } else if let Some((_, from)) = self.service_worker.ports.get(&name) {
                    let from = from.clone();
                    let message = self
                        .unpack_message(&packet, from)
                        .map_err(|error| runtime_error(error.to_string()))?;
                    if let Some((bridged, _)) = self.service_worker.ports.get(&name) {
                        bridged.give(message);
                    }
                    self.pump_ports()?;
                }
            }
            "console" => {
                self.push_console_entry("error", packet.text("message").to_string());
            }
            "navigate" => {
                self.request_location_navigation(packet.text("url").to_string(), false)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn answer_value(&mut self, head: &Json) -> Result<Value, ScriptError> {
        if let Some(clients) = head["clients"].as_array() {
            let clients = clients.iter().map(|client| self.client_object(client));
            return Ok(Self::frozen_array(clients.collect()));
        }
        if let Some(registrations) = head["registrations"].as_array() {
            let mut objects = Vec::new();
            for shown in registrations {
                objects.push(self.take_registration(shown)?);
            }
            return Ok(Self::frozen_array(objects));
        }
        if head["registration"].is_object() {
            return self.take_registration(&head["registration"]);
        }
        if head["client"].is_object() {
            return Ok(self.client_object(&head["client"]));
        }
        if head["locks"].is_object() {
            return Ok(self.lock_list(&head["locks"]));
        }
        if let Some(preload) = head["preload"].as_object() {
            return Ok(plain_object([
                (
                    "enabled".to_string(),
                    Value::Bool(preload["enabled"] == Json::Bool(true)),
                ),
                ("headerValue".to_string(), text(&preload["header"])),
            ]));
        }
        Ok(match &head["value"] {
            Json::Bool(flag) => Value::Bool(*flag),
            Json::String(text) if text == "null" => Value::Null,
            _ => Value::Undefined,
        })
    }
}
