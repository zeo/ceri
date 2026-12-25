// windows of pages that run apart: a frame of another origin is a page of its own with a heap of
// its own, and what either side holds of the other is a link that carries messages and little else

use super::messaging::Message;
use super::object::{Property, Slot};
use super::reflect::ProxyData;
use super::*;
use crate::csp::{Directive, Initiator, Policies};
use crate::navigation::FramePage;
use std::rc::Weak;

// how many pages may stand one inside another
const MAX_DEPTH: usize = 8;

// what the sandbox attribute of an iframe leaves its page
#[derive(Clone, Copy, Debug)]
pub(crate) struct Sandbox {
    pub(crate) scripts: bool,
    pub(crate) forms: bool,
    pub(crate) popups: bool,
    // whether it may send the outermost page elsewhere, at any time or once the user has acted
    pub(crate) top: bool,
    pub(crate) top_by_user: bool,
}

impl Default for Sandbox {
    fn default() -> Self {
        Self {
            scripts: true,
            forms: true,
            popups: true,
            top: true,
            top_by_user: true,
        }
    }
}

// a message on its way to a window that runs apart
pub(super) struct Posted {
    message: Message,
    // the only origin that may hear it, or any
    target: Option<String>,
    origin: String,
    source: Rc<WindowLink>,
}

// a window as those of other origins know it
#[derive(Default)]
pub(crate) struct WindowLink {
    parent: Option<Weak<WindowLink>>,
    name: String,
    page: RefCell<Option<AppUrl>>,
    frames: RefCell<Vec<Rc<WindowLink>>>,
    inbox: RefCell<VecDeque<Posted>>,
    // where another window sent it, and the referrer to tell there
    sent_to: RefCell<Option<(String, String)>>,
    sandbox: Cell<Sandbox>,
    closed: Cell<bool>,
    // tab ran out of things to stop at in the page, and whether it went backwards
    tabbed_out: Cell<Option<bool>>,
}

impl WindowLink {
    pub(super) fn within(parent: &Rc<Self>, name: String) -> Rc<Self> {
        Rc::new(Self {
            parent: Some(Rc::downgrade(parent)),
            name,
            ..Self::default()
        })
    }

    pub(super) fn name(&self) -> &str {
        &self.name
    }

    pub(crate) fn show(&self, url: &AppUrl) {
        self.page.replace(Some(url.clone()));
    }

    pub(crate) fn origin(&self) -> String {
        (self.page.borrow().as_ref()).map_or_else(|| "null".into(), |url| url.origin().into())
    }

    pub(super) fn set_frames(&self, frames: Vec<Rc<Self>>) {
        self.frames.replace(frames);
    }

    pub(super) fn set_sandbox(&self, sandbox: Sandbox) {
        self.sandbox.set(sandbox);
    }

    pub(crate) fn sandbox(&self) -> Sandbox {
        self.sandbox.get()
    }

    pub(super) fn close(&self) {
        self.closed.set(true);
        self.inbox.take();
    }

    // whether the page is in a frame of a page that runs apart from it
    pub(crate) fn is_framed(&self) -> bool {
        self.parent.is_some()
    }

    pub(crate) fn parent(&self) -> Option<Rc<Self>> {
        self.parent.as_ref()?.upgrade()
    }

    pub(crate) fn top(self: &Rc<Self>) -> Rc<Self> {
        let mut top = self.clone();
        while let Some(parent) = top.parent() {
            top = parent;
        }
        top
    }

    fn with_ancestors(self: &Rc<Self>) -> Vec<Rc<Self>> {
        std::iter::successors(Some(self.clone()), |link| link.parent()).collect()
    }

    // the origins of the page and of those around it, from the innermost out
    pub(crate) fn origins(self: &Rc<Self>) -> Vec<String> {
        self.with_ancestors()
            .iter()
            .map(|link| link.origin())
            .collect()
    }

    fn is_within(self: &Rc<Self>, other: &Rc<Self>) -> bool {
        self.with_ancestors()
            .iter()
            .any(|link| Rc::ptr_eq(link, other))
    }

    // whether something waits here for the page to take
    pub(crate) fn is_stirring(&self) -> bool {
        !self.inbox.borrow().is_empty() || self.sent_to.borrow().is_some()
    }

    pub(crate) fn take_navigation(&self) -> Option<(String, String)> {
        self.sent_to.take()
    }

    pub(crate) fn take_tabbed_out(&self) -> Option<bool> {
        self.tabbed_out.take()
    }

    pub(super) fn tab_out(&self, backwards: bool) {
        self.tabbed_out.set(Some(backwards));
    }

    // whether a frame of this window may ask for an address: a page may not hold itself, and
    // one that came safely may not hold one that did not
    pub(crate) fn may_frame(self: &Rc<Self>, url: &AppUrl) -> Result<(), String> {
        let ancestors = self.with_ancestors();
        let whole = |url: &AppUrl| url.with_query_fragment(url.query(), "").to_string();
        let mut pages = Vec::new();
        for link in &ancestors {
            pages.extend(link.page.borrow().clone());
        }
        let foreign = pages.iter().any(|page| page.origin() != url.origin());
        if ancestors.len() > MAX_DEPTH
            || foreign && pages.iter().any(|page| whole(page) == whole(url))
        {
            return Err(format!(
                "Refused to frame '{url}' because it is already open around the frame."
            ));
        }
        let host = url.host();
        let host = host.rsplit_once(':').map_or(host, |(name, port)| {
            if port.bytes().all(|byte| byte.is_ascii_digit()) {
                name
            } else {
                host
            }
        });
        let near =
            matches!(host, "localhost" | "127.0.0.1" | "[::1]") || host.ends_with(".localhost");
        if url.scheme() == "http" && !near {
            let secure = pages.iter().find(|page| page.scheme() == "https");
            if let Some(page) = secure {
                return Err(format!(
                    "Mixed Content: The page at '{page}' was loaded over HTTPS, but requested an insecure frame '{url}'. This request has been blocked."
                ));
            }
        }
        Ok(())
    }

    // whether a page lets the windows around the frame show it
    pub(crate) fn admits(self: &Rc<Self>, page: &FramePage) -> Result<(), String> {
        self.may_frame(&page.url)?;
        let mut own = Policies::default();
        own.set_self_origin(&page.url.to_string());
        own.add(page.policy.as_deref().unwrap_or_default());
        let mut around = Vec::new();
        for link in self.with_ancestors() {
            around.extend(link.page.borrow().clone());
        }
        for window in &around {
            own.url(
                Directive::FrameAncestors,
                &window.to_string(),
                Initiator::default(),
            )?;
        }
        // frame-ancestors takes the header's place
        if own.governs(Directive::FrameAncestors) {
            return Ok(());
        }
        let options = page.frame_options.as_deref().unwrap_or_default();
        for option in options.split(',').map(str::trim) {
            let refused = option.eq_ignore_ascii_case("deny")
                || option.eq_ignore_ascii_case("sameorigin")
                    && around.iter().any(|it| it.origin() != page.url.origin());
            if refused {
                return Err(format!(
                    "Refused to display '{}' in a frame because it set 'X-Frame-Options' to '{}'.",
                    page.url,
                    option.to_ascii_lowercase()
                ));
            }
        }
        Ok(())
    }
}

// what a page keeps for each window it knows by its link
pub(super) struct RemoteWindow {
    link: Rc<WindowLink>,
    window: ObjectHandle,
    // the few members any origin may reach
    members: Value,
}

impl RemoteWindow {
    pub(super) fn trace(&self, tracer: &mut super::heap::Tracer) {
        tracer.mark_object(self.window.clone());
        tracer.trace_value(&self.members);
    }
}

#[derive(Clone, Copy)]
pub(super) enum RemoteMethod {
    Get(u32),
    Set(u32),
    Has(u32),
    Post(u32),
    Focus(u32),
    Navigate(u32),
    Closed,
    Nothing,
}

const MEMBERS: [&str; 14] = [
    "window",
    "self",
    "frames",
    "parent",
    "top",
    "length",
    "closed",
    "opener",
    "location",
    "postMessage",
    "focus",
    "blur",
    "close",
    "then",
];

impl ScriptRuntime {
    // stands this page in a frame of one that runs apart
    pub(crate) fn set_link(&mut self, link: Rc<WindowLink>) {
        self.has_proxies |= link.is_framed();
        self.link = link;
    }

    pub(crate) fn window_link(&self) -> &Rc<WindowLink> {
        &self.link
    }

    pub(crate) fn show_address(&self) {
        self.link.show(&self.location.borrow());
    }

    // keeps the scripts of a page in a frame off the clipboard the page around it did not share
    pub(crate) fn withhold_clipboard(&mut self) {
        self.clipboard_withheld = true;
    }

    pub(super) fn parent_window(&self) -> Value {
        (self.link.parent()).map_or(Value::Window, |link| self.window_of(&link))
    }

    pub(super) fn top_window(&self) -> Value {
        self.window_of(&self.link.top())
    }

    // the object this page knows a window by, the same one every time
    pub(super) fn window_of(&self, link: &Rc<WindowLink>) -> Value {
        if Rc::ptr_eq(link, &self.link) {
            return Value::Window;
        }
        if let Some(frame) =
            (self.frame_windows.values()).find(|frame| Rc::ptr_eq(&frame.link, link))
        {
            return Value::Object(frame.window.clone());
        }
        let id = self.remote_id(link);
        Value::Object(self.remote_windows.borrow()[&id].window.clone())
    }

    fn remote_id(&self, link: &Rc<WindowLink>) -> u32 {
        let known = (self.remote_windows.borrow().iter())
            .find(|(_, known)| Rc::ptr_eq(&known.link, link))
            .map(|(&id, _)| id);
        if let Some(id) = known {
            return id;
        }
        let id = self.next_remote_window.get();
        self.next_remote_window.set(id + 1);
        let method =
            |method, name: &str, length| self.native_function(Native::Remote(method), name, length);
        let location = self.object_from_entries(vec![(
            "replace".into(),
            method(RemoteMethod::Navigate(id), "replace", 1),
        )]);
        if let Value::Object(object) = &location {
            object.borrow_mut().define(
                "href".into(),
                Property {
                    slot: Slot::accessor(
                        Some(method(RemoteMethod::Closed, "get href", 0)),
                        Some(method(RemoteMethod::Navigate(id), "set href", 1)),
                    ),
                    writable: false,
                    enumerable: true,
                    configurable: false,
                },
            );
        }
        let members = self.object_from_entries(vec![
            ("location".into(), location),
            (
                "postMessage".into(),
                method(RemoteMethod::Post(id), "postMessage", 1),
            ),
            ("focus".into(), method(RemoteMethod::Focus(id), "focus", 0)),
            ("blur".into(), method(RemoteMethod::Nothing, "blur", 0)),
            ("close".into(), method(RemoteMethod::Nothing, "close", 0)),
        ]);
        let frame = (self.frame_windows.values())
            .find(|frame| Rc::ptr_eq(&frame.link, link))
            .map(|frame| frame.window.clone());
        let window = frame.unwrap_or_else(|| {
            let handler = self.object_from_entries(vec![
                ("get".into(), method(RemoteMethod::Get(id), "get", 3)),
                ("set".into(), method(RemoteMethod::Set(id), "set", 4)),
                ("has".into(), method(RemoteMethod::Has(id), "has", 2)),
            ]);
            let proxy = Rc::new(ProxyData {
                target: RefCell::new(Some(self.closed_frame_target())),
                handler: RefCell::new(Some(handler)),
                callable: false,
                constructor: false,
                stand_in: false,
            });
            new_object(JsObject::with_prototype(None, ObjectClass::Proxy(proxy)))
        });
        self.remote_windows.borrow_mut().insert(
            id,
            RemoteWindow {
                link: link.clone(),
                window,
                members,
            },
        );
        id
    }

    pub(super) fn forget_remote(&mut self, link: &Rc<WindowLink>) {
        (self.remote_windows.borrow_mut()).retain(|_, known| !Rc::ptr_eq(&known.link, link));
    }

    // reads a member of a window of another origin, or answers whether it has it
    pub(super) fn remote_member(
        &mut self,
        link: &Rc<WindowLink>,
        key: &str,
        get: bool,
        has: bool,
    ) -> Result<Value, ScriptError> {
        let inner = {
            let frames = link.frames.borrow();
            match super::runtime_array_property_index(key) {
                Some(index) => frames.get(index).cloned(),
                None => (frames.iter())
                    .find(|frame| !key.is_empty() && frame.name == key)
                    .cloned(),
            }
        };
        let known = MEMBERS.contains(&key);
        if has && (known || inner.is_some()) {
            return Ok(Value::Bool(true));
        }
        if get {
            match key {
                "window" | "self" | "frames" => return Ok(self.window_of(link)),
                "parent" => {
                    return Ok(self.window_of(&link.parent().unwrap_or_else(|| link.clone())));
                }
                "top" => return Ok(self.window_of(&link.top())),
                "length" => return Ok(Value::Number(link.frames.borrow().len() as f64)),
                "closed" => return Ok(Value::Bool(link.closed.get())),
                "opener" => return Ok(Value::Null),
                "then" | "@@toStringTag" | "@@hasInstance" | "@@isConcatSpreadable" => {
                    return Ok(Value::Undefined);
                }
                _ if known => {
                    let id = self.remote_id(link);
                    let members = self.remote_windows.borrow()[&id].members.clone();
                    return self.get_property(&members, key);
                }
                _ => {}
            }
            if let Some(inner) = inner {
                return Ok(self.window_of(&inner));
            }
        }
        Err(self.closed_to_this_origin())
    }

    fn closed_to_this_origin(&mut self) -> ScriptError {
        self.throw_value(dom_exception(
            "SecurityError",
            "Blocked access to a cross-origin frame.",
        ))
    }

    pub(super) fn call_remote_method(
        &mut self,
        method: RemoteMethod,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        let id = match method {
            RemoteMethod::Get(id)
            | RemoteMethod::Set(id)
            | RemoteMethod::Has(id)
            | RemoteMethod::Post(id)
            | RemoteMethod::Focus(id)
            | RemoteMethod::Navigate(id) => id,
            RemoteMethod::Nothing => return Ok(Value::Undefined),
            RemoteMethod::Closed => return Err(self.closed_to_this_origin()),
        };
        let link = (self.remote_windows.borrow().get(&id)).map(|known| known.link.clone());
        let Some(link) = link else {
            return Ok(Value::Undefined);
        };
        let key = match arguments.get(1) {
            Some(Value::String(key) | Value::Symbol(key)) => key.to_string(),
            _ => String::new(),
        };
        match method {
            RemoteMethod::Get(_) => self.remote_member(&link, &key, true, false),
            RemoteMethod::Has(_) => self.remote_member(&link, &key, false, true),
            RemoteMethod::Set(_) if key == "location" => {
                let reference =
                    self.coerce_string(arguments.get(2).cloned().unwrap_or(Value::Undefined))?;
                self.navigate_link(&link, &reference)?;
                Ok(Value::Bool(true))
            }
            RemoteMethod::Set(_) => Err(self.closed_to_this_origin()),
            RemoteMethod::Post(_) => self.post_to_link(&link, &arguments),
            RemoteMethod::Focus(_) => {
                let owner = (self.frame_windows.iter())
                    .find(|(_, frame)| Rc::ptr_eq(&frame.link, &link))
                    .map(|(&owner, _)| owner);
                if let Some(owner) = owner
                    .filter(|&owner| self.is_live_frame(owner) && self.focused_frame != Some(owner))
                {
                    self.change_focus(Some(owner), None)?;
                }
                Ok(Value::Undefined)
            }
            _ => {
                let reference =
                    self.coerce_string(arguments.first().cloned().unwrap_or(Value::Undefined))?;
                self.navigate_link(&link, &reference)?;
                Ok(Value::Undefined)
            }
        }
    }

    // sends a window that runs apart to an address relative to the code that asks
    pub(super) fn navigate_link(
        &mut self,
        link: &Rc<WindowLink>,
        reference: &str,
    ) -> Result<(), ScriptError> {
        let owner = (self.frame_windows.iter())
            .find(|(_, frame)| Rc::ptr_eq(&frame.link, link))
            .map(|(&owner, _)| owner);
        if let Some(owner) = owner {
            return self.navigate_frame_address(owner, reference, None);
        }
        // a frame moves the pages inside it, and the outermost one once the user has acted
        let sandbox = self.link.sandbox();
        let allowed = if link.is_framed() {
            link.is_within(&self.link)
        } else {
            let acted = self.transiently_active();
            sandbox.top && (acted || link.origin() == self.link.origin())
                || sandbox.top_by_user && acted
        };
        if !allowed {
            return Err(self.throw_value(dom_exception(
                "SecurityError",
                "The current window does not have permission to navigate the target frame.",
            )));
        }
        let base = (self.script_base()).unwrap_or_else(|| self.location.borrow().clone());
        match base.resolve(reference.trim()) {
            Ok(url) => {
                let referrer = self.referrer_to(None, Some(&url));
                link.sent_to.replace(Some((url.to_string(), referrer)));
            }
            Err(error) => self.report(format!("Failed to navigate to '{reference}': {error}")),
        }
        Ok(())
    }

    // the window outside this page a link's or form's target names, if it runs apart
    pub(super) fn target_link(&self, node: NodeId, target: &str) -> Option<Rc<WindowLink>> {
        let target = target.trim();
        // what a frame that shares this page calls its parent is this page
        let parent = target.eq_ignore_ascii_case("_parent") && self.frame_of_node(node).is_none();
        let link = if target.eq_ignore_ascii_case("_top") {
            self.link.top()
        } else if parent {
            self.link.parent()?
        } else {
            return None;
        };
        (!Rc::ptr_eq(&link, &self.link)).then_some(link)
    }

    pub(super) fn post_to_link(
        &mut self,
        link: &Rc<WindowLink>,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let (target, transfer) = self.message_target(arguments)?;
        // a message that names no origin is for the sender's own
        let own = self.link.origin();
        let target = match target {
            Some(MessageTarget::Any) => None,
            Some(MessageTarget::Origin(origin)) => Some(origin),
            None => Some(own.clone()),
        };
        let message = self.outgoing_message(arguments.first(), transfer.as_ref(), false, None)?;
        let source = match self.script_frame() {
            Some(owner) => self.frame_windows[&owner].link.clone(),
            None => self.link.clone(),
        };
        if !link.closed.get() {
            link.inbox.borrow_mut().push_back(Posted {
                message,
                target,
                origin: own,
                source,
            });
        }
        Ok(Value::Undefined)
    }

    // whether a window that runs apart sent this page something it has yet to take
    pub(crate) fn has_posted(&self) -> bool {
        self.link.is_stirring()
            || (self.frame_windows.values())
                .any(|frame| frame.document.is_some() && frame.link.is_stirring())
    }

    // queues the messages that came for this page and the frames that share it
    pub(super) fn receive_posted(&mut self) {
        let mut waiting = vec![(None, self.link.clone())];
        waiting.extend(
            (self.frame_windows.iter())
                .filter(|(_, frame)| frame.document.is_some())
                .map(|(&owner, frame)| (Some((owner, frame.target)), frame.link.clone())),
        );
        let own = self.location.borrow().origin().to_string();
        for (frame, link) in waiting {
            for posted in link.inbox.take() {
                if posted.target.is_none_or(|target| target == own) {
                    self.queue_from_link(frame, posted.message, posted.origin, posted.source);
                }
            }
        }
    }
}

// whom a message's target origin names
pub(super) enum MessageTarget {
    Any,
    Origin(String),
}
