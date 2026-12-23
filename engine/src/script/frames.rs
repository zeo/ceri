use super::object::{Property, Slot};
use super::reflect::ProxyData;
use super::*;

// how deep scripts may write scripts that write scripts, the limit Chromium has
const WRITE_DEPTH: usize = 20;

struct FrameSource {
    srcdoc: Option<String>,
    src: String,
    opaque: bool,
    scripts: bool,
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
    // made when something first needs it, as it costs the page its compiled code
    realm: Option<u16>,
    scripts: bool,
    load_pending: bool,
    // the scripts it was loaded with, until the load runs them
    markup_scripts: Vec<NodeId>,
    // how many scripts of what document.write has written so far have run
    written_scripts: usize,
}

// a script of a frame's markup while it runs, with what it writes, which goes in after it
pub(super) struct FrameScript {
    root: NodeId,
    node: NodeId,
    written: String,
}

#[derive(Clone, Copy)]
pub(super) enum FrameMethod {
    Get(NodeId, u32),
    Set(NodeId, u32),
    Has(NodeId, u32),
    Width(NodeId),
    Height(NodeId),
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
            if let Some((realm, document)) = frame.realm.zip(frame.document) {
                self.retire_realm(realm);
                self.quiet_document(document.id);
                self.move_wrappers(document.id, realm, 0);
            }
            self.orphan_recheck_at = 0;
        }
    }

    // drops the listeners of a frame's document, whose code would keep the frame's realm alive
    fn quiet_document(&mut self, root: NodeId) {
        let document = self.document.borrow();
        let stays = |target: &ListenerTarget| match target {
            ListenerTarget::Node(node) => document.shadow_including_root(*node) != root,
            _ => true,
        };
        self.event_listeners.retain(|target, _| stays(target));
        self.event_handlers.retain(|(target, _), _| stays(target));
        self.attribute_handlers
            .retain(|(node, _), _| stays(&ListenerTarget::Node(*node)));
    }

    // the code of a frame that is gone hears no more timers
    fn retire_realm(&mut self, realm: u16) {
        if let Some(extra) = &mut self.extra_realms[realm as usize - 1] {
            extra.retired = true;
        }
        let realms = self.realm_of_object.borrow();
        self.tasks.retain(|task| {
            !matches!(&task.callback, Value::Object(callback)
                if realms.get(callback) == Some(&realm))
        });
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
        let allows = |flag: &str| {
            document.attribute(owner, "sandbox").is_none_or(|tokens| {
                tokens
                    .split_ascii_whitespace()
                    .any(|token| token.eq_ignore_ascii_case(flag))
            })
        };
        let sandbox = !allows("allow-same-origin");
        let scripts = allows("allow-scripts");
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
            scripts,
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
            (
                "has".into(),
                self.native_function(Native::Frame(FrameMethod::Has(owner, connection)), "has", 2),
            ),
        ]);
        let target = self.closed_frame_target();
        self.has_proxies = true;
        let proxy = Rc::new(ProxyData {
            target: RefCell::new(Some(target)),
            handler: RefCell::new(Some(handler)),
            callable: false,
            constructor: false,
        });
        new_object(JsObject::with_prototype(None, ObjectClass::Proxy(proxy)))
    }

    // what the window of a frame the page may not look into stands before
    fn closed_frame_target(&self) -> Value {
        Value::Object(new_object(JsObject::with_prototype(
            Some(self.intrinsics.dom.prototype("Window")),
            ObjectClass::Ordinary,
        )))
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
        let target = match &document {
            Some(_) => Value::Object(inner.clone()),
            None => self.closed_frame_target(),
        };
        if let ObjectClass::Proxy(proxy) = &window.borrow().class {
            proxy.target.replace(Some(target));
        }
        let mut global = inner.borrow_mut();
        let mut define = |name: &str, value: Value| {
            global.define(
                name.into(),
                Property {
                    slot: Slot::Data(value),
                    writable: false,
                    enumerable: true,
                    configurable: true,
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
        let load_pending = source.src.is_empty() || source.src.eq_ignore_ascii_case("about:blank");
        if load_pending {
            self.schedule_native_task(Native::Frame(FrameMethod::Load(owner, id)));
        }
        self.document.borrow_mut().frame_hosts.insert(owner);
        let markup_scripts = document
            .as_ref()
            .map(|root| self.markup_scripts(root.id))
            .unwrap_or_default();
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
                realm: None,
                scripts: source.scripts,
                load_pending,
                markup_scripts,
                written_scripts: 0,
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

    fn frame_of_node(&self, node: NodeId) -> Option<NodeId> {
        if self.frame_windows.is_empty() {
            return None;
        }
        let root = self.document.borrow().shadow_including_root(node);
        self.frame_owner(root)
    }

    // the frame whose document a node is in, when that frame may run scripts
    pub(super) fn scripted_frame(&self, node: NodeId) -> Option<NodeId> {
        self.frame_of_node(node)
            .filter(|owner| self.frame_windows[owner].scripts)
    }

    // the realm a node's scripts run in, or none where they may not run
    pub(super) fn node_realm(&mut self, node: NodeId) -> Option<u16> {
        match self.frame_of_node(node) {
            Some(owner) if self.frame_windows[&owner].scripts => self.frame_realm(owner),
            Some(_) => None,
            None => Some(0),
        }
    }

    pub(super) fn script_policies(&self, node: NodeId) -> Rc<crate::csp::Policies> {
        let mut policies = self.content_security_policy();
        if self.frame_of_node(node).is_some() {
            let document = self.document.borrow();
            let root = document.shadow_including_root(node);
            for policy in document.snapshot_document(root).meta_policies() {
                Rc::make_mut(&mut policies).add(&policy);
            }
        }
        policies
    }

    pub(super) fn frame_target_of_root(&self, root: NodeId) -> Option<u32> {
        if self.frame_windows.is_empty() {
            return None;
        }
        self.frame_owner(root)
            .map(|owner| self.frame_windows[&owner].target)
    }

    pub(super) fn frame_body(&self, id: u32) -> Option<NodeId> {
        let root = self.frame_by_target(id)?.document.as_ref()?.id;
        self.document.borrow().body_of(root)
    }

    pub(super) fn frame_of_realm(&self, realm: u16) -> Option<(NodeId, u32)> {
        if realm == 0 {
            return None;
        }
        self.frame_windows
            .iter()
            .find(|(_, frame)| frame.realm == Some(realm))
            .map(|(&owner, frame)| (owner, frame.target))
    }

    pub(super) fn sender_window(&self, sender: Option<(NodeId, u32)>) -> Value {
        match sender {
            None => Value::Window,
            Some((owner, id)) if self.live_frame_target(owner, id) => {
                Value::Object(self.frame_windows[&owner].window.clone())
            }
            Some(_) => Value::Null,
        }
    }

    pub(super) fn is_frame_markup_script(&self, node: NodeId) -> bool {
        self.frame_script
            .as_ref()
            .is_some_and(|script| script.node == node)
    }

    fn frame_realm(&mut self, owner: NodeId) -> Option<u16> {
        let frame = self.frame_windows.get(&owner)?;
        frame.document.as_ref()?;
        if frame.realm.is_some() {
            return frame.realm;
        }
        let inner = frame.inner.clone();
        let window = Value::Object(frame.window.clone());
        self.with_realm(0, |runtime| {
            runtime.define_frame_members(owner, &inner, &window);
        });
        let realm = self.create_realm(&inner, window)?;
        let intrinsics = self.intrinsics_of(realm);
        intrinsics.hosts["Attr"]
            .borrow_mut()
            .set_prototype(Some(intrinsics.dom.prototype("Node")));
        intrinsics.hosts["VisualViewport"]
            .borrow_mut()
            .set_prototype(Some(intrinsics.dom.prototype("EventTarget")));
        let prototype = intrinsics.dom.prototype("Window");
        inner.borrow_mut().set_prototype(Some(prototype));
        let frame = self.frame_windows.get_mut(&owner)?;
        frame.realm = Some(realm);
        let root = frame.document.as_ref()?.id;
        self.move_wrappers(root, 0, realm);
        Some(realm)
    }

    // the page may hold nodes from before the document's realm was made, or after it ends
    fn move_wrappers(&self, root: NodeId, from: u16, to: u16) {
        let document = self.document.borrow();
        for (&node, handle) in self.node_handles.borrow().iter() {
            if document.shadow_including_root(node) != root {
                continue;
            }
            let interface = interfaces::interface_of(&document, node);
            let mut wrapper = handle.object.borrow_mut();
            let old = self.intrinsics_of(from).dom.prototype(interface);
            if wrapper.prototype_or(self.intrinsics_of(from)) == Some(old) {
                let flags = wrapper.jit_flags;
                wrapper.set_prototype(Some(self.intrinsics_of(to).dom.prototype(interface)));
                wrapper.jit_flags |= flags;
            }
        }
    }

    // the window members a frame has of its own, and those it has in common with the page
    fn define_frame_members(&mut self, owner: NodeId, inner: &ObjectHandle, window: &Value) {
        let mut members: Vec<(&str, Slot)> = Vec::new();
        for &name in realm::WINDOW_MEMBERS {
            let value = match name {
                "self" | "window" | "frames" => window.clone(),
                "frameElement" => self.node_value(owner),
                "name" => Value::String(
                    self.document
                        .borrow()
                        .attribute(owner, "name")
                        .unwrap_or_default()
                        .into(),
                ),
                "length" | "scrollX" | "scrollY" | "pageXOffset" | "pageYOffset" => {
                    Value::Number(0.0)
                }
                "innerWidth" | "innerHeight" => {
                    let (method, title) = if name == "innerWidth" {
                        (FrameMethod::Width(owner), "get innerWidth")
                    } else {
                        (FrameMethod::Height(owner), "get innerHeight")
                    };
                    let getter = self.native_function(Native::Frame(method), title, 0);
                    members.push((name, Slot::accessor(Some(getter), None)));
                    continue;
                }
                "status" => Value::String("".into()),
                // these would move the page instead of the frame
                "scroll" | "scrollTo" | "scrollBy" => Value::builtin(Builtin::WindowNoop),
                // and these would rewrite its address
                "history" | "navigation" | "event" => continue,
                _ => match self.member_window(name) {
                    Ok(value) => value,
                    Err(_) => continue,
                },
            };
            members.push((name, Slot::Data(value)));
        }
        for name in ["localStorage", "sessionStorage"] {
            if let Some(value) = self.global.borrow().get(name) {
                members.push((name, Slot::Data(value)));
            }
        }
        members.extend(interfaces::window_handlers().map(|name| (name, Slot::Data(Value::Null))));
        let mut global = inner.borrow_mut();
        for (name, slot) in members {
            if global.property(name).is_none() {
                global.define(
                    name.into(),
                    Property {
                        slot,
                        writable: true,
                        enumerable: true,
                        configurable: true,
                    },
                );
            }
        }
    }

    // whether a name a frame's window does not have yet comes with its realm
    fn comes_with_realm(&self, frame: &FrameWindow, key: &str) -> bool {
        frame.realm.is_none()
            && frame.inner.borrow().property(key).is_none()
            && (realm::WINDOW_MEMBERS.contains(&key)
                || matches!(key, "localStorage" | "sessionStorage")
                || interfaces::is_window_handler(key)
                || self.global.borrow().hidden.contains(key))
    }

    fn frame_is_loading(&self, root: NodeId, id: u32) -> bool {
        self.frame_target_of_root(root) == Some(id)
    }

    fn markup_scripts(&self, root: NodeId) -> Vec<NodeId> {
        let document = self.document.borrow();
        document
            .descendants(root)
            .filter(|&node| document.script_source(node).is_some())
            .collect()
    }

    // runs one script of a frame's markup to its end, then puts in what it wrote
    fn run_markup_script(
        &mut self,
        root: NodeId,
        node: NodeId,
        depth: usize,
    ) -> Result<(), ScriptError> {
        let source = {
            let document = self.document.borrow();
            document
                .script_source(node)
                .filter(|_| document.tree_root(node) == root)
        };
        let Some(source) = source else {
            return Ok(());
        };
        let outer = self.frame_script.replace(FrameScript {
            root,
            node,
            written: String::new(),
        });
        let ran = match source {
            // the markup after a script with src waits for it, so it runs here and now
            crate::dom::ScriptSource::External(_)
                if self.document.borrow().attribute(node, "nomodule").is_none() =>
            {
                self.run_script_element(node).map(drop)
            }
            source => {
                self.start_script(node, source);
                Ok(())
            }
        };
        let written = std::mem::replace(&mut self.frame_script, outer)
            .map(|script| script.written)
            .unwrap_or_default();
        ran?;
        if self.nested_runs == 0 {
            self.drain_microtasks()?;
        }
        if written.is_empty() || depth == WRITE_DEPTH {
            return Ok(());
        }
        let added = {
            let mut document = self.document.borrow_mut();
            let Some(parent) = document.parent(node) else {
                return Ok(());
            };
            let next = document
                .children(parent)
                .iter()
                .skip_while(|&&child| child != node)
                .nth(1)
                .copied();
            let fragment = document
                .parse_fragment(&written)
                .map_err(|error| runtime_error(error.to_string()))?;
            document.insert_before(parent, fragment, next)
        };
        let added = added.map_err(|error| self.dom_error(error))?;
        let scripts: Vec<_> = {
            let document = self.document.borrow();
            added
                .iter()
                .flat_map(|&node| document.subtree(node))
                .filter(|&node| document.script_source(node).is_some())
                .collect()
        };
        for script in scripts {
            self.run_markup_script(root, script, depth + 1)?;
        }
        Ok(())
    }

    // the scripts of a frame's markup that have yet to run, then the events that end its load
    fn load_frame(&mut self, owner: NodeId, id: u32) -> Result<(), ScriptError> {
        let Some(frame) = self
            .frame_windows
            .get_mut(&owner)
            .filter(|frame| frame.target == id)
        else {
            return Ok(());
        };
        frame.load_pending = false;
        let scripts = std::mem::take(&mut frame.markup_scripts);
        if !self.document.borrow().frame_hosts.contains(&owner) {
            return Ok(());
        }
        let frame = &self.frame_windows[&owner];
        let root = frame.document.as_ref().map(|handle| handle.id);
        if let Some(root) = root {
            if frame.scripts {
                let (deferred, blocking): (Vec<_>, Vec<_>) = {
                    let document = self.document.borrow();
                    scripts
                        .into_iter()
                        .partition(|&node| match document.script_source(node) {
                            Some(crate::dom::ScriptSource::External(_)) => {
                                document.attribute(node, "defer").is_some()
                                    && document.attribute(node, "async").is_none()
                            }
                            Some(
                                crate::dom::ScriptSource::InlineModule(_)
                                | crate::dom::ScriptSource::ExternalModule(_),
                            ) => true,
                            _ => false,
                        })
                };
                for node in blocking.into_iter().chain(deferred) {
                    if !self.frame_is_loading(root, id) {
                        return Ok(());
                    }
                    self.run_markup_script(root, node, 0)?;
                }
            }
            let ready = self.new_event(
                "Event",
                "DOMContentLoaded".to_string(),
                true,
                false,
                false,
                true,
            );
            self.dispatch(&ready, ListenerTarget::Node(root))?;
            if !self.frame_is_loading(root, id) {
                return Ok(());
            }
            let load = self.new_event("Event", "load".to_string(), false, false, false, true);
            self.dispatch(&load, ListenerTarget::Object(id))?;
            if !self.frame_is_loading(root, id) {
                return Ok(());
            }
        }
        self.dispatch_event(owner, "load")?;
        Ok(())
    }

    // keeps what a frame's running script writes to its own document until it ends
    pub(super) fn hold_written(&mut self, root: NodeId, text: &str) -> bool {
        match &mut self.frame_script {
            Some(script) if script.root == root => {
                script.written.push_str(text);
                true
            }
            _ => false,
        }
    }

    pub(super) fn frame_document_opened(&mut self, root: NodeId) {
        if let Some(owner) = self.frame_owner(root) {
            let frame = self
                .frame_windows
                .get_mut(&owner)
                .expect("owner has a frame");
            frame.markup_scripts.clear();
            frame.written_scripts = 0;
        }
    }

    pub(super) fn frame_document_closed(&mut self, root: NodeId) {
        let Some(owner) = self.frame_owner(root) else {
            return;
        };
        let frame = self
            .frame_windows
            .get_mut(&owner)
            .expect("owner has a frame");
        if !std::mem::replace(&mut frame.load_pending, true) {
            let id = frame.target;
            self.schedule_native_task(Native::Frame(FrameMethod::Load(owner, id)));
        }
    }

    // runs what a write completed; the tree was built anew, so it holds the scripts that ran
    // before as well
    pub(super) fn run_written_scripts(
        &mut self,
        root: NodeId,
        ended: bool,
    ) -> Result<(), ScriptError> {
        let Some(owner) = self.scripted_frame(root) else {
            return Ok(());
        };
        let mut scripts = self.markup_scripts(root);
        if !ended {
            scripts.pop();
        }
        let frame = self
            .frame_windows
            .get_mut(&owner)
            .expect("owner has a frame");
        let id = frame.target;
        let ran = std::mem::replace(&mut frame.written_scripts, scripts.len());
        for (index, node) in scripts.into_iter().enumerate() {
            if index >= ran && self.frame_is_loading(root, id) {
                self.run_markup_script(root, node, 0)?;
            }
        }
        Ok(())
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
                self.load_frame(owner, id)?;
                return Ok(Value::Undefined);
            }
            FrameMethod::Width(owner) | FrameMethod::Height(owner) => {
                let side = if matches!(method, FrameMethod::Width(_)) {
                    "clientWidth"
                } else {
                    "clientHeight"
                };
                let owner = self.node_value(owner);
                return self.get_property(&owner, side);
            }
            FrameMethod::Has(owner, id) => (owner, id),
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
        let has = matches!(method, FrameMethod::Has(..));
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
            } else if has {
                Value::Bool(self.has_property(&arguments[0], &key)?)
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
        if self.comes_with_realm(frame, &key) {
            self.frame_realm(owner);
        }
        let frame = &self.frame_windows[&owner];
        if has {
            return Ok(Value::Bool(self.has_property(&inner, &key)?));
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

#[cfg(test)]
mod tests {
    use super::*;

    fn page(html: &str, source: &str) -> (ScriptRuntime, Vec<String>) {
        let document = crate::dom::Document::parse(html).expect("document");
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
        runtime.load_document_frames();
        runtime.execute(source).expect("page script");
        for _ in 0..5 {
            runtime.advance_time(10).expect("time");
        }
        let logs = runtime.logs().to_vec();
        (runtime, logs)
    }

    #[test]
    fn a_frame_runs_its_scripts_in_a_realm_of_its_own() {
        let (_, logs) = page(
            r#"<iframe srcdoc="<body><p id=p>x</p><script>
                var made = 1; let kept = 2; this.also = 3;
                parent.console.log('in', window === self, window === parent, document === parent.document,
                    document.getElementById('p') !== null, [] instanceof Array, made, kept, also,
                    document.body instanceof HTMLElement, frameElement.id, document.currentScript.tagName);
                function twice(x) { return x * 2 }
                addEventListener('load', () => parent.console.log('window load'));
                document.addEventListener('DOMContentLoaded', () => parent.console.log('ready'));
                </script>" id="f"></iframe>"#,
            "f.onload = () => {
                const w = f.contentWindow;
                console.log('out', w.made, w.also, w.twice(4), w.kept, typeof made, w.Array === Array,
                    w.eval('[]') instanceof Array, Array.isArray(w.eval('[]')), 'made' in w, 'nope' in w,
                    Object.keys(w).includes('made'), w.document.body instanceof HTMLElement);
            };",
        );
        assert_eq!(
            logs,
            [
                "in true false false true true 1 2 3 true f SCRIPT",
                "ready",
                "window load",
                "out 1 3 8 undefined undefined false false true true false true false",
            ]
        );
    }

    #[test]
    fn frames_hear_messages_from_the_window_that_sent_them() {
        let (_, logs) = page(
            r#"<iframe id="f" srcdoc="<script>
                onmessage = e => { parent.console.log('frame', e.data, e.source === parent);
                    e.source.postMessage('back', '*') }</script>"></iframe>"#,
            "onmessage = e => console.log('page', e.data, e.source === f.contentWindow);
             f.onload = () => f.contentWindow.postMessage('hello', '*');",
        );
        assert_eq!(logs, ["frame hello true", "page back true"]);
    }

    #[test]
    fn written_scripts_run_once_and_may_write_after_themselves() {
        let (_, logs) = page(
            "<iframe id=f></iframe>",
            "const d = f.contentDocument;
             d.open();
             d.write('<p>a</p><script>parent.console.log(1); document.write(\"<i>w</i>\")<\\/script>');
             d.write('<b>b</b><script>parent.console.log(2);');
             d.write('parent.console.log(3)<\\/script>');
             d.close();
             console.log(d.querySelectorAll('b').length);
             const s = d.createElement('script');
             s.textContent = 'parent.console.log(this === parent, typeof f)';
             d.body.append(s);",
        );
        assert_eq!(logs, ["1", "2", "3", "1", "false undefined"]);

        let (_, logs) = page(
            "<iframe id=f></iframe>",
            "f.contentDocument.write('<b>b</b><script>document.write(\"<i>w</i><script>parent.console.log(7)</\" + \"script>\")<\\/script><u>u</u>');
             f.contentDocument.close();
             console.log([...f.contentDocument.body.children].map(e => e.tagName).join());",
        );
        assert_eq!(logs, ["7", "B,SCRIPT,I,SCRIPT,U"]);
    }

    #[test]
    fn a_script_that_writes_itself_ends() {
        let (_, logs) = page(
            "<iframe id=f srcdoc=\"<script>parent.n = (parent.n || 0) + 1; document.write(document.currentScript.outerHTML)</script>\"></iframe>",
            "f.onload = () => console.log(n)",
        );
        assert_eq!(logs, ["21"]);
    }

    #[test]
    fn a_sandboxed_frame_runs_scripts_only_where_it_may() {
        for (sandbox, expected) in [
            ("allow-same-origin", ["load"].as_slice()),
            ("allow-same-origin allow-scripts", &["ran", "click", "load"]),
            ("allow-scripts", &["load"]),
            ("", &["load"]),
        ] {
            let (_, logs) = page(
                &format!(
                    r#"<iframe id="f" sandbox="{sandbox}" srcdoc="<body><b onclick=&quot;parent.console.log('click')&quot;></b><script>parent.console.log('ran')</script>"></iframe>"#
                ),
                "f.onload = () => { f.contentDocument?.querySelector('b').click(); console.log('load') }",
            );
            assert_eq!(logs, expected, "{sandbox}");
        }
    }

    #[test]
    fn a_frame_keeps_to_the_policies_of_the_page_and_its_own() {
        for (page_policy, frame_policy) in [("script-src 'nonce-a'", ""), ("", "script-src 'none'")]
        {
            let document = crate::dom::Document::parse(&format!(
                r#"<iframe id="f" srcdoc="<meta http-equiv=Content-Security-Policy content=&quot;{frame_policy}&quot;><script>parent.ran = 1</script>"></iframe>"#
            ))
            .expect("document");
            let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
            let mut policies = crate::csp::Policies::default();
            policies.add(page_policy);
            runtime
                .document
                .borrow_mut()
                .set_content_security_policy(Rc::new(policies));
            runtime.load_document_frames();
            runtime
                .execute("f.onload = () => console.log(typeof ran)")
                .expect("page script");
            runtime.advance_time(10).expect("time");
            assert_eq!(
                runtime.logs().last().map(String::as_str),
                Some("undefined"),
                "{page_policy}{frame_policy}"
            );
        }
    }

    #[test]
    fn a_removed_frame_stops_and_gives_its_realm_back() {
        let (mut runtime, logs) = page(
            r#"<iframe id="f" srcdoc="<script>function mine() { return [] instanceof Array }
                document.body.onclick = mine; document.addEventListener('click', mine);
                setInterval(() => parent.console.log('tick'), 10)</script>"></iframe>"#,
            "f.onload = () => { keep = f.contentWindow.mine; root = f.contentDocument; f.remove(); console.log('gone') }",
        );
        assert_eq!(logs, ["gone"]);
        let root = match runtime.global.borrow().values.get("root") {
            Some(Value::Element(root)) => root.id,
            _ => panic!("the frame's document"),
        };
        runtime.collect_garbage();
        assert_eq!(runtime.extra_realms.len(), 1);
        runtime
            .execute("console.log(keep()); keep = root = null")
            .expect("kept");
        assert_eq!(runtime.logs().last().map(String::as_str), Some("true"));
        runtime.collect_garbage();
        assert!(runtime.extra_realms.is_empty());
        runtime.orphan_recheck_at = 0;
        runtime.collect_detached_nodes();
        assert!(runtime.document.borrow().kind(root).is_none());
        runtime
            .execute("document.body.append(Object.assign(document.createElement('iframe'), { srcdoc: '<script>parent.console.log([] instanceof Array)<\\/script>' }))")
            .expect("another");
        runtime.advance_time(10).expect("time");
        assert_eq!(runtime.logs().last().map(String::as_str), Some("true"));
    }
}
