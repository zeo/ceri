// the CSS custom highlight registry: named sets of ranges that ::highlight() styles without
// touching the document

use super::collections::{Collection, CollectionKind, CollectionMethod, IterationKind};
use super::object::{JsObject, ObjectClass, ObjectHandle, Property, Slot, new_object};
use super::operations::to_int32_number;
use super::realm::{Builder, Native};
use super::*;
use crate::css::ViewTransitionName;
use crate::dom::{Boundary, LiveRange};
use crate::layout::{HighlightStyle, ProseSpan};
use std::cell::Cell;

const TYPES: &[&str] = &["highlight", "spelling-error", "grammar-error"];

#[derive(Clone, Copy, Debug)]
pub(super) enum HighlightMember {
    Registry,
    Priority,
    SetPriority,
    Type,
    SetType,
    FromPoint,
}

pub(super) struct HighlightInterfaces {
    pub(super) highlight: ObjectHandle,
    pub(super) registry: ObjectHandle,
    entries: Rc<RefCell<Collection>>,
}

pub(super) struct HighlightRecord {
    pub(super) ranges: Rc<RefCell<Collection>>,
    priority: Cell<i32>,
    kind: Cell<&'static str>,
}

impl HighlightRecord {
    pub(super) fn new(ranges: Rc<RefCell<Collection>>) -> Self {
        Self {
            ranges,
            priority: Cell::new(0),
            kind: Cell::new(TYPES[0]),
        }
    }
}

pub(super) fn accessor(
    build: &Builder,
    target: &ObjectHandle,
    key: &str,
    getter: Native,
    setter: Option<Native>,
) {
    let get = Value::Object(build.function(getter, &format!("get {key}"), 0));
    let set = setter.map(|setter| Value::Object(build.function(setter, &format!("set {key}"), 1)));
    target.borrow_mut().define(
        key.to_string(),
        Property {
            slot: Slot::accessor(Some(get), set),
            enumerable: true,
            writable: false,
            configurable: true,
        },
    );
}

pub(super) fn method(
    build: &Builder,
    target: &ObjectHandle,
    key: &str,
    native: Native,
    length: u32,
) -> Value {
    let function = Value::Object(build.function(native, key, length));
    target.borrow_mut().define(
        key.to_string(),
        Property {
            enumerable: true,
            ..Property::data(function.clone())
        },
    );
    function
}

pub(super) fn create(
    build: &Builder,
    object_prototype: &ObjectHandle,
    css: &ObjectHandle,
    globals: &mut Vec<(&'static str, Value)>,
) -> HighlightInterfaces {
    use CollectionMethod as C;
    let define = |kind: CollectionKind, name: &str, iterator: &str| {
        let prototype = new_object(JsObject::with_prototype(
            Some(object_prototype.clone()),
            ObjectClass::Ordinary,
        ));
        for (key, native, length) in [
            ("has", C::Has(kind), 1),
            ("delete", C::Delete(kind), 1),
            ("clear", C::Clear(kind), 0),
            ("forEach", C::ForEach(kind), 1),
            ("entries", C::Iterate(kind, IterationKind::Entries), 0),
            ("keys", C::Iterate(kind, IterationKind::Keys), 0),
            ("values", C::Iterate(kind, IterationKind::Values), 0),
        ] {
            let function = method(build, &prototype, key, Native::Collection(native), length);
            if key == iterator {
                prototype.borrow_mut().define(
                    symbol_key!(iterator).to_string(),
                    Property::hidden(function),
                );
            }
        }
        accessor(
            build,
            &prototype,
            "size",
            Native::Collection(C::Size(kind)),
            None,
        );
        prototype.borrow_mut().define(
            symbol_key!(toStringTag).to_string(),
            Property {
                writable: false,
                ..Property::hidden(Value::String(name.into()))
            },
        );
        prototype
    };

    let kind = CollectionKind::Highlight;
    let highlight = define(kind, "Highlight", "values");
    method(
        build,
        &highlight,
        "add",
        Native::Collection(C::Add(kind)),
        1,
    );
    for (key, getter, setter) in [
        (
            "priority",
            HighlightMember::Priority,
            HighlightMember::SetPriority,
        ),
        ("type", HighlightMember::Type, HighlightMember::SetType),
    ] {
        accessor(
            build,
            &highlight,
            key,
            Native::Highlight(getter),
            Some(Native::Highlight(setter)),
        );
    }
    let constructor = build.constructor(
        Native::Collection(C::Constructor(kind)),
        "Highlight",
        0,
        &highlight,
    );
    globals.push(("Highlight", Value::Object(constructor)));

    let kind = CollectionKind::HighlightRegistry;
    let prototype = define(kind, "HighlightRegistry", "entries");
    for (key, native, length) in [
        ("get", Native::Collection(C::Get(kind)), 1),
        ("set", Native::Collection(C::Set(kind)), 2),
        (
            "highlightsFromPoint",
            Native::Highlight(HighlightMember::FromPoint),
            2,
        ),
    ] {
        method(build, &prototype, key, native, length);
    }
    let constructor = build.constructor(
        Native::IllegalConstructor,
        "HighlightRegistry",
        0,
        &prototype,
    );
    globals.push(("HighlightRegistry", Value::Object(constructor)));
    accessor(
        build,
        css,
        "highlights",
        Native::Highlight(HighlightMember::Registry),
        None,
    );
    let entries = Rc::new(RefCell::new(Collection::new(false)));
    HighlightInterfaces {
        highlight,
        registry: new_object(JsObject::with_prototype(
            Some(prototype),
            ObjectClass::HighlightRegistry(entries.clone()),
        )),
        entries,
    }
}

fn highlight_record(value: &Value) -> Option<Rc<HighlightRecord>> {
    let Value::Object(object) = value.resolve() else {
        return None;
    };
    match &object.borrow().class {
        ObjectClass::Highlight(record) => Some(record.clone()),
        _ => None,
    }
}

impl ScriptRuntime {
    // converts the key a highlight or the registry is given, as their WebIDL types ask
    pub(super) fn highlight_key(
        &mut self,
        method: CollectionMethod,
        key: Value,
        value: Option<&Value>,
    ) -> Result<Value, ScriptError> {
        use CollectionKind::{Highlight, HighlightRegistry};
        use CollectionMethod as C;
        let name = match method {
            C::Add(Highlight) => "add",
            C::Has(Highlight) => "has",
            C::Delete(Highlight) => "delete",
            C::Get(HighlightRegistry)
            | C::Has(HighlightRegistry)
            | C::Delete(HighlightRegistry)
            | C::Set(HighlightRegistry) => {
                let key = Value::String(self.coerce_string(key)?.into());
                if matches!(method, C::Set(_)) && value.and_then(highlight_record).is_none() {
                    return Err(self.type_error(
                        "Failed to execute 'set' on 'HighlightRegistry': parameter 2 is not of type 'Highlight'.",
                    ));
                }
                return Ok(key);
            }
            _ => return Ok(key),
        };
        if self.abstract_range(&key).is_none() {
            return Err(self.type_error(format!(
                "Failed to execute '{name}' on 'Highlight': parameter 1 is not of type 'AbstractRange'."
            )));
        }
        Ok(key.resolve())
    }

    pub(super) fn construct_highlight(
        &mut self,
        ranges: Vec<Value>,
        new_target: Option<Value>,
    ) -> Result<Value, ScriptError> {
        let Some(new_target) = new_target else {
            return Err(self.type_error(
                "Failed to construct 'Highlight': Please use the 'new' operator, this DOM object constructor cannot be called as a function.",
            ));
        };
        if let Some(index) = ranges
            .iter()
            .position(|range| self.abstract_range(range).is_none())
        {
            return Err(self.type_error(format!(
                "Failed to construct 'Highlight': parameter {} is not of type 'AbstractRange'.",
                index + 1
            )));
        }
        let default = self.intrinsics.highlights.highlight.clone();
        let prototype = self.prototype_from_constructor_or(&new_target, &default)?;
        let (object, collection) = self.new_collection(CollectionKind::Highlight, Some(prototype));
        for range in ranges {
            collection
                .borrow_mut()
                .set(range.resolve(), Value::Undefined);
        }
        Ok(object)
    }

    pub(super) fn call_highlight(
        &mut self,
        member: HighlightMember,
        this: Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        let first = arguments.first().cloned().unwrap_or(Value::Undefined);
        match member {
            HighlightMember::Registry => {
                return Ok(Value::Object(self.intrinsics.highlights.registry.clone()));
            }
            HighlightMember::FromPoint => {
                let y = arguments.get(1).cloned().unwrap_or(Value::Undefined);
                let x = self.coerce_number(first)?;
                let y = self.coerce_number(y)?;
                return Ok(self.highlights_from_point(x, y));
            }
            _ => {}
        }
        let Some(record) = highlight_record(&this) else {
            return Err(self.type_error("Illegal invocation"));
        };
        Ok(match member {
            HighlightMember::Priority => Value::Number(f64::from(record.priority.get())),
            HighlightMember::SetPriority => {
                let priority = self.coerce_number(first)?;
                record.priority.set(to_int32_number(priority));
                Value::Undefined
            }
            HighlightMember::SetType => {
                let kind = self.coerce_string(first)?;
                if let Some(known) = TYPES.iter().find(|known| **known == kind) {
                    record.kind.set(known);
                }
                Value::Undefined
            }
            _ => Value::String(record.kind.get().into()),
        })
    }

    // the registered highlights from the lowest up: by priority, then in the order registered
    fn stacked_highlights(&self) -> Vec<(Value, Value, Rc<HighlightRecord>)> {
        let mut found: Vec<_> = self
            .intrinsics
            .highlights
            .entries
            .borrow()
            .values()
            .into_iter()
            .filter_map(|(name, value)| {
                let record = highlight_record(&value)?;
                Some((name, value, record))
            })
            .collect();
        found.sort_by_key(|(_, _, record)| record.priority.get());
        found
    }

    fn highlight_ranges(&self, record: &HighlightRecord) -> Vec<(Value, Vec<ProseSpan>)> {
        record
            .ranges
            .borrow()
            .values()
            .into_iter()
            .filter_map(|(value, _)| {
                let spans = self.range_text_spans(self.abstract_range(&value)?);
                Some((value, spans))
            })
            .collect()
    }

    // what the registered highlights cover, lowest first, before any style is resolved
    pub(super) fn highlight_spans(&self) -> Vec<ProseSpan> {
        let mut spans = Vec::new();
        for (name, _, record) in self.stacked_highlights() {
            let Value::String(name) = name else {
                continue;
            };
            let name = ViewTransitionName::intern(&name);
            for (_, found) in self.highlight_ranges(&record) {
                spans.extend(found.into_iter().map(|span| ProseSpan {
                    highlight: Some((name, HighlightStyle::default())),
                    ..span
                }));
            }
        }
        spans
    }

    fn highlights_from_point(&mut self, x: f64, y: f64) -> Value {
        // text under another element's box is not at the point
        let node = self
            .caret_from_point(x, y)
            .map(|(node, _, _)| node)
            .filter(|&node| {
                let element = self.element_from_point(x, y);
                element.is_some() && self.document.borrow().parent(node) == element
            });
        let Some(node) = node else {
            return Self::new_array(Vec::new());
        };
        let mut found = Vec::new();
        for (_, highlight, record) in self.stacked_highlights().into_iter().rev() {
            let mut ranges = self.highlight_ranges(&record);
            ranges.retain(|(_, spans)| {
                spans.iter().filter(|span| span.node == node).any(|span| {
                    let boundary = |offset| Boundary { node, offset };
                    self.range_rects(LiveRange {
                        start: boundary(span.start),
                        end: boundary(span.end),
                    })
                    .iter()
                    .any(|rect| {
                        (f64::from(rect.x)..f64::from(rect.x + rect.width)).contains(&x)
                            && (f64::from(rect.y)..f64::from(rect.y + rect.height)).contains(&y)
                    })
                })
            });
            if !ranges.is_empty() {
                let ranges = ranges.into_iter().map(|(value, _)| value).collect();
                found.push(self.object_from_entries(vec![
                    ("highlight".to_string(), highlight),
                    ("ranges".to_string(), Self::new_array(ranges)),
                ]));
            }
        }
        Self::new_array(found)
    }
}
