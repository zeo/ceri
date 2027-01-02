// the on* event handler attributes of the event targets that aren't nodes or the window
use super::object::{ObjectHandle, PRIVATE_PREFIX, Property, Slot};
use super::realm::{Builder, Native};
use super::{HashMap, ScriptError, ScriptRuntime, Value};

pub(super) type HandlerPrototypes = HashMap<&'static str, ObjectHandle>;

const HANDLERS: &[(&str, &[&str])] = &[
    ("AbortSignal", &["onabort"]),
    ("TaskSignal", &["onprioritychange"]),
    ("Animation", &["onfinish", "oncancel", "onremove"]),
    ("AudioContext", &["onerror", "onsinkchange"]),
    ("AudioDecoder", &["ondequeue"]),
    ("AudioEncoder", &["ondequeue"]),
    ("AudioScheduledSourceNode", &["onended"]),
    ("AudioWorkletNode", &["onprocessorerror"]),
    ("ScriptProcessorNode", &["onaudioprocess"]),
    ("BaseAudioContext", &["onstatechange"]),
    ("BroadcastChannel", &["onmessage", "onmessageerror"]),
    ("CloseWatcher", &["oncancel", "onclose"]),
    ("CookieStore", &["onchange"]),
    ("EventSource", &["onopen", "onmessage", "onerror"]),
    (
        "FileReader",
        &[
            "onloadstart",
            "onprogress",
            "onload",
            "onabort",
            "onerror",
            "onloadend",
        ],
    ),
    (
        "FontFaceSet",
        &["onloading", "onloadingdone", "onloadingerror"],
    ),
    ("MediaDevices", &["ondevicechange"]),
    ("NetworkInformation", &["onchange"]),
    (
        "IDBDatabase",
        &["onabort", "onclose", "onerror", "onversionchange"],
    ),
    ("IDBOpenDBRequest", &["onblocked", "onupgradeneeded"]),
    ("IDBRequest", &["onsuccess", "onerror"]),
    ("IDBTransaction", &["onabort", "oncomplete", "onerror"]),
    ("MediaQueryList", &["onchange"]),
    (
        "MediaRecorder",
        &[
            "onstart",
            "onstop",
            "ondataavailable",
            "onpause",
            "onresume",
            "onerror",
        ],
    ),
    (
        "MediaSource",
        &["onsourceopen", "onsourceended", "onsourceclose"],
    ),
    (
        "MediaStream",
        &["onaddtrack", "onremovetrack", "onactive", "oninactive"],
    ),
    ("MediaStreamTrack", &["onmute", "onunmute", "onended"]),
    ("MessagePort", &["onmessage", "onmessageerror"]),
    (
        "Navigation",
        &[
            "onnavigate",
            "onnavigatesuccess",
            "onnavigateerror",
            "oncurrententrychange",
        ],
    ),
    ("NavigationHistoryEntry", &["ondispose"]),
    ("Notification", &["onclick", "onshow", "onerror", "onclose"]),
    ("OfflineAudioContext", &["oncomplete"]),
    ("OffscreenCanvas", &["oncontextlost", "oncontextrestored"]),
    ("Performance", &["onresourcetimingbufferfull"]),
    ("PermissionStatus", &["onchange"]),
    ("PictureInPictureWindow", &["onresize"]),
    ("WakeLockSentinel", &["onrelease"]),
    ("Screen", &["onchange"]),
    ("ScreenOrientation", &["onchange"]),
    ("ServiceWorker", &["onerror", "onstatechange"]),
    (
        "ServiceWorkerContainer",
        &["oncontrollerchange", "onmessage", "onmessageerror"],
    ),
    ("ServiceWorkerRegistration", &["onupdatefound"]),
    ("SharedWorker", &["onerror"]),
    (
        "SourceBuffer",
        &[
            "onupdatestart",
            "onupdate",
            "onupdateend",
            "onerror",
            "onabort",
        ],
    ),
    (
        "SourceBufferList",
        &["onaddsourcebuffer", "onremovesourcebuffer"],
    ),
    ("TextTrack", &["oncuechange"]),
    ("TextTrackCue", &["onenter", "onexit"]),
    (
        "TextTrackList",
        &["onchange", "onaddtrack", "onremovetrack"],
    ),
    ("VideoDecoder", &["ondequeue"]),
    ("VideoEncoder", &["ondequeue"]),
    ("VisualViewport", &["onresize", "onscroll", "onscrollend"]),
    ("WebSocket", &["onopen", "onerror", "onclose", "onmessage"]),
    ("Worker", &["onmessage", "onerror"]),
    ("XMLHttpRequest", &["onreadystatechange"]),
    (
        "XMLHttpRequestEventTarget",
        &[
            "onloadstart",
            "onprogress",
            "onabort",
            "onerror",
            "onload",
            "ontimeout",
            "onloadend",
        ],
    ),
];

// gives the prototype of every listed interface this build has its accessors
pub(super) fn define(
    build: &Builder,
    globals: &[(&'static str, Value)],
    hosts: &HashMap<&'static str, ObjectHandle>,
) -> HandlerPrototypes {
    let mut prototypes = HandlerPrototypes::default();
    for &(interface, names) in HANDLERS {
        let constructor = globals.iter().find_map(|(name, value)| match value {
            Value::Object(object) if *name == interface => Some(object),
            _ => None,
        });
        let prototype = match constructor.map(|object| object.borrow().get("prototype").cloned()) {
            Some(Some(Value::Object(prototype))) => Some(prototype),
            _ => hosts.get(interface).cloned(),
        };
        let Some(prototype) = prototype else {
            continue;
        };
        for &name in names {
            let get = build.function(
                Native::HandlerGetter(interface, name),
                &format!("get {name}"),
                0,
            );
            let set = build.function(
                Native::HandlerSetter(interface, name),
                &format!("set {name}"),
                1,
            );
            prototype.borrow_mut().define(
                name.to_string(),
                Property {
                    slot: Slot::accessor(Some(Value::Object(get)), Some(Value::Object(set))),
                    enumerable: true,
                    writable: false,
                    configurable: true,
                },
            );
        }
        prototypes.insert(interface, prototype);
    }
    prototypes
}

// where an event target object keeps the handler script gave it
pub(super) fn handler_key(event: &str) -> String {
    format!("{PRIVATE_PREFIX}on{event}")
}

impl ScriptRuntime {
    pub(super) fn implements(&self, value: &Value, interface: &str) -> bool {
        let mut prototype = self.prototype_of(value);
        while let Some(current) = prototype {
            if self.is_any_realms(&current, |realm| realm.handlers.get(interface)) {
                return true;
            }
            prototype = current.borrow().prototype.clone();
        }
        false
    }

    pub(super) fn handler_attribute(
        &mut self,
        this: &Value,
        interface: &str,
        name: &str,
    ) -> Result<Value, ScriptError> {
        let this = this.resolve();
        if !self.implements(&this, interface) {
            return Err(self.type_error("Illegal invocation"));
        }
        match self.listener_target(&this) {
            Some(target) => Ok(self.event_handler(target, super::events::handled_event(name))),
            None if matches!(this, Value::Object(_)) => Err(self.type_error("Illegal invocation")),
            None => self.get_property(&this, name),
        }
    }

    pub(super) fn set_handler_attribute(
        &mut self,
        this: &Value,
        interface: &str,
        name: &str,
        value: Value,
    ) -> Result<Value, ScriptError> {
        let this = this.resolve();
        if !self.implements(&this, interface) {
            return Err(self.type_error("Illegal invocation"));
        }
        match self.listener_target(&this) {
            Some(target) => {
                self.set_event_handler(target, super::events::handled_event(name), value)
            }
            None if matches!(this, Value::Object(_)) => {
                return Err(self.type_error("Illegal invocation"));
            }
            None => self.set_property(&this, name, value, false)?,
        }
        Ok(Value::Undefined)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dom::Document;
    use std::{cell::RefCell, rc::Rc};

    fn run(source: &str) -> Vec<String> {
        let document = Document::parse("<!DOCTYPE html><body></body>").unwrap();
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
        runtime.evaluate_script(source).unwrap();
        runtime.advance_time(50).unwrap();
        runtime.logs().to_vec()
    }

    #[test]
    fn every_listed_interface_has_enumerable_handler_accessors() {
        let listed = HANDLERS
            .iter()
            .filter(|(interface, _)| {
                cfg!(feature = "media")
                    || !matches!(
                        *interface,
                        "MediaSource" | "SourceBuffer" | "SourceBufferList"
                    )
            })
            .flat_map(|(interface, names)| {
                names.iter().map(move |name| format!("{interface}.{name}"))
            })
            .collect::<Vec<_>>()
            .join(",");
        let logs = run(&format!(
            r#"
            const wrong = "{listed}".split(",").filter(entry => {{
                const [name, key] = entry.split(".");
                const prototype = globalThis[name]?.prototype;
                const accessor = prototype && Object.getOwnPropertyDescriptor(prototype, key);
                if (!accessor?.get || accessor.set.name !== "set " + key) return true;
                try {{ accessor.get.call({{}}); }} catch (error) {{
                    return !(error instanceof TypeError && accessor.enumerable && accessor.configurable);
                }}
                return true;
            }});
            console.log(wrong.join());
            "#
        ));
        assert_eq!(logs, [""]);
    }

    #[test]
    fn a_handler_attribute_takes_objects_and_keeps_its_place_among_the_listeners() {
        let logs = run(r#"
            const seen = [];
            const xhr = new XMLHttpRequest();
            seen.push(xhr.onload, "onload" in xhr, Object.keys(xhr).length);
            xhr.onload = 5;
            const object = {};
            xhr.onerror = object;
            seen.push(xhr.onload, xhr.onerror === object, Object.keys(xhr).length);
            xhr.dispatchEvent(new Event("error"));

            const order = [];
            xhr.addEventListener("load", () => order.push("before"));
            xhr.onload = () => order.push("old");
            xhr.addEventListener("load", () => order.push("after"));
            xhr.onload = () => order.push("new");
            xhr.dispatchEvent(new Event("load"));
            xhr.onload = null;
            xhr.dispatchEvent(new Event("load"));
            seen.push(order.join(" "));

            xhr.onabort = () => false;
            const cancelable = new Event("abort", { cancelable: true });
            seen.push(xhr.dispatchEvent(cancelable), cancelable.defaultPrevented);

            const plain = new EventTarget();
            plain.onping = () => seen.push("unlisted handler ran");
            plain.dispatchEvent(new Event("ping"));

            const wrapped = Object.getOwnPropertyDescriptor(XMLHttpRequestEventTarget.prototype, "ontimeout");
            Object.defineProperty(XMLHttpRequestEventTarget.prototype, "ontimeout", {
                configurable: true,
                get() { return wrapped.get.call(this); },
                set(handler) { wrapped.set.call(this, () => { seen.push("wrapped"); handler(); }); },
            });
            xhr.ontimeout = () => seen.push("timeout");
            xhr.dispatchEvent(new Event("timeout"));
            console.log(seen.map(String).join("|"));
        "#);
        assert_eq!(
            logs,
            ["null|true|0|null|true|0|before new after before after|false|true|wrapped|timeout"]
        );
    }

    #[test]
    fn an_abort_signal_is_an_event_target_like_any_other() {
        assert_eq!(
            run(r#"
                const controller = new AbortController(), signal = controller.signal, said = [];
                const both = () => said.push("both");
                signal.addEventListener("abort", () => said.push("first"));
                signal.onabort = event => said.push(event.target === signal, event.isTrusted);
                signal.addEventListener("abort", both);
                signal.addEventListener("abort", both);
                signal.addEventListener("abort", { handleEvent() { said.push(this !== signal); } });
                signal.addEventListener("tick", event => said.push(event.type), { once: true });
                signal.dispatchEvent(new Event("tick"));
                signal.dispatchEvent(new Event("tick"));
                const nested = AbortSignal.any([AbortSignal.any([signal])]);
                signal.addEventListener("abort", () => said.push(nested.aborted, nested.reason));
                nested.onabort = () => said.push("nested");
                controller.abort("why");
                controller.abort("again");
                signal.mine = 1;
                console.log(said.join(), signal.mine, signal instanceof EventTarget);
            "#),
            ["tick,first,true,true,both,true,true,why,nested 1 true"]
        );
    }

    #[test]
    fn listener_methods_need_a_callback_argument() {
        assert_eq!(
            run(r#"
                for (const method of ["addEventListener", "removeEventListener"]) {
                    try { new EventTarget()[method]("x"); } catch (error) { console.log(error.message); }
                    new EventTarget()[method]("x", undefined);
                }
            "#),
            ["addEventListener", "removeEventListener"].map(|method| format!(
                "Failed to execute '{method}' on 'EventTarget': 2 arguments required, but only 1 present."
            ))
        );
    }

    #[test]
    fn handlers_of_signals_workers_and_ports_are_accessors_too() {
        let logs = run(r#"
            const seen = [];
            const controller = new AbortController();
            const signal = controller.signal;
            seen.push(signal.onabort, Object.keys(signal).length);
            signal.onabort = event => seen.push(event.type);
            seen.push(typeof signal.onabort);
            controller.abort();
            const { port1, port2 } = new MessageChannel();
            port1.onmessage = event => { seen.push(event.data); console.log(seen.map(String).join("|")); };
            port2.postMessage("hello");
            const worker = new Worker(URL.createObjectURL(new Blob(["postMessage('hi')"])));
            seen.push(worker.onmessage, Object.keys(worker).length);
            worker.onmessage = 5;
            seen.push(worker.onmessage);
            const get = Object.getOwnPropertyDescriptor(Worker.prototype, "onerror").get;
            worker.onerror = () => {};
            seen.push(typeof get.call(worker));
            worker.terminate();
        "#);
        assert_eq!(logs, ["null|0|function|abort|null|0|null|function|hello"]);
    }

    #[test]
    fn a_target_kept_only_by_its_own_handler_is_collected() {
        let document = Document::parse("<!DOCTYPE html><body></body>").unwrap();
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
        runtime
            .evaluate_script(
                r#"
                for (let i = 0; i < 50; i++) {
                    const xhr = new XMLHttpRequest();
                    xhr.onload = () => xhr;
                }
                "#,
            )
            .unwrap();
        runtime.collect_garbage();
        runtime.prune_event_targets();
        assert!(
            runtime.event_targets.len() < 40,
            "{}",
            runtime.event_targets.len()
        );
    }
}
