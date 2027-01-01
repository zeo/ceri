// windows of pages that run apart: a frame of another origin is a page of its own with a heap of
// its own, and what either side holds of the other is a link that carries messages and little else

use super::messaging::Message;
use super::object::{Property, Slot};
use super::reflect::ProxyData;
use super::window_pairs::{FarPlace, FarSide};
use super::*;
use crate::csp::{Cleartext, Directive, Guard, Initiator, Policies};
use crate::navigation::FramePage;
use std::rc::Weak;
use std::sync::atomic::{AtomicU64, Ordering};

// how many pages may stand one inside another
const MAX_DEPTH: usize = 8;

// what the sandbox attribute of an iframe, or that directive of its own policy, leaves a page
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Sandbox {
    // whether it is of the origin its address names, and not of one that nothing else is of
    pub(crate) origin: bool,
    pub(crate) scripts: bool,
    pub(crate) forms: bool,
    pub(crate) popups: bool,
    // alert and its like, printing, and the question before the page is left
    pub(crate) modals: bool,
    pub(crate) downloads: bool,
    pub(crate) pointer_lock: bool,
    // whether it may send the outermost page elsewhere, at any time or once the user has acted
    pub(crate) top: bool,
    pub(crate) top_by_user: bool,
}

impl Default for Sandbox {
    fn default() -> Self {
        Self {
            origin: true,
            scripts: true,
            forms: true,
            popups: true,
            modals: true,
            downloads: true,
            pointer_lock: true,
            top: true,
            top_by_user: true,
        }
    }
}

impl Sandbox {
    pub(super) fn of(keywords: &str) -> Self {
        let allows = |wanted: &str| {
            (keywords.split_ascii_whitespace()).any(|word| word.eq_ignore_ascii_case(wanted))
        };
        Self {
            origin: allows("allow-same-origin"),
            scripts: allows("allow-scripts"),
            forms: allows("allow-forms"),
            popups: allows("allow-popups"),
            modals: allows("allow-modals"),
            downloads: allows("allow-downloads"),
            pointer_lock: allows("allow-pointer-lock"),
            top: allows("allow-top-navigation"),
            top_by_user: allows("allow-top-navigation-by-user-activation"),
        }
    }

    pub(crate) fn asked_by(policies: &Policies) -> Self {
        (policies.sandboxes()).fold(Self::default(), |all, words| Self::of(words).within(all))
    }

    pub(crate) fn within(self, outer: Self) -> Self {
        Self {
            origin: self.origin && outer.origin,
            scripts: self.scripts && outer.scripts,
            forms: self.forms && outer.forms,
            popups: self.popups && outer.popups,
            modals: self.modals && outer.modals,
            downloads: self.downloads && outer.downloads,
            pointer_lock: self.pointer_lock && outer.pointer_lock,
            top: self.top && outer.top,
            top_by_user: self.top_by_user && outer.top_by_user,
        }
    }

    // a script finds its page's origin by the address, so without that origin it does not run
    pub(crate) fn runs_scripts(self) -> bool {
        self.scripts && self.origin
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

struct LinkId(u64);

impl Default for LinkId {
    fn default() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

// a window as those of other origins know it
#[derive(Default)]
pub(crate) struct WindowLink {
    id: LinkId,
    // where it is, for one that another browser runs
    far: Option<FarPlace>,
    owner: Option<NodeId>,
    parent: RefCell<Option<Weak<WindowLink>>>,
    opener: RefCell<Option<Rc<WindowLink>>>,
    name: RefCell<String>,
    page: RefCell<Option<AppUrl>>,
    frame_context: Cell<u64>,
    cleartext: RefCell<Cleartext>,
    pub(super) policy: RefCell<PagePolicy>,
    frames: RefCell<Vec<Rc<WindowLink>>>,
    child_worlds: std::cell::OnceCell<Rc<()>>,
    inbox: RefCell<VecDeque<Posted>>,
    // where another window sent it, and the referrer to tell there
    sent_to: RefCell<Option<(String, String)>>,
    sandbox: Cell<Sandbox>,
    // which pages the policy of the page around it lets it go on to
    guard: RefCell<Option<Guard>>,
    // what the policy of the page it shows takes from that
    narrowed: Cell<Sandbox>,
    closed: Cell<bool>,
    // tab ran out of things to stop at in the page, and whether it went backwards
    tabbed_out: Cell<Option<bool>>,
}

impl WindowLink {
    pub(super) fn within(parent: &Rc<Self>, owner: NodeId, name: String) -> Rc<Self> {
        Rc::new(Self {
            owner: Some(owner),
            parent: RefCell::new(Some(Rc::downgrade(parent))),
            name: RefCell::new(name),
            ..Self::default()
        })
    }

    pub(super) fn far(
        side: Weak<FarSide>,
        id: u64,
        name: &str,
        opener: Option<Rc<Self>>,
    ) -> Rc<Self> {
        Rc::new(Self {
            far: Some((side, id)),
            opener: RefCell::new(opener),
            name: RefCell::new(name.to_string()),
            ..Self::default()
        })
    }

    fn far_side(&self) -> Option<(Rc<FarSide>, u64)> {
        let (side, id) = self.far.as_ref()?;
        Some((side.upgrade()?, *id))
    }

    pub(crate) fn id(&self) -> u64 {
        self.id.0
    }

    pub(crate) fn name(&self) -> String {
        self.name.borrow().clone()
    }

    pub(super) fn has_name(&self, name: &str) -> bool {
        !name.is_empty() && *self.name.borrow() == name
    }

    pub(crate) fn rename(&self, name: String) {
        self.name.replace(name);
    }

    pub(crate) fn page(&self) -> Option<AppUrl> {
        self.page.borrow().clone()
    }

    pub(super) fn owned_frame(&self, owner: NodeId) -> Option<Rc<Self>> {
        self.frames
            .borrow()
            .iter()
            .find(|frame| frame.owner == Some(owner))
            .cloned()
    }

    pub(super) fn frames(&self) -> Vec<Rc<Self>> {
        self.frames.borrow().clone()
    }

    pub(super) fn frame_count(&self) -> usize {
        self.frames.borrow().len()
    }

    pub(super) fn child_frame(&self, key: &str) -> Option<Rc<Self>> {
        let frames = self.frames.borrow();
        match super::runtime_array_property_index(key) {
            Some(index) => frames.get(index).cloned(),
            None => frames.iter().find(|frame| frame.has_name(key)).cloned(),
        }
    }

    pub(super) fn accepts_child(self: &Rc<Self>) -> bool {
        std::iter::successors(Some(self.clone()), |link| link.parent())
            .nth(MAX_DEPTH)
            .is_none()
    }

    pub(super) fn opener(&self) -> Option<Rc<Self>> {
        self.opener.borrow().clone()
    }

    pub(super) fn is_closed(&self) -> bool {
        self.closed.get()
    }

    // moves the copy of a window that another browser runs to where it is now
    pub(super) fn place(&self, parent: Option<&Rc<Self>>, name: &str, page: Option<AppUrl>) {
        self.parent.replace(parent.map(Rc::downgrade));
        self.name.replace(name.to_string());
        self.page.replace(page);
    }

    pub(crate) fn open_from(&self, name: &str, opener: Rc<Self>) {
        self.name.replace(name.to_string());
        self.opener.replace(Some(opener));
    }

    pub(crate) fn forget_opener(&self) {
        self.opener.take();
    }

    // leaves nothing in the window of the page it showed before
    pub(crate) fn renew(&self, url: Option<&AppUrl>) {
        self.frames.take();
        self.inbox.take();
        self.sent_to.take();
        self.page.replace(url.cloned());
    }

    pub(super) fn find(self: &Rc<Self>, id: u64) -> Option<Rc<Self>> {
        if self.id() == id {
            return Some(self.clone());
        }
        self.frames.borrow().iter().find_map(|frame| frame.find(id))
    }

    pub(super) fn take_message(
        &self,
        message: Message,
        target: Option<String>,
        origin: String,
        source: Rc<Self>,
    ) {
        self.inbox.borrow_mut().push_back(Posted {
            message,
            target,
            origin,
            source,
        });
    }

    pub(super) fn send_to(&self, url: String, referrer: String) {
        self.sent_to.replace(Some((url, referrer)));
    }

    pub(crate) fn show(&self, url: &AppUrl) {
        self.page.replace(Some(url.clone()));
    }

    pub(crate) fn set_cleartext(&self, cleartext: Cleartext) {
        self.cleartext.replace(cleartext);
    }

    // how the nearest page around this one that has a say treats addresses in the clear
    pub(crate) fn cleartext_around(&self) -> Option<Cleartext> {
        std::iter::successors(self.parent(), |link| link.parent())
            .map(|link| link.cleartext.borrow().clone())
            .find(Cleartext::is_set)
    }

    pub(crate) fn set_frame_context(&self, context: u64) {
        self.frame_context.set(context);
    }

    pub(crate) fn frame_context(&self) -> u64 {
        let context = self.frame_context.get();
        if context == 0
            && let Some(parent) = self.parent()
        {
            return parent.frame_context();
        }
        context
    }

    pub(crate) fn origin(&self) -> String {
        (self.page.borrow().as_ref())
            .filter(|_| self.sandbox().origin)
            .map_or_else(|| "null".into(), |url| url.origin().into())
    }

    pub(super) fn set_frames(&self, frames: Vec<Rc<Self>>) {
        self.frames.replace(frames);
    }

    pub(super) fn set_sandbox(&self, sandbox: Sandbox) {
        self.sandbox.set(sandbox);
        self.narrowed.take();
    }

    pub(super) fn hold_to(&self, guard: Option<Guard>) {
        self.guard.replace(guard);
    }

    pub(crate) fn guard(&self) -> Option<Guard> {
        self.guard.borrow().clone()
    }

    pub(crate) fn narrow(&self, sandbox: Sandbox) {
        self.narrowed.set(sandbox);
    }

    pub(crate) fn sandbox(&self) -> Sandbox {
        self.narrowed.get().within(self.sandbox.get())
    }

    // what the frame it stands in leaves any page
    pub(crate) fn frame_sandbox(&self) -> Sandbox {
        self.sandbox.get()
    }

    pub(crate) fn close(&self) {
        self.closed.set(true);
        self.inbox.take();
    }

    // whether the page is in a frame of a page that runs apart from it
    pub(crate) fn is_framed(&self) -> bool {
        self.parent.borrow().is_some()
    }

    pub(crate) fn parent(&self) -> Option<Rc<Self>> {
        self.parent.borrow().as_ref()?.upgrade()
    }

    pub(super) fn is_embedded_elsewhere(self: &Rc<Self>) -> bool {
        self.is_framed() && self.top().origin() != self.origin()
    }

    pub(crate) fn top(self: &Rc<Self>) -> Rc<Self> {
        let mut top = self.clone();
        while let Some(parent) = top.parent() {
            top = parent;
        }
        top
    }

    pub(crate) fn delegates_isolation(&self, target: &str) -> bool {
        self.policy.borrow().delegates_to(&self.origin(), target)
    }

    pub(crate) fn secure_ancestors(&self) -> bool {
        std::iter::successors(self.parent(), |link| link.parent()).all(|link| {
            link.page
                .borrow()
                .as_ref()
                .is_some_and(AppUrl::potentially_trustworthy)
        })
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
        let mut pages = Vec::new();
        for link in &ancestors {
            pages.extend(link.page.borrow().clone());
        }
        let foreign = pages.iter().any(|page| page.origin() != url.origin());
        if ancestors.len() > MAX_DEPTH
            || (foreign || ancestors.len() > 1) && pages.iter().any(|page| page.same_resource(url))
        {
            return Err(format!(
                "Refused to frame '{url}' because it is already open around the frame."
            ));
        }
        if url.scheme() == "http" && !url.potentially_trustworthy() {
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
        if let Some(from) = self.page.borrow().as_ref()
            && !self
                .policy
                .borrow()
                .allows_child(from, &page.url, &page.origin_policy)
        {
            return Err(format!(
                "Cross-origin embedder policy refused to frame {}",
                page.url
            ));
        }
        let mut own = Policies::default();
        own.set_self_origin(page.url.origin());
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
    Read(u32, &'static str),
    Close(u32),
    Nothing,
}

const LOCATION_PARTS: [&str; 8] = [
    "href", "origin", "protocol", "host", "hostname", "pathname", "search", "hash",
];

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
    // what the frame a node stands in, or the page, may do
    pub(super) fn sandbox_around(&self, node: NodeId) -> Sandbox {
        self.sandbox_in(self.frame_around(node))
    }

    pub(super) fn sandbox_in(&self, frame: Option<NodeId>) -> Sandbox {
        match frame.and_then(|owner| self.frame_windows.get(&owner)) {
            Some(frame) => frame.link.sandbox(),
            None => self.link.sandbox(),
        }
    }

    pub(super) fn may_submit(&mut self, form: NodeId) -> bool {
        let sandbox = self.sandbox_around(form);
        self.unless_sandboxed(sandbox.forms, "a form submission", "allow-forms")
    }

    // whether a link or a form of a frame that shares this page may send another frame, or the
    // page with none, elsewhere
    pub(super) fn may_leave_frame(&mut self, node: NodeId, target: Option<NodeId>) -> bool {
        let Some(own) = self.frame_of_node(node) else {
            return true;
        };
        let parent = |owner: &NodeId| self.frame_windows.get(owner)?.parent;
        let sandbox = self.sandbox_in(Some(own));
        let allowed = match target {
            _ if sandbox == Sandbox::default() => true,
            Some(target) => std::iter::successors(Some(target), parent).any(|at| at == own),
            None => sandbox.top || sandbox.top_by_user && self.transiently_active(),
        };
        self.unless_sandboxed(allowed, "a navigation", "allow-top-navigation")
    }

    // reports what a sandbox keeps a page from doing, and says whether it may
    pub(super) fn unless_sandboxed(&mut self, allowed: bool, what: &str, keyword: &str) -> bool {
        if !allowed {
            self.report(format!(
                "Blocked {what} because the document's frame or policy is sandboxed and the \
                 '{keyword}' permission is not set."
            ));
        }
        allowed
    }

    // stands this page in a frame of one that runs apart
    pub(crate) fn set_link(&mut self, link: Rc<WindowLink>) {
        self.has_proxies |= link.is_framed() || link.opener().is_some();
        self.link = link;
    }

    pub(crate) fn window_link(&self) -> &Rc<WindowLink> {
        &self.link
    }

    pub(crate) fn show_address(&self) {
        self.link.policy.replace(self.policy.clone());
        self.link.show(&self.location.borrow());
        self.tell_address();
    }

    // keeps the scripts of a page in a frame off the clipboard the page around it did not share
    pub(crate) fn withhold_clipboard(&mut self) {
        self.clipboard_withheld = true;
    }

    pub(super) fn reserve_child_world(&self) -> Option<Rc<()>> {
        let top = self.page_link().top();
        let worlds = top.child_worlds.get_or_init(Rc::default);
        (Rc::strong_count(worlds) <= crate::ScriptFrame::MAX_CHILD_WORLDS).then(|| worlds.clone())
    }

    fn page_link(&self) -> Rc<WindowLink> {
        self.content_parent
            .upgrade()
            .unwrap_or_else(|| self.link.clone())
    }

    pub(super) fn parent_window(&self) -> Value {
        (self.page_link().parent()).map_or(Value::Window, |link| self.window_of(&link))
    }

    pub(super) fn top_window(&self) -> Value {
        self.window_of(&self.page_link().top())
    }

    // the object this page knows a window by, the same one every time
    pub(super) fn window_of(&self, link: &Rc<WindowLink>) -> Value {
        if Rc::ptr_eq(link, &self.link)
            || self
                .content_parent
                .upgrade()
                .is_some_and(|parent| Rc::ptr_eq(link, &parent))
        {
            return Value::Window;
        }
        if let Some(frame) =
            (self.frame_windows.values()).find(|frame| Rc::ptr_eq(&frame.page_window(), link))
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
            for part in LOCATION_PARTS {
                let read = method(RemoteMethod::Read(id, part), &format!("get {part}"), 0);
                let write =
                    (part == "href").then(|| method(RemoteMethod::Navigate(id), "set href", 1));
                object.borrow_mut().define(
                    part.into(),
                    Property {
                        slot: Slot::accessor(Some(read), write),
                        writable: false,
                        enumerable: true,
                        configurable: false,
                    },
                );
            }
        }
        let members = self.object_from_entries(vec![
            ("location".into(), location),
            (
                "postMessage".into(),
                method(RemoteMethod::Post(id), "postMessage", 1),
            ),
            ("focus".into(), method(RemoteMethod::Focus(id), "focus", 0)),
            ("blur".into(), method(RemoteMethod::Nothing, "blur", 0)),
            ("close".into(), method(RemoteMethod::Close(id), "close", 0)),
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
                styles_of: None,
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
        let inner = link.child_frame(key);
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
                "opener" => {
                    let opener = link.opener();
                    return Ok(opener.map_or(Value::Null, |opener| self.window_of(&opener)));
                }
                "then"
                | symbol_key!(toStringTag)
                | symbol_key!(hasInstance)
                | symbol_key!(isConcatSpreadable) => {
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
            | RemoteMethod::Read(id, _)
            | RemoteMethod::Close(id)
            | RemoteMethod::Navigate(id) => id,
            RemoteMethod::Nothing => return Ok(Value::Undefined),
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
                self.navigate_link(&link, &reference, self.script_frame())?;
                Ok(Value::Bool(true))
            }
            RemoteMethod::Set(_) => Err(self.closed_to_this_origin()),
            RemoteMethod::Post(_) => self.post_to_link(&link, &arguments),
            RemoteMethod::Read(_, part) => self.read_address(&link, part),
            RemoteMethod::Close(_) => {
                if let Some((side, 0)) = link.far_side() {
                    side.ask_to_close();
                }
                Ok(Value::Undefined)
            }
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
                self.navigate_link(&link, &reference, self.script_frame())?;
                Ok(Value::Undefined)
            }
        }
    }

    // reads a part of the address of a window that runs apart, which only its own origin may
    fn read_address(&mut self, link: &Rc<WindowLink>, part: &str) -> Result<Value, ScriptError> {
        let page = link.page().filter(|_| link.origin() == self.link.origin());
        let Some(page) = page else {
            return Err(self.closed_to_this_origin());
        };
        let led = |sign: &str, text: &str| match text {
            "" => String::new(),
            text => format!("{sign}{text}"),
        };
        let host = page.host();
        Ok(Value::String(
            match part {
                "href" => page.to_string(),
                "origin" => page.origin().to_string(),
                "protocol" => format!("{}:", page.scheme()),
                "host" => host.to_string(),
                "hostname" => match host.rsplit_once(':') {
                    Some((name, port)) if port.bytes().all(|byte| byte.is_ascii_digit()) => {
                        name.to_string()
                    }
                    _ => host.to_string(),
                },
                "pathname" => page.path().to_string(),
                "search" => led("?", page.query().trim_start_matches('?')),
                _ => led("#", page.fragment().trim_start_matches('#')),
            }
            .into(),
        ))
    }

    // sends a window that runs apart to an address relative to the code that asks
    pub(super) fn navigate_link(
        &mut self,
        link: &Rc<WindowLink>,
        reference: &str,
        // the frame whose document asks
        source: Option<NodeId>,
    ) -> Result<(), ScriptError> {
        let owner = (self.frame_windows.iter())
            .find(|(_, frame)| Rc::ptr_eq(&frame.link, link))
            .map(|(&owner, _)| owner);
        if let Some(owner) = owner {
            return self.navigate_frame_address(owner, reference, None);
        }
        // a frame moves the pages inside it, and the outermost one once the user has acted
        let sandbox = self.sandbox_in(source);
        let far = link.far_side();
        let allowed = if let Some((_, place)) = &far {
            // of the windows elsewhere, only the pair's own one
            *place == 0
        } else if link.is_framed() {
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
                match far {
                    Some((side, _)) => side.navigate(&url.to_string(), &referrer),
                    None => link.send_to(url.to_string(), referrer),
                }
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
        let source = match self.script_frame() {
            Some(owner) => self.frame_windows[&owner].page_window(),
            None => self.page_link(),
        };
        let own = source.origin();
        let target = match target {
            Some(MessageTarget::Any) => None,
            Some(MessageTarget::Origin(origin)) => Some(origin),
            None => Some(own.clone()),
        };
        let message = self.outgoing_message(
            arguments.first(),
            transfer.as_ref(),
            super::messaging::Posting::Other,
        )?;
        if link.is_closed() {
            return Ok(Value::Undefined);
        }
        let Some((side, to)) = link.far_side() else {
            link.take_message(message, target, own, source);
            return Ok(Value::Undefined);
        };
        let packet = message.into_plain().and_then(|value| {
            FarSide::message(to, source.id(), target.as_deref(), &own, &value).ok()
        });
        match packet {
            Some(packet) => side.send(packet),
            None => {
                return Err(data_clone_error(
                    "the message cannot be handed to a window that runs elsewhere",
                ));
            }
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
