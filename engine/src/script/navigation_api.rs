// window.navigation: the entries of this document's own site around the current one, and the
// navigate event that lets a page take a navigation over

use super::events::{EventRecord, ListenerTarget};
use super::object::{JsObject, ObjectClass, ObjectHandle, Property, new_object};
use super::operations::{is_callable, is_primitive};
use super::realm::{Builder, Native};
use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NavigationShape {
    Destination,
    Transition,
    Activation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EntryMember {
    Url,
    Key,
    Id,
    Index,
    SameDocument,
    State,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NavigationMember {
    Entries,
    CurrentEntry,
    CanGoBack,
    CanGoForward,
    Transition,
    Activation,
    Navigate,
    Reload,
    TraverseTo,
    Back,
    Forward,
    UpdateCurrentEntry,
    Entry(EntryMember),
    Field(NavigationShape, &'static str),
    DestinationState,
    HandlerDone(u64),
    HandlerFailed(u64),
}

use NavigationMember as Member;

// what a document knows of a history entry of its site
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct EntryRecord {
    url: AppUrl,
    key: String,
    id: String,
    state: CloneValue,
    same_document: bool,
}

impl HistoryState {
    fn with_navigation(navigation: CloneValue) -> Self {
        Self {
            navigation,
            ..Self::default()
        }
    }

    pub(crate) fn key(&self) -> &str {
        &self.key
    }

    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    // an entry that takes another's place keeps its key
    pub(crate) fn take_place_of(&mut self, replaced: &HistoryState) {
        self.key.clone_from(&replaced.key);
    }

    pub(crate) fn update(&mut self, record: &EntryRecord) {
        self.navigation = record.state.clone();
    }

    pub(crate) fn record(&self, url: AppUrl, same_document: bool) -> EntryRecord {
        EntryRecord {
            url,
            key: self.key.clone(),
            id: self.id.clone(),
            state: self.navigation.clone(),
            same_document,
        }
    }
}

impl EntryRecord {
    pub(crate) fn id(&self) -> &str {
        &self.id
    }
}

struct Entry {
    record: RefCell<EntryRecord>,
    object: RefCell<Option<ObjectHandle>>,
}

impl Entry {
    fn new(record: EntryRecord) -> Rc<Self> {
        Rc::new(Self {
            record: RefCell::new(record),
            object: RefCell::new(None),
        })
    }

    fn trace(&self, tracer: &mut super::heap::Tracer) {
        if let Some(object) = &*self.object.borrow() {
            tracer.mark_object(object.clone());
        }
    }
}

// the promises navigate() and its siblings hand out
#[derive(Clone)]
struct Tracker {
    committed: PromiseHandle,
    finished: PromiseHandle,
    info: Value,
}

impl Tracker {
    fn trace(&self, tracer: &mut super::heap::Tracer) {
        tracer.trace_promise(&self.committed);
        tracer.trace_promise(&self.finished);
        tracer.trace_value(&self.info);
    }
}

// what the caller of the next navigation says about it
#[derive(Default)]
pub(super) struct NextNavigation {
    tracker: Option<Tracker>,
    state: Option<CloneValue>,
    // navigate() with history: "push" adds an entry even for the same url
    push: bool,
    pub(super) source: Option<NodeId>,
    pub(super) download: Option<String>,
    pub(super) form_data: Option<Value>,
}

struct Ongoing {
    id: u64,
    event: Rc<EventRecord>,
    signal: AbortSignalHandle,
    tracker: Option<Tracker>,
    kind: &'static str,
    same_document: bool,
    intercepted: bool,
    committed: bool,
    handlers: Vec<Value>,
    waiting: usize,
    keeps_focus: bool,
    keeps_scroll: bool,
    scrolled: bool,
    focused: Option<NodeId>,
}

struct Transition {
    id: u64,
    object: ObjectHandle,
    committed: PromiseHandle,
    finished: PromiseHandle,
}

struct ActivationRecord {
    kind: &'static str,
    from: Option<Rc<Entry>>,
    object: Option<ObjectHandle>,
}

#[derive(Default)]
pub(super) struct Navigation {
    entries: Vec<Rc<Entry>>,
    // where the first of the entries is in the whole history
    offset: usize,
    // the entry objects script has seen, by their event target
    made: HashMap<u32, Rc<Entry>>,
    object: Option<ObjectHandle>,
    // whether script asked for window.navigation; nothing can be listening before
    seen: Cell<bool>,
    activation: Option<ActivationRecord>,
    pub(super) next: NextNavigation,
    // a trusted click is being acted on
    pub(super) by_user: bool,
    ongoing: Option<Ongoing>,
    transition: Option<Transition>,
    // the traversals asked for by key and not begun
    upcoming: HashMap<String, Tracker>,
    last_id: u64,
}

impl Navigation {
    pub(super) fn trace(&self, tracer: &mut super::heap::Tracer) {
        for object in self.object.iter().chain(
            self.activation
                .iter()
                .filter_map(|activation| activation.object.as_ref()),
        ) {
            tracer.mark_object(object.clone());
        }
        let from = self
            .activation
            .iter()
            .filter_map(|activation| activation.from.as_ref());
        for entry in self.entries.iter().chain(from) {
            entry.trace(tracer);
        }
        for tracker in self.upcoming.values().chain(self.next.tracker.as_ref()) {
            tracker.trace(tracer);
        }
        if let Some(data) = &self.next.form_data {
            tracer.trace_value(data);
        }
        if let Some(ongoing) = &self.ongoing {
            tracer.trace_event(&ongoing.event);
            tracer.trace_abort_signal(&ongoing.signal);
            if let Some(tracker) = &ongoing.tracker {
                tracker.trace(tracer);
            }
            for handler in &ongoing.handlers {
                tracer.trace_value(handler);
            }
        }
        if let Some(transition) = &self.transition {
            tracer.mark_object(transition.object.clone());
            tracer.trace_promise(&transition.committed);
            tracer.trace_promise(&transition.finished);
        }
    }

    pub(super) fn prune(&mut self, live: impl Fn(&u32) -> bool) {
        self.made.retain(|id, _| live(id));
    }

    fn position(&self, entry: &Rc<Entry>) -> Option<usize> {
        self.entries.iter().position(|kept| Rc::ptr_eq(kept, entry))
    }
}

pub(super) struct NavigationInterfaces {
    navigation: ObjectHandle,
    entry: ObjectHandle,
    destination: ObjectHandle,
    transition: ObjectHandle,
    activation: ObjectHandle,
}

pub(super) fn create(
    build: &Builder,
    object: &ObjectHandle,
    event_target: &ObjectHandle,
    globals: &mut Vec<(&'static str, Value)>,
) -> NavigationInterfaces {
    let mut interface = |name: &'static str,
                         parent: &ObjectHandle,
                         getters: &[(&str, Member)],
                         methods: &[(&str, Member, u32)]| {
        let prototype = new_object(JsObject::with_prototype(
            Some(parent.clone()),
            ObjectClass::Ordinary,
        ));
        for &(key, member) in getters {
            build.getter(&prototype, key, Native::Navigation(member), None);
        }
        for &(key, member, length) in methods {
            build.method(&prototype, key, Native::Navigation(member), length);
        }
        prototype.borrow_mut().define(
            symbol_key!(toStringTag).to_string(),
            Property::hidden(Value::String(name.into())),
        );
        let constructor = build.constructor(Native::IllegalConstructor, name, 0, &prototype);
        globals.push((name, Value::Object(constructor)));
        prototype
    };
    use NavigationShape::{Activation, Destination, Transition};
    NavigationInterfaces {
        navigation: interface(
            "Navigation",
            event_target,
            &[
                ("currentEntry", Member::CurrentEntry),
                ("transition", Member::Transition),
                ("activation", Member::Activation),
                ("canGoBack", Member::CanGoBack),
                ("canGoForward", Member::CanGoForward),
            ],
            &[
                ("entries", Member::Entries, 0),
                ("updateCurrentEntry", Member::UpdateCurrentEntry, 1),
                ("navigate", Member::Navigate, 1),
                ("reload", Member::Reload, 0),
                ("traverseTo", Member::TraverseTo, 1),
                ("back", Member::Back, 0),
                ("forward", Member::Forward, 0),
            ],
        ),
        entry: interface(
            "NavigationHistoryEntry",
            event_target,
            &[
                ("url", Member::Entry(EntryMember::Url)),
                ("key", Member::Entry(EntryMember::Key)),
                ("id", Member::Entry(EntryMember::Id)),
                ("index", Member::Entry(EntryMember::Index)),
                ("sameDocument", Member::Entry(EntryMember::SameDocument)),
            ],
            &[("getState", Member::Entry(EntryMember::State), 0)],
        ),
        destination: interface(
            "NavigationDestination",
            object,
            &[
                ("url", Member::Field(Destination, "url")),
                ("key", Member::Field(Destination, "key")),
                ("id", Member::Field(Destination, "id")),
                ("index", Member::Field(Destination, "index")),
                ("sameDocument", Member::Field(Destination, "sameDocument")),
            ],
            &[("getState", Member::DestinationState, 0)],
        ),
        transition: interface(
            "NavigationTransition",
            object,
            &[
                (
                    "navigationType",
                    Member::Field(Transition, "navigationType"),
                ),
                ("from", Member::Field(Transition, "from")),
                ("to", Member::Field(Transition, "to")),
                ("committed", Member::Field(Transition, "committed")),
                ("finished", Member::Field(Transition, "finished")),
            ],
            &[],
        ),
        activation: interface(
            "NavigationActivation",
            object,
            &[
                ("from", Member::Field(Activation, "from")),
                ("entry", Member::Field(Activation, "entry")),
                (
                    "navigationType",
                    Member::Field(Activation, "navigationType"),
                ),
            ],
            &[],
        ),
    }
}

// one navigation as its navigate event announces it
pub(super) struct Proposal {
    pub(super) kind: &'static str,
    pub(super) url: AppUrl,
    pub(super) same_document: bool,
    // pushState and replaceState, which never count as a change of the fragment alone
    pub(super) classic: bool,
    pub(super) cancelable: bool,
    // the entry to add, for a page that takes the navigation over
    pub(super) state: HistoryState,
}

// whether a document at one url may show the other without loading it
pub(super) fn same_site(a: Option<&crate::weburl::Url>, b: Option<&crate::weburl::Url>) -> bool {
    a.zip(b).is_some_and(|(a, b)| {
        a.scheme() == b.scheme()
            && a.username() == b.username()
            && a.password() == b.password()
            && a.host() == b.host()
    })
}

fn text(value: &str) -> Value {
    Value::String(value.into())
}

fn aborted() -> Value {
    dom_exception("AbortError", "Navigation was aborted")
}

impl ScriptRuntime {
    // window.navigation
    pub(super) fn navigation_object(&self) -> Value {
        self.navigation.seen.set(true);
        self.navigation
            .object
            .clone()
            .map_or(Value::Null, Value::Object)
    }

    pub(super) fn create_navigation(&mut self) {
        let prototype = self.intrinsics.navigation.navigation.clone();
        self.navigation.object = Some(self.new_event_target(prototype));
    }

    // whether the value is what a member of a navigation event's init has to be
    pub(super) fn navigation_value_is(&self, class: &str, value: &Value) -> bool {
        match (class, value) {
            ("AbortSignal", Value::AbortSignal(_)) => true,
            ("AudioBuffer", value) => self.is_audio_buffer(value),
            ("TaskPriority", value) => {
                scheduler::TaskPriority::parse(&value.string_value()).is_some()
            }
            ("double", value) => !matches!(value, Value::Undefined),
            ("NavigationDestination", Value::Object(object)) => matches!(
                &object.borrow().class,
                ObjectClass::Navigation(record) if record.0 == NavigationShape::Destination
            ),
            ("NavigationHistoryEntry", Value::Object(object)) => matches!(
                object.borrow().class,
                ObjectClass::EventTarget(id) if self.navigation.made.contains_key(&id)
            ),
            _ => false,
        }
    }

    fn navigation_target(&self) -> Option<ListenerTarget> {
        match self.navigation.object.as_ref()?.borrow().class {
            ObjectClass::EventTarget(id) => Some(ListenerTarget::Object(id)),
            _ => None,
        }
    }

    // a document no host gave a history, such as a frame's, has its own entry alone
    fn ensure_entries(&mut self) {
        if self.navigation.entries.is_empty() {
            let url = self.location.borrow().clone();
            self.navigation.offset = self.history.borrow().index;
            self.navigation.entries = vec![Entry::new(HistoryState::default().record(url, true))];
        }
    }

    fn entry_index(&self) -> usize {
        self.history
            .borrow()
            .index
            .saturating_sub(self.navigation.offset)
            .min(self.navigation.entries.len().saturating_sub(1))
    }

    fn current_entry(&mut self) -> Rc<Entry> {
        self.ensure_entries();
        self.navigation.entries[self.entry_index()].clone()
    }

    fn entry_object(&mut self, entry: &Rc<Entry>) -> Value {
        if let Some(object) = &*entry.object.borrow() {
            return Value::Object(object.clone());
        }
        let object = self.new_event_target(self.intrinsics.navigation.entry.clone());
        if let ObjectClass::EventTarget(id) = object.borrow().class {
            self.navigation.made.insert(id, entry.clone());
        }
        *entry.object.borrow_mut() = Some(object.clone());
        Value::Object(object)
    }

    fn current_entry_object(&mut self) -> Value {
        let entry = self.current_entry();
        self.entry_object(&entry)
    }

    // the entries the host has for this document's site; the objects of those that stay do too
    pub(crate) fn set_navigation_entries(&mut self, records: Vec<EntryRecord>, offset: usize) {
        let _heap = heap::enter(self.heap_id);
        for world in &mut self.content_worlds {
            world
                .runtime
                .set_navigation_entries(records.clone(), offset);
        }
        let old = std::mem::take(&mut self.navigation.entries);
        self.navigation.entries = records
            .into_iter()
            .map(|record| {
                match old
                    .iter()
                    .find(|entry| entry.record.borrow().id == record.id)
                {
                    Some(entry) => {
                        *entry.record.borrow_mut() = record;
                        entry.clone()
                    }
                    None => Entry::new(record),
                }
            })
            .collect();
        self.navigation.offset = offset;
        for entry in old {
            if self.navigation.position(&entry).is_none() {
                *entry.object.borrow_mut() = None;
            }
        }
    }

    pub(crate) fn set_navigation_activation(
        &mut self,
        kind: &'static str,
        from: Option<EntryRecord>,
    ) {
        let from = from.map(|record| {
            let known = self
                .navigation
                .entries
                .iter()
                .find(|entry| entry.record.borrow().id == record.id);
            known.cloned().unwrap_or_else(|| Entry::new(record))
        });
        self.navigation.activation = Some(ActivationRecord {
            kind,
            from,
            object: None,
        });
    }

    // whether the document agrees with the host on the current entry; one with changes the
    // host has yet to take is ahead of it
    pub(crate) fn knows_entry(&self, id: &str) -> bool {
        let Some(entry) = self.navigation.entries.get(self.entry_index()) else {
            return false;
        };
        entry.record.borrow().id == id
            || self.pending_history.iter().any(|request| {
                matches!(
                    request,
                    NavigationRequest::PushState { .. } | NavigationRequest::ReplaceState { .. }
                )
            })
    }

    pub(super) fn inherit_history(&mut self, page: &Self) -> Result<(), ScriptError> {
        let history = page.history.borrow();
        self.set_history_position(history.length, history.index);
        let entries = page
            .navigation
            .entries
            .iter()
            .map(|entry| entry.record.borrow().clone())
            .collect();
        self.set_navigation_entries(entries, page.navigation.offset);
        let state = {
            let _heap = heap::enter(page.heap_id);
            self.clone_for_storage(&history.state)?
        };
        let _heap = heap::enter(self.heap_id);
        self.history.borrow_mut().state = state.into_value()?;
        Ok(())
    }

    pub(crate) fn restore_history_entry(
        &mut self,
        url: &AppUrl,
        state: &HistoryState,
    ) -> Result<(), ScriptError> {
        self.set_location(url.clone());
        self.set_history_state(state)?;
        for world in &mut self.content_worlds {
            world.runtime.restore_history_entry(url, state)?;
        }
        Ok(())
    }

    fn record_history_entry(
        &mut self,
        url: &AppUrl,
        state: &HistoryState,
        replace: bool,
    ) -> Result<Vec<Rc<Entry>>, ScriptError> {
        self.set_history_state(state)?;
        self.set_location(url.clone());
        self.ensure_entries();
        let entry = Entry::new(state.record(url.clone(), true));
        let index = self.entry_index();
        if replace {
            Ok(vec![std::mem::replace(
                &mut self.navigation.entries[index],
                entry,
            )])
        } else {
            let dropped = self.navigation.entries.split_off(index + 1);
            self.navigation.entries.push(entry);
            let mut history = self.history.borrow_mut();
            history.index += 1;
            history.length = history.index + 1;
            Ok(dropped)
        }
    }

    fn mirror_navigation(&mut self, request: &NavigationRequest) -> Result<(), ScriptError> {
        match request {
            NavigationRequest::PushState { url, state }
            | NavigationRequest::ReplaceState { url, state } => {
                let replace = matches!(request, NavigationRequest::ReplaceState { .. });
                for old in self.record_history_entry(url, state, replace)? {
                    *old.object.borrow_mut() = None;
                }
            }
            NavigationRequest::UpdateEntry { entry } => self.mirror_entry_state(entry),
            _ => {}
        }
        Ok(())
    }

    fn mirror_entry_state(&mut self, record: &EntryRecord) {
        if let Some(entry) = self
            .navigation
            .entries
            .iter()
            .find(|e| e.record.borrow().id == record.id)
        {
            entry.record.borrow_mut().state = record.state.clone();
        }
    }

    // share serialized state between worlds before the next listener runs, never js objects
    pub(super) fn take_content_navigation(&mut self, index: usize) -> Result<(), ScriptError> {
        let source = &mut self.content_worlds[index].runtime;
        let history = std::mem::take(&mut source.pending_history);
        for request in history {
            self.mirror_navigation(&request)?;
            for (other, world) in self.content_worlds.iter_mut().enumerate() {
                if other != index {
                    world.runtime.mirror_navigation(&request)?;
                }
            }
            self.queue_navigation(request);
        }
        if let Some(request) = self.content_worlds[index].runtime.pending_navigation.take() {
            self.queue_navigation(request);
        }
        Ok(())
    }

    // moves the document to a url and state at once and has the host record the entry
    pub(super) fn update_history(
        &mut self,
        url: AppUrl,
        mut state: HistoryState,
        replace: bool,
    ) -> Result<(), ScriptError> {
        let from = self.current_entry();
        if replace {
            state.key.clone_from(&from.record.borrow().key);
        }
        let dropped = self.record_history_entry(&url, &state, replace)?;
        if let Some(watch) = &mut self.navigation_watch {
            watch.history(&url, false);
        }
        let request = if replace {
            NavigationRequest::ReplaceState { url, state }
        } else {
            NavigationRequest::PushState { url, state }
        };
        for world in &mut self.content_worlds {
            world.runtime.mirror_navigation(&request)?;
        }
        self.queue_navigation(request);
        if !self.navigation.seen.get() {
            return Ok(());
        }
        let mut disposed = Vec::new();
        for entry in &dropped {
            if let Some(object) = &*entry.object.borrow()
                && let ObjectClass::EventTarget(id) = object.borrow().class
            {
                self.held_targets.insert(id, object.clone());
                disposed.push(id);
            }
        }
        let changed = self.fire_entry_change(&from, Some(if replace { "replace" } else { "push" }));
        for id in disposed {
            let event = self.new_event("Event", "dispose".to_string(), false, false, false, true);
            self.dispatch(&event, ListenerTarget::Object(id))?;
            self.held_targets.remove(&id);
        }
        for entry in dropped {
            *entry.object.borrow_mut() = None;
        }
        changed
    }

    fn fire_entry_change(
        &mut self,
        from: &Rc<Entry>,
        kind: Option<&'static str>,
    ) -> Result<(), ScriptError> {
        let Some(target) = self.navigation_target() else {
            return Ok(());
        };
        let event = self.new_event(
            "NavigationCurrentEntryChangeEvent",
            "currententrychange".to_string(),
            false,
            false,
            false,
            true,
        );
        let from = self.entry_object(from);
        event.set_field("from", from);
        event.set_field("navigationType", kind.map_or(Value::Null, text));
        self.dispatch(&event, target)?;
        Ok(())
    }

    fn navigation_shape(
        &mut self,
        shape: NavigationShape,
        fields: Vec<(String, Value)>,
    ) -> ObjectHandle {
        let interfaces = &self.intrinsics.navigation;
        let prototype = match shape {
            NavigationShape::Destination => interfaces.destination.clone(),
            NavigationShape::Transition => interfaces.transition.clone(),
            NavigationShape::Activation => interfaces.activation.clone(),
        };
        let fields = new_object(fields.into_iter().collect());
        new_object(JsObject::with_prototype(
            Some(prototype),
            ObjectClass::Navigation(Rc::new((shape, fields))),
        ))
    }

    // the state the next navigation asks for its entry to have
    pub(super) fn next_entry_state(&self) -> HistoryState {
        let state = self.navigation.next.state.clone();
        HistoryState {
            referrer: self.referrer.text.clone(),
            ..HistoryState::with_navigation(state.unwrap_or(CloneValue::Undefined))
        }
    }

    pub(super) fn replaces_entry(&self, url: &AppUrl) -> bool {
        !self.navigation.next.push && url.to_string() == self.location.borrow().to_string()
    }

    // announces a navigation, first giving up the one under way; false when the page refused
    // it, took it over or began another
    pub(super) fn fire_navigate(&mut self, proposal: Proposal) -> Result<bool, ScriptError> {
        self.fire_navigate_to(proposal, None)
    }

    fn fire_navigate_to(
        &mut self,
        proposal: Proposal,
        entry: Option<Rc<Entry>>,
    ) -> Result<bool, ScriptError> {
        self.holding(|runtime| runtime.announce_held_navigation(proposal, entry))
    }

    fn announce_held_navigation(
        &mut self,
        proposal: Proposal,
        entry: Option<Rc<Entry>>,
    ) -> Result<bool, ScriptError> {
        let next = std::mem::take(&mut self.navigation.next);
        // a submit handler can begin a navigation of its own during the click
        let user_initiated = self.navigation.by_user && (next.source.is_some() || entry.is_some());
        let Some(target) = self.navigation_target() else {
            return Ok(true);
        };
        self.fail_navigation(aborted(), false)?;
        let current = self.location.borrow().clone();
        let (from_url, to_url) = (current.to_string(), proposal.url.to_string());
        let page = |url: &str| url.split('#').next().map(str::to_string);
        let hash_change = proposal.same_document
            && !proposal.classic
            && page(&from_url) == page(&to_url)
            && current.fragment() != proposal.url.fragment();
        let can_intercept = (proposal.same_document || proposal.kind != "traverse")
            && same_site(
                crate::weburl::Url::parse(&from_url, None).as_ref(),
                crate::weburl::Url::parse(&to_url, None).as_ref(),
            );
        let (key, id, index, state) = match &entry {
            Some(entry) => {
                let record = entry.record.borrow();
                let index = self.navigation.position(entry);
                (
                    record.key.clone(),
                    record.id.clone(),
                    index.map_or(-1.0, |index| index as f64),
                    record.state.clone(),
                )
            }
            None => (
                String::new(),
                String::new(),
                -1.0,
                proposal.state.navigation.clone(),
            ),
        };
        let destination = self.navigation_shape(
            NavigationShape::Destination,
            vec![
                ("url".to_string(), text(&to_url)),
                ("key".to_string(), text(&key)),
                ("id".to_string(), text(&id)),
                ("index".to_string(), Value::Number(index)),
                (
                    "sameDocument".to_string(),
                    Value::Bool(proposal.same_document),
                ),
                ("state".to_string(), state.into_value()?),
            ],
        );
        let signal = self.new_abort_signal();
        let event = self.new_event(
            "NavigateEvent",
            "navigate".to_string(),
            false,
            proposal.cancelable,
            false,
            true,
        );
        let source = next
            .source
            .map_or(Value::Null, |node| self.node_value(node));
        let info = next
            .tracker
            .as_ref()
            .map_or(Value::Undefined, |tracker| tracker.info.clone());
        for (name, value) in [
            ("navigationType", text(proposal.kind)),
            ("destination", Value::Object(destination.clone())),
            ("canIntercept", Value::Bool(can_intercept)),
            ("userInitiated", Value::Bool(user_initiated)),
            ("hashChange", Value::Bool(hash_change)),
            ("signal", Value::AbortSignal(signal.clone())),
            ("formData", next.form_data.unwrap_or(Value::Null)),
            (
                "downloadRequest",
                next.download.as_deref().map_or(Value::Null, text),
            ),
            ("info", info),
            ("sourceElement", source),
        ] {
            event.set_field(name, value);
        }
        self.navigation.last_id += 1;
        let id = self.navigation.last_id;
        self.navigation.ongoing = Some(Ongoing {
            id,
            event: event.clone(),
            signal,
            tracker: next.tracker,
            kind: proposal.kind,
            same_document: proposal.same_document,
            intercepted: false,
            committed: false,
            handlers: Vec::new(),
            waiting: 0,
            keeps_focus: false,
            keeps_scroll: false,
            scrolled: false,
            focused: self.focused_element,
        });
        self.dispatch(&event, target)?;
        let Some(ongoing) = self.ongoing(id) else {
            return Ok(false);
        };
        let intercepted = ongoing.intercepted;
        if event.canceled() {
            self.fail_navigation(aborted(), true)?;
            return Ok(false);
        }
        if intercepted {
            self.begin_transition(id, proposal.kind, destination);
        }
        if proposal.kind == "reload" {
            self.store_entry_state(proposal.state.navigation.clone());
        }
        if !intercepted || proposal.kind == "traverse" {
            return Ok(true);
        }
        if proposal.kind == "reload" {
            let entry = self.current_entry();
            self.fire_entry_change(&entry, Some("reload"))?;
        } else {
            self.update_history(proposal.url, proposal.state, proposal.kind == "replace")?;
        }
        self.commit_same_document()?;
        Ok(false)
    }

    fn ongoing(&mut self, id: u64) -> Option<&mut Ongoing> {
        self.navigation
            .ongoing
            .as_mut()
            .filter(|ongoing| ongoing.id == id)
    }

    fn begin_transition(&mut self, id: u64, kind: &str, destination: ObjectHandle) {
        let from = self.current_entry_object();
        let committed = Self::pending_promise();
        let finished = Self::pending_promise();
        for promise in [&committed, &finished] {
            promise.borrow_mut().handled = true;
        }
        let object = self.navigation_shape(
            NavigationShape::Transition,
            vec![
                ("navigationType".to_string(), text(kind)),
                ("from".to_string(), from),
                ("to".to_string(), Value::Object(destination)),
                ("committed".to_string(), Value::Promise(committed.clone())),
                ("finished".to_string(), Value::Promise(finished.clone())),
            ],
        );
        self.navigation.transition = Some(Transition {
            id,
            object,
            committed,
            finished,
        });
    }

    // the navigation that stays in this document has moved it: what took it over runs now, and
    // the navigation is over once that has settled
    pub(super) fn commit_same_document(&mut self) -> Result<(), ScriptError> {
        let Some(ongoing) =
            self.navigation.ongoing.as_mut().filter(|ongoing| {
                !ongoing.committed && (ongoing.same_document || ongoing.intercepted)
            })
        else {
            return Ok(());
        };
        ongoing.committed = true;
        let id = ongoing.id;
        let handlers = std::mem::take(&mut ongoing.handlers);
        ongoing.waiting = handlers.len().max(1);
        let committed = ongoing
            .tracker
            .as_ref()
            .map(|tracker| tracker.committed.clone());
        if let Some(promise) = committed {
            let entry = self.current_entry_object();
            self.resolve_promise(&promise, entry)?;
        }
        let transition = self
            .navigation
            .transition
            .as_ref()
            .filter(|transition| transition.id == id)
            .map(|transition| transition.committed.clone());
        if let Some(promise) = transition {
            self.resolve_promise(&promise, Value::Undefined)?;
        }
        let done = self.native_function(Native::Navigation(Member::HandlerDone(id)), "", 1);
        let failed = self.native_function(Native::Navigation(Member::HandlerFailed(id)), "", 1);
        if handlers.is_empty() {
            let settled = self.promise_resolve(Value::Undefined)?;
            self.promise_then(settled, Some(&done), Some(&failed))?;
        }
        for handler in handlers {
            let result = match self.call_function(handler, Value::Undefined, Vec::new()) {
                Ok(value) => self.promise_resolve(value)?,
                Err(error) => {
                    let reason = self.take_thrown(error);
                    self.rejected_promise_value(reason)
                }
            };
            self.promise_then(result, Some(&done), Some(&failed))?;
        }
        Ok(())
    }

    fn succeed_navigation(&mut self) -> Result<(), ScriptError> {
        let Some(ongoing) = self.navigation.ongoing.take() else {
            return Ok(());
        };
        if ongoing.intercepted {
            if !ongoing.keeps_focus && self.focused_element == ongoing.focused {
                self.blur_focused()?;
                self.apply_autofocus()?;
            }
            if !ongoing.keeps_scroll && ongoing.kind != "reload" {
                self.scroll_to_fragment()?;
            }
        }
        if let Some(target) = self.navigation_target() {
            let event = self.new_event(
                "Event",
                "navigatesuccess".to_string(),
                false,
                false,
                false,
                true,
            );
            self.dispatch(&event, target)?;
        }
        if let Some(tracker) = ongoing.tracker {
            let entry = self.current_entry_object();
            self.resolve_promise(&tracker.finished, entry)?;
        }
        if let Some(transition) = self.take_transition(ongoing.id) {
            self.resolve_promise(&transition.finished, Value::Undefined)?;
        }
        Ok(())
    }

    fn take_transition(&mut self, id: u64) -> Option<Transition> {
        self.navigation
            .transition
            .take_if(|transition| transition.id == id)
    }

    // ends the navigation under way; one a listener refused reports it before its signal aborts
    fn fail_navigation(&mut self, reason: Value, refused: bool) -> Result<(), ScriptError> {
        let Some(ongoing) = self.navigation.ongoing.take() else {
            return Ok(());
        };
        // no longer held as the one under way, and the listeners called below may collect
        let roots = self.temp_roots.len();
        self.temp_roots.push(reason.clone());
        self.temp_roots.push(Value::Event(ongoing.event.clone()));
        self.temp_roots
            .push(Value::AbortSignal(ongoing.signal.clone()));
        if let Some(tracker) = &ongoing.tracker {
            for promise in [&tracker.committed, &tracker.finished] {
                self.temp_roots.push(Value::Promise(promise.clone()));
            }
        }
        let outcome = self.report_failed_navigation(ongoing, reason, refused);
        self.temp_roots.truncate(roots);
        outcome
    }

    fn report_failed_navigation(
        &mut self,
        ongoing: Ongoing,
        reason: Value,
        refused: bool,
    ) -> Result<(), ScriptError> {
        if !refused {
            self.abort_signal(ongoing.signal.clone(), reason.clone())?;
        }
        if let Some(target) = self.navigation_target() {
            let event = self.new_event(
                "ErrorEvent",
                "navigateerror".to_string(),
                false,
                true,
                false,
                true,
            );
            let message = match &reason {
                Value::Error(_) => String::new(),
                value => self.coerce_string(value.clone()).unwrap_or_default(),
            };
            event.set_field("message", text(&format!("Uncaught {message}")));
            event.set_field("filename", text(&self.location.borrow().to_string()));
            event.set_field("error", reason.clone());
            self.dispatch(&event, target)?;
        }
        if refused {
            self.abort_signal(ongoing.signal, reason.clone())?;
        }
        if let Some(tracker) = &ongoing.tracker {
            self.reject_tracker(tracker, &reason);
        }
        if let Some(transition) = self.take_transition(ongoing.id) {
            for promise in [&transition.committed, &transition.finished] {
                self.settle_promise(promise, PromiseOutcome::Rejected(reason.clone()));
            }
        }
        Ok(())
    }

    fn reject_tracker(&mut self, tracker: &Tracker, reason: &Value) {
        for promise in [&tracker.committed, &tracker.finished] {
            self.settle_promise(promise, PromiseOutcome::Rejected(reason.clone()));
        }
    }

    // whether a step to the entry at this place of the whole history may go ahead
    pub(crate) fn announce_traversal(
        &mut self,
        index: usize,
        by_user: bool,
    ) -> Result<bool, ScriptError> {
        let _heap = heap::enter(self.heap_id);
        if !self.navigation.seen.get() {
            return Ok(true);
        }
        let Some(entry) = index
            .checked_sub(self.navigation.offset)
            .and_then(|index| self.navigation.entries.get(index).cloned())
        else {
            return Ok(true);
        };
        let record = entry.record.borrow().clone();
        self.navigation.next = NextNavigation {
            tracker: self.navigation.upcoming.remove(&record.key),
            ..NextNavigation::default()
        };
        self.navigation.by_user = by_user;
        let proceeds = self.fire_navigate_to(
            Proposal {
                kind: "traverse",
                url: record.url,
                same_document: record.same_document,
                classic: false,
                cancelable: !by_user || self.history_activation,
                state: HistoryState::default(),
            },
            Some(entry),
        );
        self.navigation.by_user = false;
        let proceeds = proceeds?;
        self.drain_microtasks()?;
        Ok(proceeds)
    }

    // the host has moved this document from the entry at this place of the whole history;
    // whether the page took the step over, which then scrolls when it is done
    pub(crate) fn finish_traversal(&mut self, from: usize) -> Result<bool, ScriptError> {
        let _heap = heap::enter(self.heap_id);
        let intercepted = self
            .navigation
            .ongoing
            .as_ref()
            .is_some_and(|ongoing| ongoing.intercepted);
        let from = from
            .checked_sub(self.navigation.offset)
            .and_then(|index| self.navigation.entries.get(index).cloned());
        if let Some(from) = from {
            self.fire_entry_change(&from, Some("traverse"))?;
        }
        self.commit_same_document()?;
        self.drain_microtasks()?;
        Ok(intercepted)
    }

    pub(super) fn reload(&mut self) -> Result<(), ScriptError> {
        let state = match self.navigation.next.state.clone() {
            Some(state) => state,
            None => self.current_entry().record.borrow().state.clone(),
        };
        let url = self.location.borrow().clone();
        if self.fire_navigate(Proposal {
            kind: "reload",
            url,
            same_document: false,
            classic: false,
            cancelable: true,
            state: HistoryState::with_navigation(state),
        })? {
            self.queue_navigation(NavigationRequest::Traverse { delta: 0 });
        }
        Ok(())
    }

    fn store_entry_state(&mut self, state: CloneValue) {
        let entry = self.current_entry();
        let mut record = entry.record.borrow_mut();
        if record.state == state {
            return;
        }
        record.state = state;
        for world in &mut self.content_worlds {
            world.runtime.mirror_entry_state(&record);
        }
        let request = NavigationRequest::UpdateEntry {
            entry: record.clone(),
        };
        drop(record);
        self.queue_navigation(request);
    }

    fn tracker_result(&self, tracker: &Tracker) -> Value {
        operations::plain_object([
            (
                "committed".to_string(),
                Value::Promise(tracker.committed.clone()),
            ),
            (
                "finished".to_string(),
                Value::Promise(tracker.finished.clone()),
            ),
        ])
    }

    fn new_tracker(info: Value) -> Tracker {
        let tracker = Tracker {
            committed: Self::pending_promise(),
            finished: Self::pending_promise(),
            info,
        };
        tracker.finished.borrow_mut().handled = true;
        tracker
    }

    fn refused_navigation(&mut self, reason: Value) -> Value {
        let tracker = Self::new_tracker(Value::Undefined);
        self.reject_tracker(&tracker, &reason);
        self.tracker_result(&tracker)
    }

    fn navigation_option(
        &mut self,
        options: Option<&Value>,
        name: &str,
    ) -> Result<Value, ScriptError> {
        match options.map(Value::resolve) {
            Some(options) if !is_primitive(&options) => self.get_property(&options, name),
            _ => Ok(Value::Undefined),
        }
    }

    // runs one navigation for navigation.navigate() or reload(); one that never got as far as
    // its event is refused
    fn track_navigation(
        &mut self,
        info: Value,
        run: impl FnOnce(&mut Self) -> Result<(), ScriptError>,
    ) -> Result<Value, ScriptError> {
        let tracker = Self::new_tracker(info);
        self.navigation.next.tracker = Some(tracker.clone());
        run(self)?;
        if std::mem::take(&mut self.navigation.next).tracker.is_some() {
            self.reject_tracker(&tracker, &aborted());
        }
        Ok(self.tracker_result(&tracker))
    }

    fn navigate(&mut self, arguments: &[Value]) -> Result<Value, ScriptError> {
        let Some(reference) = arguments.first().cloned() else {
            return Err(self.type_error(
                "Failed to execute 'navigate' on 'Navigation': 1 argument required, but only 0 present.",
            ));
        };
        let reference = self.coerce_string(reference)?;
        let options = arguments.get(1);
        let history = match self.navigation_option(options, "history")? {
            Value::Undefined => "auto".to_string(),
            value => self.coerce_string(value)?,
        };
        if !matches!(history.as_str(), "auto" | "push" | "replace") {
            return Err(self.type_error(format!(
                "Failed to execute 'navigate' on 'Navigation': Failed to read the 'history' property from 'NavigationNavigateOptions': The provided value '{history}' is not a valid enum value of type NavigationHistoryBehavior."
            )));
        }
        let info = self.navigation_option(options, "info")?;
        let state = self.navigation_option(options, "state")?;
        let Some(url) = self.resolve_document_url(&reference) else {
            let reason = dom_exception("SyntaxError", &format!("Invalid URL '{reference}'."));
            return Ok(self.refused_navigation(reason));
        };
        if url.scheme() == "javascript" {
            return Ok(self.refused_navigation(dom_exception(
                "NotSupportedError",
                "The javascript: protocol is not supported",
            )));
        }
        let state = match self.clone_for_storage(&state) {
            Ok(state) => state,
            Err(error) => {
                let reason = self.take_thrown(error);
                return Ok(self.refused_navigation(reason));
            }
        };
        self.navigation.next.state = Some(state);
        self.navigation.next.push = history == "push";
        self.track_navigation(info, |runtime| {
            runtime.request_location_navigation(url.to_string(), history == "replace")
        })
    }

    fn traverse_to(&mut self, key: String, options: Option<&Value>) -> Result<Value, ScriptError> {
        let info = self.navigation_option(options, "info")?;
        let current = self.current_entry();
        if current.record.borrow().key == key {
            let entry = self.entry_object(&current);
            let tracker = Self::new_tracker(info);
            self.resolve_promise(&tracker.committed, entry.clone())?;
            self.resolve_promise(&tracker.finished, entry)?;
            return Ok(self.tracker_result(&tracker));
        }
        let known = self
            .navigation
            .entries
            .iter()
            .any(|entry| entry.record.borrow().key == key);
        if !known {
            return Ok(self.refused_navigation(dom_exception("InvalidStateError", "Invalid key")));
        }
        if let Some(tracker) = self.navigation.upcoming.get(&key) {
            return Ok(self.tracker_result(tracker));
        }
        let tracker = Self::new_tracker(info);
        let result = self.tracker_result(&tracker);
        self.navigation.upcoming.insert(key.clone(), tracker);
        self.queue_navigation(NavigationRequest::TraverseTo { key });
        Ok(result)
    }

    fn step(&mut self, forward: bool, options: Option<&Value>) -> Result<Value, ScriptError> {
        self.ensure_entries();
        let index = self.entry_index();
        let target = if forward {
            Some(index + 1)
        } else {
            index.checked_sub(1)
        };
        let key = target
            .and_then(|index| self.navigation.entries.get(index))
            .map(|entry| entry.record.borrow().key.clone());
        let Some(key) = key else {
            let way = if forward { "forward" } else { "back" };
            return Ok(self.refused_navigation(dom_exception(
                "InvalidStateError",
                &format!("Cannot go {way}"),
            )));
        };
        self.traverse_to(key, options)
    }

    fn navigation_activation(&mut self) -> Value {
        let Some(activation) = &self.navigation.activation else {
            return Value::Null;
        };
        if let Some(object) = &activation.object {
            return Value::Object(object.clone());
        }
        let (kind, from) = (activation.kind, activation.from.clone());
        let from = from.map_or(Value::Null, |entry| self.entry_object(&entry));
        let entry = self.current_entry_object();
        let object = self.navigation_shape(
            NavigationShape::Activation,
            vec![
                ("from".to_string(), from),
                ("entry".to_string(), entry),
                ("navigationType".to_string(), text(kind)),
            ],
        );
        if let Some(activation) = &mut self.navigation.activation {
            activation.object = Some(object.clone());
        }
        Value::Object(object)
    }

    pub(super) fn call_navigation(
        &mut self,
        member: Member,
        this: Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        let first = arguments.first().cloned().unwrap_or(Value::Undefined);
        match member {
            Member::HandlerDone(id) => {
                let Some(ongoing) = self.ongoing(id) else {
                    return Ok(Value::Undefined);
                };
                ongoing.waiting -= 1;
                if ongoing.waiting == 0 {
                    self.succeed_navigation()?;
                }
                return Ok(Value::Undefined);
            }
            Member::HandlerFailed(id) => {
                if self.ongoing(id).is_some() {
                    self.fail_navigation(first, false)?;
                }
                return Ok(Value::Undefined);
            }
            _ => {}
        }
        let Value::Object(object) = this.resolve() else {
            return Err(self.type_error("Illegal invocation"));
        };
        match member {
            Member::Field(..) | Member::DestinationState => {
                let (shape, name) = match member {
                    Member::Field(shape, name) => (shape, name),
                    _ => (NavigationShape::Destination, "state"),
                };
                let value = match &object.borrow().class {
                    ObjectClass::Navigation(record) if record.0 == shape => {
                        record.1.borrow().get(name).cloned()
                    }
                    _ => None,
                };
                let Some(value) = value else {
                    return Err(self.type_error("Illegal invocation"));
                };
                if member == Member::DestinationState {
                    return self.clone_for_storage(&value)?.into_value();
                }
                return Ok(value);
            }
            Member::Entry(member) => {
                let entry = match object.borrow().class {
                    ObjectClass::EventTarget(id) => self.navigation.made.get(&id).cloned(),
                    _ => None,
                };
                let Some(entry) = entry else {
                    return Err(self.type_error("Illegal invocation"));
                };
                let record = entry.record.borrow();
                return Ok(match member {
                    EntryMember::Url => text(&record.url.to_string()),
                    EntryMember::Key => text(&record.key),
                    EntryMember::Id => text(&record.id),
                    EntryMember::Index => Value::Number(
                        self.navigation
                            .position(&entry)
                            .map_or(-1.0, |index| index as f64),
                    ),
                    EntryMember::SameDocument => Value::Bool(record.same_document),
                    EntryMember::State => record.state.clone().into_value()?,
                });
            }
            _ => {}
        }
        if !self
            .navigation
            .object
            .as_ref()
            .is_some_and(|navigation| ObjectHandle::ptr_eq(navigation, &object))
        {
            return Err(self.type_error("Illegal invocation"));
        }
        self.ensure_entries();
        let index = self.entry_index();
        match member {
            Member::Entries => {
                let entries = self.navigation.entries.clone();
                let objects = entries
                    .iter()
                    .map(|entry| self.entry_object(entry))
                    .collect();
                Ok(Self::new_array(objects))
            }
            Member::CurrentEntry => Ok(self.current_entry_object()),
            Member::CanGoBack => Ok(Value::Bool(index > 0)),
            Member::CanGoForward => Ok(Value::Bool(index + 1 < self.navigation.entries.len())),
            Member::Transition => Ok(self
                .navigation
                .transition
                .as_ref()
                .map_or(Value::Null, |transition| {
                    Value::Object(transition.object.clone())
                })),
            Member::Activation => Ok(self.navigation_activation()),
            Member::Navigate => self.navigate(&arguments),
            Member::Reload => {
                let info = self.navigation_option(arguments.first(), "info")?;
                let state = match self.navigation_option(arguments.first(), "state")? {
                    Value::Undefined => None,
                    state => match self.clone_for_storage(&state) {
                        Ok(state) => Some(state),
                        Err(error) => {
                            let reason = self.take_thrown(error);
                            return Ok(self.refused_navigation(reason));
                        }
                    },
                };
                self.navigation.next.state = state;
                self.track_navigation(info, Self::reload)
            }
            Member::TraverseTo => {
                if arguments.is_empty() {
                    return Err(self.type_error(
                        "Failed to execute 'traverseTo' on 'Navigation': 1 argument required, but only 0 present.",
                    ));
                }
                let key = self.coerce_string(first)?;
                self.traverse_to(key, arguments.get(1))
            }
            Member::Back => self.step(false, arguments.first()),
            Member::Forward => self.step(true, arguments.first()),
            _ => {
                if arguments.is_empty() {
                    return Err(self.type_error(
                        "Failed to execute 'updateCurrentEntry' on 'Navigation': 1 argument required, but only 0 present.",
                    ));
                }
                let state = match self.navigation_option(arguments.first(), "state")? {
                    Value::Undefined => {
                        return Err(self.type_error(
                            "Failed to execute 'updateCurrentEntry' on 'Navigation': Failed to read the 'state' property from 'NavigationUpdateCurrentEntryOptions': Required member is undefined.",
                        ));
                    }
                    state => self.clone_for_storage(&state)?,
                };
                self.store_entry_state(state);
                let entry = self.current_entry();
                self.fire_entry_change(&entry, None)?;
                Ok(Value::Undefined)
            }
        }
    }

    fn navigate_event_error(&mut self, name: &str, method: &str, message: &str) -> ScriptError {
        self.throw_value(dom_exception(
            name,
            &format!("Failed to execute '{method}' on 'NavigateEvent': {message}"),
        ))
    }

    pub(super) fn intercept_navigation(
        &mut self,
        event: &Rc<EventRecord>,
        options: Value,
    ) -> Result<Value, ScriptError> {
        if !event.is_trusted() {
            return Err(self.navigate_event_error(
                "SecurityError",
                "intercept",
                "intercept() may only be called on a trusted event.",
            ));
        }
        if !matches!(event.field("canIntercept"), Some(Value::Bool(true))) {
            let current = self.location.borrow().clone();
            return Err(self.navigate_event_error(
                "SecurityError",
                "intercept",
                &format!(
                    "This navigation cannot be intercepted in a window with origin '{}' and URL '{current}'.",
                    current.origin()
                ),
            ));
        }
        let id = self
            .navigation
            .ongoing
            .as_ref()
            .filter(|ongoing| Rc::ptr_eq(&ongoing.event, event) && event.is_dispatching())
            .map(|ongoing| ongoing.id);
        let Some(id) = id else {
            return Err(self.navigate_event_error(
                "InvalidStateError",
                "intercept",
                "intercept() may only be called while the navigate event is being dispatched.",
            ));
        };
        if event.canceled() {
            return Err(self.navigate_event_error(
                "InvalidStateError",
                "intercept",
                "intercept() may not be called if the event has been canceled.",
            ));
        }
        let options = Some(options);
        let mut manual = [None, None];
        for (slot, (name, kind, own)) in manual.iter_mut().zip([
            ("focusReset", "NavigationFocusReset", "after-transition"),
            ("scroll", "NavigationScrollBehavior", "after-transition"),
        ]) {
            let value = match self.navigation_option(options.as_ref(), name)? {
                Value::Undefined => continue,
                value => self.coerce_string(value)?,
            };
            if value != own && value != "manual" {
                return Err(self.type_error(format!(
                    "Failed to execute 'intercept' on 'NavigateEvent': Failed to read the '{name}' property from 'NavigationInterceptOptions': The provided value '{value}' is not a valid enum value of type {kind}."
                )));
            }
            *slot = Some(value == "manual");
        }
        let handler = match self.navigation_option(options.as_ref(), "handler")? {
            Value::Undefined => None,
            handler if is_callable(&handler) => Some(handler),
            _ => {
                return Err(self.type_error(
                    "Failed to execute 'intercept' on 'NavigateEvent': Failed to read the 'handler' property from 'NavigationInterceptOptions': The given value is not a function.",
                ));
            }
        };
        if let Some(ongoing) = self.ongoing(id) {
            ongoing.intercepted = true;
            ongoing.handlers.extend(handler);
            let [focus, scroll] = manual;
            ongoing.keeps_focus = focus.unwrap_or(ongoing.keeps_focus);
            ongoing.keeps_scroll = scroll.unwrap_or(ongoing.keeps_scroll);
        }
        Ok(Value::Undefined)
    }

    pub(super) fn scroll_navigation(
        &mut self,
        event: &Rc<EventRecord>,
    ) -> Result<Value, ScriptError> {
        let ongoing = self
            .navigation
            .ongoing
            .as_mut()
            .filter(|ongoing| Rc::ptr_eq(&ongoing.event, event) && ongoing.intercepted);
        let message = match ongoing {
            None => "intercept() must be called before scroll()",
            Some(ongoing) if !ongoing.committed => {
                "scroll() called before the navigation committed"
            }
            Some(ongoing) if ongoing.scrolled => "scroll() already called",
            Some(ongoing) => {
                ongoing.scrolled = true;
                ongoing.keeps_scroll = true;
                self.scroll_to_fragment()?;
                return Ok(Value::Undefined);
            }
        };
        Err(self.navigate_event_error("InvalidStateError", "scroll", message))
    }
}
