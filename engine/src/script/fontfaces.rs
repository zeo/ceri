// FontFace and document.fonts: a face from bytes or from urls of the app, loaded when asked,
// and the set that hands its loaded faces to the page's fonts

use super::object::{JsObject, ObjectClass, ObjectHandle, Property, Slot, new_object};
use super::operations::is_primitive;
use super::realm::{Builder, Native};
use super::*;
use crate::font::{FaceSource, FaceStatus as Status};
use std::cell::Cell;
use std::time::Instant;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum FontMember {
    FaceConstructor,
    SetConstructor,
    Descriptor(usize),
    SetDescriptor(usize),
    Status,
    Loaded,
    Load,
    Add,
    Delete,
    Clear,
    Has,
    ForEach,
    Values,
    Size,
    Ready,
    SetStatus,
    SetLoad,
    Loading,
    CheckReady,
    Complete,
    Check,
}

// each descriptor as script and as css name it, and what it is when not given
const DESCRIPTORS: [(&str, &str, &str); 12] = [
    ("family", "font-family", ""),
    ("style", "font-style", "normal"),
    ("weight", "font-weight", "normal"),
    ("stretch", "font-stretch", "normal"),
    ("unicodeRange", "unicode-range", "U+0-10FFFF"),
    ("display", "font-display", "auto"),
    ("featureSettings", "font-feature-settings", "normal"),
    ("variationSettings", "font-variation-settings", "normal"),
    ("ascentOverride", "ascent-override", "normal"),
    ("descentOverride", "descent-override", "normal"),
    ("lineGapOverride", "line-gap-override", "normal"),
    ("sizeAdjust", "size-adjust", "100%"),
];
const DISPLAY: usize = 5;
type Descriptors = [String; DESCRIPTORS.len()];

enum Source {
    Bytes(Vec<u8>),
    // a css src value: sources in order of preference
    Listed(String),
    // an @font-face rule of the page, whose face is the page's own
    Sheet,
}

pub(super) struct FaceState {
    descriptors: RefCell<Descriptors>,
    source: Source,
    status: Cell<Status>,
    tracked: Cell<bool>,
    loaded: PromiseHandle,
    face: RefCell<Option<FaceSource>>,
}

impl FaceState {
    pub(super) fn trace(self: &Rc<Self>, tracer: &mut super::heap::Tracer) {
        if !tracer.visit_rc(self) {
            return;
        }
        tracer.trace_promise(&self.loaded);
    }
}

#[derive(Default)]
pub(super) struct LoadCycle {
    pending: usize,
    loaded: Vec<ObjectHandle>,
    failed: Vec<ObjectHandle>,
    queued: bool,
}

impl LoadCycle {
    pub(super) fn trace(&self, tracer: &mut super::heap::Tracer) {
        for object in self.loaded.iter().chain(&self.failed) {
            tracer.mark_object(object.clone());
        }
    }
}

pub(super) struct FontInterfaces {
    face: ObjectHandle,
    pub(super) set: ObjectHandle,
}

fn native(member: FontMember) -> Native {
    Native::Font(member)
}

pub(super) fn create(
    build: &Builder,
    object_prototype: &ObjectHandle,
    event_target: &ObjectHandle,
    globals: &mut Vec<(&'static str, Value)>,
) -> FontInterfaces {
    use FontMember as M;
    let accessor = |target: &ObjectHandle, name: &str, get: M, set: Option<M>| {
        let get = build.function(native(get), &format!("get {name}"), 0);
        let set =
            set.map(|set| Value::Object(build.function(native(set), &format!("set {name}"), 1)));
        target.borrow_mut().define(
            name.to_string(),
            Property {
                slot: Slot::accessor(Some(Value::Object(get)), set),
                enumerable: true,
                writable: false,
                configurable: true,
            },
        );
    };
    let method = |target: &ObjectHandle, name: &str, member: M, length: u32| {
        let function = build.function(native(member), name, length);
        target
            .borrow_mut()
            .define(name.to_string(), Property::hidden(Value::Object(function)));
    };
    let tag = |target: &ObjectHandle, name: &str| {
        target.borrow_mut().define(
            symbol_key!(toStringTag).to_string(),
            Property {
                writable: false,
                ..Property::hidden(Value::String(name.into()))
            },
        );
    };
    let face = new_object(JsObject::with_prototype(
        Some(object_prototype.clone()),
        ObjectClass::Ordinary,
    ));
    for (index, (name, ..)) in DESCRIPTORS.iter().enumerate() {
        accessor(
            &face,
            name,
            M::Descriptor(index),
            Some(M::SetDescriptor(index)),
        );
    }
    accessor(&face, "status", M::Status, None);
    accessor(&face, "loaded", M::Loaded, None);
    method(&face, "load", M::Load, 0);
    tag(&face, "FontFace");
    let constructor = build.constructor(native(M::FaceConstructor), "FontFace", 2, &face);
    globals.push(("FontFace", Value::Object(constructor)));
    let set = new_object(JsObject::with_prototype(
        Some(event_target.clone()),
        ObjectClass::Ordinary,
    ));
    for (name, member, length) in [
        ("add", M::Add, 1),
        ("delete", M::Delete, 1),
        ("clear", M::Clear, 0),
        ("has", M::Has, 1),
        ("forEach", M::ForEach, 1),
        ("load", M::SetLoad, 1),
        ("check", M::Check, 1),
    ] {
        method(&set, name, member, length);
    }
    let values = build.function(native(M::Values), "values", 0);
    for key in ["values", "keys", "entries", symbol_key!(iterator)] {
        set.borrow_mut().define(
            key.to_string(),
            Property::hidden(Value::Object(values.clone())),
        );
    }
    accessor(&set, "size", M::Size, None);
    accessor(&set, "ready", M::Ready, None);
    accessor(&set, "status", M::SetStatus, None);
    tag(&set, "FontFaceSet");
    let set_constructor = build.constructor(native(M::SetConstructor), "FontFaceSet", 1, &set);
    globals.push(("FontFaceSet", Value::Object(set_constructor)));
    FontInterfaces { face, set }
}

// the weights a font-weight descriptor names, none for the face's own
fn weights(descriptor: &str) -> Option<(u16, u16)> {
    let weight = |word: &str| match word {
        "normal" => Some(400),
        "bold" => Some(700),
        number => number
            .parse::<f32>()
            .ok()
            .map(|value| value.clamp(1.0, 1000.0) as u16),
    };
    let words: Vec<&str> = descriptor.split_whitespace().collect();
    match words.as_slice() {
        [single] => weight(single).map(|value| (value, value)),
        [low, high] => Some((weight(low)?, weight(high)?)),
        _ => None,
    }
}

// what the metric and feature descriptors make of a face
fn adjustment(descriptors: &Descriptors) -> crate::font::FaceAdjust {
    let share = |index: usize| crate::css::font_face_share(&descriptors[index]);
    crate::font::FaceAdjust {
        ascent: share(8),
        descent: share(9),
        line_gap: share(10),
        size: share(11),
        features: crate::font::parse_feature_settings(&descriptors[6]).unwrap_or_default(),
    }
}

// the descriptors of an @font-face rule, with its code points written as blink writes them
fn rule_descriptors(rule: &crate::css::FontFaceRule) -> Descriptors {
    let mut descriptors = DESCRIPTORS.map(|(_, css, initial)| {
        let given = rule.descriptors.iter().rev().find(|(name, _)| name == css);
        given.map_or(initial, |(_, value)| value.trim()).to_string()
    });
    descriptors[0] = rule.family.clone();
    if !rule.ranges.is_empty() {
        let ranges = rule.ranges.iter().map(|&(first, last)| {
            if first == last {
                format!("U+{first:X}")
            } else {
                format!("U+{first:X}-{last:X}")
            }
        });
        descriptors[4] = ranges.collect::<Vec<_>>().join(", ");
    }
    descriptors
}

impl ScriptRuntime {
    pub(super) fn face_state(value: &Value) -> Option<Rc<FaceState>> {
        match value {
            Value::Object(object) => match &object.borrow().class {
                ObjectClass::FontFace(state) => Some(state.clone()),
                _ => None,
            },
            _ => None,
        }
    }

    // the one FontFaceSet of the document
    pub(super) fn font_set(&mut self) -> Value {
        if let Some(set) = self.font_set.borrow().clone() {
            return Value::Object(set);
        }
        let prototype = self.intrinsics.font_faces.set.clone();
        let set = self.new_event_target(prototype);
        if let ObjectClass::EventTarget(id) = set.borrow().class {
            self.held_targets.insert(id, set.clone());
        }
        *self.font_set.borrow_mut() = Some(set.clone());
        Value::Object(set)
    }

    // a face can be selected by layout before its bytes have arrived
    fn publish_fonts(&mut self) {
        let fonts = self
            .font_set_faces
            .borrow()
            .iter()
            .filter_map(|face| Self::face_state(&Value::Object(face.clone())))
            .filter_map(|state| {
                let face = state.face.borrow().clone()?;
                let descriptors = state.descriptors.borrow();
                Some(crate::dom::ScriptFont {
                    family: descriptors[0].clone(),
                    used_for: crate::font::FaceRange {
                        weights: weights(&descriptors[2]),
                        stretch: crate::css::parse_font_stretch(&descriptors[3]).map(|v| (v, v)),
                        italic: matches!(descriptors[1].as_str(), "italic" | "oblique")
                            || descriptors[1].starts_with("oblique"),
                    },
                    ranges: crate::css::parse_unicode_ranges(&descriptors[4]),
                    face,
                })
            })
            .collect();
        self.document.borrow_mut().set_script_fonts(fonts);
    }

    // the faces of the page's @font-face rules, in the sheet's order; a rule keeps its object
    // for as long as it stands, and takes the status its face has come to since
    fn sheet_faces(&mut self) -> Vec<ObjectHandle> {
        self.refresh_stylesheet();
        let Some((stylesheet, fonts)) = self.layout_inputs.as_ref().map(|inputs| {
            let inputs = inputs.borrow();
            (inputs.stylesheet.clone(), inputs.fonts.clone())
        }) else {
            return Vec::new();
        };
        let rules = stylesheet.font_faces();
        if !self
            .font_sheet_faces
            .borrow()
            .iter()
            .map(|(rule, _)| rule)
            .eq(rules)
        {
            let mut old = self.font_sheet_faces.take();
            let faces = rules
                .iter()
                .map(
                    |rule| match old.iter().position(|(known, _)| known == rule) {
                        Some(index) => old.remove(index),
                        None => {
                            let prototype = self.intrinsics.font_faces.face.clone();
                            let face =
                                Self::new_face(prototype, rule_descriptors(rule), Source::Sheet);
                            (rule.clone(), face)
                        }
                    },
                )
                .collect();
            *self.font_sheet_faces.borrow_mut() = faces;
        }
        let faces: Vec<ObjectHandle> = self
            .font_sheet_faces
            .borrow()
            .iter()
            .map(|(_, face)| face.clone())
            .collect();
        for (index, object) in faces.iter().enumerate() {
            if let Some(face) = fonts.sheet_face(index)
                && let Some(state) = Self::face_state(&Value::Object(object.clone()))
            {
                *state.face.borrow_mut() = Some(face.clone());
                self.set_face_status(object, face.status());
            }
        }
        let added = self.font_set_faces.borrow().clone();
        for object in added {
            if let Some(state) = Self::face_state(&Value::Object(object.clone()))
                && let Some(face) = state.face.borrow().as_ref()
            {
                self.set_face_status(&object, face.status());
            }
        }
        faces
    }

    fn new_face(prototype: ObjectHandle, descriptors: Descriptors, source: Source) -> ObjectHandle {
        new_object(JsObject::with_prototype(
            Some(prototype),
            ObjectClass::FontFace(Rc::new(FaceState {
                descriptors: RefCell::new(descriptors),
                source,
                status: Cell::new(Status::Unloaded),
                tracked: Cell::new(false),
                loaded: Self::pending_promise(),
                face: RefCell::new(None),
            })),
        ))
    }

    fn track_font(&mut self, state: &FaceState) {
        if state.tracked.replace(true) {
            return;
        }
        if self.font_loading.is_none() {
            self.fonts_ready = Some(Self::pending_promise());
            self.font_loading = Some(LoadCycle::default());
            self.schedule_native_task(native(FontMember::Loading));
        }
        if let Some(cycle) = &mut self.font_loading {
            cycle.pending += 1;
        }
    }

    fn untrack_font(&mut self, object: &ObjectHandle) {
        if let Some(state) = Self::face_state(&Value::Object(object.clone()))
            && state.tracked.replace(false)
            && let Some(cycle) = &mut self.font_loading
        {
            cycle.pending -= 1;
            self.queue_font_check();
        }
    }

    fn queue_font_check(&mut self) {
        if let Some(cycle) = &mut self.font_loading
            && cycle.pending == 0
            && !cycle.queued
        {
            cycle.queued = true;
            self.schedule_native_task(native(FontMember::CheckReady));
        }
    }

    fn font_event(&mut self, kind: &str, faces: Vec<ObjectHandle>) -> Result<(), ScriptError> {
        let Value::Object(set) = self.font_set() else {
            return Ok(());
        };
        let ObjectClass::EventTarget(id) = set.borrow().class else {
            return Ok(());
        };
        let event = self.new_event(
            "FontFaceSetLoadEvent",
            kind.into(),
            false,
            false,
            false,
            true,
        );
        event.set_field(
            "fontfaces",
            Self::frozen_array(faces.into_iter().map(Value::Object).collect()),
        );
        self.dispatch(&event, events::ListenerTarget::Object(id))?;
        Ok(())
    }

    fn check_fonts_ready(&mut self) -> Result<(), ScriptError> {
        let Some(cycle) = &mut self.font_loading else {
            return Ok(());
        };
        cycle.queued = false;
        if cycle.pending != 0 {
            return Ok(());
        }
        // load handlers may have changed the layout or requested another face
        drop(self.measure());
        self.sheet_faces();
        if self.fonts_pending()
            || self
                .font_loading
                .as_ref()
                .is_some_and(|cycle| cycle.pending != 0)
        {
            return Ok(());
        }
        if let Some(cycle) = self.font_loading.take() {
            let set = self.font_set();
            let ready = self.fonts_ready.clone();
            self.font_event("loadingdone", cycle.loaded)?;
            if !cycle.failed.is_empty() {
                self.font_event("loadingerror", cycle.failed)?;
            }
            if let Some(ready) = ready {
                self.settle_promise(&ready, PromiseOutcome::Fulfilled(set));
            }
        }
        Ok(())
    }

    fn set_face_status(&mut self, object: &ObjectHandle, status: Status) {
        let face = Value::Object(object.clone());
        let Some(state) = Self::face_state(&face) else {
            return;
        };
        let previous = state.status.get();
        if previous == status
            || status == Status::Unloaded
            || matches!(previous, Status::Loaded | Status::Error)
        {
            return;
        }
        state.status.set(status);
        if status != Status::Loading
            && state.tracked.replace(false)
            && let Some(cycle) = &mut self.font_loading
        {
            cycle.pending -= 1;
            if status == Status::Loaded {
                cycle.loaded.push(object.clone())
            } else {
                cycle.failed.push(object.clone())
            }
        }
        if status == Status::Loading {
            if matches!(state.source, Source::Sheet)
                || self
                    .font_set_faces
                    .borrow()
                    .iter()
                    .any(|face| ObjectHandle::ptr_eq(object, face))
            {
                self.track_font(&state);
            }
            if let Some(source) = state.face.borrow().clone() {
                self.font_requests.push((object.clone(), source));
            }
        } else if status == Status::Loaded {
            self.settle_promise(&state.loaded, PromiseOutcome::Fulfilled(face));
        } else if status == Status::Error {
            state.loaded.borrow_mut().handled = true;
            let error = dom_exception("NetworkError", "A network error occurred.");
            self.settle_promise(&state.loaded, PromiseOutcome::Rejected(error));
        }
    }

    pub(super) fn fonts_pending(&self) -> bool {
        (self.layout_inputs.as_ref()).is_some_and(|inputs| inputs.borrow().fonts.awaits_web_faces())
    }

    pub(crate) fn web_font_fetcher(&self) -> crate::font::WebFontFetcher {
        let resources = self.resources.clone().unwrap_or_default();
        let provider = self.resource_provider.clone();
        let page = self.cors_page();
        let document = Rc::downgrade(&self.document);
        Rc::new(move |url| {
            let document = document.upgrade()?;
            let url = if page.is_some() {
                AppUrl::parse_web(url).ok()?
            } else {
                AppUrl::parse(url).ok()?
            };
            let started = Instant::now();
            let mut route = Route::new(page.as_deref());
            let guard = (document.borrow().content_security_policy())
                .guard(Directive::Font, Initiator::default());
            let found = load_as_page(
                &resources,
                provider.as_deref(),
                &ResourceRequest::get(url.clone())
                    .with_destination(ResourceDestination::Font)
                    .guarded(guard),
                &mut route,
                "cors",
                "same-origin",
            )
            .map(|found| found.map(|(_, resource)| resource));
            resources.note_found(
                started,
                (&route, true),
                &url,
                "css",
                found.as_ref().map(Option::as_ref),
            );
            Some(found.ok()??.into_parts().1)
        })
    }

    pub(crate) fn web_font_sender(&self) -> crate::font::WebFontSender {
        use crate::font::WebFontRequest;
        use std::rc::Weak;

        let provider = self.resource_provider.clone();
        let page = self.cors_page();
        let ahead = self.ahead.clone();
        let requests = RefCell::new(HashMap::<u64, Weak<WebFontRequest>>::default());
        Rc::new(move |url| {
            let url = AppUrl::parse_web(url).ok()?;
            let request = page_request(
                ResourceRequest::get(url).with_destination(ResourceDestination::Font),
                page.as_deref()?,
                "cors",
                "same-origin",
            )?;
            let id = provider.as_ref()?.read_ahead(&request, true)?;
            let mut requests = requests.borrow_mut();
            if let Some(sent) = requests.get(&id).and_then(Weak::upgrade) {
                return Some(sent);
            }
            requests.retain(|_, old| old.strong_count() > 0);
            let ahead = ahead.clone();
            let sent = Rc::new(WebFontRequest {
                pending: Box::new(move || ahead.is_coming(id)),
                body: Default::default(),
            });
            requests.insert(id, Rc::downgrade(&sent));
            Some(sent)
        })
    }

    // sets the page's text with the faces that have come since it was last set
    pub(crate) fn settle_web_faces(&mut self, wait: bool) -> bool {
        let _heap = heap::enter(self.heap_id);
        let fonts = self.canvas_fonts();
        if self.font_loading.is_none()
            && self.font_set.borrow().is_some()
            && fonts.awaits_web_faces()
        {
            self.sheet_faces();
        }
        let requests = self.font_requests.iter().map(|(_, source)| source);
        if !fonts.settle_web_faces(wait, requests) {
            if self.load_held && !fonts.awaits_web_faces() {
                self.release_page_load();
            }
            self.queue_font_check();
            return false;
        }
        self.invalidate_sizes();
        let held = self.load_held;
        self.release_page_load();
        if held && !self.load_held && !self.font_requests.is_empty() {
            self.schedule_native_task(native(FontMember::Complete));
        } else {
            self.complete_font_requests();
        }
        true
    }

    // when text that waits for its font unseen is to be shown in another one
    pub(super) fn font_delay(&self) -> Option<u64> {
        let fonts = self.layout_inputs.as_ref()?.borrow().fonts.clone();
        fonts.shows_in().map(|wait| wait.as_millis() as u64 + 1)
    }

    fn complete_font_requests(&mut self) {
        let mut requests = std::mem::take(&mut self.font_requests);
        requests.retain(|(object, source)| {
            let status = source.status();
            if status == Status::Loading {
                return true;
            }
            self.set_face_status(object, status);
            false
        });
        self.font_requests = requests;
        self.sheet_faces();
        self.queue_font_check();
    }

    fn prepare_face(&mut self, state: &FaceState) -> Option<FaceSource> {
        if let Some(source) = state.face.borrow().clone() {
            return Some(source);
        }
        let adjust = adjustment(&state.descriptors.borrow());
        let display = crate::font::FontDisplay::parse(&state.descriptors.borrow()[DISPLAY]);
        let face = match &state.source {
            Source::Sheet => return None,
            Source::Bytes(bytes) => crate::font::FontFace::parse(bytes.clone())
                .map(|font| FaceSource::Ready(Rc::new(font.adjusted(adjust))))
                .unwrap_or(FaceSource::Failed),
            Source::Listed(source) => {
                let base = self.base_url.clone();
                let sources = crate::navigation::font_sources(
                    &crate::css::parse_font_sources(source),
                    base.as_ref(),
                    |url| {
                        let check = self.content_security_policy().url(
                            Directive::Font,
                            url,
                            Initiator::default(),
                        );
                        self.permits(check)
                    },
                );
                let fonts = self.canvas_fonts();
                let fetch = fonts
                    .web_font_fetcher()
                    .unwrap_or_else(|| self.web_font_fetcher());
                let origin = base.as_ref().map_or("", AppUrl::origin);
                FaceSource::lazy(crate::navigation::web_font_source(
                    &fonts,
                    sources,
                    (adjust, display),
                    origin,
                    fetch,
                ))
            }
        };
        *state.face.borrow_mut() = Some(face.clone());
        Some(face)
    }

    fn load_face(&mut self, object: &ObjectHandle) {
        let Some(state) = Self::face_state(&Value::Object(object.clone())) else {
            return;
        };
        if state.status.get() != Status::Unloaded {
            return;
        }
        let status = self.prepare_face(&state).map_or(Status::Error, |source| {
            source.resolve();
            source.status()
        });
        self.set_face_status(object, status);
    }

    pub(super) fn construct_font_face(
        &mut self,
        arguments: Vec<Value>,
        new_target: Value,
    ) -> Result<Value, ScriptError> {
        let mut arguments = arguments.into_iter();
        let family = arguments.next().unwrap_or(Value::Undefined);
        let family = self.coerce_string(family)?;
        let source = arguments.next().unwrap_or(Value::Undefined);
        let source = match source {
            Value::String(text) => Source::Listed(text.to_string()),
            Value::TypedArray(_) | Value::Bytes(_) => {
                Source::Bytes(self.buffer_source_bytes(&source)?)
            }
            other => Source::Listed(self.coerce_string(other)?),
        };
        let mut descriptors = DESCRIPTORS.map(|(.., initial)| initial.to_string());
        descriptors[0] = family;
        if let Some(given) = arguments.next().filter(|given| !is_primitive(given)) {
            for (index, (name, ..)) in DESCRIPTORS.iter().enumerate().skip(1) {
                let value = self.get_property(&given, name)?;
                if !matches!(value, Value::Undefined) {
                    descriptors[index] = self.coerce_string(value)?;
                }
            }
        }
        let bytes = matches!(source, Source::Bytes(_));
        let prototype = match &new_target {
            Value::Object(_) => self.prototype_from_constructor(&new_target)?,
            _ => self.intrinsics.font_faces.face.clone(),
        };
        let face = Self::new_face(prototype, descriptors, source);
        // a face given its bytes loads at once
        if bytes {
            self.load_face(&face);
        }
        Ok(Value::Object(face))
    }

    pub(super) fn call_font(
        &mut self,
        member: FontMember,
        this: Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        use FontMember as M;
        let first = arguments.first().cloned().unwrap_or(Value::Undefined);
        match member {
            M::Complete => {
                self.complete_font_requests();
                return Ok(Value::Undefined);
            }
            M::Loading => {
                self.font_event("loading", Vec::new())?;
                return Ok(Value::Undefined);
            }
            M::CheckReady => {
                self.check_fonts_ready()?;
                return Ok(Value::Undefined);
            }
            M::FaceConstructor | M::SetConstructor => {
                return Err(self.type_error("Illegal constructor"));
            }
            M::Descriptor(_) | M::SetDescriptor(_) | M::Status | M::Loaded | M::Load => {
                let Some(state) = Self::face_state(&this) else {
                    return Err(self.type_error("Illegal invocation"));
                };
                let Value::Object(object) = &this else {
                    return Err(self.type_error("Illegal invocation"));
                };
                let in_set = self
                    .font_set_faces
                    .borrow()
                    .iter()
                    .any(|face| ObjectHandle::ptr_eq(object, face));
                return Ok(match member {
                    M::Descriptor(index) => {
                        Value::String(state.descriptors.borrow()[index].clone().into())
                    }
                    M::SetDescriptor(index) => {
                        state.descriptors.borrow_mut()[index] = self.coerce_string(first)?;
                        if in_set {
                            self.publish_fonts();
                        }
                        Value::Undefined
                    }
                    M::Status => {
                        self.sheet_faces();
                        Value::String(
                            match state.status.get() {
                                Status::Unloaded => "unloaded",
                                Status::Loading => "loading",
                                Status::Loaded => "loaded",
                                Status::Error => "error",
                            }
                            .into(),
                        )
                    }
                    M::Loaded => {
                        // the page's text loads the faces it needs, and a script that waits for
                        // one may never read the set again
                        if matches!(state.source, Source::Sheet) {
                            drop(self.measure());
                            self.sheet_faces();
                        }
                        Value::Promise(state.loaded.clone())
                    }
                    _ => {
                        self.load_face(object);
                        Value::Promise(state.loaded.clone())
                    }
                });
            }
            M::Add => {
                let Value::Object(face) = &first else {
                    return Err(self.type_error("Failed to execute 'add' on 'FontFaceSet': parameter 1 is not of type 'FontFace'."));
                };
                let Some(state) = Self::face_state(&first) else {
                    return Err(self.type_error("Failed to execute 'add' on 'FontFaceSet': parameter 1 is not of type 'FontFace'."));
                };
                if !matches!(state.source, Source::Sheet)
                    && !self
                        .font_set_faces
                        .borrow()
                        .iter()
                        .any(|entry| ObjectHandle::ptr_eq(entry, face))
                {
                    self.prepare_face(&state);
                    self.font_set_faces.borrow_mut().push(face.clone());
                    if state.status.get() == Status::Loading {
                        self.track_font(&state);
                    }
                    self.publish_fonts();
                }
                return Ok(this);
            }
            _ => {}
        }
        if member == M::Ready {
            drop(self.measure());
        }
        let sheet = self.sheet_faces();
        let added = self.font_set_faces.borrow().clone();
        let position = |faces: &[ObjectHandle], value: &Value| {
            faces.iter().position(
                |face| matches!(value, Value::Object(object) if ObjectHandle::ptr_eq(object, face)),
            )
        };
        match member {
            M::Delete => {
                let Some(index) = position(&added, &first) else {
                    return Ok(Value::Bool(false));
                };
                let removed = self.font_set_faces.borrow_mut().remove(index);
                self.untrack_font(&removed);
                self.publish_fonts();
                Ok(Value::Bool(true))
            }
            M::Clear => {
                for face in self.font_set_faces.take() {
                    self.untrack_font(&face);
                }
                self.publish_fonts();
                Ok(Value::Undefined)
            }
            M::Has => Ok(Value::Bool(
                position(&sheet, &first).is_some() || position(&added, &first).is_some(),
            )),
            M::Size => Ok(Value::Number((sheet.len() + added.len()) as f64)),
            M::Values => {
                let list =
                    Self::new_array(sheet.into_iter().chain(added).map(Value::Object).collect());
                let values = self.get_property(&list, "values")?;
                self.call_function(values, list, Vec::new())
            }
            M::ForEach => {
                let receiver = arguments.get(1).cloned().unwrap_or(Value::Undefined);
                for face in sheet.into_iter().chain(added) {
                    let face = Value::Object(face);
                    self.call_function(
                        first.clone(),
                        receiver.clone(),
                        vec![face.clone(), face, this.clone()],
                    )?;
                }
                Ok(Value::Undefined)
            }
            M::Ready => {
                if let Some(ready) = &self.fonts_ready {
                    return Ok(Value::Promise(ready.clone()));
                }
                let ready = self.fulfilled_promise(this);
                self.fonts_ready = Some(ready.clone());
                Ok(Value::Promise(ready))
            }
            M::SetStatus => Ok(Value::String(
                if self.font_loading.is_some() || self.fonts_pending() {
                    "loading"
                } else {
                    "loaded"
                }
                .into(),
            )),
            M::SetLoad | M::Check => {
                let font = self.coerce_string(first)?;
                let text = match arguments.get(1) {
                    None | Some(Value::Undefined) => " ".to_string(),
                    Some(text) => self.coerce_string(text.clone())?,
                };
                let Some((_, stack, style)) = crate::css::canvas_font(&font) else {
                    let error = dom_exception(
                        "SyntaxError",
                        &format!("Could not resolve '{font}' as a font."),
                    );
                    return if member == M::Check {
                        Err(self.throw_value(error))
                    } else {
                        Ok(Value::Promise(self.rejected_promise_value(error)))
                    };
                };
                let families = crate::font::font_stack_families(stack).unwrap_or_default();
                let fonts = self.canvas_fonts();
                let mut entries = sheet;
                entries.extend(added);
                let matching: Vec<ObjectHandle> = families
                    .iter()
                    .flat_map(|family| fonts.faces_for_text(family, style, &text))
                    .filter_map(|index| entries.get(index).cloned())
                    .collect();
                if member == M::Check {
                    let loaded = matching.iter().all(|face| {
                        Self::face_state(&Value::Object(face.clone()))
                            .is_some_and(|state| state.status.get() == Status::Loaded)
                    });
                    return Ok(Value::Bool(loaded));
                }
                let mut promises = Vec::with_capacity(matching.len());
                for face in matching {
                    self.load_face(&face);
                    if let Some(state) = Self::face_state(&Value::Object(face)) {
                        promises.push(state.loaded.clone());
                    }
                }
                self.wait_for_promises(promises)
            }
            _ => Err(self.type_error("Illegal invocation")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weights_read_as_css_writes_them() {
        assert_eq!(weights("bold"), Some((700, 700)));
        assert_eq!(weights("100 900"), Some((100, 900)));
        assert_eq!(weights("normal"), Some((400, 400)));
    }
}
