use std::borrow::Cow;

use super::object::{Property, Slot};
use super::ranges::{SelectionSnapshot, new_selection};
use super::referrer::Referrer;
use super::reflect::ProxyData;
use super::remote::{Sandbox, WindowLink};
use super::*;
use crate::csp::{Directive, Initiator};
use crate::navigation::{FramePage, observe::Observer};

// how deep scripts may write scripts that write scripts, the limit Chromium has
const WRITE_DEPTH: usize = 20;

// what a frame is about to show
pub(super) enum FrameLoad {
    // what its attributes ask for
    Attributes,
    Srcdoc(Box<FrameSource>),
    CommitSrcdoc(Box<FrameSource>),
    // with what the document learns of the one that asked for it
    Blank(String, Cow<'static, str>),
    Page(Box<ResourceRequest>, String),
    // the same once it was sent for, and what its answer goes by
    Coming(Box<ResourceRequest>, String, u64),
}

// what there is of a page that a frame asked for
enum FrameAnswer {
    Coming(u64),
    Came(Option<Box<FramePage>>),
}

pub(super) struct FrameSource {
    blank: Option<Cow<'static, str>>,
    srcdoc: Option<String>,
    request: Option<ResourceRequest>,
    // sandboxed into an origin of its own
    sandboxed: bool,
    // sandboxed, or an address that was refused
    opaque: bool,
    scripts: bool,
    sandbox: Sandbox,
    referrer: Referrer,
}

impl FrameSource {
    fn blank_url(src: &str) -> Option<Cow<'static, str>> {
        if src.is_empty() || src == "about:blank" {
            return Some(Cow::Borrowed("about:blank"));
        }
        if !crate::ScriptFrame::is_blank_url(src) {
            return None;
        }
        crate::weburl::Url::parse(src, None).map(|url| Cow::Owned(url.to_string()))
    }

    fn url(&self) -> Cow<'static, str> {
        if self.srcdoc.is_some() {
            Cow::Borrowed("about:srcdoc")
        } else {
            self.blank.clone().unwrap_or(Cow::Borrowed("about:blank"))
        }
    }
}

// a page of another origin that came for a frame, which the browser opens as a page of its own
pub(crate) struct ForeignLoad {
    pub(crate) observation: Option<Box<Observer>>,
    pub(crate) owner: NodeId,
    pub(crate) target: u32,
    pub(crate) link: Rc<WindowLink>,
    pub(crate) page: FramePage,
    pub(crate) referrer: String,
    pub(crate) viewport: crate::layout::Size,
    pub(crate) allow: Vec<Delegation>,
}

// a feature the iframe's allow attribute hands to the pages of these origins, or of every one
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Delegation {
    pub(crate) feature: String,
    origins: Option<Vec<String>>,
}

impl Delegation {
    pub(crate) fn reaches(&self, origin: &str) -> bool {
        (self.origins.as_ref())
            .is_none_or(|origins| origins.iter().any(|allowed| allowed == origin))
    }

    // a feature named without origins goes to the one the iframe's src names
    fn parse(allow: &str, own: &str, src: Option<&str>) -> Vec<Self> {
        allow
            .split(';')
            .filter_map(|entry| {
                let mut words = entry.split_ascii_whitespace();
                let feature = words.next()?.to_ascii_lowercase();
                let words: Vec<&str> = words.map(|word| word.trim_matches('\'')).collect();
                let origins = match words.as_slice() {
                    [] => Some(src.map(str::to_owned).into_iter().collect()),
                    words if words.contains(&"*") => None,
                    words => Some(
                        words
                            .iter()
                            .filter_map(|word| match word.to_ascii_lowercase().as_str() {
                                "self" => Some(own.to_owned()),
                                "src" => src.map(str::to_owned),
                                _ => crate::weburl::Url::parse(word, None).map(|url| url.origin()),
                            })
                            .collect(),
                    ),
                };
                Some(Self { feature, origins })
            })
            .collect()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FrameProgress {
    Writing,
    Queued,
    Loading,
    WaitingForChildren,
    Complete,
}

pub(super) struct FrameWindow {
    observation: Option<Box<Observer>>,
    // how windows of other origins know this one, for as long as the iframe stands
    pub(super) link: Rc<WindowLink>,
    page_window: std::rc::Weak<WindowLink>,
    // it shows a page of another origin, which runs apart from this one
    pub(super) foreign: bool,
    pub(super) window: ObjectHandle,
    pub(super) inner: ObjectHandle,
    connection: u32,
    pub(super) target: u32,
    initial: bool,
    about: Option<Cow<'static, str>>,
    page: Option<LocationHandle>,
    pub(super) location: std::cell::OnceCell<Value>,
    policy: Option<String>,
    pub(super) referrer: Referrer,
    next: Option<FrameLoad>,
    sealed_srcdoc: Option<String>,
    loaded_at: u64,
    pub(super) document: Option<ElementHandle>,
    // made when something first needs it, as it costs the page its compiled code
    pub(super) realm: Option<u16>,
    scripts: bool,
    pub(super) parent: Option<NodeId>,
    progress: FrameProgress,
    firing_load: bool,
    mute_load: bool,
    automatic: Option<Vec<crate::ContentScript>>,
    ready: Rc<Cell<&'static str>>,
    // its document was told that it is being left
    pub(super) left: bool,
    // the scripts it was loaded with, until the load runs them
    markup_scripts: Vec<NodeId>,
    // how many scripts of what document.write has written so far have run
    written_scripts: usize,
    // its styles and layout, once something has asked for them
    pub(super) view: RefCell<Option<Box<super::frame_views::FrameView>>>,
    // the page clock when the document came, from which its animations play
    pub(super) opened: u64,
    pub(super) selection: SelectionHandle,
    pub(super) reported_selection: SelectionSnapshot,
    // the size its window last heard of, once something there asks
    reported_size: Option<crate::layout::Size>,
    pub(super) custom_registry: Value,
}

impl FrameWindow {
    pub(super) fn page_window(&self) -> Rc<WindowLink> {
        self.page_window
            .upgrade()
            .unwrap_or_else(|| self.link.clone())
    }

    pub(super) fn page_location(&self) -> Option<&LocationHandle> {
        self.page.as_ref()
    }

    fn address(&self) -> String {
        self.page_location().map_or_else(
            || self.about.as_deref().expect("a frame address").to_string(),
            |page| page.borrow().to_string(),
        )
    }
}

// a script of the page's or a frame's markup while it runs, with what it has written that has
// yet to go in, and where that goes: into a parent before one of its children, or at its end
pub(super) struct FrameScript {
    root: NodeId,
    node: NodeId,
    parent: NodeId,
    next: Option<NodeId>,
    depth: usize,
    written: String,
}

const FRAME_TIMERS: &[&str] = &[
    "setTimeout",
    "setInterval",
    "clearTimeout",
    "clearInterval",
    "requestAnimationFrame",
    "cancelAnimationFrame",
    "requestIdleCallback",
    "cancelIdleCallback",
];

#[derive(Clone, Copy)]
pub(super) enum FrameMethod {
    Get(NodeId, u32),
    Set(NodeId, u32),
    Has(NodeId, u32),
    Length(NodeId),
    Name(NodeId, u32),
    SetName(NodeId, u32),
    Width(NodeId),
    Height(NodeId),
    Event(NodeId),
    SetEvent(NodeId),
    MatchMedia(NodeId),
    Print(NodeId),
    ScrollX(NodeId),
    ScrollY(NodeId),
    ScrollTo(NodeId),
    ScrollBy(NodeId),
    Focus(NodeId),
    GetSelection(NodeId),
    Post(NodeId, u32),
    Timer(NodeId, u32, &'static str),
    Load(NodeId, u32),
    Loaded(NodeId, u32),
    Fetch(NodeId, u32),
    HashChange(NodeId, u32),
    Location(NodeId, u32),
    LocationPart(NodeId, u32, &'static str),
    SetLocationPart(NodeId, u32, &'static str),
    Navigate(NodeId, u32),
    Reload(NodeId, u32),
    PushState(NodeId, u32),
    ReplaceState(NodeId, u32),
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
                    if document.element(node).is_some_and(|el| el.is_frame())
                        && !document.frame_hosts.contains(&node)
                        && (self.is_content_script || self.frame_can_open(node))
                    {
                        frames.push(node);
                    }
                    true
                });
            }
        }
        // the walk meets the last frame first, and frames load in the order they stand in
        if self.is_content_script {
            self.content_frames.extend(frames.into_iter().rev());
            return;
        }
        for node in frames.into_iter().rev() {
            if !self.frame_can_open(node) || self.document.borrow().frame_hosts.contains(&node) {
                continue;
            }
            if let Err(error) = self.navigate_frame(node) {
                self.report(error.to_string());
            }
        }
    }

    pub(super) fn load_content_frames(&mut self, owners: Vec<NodeId>) -> Result<(), ScriptError> {
        let mut seen = std::collections::HashSet::new();
        for owner in owners {
            if seen.insert(owner) && self.frame_can_open(owner) {
                self.navigate_frame(owner)?;
            }
        }
        Ok(())
    }

    fn frame_can_open(&self, owner: NodeId) -> bool {
        if self.is_content_script || self.extension_page {
            return false;
        }
        if self.document.borrow().is_connected(owner) {
            return self.link.accepts_child();
        }
        self.frame_of_node(owner)
            .is_some_and(|parent| self.frame_windows[&parent].link.accepts_child())
    }

    pub(super) fn names_a_frame_source(&self, name: &str) -> bool {
        ["src", "srcdoc", "data", "type"]
            .iter()
            .any(|known| name.eq_ignore_ascii_case(known))
    }

    pub(super) fn frame_source_changed(&mut self, owner: NodeId, name: &str) {
        {
            let doc = self.document.borrow();
            let Some(element) = doc.element(owner) else {
                return;
            };
            let is = |known: &str| name.eq_ignore_ascii_case(known);
            if matches!(element.name.as_str(), "embed" | "object") {
                if !is("type") && !is(element.frame_attribute()) {
                    return;
                }
                let (shows, shown) = (element.is_frame(), doc.frame_hosts.contains(&owner));
                drop(doc);
                if !shows && shown {
                    self.document.borrow_mut().frame_hosts.remove(&owner);
                    self.discard_detached_frames();
                } else if shows && !shown && self.document.borrow().is_connected(owner) {
                    self.prepare_frame_trees(&[owner]);
                }
                if !shows || !shown {
                    return;
                }
            } else if !doc.frame_hosts.contains(&owner) || !is("src") && !is("srcdoc") {
                return;
            } else if element.name == "frame" {
                if name.eq_ignore_ascii_case("srcdoc") {
                    return;
                }
            } else if name.eq_ignore_ascii_case("src") && doc.attribute(owner, "srcdoc").is_some() {
                return;
            }
        }
        if self.is_content_script {
            self.content_frames.push(owner);
        } else if let Err(error) = self.navigate_frame(owner) {
            self.report(error.to_string());
        }
    }

    fn discard_frame(&mut self, owner: NodeId, keep_window: bool) {
        self.call_off_frame(owner);
        if let Some(frame) = self.frame_windows.remove(&owner) {
            for world in &mut self.content_worlds {
                world.runtime.discard_frame(owner, false);
            }
            if frame.link.frame_count() != 0 && !frame.foreign {
                let children: Vec<_> = self
                    .frame_windows
                    .iter()
                    .filter_map(|(&node, child)| (child.parent == Some(owner)).then_some(node))
                    .collect();
                for child in children {
                    if !self.is_content_script {
                        self.document.borrow_mut().frame_hosts.remove(&child);
                    }
                    self.close_frame(child);
                }
            }
            frame.link.set_frames(Vec::new());
            let id = frame.target;
            self.forget_frame_focus(owner, frame.document.as_ref().map(|handle| handle.id));
            if !keep_window {
                self.held_targets.remove(&id);
                if frame.document.is_some()
                    && (frame.link.is_closed() || frame.page_window().is_closed())
                {
                    // the old proxy can still be the target of an event after removal
                    self.event_targets.insert(id, frame.window.downgrade());
                } else {
                    self.event_targets.remove(&id);
                }
                self.event_listeners.remove(&ListenerTarget::Object(id));
            }
            if let Some((realm, document)) = frame.realm.zip(frame.document) {
                self.quiet_document(document.id);
                if !keep_window {
                    self.retire_realm(realm);
                    self.forget_definitions(document.id);
                    self.move_wrappers(document.id, realm, 0);
                }
            }
            self.orphan_recheck_at = 0;
        }
    }

    fn close_frame(&mut self, owner: NodeId) {
        if let Some(frame) = self.frame_windows.get(&owner) {
            let link = frame.link.clone();
            link.close();
            self.forget_remote(&link);
        }
        self.discard_frame(owner, false);
    }

    // what was focused in a document that is gone hears nothing of it; an iframe that only shows
    // another document keeps the focus
    fn forget_frame_focus(&mut self, owner: NodeId, root: Option<NodeId>) {
        let document = self.document.borrow();
        let inside = |node: NodeId| Some(document.shadow_including_root(node)) == root;
        let connected = document.is_connected(owner);
        if (self.focused_element).is_some_and(|node| inside(node) || node == owner && !connected) {
            self.focused_element = None;
            self.composition = None;
        }
        if !connected && self.focused_frame == Some(owner) {
            self.focused_frame = None;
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

    // the code of a frame that is gone hears no more timers, events or observers
    fn retire_realm(&mut self, realm: u16) {
        self.content_connections.remove(&realm);
        self.close_sources_of(realm);
        self.forget_workers_of(realm);
        self.apart.retain(|fetch| !fetch.goes_with(realm));
        if let Some(extra) = &mut self.extra_realms[realm as usize - 1] {
            extra.retired = true;
            self.retired_since_collection = self.retired_since_collection.saturating_add(1);
        }
        self.tasks.retain(|task| {
            !matches!(task.handle,
                Some(TaskHandle::Timer(owner) | TaskHandle::AnimationFrame(owner) | TaskHandle::Idle(owner)) if owner == realm)
            && !matches!(&task.callback, Value::Object(callback)
                if callback.borrow().realm == realm)
        });
        let of_it = |callback: &Value| matches!(callback, Value::Object(callback) if callback.borrow().realm == realm);
        self.event_listeners.retain(|_, listeners| {
            listeners.retain(|listener| !listener.calls(of_it));
            !listeners.is_empty()
        });
        for record in self.observers.values_mut() {
            record.quiet(of_it);
        }
        self.perf_observers
            .retain(|(_, observer)| !of_it(observer.callback()));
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
        if detached.is_empty() {
            return;
        }
        for owner in detached {
            let parent = self
                .frame_windows
                .get(&owner)
                .and_then(|frame| frame.parent);
            self.close_frame(owner);
            self.name_frames(parent);
            self.resume_parent_frame(parent);
        }
        self.release_page_load();
    }

    pub(super) fn frame_by_target(&self, id: u32) -> Option<&FrameWindow> {
        self.frame_windows.values().find(|frame| frame.target == id)
    }

    pub(super) fn navigation_document(&self, frame: Option<NodeId>) -> Option<String> {
        self.frame_observer(frame)
            .map(|watch| watch.document.clone())
    }

    fn frame_observer(&self, parent: Option<NodeId>) -> Option<&Observer> {
        match parent {
            Some(owner) => self.frame_windows.get(&owner)?.observation.as_deref(),
            None => self.navigation_watch.as_deref(),
        }
    }

    fn frame_source(&self, owner: NodeId) -> FrameSource {
        let document = self.document.borrow();
        let inherited = self.frame_of_node(owner).map_or_else(
            || self.link.sandbox(),
            |parent| self.frame_windows[&parent].link.sandbox(),
        );
        let sandbox = (document.attribute(owner, "sandbox"))
            .map_or_else(Sandbox::default, Sandbox::of)
            .within(inherited);
        let sandboxed = !sandbox.origin;
        let srcdoc = document
            .element(owner)
            .filter(|el| el.name == "iframe")
            .and_then(|el| el.attr("srcdoc"))
            .map(str::to_owned);
        let src = if srcdoc.is_some() {
            String::new()
        } else {
            document
                .element(owner)
                .and_then(|element| element.attr(element.frame_attribute()))
                .unwrap_or_default()
                .trim()
                .to_owned()
        };
        let mut request = None;
        let mut foreign = false;
        let blank = FrameSource::blank_url(&src);
        if blank.is_none() {
            request = self
                .resolve_node_url(owner, &src)
                .and_then(|url| self.location.borrow().resolve(&url.to_string()).ok())
                .filter(|url| {
                    let same = url.origin() == self.location.borrow().origin();
                    !sandboxed && (same || self.web_mode && url.is_web())
                })
                .or_else(|| {
                    if !self.web_mode
                        || self.content_provider.is_none()
                        || !self.location.borrow().is_web()
                        || self.frame_of_node(owner).is_some()
                        || document.attribute(owner, "sandbox").is_some()
                    {
                        return None;
                    }
                    AppUrl::parse_extension(&src)
                })
                .map(ResourceRequest::get);
            foreign = request.is_none();
        }
        drop(document);
        let referrer = match &request {
            Some(request) => self.referrer_to(Some(owner), Some(request.url())),
            None if srcdoc.is_some() => self.referrer_to(Some(owner), None),
            None => self.blank_referrer(),
        };
        FrameSource {
            blank,
            srcdoc,
            request,
            sandboxed,
            opaque: sandboxed || foreign,
            scripts: sandbox.scripts,
            sandbox,
            referrer: Referrer::new(referrer, None),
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
            stand_in: false,
            styles_of: None,
        });
        new_object(JsObject::with_prototype(None, ObjectClass::Proxy(proxy)))
    }

    // what the window of a frame the page may not look into stands before
    pub(super) fn closed_frame_target(&self) -> Value {
        Value::Object(new_object(JsObject::with_prototype(
            Some(self.intrinsics.dom.prototype("Window")),
            ObjectClass::Ordinary,
        )))
    }

    fn navigate_frame(&mut self, owner: NodeId) -> Result<(), ScriptError> {
        // sandbox flags are fixed for the lifetime of the loaded document
        let mut source = self.frame_source(owner);
        if source.srcdoc.is_some() {
            if !self.document.borrow().frame_hosts.contains(&owner) {
                let initial = FrameSource {
                    blank: None,
                    srcdoc: None,
                    request: None,
                    referrer: Referrer::new(self.blank_referrer(), None),
                    ..source
                };
                self.install_frame(owner, initial, None, false, None)?;
            }
            self.request_frame(owner, FrameLoad::Srcdoc(Box::new(source)));
            return Ok(());
        }
        let request = source.request.take();
        let (fragment, initial) = {
            let document = self.document.borrow();
            (
                document
                    .element(owner)
                    .and_then(|element| element.attr(element.frame_attribute()))
                    .is_some_and(|src| src.contains('#')),
                !document.frame_hosts.contains(&owner),
            )
        };
        // a fragment on the initial empty document does not start a new load
        let blank = source.blank.as_deref().is_some_and(|url| {
            !(initial && fragment && !url.split('#').next().unwrap_or_default().contains('?'))
        });
        if fragment
            && let Some(request) = &request
            && self.navigate_frame_fragment(owner, request.url())?
        {
            return Ok(());
        }
        let referrer = source.referrer.text.clone();
        self.install_frame(owner, source, None, blank, None)?;
        if let Some(request) = request {
            self.request_frame(owner, FrameLoad::Page(Box::new(request), referrer));
        } else if blank
            && initial
            && !self.starting_child_scripts
            && let Some(frame) = self.frame_windows.get(&owner)
            && frame.document.is_some()
        {
            let id = frame.target;
            self.start_frame_scripts(owner);
            self.settle_frame_stream(owner, id, false)?;
        }
        Ok(())
    }

    // has a frame load something else; what it shows stays until then
    pub(super) fn request_frame(&mut self, owner: NodeId, load: FrameLoad) {
        if let Some(frame) = self.frame_windows.get_mut(&owner) {
            match frame.next.replace(load) {
                Some(FrameLoad::Coming(_, _, sent)) => self.ahead.forget(sent),
                Some(_) => return,
                None => {}
            }
            frame.progress = FrameProgress::Loading;
            let id = frame.target;
            self.schedule_native_task(Native::Frame(FrameMethod::Fetch(owner, id)));
            if let Err(error) = self.set_frame_readiness(owner, "complete") {
                self.report_exception(error);
            }
        }
    }

    // lets go of a page that is on its way to a frame
    fn call_off_frame(&mut self, owner: NodeId) {
        let next = self
            .frame_windows
            .get_mut(&owner)
            .map(|frame| &mut frame.next);
        let coming =
            next.and_then(|next| next.take_if(|next| matches!(next, FrameLoad::Coming(..))));
        if let Some(FrameLoad::Coming(_, _, sent)) = coming {
            self.ahead.forget(sent);
        }
    }

    fn fetch_frame(&mut self, owner: NodeId, id: u32) -> Result<(), ScriptError> {
        if !self.document.borrow().frame_hosts.contains(&owner) {
            return Ok(());
        }
        let Some(load) = self
            .frame_windows
            .get_mut(&owner)
            .filter(|frame| frame.target == id)
            .and_then(|frame| frame.next.take())
        else {
            return Ok(());
        };
        let mut observation = None;
        let mut sent = None;
        let load = match load {
            FrameLoad::Coming(request, referrer, id) => {
                sent = Some(id);
                FrameLoad::Page(request, referrer)
            }
            load => load,
        };
        let (mut source, page) = match load {
            FrameLoad::Attributes => return self.navigate_frame(owner),
            FrameLoad::Srcdoc(source) => {
                // messages already queued for the current document run before it is replaced
                self.request_frame(owner, FrameLoad::CommitSrcdoc(source));
                return Ok(());
            }
            FrameLoad::CommitSrcdoc(source) => {
                return self.install_frame(owner, *source, None, true, None);
            }
            FrameLoad::Blank(referrer, blank) => {
                let mut source = self.frame_source(owner);
                source.blank = Some(blank);
                source.srcdoc = None;
                source.referrer = Referrer::new(referrer, None);
                source.opaque = source.sandboxed;
                (source, None)
            }
            FrameLoad::Coming(..) => return Ok(()),
            FrameLoad::Page(request, referrer) => {
                let mut source = self.frame_source(owner);
                let led = (*request).clone().led_from(&referrer);
                let answer = match source.sandboxed {
                    true => FrameAnswer::Came(None),
                    false => self.load_frame_page(owner, &led, sent.is_some()),
                };
                let mut page = match answer {
                    FrameAnswer::Came(page) => page.map(|page| *page),
                    FrameAnswer::Coming(sent) => {
                        if let Some(frame) = self.frame_windows.get_mut(&owner) {
                            frame.next = Some(FrameLoad::Coming(request, referrer, sent));
                        }
                        let fetch = Builtin::native(Native::Frame(FrameMethod::Fetch(owner, id)));
                        self.schedule_after(Some(sent), Some(owner), false, Value::builtin(fetch));
                        return Ok(());
                    }
                };
                if let Some(sent) = sent {
                    self.ahead.forget(sent);
                }
                if request.url().is_web()
                    && let Some(frame) = self.frame_windows.get(&owner)
                    && let Some(watch) = self.frame_observer(frame.parent)
                {
                    observation = Some(watch.child(frame.link.id(), request.url().to_string()));
                }
                let asked = request.url().origin().to_string();
                let own = page.as_ref().map(FramePage::sandbox).unwrap_or_default();
                if let Some(page) = page.take_if(|page| {
                    page.url.origin() != self.location.borrow().origin()
                        || self.web_mode && !own.origin
                }) {
                    let referrer = if page.url.origin() == asked {
                        referrer
                    } else {
                        super::referrer::redirected_referrer(referrer, &page.url)
                    };
                    return self.install_foreign(owner, source, page, referrer, observation);
                }
                source.sandbox = own.within(source.sandbox);
                source.scripts = source.sandbox.runs_scripts();
                source.opaque = page.is_none();
                if source.opaque
                    && let Some(mut pending) = observation.take()
                {
                    pending.fail("net::ERR_FAILED");
                }
                let policy = page
                    .as_ref()
                    .and_then(|page| page.referrer_policy.as_deref());
                source.referrer = Referrer::new(referrer, policy);
                (source, page)
            }
        };
        source.srcdoc = None;
        self.install_frame(owner, source, page, true, observation)
    }

    // the page a frame asked for, unless a policy or its origin keeps it from the frame. until it
    // came it is on its way, with the page around it going on
    fn load_frame_page(
        &mut self,
        owner: NodeId,
        request: &ResourceRequest,
        came: bool,
    ) -> FrameAnswer {
        let mut coming = None;
        let page = self.framed_page(owner, request, (!came).then_some(&mut coming));
        coming.map_or_else(
            || FrameAnswer::Came(page.map(Box::new)),
            FrameAnswer::Coming,
        )
    }

    fn framed_page(
        &mut self,
        owner: NodeId,
        request: &ResourceRequest,
        coming: Option<&mut Option<u64>>,
    ) -> Option<FramePage> {
        let parent = self.location.borrow().clone();
        let link = self.frame_windows[&owner].link.parent()?;
        let policies = self.script_policies(owner);
        let upgraded =
            (policies.cleartext().upgraded_url(request.url())).map(|url| request.clone().at(url));
        let request = upgraded.as_ref().unwrap_or(request);
        let named =
            |name: &str| (self.document.borrow().element(owner)).is_some_and(|el| el.name == name);
        let directive = match named("embed") || named("object") {
            true => Directive::Object,
            false => Directive::Frame,
        };
        let allowed =
            |url: &AppUrl| policies.url(directive, &url.to_string(), Initiator::default());
        let web = |url: &AppUrl| self.web_mode && url.is_web();
        let package = request.url().scheme() == "chrome-extension";
        let within = package || request.url().origin() == parent.origin() || web(request.url());
        if !within || !self.permits(allowed(request.url())) {
            return None;
        }
        if let Err(refused) = link.may_frame(request.url()) {
            self.report(refused);
            return None;
        }
        if package {
            if !self.web_mode
                || !parent.is_web()
                || !Rc::ptr_eq(&link, &self.link)
                || self.document.borrow().attribute(owner, "sandbox").is_some()
            {
                return None;
            }
            let url = request.url();
            let resource = self.content_provider.as_ref()?.resource(
                &parent,
                self.content_revision,
                &url.to_string(),
            )?;
            if resource.mime_type() != "text/html" {
                return None;
            }
            let page = FramePage {
                client: None,
                frame_context: 0,
                origin_policy: Default::default(),
                user_agent: None,
                url: url.clone(),
                text: crate::navigation::PageText {
                    html: crate::encoding::utf8_text(resource.into_parts().1),
                    ..Default::default()
                },
                policy: None,
                frame_options: None,
                referrer_policy: None,
            };
            link.admits(&page).ok()?;
            return Some(page);
        }
        let resources = self.resources.clone().unwrap_or_default();
        let around = {
            let document = self.document.borrow();
            document.encoding(document.document_of(owner))
        };
        let fallback = |url: &AppUrl| match url.origin() == parent.origin() {
            true => around,
            false => Encoding::of_locale(&self.locale),
        };
        let guard = policies.guard(Directive::Frame, Initiator::default());
        let asked = request
            .clone()
            .guarded(guard.clone())
            .framed_by(link.origins())
            .with_frame_context(link.frame_context());
        let provider = self.resource_provider.clone();
        if let Some(coming) = coming {
            *coming = crate::navigation::read_frame_ahead(provider.as_deref(), &asked)
                .filter(|sent| self.ahead.is_coming(*sent));
            if coming.is_some() {
                return None;
            }
        }
        let loaded = crate::navigation::load_frame_page(
            &resources,
            provider.as_deref(),
            self.cors_page().as_deref(),
            &asked,
            &fallback,
        );
        let page = match loaded {
            Ok(page) => page,
            Err(error) => {
                self.report(format!("Failed to load frame '{}': {error}", request.url()));
                return None;
            }
        };
        let within = page.url.origin() == parent.origin() || self.web_mode && page.url.is_web();
        if !within {
            return None;
        }
        self.frame_windows[&owner].link.hold_to(guard);
        if let Err(refused) = link.admits(&page) {
            self.report(refused);
            return None;
        }
        Some(page)
    }

    // shows a page of another origin in a frame: this page keeps a closed window, and the
    // browser runs the page itself
    fn install_foreign(
        &mut self,
        owner: NodeId,
        mut source: FrameSource,
        page: FramePage,
        referrer: String,
        observation: Option<Box<Observer>>,
    ) -> Result<(), ScriptError> {
        let viewport = self.frame_viewport(owner);
        let src =
            (self.frame_source(owner).request).map(|request| request.url().origin().to_string());
        let allow = {
            let document = self.document.borrow();
            let own = self.location.borrow().origin().to_string();
            let written = document.attribute(owner, "allow").unwrap_or_default();
            let mut allow = Delegation::parse(written, &own, src.as_deref());
            if document.attribute(owner, "allowfullscreen").is_some()
                && !allow.iter().any(|it| it.feature == "fullscreen")
            {
                allow.push(Delegation {
                    feature: "fullscreen".into(),
                    origins: None,
                });
            }
            // the page's own policy may keep a feature from the frame's
            let target = page.url.origin();
            allow.retain(|it| self.policy.permits(&it.feature, &own, target));
            allow
        };
        let sandbox = source.sandbox;
        source.opaque = true;
        source.srcdoc = None;
        self.install_frame(owner, source, None, false, None)?;
        let frame = (self.frame_windows.get_mut(&owner)).expect("the frame was just installed");
        frame.foreign = true;
        frame.progress = FrameProgress::Loading;
        frame.link.set_sandbox(sandbox);
        frame.link.set_frame_context(page.frame_context);
        frame.link.show(&page.url);
        self.foreign_loads.push_back(ForeignLoad {
            observation,
            owner,
            target: frame.target,
            link: frame.link.clone(),
            page,
            referrer,
            viewport,
            allow,
        });
        Ok(())
    }

    // the next page to open that its frame still waits for
    pub(crate) fn next_foreign_load(&mut self) -> Option<ForeignLoad> {
        while let Some(load) = self.foreign_loads.pop_front() {
            if self.foreign_target(load.owner) == Some(load.target) {
                self.foreign_opening = Some((load.owner, load.target));
                return Some(load);
            }
        }
        None
    }

    pub(crate) fn awaits_foreign_load(&self) -> bool {
        !self.foreign_loads.is_empty()
    }

    // names the page of another origin an iframe shows, and changes when that is replaced
    pub(crate) fn foreign_target(&self, owner: NodeId) -> Option<u32> {
        self.frame_windows
            .get(&owner)
            .filter(|frame| frame.foreign && self.document.borrow().frame_hosts.contains(&owner))
            .map(|frame| frame.target)
    }

    // the page of another origin in a frame has loaded, at first or after a move of its own
    pub(crate) fn finish_foreign(&mut self, owner: NodeId, target: u32) -> Result<(), ScriptError> {
        let _heap = heap::enter(self.heap_id);
        if self.foreign_opening == Some((owner, target)) {
            self.foreign_opening = None;
        }
        if self.foreign_target(owner) == Some(target) {
            self.dispatch_frame_load(owner)?;
        }
        self.release_page_load();
        self.drain_microtasks()
    }

    // whether the page's own load event has to wait for pages in frames
    pub(super) fn foreign_pending(&self) -> bool {
        self.foreign_opening
            .into_iter()
            .chain(
                self.foreign_loads
                    .iter()
                    .map(|load| (load.owner, load.target)),
            )
            .any(|(owner, target)| self.foreign_target(owner) == Some(target))
    }

    // whether the page's own load event has to wait for a frame, an element, a font or a picture
    pub(super) fn page_load_waits(&self) -> bool {
        self.foreign_pending()
            || self.element_pending()
            || self.fonts_pending()
            || self.pictures.hold_page()
    }

    pub(super) fn release_page_load(&mut self) {
        if self.load_held && !self.page_load_waits() {
            self.load_held = false;
            self.schedule_native_task(Native::PageLoad);
        }
    }

    // a frame of another origin came to a page of this one, which the two may share again
    pub(crate) fn take_back_frame(
        &mut self,
        owner: NodeId,
        target: u32,
        page: FramePage,
        referrer: String,
        observation: Option<Box<Observer>>,
    ) -> Result<(), ScriptError> {
        let _heap = heap::enter(self.heap_id);
        if self.foreign_target(owner) != Some(target) {
            return Ok(());
        }
        let mut source = self.frame_source(owner);
        source.srcdoc = None;
        source.opaque = source.sandboxed;
        source.sandbox = page.sandbox().within(source.sandbox);
        source.scripts = source.sandbox.runs_scripts();
        source.referrer = Referrer::new(referrer, page.referrer_policy.as_deref());
        let page = (!source.opaque).then_some(page);
        self.install_frame(owner, source, page, true, observation)
    }

    // tells windows of other origins which frames this one has now
    fn name_frames(&self, parent: Option<NodeId>) {
        if let Some(parent) = parent {
            if let Some(frame) = self.frame_windows.get(&parent)
                && let Some(root) = &frame.document
            {
                let document = self.document.borrow();
                let children = document
                    .descendants(root.id)
                    .filter(|node| document.frame_hosts.contains(node))
                    .filter_map(|node| Some(self.frame_windows.get(&node)?.link.clone()))
                    .collect();
                frame.link.set_frames(children);
            }
            return;
        }
        let frames = self.element_lists()[5]
            .iter()
            .filter_map(|node| Some(self.frame_windows.get(node)?.link.clone()))
            .collect();
        self.link.set_frames(frames);
    }

    fn install_frame(
        &mut self,
        owner: NodeId,
        source: FrameSource,
        mut page: Option<FramePage>,
        load_pending: bool,
        observation: Option<Box<Observer>>,
    ) -> Result<(), ScriptError> {
        self.call_off_frame(owner);
        self.leave_frame(owner);
        let parent = self.frame_of_node(owner);
        let retained = self.document.borrow_mut().frame_hosts.remove(&owner);
        let policy = if self.web_mode {
            let container = parent.map_or(&self.link, |node| &self.frame_windows[&node].link);
            let origin = container.origin();
            let document = self.document.borrow();
            let rules = document.attribute(owner, "allow").unwrap_or_default();
            let allowed = !source.opaque
                && Delegation::parse(rules, &origin, Some(&origin))
                    .iter()
                    .find(|it| it.feature == "cross-origin-isolated")
                    .is_none_or(|it| it.reaches(&origin));
            container
                .policy
                .borrow()
                .child(&origin, page.as_ref(), allowed)
        } else {
            self.policy.clone()
        };
        let initial = self
            .frame_windows
            .get(&owner)
            .filter(|frame| {
                retained
                    && load_pending
                    && frame.initial
                    && !frame.foreign
                    && !source.opaque
                    && frame.document.is_some()
                    && !frame.link.is_closed()
                    && frame.link.sandbox() == source.sandbox
                    && frame.link.policy.borrow().isolated == policy.isolated
                    && page
                        .as_ref()
                        .is_none_or(|page| page.url.origin() == self.location.borrow().origin())
            })
            .map(|frame| {
                (
                    frame.inner.clone(),
                    frame.realm,
                    frame.location.clone(),
                    frame.custom_registry.clone(),
                    frame.document.as_ref().map(|root| root.id),
                )
            });
        let previous = self
            .frame_windows
            .get(&owner)
            .filter(|_| retained)
            .map(|frame| (frame.connection, frame.window.clone(), frame.link.clone()));
        if retained {
            self.discard_frame(owner, initial.is_some());
        } else if let Some(old) = self.frame_windows.get(&owner) {
            let old_parent = old.parent;
            self.close_frame(owner);
            self.name_frames(old_parent);
            self.resume_parent_frame(old_parent);
        }
        let document = if source.opaque {
            None
        } else {
            let mut document = self.document.borrow_mut();
            let root = match &mut page {
                Some(page) => {
                    let text = std::mem::take(&mut page.text);
                    if text.made {
                        page.policy = None;
                    }
                    let root = document.parse_document(&text.html);
                    document.set_source(root, text.encoding, text.content_type);
                    root
                }
                None => {
                    let root =
                        document.parse_document(source.srcdoc.as_deref().unwrap_or_default());
                    if source.srcdoc.is_none() {
                        let around = document.encoding(document.document_of(owner));
                        document.set_source(root, around, None);
                    } else {
                        // markup in an attribute needs no doctype
                        document.set_quirks(root, crate::dom::Quirks::None);
                    }
                    root
                }
            };
            drop(document);
            Some(self.node_handle(root))
        };
        let (inner, realm, location, custom_registry, old_document) =
            initial.unwrap_or_else(|| {
                (
                    self.new_event_target(self.intrinsics.dom.prototype("Window")),
                    None,
                    Default::default(),
                    Value::Undefined,
                    None,
                )
            });
        let ObjectClass::EventTarget(id) = inner.borrow().class else {
            unreachable!()
        };
        let (connection, window, link) = previous.unwrap_or_else(|| {
            let name = (self.document.borrow().attribute(owner, "name"))
                .unwrap_or_default()
                .to_string();
            let container = parent.map_or(&self.link, |node| &self.frame_windows[&node].link);
            let link = WindowLink::within(container, owner, name);
            (id, self.new_frame_proxy(owner, id), link)
        });
        link.set_sandbox(source.sandbox);
        link.policy.replace(policy);
        link.set_frame_context(page.as_ref().map_or(0, |p| p.frame_context));
        if let Some(page) = &page {
            link.show(&page.url);
        } else {
            link.show(&self.location.borrow());
        }
        let target = match &document {
            Some(_) => Value::Object(inner.clone()),
            None => self.closed_frame_target(),
        };
        if let ObjectClass::Proxy(proxy) = &window.borrow().class {
            proxy.target.replace(Some(target));
        }
        let mut observation = observation.or_else(|| {
            if !load_pending || source.opaque || page.is_some() {
                return None;
            }
            let watch = self.frame_observer(parent)?;
            Some(watch.child(link.id(), source.url().into()))
        });
        if let Some(watch) = &mut observation {
            let url = page
                .as_ref()
                .map_or_else(|| source.url().into(), |page| page.url.to_string());
            watch.commit(url, "auto_subframe", false);
        }
        let (url, policy) = page.map_or((None, None), |page| (Some(page.url), page.policy));
        let about = url.is_none().then(|| source.url());
        let page = url.map(|url| Rc::new(RefCell::new(url)));
        if let Some((old, root)) = old_document.zip(document.as_ref()) {
            self.transfer_definitions(old, root.id);
            inner.borrow_mut().define(
                "document".into(),
                Property {
                    slot: Slot::Data(Value::Element(root.clone())),
                    writable: false,
                    enumerable: true,
                    configurable: true,
                },
            );
            if let Some(realm) = realm {
                self.move_wrappers(root.id, 0, realm);
            }
        } else {
            self.frame_globals(owner, id, &inner, document.as_ref());
        }
        if load_pending {
            self.schedule_native_task(Native::Frame(FrameMethod::Load(owner, id)));
        }
        self.document.borrow_mut().frame_hosts.insert(owner);
        let root = document.as_ref().map(|root| root.id);
        let markup_scripts = document
            .as_ref()
            .map(|root| self.markup_scripts(root.id))
            .unwrap_or_default();
        self.frame_windows.insert(
            owner,
            FrameWindow {
                observation,
                link,
                page_window: std::rc::Weak::new(),
                foreign: false,
                window,
                inner,
                connection,
                target: id,
                initial: !load_pending && !retained && document.is_some(),
                about,
                page,
                location,
                policy,
                referrer: source.referrer,
                next: None,
                sealed_srcdoc: if source.opaque { source.srcdoc } else { None },
                loaded_at: self.document.borrow().change_stamp(),
                document,
                realm,
                custom_registry,
                scripts: source.scripts,
                parent,
                ready: Rc::new(Cell::new(if load_pending { "loading" } else { "complete" })),
                automatic: None,
                firing_load: false,
                mute_load: false,
                progress: if load_pending {
                    FrameProgress::Queued
                } else {
                    FrameProgress::Complete
                },
                left: false,
                markup_scripts,
                written_scripts: 0,
                view: RefCell::default(),
                opened: self.clock,
                selection: new_selection(&self.intrinsics),
                reported_selection: None,
                reported_size: None,
            },
        );
        if let Some(realm) = realm {
            let prototype = self.intrinsics_of(realm).ranges.selection.clone();
            self.frame_windows[&owner]
                .selection
                .object
                .borrow_mut()
                .set_prototype(Some(prototype));
        }
        // its scripts are held to it from the first, before anything lays the frame out
        if let Some(root) = root {
            self.settle_frame_policy(owner, root, &mut Some(vec![String::new()]));
        }
        if !retained {
            self.name_frames(parent);
        }
        Ok(())
    }

    // the location of a srcdoc or blank document
    fn frame_globals(
        &mut self,
        owner: NodeId,
        id: u32,
        inner: &ObjectHandle,
        document: Option<&ElementHandle>,
    ) {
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
        if let Some(root) = document {
            define("document", Value::Element(root.clone()));
            define(
                "origin",
                Value::String(self.location.borrow().origin().into()),
            );
            let mut methods = vec![(
                "getRandomValues".into(),
                Value::builtin(Builtin::CryptoGetRandomValues),
            )];
            if self.secure_context {
                methods.push((
                    "randomUUID".into(),
                    Value::builtin(Builtin::CryptoRandomUuid),
                ));
                methods.push(("subtle".into(), Value::SubtleCrypto));
            }
            define(
                "crypto",
                self.host_object(self.object_from_entries(methods), "Crypto"),
            );
            let accessor = |method, name: &str, length| {
                self.native_function(Native::Frame(method), name, length)
            };
            global.define(
                "location".into(),
                Property {
                    slot: Slot::accessor(
                        Some(accessor(
                            FrameMethod::Location(owner, id),
                            "get location",
                            0,
                        )),
                        Some(accessor(
                            FrameMethod::Navigate(owner, id),
                            "set location",
                            1,
                        )),
                    ),
                    writable: false,
                    enumerable: true,
                    configurable: false,
                },
            );
        }
    }

    pub(super) fn script_frame_owner(&self, target: &crate::ScriptFrame) -> Option<NodeId> {
        if target.frame_id == 0 {
            return None;
        }
        self.frame_windows.iter().find_map(|(&owner, frame)| {
            (!frame.left
                && frame.document.is_some()
                && frame
                    .observation
                    .as_ref()
                    .is_some_and(|watch| watch.matches(target))
                && self.document.borrow().frame_hosts.contains(&owner))
            .then_some(owner)
        })
    }

    pub(crate) fn has_script_frame(&self, target: &crate::ScriptFrame) -> bool {
        if target.frame_id == 0 {
            return self.content_document_id.as_ref() == Some(&target.document_id)
                && self.location.borrow().to_string() == target.url;
        }
        self.navigation_watch
            .as_ref()
            .is_some_and(|watch| watch.matches(target))
            || self.script_frame_owner(target).is_some()
    }

    // share the existing document nodes, keeping the page's window and wrappers out of the extension
    pub(super) fn mirror_script_frame(
        &mut self,
        page: &HashMap<NodeId, FrameWindow>,
        owner: NodeId,
    ) -> Result<(), ScriptError> {
        if self.frame_windows.contains_key(&owner) {
            return Ok(());
        }
        let _heap = heap::enter(self.heap_id);
        let source = &page[&owner];
        if let Some(parent) = source.parent {
            self.mirror_script_frame(page, parent)?;
        }
        let root = source
            .document
            .as_ref()
            .ok_or_else(|| runtime_error("Frame is no longer available"))?;
        let document = self.node_handle(root.id);
        let inner = self.new_event_target(self.intrinsics.dom.prototype("Window"));
        let ObjectClass::EventTarget(id) = inner.borrow().class else {
            unreachable!()
        };
        let window = self.new_frame_proxy(owner, id);
        if let ObjectClass::Proxy(proxy) = &window.borrow().class {
            proxy.target.replace(Some(Value::Object(inner.clone())));
        }
        let parent = source
            .parent
            .map_or(&self.link, |node| &self.frame_windows[&node].link);
        let link = WindowLink::within(parent, owner, source.link.name());
        link.set_sandbox(source.link.sandbox());
        link.set_frame_context(source.link.frame_context());
        link.policy.replace(source.link.policy.borrow().clone());
        link.show(&source.page_location().unwrap_or(&self.location).borrow());
        self.frame_globals(owner, id, &inner, Some(&document));
        self.frame_windows.insert(
            owner,
            FrameWindow {
                observation: None,
                link,
                page_window: Rc::downgrade(&source.link),
                foreign: false,
                window,
                inner,
                connection: id,
                target: id,
                initial: false,
                about: source.about.clone(),
                page: source.page.clone(),
                location: Default::default(),
                policy: source.policy.clone(),
                referrer: source.referrer.clone(),
                next: None,
                sealed_srcdoc: None,
                loaded_at: source.loaded_at,
                document: Some(document),
                realm: None,
                custom_registry: Value::Undefined,
                scripts: source.scripts,
                parent: source.parent,
                ready: source.ready.clone(),
                automatic: None,
                firing_load: false,
                mute_load: false,
                progress: FrameProgress::Complete,
                left: false,
                markup_scripts: Vec::new(),
                written_scripts: 0,
                view: RefCell::default(),
                opened: source.opened,
                selection: new_selection(&self.intrinsics),
                reported_selection: None,
                reported_size: None,
            },
        );
        self.name_frames(source.parent);
        Ok(())
    }

    fn about_location(&self, owner: NodeId, id: u32) -> Value {
        let method =
            |method, name: &str, length| self.native_function(Native::Frame(method), name, length);
        let navigate = FrameMethod::Navigate(owner, id);
        let location = self.object_from_entries(vec![
            ("assign".into(), method(navigate, "assign", 1)),
            ("replace".into(), method(navigate, "replace", 1)),
            (
                "reload".into(),
                method(FrameMethod::Reload(owner, id), "reload", 0),
            ),
            (
                "toString".into(),
                method(FrameMethod::LocationPart(owner, id, "href"), "toString", 0),
            ),
        ]);
        if let Value::Object(object) = &location {
            let mut object = object.borrow_mut();
            for name in [
                "href", "protocol", "origin", "host", "hostname", "port", "pathname", "search",
                "hash",
            ] {
                let get = method(
                    FrameMethod::LocationPart(owner, id, name),
                    &format!("get {name}"),
                    0,
                );
                let set = match name {
                    "href" => Some(method(navigate, "set href", 1)),
                    "origin" => None,
                    _ => Some(method(
                        FrameMethod::SetLocationPart(owner, id, name),
                        &format!("set {name}"),
                        1,
                    )),
                };
                object.define(
                    name.into(),
                    Property {
                        slot: Slot::accessor(Some(get), set),
                        writable: false,
                        enumerable: true,
                        configurable: false,
                    },
                );
            }
        }
        location
    }

    fn frame_of_location(&self, location: &LocationHandle) -> Option<(NodeId, u32)> {
        self.frame_windows
            .iter()
            .find(|(_, frame)| {
                frame
                    .page_location()
                    .is_some_and(|page| Rc::ptr_eq(page, location))
            })
            .map(|(&owner, frame)| (owner, frame.target))
    }

    // the methods of a frame's location, which would move the page if they were the page's
    pub(super) fn frame_location_method(
        &self,
        location: &LocationHandle,
        name: &str,
    ) -> Option<Value> {
        if Rc::ptr_eq(location, &self.location) || !matches!(name, "assign" | "replace" | "reload")
        {
            return None;
        }
        let Some((owner, id)) = self.frame_of_location(location) else {
            return Some(Value::builtin(Builtin::WindowNoop));
        };
        Some(if name == "reload" {
            self.native_function(Native::Frame(FrameMethod::Reload(owner, id)), name, 0)
        } else {
            self.native_function(Native::Frame(FrameMethod::Navigate(owner, id)), name, 1)
        })
    }

    // what a frame's history has apart from the page's: a state and an address of its own.
    // the entries are the page's, so going back and forward moves the page
    pub(super) fn frame_history_member(&self, owner: NodeId, id: u32, name: &str) -> Option<Value> {
        let method = match name {
            "length" => return Some(Value::Number(self.history.borrow().length as f64)),
            "pushState" => FrameMethod::PushState(owner, id),
            "replaceState" => FrameMethod::ReplaceState(owner, id),
            _ => return None,
        };
        Some(self.native_function(Native::Frame(method), name, 2))
    }

    // gives a frame's document a new state and address; it adds no entry to go back to
    fn set_frame_history(
        &mut self,
        owner: NodeId,
        id: u32,
        name: &str,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let [state, _, rest @ ..] = arguments else {
            return Err(self.type_error(format!(
                "Failed to execute '{name}' on 'History': 2 arguments required, but only {} present.",
                arguments.len()
            )));
        };
        if !self.live_frame_target(owner, id) {
            return Ok(Value::Undefined);
        }
        let state = self.clone_for_storage(&state.resolve())?;
        let page = self.frame_windows[&owner].page_location().cloned();
        // a srcdoc or blank document keeps its address
        if let Some(page) = page {
            let current = page.borrow().clone();
            let url = self.history_url(name, rest.first(), current, Some(owner))?;
            if let Some(watch) = self
                .frame_windows
                .get_mut(&owner)
                .and_then(|frame| frame.observation.as_mut())
            {
                watch.history(&url, false);
            }
            self.frame_windows[&owner].link.show(&url);
            page.replace(url);
        }
        let inner = self.frame_windows[&owner].inner.clone();
        let history = inner.borrow().get("history").cloned();
        if let Some(Value::History(history)) = history {
            history.borrow_mut().state = state.into_value()?;
        }
        Ok(Value::Undefined)
    }

    pub(super) fn set_frame_location(
        &mut self,
        location: &LocationHandle,
        name: &str,
        value: &str,
    ) -> Result<bool, ScriptError> {
        let address = location.borrow().to_string();
        let Some(mut url) = crate::weburl::Url::parse(&address, None) else {
            return Ok(false);
        };
        match name {
            "href" => {}
            "protocol" => url.set_protocol(value),
            "host" => url.set_host(value),
            "hostname" => url.set_hostname(value),
            "port" => url.set_port(value),
            "pathname" => url.set_pathname(value),
            "search" => url.set_search(value),
            "hash" => {
                if !url.set_location_hash(value) {
                    return Ok(true);
                }
            }
            _ => return Ok(false),
        }
        if let Some((owner, _)) = self.frame_of_location(location) {
            let url = url.to_string();
            if name == "href" {
                self.navigate_frame_address(owner, value, None)?;
            } else {
                self.navigate_frame_address(owner, &url, None)?;
            }
        }
        Ok(true)
    }

    // a fragment in the loaded document keeps the window, the form values and the running scripts
    fn navigate_frame_fragment(
        &mut self,
        owner: NodeId,
        url: &AppUrl,
    ) -> Result<bool, ScriptError> {
        if !self.document.borrow().frame_hosts.contains(&owner) {
            return Ok(false);
        }
        let Some(frame) = self.frame_windows.get(&owner) else {
            return Ok(false);
        };
        let Some(page) = frame.page_location().cloned() else {
            return Ok(false);
        };
        let old = page.borrow().clone();
        if !old.same_resource(url) {
            return Ok(false);
        }
        let id = frame.target;
        frame.link.show(url);
        page.replace(url.clone());
        if let Some(Value::History(history)) = frame.inner.borrow().get("history") {
            history.borrow_mut().state = Value::Null;
        }
        if let Some(watch) = self
            .frame_windows
            .get_mut(&owner)
            .and_then(|frame| frame.observation.as_mut())
        {
            watch.history(url, false);
        }
        self.fire(
            ListenerTarget::Object(id),
            "popstate",
            HostEventFields {
                state: Some(Value::Null),
                ..HostEventFields::default()
            },
        )?;
        if !self.live_frame_target(owner, id) {
            return Ok(true);
        }
        if !url.same_fragment(&old) {
            self.schedule_callback(
                Value::builtin(Builtin::native(Native::Frame(FrameMethod::HashChange(
                    owner, id,
                )))),
                vec![
                    Value::String(old.to_string().into()),
                    Value::String(url.to_string().into()),
                ],
            );
        }
        if *page.borrow() == *url
            && let Some(root) = self.frame_paint_root(owner)
        {
            self.scroll_to_named(root, url.fragment())?;
        }
        Ok(true)
    }

    // sends a frame to an address relative to the code that asks
    pub(super) fn navigate_frame_address(
        &mut self,
        owner: NodeId,
        reference: &str,
        link: Option<NodeId>,
    ) -> Result<(), ScriptError> {
        let reference = reference.trim();
        let Some(frame) = self.frame_windows.get(&owner) else {
            return Ok(());
        };
        let fragment = reference.starts_with('#');
        let base = match frame.page_location() {
            Some(page) if fragment => Some(page.borrow().clone()),
            // a srcdoc or blank document keeps its address
            None if fragment => return Ok(()),
            _ => self.script_base(),
        };
        if reference
            .get(..11)
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("javascript:"))
        {
            return Ok(());
        }
        if !reference.is_empty()
            && let Some(blank) = FrameSource::blank_url(reference)
        {
            let referrer = self.referrer_to(link, None);
            self.request_frame(owner, FrameLoad::Blank(referrer, blank));
            return Ok(());
        }
        let base = base.unwrap_or_else(|| self.location.borrow().clone());
        let url = match base.resolve(reference) {
            Ok(url) => url,
            Err(error) => {
                self.report(format!("Failed to load frame '{reference}': {error}"));
                return Ok(());
            }
        };
        if reference.contains('#') && self.navigate_frame_fragment(owner, &url)? {
            return Ok(());
        }
        let referrer = self.referrer_to(link, Some(&url));
        self.request_frame(
            owner,
            FrameLoad::Page(Box::new(ResourceRequest::get(url)), referrer),
        );
        Ok(())
    }

    // the frame a link or form at a node opens in, or none for the page itself
    pub(super) fn target_frame(&self, node: NodeId, target: &str) -> Option<NodeId> {
        let target = target.trim();
        let is = |name: &str| target.eq_ignore_ascii_case(name);
        if is("_parent") {
            return self
                .frame_of_node(node)
                .and_then(|owner| self.frame_windows[&owner].parent);
        }
        if is("_top") || is("_blank") {
            return None;
        }
        self.frame_named(target)
            .or_else(|| self.frame_of_node(node))
    }

    // the frame whose document a node is in or, for one in no document, whose code runs
    pub(super) fn frame_around(&self, node: NodeId) -> Option<NodeId> {
        if self.frame_windows.is_empty() {
            return None;
        }
        self.frame_of_node(node).or_else(|| {
            let (owner, _) = self.frame_of_realm(self.active_realm)?;
            (!self.document.borrow().is_connected(node)).then_some(owner)
        })
    }

    pub(super) fn frame_base(&self, owner: NodeId) -> Option<AppUrl> {
        let frame = &self.frame_windows[&owner];
        let page = match frame.page_location() {
            Some(page) => page.borrow().clone(),
            None => match frame.parent {
                Some(parent) => self.frame_base(parent)?,
                None => self.document_base()?,
            },
        };
        Some(match &frame.document {
            Some(root) => crate::navigation::document_base(&page, &self.document.borrow(), root.id),
            None => page,
        })
    }

    // what the references of a node resolve against
    pub(super) fn node_base(&self, node: NodeId) -> Option<AppUrl> {
        match self.frame_around(node) {
            Some(owner) => self.frame_base(owner),
            None => self.document_base(),
        }
    }

    // what the references a script passes to fetch and the like resolve against
    pub(super) fn script_base(&self) -> Option<AppUrl> {
        match self.script_frame() {
            Some(owner) => self.frame_base(owner),
            None => self.document_base(),
        }
        .map(|base| base.written_in(Encoding::Utf8))
    }

    // the frame whose script runs
    pub(super) fn provider_in(&self, owner: Option<NodeId>) -> Option<Rc<dyn ResourceProvider>> {
        let inner = self.resource_provider.clone()?;
        if let Some(frame) = owner.and_then(|id| self.frame_windows.get(&id))
            && frame.link.frame_context() != 0
        {
            return Some(crate::navigation::framed_provider(
                inner,
                frame.link.clone(),
            ));
        }
        Some(inner)
    }

    pub(super) fn script_frame(&self) -> Option<NodeId> {
        self.frame_of_realm(self.active_realm)
            .map(|(owner, _)| owner)
    }

    pub(super) fn resolve_node_url(&self, node: NodeId, value: &str) -> Option<crate::weburl::Url> {
        match self.frame_around(node) {
            Some(owner) => {
                let base = self.frame_base(owner)?;
                let value = crate::encoding::encode_query(value, base.encoding());
                let base = crate::weburl::Url::parse(&base.to_string(), None);
                crate::weburl::Url::parse(&value, base.as_ref())
            }
            None => self.resolve_document_url(value),
        }
    }

    // the address of the document a node belongs to
    pub(super) fn node_address(&self, node: NodeId) -> String {
        self.frame_around(node).map_or_else(
            || self.location.borrow().to_string(),
            |owner| self.frame_windows[&owner].address(),
        )
    }

    pub(crate) fn sealed_srcdoc(&self, owner: NodeId) -> Option<&str> {
        self.frame_windows.get(&owner)?.sealed_srcdoc.as_deref()
    }

    // the policy a frame's page was served with
    pub(crate) fn frame_policy(&self, owner: NodeId) -> Option<&str> {
        self.frame_windows.get(&owner)?.policy.as_deref()
    }

    pub(super) fn frame_content(
        &mut self,
        owner: NodeId,
        document: bool,
    ) -> Result<Value, ScriptError> {
        if self.is_content_script
            && !self.frame_windows.contains_key(&owner)
            && !document
            && self.document.borrow().frame_hosts.contains(&owner)
            && let Some(parent) = self.content_parent.upgrade()
            && let Some(link) = parent.owned_frame(owner)
        {
            return Ok(self.window_of(&link));
        }
        if !self.frame_can_open(owner) {
            return Ok(Value::Null);
        }
        if !self.document.borrow().frame_hosts.contains(&owner) {
            self.navigate_frame(owner)?;
        }
        let Some(frame) = self
            .frame_windows
            .get(&owner)
            .filter(|_| self.document.borrow().frame_hosts.contains(&owner))
        else {
            return Ok(Value::Null);
        };
        Ok(if document {
            frame.document.clone().map_or(Value::Null, Value::Element)
        } else {
            Value::Object(frame.window.clone())
        })
    }

    pub(crate) fn frame_paint_root(&self, owner: NodeId) -> Option<NodeId> {
        let frame = self.frame_windows.get(&owner)?;
        let root = frame.document.as_ref()?.id;
        if frame.page_location().is_none()
            && frame
                .about
                .as_deref()
                .is_some_and(crate::ScriptFrame::is_blank_url)
            && self
                .document
                .borrow()
                .unwritten_since(root, frame.loaded_at)
        {
            return None;
        }
        Some(root)
    }

    pub(crate) fn has_child_frames(&self, owner: NodeId) -> bool {
        self.frame_windows
            .get(&owner)
            .is_some_and(|frame| frame.link.frame_count() != 0)
    }

    // whether an iframe shows a document that input can reach
    pub(super) fn is_live_frame(&self, node: NodeId) -> bool {
        (self.frame_windows.get(&node))
            .is_some_and(|frame| frame.document.is_some() || frame.foreign)
            && self.document.borrow().frame_hosts.contains(&node)
    }

    pub(super) fn frame_root(&self, owner: NodeId) -> Option<NodeId> {
        let handle = self.frame_windows.get(&owner)?.document.as_ref()?;
        Some(handle.id)
    }

    // the page has the focus also while one of its iframes does
    pub(super) fn has_focus(&self, root: NodeId) -> bool {
        root == self.document.borrow().root()
            || (self.focused_frame).is_some_and(|owner| self.frame_owner(root) == Some(owner))
    }

    pub(super) fn frame_owner(&self, root: NodeId) -> Option<NodeId> {
        self.frame_windows.iter().find_map(|(&owner, frame)| {
            (self.document.borrow().frame_hosts.contains(&owner)
                && frame
                    .document
                    .as_ref()
                    .is_some_and(|handle| handle.id == root))
            .then_some(owner)
        })
    }

    pub(crate) fn frame_of_node(&self, node: NodeId) -> Option<NodeId> {
        if self.frame_windows.is_empty() {
            return None;
        }
        let root = self.document.borrow().shadow_including_root(node);
        self.frame_owner(root)
    }

    // the frames whose windows want to know their size: one listens for resize or has a media query
    fn frames_minding_size(&self) -> impl Iterator<Item = (NodeId, u32)> + '_ {
        self.frame_windows
            .iter()
            .filter(|(owner, frame)| {
                let target = ListenerTarget::Object(frame.target);
                frame.document.is_some()
                    && (self.event_listeners.get(&target).is_some_and(|heard| {
                        heard.iter().any(|listener| listener.event == "resize")
                    }) || self.has_handler(target, "resize")
                        || self.queries_media_in(**owner))
            })
            .map(|(owner, frame)| (*owner, frame.target))
    }

    pub(super) fn frames_mind_size(&self) -> bool {
        self.frames_minding_size().next().is_some()
    }

    // the resize steps of the frames, whose viewports are the boxes the page gives them
    pub(super) fn run_frame_resize_steps(&mut self) -> Result<(), ScriptError> {
        let mut minding: Vec<_> = self.frames_minding_size().collect();
        minding.sort_unstable();
        for (owner, target) in minding {
            let Some(size) = self.measure_frame_box(owner) else {
                continue;
            };
            let Some(frame) =
                (self.frame_windows.get_mut(&owner)).filter(|frame| frame.target == target)
            else {
                continue;
            };
            let previous = frame.reported_size.replace(size);
            if previous.is_none_or(|previous| previous == size) {
                continue;
            }
            self.fire(
                ListenerTarget::Object(target),
                "resize",
                HostEventFields::default(),
            )?;
            self.drain_microtasks()?;
            if self.queries_media_in(owner) {
                self.evaluate_media_queries()?;
            }
        }
        Ok(())
    }

    // whether a node is in the document of the page or of one of its frames
    pub(super) fn stands_in_a_page(&self, node: NodeId) -> bool {
        self.document.borrow().is_connected(node) || self.frame_of_node(node).is_some()
    }

    // the frame whose document a node is in, when that frame may run scripts
    pub(super) fn scripted_frame(&self, node: NodeId) -> Option<NodeId> {
        self.frame_of_node(node)
            .filter(|owner| self.frame_windows[owner].scripts)
    }

    // a document's nodes take their interfaces from its own window, whichever script meets them
    // first, and a node outside every document from the script that does
    pub(super) fn wrapper_realm(&self, node: NodeId) -> u16 {
        if self.frame_windows.is_empty() {
            return self.active_realm;
        }
        let document = self.document.borrow();
        let root = document.shadow_including_root(node);
        if root == document.root() {
            return 0;
        }
        self.frame_owner(root)
            .and_then(|owner| self.frame_windows[&owner].realm)
            .unwrap_or(self.active_realm)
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
        let Some(owner) = self.frame_of_node(node) else {
            return self.content_security_policy();
        };
        let frame = &self.frame_windows[&owner];
        let mut policies = if frame.parent.is_some() && frame.about.is_some() {
            self.script_policies(owner)
        } else {
            self.content_security_policy()
        };
        let document = self.document.borrow();
        let root = document.shadow_including_root(node);
        if let Some(served) = self.frame_policy(owner) {
            Rc::make_mut(&mut policies).add(served);
        }
        for policy in document.meta_policies_of(root) {
            Rc::make_mut(&mut policies).add_written(&policy);
        }
        policies
    }

    // the policies what a frame's elements load has to pass, or the page's own
    pub(super) fn policies_in(&self, frame: Option<NodeId>) -> Rc<crate::csp::Policies> {
        let root = (frame.and_then(|owner| self.frame_windows.get(&owner)))
            .and_then(|frame| Some(frame.document.as_ref()?.id));
        match root {
            Some(root) => self.script_policies(root),
            None => self.content_security_policy(),
        }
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

    // an element of a frame's document its window is named by
    pub(super) fn named_child_window(&self, name: &str) -> Option<Value> {
        if self.document.borrow().frame_hosts.len() != self.frame_windows.len() {
            self.name_frames(None);
        }
        self.link
            .child_frame(name)
            .map(|child| self.window_of(&child))
    }

    pub(super) fn frame_named_property(&self, realm: u16, name: &str) -> Option<Value> {
        let (owner, _) = self.frame_of_realm(realm)?;
        self.frame_element_named(owner, name)
    }

    fn frame_parent_window(&self, owner: NodeId) -> Value {
        self.frame_windows[&owner]
            .parent
            .and_then(|parent| self.frame_windows.get(&parent))
            .map_or(Value::Window, |parent| Value::Object(parent.window.clone()))
    }

    // a removed iframe leaves the tree before its window is collected
    fn child_windows(&self, owner: NodeId) -> &WindowLink {
        let frame = &self.frame_windows[&owner];
        if frame.link.frame_count() != 0
            && self.document.borrow().frame_hosts.len() != self.frame_windows.len()
        {
            self.name_frames(Some(owner));
        }
        &frame.link
    }

    fn frame_element_named(&self, owner: NodeId, name: &str) -> Option<Value> {
        let frame = &self.frame_windows[&owner];
        if let Some(child) = self.child_windows(owner).child_frame(name) {
            return Some(self.window_of(&child));
        }
        let root = frame.document.as_ref()?.id;
        self.named_property_under(root, name)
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

    pub(super) fn frame_realm(&mut self, owner: NodeId) -> Option<u16> {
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
        let isolated = self.frame_windows[&owner].link.policy.borrow().isolated;
        let realm = self.create_realm(&inner, window, isolated)?;
        let intrinsics = self.intrinsics_of(realm);
        intrinsics.hosts["Attr"]
            .borrow_mut()
            .set_prototype(Some(intrinsics.dom.prototype("Node")));
        intrinsics.hosts["VisualViewport"]
            .borrow_mut()
            .set_prototype(Some(intrinsics.dom.prototype("EventTarget")));
        let prototype = intrinsics.dom.prototype("Window");
        inner.borrow_mut().set_prototype(Some(prototype));
        let selection = intrinsics.ranges.selection.clone();
        let frame = self.frame_windows.get_mut(&owner)?;
        (frame.selection.object.borrow_mut()).set_prototype(Some(selection));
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
            let interface = self.node_interface(node);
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
                "crossOriginIsolated" => {
                    Value::Bool(self.frame_windows[&owner].link.policy.borrow().isolated)
                }
                "name" => {
                    let id = self.frame_windows[&owner].target;
                    let get = self.native_function(
                        Native::Frame(FrameMethod::Name(owner, id)),
                        "get name",
                        0,
                    );
                    let set = self.native_function(
                        Native::Frame(FrameMethod::SetName(owner, id)),
                        "set name",
                        1,
                    );
                    members.push((name, Slot::accessor(Some(get), Some(set))));
                    continue;
                }
                "parent" => self.frame_parent_window(owner),
                _ if FRAME_TIMERS.contains(&name) => {
                    let method = FrameMethod::Timer(owner, self.frame_windows[&owner].target, name);
                    self.native_function(Native::Frame(method), name, 1)
                }
                "length" | "innerWidth" | "innerHeight" | "scrollX" | "scrollY" | "pageXOffset"
                | "pageYOffset" => {
                    let (method, title) = match name {
                        "length" => (FrameMethod::Length(owner), "get length"),
                        "innerWidth" => (FrameMethod::Width(owner), "get innerWidth"),
                        "innerHeight" => (FrameMethod::Height(owner), "get innerHeight"),
                        "scrollX" => (FrameMethod::ScrollX(owner), "get scrollX"),
                        "scrollY" => (FrameMethod::ScrollY(owner), "get scrollY"),
                        "pageXOffset" => (FrameMethod::ScrollX(owner), "get pageXOffset"),
                        _ => (FrameMethod::ScrollY(owner), "get pageYOffset"),
                    };
                    let getter = self.native_function(Native::Frame(method), title, 0);
                    members.push((name, Slot::accessor(Some(getter), None)));
                    continue;
                }
                "customElements" => {
                    let registry = Value::Object(super::wake_lock::instance(
                        &self.intrinsics.navigator_apis.custom_elements,
                    ));
                    if let Some(frame) = self.frame_windows.get_mut(&owner) {
                        frame.custom_registry = registry.clone();
                    }
                    registry
                }
                "matchMedia" => {
                    self.native_function(Native::Frame(FrameMethod::MatchMedia(owner)), name, 1)
                }
                "print" => self.native_function(Native::Frame(FrameMethod::Print(owner)), name, 0),
                "status" => Value::String("".into()),
                "scroll" | "scrollTo" => {
                    self.native_function(Native::Frame(FrameMethod::ScrollTo(owner)), name, 0)
                }
                "scrollBy" => {
                    self.native_function(Native::Frame(FrameMethod::ScrollBy(owner)), name, 0)
                }
                "focus" => self.native_function(Native::Frame(FrameMethod::Focus(owner)), name, 0),
                "getSelection" => {
                    let method = FrameMethod::GetSelection(owner);
                    self.native_function(Native::Frame(method), name, 0)
                }
                "history" => Value::History(Rc::new(RefCell::new(super::HistoryData {
                    state: Value::Null,
                    length: 0,
                    index: 0,
                    overrides: Default::default(),
                    frame: Some((owner, self.frame_windows[&owner].target)),
                }))),
                "event" => {
                    let getter = Native::Frame(FrameMethod::Event(owner));
                    let setter = Native::Frame(FrameMethod::SetEvent(owner));
                    let getter = self.native_function(getter, "get event", 0);
                    let setter = self.native_function(setter, "set event", 1);
                    members.push((name, Slot::accessor(Some(getter), Some(setter))));
                    continue;
                }
                // this would rewrite the page's address
                "navigation" => continue,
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
            && (key != "SharedArrayBuffer" || frame.link.policy.borrow().isolated)
            && self.exposes_global(key)
            && frame.inner.borrow().property(key).is_none()
            && (realm::WINDOW_MEMBERS.contains(&key)
                || matches!(key, "localStorage" | "sessionStorage")
                || interfaces::is_window_handler(key)
                || self.global.borrow().hidden.contains(key))
    }

    pub(super) fn frame_is_loading(&self, owner: NodeId, id: u32) -> bool {
        self.live_frame_target(owner, id) && {
            let frame = &self.frame_windows[&owner];
            frame.progress == FrameProgress::Loading && frame.next.is_none() && !frame.left
        }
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
        if depth > 0 && self.runs_after_markup(node, &source) {
            let request = self.read_script_ahead(node, &source);
            self.written_scripts.push((root, node, request));
            return Ok(());
        }
        let script = self.markup_script(root, node, depth);
        let outer = std::mem::replace(&mut self.frame_script, script);
        let ran = match source {
            crate::dom::ScriptSource::External(_)
                if depth > 0 && self.document.borrow().attribute(node, "async").is_some() =>
            {
                self.start_script(node, source);
                Ok(())
            }
            // the markup after a script with src waits for it, so it runs here and now
            crate::dom::ScriptSource::External(_)
                if self.document.borrow().attribute(node, "nomodule").is_none() =>
            {
                self.run_script_element(node).map(drop)
            }
            // a module runs before the document's load, which waits for it
            crate::dom::ScriptSource::ExternalModule(_)
            | crate::dom::ScriptSource::InlineModule(_) => self.run_script_element(node).map(drop),
            source => {
                self.start_script(node, source);
                Ok(())
            }
        };
        let script = std::mem::replace(&mut self.frame_script, outer);
        ran?;
        if self.nested_runs == 0 {
            self.drain_microtasks()?;
        }
        script.map_or(Ok(()), |script| self.place_written(script))
    }

    // whether a script of a document's markup waits for the end of it
    fn runs_after_markup(&self, node: NodeId, source: &crate::dom::ScriptSource) -> bool {
        let document = self.document.borrow();
        document.attribute(node, "async").is_none()
            && match source {
                crate::dom::ScriptSource::External(_) => {
                    document.attribute(node, "defer").is_some()
                        && document.attribute(node, "nomodule").is_none()
                }
                crate::dom::ScriptSource::InlineModule(_)
                | crate::dom::ScriptSource::ExternalModule(_) => true,
                _ => false,
            }
    }

    // the scripts other scripts wrote into a document that wait for the end of its markup, with
    // the requests sent for them
    pub(crate) fn take_written_scripts(&mut self, root: NodeId) -> Vec<(NodeId, Option<u64>)> {
        self.written_scripts
            .extract_if(.., |(of, ..)| *of == root)
            .map(|(_, node, request)| (node, request))
            .collect()
    }

    fn markup_script(&self, root: NodeId, node: NodeId, depth: usize) -> Option<FrameScript> {
        let document = self.document.borrow();
        let parent = document.parent(node)?;
        let siblings = document.children(parent);
        let index = siblings.iter().position(|&child| child == node)?;
        Some(FrameScript {
            root,
            node,
            parent,
            next: siblings.get(index + 1).copied(),
            depth,
            written: String::new(),
        })
    }

    // has what a script of the page's own markup writes go in after it
    pub(crate) fn begin_markup_script(&mut self, node: NodeId) {
        self.frame_script = self.markup_script(self.document_node(), node, 0);
    }

    pub(crate) fn end_markup_script(&mut self) {
        let Some(script) = self.frame_script.take() else {
            return;
        };
        let _heap = heap::enter(self.heap_id);
        if let Err(error) = self.place_written(script) {
            self.report(error.to_string());
        }
    }

    fn place_written(&mut self, mut script: FrameScript) -> Result<(), ScriptError> {
        if script.written.is_empty() || script.depth == WRITE_DEPTH {
            return Ok(());
        }
        let (fragment, _) = self
            .document
            .borrow_mut()
            .parse_fragment_in(Some(script.parent), &script.written);
        self.insert_written(&mut script, fragment)
    }

    fn insert_written(
        &mut self,
        script: &mut FrameScript,
        fragment: NodeId,
    ) -> Result<(), ScriptError> {
        self.load_images_in(fragment);
        let mut added = self.leave_head(script, fragment)?;
        let next = script
            .next
            .filter(|&next| self.document.borrow().parent(next) == Some(script.parent));
        added.extend(self.insert_node(script.parent, fragment, next)?);
        self.run_element_reactions()?;
        let scripts: Vec<_> = {
            let document = self.document.borrow();
            added
                .iter()
                .flat_map(|&node| document.subtree(node))
                .filter(|&node| document.script_source(node).is_some())
                .collect()
        };
        for node in scripts {
            self.run_markup_script(script.root, node, script.depth + 1)?;
        }
        Ok(())
    }

    // written markup that can't stand in a head ends it, as it would where the script stands: it
    // goes into the body, ahead of what followed the script, which moves there too. returns
    // what came before it, which stays in the head
    fn leave_head(
        &mut self,
        script: &mut FrameScript,
        fragment: NodeId,
    ) -> Result<Vec<NodeId>, ScriptError> {
        let head = script.parent;
        let (written, split) = {
            let document = self.document.borrow();
            if document.head_of(script.root) != Some(head) {
                return Ok(Vec::new());
            }
            let written = document.children(fragment).to_vec();
            let split = written
                .iter()
                .position(|&node| !document.belongs_in_head(node));
            (written, split)
        };
        let Some(split) = split else {
            return Ok(Vec::new());
        };
        let body = self.document.borrow().body_of(script.root);
        let Some(body) = body.or_else(|| self.start_body(script.root, head)) else {
            return Ok(Vec::new());
        };
        let mut document = self.document.borrow_mut();
        let headed = document.create_fragment();
        for &node in &written[..split] {
            let moved = document.append_child(headed, node);
            moved.expect("a parsed node fits in a fragment");
        }
        let siblings = document.children(head);
        let next = (script.next).and_then(|next| siblings.iter().position(|&node| node == next));
        let rest = next.map_or_else(Vec::new, |next| siblings[next..].to_vec());
        let first = document.children(body).first().copied();
        for &node in &rest {
            let moved = document.insert_before(body, node, first);
            moved.expect("what a head holds fits in a body");
        }
        drop(document);
        script.parent = body;
        script.next = rest.first().copied().or(first);
        self.insert_node(head, headed, None)
    }

    // the scripts of a frame's markup that have yet to run, then the events that end its load
    pub(super) fn frame_readiness(&self, root: NodeId) -> &'static str {
        self.frame_owner(root)
            .map_or("complete", |owner| self.frame_windows[&owner].ready.get())
    }

    pub(super) fn set_frame_readiness(
        &mut self,
        owner: NodeId,
        state: &'static str,
    ) -> Result<(), ScriptError> {
        let frame = &self.frame_windows[&owner];
        if let Some(root) = frame.document.as_ref().map(|handle| handle.id)
            && frame.ready.replace(state) != state
        {
            let event = self.new_event(
                "Event",
                "readystatechange".into(),
                false,
                false,
                false,
                true,
            );
            self.dispatch(&event, ListenerTarget::Node(root))?;
        }
        Ok(())
    }

    fn frame_site(&self, mut owner: NodeId) -> Option<AppUrl> {
        loop {
            let frame = self.frame_windows.get(&owner)?;
            if let Some(page) = frame.page_location() {
                return Some(page.borrow().clone());
            }
            frame.about.as_ref()?;
            let Some(parent) = frame.parent else {
                return Some(self.location.borrow().clone());
            };
            owner = parent;
        }
    }

    fn start_frame_scripts(&mut self, owner: NodeId) {
        let Some(frame) = self.frame_windows.get(&owner) else {
            return;
        };
        if !frame.scripts || frame.left || frame.next.is_some() || frame.automatic.is_some() {
            return;
        }
        let Some(root) = frame.document.as_ref().map(|handle| handle.id) else {
            return;
        };
        let Some(target) = frame
            .observation
            .as_ref()
            .and_then(|watch| watch.loading_child())
        else {
            return;
        };
        let Some(site) = self.frame_site(owner) else {
            return;
        };
        let id = frame.target;
        // scripts can insert sibling frames, whose startup waits for their load task
        self.starting_child_scripts = true;
        let scripts = self.install_child_scripts(owner, root, id, target, site);
        self.starting_child_scripts = false;
        if let Some(frame) = self
            .frame_windows
            .get_mut(&owner)
            .filter(|frame| frame.target == id)
        {
            frame.automatic = Some(scripts);
        }
    }

    fn load_frame(&mut self, owner: NodeId, id: u32) -> Result<(), ScriptError> {
        let Some(frame) = self.frame_windows.get_mut(&owner).filter(|frame| {
            frame.target == id && frame.next.is_none() && frame.progress == FrameProgress::Queued
        }) else {
            return Ok(());
        };
        frame.progress = FrameProgress::Loading;
        let scripts = std::mem::take(&mut frame.markup_scripts);
        if !self.document.borrow().frame_hosts.contains(&owner) {
            return Ok(());
        }
        self.start_frame_scripts(owner);
        let Some(frame) = self
            .frame_windows
            .get_mut(&owner)
            .filter(|frame| frame.target == id)
        else {
            return Ok(());
        };
        let root = frame.document.as_ref().map(|handle| handle.id);
        if let Some(root) = root {
            let scripts_run = frame.scripts;
            let mut automatic = frame.automatic.take().unwrap_or_default();
            if !self.frame_is_loading(owner, id) {
                return Ok(());
            }
            if self.has_custom_elements() {
                self.upgrade_tree(root)?;
                if !self.frame_is_loading(owner, id) {
                    return Ok(());
                }
            }
            if self.document.borrow().has_iframes {
                self.prepare_frame_trees(&[root]);
            }
            self.load_images_in(root);
            let deferred = if scripts_run {
                let (mut deferred, blocking): (Vec<_>, Vec<_>) = {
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
                for node in blocking {
                    if !self.frame_is_loading(owner, id) {
                        return Ok(());
                    }
                    self.run_markup_script(root, node, 0)?;
                }
                for (node, _) in self.take_written_scripts(root) {
                    let document = self.document.borrow();
                    let at =
                        deferred.partition_point(|&other| document.tree_order(other, node).is_lt());
                    deferred.insert(at, node);
                }
                deferred
            } else {
                Vec::new()
            };
            if !self.frame_is_loading(owner, id) {
                return Ok(());
            }
            let parsed = self.frame_windows[&owner].ready.get() != "loading";
            if !parsed {
                self.set_frame_readiness(owner, "interactive")?;
            }
            for node in deferred {
                if !self.frame_is_loading(owner, id) {
                    return Ok(());
                }
                self.run_markup_script(root, node, 0)?;
            }
            if !self.frame_is_loading(owner, id) {
                return Ok(());
            }
            self.run_document_scripts(&mut automatic, Some((owner, id)), crate::ScriptTiming::End);
            if !parsed {
                self.dispatch_frame_ready(owner, id, root)?;
            }
            self.run_document_scripts(&mut automatic, Some((owner, id)), crate::ScriptTiming::Idle);
            if !self.frame_is_loading(owner, id) {
                return Ok(());
            }
        }
        if let Some(watch) = self
            .frame_windows
            .get_mut(&owner)
            .filter(|frame| frame.target == id)
            .and_then(|frame| frame.observation.as_mut())
        {
            watch.parsed();
        }
        self.finish_frame(owner, id)
    }

    // the load events of a frame, held back until its pictures are in
    fn finish_frame(&mut self, owner: NodeId, id: u32) -> Result<(), ScriptError> {
        let Some(frame) = (self.frame_windows.get(&owner)).filter(|frame| frame.target == id)
        else {
            return Ok(());
        };
        if let Some(root) = frame.document.as_ref().map(|handle| handle.id) {
            // a script that sent the frame elsewhere leaves this load without an end
            if !self.frame_is_loading(owner, id) {
                return Ok(());
            }
            if frame.link.frame_count() != 0
                && self.frame_windows.iter().any(|(node, child)| {
                    child.parent == Some(owner)
                        && child.progress != FrameProgress::Complete
                        && self.document.borrow().frame_hosts.contains(node)
                })
            {
                self.frame_windows.get_mut(&owner).unwrap().progress =
                    FrameProgress::WaitingForChildren;
                return Ok(());
            }
            if self.frame_images_coming(owner) {
                self.hold_frame(owner, id);
                return Ok(());
            }
            if self.frame_images_pending(owner) {
                self.schedule_native_task(Native::Frame(FrameMethod::Loaded(owner, id)));
                return Ok(());
            }
            let fragment = (self.frame_windows[&owner].page_location())
                .map(|page| page.borrow().fragment().to_string())
                .filter(|fragment| !fragment.is_empty());
            if let Some(fragment) = fragment {
                self.scroll_to_named(root, &fragment)?;
                if !self.frame_is_loading(owner, id) {
                    return Ok(());
                }
            }
            self.set_frame_readiness(owner, "complete")?;
            if !self.frame_is_loading(owner, id) {
                return Ok(());
            }
            if self.frame_windows[&owner].mute_load {
                return self.dispatch_frame_load(owner);
            }
            let load = self.new_event("Event", "load".to_string(), false, false, false, true);
            self.dispatch(&load, ListenerTarget::Object(id))?;
            if self.frame_is_loading(owner, id) {
                self.fire(
                    ListenerTarget::Object(id),
                    "pageshow",
                    HostEventFields::default(),
                )?;
            }
            if !self.frame_is_loading(owner, id) {
                return Ok(());
            }
        }
        self.dispatch_frame_load(owner)
    }

    fn dispatch_frame_load(&mut self, owner: NodeId) -> Result<(), ScriptError> {
        let Some(frame) = self.frame_windows.get_mut(&owner) else {
            return Ok(());
        };
        frame.progress = FrameProgress::Complete;
        if let Some(watch) = &mut frame.observation {
            watch.completed();
        }
        let parent = frame.parent;
        if !std::mem::take(&mut frame.mute_load) {
            let id = frame.target;
            frame.firing_load = true;
            let result = self.dispatch_event(owner, "load");
            if let Some(frame) = self
                .frame_windows
                .get_mut(&owner)
                .filter(|frame| frame.target == id)
            {
                frame.firing_load = false;
            }
            result?;
        }
        self.resume_parent_frame(parent);
        Ok(())
    }

    fn resume_parent_frame(&mut self, parent: Option<NodeId>) {
        if let Some(owner) = parent
            && let Some(frame) = self.frame_windows.get_mut(&owner)
            && frame.progress == FrameProgress::WaitingForChildren
        {
            frame.progress = FrameProgress::Loading;
            let id = frame.target;
            self.schedule_native_task(Native::Frame(FrameMethod::Loaded(owner, id)));
        }
    }

    // takes what a script of a document's markup writes to it. it goes in at once, unless it
    // leaves something open or has a script to load, both of which wait for the script to end
    pub(super) fn hold_written(&mut self, root: NodeId, text: &str) -> Result<bool, ScriptError> {
        let Some(mut script) = self.frame_script.take_if(|script| script.root == root) else {
            return Ok(false);
        };
        script.written.push_str(text);
        let whole = if script.written.is_empty() || script.depth == WRITE_DEPTH {
            None
        } else {
            self.parse_whole(script.parent, &script.written)
        };
        let mut outcome = Ok(());
        if let Some(fragment) = whole {
            script.written.clear();
            outcome = self.insert_written(&mut script, fragment);
        }
        self.frame_script = Some(script);
        outcome.map(|()| true)
    }

    fn parse_whole(&self, parent: NodeId, markup: &str) -> Option<NodeId> {
        let mut document = self.document.borrow_mut();
        let (fragment, unfinished) = document.parse_fragment_in(Some(parent), markup);
        let loads = document.subtree(fragment).into_iter().any(|node| {
            matches!(
                document.script_source(node),
                Some(crate::dom::ScriptSource::External(_))
            )
        });
        if unfinished || loads {
            document.free_tree(fragment);
            return None;
        }
        Some(fragment)
    }

    fn clear_frame_handlers(&mut self, owner: NodeId, root: NodeId, url: Option<&LocationHandle>) {
        let Some(frame) = self.frame_windows.get_mut(&owner).filter(|frame| {
            frame
                .document
                .as_ref()
                .is_some_and(|handle| handle.id == root)
        }) else {
            return;
        };
        if let Some(url) = url {
            frame.link.show(&url.borrow());
            frame.page = Some(url.clone());
        }
        let target = ListenerTarget::Object(frame.target);
        self.event_listeners.remove(&target);
        self.event_handlers.retain(|(key, _), _| *key != target);
        {
            let mut inner = frame.inner.borrow_mut();
            for name in interfaces::window_handlers() {
                if let Some(Slot::Data(value)) = inner.slot_mut(name) {
                    *value = Value::Null;
                }
            }
        }
        self.quiet_document(root);
        if self.is_content_script {
            return;
        }
        // the attributes remain visible, but their old handlers must not compile again
        let document = self.document.borrow();
        let mut roots = vec![root];
        while let Some(tree) = roots.pop() {
            for node in document.descendants(tree) {
                if let Some(shadow) = document.shadow_root(node) {
                    roots.push(shadow);
                }
                if let Some(element) = document.element(node) {
                    for event in element
                        .attrs
                        .keys()
                        .filter_map(|name| name.strip_prefix("on"))
                    {
                        self.event_handlers
                            .insert((ListenerTarget::Node(node), event.to_owned()), Value::Null);
                    }
                }
            }
        }
    }

    pub(super) fn frame_document_opened(&mut self, root: NodeId) {
        let Some(owner) = self.frame_owner(root) else {
            return;
        };
        // document.open uses the entry script even when it calls through another window
        let entry = match self.frame_of_realm(self.entry_realm).map(|(node, _)| node) {
            Some(parent) if parent == owner => None,
            Some(parent) => self.frame_windows[&parent].page_location().cloned(),
            None => Some(self.location.clone()),
        };
        self.call_off_frame(owner);
        let frame = self
            .frame_windows
            .get_mut(&owner)
            .expect("owner has a frame");
        frame.ready.set("loading");
        frame.initial = false;
        frame.progress = FrameProgress::Writing;
        frame.mute_load = frame.firing_load;
        frame.markup_scripts.clear();
        frame.written_scripts = 0;
        frame.next = None;
        let url = entry.map(|page| {
            let page = page.borrow();
            let url = page.without_fragment();
            if let Some(handle) = frame.page_location() {
                handle.replace(url);
                handle.clone()
            } else {
                Rc::new(RefCell::new(url))
            }
        });
        self.clear_frame_handlers(owner, root, url.as_ref());
        for world in &mut self.content_worlds {
            world
                .runtime
                .clear_frame_handlers(owner, root, url.as_ref());
        }
    }

    pub(super) fn frame_document_closed(&mut self, root: NodeId) -> Result<(), ScriptError> {
        let Some(owner) = self.frame_owner(root) else {
            return Ok(());
        };
        let frame = self
            .frame_windows
            .get_mut(&owner)
            .expect("owner has a frame");
        if frame.progress != FrameProgress::Writing {
            return Ok(());
        }
        frame.progress = FrameProgress::Queued;
        let id = frame.target;
        if self.starting_child_scripts {
            self.schedule_native_task(Native::Frame(FrameMethod::Load(owner, id)));
            return Ok(());
        }
        self.settle_frame_stream(owner, id, true)
    }

    fn dispatch_frame_ready(
        &mut self,
        owner: NodeId,
        id: u32,
        root: NodeId,
    ) -> Result<(), ScriptError> {
        if self.frame_is_loading(owner, id) {
            let ready = self.new_event(
                "Event",
                "DOMContentLoaded".to_string(),
                true,
                false,
                false,
                true,
            );
            self.dispatch(&ready, ListenerTarget::Node(root))?;
        }
        Ok(())
    }

    fn settle_frame_stream(
        &mut self,
        owner: NodeId,
        id: u32,
        written: bool,
    ) -> Result<(), ScriptError> {
        let Some(frame) = self.frame_windows.get_mut(&owner).filter(|frame| {
            frame.target == id && frame.progress == FrameProgress::Queued && frame.next.is_none()
        }) else {
            return Ok(());
        };
        if frame.automatic.as_ref().is_none_or(Vec::is_empty) {
            return self.load_frame(owner, id);
        }
        // end and idle scripts delay load but the parser has already closed
        let Some(root) = frame.document.as_ref().map(|handle| handle.id) else {
            return Ok(());
        };
        frame.progress = FrameProgress::Loading;
        self.set_frame_readiness(owner, "interactive")?;
        self.dispatch_frame_ready(owner, id, root)?;
        if written
            && self.frame_is_loading(owner, id)
            && !self.frame_images_coming(owner)
            && !self.frame_images_pending(owner)
        {
            self.set_frame_readiness(owner, "complete")?;
        }
        if self.frame_is_loading(owner, id) {
            self.frame_windows.get_mut(&owner).unwrap().progress = FrameProgress::Queued;
        }
        Ok(())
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
            if index >= ran
                && self.live_frame_target(owner, id)
                && self.frame_windows[&owner].progress == FrameProgress::Writing
                && self.frame_windows[&owner].next.is_none()
            {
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
        let known = self
            .xml_documents
            .get(&root)
            .and_then(|facts| facts.url.clone());
        if let Some(url) = known {
            return Value::String(url.into());
        }
        let url = self.frame_owner(root).map_or_else(
            || self.location.borrow().to_string(),
            |owner| self.frame_windows[&owner].address(),
        );
        Value::String(url.into())
    }

    pub(crate) fn connected_to_document(&self, node: NodeId) -> bool {
        let doc = self.document.borrow();
        matches!(
            doc.kind(doc.shadow_including_root(node)),
            Some(crate::dom::NodeKind::Document)
        )
    }

    pub(super) fn frame_target(&self, window: &ObjectHandle, proxy: &ProxyData) -> Option<u32> {
        let target = proxy.target.borrow();
        let Value::Object(inner) = target.as_ref()? else {
            return None;
        };
        let ObjectClass::EventTarget(id) = inner.borrow().class else {
            return None;
        };
        (self
            .frame_by_target(id)
            .is_some_and(|frame| frame.window == *window && frame.document.is_some())
            || self.live_target(id).as_ref() == Some(window))
        .then_some(id)
    }

    pub(super) fn detached_window(&self, target: ListenerTarget) -> Option<ObjectHandle> {
        let ListenerTarget::Object(id) = target else {
            return None;
        };
        let object = self.live_target(id)?;
        if matches!(object.borrow().class, ObjectClass::Proxy(_)) {
            return Some(object);
        }
        self.frame_windows.iter().find_map(|(node, frame)| {
            (frame.target == id && !self.document.borrow().frame_hosts.contains(node))
                .then(|| frame.window.clone())
        })
    }

    pub(super) fn live_frame_target(&self, owner: NodeId, id: u32) -> bool {
        self.document.borrow().frame_hosts.contains(&owner)
            && self
                .frame_windows
                .get(&owner)
                .is_some_and(|frame| frame.target == id && frame.document.is_some())
    }

    fn call_location_method(
        &mut self,
        method: FrameMethod,
        owner: NodeId,
        id: u32,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        if !self.live_frame_target(owner, id) {
            return Ok(Value::Undefined);
        }
        let frame = &self.frame_windows[&owner];
        match method {
            FrameMethod::Location(..) => {
                return Ok(frame
                    .location
                    .get_or_init(|| {
                        frame.page_location().map_or_else(
                            || self.about_location(owner, id),
                            |page| Value::Location(page.clone()),
                        )
                    })
                    .clone());
            }
            FrameMethod::LocationPart(_, _, name) => {
                if let Some(page) = frame.page_location() {
                    return Self::member_location(page, name);
                }
                let url = frame.about.as_deref().expect("a frame address");
                let (base, hash) = url.split_at(url.find('#').unwrap_or(url.len()));
                let (base, search) = base.split_at(base.find('?').unwrap_or(base.len()));
                return Ok(Value::String(
                    match name {
                        "href" => url,
                        "protocol" => "about:",
                        "origin" => "null",
                        "pathname" => base.trim_start_matches("about:"),
                        "search" if search.len() > 1 => search,
                        "hash" if hash.len() > 1 => hash,
                        _ => "",
                    }
                    .into(),
                ));
            }
            FrameMethod::SetLocationPart(_, _, name) => {
                let page = frame.page_location().cloned();
                let value =
                    self.coerce_string(arguments.into_iter().next().unwrap_or(Value::Undefined))?;
                if let Some(page) = page {
                    self.set_frame_location(&page, name, &value)?;
                }
            }
            FrameMethod::HashChange(..) => {
                let event = self.host_event("hashchange", HostEventFields::default());
                for (name, value) in ["oldURL", "newURL"].into_iter().zip(arguments) {
                    event.set_field(name, value);
                }
                self.dispatch(&event, ListenerTarget::Object(id))?;
            }
            FrameMethod::Navigate(..) => {
                let reference =
                    self.coerce_string(arguments.into_iter().next().unwrap_or(Value::Undefined))?;
                self.navigate_frame_address(owner, &reference, None)?;
            }
            _ => {
                let load = match frame.page_location() {
                    Some(page) => {
                        let url = page.borrow().clone();
                        let referrer = self.referrer_from(Some(owner), None, Some(&url));
                        FrameLoad::Page(Box::new(ResourceRequest::get(url)), referrer)
                    }
                    None => FrameLoad::Attributes,
                };
                self.request_frame(owner, load);
            }
        }
        Ok(Value::Undefined)
    }

    pub(super) fn call_window_timer(
        &mut self,
        this: Value,
        default: u16,
        timer: Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        let realm = match this {
            Value::Null | Value::Undefined => default,
            Value::Window => 0,
            Value::Object(window) => {
                let Some((&owner, frame)) = self
                    .frame_windows
                    .iter()
                    .find(|(_, frame)| frame.window == window)
                else {
                    return Err(self.type_error("Illegal invocation"));
                };
                if frame.document.is_none() {
                    return Err(self.throw_value(dom_exception(
                        "SecurityError",
                        "Blocked access to a cross-origin frame.",
                    )));
                }
                self.frame_realm(owner)
                    .ok_or_else(|| self.type_error("Illegal invocation"))?
            }
            _ => return Err(self.type_error("Illegal invocation")),
        };
        self.with_realm(realm, |runtime| runtime.call(timer, arguments))
    }

    pub(super) fn call_frame_method(
        &mut self,
        method: FrameMethod,
        this: Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        let (owner, connection) = match method {
            FrameMethod::Timer(owner, id, name) => {
                if !self.live_frame_target(owner, id) {
                    return Ok(if name.starts_with("clear") || name.starts_with("cancel") {
                        Value::Undefined
                    } else {
                        Value::Number(0.0)
                    });
                }
                let realm = self.frame_windows[&owner]
                    .realm
                    .unwrap_or(self.active_realm);
                let timer = self.window_member_value(name)?;
                return self.call_window_timer(this, realm, timer, arguments);
            }
            FrameMethod::Load(owner, id) => {
                self.load_frame(owner, id)?;
                return Ok(Value::Undefined);
            }
            FrameMethod::Loaded(owner, id) => {
                self.finish_frame(owner, id)?;
                return Ok(Value::Undefined);
            }
            FrameMethod::Fetch(owner, id) => {
                self.fetch_frame(owner, id)?;
                return Ok(Value::Undefined);
            }
            FrameMethod::HashChange(owner, id)
            | FrameMethod::Location(owner, id)
            | FrameMethod::LocationPart(owner, id, _)
            | FrameMethod::SetLocationPart(owner, id, _)
            | FrameMethod::Navigate(owner, id)
            | FrameMethod::Reload(owner, id) => {
                return self.call_location_method(method, owner, id, arguments);
            }
            FrameMethod::PushState(owner, id) => {
                return self.set_frame_history(owner, id, "pushState", &arguments);
            }
            FrameMethod::ReplaceState(owner, id) => {
                return self.set_frame_history(owner, id, "replaceState", &arguments);
            }
            FrameMethod::Width(owner) | FrameMethod::Height(owner) => {
                let size = self.frame_viewport(owner);
                let side = if matches!(method, FrameMethod::Width(_)) {
                    size.width
                } else {
                    size.height
                };
                return Ok(Value::Number(f64::from(side.round())));
            }
            FrameMethod::Name(owner, id) => {
                return Ok(if self.live_frame_target(owner, id) {
                    Value::String(self.frame_windows[&owner].link.name().into())
                } else {
                    Value::Undefined
                });
            }
            FrameMethod::SetName(owner, id) => {
                let value = arguments.into_iter().next().unwrap_or(Value::Undefined);
                let name = self.coerce_string(value)?;
                if self.live_frame_target(owner, id) {
                    self.frame_windows[&owner].link.rename(name);
                }
                return Ok(Value::Undefined);
            }
            FrameMethod::Length(owner) => {
                let count = self
                    .frame_windows
                    .get(&owner)
                    .map_or(0, |_| self.child_windows(owner).frame_count());
                return Ok(Value::Number(count as f64));
            }
            FrameMethod::Event(owner) => {
                let realm = self.frame_windows.get(&owner).and_then(|frame| frame.realm);
                return Ok(realm.map_or(Value::Undefined, |realm| self.current_event(realm)));
            }
            FrameMethod::SetEvent(owner) => {
                if let Some(frame) = self.frame_windows.get(&owner) {
                    let value = arguments.into_iter().next().unwrap_or(Value::Undefined);
                    frame.inner.borrow_mut().define(
                        "event".into(),
                        Property {
                            slot: Slot::Data(value),
                            writable: true,
                            enumerable: true,
                            configurable: true,
                        },
                    );
                }
                return Ok(Value::Undefined);
            }
            FrameMethod::ScrollX(owner) | FrameMethod::ScrollY(owner) => {
                let (x, y) = (self.frame_paint_root(owner))
                    .map_or((0.0, 0.0), |root| self.scroll_position(root));
                let along = if matches!(method, FrameMethod::ScrollX(_)) {
                    x
                } else {
                    y
                };
                return Ok(Value::Number(f64::from(along)));
            }
            FrameMethod::ScrollTo(owner) | FrameMethod::ScrollBy(owner) => {
                if let Some(root) = self.frame_paint_root(owner) {
                    let relative = matches!(method, FrameMethod::ScrollBy(_));
                    self.set_window_scroll(root, &arguments, relative)?;
                }
                return Ok(Value::Undefined);
            }
            FrameMethod::Focus(owner) => {
                if self.is_live_frame(owner) && self.focused_frame != Some(owner) {
                    self.change_focus(Some(owner), None)?;
                }
                return Ok(Value::Undefined);
            }
            FrameMethod::GetSelection(owner) => {
                return Ok(self.frame_windows.get(&owner).map_or(Value::Null, |frame| {
                    Value::Selection(frame.selection.clone())
                }));
            }
            FrameMethod::MatchMedia(owner) => {
                let query =
                    self.coerce_string(arguments.first().cloned().unwrap_or(Value::Undefined))?;
                return Ok(self.match_media(query, Some(owner)));
            }
            FrameMethod::Print(owner) => {
                self.call_print(Some(owner))?;
                return Ok(Value::Undefined);
            }
            FrameMethod::Has(owner, id) => (owner, id),
            FrameMethod::Get(owner, id) | FrameMethod::Set(owner, id) => (owner, id),
            FrameMethod::Post(owner, id) => {
                if self.foreign_target(owner) == Some(id) {
                    let link = self.frame_windows[&owner].link.clone();
                    return self.post_to_link(&link, &arguments);
                }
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
            let inner = &arguments[0];
            if let Value::Object(object) = inner
                && let Some(id) = super::events::object_target(object)
            {
                if has {
                    return Ok(Value::Bool(self.has_property(inner, &key)?));
                }
                if get {
                    if let Some(&name) = FRAME_TIMERS.iter().find(|&&name| name == key)
                        && object.borrow().property(name).is_none()
                    {
                        let method = FrameMethod::Timer(owner, id, name);
                        let timer = self.native_function(Native::Frame(method), name, 1);
                        self.set_property(inner, name, timer.clone(), false)?;
                        return Ok(timer);
                    }
                    return match key.as_str() {
                        "window" | "globalThis" | "self" | "frames" => Ok(arguments[2].clone()),
                        "frameElement" | "parent" | "top" | "opener" | "event" => Ok(Value::Null),
                        "innerWidth" | "innerHeight" | "length" | "pageXOffset" | "pageYOffset"
                        | "scrollX" | "scrollY" => Ok(Value::Number(0.0)),
                        "focus" | "scroll" | "scrollTo" | "scrollBy" | "matchMedia"
                        | "getSelection" => Ok(Value::Undefined),
                        _ => self.get_property(inner, &key),
                    };
                }
                self.set_property(inner, &key, arguments[2].clone(), false)?;
                return Ok(Value::Bool(true));
            }
            return Ok(if get {
                Value::Undefined
            } else if has {
                Value::Bool(self.has_property(&arguments[0], &key)?)
            } else {
                Value::Bool(false)
            });
        }
        // any page may send a frame elsewhere, whoever it shows
        if key == "location" && !get && !has {
            let reference = self.coerce_string(arguments[2].clone())?;
            self.navigate_frame_address(owner, &reference, None)?;
            return Ok(Value::Bool(true));
        }
        let frame = &self.frame_windows[&owner];
        if frame.foreign {
            let link = frame.link.clone();
            return self.remote_member(&link, &key, get, has);
        }
        let inner = Value::Object(frame.inner.clone());
        if get {
            match key.as_str() {
                "window" | "self" | "frames" => return Ok(Value::Object(frame.window.clone())),
                "parent" => return Ok(self.frame_parent_window(owner)),
                "top" => return Ok(self.top_window()),
                "length" => {
                    return Ok(Value::Number(self.child_windows(owner).frame_count() as f64));
                }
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
            return Ok(Value::Bool(
                self.has_property(&inner, &key)? || self.frame_element_named(owner, &key).is_some(),
            ));
        }
        if get {
            match key.as_str() {
                "globalThis" => Ok(Value::Object(frame.window.clone())),
                "frameElement" => Ok(self.node_value(owner)),
                _ => {
                    if !self.has_property(&inner, &key)?
                        && let Some(named) = self.frame_element_named(owner, &key)
                    {
                        return Ok(named);
                    }
                    self.get_property(&inner, &key)
                }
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

    #[test]
    fn a_body_hands_its_window_handlers_to_the_window() {
        let source = r#"
            const b = document.body, f = () => {}, g = () => {};
            for (const name of ["onhashchange", "onload", "onerror", "onblur", "onmessage"]) {
                b[name] = f;
                const set = window[name] === f;
                window[name] = g;
                const read = b[name] === g, loose = document.createElement("body")[name] === g;
                b[name] = 5;
                console.log(name, name in b, set, read, loose, window[name]);
            }
            b.onclick = f;
            console.log(window.onclick, b.onclick === f, "onhashchange" in document.createElement("p"));
            const parsed = new DOMParser().parseFromString("<body>", "text/html").body;
            parsed.onhashchange = f;
            console.log(window.onhashchange);
            b.onhashchange = event => console.log("changed", event.currentTarget === window);
            b.onblur = event => console.log("blur", event.target === window);
            b.onerror = (...all) => { console.log("error", all.length); return true; };
            b.dispatchEvent(new Event("hashchange"));
            b.dispatchEvent(new Event("blur"));
            dispatchEvent(new Event("hashchange"));
            dispatchEvent(new Event("blur"));
            dispatchEvent(new ErrorEvent("error", { message: "x" }));
            const frame = document.querySelector("iframe"), inner = frame.contentWindow;
            inner.document.body.onhashchange = () => console.log("inner");
            console.log(typeof inner.onhashchange, inner.onhashchange === b.onhashchange);
            inner.dispatchEvent(new Event("hashchange"));
            inner.document.body.setAttribute("onerror", "parent.console.log(event, typeof lineno); return true");
            inner.dispatchEvent(new inner.ErrorEvent("error", { message: "bad" }));
        "#;
        let (_, logs) = page("<body><iframe></iframe></body>", source);
        assert_eq!(
            logs,
            [
                "onhashchange true true true true null",
                "onload true true true true null",
                "onerror true true true true null",
                "onblur true true true true null",
                "onmessage true true true true null",
                "null true false",
                "null",
                "changed true",
                "blur true",
                "error 5",
                "function false",
                "inner",
                "bad number",
            ]
        );
    }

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
    fn frame_getters_check_the_receiver_and_follow_the_attached_window() {
        let (_, logs) = page(
            "<body></body>",
            r#"
            for (const [type,tag,other] of [[HTMLFrameElement,'frame','iframe'],[HTMLIFrameElement,'iframe','frame']]) {
                const f = document.createElement(tag), foreign = document.createElement(other);
                const get = name => Object.getOwnPropertyDescriptor(type.prototype, name).get;
                console.log(f instanceof type, f instanceof HTMLElement, f.contentWindow, f.contentDocument);
                for (const key of ['contentWindow','contentDocument']) {
                    for (const wrong of [foreign, document, document.body]) {
                        try { get(key).call(wrong); console.log('accepted'); }
                        catch (e) { if (e.name !== 'TypeError') console.log(e.name); }
                    }
                }
                f.name = 'reader';
                document.body.append(f);
                const w = get('contentWindow').call(f);
                console.log(w === window.reader, window.frames[0] === w, w.frameElement === f,
                    get('contentDocument').call(f).defaultView === w, f.tabIndex);
                f.name = 'changed';
                console.log(window.reader === w, 'changed' in window, w.name);
                w.name = 'renamed';
                console.log(window.renamed === w, 'reader' in window, f.name, w.name);
                f.remove();
                console.log('renamed' in window, window.frames.length, f.contentWindow);
            }
        "#,
        );
        let once = [
            "true true null null",
            "true true true true 0",
            "true false reader",
            "true false changed renamed",
            "false 0 null",
        ];
        assert_eq!(logs, once.repeat(2));
    }

    #[test]
    fn legacy_frames_reflect_their_attributes_and_respect_opaque_documents() {
        let (_, logs) = page(
            "<body></body>",
            r#"
            const f = document.createElement('frame');
            f.frameBorder = '1';
            f.scrolling = 'yes';
            f.noResize = true;
            f.marginHeight = null;
            f.marginWidth = '8';
            console.log(f.getAttribute('frameborder'), f.getAttribute('scrolling'), f.hasAttribute('noresize'),
                f.getAttribute('marginheight') === '', f.getAttribute('marginwidth'));
            f.noResize = false;
            f.setAttribute('sandbox', '');
            document.body.append(f);
            console.log(f.hasAttribute('noresize'), f.contentDocument, f.contentWindow !== null);
            try { console.log(f.contentWindow.document); } catch (e) { console.log(e.name); }
        "#,
        );
        assert_eq!(
            logs,
            ["1 yes true true 8", "false null true", "SecurityError"]
        );
    }

    #[test]
    fn srcdoc_commits_only_the_latest_navigation_after_the_current_script() {
        let (_, logs) = page(
            "<body></body>",
            r#"
            const f = document.createElement('iframe');
            const html = text => '<p>' + text + '</p><script>parent.console.log("ran ' + text + '")<\/script>';
            f.srcdoc = html('one');
            document.body.appendChild(f);
            const view = f.contentWindow;
            const first = f.contentDocument;
            const note = () => console.log(view === f.contentWindow, f.contentDocument === first,
                f.contentDocument.URL, f.contentDocument.querySelector('p')?.textContent ?? '-');
            note();
            Promise.resolve().then(note);
            f.onload = () => {
                note();
                if (f.contentDocument.querySelector('p').textContent === 'one') {
                    f.srcdoc = html('skip');
                    note();
                    f.srcdoc = html('two');
                    note();
                } else {
                    f.srcdoc = html('cancel');
                    f.remove();
                }
            };
            "#,
        );
        assert_eq!(
            logs,
            [
                "true true about:blank -",
                "true true about:blank -",
                "ran one",
                "true false about:srcdoc one",
                "true false about:srcdoc one",
                "true false about:srcdoc one",
                "ran two",
                "true false about:srcdoc two",
            ]
        );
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
    fn built_in_function_properties_belong_to_each_frame() {
        let (_, logs) = page(
            "<iframe id=a></iframe><iframe id=b></iframe>",
            r#"const x = a.contentWindow.Array.prototype.map;
               const y = b.contentWindow.Array.prototype.map;
               const local = Array.prototype.map;
               console.log(x !== y, x !== local, Object.getPrototypeOf(x) === a.contentWindow.Function.prototype);
               console.log(Object.getOwnPropertyNames(x).join());
               for (const k of ["length", "name"]) {
                   const d = Object.getOwnPropertyDescriptor(x, k);
                   console.log(d.value, d.writable, d.enumerable, d.configurable);
               }
               Object.defineProperty(x, "name", {value:"mine"});
               delete x.length;
               Object.freeze(y);
               console.log(x.name, Object.hasOwn(x, "length"), y.name, y.length, Object.isFrozen(y));
               console.log(local.name, local.length, Object.isFrozen(local), x.call([3], n => n * 3)[0]);"#,
        );
        assert_eq!(
            logs,
            [
                "true true true",
                "length,name",
                "1 false false true",
                "map false false true",
                "mine false map 1 true",
                "map 1 false 9"
            ]
        );
    }

    #[test]
    fn window_event_is_the_event_a_listener_of_that_window_hears() {
        let (_, logs) = page(
            r#"<b id="b"></b><span id="host"></span><iframe id="f"></iframe>"#,
            "const seen = [];
            const fire = (target, type) => target.dispatchEvent(new Event(type, { bubbles: true, composed: true }));
            const tell = () => console.log(seen.splice(0).join());
            seen.push(typeof event, 'event' in window);
            b.addEventListener('outer', (e) => {
                b.addEventListener('inner', { handleEvent: (n) => seen.push(event === n) });
                fire(b, 'inner');
                seen.push(event === e);
            });
            fire(b, 'outer');
            b.onclick = (e) => seen.push(window.event === e);
            fire(b, 'click');
            seen.push(typeof event);
            tell();
            const inside = host.attachShadow({ mode: 'open' }).appendChild(document.createElement('u'));
            inside.addEventListener('shade', () => seen.push(typeof event));
            host.addEventListener('shade', (e) => seen.push(event === e));
            fire(inside, 'shade');
            tell();
            const w = f.contentWindow;
            window.report = (...values) => seen.push(...values);
            b.addEventListener('both', w.eval('(e) => parent.report(event === e, typeof parent.event)'));
            b.addEventListener('both', (e) => seen.push(event === e, typeof w.event));
            fire(b, 'both');
            w.eval('event = 5');
            seen.push(w.event);
            tell();",
        );
        assert_eq!(
            logs,
            [
                "undefined,true,true,true,true,undefined",
                "undefined,true",
                "true,undefined,true,undefined,5",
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
    fn only_the_first_same_origin_commit_inherits_the_initial_window() {
        let (_, logs) = page(
            "<body></body>",
            r#"
            const f = document.createElement('iframe');
            f.srcdoc = '<body>first</body>';
            document.body.append(f);
            const w = f.contentWindow, old = w.document;
            const loc = w.location, array = w.Array;
            w.flag = 8;
            old.flag = 7;
            w.onload = () => console.log('first window');
            w.addEventListener('test', () => console.log('window'));
            old.addEventListener('test', () => console.log('old document'));
            f.onload = () => {
                const d = f.contentDocument;
                console.log(w === f.contentWindow, array === w.Array, loc === w.location,
                    old === d, w.flag, d.flag, d.body.textContent);
                d.dispatchEvent(new Event('test'));
                w.dispatchEvent(new Event('test'));
                if (d.body.textContent === 'first') f.srcdoc = '<body>second</body>';
            };
        "#,
        );
        assert_eq!(
            logs,
            [
                "first window",
                "true true true false 8 undefined first",
                "window",
                "true false false false undefined undefined second",
            ]
        );
    }

    #[test]
    fn early_custom_elements_and_promises_follow_the_initial_window() {
        let (_, logs) = page(
            "<body></body>",
            r#"
            const f=document.createElement('iframe');
            f.srcdoc='<body><before-load></before-load></body>';
            document.body.append(f);
            const w=f.contentWindow, registry=w.customElements;
            const before=w.eval('(class Before extends HTMLElement {})');
            registry.define('before-load',before);
            registry.whenDefined('after-load').then(()=>console.log('defined'));
            f.onload=()=>{
                const d=f.contentDocument;
                console.log(w.customElements===registry,d.querySelector('before-load') instanceof before,
                    d.createElement('before-load') instanceof before);
                w.eval("customElements.define('after-load', class extends HTMLElement {})");
            };
        "#,
        );
        assert_eq!(logs, ["true true true", "defined"]);
    }

    #[test]
    fn initial_window_state_does_not_follow_a_sandboxed_document() {
        let (_, logs) = page(
            "<body></body>",
            r#"
            const f=document.createElement('iframe');
            f.srcdoc='<body>first</body>';
            document.body.append(f);
            const w=f.contentWindow;
            w.privateValue=9;
            w.onload = () => console.log('initial window');
            f.setAttribute('sandbox','allow-scripts');
            f.srcdoc='<body>opaque</body>';
            f.onload = () => {
                if (f.contentDocument === null) {
                    console.log('opaque');
                    f.removeAttribute('sandbox');
                    f.srcdoc='<body>regular</body>';
                } else {
                    console.log(w===f.contentWindow, typeof w.privateValue);
                }
            };
        "#,
        );
        assert_eq!(logs, ["opaque", "true undefined"]);
    }

    #[test]
    fn blank_addresses_keep_their_query_and_fragment() {
        let (_, logs) = page(
            "<body></body>",
            r#"
            for (const src of ['about:blank#here', 'about:blank?x#part', 'ABOUT:blank?', 'about:BLANK']) {
                const f = document.createElement('iframe');
                f.src = src;
                f.onload = () => console.log('load', f.contentDocument.URL);
                document.body.append(f);
                const loc = f.contentWindow.location;
                console.log([loc.href, loc.pathname, loc.search, loc.hash].join('|'));
            }
        "#,
        );
        assert_eq!(
            logs,
            [
                "about:blank#here|blank||#here",
                "load about:blank?x#part",
                "about:blank?x#part|blank|?x|#part",
                "load about:blank?",
                "about:blank?|blank||",
                "load about:BLANK",
                "about:BLANK|BLANK||",
            ]
        );
        for address in [
            "about:blanket",
            "about://blank",
            "about:blank/child",
            "about:srcdoc?x",
            "https://app.test/about:blank",
        ] {
            assert!(!crate::ScriptFrame::is_inherited_url(address), "{address}");
        }
    }

    #[test]
    fn initial_blank_frames_load_during_attachment() {
        let (_, logs) = page(
            "<body></body>",
            r#"
            for (const src of [null, '', 'about:blank']) {
                const f = document.createElement('iframe');
                if (src !== null) f.src = src;
                f.onload = () => console.log('load', f.contentDocument.readyState);
                document.body.appendChild(f);
                console.log('added', f.contentDocument.readyState);
                f.addEventListener('load', () => console.log('late'));
                f.contentDocument.addEventListener('DOMContentLoaded', () => console.log('late dom'));
            }
        "#,
        );
        assert_eq!(logs, ["load complete", "added complete"].repeat(3));
    }

    #[test]
    fn opening_a_frame_erases_handlers_only_in_the_replaced_document() {
        let (_, logs) = page(
            "<iframe id=f></iframe>",
            r#"
            const w=f.contentWindow, d=w.document, loc=w.location, seen=[];
            const n=d.createElement('mark'), left=d.createElement('span');
            const cb=()=>seen.push('old');
            d.body.append(n);
            for (const x of [n, d, w, left]) x.addEventListener('test',cb);
            w.onload=d.onreadystatechange=n.onclick=cb;
            n.setAttribute('onfocus', 'this.hit=true');
            console.log(typeof n.onfocus, d.open()===d, d.readyState);
            console.log(w.onload===null, d.onreadystatechange===null, n.onclick===null,
                        n.onfocus===null, n.getAttribute('onfocus'));
            for (const x of [n, d, w]) x.dispatchEvent(new Event('test'));
            console.log(seen.length);
            left.dispatchEvent(new Event('test'));
            d.addEventListener('readystatechange',()=>seen.push(d.readyState));
            d.write('<!doctype html><body>fresh</body>');
            d.close();
            console.log(d.readyState, loc===w.location, d.URL===location.href, loc.href===d.URL);
            setTimeout(()=>console.log(seen.join('/')),0);
        "#,
        );
        assert_eq!(
            logs,
            [
                "function true loading",
                "true true true true this.hit=true",
                "0",
                "complete true true true",
                "old/interactive/complete",
            ]
        );
    }

    #[test]
    fn reopening_a_frame_inside_its_load_handler_does_not_repeat_the_event() {
        let (_, logs) = page(
            "<iframe id=f srcdoc='<body>first'></iframe>",
            r#"
            let loads=0;
            function replace(label) {
                const d=f.contentDocument;
                d.open();
                f.contentWindow.onload=()=>console.log(label,'window');
                d.addEventListener('DOMContentLoaded',()=>console.log(label,'dom'));
                d.write('<!doctype html><p>fresh</p>');
                d.close();
                console.log(label,d.readyState);
            }
            f.onload=()=>{
                console.log('load', ++loads);
                if (loads===1) {
                    replace('inside');
                    setTimeout(()=>replace('later'),0);
                }
            };
        "#,
        );
        assert_eq!(
            logs,
            [
                "load 1",
                "inside dom",
                "inside complete",
                "later dom",
                "later window",
                "load 2",
                "later complete",
            ]
        );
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
    fn what_a_script_in_the_head_writes_goes_where_it_belongs() {
        let (_, logs) = page(
            "<iframe id=f></iframe>",
            "const d = f.contentDocument;
             const show = markup => {
                 d.open();
                 d.write(markup);
                 d.close();
                 const names = part => [...part.children].map(e => e.id || e.localName).join();
                 console.log(names(d.head) + '|' + names(d.body));
             };
             const write = text => '<script>' + text + '<\\/script>';
             show('<style></style>' + write('[1, 2].forEach(n => document.write(`<p id=p${n}></p>`))'));
             show(write('document.write(`<meta><title>t</title> <p></p><link>`)') + '<style></style>' + write('document.write(`<i></i>`)') + '<b></b>');
             show('<head>' + write('document.write(`<meta>`); document.write(`<u></u>`)') + '<style></style></head><body><b></b>');
             show(write('document.write(`<meta>`)') + '<style></style><b></b>');",
        );
        assert_eq!(
            logs,
            [
                "style,script|p1,p2",
                "script,meta,title|p,link,style,script,i,b",
                "script,meta|u,style,b",
                "script,meta,style|b",
            ]
        );
    }

    #[test]
    fn a_script_that_writes_itself_ends() {
        std::thread::Builder::new()
            .stack_size(crate::host::ENGINE_STACK)
            .spawn(|| {
                let (_, logs) = page(
                    "<iframe id=f srcdoc=\"<script>parent.n = (parent.n || 0) + 1; document.write(document.currentScript.outerHTML)</script>\"></iframe>",
                    "f.onload = () => console.log(n)",
                );
                assert_eq!(logs, ["21"]);
            })
            .unwrap()
            .join()
            .unwrap();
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
    fn frame_readiness_follows_the_document_through_load() {
        let (_, logs) = page(
            r#"<iframe srcdoc='<script>
            const mark=(name,e)=>parent.console.log(name,document.readyState,e ? e.bubbles : "-");
            mark("begin");
            document.addEventListener("readystatechange", e=>mark("change",e));
            document.addEventListener("DOMContentLoaded", e=>mark("parsed",e));
            window.addEventListener("load",e=>mark("load",e));
        </script><p>Content</p>'></iframe>"#,
            "",
        );
        assert_eq!(
            logs,
            [
                "begin loading -",
                "change interactive false",
                "parsed interactive true",
                "change complete false",
                "load complete false",
            ]
        );
    }

    #[test]
    fn a_retained_window_cannot_reach_a_reconnected_frame() {
        let (_, logs) = page(
            r#"<iframe id="box" srcdoc="<p>first</p>"></iframe>"#,
            r#"
            const box=document.getElementById("box"), w=box.contentWindow, d=w.document;
            const heard=()=>console.log("unexpected");
            w.notes=9;
            w.addEventListener("custom",heard);
            box.remove();
            console.log(w.closed,w===w.window,w.self===w,w.frames===w,w.document===d,
                w.parent===null,w.top===null,w.frameElement===null,d.defaultView===null,d.readyState);
            console.log(w.notes,w.notes=11,w.notes,typeof w.addEventListener);
            w.addEventListener("custom",heard);
            const e=new Event("custom");
            console.log(w.dispatchEvent(e),e.target===w);
            w.removeEventListener("custom",heard);
            document.body.append(box);
            console.log(w.closed,w!==box.contentWindow,w.document===d,w.document!==box.contentDocument);
            console.log(w.setTimeout(heard,1),w.setInterval(heard,1),w.requestAnimationFrame(heard));
            box.contentWindow.dispatchEvent(new Event("custom"));
        "#,
        );
        assert_eq!(
            logs,
            [
                "true true true true true true true true true complete",
                "9 11 11 function",
                "true true",
                "true true true true",
                "0 0 0"
            ]
        );
    }

    #[test]
    fn a_removed_opaque_frame_never_exposes_its_inner_window() {
        let (_, logs) = page(
            r#"<iframe sandbox id="box" srcdoc="<p>inner</p>"></iframe>"#,
            r#"
            const box=document.getElementById("box"), w=box.contentWindow;
            box.remove();
            console.log(w.closed,typeof w.document,typeof w.addEventListener);
        "#,
        );
        assert_eq!(logs, ["true undefined undefined"]);
    }

    #[test]
    fn replaced_documents_stop_before_their_remaining_load_events() {
        for action in [
            "parent.document.getElementById(\"box\").remove()",
            "parent.document.getElementById(\"box\").srcdoc=\"<p>next</p>\"",
        ] {
            for early in [true, false] {
                let (begin, interactive) = if early { (action, "") } else { ("", action) };
                let (_, logs) = page(
                    &format!(
                        r#"<iframe id="box" srcdoc='<script>
                    const mark=name=>parent.console.log(name,document.readyState);
                    mark("begin");
                    {begin};
                    document.addEventListener("readystatechange",()=>{{
                        mark("change");
                        if(document.readyState==="interactive"){{ {interactive}; }}
                    }});
                    document.addEventListener("DOMContentLoaded",()=>mark("parsed"));
                    window.addEventListener("load",()=>mark("load"));
                </script><body>first'></iframe>"#
                    ),
                    "",
                );
                let expected = ["begin loading", "change interactive", "change complete"];
                assert_eq!(
                    logs,
                    &expected[..if early { 1 } else { 3 }],
                    "{action} early={early}"
                );
            }
        }
    }

    #[test]
    fn embedded_worlds_share_a_limit_until_their_documents_leave() {
        let (page, _) = page("<iframe srcdoc='<p>child'></iframe>", "");
        let child = page.frame_windows.values().next().unwrap();
        let mut world = ScriptRuntime::new(page.document.clone());
        world.content_parent = Rc::downgrade(&child.link);
        let mut slots = (0..crate::ScriptFrame::MAX_CHILD_WORLDS)
            .map(|_| page.reserve_child_world().unwrap())
            .collect::<Vec<_>>();
        assert!(world.reserve_child_world().is_none());
        slots.pop();
        let last = world.reserve_child_world().unwrap();
        assert!(page.reserve_child_world().is_none());
        drop(last);
        assert!(page.reserve_child_world().is_some());
    }

    #[test]
    fn discarded_frames_release_their_realms_between_batches() {
        let (mut runtime, _) = page("<body></body>", "");
        for _ in 0..2 {
            runtime.execute(r#"
                document.body.innerHTML = "<iframe srcdoc='<p>frame</p>'></iframe>".repeat(8);
                for (const frame of document.querySelectorAll('iframe')) void frame.contentWindow.Array;
            "#).unwrap();
            assert!(runtime.extra_realms.iter().flatten().count() >= 8);
            runtime.execute("document.body.innerHTML = ''").unwrap();
            for _ in 0..3 {
                runtime.advance_time(16).unwrap();
            }
            assert!(runtime.extra_realms.is_empty());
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

    #[test]
    fn hot_code_of_a_frame_and_its_page_keep_their_own_globals_and_arrays() {
        let (_, logs) = page(
            r#"<iframe id="f" srcdoc="<script>
                var tag = 'frame'; let step = 1; const list = [];
                function self_() { return this }
                function name() { return tag }
                function add(n) { const out = []; for (let i = 0; i < n; i++) { out.push(i); step += 0 } return out }
                function each(back, n) { let last; for (let i = 0; i < n; i++) last = back(); return last }
            </script>"></iframe>"#,
            "var tag = 'page'; function mine() { return tag } function whole() { return this } function made() { return [1] }
             f.onload = () => {
                const w = f.contentWindow; let a, b, c, d;
                for (let i = 0; i < 3000; i++) { a = w.name(); b = mine(); c = w.self_(); d = w.add(3); [w.name, mine][i % 2]() }
                console.log(a, b, c === w, whole() === window, c === window);
                console.log(d.length, d instanceof Array, d instanceof w.Array, Array.isArray(d), d.concat([9]).join());
                console.log(w.each(mine, 3000), w.each(w.name, 3000), w.each(whole, 3000) === window, w.each(w.self_, 3000) === w);
                console.log(w.each(made, 3000) instanceof Array, w.each(() => w.add(1), 3000) instanceof Array);
                w.tag = 'changed'; console.log(w.each(w.name, 3000), mine());
                w.Array.prototype.push = () => 'patched'; console.log(w.add(2).length, made().push(1));
             }",
        );
        assert_eq!(
            logs,
            [
                "frame page true true false",
                "3 false true true 0,1,2,9",
                "page frame true true",
                "true false",
                "changed page",
                "0 2",
            ]
        );
    }

    fn page_with_address(html: &str, source: &str) -> Vec<String> {
        let document = crate::dom::Document::parse(html).expect("document");
        let mut runtime = ScriptRuntime::with_resources(
            Rc::new(RefCell::new(document)),
            crate::ResourceBundle::default(),
            AppUrl::parse("https://app.ceri.invalid/").expect("address"),
        );
        runtime.load_document_frames();
        runtime.execute(source).expect("page script");
        for _ in 0..5 {
            runtime.advance_time(10).expect("time");
        }
        runtime.logs().to_vec()
    }

    #[test]
    fn modules_of_a_frame_run_before_its_load_and_belong_to_it() {
        let logs = page_with_address(
            r#"<iframe id="f" srcdoc="<script type=module>parent.console.log('module', window !== parent)</script>"></iframe>"#,
            "f.onload = () => console.log('load')",
        );
        assert_eq!(logs, ["module true", "load"]);
    }

    #[test]
    fn code_of_a_frame_goes_on_in_it_after_an_await() {
        let (_, logs) = page(
            r#"<iframe id="f" srcdoc="<p id=here></p><script>
                async function wait(on) { await on; parent.console.log(!!document.getElementById('here'), window !== parent, [] instanceof Array) }
                function* count() { yield window !== parent; yield [] instanceof Array }
            </script>"></iframe>"#,
            "f.onload = async () => { const w = f.contentWindow; w.wait(Promise.resolve()); w.wait(1); const it = w.count(); console.log(it.next().value, it.next().value) }",
        );
        assert_eq!(logs, ["true true", "true true true", "true true true"]);
    }

    #[test]
    fn a_frame_defines_custom_elements_of_its_own() {
        let define = "class A extends HTMLElement {
                constructor() { super(); this.attachShadow({ mode: 'open' }).append(document.createElement('x-b')) }
                connectedCallback() { say(this.localName + ' in') }
                disconnectedCallback() { say(this.localName + ' out') }
                static observedAttributes = ['k'];
                attributeChangedCallback(name, old, now) { say(name + now) } }
            class B extends HTMLElement { connectedCallback() { say('b in') } }
            customElements.define('x-b', B); customElements.define('x-a', A);
            const a = document.querySelector('x-a'); a.setAttribute('k', 1);
            say(a instanceof A, customElements.get('x-a') === A, document.createElement('x-a') instanceof A);
            a.remove()";
        let (mut runtime, logs) = page(
            &format!(
                r#"<x-a></x-a><iframe id="f" srcdoc="<x-a></x-a><script>const say = (...a) => parent.console.log('frame', ...a); {define}</script>"></iframe>"#
            ),
            &format!(
                "const say = (...a) => console.log('page', ...a); {define}; say(f.contentWindow.customElements !== customElements)"
            ),
        );
        let steps = |who: &str| {
            ["b in", "x-a in", "k1", "true true true", "x-a out"]
                .map(|step| format!("{who} {step}"))
        };
        for who in ["frame", "page"] {
            let mut said: Vec<_> = (logs.iter())
                .filter(|line| line.starts_with(who) && *line != "page true")
                .cloned()
                .collect();
            said[..2].sort();
            assert_eq!(said, steps(who));
        }
        runtime.execute("f.remove()").expect("removed");
        runtime.advance_time(10).expect("time");
        assert_eq!(runtime.custom_registered, 2);
    }

    #[test]
    fn a_node_takes_its_interface_from_the_window_of_its_document() {
        let (mut runtime, _) = page(
            r#"<p></p><iframe id="f" srcdoc="<i></i><script>top.met = parent.document.querySelector('p') instanceof parent.HTMLParagraphElement</script>"></iframe>"#,
            "",
        );
        runtime
            .execute(
                "const inner = f.contentDocument.querySelector('i');
                document.body.title = [met, inner instanceof HTMLElement, inner instanceof f.contentWindow.HTMLElement]",
            )
            .expect("read");
        let document = runtime.document.borrow();
        let body = document.body().expect("body");
        assert_eq!(
            document.element(body).and_then(|body| body.attr("title")),
            Some("true,false,true")
        );
    }

    #[test]
    fn what_is_ticked_or_typed_in_a_frame_is_no_state_of_the_page_around_it() {
        let (mut runtime, _) = page(
            r#"<input id="own" type="checkbox"><iframe id="f" srcdoc="<input type='checkbox'><input id='text'>"></iframe>"#,
            "",
        );
        runtime
            .execute(
                "own.checked = true;
                const inner = f.contentDocument, [box, text] = inner.querySelectorAll('input');
                box.checked = true;
                text.value = 'typed';
                text.focus();
                document.body.title = [inner.querySelectorAll(':checked').length, inner.querySelectorAll(':focus').length, document.querySelectorAll(':checked').length]",
            )
            .expect("changed");
        let state = runtime.style_state(None);
        let document = runtime.document.borrow();
        let body = document.body().expect("body");
        let own = document.children(body)[0];
        assert_eq!(state.checked.iter().copied().collect::<Vec<_>>(), [own]);
        assert!(state.control_values.is_empty());
        assert_eq!(state.focused, None);
        assert_eq!(
            document.element(body).and_then(|body| body.attr("title")),
            Some("1,1,1")
        );
    }

    #[test]
    fn a_removed_frame_keeps_its_variables_through_a_minor_collection() {
        let (mut runtime, _) = page(
            r#"<iframe id="f" srcdoc="<script>let held; function set(v) { held = { v: [v] } } function get() { return held.v[0] }</script>"></iframe>"#,
            "f.onload = () => { keep = { set: f.contentWindow.set, get: f.contentWindow.get }; f.remove() }",
        );
        runtime.collect_garbage();
        runtime.execute("keep.set(5)").expect("set");
        runtime.collect_auto();
        runtime
            .execute("fill = []; for (let i = 0; i < 4000; i++) fill.push({ no: [i] }); console.log(keep.get())")
            .expect("get");
        assert_eq!(runtime.logs().last().map(String::as_str), Some("5"));
    }

    #[test]
    fn all_that_a_frames_window_offers_outlives_collections() {
        let (mut runtime, _) = page(
            r#"<iframe id="f" srcdoc="<p>a</p><script>
            // reads all there is, a few steps deep, and keeps none of it
            function walk() {
                const seen = new Set([parent, parent.document]);
                const visit = (thing, depth) => {
                    if (Object(thing) !== thing || seen.has(thing)) return;
                    seen.add(thing);
                    for (let from = depth < 3 && thing; from; from = Object.getPrototypeOf(from))
                        for (const name of Reflect.ownKeys(from)) {
                            let found;
                            try { found = thing[name] } catch { continue }
                            visit(found, depth + 1);
                        }
                };
                visit(window, 0);
                return seen.size;
            }
            </script>"></iframe>"#,
            "",
        );
        let mut walk = || {
            let count = runtime.eval_script_value("f.contentWindow.walk()");
            runtime.collect_auto();
            runtime.collect_garbage();
            // what was freed is taken again
            runtime
                .execute("Array.from({ length: 20000 }, (_, i) => ({ i }))")
                .expect("others");
            let count = count.expect("a walk").string_value();
            count.parse::<u32>().expect("a number")
        };
        let first = walk();
        assert!(first > 3000, "{first}");
        for _ in 0..2 {
            let again = walk();
            assert!(again > 3000, "{again}");
        }
    }

    #[test]
    fn a_removed_frame_is_freed_whatever_its_scripts_left() {
        for (left, script) in [
            (0, "const a = document.querySelector('p'); a.own = () => a"),
            (
                0,
                "class A extends HTMLElement {} customElements.define('x-a', A); document.body.append(new A())",
            ),
            (
                0,
                "new MutationObserver(() => 1).observe(document.body, { childList: true })",
            ),
            (
                0,
                "new ResizeObserver(() => 1).observe(document.body); new IntersectionObserver(() => 1).observe(document.body)",
            ),
            (
                0,
                "matchMedia('(width > 3px)').addEventListener('change', () => 1)",
            ),
            (
                0,
                "new PerformanceObserver(() => 1).observe({ entryTypes: ['mark'] })",
            ),
            (
                0,
                "parent.document.addEventListener('click', () => 1); parent.document.body.title = 'met'",
            ),
            (
                0,
                "const drawn = document.createElement('canvas').getContext('2d'); drawn.own = () => drawn; drawn.fillRect(0, 0, 1, 1)",
            ),
            (
                0,
                "const image = new Image(); image.onload = () => 1; image.src = 'data:image/gif;base64,R0lGODlhAQABAAAAACw='",
            ),
            (1, "parent.kept = () => document"),
            (
                1,
                "parent.document.body.kept = document.createElement('canvas').getContext('2d'); parent.document.body.kept.own = () => 1",
            ),
        ] {
            let (mut runtime, _) = page(
                &format!(
                    r#"<iframe id="f" srcdoc="<p></p><script>for (let i = 0; i < 6000; i++) document.body.append(document.createElement('b')); {script}</script>"></iframe>"#
                ),
                "",
            );
            runtime.execute("f.remove()").expect("removed");
            runtime.advance_time(10).expect("time");
            for _ in 0..2 {
                runtime.node_ceiling = 0;
                runtime.drain_microtasks().expect("drained");
            }
            assert_eq!(
                runtime.extra_realms.iter().flatten().count(),
                left,
                "{script}"
            );
        }
    }
}
