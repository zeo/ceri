// FontFace and document.fonts: a face from bytes or from urls of the app, loaded when asked,
// and the set that hands its loaded faces to the page's fonts

use super::object::{JsObject, ObjectClass, ObjectHandle, Property, Slot, new_object};
use super::operations::is_primitive;
use super::realm::{Builder, Native};
use super::*;
use crate::css::FontFaceSource;
use std::cell::Cell;
use std::time::{Duration, Instant};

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
type Descriptors = [String; DESCRIPTORS.len()];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Status {
    Unloaded,
    Loading,
    Loaded,
    Error,
}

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
    loaded: PromiseHandle,
    face: RefCell<Option<Rc<crate::font::FontFace>>>,
}

impl FaceState {
    pub(super) fn trace(self: &Rc<Self>, tracer: &mut super::heap::Tracer) {
        if !tracer.visit_rc(self) {
            return;
        }
        tracer.trace_promise(&self.loaded);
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
            "@@toStringTag".to_string(),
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
    for key in ["values", "keys", "entries", "@@iterator"] {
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
    fn face_state(value: &Value) -> Option<Rc<FaceState>> {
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

    // hands the loaded faces in document.fonts to the page's fonts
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
                    weights: weights(&descriptors[2]),
                    italic: matches!(descriptors[1].as_str(), "italic" | "oblique")
                        || descriptors[1].starts_with("oblique"),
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
        for (index, face) in faces.iter().enumerate() {
            if let Some(loaded) = fonts.sheet_face_loaded(index) {
                self.settle_face(face, loaded);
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
                loaded: Self::pending_promise(),
                face: RefCell::new(None),
            })),
        ))
    }

    fn settle_face(&mut self, object: &ObjectHandle, loaded: bool) {
        let face = Value::Object(object.clone());
        let Some(state) = Self::face_state(&face) else {
            return;
        };
        if matches!(state.status.get(), Status::Loaded | Status::Error) {
            return;
        }
        if loaded {
            state.status.set(Status::Loaded);
            self.settle_promise(&state.loaded, PromiseOutcome::Fulfilled(face));
        } else {
            state.status.set(Status::Error);
            state.loaded.borrow_mut().handled = true;
            let error = dom_exception("NetworkError", "A network error occurred.");
            self.settle_promise(&state.loaded, PromiseOutcome::Rejected(error));
        }
    }

    pub(super) fn fonts_pending(&self) -> bool {
        (self.layout_inputs.as_ref()).is_some_and(|inputs| inputs.borrow().fonts.awaits_web_faces())
    }

    // sends for a face the page's text needs. the first ones hold the page's thread for a moment,
    // as a face that is close by would otherwise have the text drawn twice
    pub(crate) fn web_font_sender(&self) -> crate::font::WebFontSender {
        const HOLD: Duration = Duration::from_millis(100);
        let provider = self.resource_provider.clone();
        let ahead = self.ahead.clone();
        let until = Cell::new(None);
        Rc::new(move |url| {
            let Some(provider) = &provider else {
                return false;
            };
            let Ok(url) = AppUrl::parse_web(url) else {
                return false;
            };
            let Some(id) = provider.read_ahead(&ResourceRequest::get(url), true) else {
                return false;
            };
            let until = until.get().unwrap_or_else(|| {
                let end = Instant::now() + HOLD;
                until.set(Some(end));
                end
            });
            while ahead.is_coming(id) {
                if Instant::now() >= until {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            false
        })
    }

    // sets the page's text with the faces that have come since it was last set
    pub(crate) fn settle_web_faces(&mut self, wait: bool) -> bool {
        let _heap = heap::enter(self.heap_id);
        let fonts = self.canvas_fonts();
        if !fonts.settle_web_faces(wait) {
            return false;
        }
        self.invalidate_sizes();
        self.sheet_faces();
        if !fonts.awaits_web_faces() {
            if let Some(ready) = self.fonts_ready.take() {
                let set = self.font_set();
                self.settle_promise(&ready, PromiseOutcome::Fulfilled(set));
            }
            self.release_page_load();
        }
        true
    }

    fn load_face(&mut self, object: &ObjectHandle) {
        let Some(state) = Self::face_state(&Value::Object(object.clone())) else {
            return;
        };
        if state.status.get() != Status::Unloaded {
            return;
        }
        state.status.set(Status::Loading);
        let parsed = match &state.source {
            Source::Sheet => {
                let faces = self.sheet_faces();
                let index = faces
                    .iter()
                    .position(|face| ObjectHandle::ptr_eq(face, object));
                let loaded = index.is_some_and(|index| self.canvas_fonts().load_sheet_face(index));
                return self.settle_face(object, loaded);
            }
            Source::Bytes(bytes) => crate::font::FontFace::parse(bytes.clone()).ok(),
            Source::Listed(source) => {
                let resources = self.resources.clone().unwrap_or_default();
                let provider = self.resource_provider.clone();
                let page = self.cors_page();
                let base = self.base_url.clone();
                let installed = self.canvas_fonts().source();
                crate::css::parse_font_sources(source)
                    .into_iter()
                    .find_map(|source| {
                        let bytes = match source {
                            FontFaceSource::Local(name) => {
                                installed.as_ref()?.local(&name)?.data().to_vec()
                            }
                            FontFaceSource::Url(url) => match crate::image::decode_data_url(&url) {
                                Some((_, bytes)) => bytes,
                                None => {
                                    let url = base.as_ref()?.resolve(&url).ok()?;
                                    let check = self.content_security_policy().url(
                                        Directive::Font,
                                        &url.to_string(),
                                        Initiator::default(),
                                    );
                                    if !self.permits(check) {
                                        return None;
                                    }
                                    let started = Instant::now();
                                    let found = load_as_page(
                                        &resources,
                                        provider.as_deref(),
                                        &ResourceRequest::get(url.clone()),
                                        page.as_deref(),
                                        "cors",
                                        "same-origin",
                                    )
                                    .map(|found| found.map(|(_, resource)| resource));
                                    let seen = found.as_ref().map(Option::as_ref);
                                    resources.note_found(
                                        started,
                                        page.as_deref(),
                                        &url,
                                        "css",
                                        seen,
                                    );
                                    found.ok()??.body().to_vec()
                                }
                            },
                        };
                        crate::font::FontFace::parse(bytes).ok()
                    })
            }
        };
        let face =
            parsed.map(|face| Rc::new(face.adjusted(adjustment(&state.descriptors.borrow()))));
        let loaded = face.is_some();
        *state.face.borrow_mut() = face;
        self.settle_face(object, loaded);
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
                        let unloaded = state.status.get() == Status::Unloaded;
                        self.load_face(object);
                        if in_set && unloaded {
                            self.publish_fonts();
                        }
                        Value::Promise(state.loaded.clone())
                    }
                });
            }
            _ => {}
        }
        let sheet = self.sheet_faces();
        let added = self.font_set_faces.borrow().clone();
        let position = |faces: &[ObjectHandle], value: &Value| {
            faces.iter().position(
                |face| matches!(value, Value::Object(object) if ObjectHandle::ptr_eq(object, face)),
            )
        };
        match member {
            M::Add => {
                let Value::Object(face) = &first else {
                    return Err(self.type_error("Failed to execute 'add' on 'FontFaceSet': parameter 1 is not of type 'FontFace'."));
                };
                if Self::face_state(&first).is_none() {
                    return Err(self.type_error("Failed to execute 'add' on 'FontFaceSet': parameter 1 is not of type 'FontFace'."));
                }
                if position(&sheet, &first).is_none() && position(&added, &first).is_none() {
                    self.font_set_faces.borrow_mut().push(face.clone());
                    self.load_face(face);
                    self.publish_fonts();
                }
                Ok(this)
            }
            M::Delete => {
                let Some(index) = position(&added, &first) else {
                    return Ok(Value::Bool(false));
                };
                self.font_set_faces.borrow_mut().remove(index);
                self.publish_fonts();
                Ok(Value::Bool(true))
            }
            M::Clear => {
                self.font_set_faces.borrow_mut().clear();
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
                // the page's text sends for the faces it needs
                drop(self.measure());
                if !self.fonts_pending() {
                    return Ok(Value::Promise(self.fulfilled_promise(this)));
                }
                let ready = self.fonts_ready.get_or_insert_with(Self::pending_promise);
                Ok(Value::Promise(ready.clone()))
            }
            M::SetStatus => Ok(Value::String(
                match self.fonts_pending() {
                    true => "loading",
                    false => "loaded",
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
                let mut matching: Vec<ObjectHandle> = families
                    .iter()
                    .flat_map(|family| fonts.faces_for_text(family, style, &text))
                    .filter_map(|index| sheet.get(index).cloned())
                    .collect();
                matching.extend(added.into_iter().filter(|face| {
                    Self::face_state(&Value::Object(face.clone())).is_some_and(|state| {
                        families.contains(&state.descriptors.borrow()[0].to_lowercase())
                    })
                }));
                let status = |face: &ObjectHandle| {
                    Self::face_state(&Value::Object(face.clone())).map(|state| state.status.get())
                };
                if member == M::Check {
                    let loaded = |face| status(face) == Some(Status::Loaded);
                    return Ok(Value::Bool(matching.iter().all(loaded)));
                }
                for face in &matching {
                    self.load_face(face);
                }
                let failed = matching
                    .iter()
                    .any(|face| status(face) == Some(Status::Error));
                Ok(Value::Promise(if failed {
                    self.rejected_promise_value(dom_exception(
                        "NetworkError",
                        "A network error occurred.",
                    ))
                } else {
                    let faces = matching.into_iter().map(Value::Object).collect();
                    self.fulfilled_promise(Self::new_array(faces))
                }))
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
