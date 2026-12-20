use super::object::{Property, Slot};
use super::reflect::ProxyData;
use super::*;

struct FrameSource {
    srcdoc: Option<String>,
    src: String,
    opaque: bool,
}

impl FrameSource {
    fn url(&self) -> &'static str {
        if self.srcdoc.is_some() {
            "about:srcdoc"
        } else {
            "about:blank"
        }
    }
}

pub(super) struct FrameWindow {
    pub(super) window: ObjectHandle,
    pub(super) inner: ObjectHandle,
    connection: u32,
    target: u32,
    url: &'static str,
    loaded_at: u64,
    document: Option<ElementHandle>,
}

#[derive(Clone, Copy)]
pub(super) enum FrameMethod {
    Get(NodeId, u32),
    Set(NodeId, u32),
    Post(NodeId, u32),
    Load(NodeId, u32),
}

impl ScriptRuntime {
    pub(crate) fn load_document_frames(&mut self) {
        if self.document.borrow().has_iframes {
            let _heap = heap::enter(self.heap_id);
            self.prepare_frame_trees(&[self.document_node()]);
        }
    }

    pub(super) fn prepare_frame_trees(&mut self, roots: &[NodeId]) {
        let mut frames = Vec::new();
        {
            let document = self.document.borrow();
            for &root in roots {
                document.walk_subtree(root, |node| {
                    if document.element(node).is_some_and(|el| {
                        el.name == "iframe" && el.namespace == crate::dom::Namespace::Html
                    }) && !document.frame_hosts.contains(&node)
                        && document.is_connected(node)
                    {
                        frames.push(node);
                    }
                    true
                });
            }
        }
        for node in frames {
            if let Err(error) = self.navigate_frame(node) {
                self.report(error.to_string());
            }
        }
    }

    pub(super) fn frame_source_changed(&mut self, owner: NodeId, name: &str) {
        {
            let doc = self.document.borrow();
            if !doc.frame_hosts.contains(&owner)
                || (name.eq_ignore_ascii_case("src") && doc.attribute(owner, "srcdoc").is_some())
            {
                return;
            }
        }
        if let Err(error) = self.navigate_frame(owner) {
            self.report(error.to_string());
        }
    }

    fn discard_frame(&mut self, owner: NodeId) {
        if let Some(frame) = self.frame_windows.remove(&owner) {
            let id = frame.target;
            self.held_targets.remove(&id);
            self.event_targets.remove(&id);
            self.event_listeners.remove(&ListenerTarget::Object(id));
        }
    }

    pub(super) fn discard_detached_frames(&mut self) {
        if self.frame_windows.is_empty() {
            return;
        }
        let detached: Vec<_> = {
            let document = self.document.borrow();
            self.frame_windows
                .keys()
                .copied()
                .filter(|node| !document.frame_hosts.contains(node))
                .collect()
        };
        for owner in detached {
            self.discard_frame(owner);
        }
    }

    pub(super) fn frame_by_target(&self, id: u32) -> Option<&FrameWindow> {
        self.frame_windows.values().find(|frame| frame.target == id)
    }

    fn frame_source(&self, owner: NodeId) -> FrameSource {
        let document = self.document.borrow();
        let sandbox = document.attribute(owner, "sandbox").is_some_and(|tokens| {
            !tokens
                .split_ascii_whitespace()
                .any(|token| token.eq_ignore_ascii_case("allow-same-origin"))
        });
        let srcdoc = document.attribute(owner, "srcdoc").map(str::to_owned);
        let src = if srcdoc.is_some() {
            String::new()
        } else {
            document
                .attribute(owner, "src")
                .unwrap_or_default()
                .trim()
                .to_owned()
        };
        let foreign = !src.is_empty()
            && !src.eq_ignore_ascii_case("about:blank")
            && self.resolve_document_url(&src).is_none_or(|url| {
                !matches!(url.scheme(), "http" | "https")
                    || url.origin() != self.location.borrow().origin()
            });
        FrameSource {
            srcdoc,
            src,
            opaque: sandbox || foreign,
        }
    }

    fn new_frame_proxy(&mut self, owner: NodeId, connection: u32) -> ObjectHandle {
        let handler = self.object_from_entries(vec![
            (
                "get".into(),
                self.native_function(Native::Frame(FrameMethod::Get(owner, connection)), "get", 3),
            ),
            (
                "set".into(),
                self.native_function(Native::Frame(FrameMethod::Set(owner, connection)), "set", 4),
            ),
        ]);
        let target = new_object(JsObject::with_prototype(
            Some(self.intrinsics.dom.prototype("Window")),
            ObjectClass::Ordinary,
        ));
        self.has_proxies = true;
        let proxy = Rc::new(ProxyData {
            target: RefCell::new(Some(Value::Object(target))),
            handler: RefCell::new(Some(handler)),
            callable: false,
            constructor: false,
        });
        new_object(JsObject::with_prototype(None, ObjectClass::Proxy(proxy)))
    }

    fn navigate_frame(&mut self, owner: NodeId) -> Result<(), ScriptError> {
        // sandbox flags are fixed for the lifetime of the loaded document
        let retained = self.document.borrow_mut().frame_hosts.remove(&owner);
        let source = self.frame_source(owner);
        let previous = self
            .frame_windows
            .get(&owner)
            .filter(|_| retained)
            .map(|frame| (frame.connection, frame.window.clone()));
        self.discard_frame(owner);
        let document = if source.opaque {
            None
        } else {
            let root = self
                .document
                .borrow_mut()
                .parse_document(source.srcdoc.as_deref().unwrap_or_default(), true)
                .map_err(|error| runtime_error(error.to_string()))?;
            Some(self.node_handle(root))
        };
        let inner = self.new_event_target(self.intrinsics.dom.prototype("Window"));
        let ObjectClass::EventTarget(id) = inner.borrow().class else {
            unreachable!()
        };
        let (connection, window) =
            previous.unwrap_or_else(|| (id, self.new_frame_proxy(owner, id)));
        let mut global = inner.borrow_mut();
        let mut define = |name: &str, value: Value| {
            global.define(
                name.into(),
                Property {
                    slot: Slot::Data(value),
                    writable: false,
                    enumerable: true,
                    configurable: false,
                },
            );
        };
        define(
            "postMessage",
            self.native_function(
                Native::Frame(FrameMethod::Post(owner, id)),
                "postMessage",
                1,
            ),
        );
        if let Some(root) = &document {
            define("document", Value::Element(root.clone()));
            define(
                "origin",
                Value::String(self.location.borrow().origin().into()),
            );
            define(
                "location",
                self.object_from_entries(vec![
                    ("href".into(), Value::String(source.url().into())),
                    ("protocol".into(), Value::String("about:".into())),
                    ("origin".into(), Value::String("null".into())),
                ]),
            );
            let crypto = self.object_from_entries(vec![
                (
                    "getRandomValues".into(),
                    Value::builtin(Builtin::CryptoGetRandomValues),
                ),
                (
                    "randomUUID".into(),
                    Value::builtin(Builtin::CryptoRandomUuid),
                ),
                ("subtle".into(), Value::SubtleCrypto),
            ]);
            define("crypto", self.host_object(crypto, "Crypto"));
        }
        drop(global);
        if source.src.is_empty() || source.src.eq_ignore_ascii_case("about:blank") {
            self.schedule_native_task(Native::Frame(FrameMethod::Load(owner, id)));
        }
        self.document.borrow_mut().frame_hosts.insert(owner);
        self.frame_windows.insert(
            owner,
            FrameWindow {
                window,
                inner,
                connection,
                target: id,
                url: source.url(),
                loaded_at: self.document.borrow().change_stamp(),
                document,
            },
        );
        Ok(())
    }

    pub(super) fn frame_content(
        &mut self,
        owner: NodeId,
        document: bool,
    ) -> Result<Value, ScriptError> {
        if !self.document.borrow().is_connected(owner) {
            return Ok(Value::Null);
        }
        if !self.document.borrow().frame_hosts.contains(&owner) {
            self.navigate_frame(owner)?;
        }
        let frame = &self.frame_windows[&owner];
        Ok(if document {
            frame.document.clone().map_or(Value::Null, Value::Element)
        } else {
            Value::Object(frame.window.clone())
        })
    }

    pub(crate) fn frame_paint_root(&self, owner: NodeId) -> Option<NodeId> {
        let frame = self.frame_windows.get(&owner)?;
        let root = frame.document.as_ref()?.id;
        if frame.url == "about:blank"
            && self
                .document
                .borrow()
                .unwritten_since(root, frame.loaded_at)
        {
            return None;
        }
        Some(root)
    }

    fn frame_owner(&self, root: NodeId) -> Option<NodeId> {
        self.frame_windows.iter().find_map(|(&owner, frame)| {
            (self.document.borrow().frame_hosts.contains(&owner)
                && frame
                    .document
                    .as_ref()
                    .is_some_and(|handle| handle.id == root))
            .then_some(owner)
        })
    }

    pub(super) fn document_view(&self, root: NodeId) -> Value {
        self.frame_owner(root).map_or(Value::Null, |owner| {
            Value::Object(self.frame_windows[&owner].window.clone())
        })
    }

    pub(super) fn parsed_document_url(&self, root: NodeId) -> Value {
        let url = self.frame_owner(root).map_or_else(
            || self.location.borrow().to_string(),
            |owner| self.frame_windows[&owner].url.to_string(),
        );
        Value::String(url.into())
    }

    pub(super) fn connected_to_document(&self, node: NodeId) -> bool {
        let doc = self.document.borrow();
        matches!(
            doc.kind(doc.shadow_including_root(node)),
            Some(crate::dom::NodeKind::Document)
        )
    }

    pub(super) fn frame_target(&self, object: &ObjectHandle) -> Option<u32> {
        self.frame_windows
            .values()
            .find(|frame| frame.window == *object && frame.document.is_some())
            .map(|frame| frame.target)
    }

    pub(super) fn live_frame_target(&self, owner: NodeId, id: u32) -> bool {
        self.document.borrow().frame_hosts.contains(&owner)
            && self
                .frame_windows
                .get(&owner)
                .is_some_and(|frame| frame.target == id && frame.document.is_some())
    }

    pub(super) fn call_frame_method(
        &mut self,
        method: FrameMethod,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        let (owner, connection) = match method {
            FrameMethod::Load(owner, id) => {
                if self.document.borrow().frame_hosts.contains(&owner)
                    && self
                        .frame_windows
                        .get(&owner)
                        .is_some_and(|frame| frame.target == id)
                {
                    self.dispatch_event(owner, "load")?;
                }
                return Ok(Value::Undefined);
            }
            FrameMethod::Get(owner, id) | FrameMethod::Set(owner, id) => (owner, id),
            FrameMethod::Post(owner, id) => {
                if !self.live_frame_target(owner, id) {
                    return Ok(Value::Undefined);
                }
                return self.post_window_message(&arguments, Some((owner, id)));
            }
        };
        let key = match &arguments[1] {
            Value::String(key) | Value::Symbol(key) => key.to_string(),
            _ => return Ok(Value::Undefined),
        };
        let get = matches!(method, FrameMethod::Get(..));
        let closed = !self.document.borrow().frame_hosts.contains(&owner)
            || self
                .frame_windows
                .get(&owner)
                .is_none_or(|frame| frame.connection != connection);
        if get && key == "closed" {
            return Ok(Value::Bool(closed));
        }
        if closed {
            return Ok(if get {
                Value::Undefined
            } else {
                Value::Bool(false)
            });
        }
        let frame = &self.frame_windows[&owner];
        let inner = Value::Object(frame.inner.clone());
        if get {
            match key.as_str() {
                "window" | "self" | "frames" => return Ok(Value::Object(frame.window.clone())),
                "parent" | "top" => return Ok(Value::Window),
                "length" => return Ok(Value::Number(0.0)),
                "opener" => return Ok(Value::Null),
                "postMessage" => return self.get_property(&inner, &key),
                "then" if frame.document.is_none() => return Ok(Value::Undefined),
                _ => {}
            }
        }
        if frame.document.is_none() {
            return Err(self.throw_value(dom_exception(
                "SecurityError",
                "Blocked access to a cross-origin frame.",
            )));
        }
        if get {
            match key.as_str() {
                "globalThis" => Ok(Value::Object(frame.window.clone())),
                "frameElement" => Ok(self.node_value(owner)),
                _ => self.get_property(&inner, &key),
            }
        } else {
            self.set_property(&inner, &key, arguments[2].clone(), false)?;
            Ok(Value::Bool(true))
        }
    }
}
