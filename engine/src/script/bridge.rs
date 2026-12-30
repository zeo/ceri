// window.ceri: invoke() sends a command to the host and settles when the host replies,
// listen() hears events the host emits, emit() sends one the other way

use super::object::{JsObject, Property, Shape, Slot};
use super::operations::plain_object;
use super::*;
use crate::bridge::{
    Capabilities, CommandCall, CommandError, CommandReply, CommandResult, CommandRouter, Waker,
};
use std::sync::mpsc::{Receiver, Sender, channel};

type Request = (String, Option<Vec<u8>>, Vec<(String, String)>);

// what a page's window.ceri talks to
#[derive(Clone)]
pub struct HostBridge {
    pub(crate) router: Rc<dyn CommandRouter>,
    pub(crate) capabilities: Rc<Capabilities>,
    pub(crate) window: String,
}

impl HostBridge {
    pub fn new(
        router: Rc<dyn CommandRouter>,
        capabilities: Capabilities,
        window: impl Into<String>,
    ) -> Self {
        Self {
            router,
            capabilities: Rc::new(capabilities),
            window: window.into(),
        }
    }
}

pub(super) struct BridgeState {
    bridge: HostBridge,
    origin: String,
    waker: Option<Waker>,
    sender: Sender<CommandResult>,
    receiver: Receiver<CommandResult>,
    pending: HashMap<u64, (PromiseHandle, usize)>,
    storage_bytes: Option<Arc<std::sync::atomic::AtomicUsize>>,
    next_id: u64,
    listeners: Vec<(u64, String, Value)>,
    object: RefCell<Option<Value>>,
}

impl BridgeState {
    // the app's events are for the pages its grants name, not for whatever else gets shown here
    pub(super) fn pending(&self) -> bool {
        !self.pending.is_empty()
    }

    pub(super) fn trusts_page(&self) -> bool {
        (self.bridge.capabilities).reaches(&self.bridge.window, &self.origin)
    }

    pub(super) fn trace(&self, tracer: &mut super::heap::Tracer) {
        for (promise, _) in self.pending.values() {
            tracer.trace_promise(promise);
        }
        for (_, _, listener) in &self.listeners {
            tracer.trace_value(listener);
        }
        if let Some(object) = &*self.object.borrow() {
            tracer.trace_value(object);
        }
    }

    pub(super) fn permits(&self, command: &str) -> bool {
        self.bridge
            .capabilities
            .permits(&self.bridge.window, &self.origin, command)
    }

    pub(super) fn abort_extension_fetch(&self, id: u32) {
        self.bridge
            .router
            .event(&self.bridge.window, "network.abort", &id.to_string());
    }

    // a call the engine makes for the page, answered through reply
    pub(super) fn send(&self, command: &str, payload: String, reply: CommandReply) {
        let call = CommandCall {
            window: self.bridge.window.clone(),
            origin: self.origin.clone(),
            command: command.to_string(),
            payload,
            body: None,
            headers: Vec::new(),
        };
        self.bridge
            .router
            .invoke(call, reply.with_waker(self.waker.clone()));
    }
}

impl ScriptRuntime {
    pub(crate) fn set_host_bridge(
        &mut self,
        bridge: HostBridge,
        origin: String,
        waker: Option<Waker>,
    ) {
        let (sender, receiver) = channel();
        let state = Some(Box::new(BridgeState {
            bridge,
            origin,
            waker,
            sender,
            receiver,
            pending: HashMap::default(),
            storage_bytes: self.is_extension().then(Arc::default),
            next_id: 0,
            listeners: Vec::new(),
            object: RefCell::new(None),
        }));
        if self.is_content_script && self.active_realm != 0 {
            self.content_connections
                .get_mut(&self.active_realm)
                .expect("frame client")
                .bridge = state;
        } else {
            self.bridge = state;
        }
    }

    fn command_bridge(&self) -> Option<&BridgeState> {
        if self.is_content_script && self.active_realm != 0 {
            self.content_connections
                .get(&self.active_realm)?
                .bridge
                .as_deref()
        } else {
            self.bridge.as_deref()
        }
    }

    fn command_bridge_mut(&mut self) -> Option<&mut BridgeState> {
        if self.is_content_script && self.active_realm != 0 {
            self.content_connections
                .get_mut(&self.active_realm)?
                .bridge
                .as_deref_mut()
        } else {
            self.bridge.as_deref_mut()
        }
    }

    // one object for the page's lifetime, so window.ceri === window.ceri
    pub(super) fn ceri_object(&self) -> Value {
        if self.is_extension() {
            return Value::Undefined;
        }
        let Some(state) = self.command_bridge() else {
            return Value::Undefined;
        };
        if let Some(object) = state.object.borrow().as_ref() {
            return object.clone();
        }
        let object = plain_object([
            ("invoke".to_string(), Value::builtin(Builtin::CeriInvoke)),
            ("listen".to_string(), Value::builtin(Builtin::CeriListen)),
            ("emit".to_string(), Value::builtin(Builtin::CeriEmit)),
            (
                "windowLabel".to_string(),
                Value::String(state.bridge.window.clone().into()),
            ),
        ]);
        state.object.replace(Some(object.clone()));
        object
    }

    fn bridge_error(&self, error: &CommandError) -> Value {
        let value = self.make_error("Error", &error.message);
        if let Value::Object(object) = &value {
            let mut object = object.borrow_mut();
            object.define(
                "name".to_string(),
                Property::hidden(Value::String("CeriBridgeError".into())),
            );
            object.define(
                "code".to_string(),
                Property::data(Value::String(error.code.clone().into())),
            );
        }
        value
    }

    fn payload_text(&mut self, value: Option<&Value>) -> Result<String, ScriptError> {
        match value {
            None | Some(Value::Undefined) => Ok("{}".to_string()),
            Some(value) => self.json_text(value),
        }
    }

    // invoke(command, arguments, { headers }) as Tauri's invoke takes them
    fn invoke_request(&mut self, arguments: &[Value]) -> Result<Request, ScriptError> {
        if self.is_extension() {
            return Ok((self.payload_text(arguments.get(1))?, None, Vec::new()));
        }
        let body = match arguments.get(1).map(Value::resolve) {
            Some(Value::Bytes(bytes)) => Some(bytes.borrow().to_vec()),
            Some(Value::TypedArray(array)) => Some(uint8_array_bytes(&array.borrow())),
            _ => None,
        };
        let payload = match body {
            Some(_) => "null".to_string(),
            None => self.payload_text(arguments.get(1))?,
        };
        let headers = match arguments.get(2).map(Value::resolve) {
            None | Some(Value::Undefined) => Value::Undefined,
            Some(options) => self.get_property(&options, "headers")?,
        };
        let headers = match headers {
            Value::Undefined => Vec::new(),
            headers => self
                .own_enumerable_entries(&headers)?
                .into_iter()
                .map(|(name, value)| (name.to_ascii_lowercase(), value.string_value()))
                .collect(),
        };
        Ok((payload, body, headers))
    }

    pub(super) fn ceri_invoke(&mut self, arguments: &[Value]) -> Result<Value, ScriptError> {
        let command = arguments
            .first()
            .map(Value::string_value)
            .unwrap_or_default();
        let (payload, body, headers) = match self.invoke_request(arguments) {
            Ok(request) => request,
            Err(error) => {
                let thrown = self.take_thrown(error);
                let message = self.thrown_message(&thrown);
                let error = CommandError::new("invalid-payload", message);
                return Ok(Value::Promise(
                    self.rejected_promise_value(self.bridge_error(&error)),
                ));
            }
        };
        let Some(state) = self.command_bridge_mut() else {
            let error = CommandError::new("bridge-unavailable", "the host bridge is unavailable");
            return Ok(Value::Promise(
                self.rejected_promise_value(self.bridge_error(&error)),
            ));
        };
        if !state
            .bridge
            .capabilities
            .permits(&state.bridge.window, &state.origin, &command)
        {
            let error = CommandError::new(
                "denied",
                format!(
                    "{command} is not allowed for window {} at {}",
                    state.bridge.window, state.origin
                ),
            );
            return Ok(Value::Promise(
                self.rejected_promise_value(self.bridge_error(&error)),
            ));
        }
        if state.storage_bytes.is_some()
            && (state.pending.len() >= 128
                || payload.len() + state.pending.values().map(|(_, size)| size).sum::<usize>()
                    > crate::bridge::STORAGE_QUEUE_BYTES)
        {
            return Ok(Value::Promise(
                self.rejected_promise("Too many pending extension requests"),
            ));
        }
        state.next_id += 1;
        let id = state.next_id;
        let promise = Self::pending_promise();
        state.pending.insert(id, (promise.clone(), payload.len()));
        let call = CommandCall {
            window: state.bridge.window.clone(),
            origin: state.origin.clone(),
            command,
            payload,
            body,
            headers,
        };
        let mut reply = CommandReply::new(id, state.sender.clone()).with_waker(state.waker.clone());
        reply.storage_bytes = state.storage_bytes.clone();
        let router = state.bridge.router.clone();
        router.invoke(call, reply);
        self.settle_command_replies()?;
        Ok(Value::Promise(promise))
    }

    // settles the promises of commands the host has answered
    pub(super) fn settle_command_replies(&mut self) -> Result<usize, ScriptError> {
        let mut settled = 0;
        loop {
            let Some(state) = self.command_bridge_mut() else {
                return Ok(settled);
            };
            let Ok((id, result)) = state.receiver.try_recv() else {
                return Ok(settled);
            };
            if let (Some(bytes), Ok(text)) = (&state.storage_bytes, &result) {
                bytes.fetch_sub(text.len(), std::sync::atomic::Ordering::Relaxed);
            }
            let Some((promise, _)) = state.pending.remove(&id) else {
                continue;
            };
            settled += 1;
            let outcome = match result {
                Ok(text) => match self.parse_json_str(&text) {
                    Ok(value) => PromiseOutcome::Fulfilled(value),
                    Err(error) => {
                        let thrown = self.take_thrown(error);
                        let message = self.thrown_message(&thrown);
                        PromiseOutcome::Rejected(
                            self.bridge_error(&CommandError::new("invalid-response", message)),
                        )
                    }
                },
                Err(error) => PromiseOutcome::Rejected(self.bridge_error(&error)),
            };
            self.settle_promise(&promise, outcome);
        }
    }

    pub(super) fn ceri_listen(&mut self, arguments: &[Value]) -> Result<Value, ScriptError> {
        let name = arguments
            .first()
            .map(Value::string_value)
            .unwrap_or_default();
        let callback = arguments.get(1).cloned().unwrap_or(Value::Undefined);
        if !is_callable(&callback) {
            return Err(self.type_error("ceri.listen requires a callback"));
        }
        let Some(state) = self.command_bridge_mut() else {
            let error = CommandError::new("bridge-unavailable", "the host bridge is unavailable");
            return Ok(Value::Promise(
                self.rejected_promise_value(self.bridge_error(&error)),
            ));
        };
        if !state.trusts_page() {
            let error = CommandError::new(
                "denied",
                format!(
                    "listen is not allowed for window {} at {}",
                    state.bridge.window, state.origin
                ),
            );
            return Ok(Value::Promise(
                self.rejected_promise_value(self.bridge_error(&error)),
            ));
        }
        state.next_id += 1;
        let id = state.next_id;
        state.listeners.push((id, name, callback));
        Ok(Value::Promise(self.fulfilled_promise(Value::builtin(
            Builtin::CeriUnlisten(id),
        ))))
    }

    pub(super) fn ceri_unlisten(&mut self, id: u64) {
        if let Some(state) = self.command_bridge_mut() {
            state.listeners.retain(|(listener, _, _)| *listener != id);
        }
    }

    pub(super) fn ceri_emit(&mut self, arguments: &[Value]) -> Result<Value, ScriptError> {
        let name = arguments
            .first()
            .map(Value::string_value)
            .unwrap_or_default();
        let payload = self.payload_text(arguments.get(1))?;
        let Some(state) = self.command_bridge().filter(|state| state.trusts_page()) else {
            return Ok(Value::Promise(self.fulfilled_promise(Value::Undefined)));
        };
        let router = state.bridge.router.clone();
        let window = state.bridge.window.clone();
        router.event(&window, &name, &payload);
        Ok(Value::Promise(self.fulfilled_promise(Value::Undefined)))
    }

    // an event from the host reaches the page's listeners for its name as { event, payload }
    pub fn dispatch_host_event(&mut self, name: &str, payload: &str) -> Result<usize, ScriptError> {
        let _heap = super::heap::enter(self.heap_id);
        let _profile = crate::profile::scope("script: host event");
        if self.is_extension() && name == "extension.database" {
            return self.database_notice(payload);
        }
        if name == super::broadcast::EXTENSION_EVENT
            && (self.extension_page || self.extension_scripts.is_some())
        {
            return self.receive_channel(payload);
        }
        if name == super::broadcast::RELAYED {
            return self.receive_broadcast(payload);
        }
        let mut single: Option<Value> = None;
        let mut many: Vec<Value> = Vec::new();
        if let Some(state) = self.command_bridge() {
            for (_, listened, callback) in &state.listeners {
                if listened == name {
                    if many.is_empty() {
                        if let Some(first) = single.take() {
                            many.push(first);
                            many.push(callback.clone());
                        } else {
                            single = Some(callback.clone());
                        }
                    } else {
                        many.push(callback.clone());
                    }
                }
            }
        }
        if single.is_none() && many.is_empty() {
            return Ok(0);
        }
        let payload = self.parse_json_str(payload)?;
        thread_local! {
            static EVENT_SHAPE: Rc<Shape> = Shape::from_keys(&["event", "payload"]);
        }
        let shape = EVENT_SHAPE.with(Rc::clone);
        let heap = unsafe { &*super::heap::heap_ptr(self.heap_id) };
        let event = Value::Object(heap.alloc_object_fast(JsObject::from_shape(
            shape,
            vec![
                Slot::Data(Value::String(JsStr::new(name))),
                Slot::Data(payload),
            ],
            Some(self.intrinsics.object_prototype.clone()),
        )));
        let delivered = if let Some(listener) = single {
            let outcome = match Self::simple_closure(&listener) {
                Some(closure) => {
                    self.call_simple_closure(&closure, &listener, Value::Undefined, &[event])
                }
                None => self.call(listener, vec![event]),
            };
            if let Err(error) = outcome {
                if self.extension_scripts.is_some() {
                    return Err(error);
                }
                let thrown = self.take_thrown(error);
                let message = self.thrown_message(&thrown);
                self.report(format!("uncaught error in a ceri listener: {message}"));
            }
            1
        } else {
            for listener in &many {
                let outcome = match Self::simple_closure(listener) {
                    Some(closure) => self.call_simple_closure(
                        &closure,
                        listener,
                        Value::Undefined,
                        std::slice::from_ref(&event),
                    ),
                    None => self.call(listener.clone(), vec![event.clone()]),
                };
                if let Err(error) = outcome {
                    if self.extension_scripts.is_some() {
                        return Err(error);
                    }
                    let thrown = self.take_thrown(error);
                    let message = self.thrown_message(&thrown);
                    self.report(format!("uncaught error in a ceri listener: {message}"));
                }
            }
            many.len()
        };
        self.drain_microtasks()?;
        Ok(delivered)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct NoopRouter;
    impl CommandRouter for NoopRouter {
        fn invoke(&self, _call: CommandCall, _reply: CommandReply) {}
    }

    #[test]
    fn host_events_deliver_non_orphan_json_and_isolate_errors() {
        let document = crate::dom::Document::parse("<p id='out'></p>").expect("doc");
        let document = Rc::new(RefCell::new(document));
        let mut rt = ScriptRuntime::new(document.clone());
        rt.set_host_bridge(
            HostBridge::new(
                Rc::new(NoopRouter),
                Capabilities::new(vec![crate::bridge::Grant {
                    windows: vec!["main".to_string()],
                    origins: vec!["https://app.ceri.invalid".to_string()],
                    commands: Vec::new(),
                }]),
                "main",
            ),
            "https://app.ceri.invalid".to_string(),
            None,
        );
        rt.execute(
            r#"
            let seen = [];
            window.ceri.listen("tick", (e) => {
                if (Object.getPrototypeOf(e) !== Object.prototype) throw new Error("ev proto");
                if (Object.getPrototypeOf(e.payload) !== Object.prototype) throw new Error("pl proto");
                if (e.payload.missing !== undefined) throw new Error("missing");
                seen.push(e.event + ":" + e.payload.n);
            });
            "#,
        )
        .expect("listen 1");
        assert_eq!(rt.dispatch_host_event("other", "{}").expect("0"), 0);
        for i in 0..25 {
            let delivered = rt
                .dispatch_host_event("tick", &format!(r#"{{"n":{i}}}"#))
                .expect("single");
            assert_eq!(delivered, 1);
        }
        rt.execute(
            r#"
            window.ceri.listen("tick", () => { throw new Error("boom"); });
            window.ceri.listen("tick", (e) => { seen.push("second:" + e.payload.n); });
            "#,
        )
        .expect("listen 2");
        assert_eq!(
            rt.dispatch_host_event("tick", r#"{"n":99}"#).expect("many"),
            3
        );
        rt.execute(r#"document.getElementById("out").textContent = seen.length + "|" + seen[seen.length - 1];"#)
            .expect("write out");
        let out = document.borrow().find_element_by_id("out").unwrap();
        assert_eq!(
            document.borrow().element_text_content(out).as_deref(),
            Some("27|second:99")
        );
    }
}
