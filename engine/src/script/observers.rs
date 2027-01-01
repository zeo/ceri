// MutationObserver, ResizeObserver and IntersectionObserver: the document journals its
// mutations for the first, and the other two compare a fresh layout at each rendering step
use super::geometry::ResizeSizes;
use super::object::{JsObject, ObjectClass, ObjectHandle, Property, Slot, new_object};
use super::operations::{is_callable, is_primitive, plain_object};
use super::realm::{Builder, Native};
use super::*;
use crate::css::{ContentVisibility, Display, Position};
use crate::dom::{Mutation, MutationEntry};
use crate::layout::{BoxGeometry, LayoutDocument, Rect};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ObserverKind {
    Mutation,
    Resize,
    Intersection,
}

impl ObserverKind {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Mutation => "MutationObserver",
            Self::Resize => "ResizeObserver",
            Self::Intersection => "IntersectionObserver",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ObserverMethod {
    Observe,
    Unobserve,
    Disconnect,
    TakeRecords,
}

const METHODS: &[(&str, ObserverMethod, u32)] = &[
    ("observe", ObserverMethod::Observe, 1),
    ("unobserve", ObserverMethod::Unobserve, 1),
    ("disconnect", ObserverMethod::Disconnect, 0),
    ("takeRecords", ObserverMethod::TakeRecords, 0),
];

pub(super) struct ObserverInterfaces {
    prototypes: [ObjectHandle; 3],
}

pub(super) fn create(
    build: &Builder,
    object_prototype: &ObjectHandle,
    globals: &mut Vec<(&'static str, Value)>,
) -> ObserverInterfaces {
    let prototypes = [
        ObserverKind::Mutation,
        ObserverKind::Resize,
        ObserverKind::Intersection,
    ]
    .map(|kind| {
        let prototype = new_object(JsObject::with_prototype(
            Some(object_prototype.clone()),
            ObjectClass::Ordinary,
        ));
        for &(name, method, length) in METHODS {
            // a MutationObserver has no unobserve
            // and a ResizeObserver has no records to take
            if kind == ObserverKind::Mutation && method == ObserverMethod::Unobserve
                || kind == ObserverKind::Resize && method == ObserverMethod::TakeRecords
            {
                continue;
            }
            let function = build.function(Native::Observer(method), name, length);
            prototype.borrow_mut().define(
                name.to_string(),
                Property {
                    enumerable: true,
                    ..Property::data(Value::Object(function))
                },
            );
        }
        prototype.borrow_mut().define(
            symbol_key!(toStringTag).to_string(),
            Property {
                slot: Slot::Data(Value::String(kind.name().into())),
                enumerable: false,
                writable: false,
                configurable: true,
            },
        );
        if kind == ObserverKind::Intersection {
            for name in ["root", "rootMargin", "scrollMargin", "thresholds"] {
                build.getter(&prototype, name, Native::KeptGetter(name), None);
            }
        }
        let constructor = build.constructor(
            Native::ObserverConstructor(kind),
            kind.name(),
            1,
            &prototype,
        );
        globals.push((kind.name(), Value::Object(constructor)));
        prototype
    });
    ObserverInterfaces { prototypes }
}

#[derive(Debug, Default)]
struct MutationOptions {
    child_list: bool,
    attributes: bool,
    character_data: bool,
    subtree: bool,
    attribute_old_value: bool,
    character_data_old_value: bool,
    attribute_filter: Option<Vec<String>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ResizeBox {
    Content,
    Border,
    DevicePixels,
}

impl ResizeBox {
    fn size(self, sizes: &ResizeSizes) -> (f32, f32) {
        match self {
            Self::Border => sizes.border,
            Self::Content => sizes.content,
            Self::DevicePixels => sizes.physical,
        }
    }
}

enum Observation {
    Mutation {
        node: NodeId,
        options: MutationOptions,
    },
    Resize {
        node: NodeId,
        observed: ResizeBox,
        // the last size reported, starting at zero so an empty box reports nothing
        last: (f32, f32),
        active: Option<ResizeSizes>,
    },
    Intersection {
        node: NodeId,
        // -1 until the first notification
        previous_index: i64,
        previous_intersecting: bool,
    },
}

impl Observation {
    fn node(&self) -> NodeId {
        match self {
            Self::Mutation { node, .. }
            | Self::Resize { node, .. }
            | Self::Intersection { node, .. } => *node,
        }
    }
}

#[derive(Clone, Debug, Default)]
struct IntersectionConfig {
    root: Option<NodeId>,
    // top, right, bottom, left; a percentage is a fraction of the root's size
    margin: [(f32, bool); 4],
    thresholds: Vec<f64>,
}

pub(super) struct ObserverRecord {
    kind: ObserverKind,
    object: super::object::ObjectWeak,
    // the observer stays alive while it observes something, as the standard requires
    held: Option<ObjectHandle>,
    callback: Value,
    observations: Vec<Observation>,
    queue: Vec<Value>,
    removed: BTreeMap<NodeId, crate::hashing::HashSet<NodeId>>,
    intersection: IntersectionConfig,
    // the layouts every observed element was last looked at in, that of the page first
    looked: Vec<Option<u64>>,
}

impl ObserverRecord {
    fn pending(&self) -> bool {
        !self.queue.is_empty() || !self.removed.is_empty()
    }

    // an observer whose code is gone observes nothing more
    pub(super) fn quiet(&mut self, gone: impl Fn(&Value) -> bool) {
        if gone(&self.callback) {
            self.callback = Value::Undefined;
            self.held = None;
            self.observations.clear();
            self.queue.clear();
            self.removed.clear();
        }
    }

    pub(super) fn trace(&self, tracer: &mut super::heap::Tracer) {
        if let Some(held) = &self.held {
            tracer.mark_object(held.clone());
        }
        tracer.trace_value(&self.callback);
        for value in &self.queue {
            tracer.trace_value(value);
        }
    }
}

fn intersect(left: Rect, right: Rect) -> Option<Rect> {
    let x = left.x.max(right.x);
    let y = left.y.max(right.y);
    let right_edge = (left.x + left.width).min(right.x + right.width);
    let bottom = (left.y + left.height).min(right.y + right.height);
    // edge-adjacent boxes still intersect, with an empty rectangle
    (right_edge >= x && bottom >= y).then_some(Rect {
        x,
        y,
        width: right_edge - x,
        height: bottom - y,
    })
}

// the root of an observer, larger by its margins
fn with_margin(root: Rect, margin: [(f32, bool); 4]) -> Rect {
    let side = |(value, percent): (f32, bool), extent: f32| {
        if percent {
            value / 100.0 * extent
        } else {
            value
        }
    };
    let [top, right, bottom, left] = margin;
    let (top, bottom) = (side(top, root.height), side(bottom, root.height));
    let (left, right) = (side(left, root.width), side(right, root.width));
    Rect {
        x: root.x - left,
        y: root.y - top,
        width: root.width + left + right,
        height: root.height + top + bottom,
    }
}

// whether a rectangle lies so far beyond another that no part left of it by the boxes around it
// meets that one, where each that cuts it may round its far edges up
fn passes_by(rect: Rect, other: Rect) -> bool {
    let beyond = |start: f32, size: f32, other: f32, extent: f32| {
        let rounding = (start.abs() + size) / 10_000.0;
        start > other + extent || start + size + rounding < other
    };
    beyond(rect.x, rect.width, other.x, other.width)
        || beyond(rect.y, rect.height, other.y, other.height)
}

// the part of a rectangle within the padding box of one that cuts what it holds
fn clipped(rect: Rect, holder: &BoxGeometry) -> Option<Rect> {
    let port = padding_box(holder);
    let limits = Rect {
        x: if holder.clips[0] { port.x } else { rect.x },
        y: if holder.clips[1] { port.y } else { rect.y },
        width: if holder.clips[0] {
            port.width
        } else {
            rect.width
        },
        height: if holder.clips[1] {
            port.height
        } else {
            rect.height
        },
    };
    intersect(rect, limits)
}

// the room inside a box's borders and scrollbars, or all of a transformed box
fn padding_box(geometry: &BoxGeometry) -> Rect {
    if geometry.transform.is_some() {
        return geometry.client;
    }
    let (port, border) = (geometry.scrollport, geometry.border);
    Rect {
        x: port.x + border.left,
        y: port.y + border.top,
        width: (port.width - border.left - border.right).max(0.0),
        height: (port.height - border.top - border.bottom).max(0.0),
    }
}

impl ScriptRuntime {
    fn size_object(&self, width: f32, height: f32) -> Value {
        let size = self.host_record(
            "ResizeObserverSize",
            [
                ("inlineSize", Value::Number(f64::from(width))),
                ("blockSize", Value::Number(f64::from(height))),
            ],
        );
        Self::frozen_array(vec![size])
    }

    pub(super) fn construct_observer(
        &mut self,
        kind: ObserverKind,
        arguments: Vec<Value>,
        new_target: Value,
    ) -> Result<Value, ScriptError> {
        let callback = arguments.first().cloned().unwrap_or(Value::Undefined);
        if !is_callable(&callback) {
            return Err(self.type_error(format!(
                "Failed to construct '{}': parameter 1 is not of type 'Function'.",
                kind.name()
            )));
        }
        let intersection = if kind == ObserverKind::Intersection {
            self.intersection_config(arguments.get(1))?
        } else {
            IntersectionConfig::default()
        };
        let prototype = match new_target {
            Value::Object(_) => self.prototype_from_constructor(&new_target)?,
            _ => self.intrinsics.observers.prototypes[kind as usize].clone(),
        };
        self.next_observer += 1;
        let id = self.next_observer;
        let object = new_object(JsObject::with_prototype(
            Some(prototype),
            ObjectClass::Observer(id),
        ));
        if kind == ObserverKind::Intersection {
            let root = intersection
                .root
                .map_or(Value::Null, |root| self.node_value(root));
            let margin = intersection
                .margin
                .iter()
                .map(|&(value, percent)| format!("{}{}", value, if percent { "%" } else { "px" }))
                .collect::<Vec<_>>()
                .join(" ");
            let thresholds = Self::frozen_array(
                intersection
                    .thresholds
                    .iter()
                    .map(|&threshold| Value::Number(threshold))
                    .collect(),
            );
            let mut observer = object.borrow_mut();
            for (name, value) in [
                ("root", root),
                ("rootMargin", Value::String(margin.into())),
                ("scrollMargin", Value::String("0px 0px 0px 0px".into())),
                ("thresholds", thresholds),
            ] {
                observer.define(records::kept_key(name), Property::hidden(value));
            }
        }
        self.observers.insert(
            id,
            ObserverRecord {
                kind,
                object: object.downgrade(),
                held: None,
                callback,
                observations: Vec::new(),
                queue: Vec::new(),
                removed: BTreeMap::new(),
                intersection,
                looked: Vec::new(),
            },
        );
        Ok(Value::Object(object))
    }

    fn intersection_config(
        &mut self,
        options: Option<&Value>,
    ) -> Result<IntersectionConfig, ScriptError> {
        let mut config = IntersectionConfig {
            thresholds: vec![0.0],
            ..IntersectionConfig::default()
        };
        let Some(options) = options
            .map(Value::resolve)
            .filter(|value| !is_primitive(value))
        else {
            return Ok(config);
        };
        config.root = match self.get_property(&options, "root")?.resolve() {
            Value::Element(handle) => Some(handle.id),
            Value::Document => Some(self.document_node()),
            _ => None,
        };
        let margin = match self.get_property(&options, "rootMargin")? {
            Value::Undefined => "0px".to_string(),
            value => self.coerce_string(value)?,
        };
        let mut parts = Vec::new();
        for token in margin.split_whitespace() {
            let parsed = if let Some(number) = token.strip_suffix("px") {
                number.parse::<f32>().ok().map(|value| (value, false))
            } else if let Some(number) = token.strip_suffix('%') {
                number.parse::<f32>().ok().map(|value| (value, true))
            } else {
                None
            };
            match parsed {
                Some(part) => parts.push(part),
                None => {
                    return Err(self.throw_value(dom_exception(
                        "SyntaxError",
                        "rootMargin must be specified in pixels or percent.",
                    )));
                }
            }
        }
        config.margin = match parts.as_slice() {
            [] => [(0.0, false); 4],
            [all] => [*all; 4],
            [vertical, horizontal] => [*vertical, *horizontal, *vertical, *horizontal],
            [top, horizontal, bottom] => [*top, *horizontal, *bottom, *horizontal],
            [top, right, bottom, left, ..] => [*top, *right, *bottom, *left],
        };
        let threshold = self.get_property(&options, "threshold")?;
        let mut thresholds = match threshold.resolve() {
            Value::Undefined => vec![0.0],
            Value::Array(values) => {
                let values = values.borrow().clone();
                let mut numbers = Vec::new();
                for value in values {
                    numbers.push(self.coerce_number(value)?);
                }
                numbers
            }
            value => vec![self.coerce_number(value)?],
        };
        if thresholds.iter().any(|value| !(0.0..=1.0).contains(value)) {
            return Err(self.range_error(
                "Failed to construct 'IntersectionObserver': Threshold values must be numbers between 0 and 1",
            ));
        }
        if thresholds.is_empty() {
            thresholds.push(0.0);
        }
        thresholds.sort_by(f64::total_cmp);
        config.thresholds = thresholds;
        Ok(config)
    }

    fn this_observer(&mut self, this: &Value) -> Result<u32, ScriptError> {
        if let Value::Object(object) = this
            && let ObjectClass::Observer(id) = object.borrow().class
        {
            return Ok(id);
        }
        Err(self.type_error("Illegal invocation"))
    }

    fn mutation_options(
        &mut self,
        options: Option<&Value>,
    ) -> Result<MutationOptions, ScriptError> {
        let options = options.map(Value::resolve).unwrap_or(Value::Undefined);
        let mut read = |name: &str| -> Result<Option<bool>, ScriptError> {
            if is_primitive(&options) {
                return Ok(None);
            }
            Ok(match self.get_property(&options, name)? {
                Value::Undefined => None,
                value => Some(value.truthy()),
            })
        };
        let child_list = read("childList")?.unwrap_or(false);
        let attributes = read("attributes")?;
        let character_data = read("characterData")?;
        let subtree = read("subtree")?.unwrap_or(false);
        let attribute_old_value = read("attributeOldValue")?;
        let character_data_old_value = read("characterDataOldValue")?;
        let attribute_filter = if is_primitive(&options) {
            None
        } else {
            match self.get_property(&options, "attributeFilter")?.resolve() {
                Value::Undefined => None,
                Value::Array(values) => {
                    let values = values.borrow().clone();
                    let mut names = Vec::new();
                    for value in values {
                        names.push(self.coerce_string(value)?);
                    }
                    Some(names)
                }
                _ => {
                    return Err(self.type_error(
                        "Failed to execute 'observe' on 'MutationObserver': The provided value cannot be converted to a sequence.",
                    ));
                }
            }
        };
        let attributes =
            attributes.unwrap_or(attribute_old_value.is_some() || attribute_filter.is_some());
        let character_data = character_data.unwrap_or(character_data_old_value.is_some());
        let failure = if !child_list && !attributes && !character_data {
            Some(
                "The options object must set at least one of 'attributes', 'characterData', or 'childList' to true.",
            )
        } else if attribute_old_value == Some(true) && !attributes {
            Some(
                "The options object may only set 'attributeOldValue' to true when 'attributes' is true or not present.",
            )
        } else if attribute_filter.is_some() && !attributes {
            Some(
                "The options object may only set 'attributeFilter' when 'attributes' is true or not present.",
            )
        } else if character_data_old_value == Some(true) && !character_data {
            Some(
                "The options object may only set 'characterDataOldValue' to true when 'characterData' is true or not present.",
            )
        } else {
            None
        };
        if let Some(message) = failure {
            return Err(self.type_error(format!(
                "Failed to execute 'observe' on 'MutationObserver': {message}"
            )));
        }
        Ok(MutationOptions {
            child_list,
            attributes,
            character_data,
            subtree,
            attribute_old_value: attribute_old_value.unwrap_or(false),
            character_data_old_value: character_data_old_value.unwrap_or(false),
            attribute_filter,
        })
    }

    fn resize_box(&mut self, options: Option<&Value>) -> Result<ResizeBox, ScriptError> {
        let options = options.map(Value::resolve).unwrap_or(Value::Undefined);
        if matches!(options, Value::Null | Value::Undefined) {
            return Ok(ResizeBox::Content);
        }
        if is_primitive(&options) {
            return Err(self.type_error("ResizeObserver options must be an object".to_string()));
        }
        let value = self.get_property(&options, "box")?;
        if matches!(value, Value::Undefined) {
            return Ok(ResizeBox::Content);
        }
        match self.coerce_string(value)?.as_str() {
            "content-box" => Ok(ResizeBox::Content),
            "border-box" => Ok(ResizeBox::Border),
            "device-pixel-content-box" => Ok(ResizeBox::DevicePixels),
            _ => Err(self.type_error("Invalid ResizeObserver box option".to_string())),
        }
    }

    pub(super) fn call_observer_method(
        &mut self,
        method: ObserverMethod,
        this: Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        let id = self.this_observer(&this)?;
        let kind = self.observers[&id].kind;
        let target = match arguments.first().map(Value::resolve) {
            Some(Value::Element(handle)) => Some(handle.id),
            Some(Value::Document) => Some(self.document_node()),
            _ => None,
        };
        if matches!(method, ObserverMethod::Observe | ObserverMethod::Unobserve)
            && kind != ObserverKind::Mutation
            && !target.is_some_and(|node| self.document.borrow().element(node).is_some())
        {
            return Err(self.type_error(format!("{} requires an Element target", kind.name())));
        }
        match method {
            ObserverMethod::Observe => {
                let Some(node) = target else {
                    return Err(self.type_error(format!(
                        "Failed to execute 'observe' on '{}': parameter 1 is not of type '{}'.",
                        kind.name(),
                        if kind == ObserverKind::Mutation {
                            "Node"
                        } else {
                            "Element"
                        }
                    )));
                };
                let observation = match kind {
                    ObserverKind::Mutation => Observation::Mutation {
                        node,
                        options: self.mutation_options(arguments.get(1))?,
                    },
                    ObserverKind::Resize => Observation::Resize {
                        node,
                        observed: self.resize_box(arguments.get(1))?,
                        last: (-1.0, -1.0),
                        active: None,
                    },
                    ObserverKind::Intersection => Observation::Intersection {
                        node,
                        previous_index: -1,
                        previous_intersecting: false,
                    },
                };
                // what the document logged before this call belongs to the observers already
                // watching, not to this observation
                if kind == ObserverKind::Mutation {
                    self.collect_mutations();
                }
                let record = self.observers.get_mut(&id).expect("observer is registered");
                let existing = record
                    .observations
                    .iter()
                    .position(|current| current.node() == node);
                match (existing, kind) {
                    (Some(index), ObserverKind::Mutation) => {
                        record.removed.remove(&node);
                        record.observations[index] = observation;
                    }
                    (Some(index), ObserverKind::Resize) => {
                        if let (
                            Observation::Resize { observed: old, .. },
                            Observation::Resize { observed: new, .. },
                        ) = (&record.observations[index], &observation)
                            && old != new
                        {
                            record.observations[index] = observation;
                            record.looked.clear();
                        }
                    }
                    (Some(_), _) => {}
                    (None, _) => {
                        record.observations.push(observation);
                        record.looked.clear();
                    }
                }
                record.held = record.object.upgrade();
            }
            ObserverMethod::Unobserve => {
                let record = self.observers.get_mut(&id).expect("observer is registered");
                if let Some(node) = target {
                    record.observations.retain(|current| current.node() != node);
                }
                if record.observations.is_empty() {
                    record.held = None;
                }
            }
            ObserverMethod::Disconnect => {
                let record = self.observers.get_mut(&id).expect("observer is registered");
                record.observations.clear();
                record.queue.clear();
                record.removed.clear();
                record.held = None;
            }
            ObserverMethod::TakeRecords => {
                self.collect_mutations();
                let record = self.observers.get_mut(&id).expect("observer is registered");
                let records = std::mem::take(&mut record.queue);
                return Ok(Self::new_array(records));
            }
        }
        if kind == ObserverKind::Mutation {
            self.journal_mutations();
        }
        Ok(Value::Undefined)
    }

    // what an observer reports, an object of the interface that names it
    fn observer_entry(&self, interface: &str, entry: Value) -> Value {
        if let Value::Object(object) = &entry {
            object
                .borrow_mut()
                .set_prototype(Some(self.intrinsics.hosts[interface].clone()));
        }
        entry
    }

    fn mutation_record(
        &self,
        entry: &MutationEntry,
        include_old: bool,
        prior: &std::cell::OnceCell<JsStr>,
    ) -> Value {
        let document = self.document.borrow();
        let node = |id: Option<NodeId>| {
            id.filter(|&id| document.contains(id))
                .map_or(Value::Null, |id| self.node_value(id))
        };
        let list = |nodes: &[NodeId]| {
            self.node_list(
                nodes
                    .iter()
                    .copied()
                    .filter(|&id| document.contains(id))
                    .collect(),
            )
        };
        let (kind, added, removed, previous, next, name, old) = match &entry.mutation {
            Mutation::ChildList {
                added,
                removed,
                previous,
                next,
            } => (
                "childList",
                list(added),
                list(removed),
                node(*previous),
                node(*next),
                Value::Null,
                Value::Null,
            ),
            Mutation::Attribute { name, old } => (
                "attributes",
                list(&[]),
                list(&[]),
                Value::Null,
                Value::Null,
                Value::String(name.into()),
                match old {
                    Some(old) if include_old => {
                        Value::String(prior.get_or_init(|| old.into()).clone())
                    }
                    _ => Value::Null,
                },
            ),
            Mutation::CharacterData { old } => (
                "characterData",
                list(&[]),
                list(&[]),
                Value::Null,
                Value::Null,
                Value::Null,
                if include_old {
                    Value::String(prior.get_or_init(|| old.into()).clone())
                } else {
                    Value::Null
                },
            ),
        };
        self.observer_entry(
            "MutationRecord",
            plain_object([
                ("type".to_string(), Value::String(kind.into())),
                ("target".to_string(), node(Some(entry.target))),
                ("addedNodes".to_string(), added),
                ("removedNodes".to_string(), removed),
                ("previousSibling".to_string(), previous),
                ("nextSibling".to_string(), next),
                ("attributeName".to_string(), name),
                ("attributeNamespace".to_string(), Value::Null),
                ("oldValue".to_string(), old),
            ]),
        )
    }

    fn interested(record: &mut ObserverRecord, entry: &MutationEntry) -> Option<bool> {
        let mut old = None;
        for observation in &record.observations {
            let Observation::Mutation { node, options } = observation else {
                continue;
            };
            let reaches = entry.target == *node
                || (options.subtree
                    && (entry.ancestors.contains(node)
                        || record.removed.get(node).is_some_and(|targets| {
                            targets.contains(&entry.target)
                                || entry.ancestors.iter().any(|id| targets.contains(id))
                        })));
            if !reaches {
                continue;
            }
            let keep_old = match &entry.mutation {
                Mutation::ChildList { removed, .. } => {
                    // removed subtrees stay observed until delivery, even without child list records
                    if options.subtree && !removed.is_empty() {
                        record
                            .removed
                            .entry(*node)
                            .or_default()
                            .extend(removed.iter().copied());
                    }
                    if !options.child_list {
                        continue;
                    }
                    false
                }
                Mutation::Attribute { name, .. }
                    if options.attributes
                        && options
                            .attribute_filter
                            .as_ref()
                            .is_none_or(|filter| filter.contains(name)) =>
                {
                    options.attribute_old_value
                }
                Mutation::CharacterData { .. } if options.character_data => {
                    options.character_data_old_value
                }
                _ => continue,
            };
            old = Some(keep_old || old == Some(true));
        }
        old
    }

    pub(super) fn has_mutations(&self) -> bool {
        if self.is_content_script {
            self.content_journal
                .as_ref()
                .is_some_and(|journal| !journal.borrow().entries.is_empty())
        } else {
            self.document
                .try_borrow()
                .is_ok_and(|document| document.has_mutations())
        }
    }

    pub(super) fn mutation_records_waiting(&self) -> bool {
        self.observers.values().any(ObserverRecord::pending) || self.slots.waiting()
    }

    pub(super) fn mutation_interest(&self) -> Option<crate::dom::TextChanges> {
        use crate::dom::TextChanges;
        self.observers
            .values()
            .filter(|record| record.kind == ObserverKind::Mutation)
            .flat_map(|record| &record.observations)
            .filter_map(|target| {
                let Observation::Mutation { options, .. } = target else {
                    return None;
                };
                Some(if options.character_data_old_value {
                    TextChanges::OldValue
                } else if options.character_data {
                    TextChanges::Record
                } else {
                    TextChanges::Ignore
                })
            })
            .max()
    }

    pub(super) fn observes_mutations(&self) -> bool {
        self.document.borrow().records_mutations()
    }

    // in creation order
    fn observer_ids_where(&self, wanted: impl Fn(&ObserverRecord) -> bool) -> Vec<u32> {
        let mut ids = (self.observers.iter())
            .filter(|(_, record)| wanted(record))
            .map(|(&id, _)| id)
            .collect::<Vec<_>>();
        ids.sort_unstable();
        ids
    }

    // turns journaled mutations into records queued on the observers that want them
    fn collect_mutations(&mut self) {
        if self.has_mutations() {
            // taking records clears the queue, but preserves the delivery turn
            self.observers_turn.get_or_insert(self.microtasks.len());
            self.queue_mutation_records();
        }
    }

    fn queue_mutation_records(&mut self) {
        let entries = if self.is_content_script {
            let Some(journal) = &self.content_journal else {
                return;
            };
            std::mem::take(&mut journal.borrow_mut().entries)
        } else {
            self.document.borrow_mut().take_mutations()
        };
        if entries.is_empty() {
            return;
        }
        self.note_slot_mutations(&entries);
        // a page may hold thousands of intersection and resize observers, which no mutation
        // concerns, so each entry is checked against the mutation observers alone
        let ids = self.observer_ids_where(|record| record.kind == ObserverKind::Mutation);
        if ids.is_empty() {
            return;
        }
        for entry in entries {
            let prior = std::cell::OnceCell::new();
            for &id in &ids {
                let Some(record) = self.observers.get_mut(&id) else {
                    continue;
                };
                if let Some(keep_old) = Self::interested(record, &entry) {
                    let value = self.mutation_record(&entry, keep_old, &prior);
                    self.observers.get_mut(&id).unwrap().queue.push(value);
                }
            }
        }
    }

    // calls each mutation observer with the records queued for it, in creation order
    pub(super) fn notify_mutation_observers(&mut self) -> Result<(), ScriptError> {
        self.queue_mutation_records();
        // observers that keep changing the page can go on for long before the next task
        self.relieve_memory();
        for id in self.observer_ids_where(ObserverRecord::pending) {
            let Some(record) = self.observers.get_mut(&id) else {
                continue;
            };
            record.removed.clear();
            if record.queue.is_empty() {
                continue;
            }
            let records = Self::new_array(std::mem::take(&mut record.queue));
            let callback = record.callback.clone();
            let observer = record.object.upgrade().map_or(Value::Null, Value::Object);
            self.invoke_observer(callback, records, observer)?;
        }
        self.fire_slot_changes()
    }

    fn invoke_observer(
        &mut self,
        callback: Value,
        entries: Value,
        observer: Value,
    ) -> Result<(), ScriptError> {
        let prev_gc = self.gc_safepoint_allowed;
        self.gc_safepoint_allowed = self.outermost();
        let outcome = self.call_function(callback, observer.clone(), vec![entries, observer]);
        self.gc_safepoint_allowed = prev_gc;
        match outcome {
            Ok(_) => Ok(()),
            Err(error) if self.interrupted => Err(error),
            Err(error) => {
                self.report_exception(error);
                Ok(())
            }
        }
    }

    // the resize and intersection steps of updating the rendering
    pub(super) fn run_layout_observers(&mut self) -> Result<(), ScriptError> {
        self.observers
            .retain(|_, record| record.held.is_some() || record.object.is_alive());
        self.run_resize_observers()?;
        let intersection = self.observer_ids_where(|record| {
            record.kind == ObserverKind::Intersection && !record.observations.is_empty()
        });
        if intersection.is_empty() {
            return Ok(());
        }
        let pending = self.with_pinned_measure(|runtime| {
            let looking: Vec<u32> = (intersection.into_iter())
                .filter(|&id| runtime.looks_again(id))
                .collect();
            let observed = (looking.iter()).flat_map(|id| &runtime.observers[id].observations);
            runtime.look_up_boxes(observed.map(Observation::node).collect());
            looking
                .into_iter()
                .map(|id| (id, runtime.intersection_entries(id)))
                .collect::<Vec<_>>()
        });
        // keep every prebuilt entry rooted while earlier observer callbacks and microtasks run
        let root_base = self.temp_roots.len();
        self.temp_roots.extend(
            pending
                .iter()
                .flat_map(|(_, entries)| entries.iter().cloned()),
        );
        let mut outcome = Ok(());
        for (id, entries) in pending {
            // a callback before this one may have disconnected it, which drops its entries
            if self
                .observers
                .get(&id)
                .is_some_and(|record| !record.observations.is_empty())
                && let Err(error) = self.notify_observer(id, entries)
            {
                outcome = Err(error);
                break;
            }
        }
        self.temp_roots.truncate(root_base);
        outcome
    }

    fn notify_observer(&mut self, id: u32, entries: Vec<Value>) -> Result<(), ScriptError> {
        if entries.is_empty() {
            return Ok(());
        }
        let record = &self.observers[&id];
        let callback = record.callback.clone();
        let observer = record.object.upgrade().map_or(Value::Null, Value::Object);
        self.invoke_observer(callback, Self::new_array(entries), observer)?;
        self.drain_microtasks()
    }

    // whether an observer may find something new: what it reports follows from the layout of the
    // page and those of the frames that hold what it observes, and sizes stay as they were where
    // something only moves
    fn looks_again(&mut self, id: u32) -> bool {
        let record = &self.observers[&id];
        let sizes = record.kind == ObserverKind::Resize;
        let mut owners = crate::hashing::HashSet::default();
        let framed: Vec<NodeId> = (record.observations.iter().map(Observation::node))
            .filter(|&node| {
                self.frame_of_node(node)
                    .is_some_and(|owner| owners.insert(owner))
            })
            .collect();
        let layout = |runtime: &Self| {
            let measured = runtime.measure()?;
            Some(match sizes {
                true => measured.sized,
                false => measured.placed,
            })
        };
        let mut layouts = vec![layout(self)];
        for node in framed {
            layouts.push(self.in_frame(node, |runtime| layout(runtime)).flatten());
        }
        let Some(record) = self.observers.get_mut(&id) else {
            return false;
        };
        let known = record.looked == layouts;
        record.looked = layouts;
        !known
    }

    fn observed_sizes(&mut self, node: NodeId) -> ResizeSizes {
        crate::host::between::pause();
        self.in_frame(node, |rt| rt.resize_sizes(node))
            .unwrap_or_else(|| self.resize_sizes(node))
            .unwrap_or_default()
    }

    fn gather_resizes(&mut self, id: u32, depth: usize) -> (usize, bool) {
        let mut shallowest = usize::MAX;
        let mut skipped = false;
        if !self.looks_again(id) {
            return (shallowest, skipped);
        }
        let mut observations =
            std::mem::take(&mut self.observers.get_mut(&id).unwrap().observations);
        for target in &mut observations {
            let Observation::Resize {
                node,
                observed,
                last,
                active,
            } = target
            else {
                continue;
            };
            *active = None;
            let sizes = self.observed_sizes(*node);
            if observed.size(&sizes) == *last {
                continue;
            }
            let document = self.document.borrow();
            let level = 1 + document
                .event_ancestors(*node)
                .filter(|&n| document.is_element(n))
                .count();
            if level <= depth {
                skipped = true;
                continue;
            }
            *active = Some(sizes);
            shallowest = shallowest.min(level);
        }
        let record = self.observers.get_mut(&id).unwrap();
        record.observations = observations;
        if skipped {
            record.looked.clear();
        }
        (shallowest, skipped)
    }

    fn run_resize_observers(&mut self) -> Result<(), ScriptError> {
        if self.resize_retry.is_some_and(|due| self.clock < due) {
            return Ok(());
        }
        self.resize_retry = None;
        let mut depth = 0;
        loop {
            let mut ids = self.observer_ids_where(|record| {
                record.kind == ObserverKind::Resize && !record.observations.is_empty()
            });
            if ids.is_empty() {
                return Ok(());
            }
            let mut shallowest = usize::MAX;
            let mut skipped = false;
            let whole = self.sizes_only.replace(true);
            let mut layout = self.with_pinned_measure(|rt| {
                ids.retain(|&id| {
                    let (level, deferred) = rt.gather_resizes(id, depth);
                    shallowest = shallowest.min(level);
                    skipped |= deferred;
                    level != usize::MAX
                });
                rt.measure_layout()
                    .as_ref()
                    .map(Rc::downgrade)
                    .unwrap_or_default()
            });
            self.sizes_only.set(whole);
            if ids.is_empty() {
                if skipped {
                    self.resize_retry = Some(self.clock.saturating_add(self.frame_interval));
                    let message = "ResizeObserver loop completed with undelivered notifications.";
                    let place = super::debugger::Place {
                        url: String::new(),
                        line: 0,
                        column: 0,
                    };
                    if !self.report_error_event(message.into(), Value::Null, place) {
                        self.report(message);
                    }
                }
                return Ok(());
            }
            for (index, &id) in ids.iter().enumerate() {
                let entries = self.resize_entries(id);
                self.notify_observer(id, entries)?;
                if index + 1 < ids.len() {
                    self.refresh_active_resizes(&mut layout, &ids[index + 1..]);
                }
            }
            depth = shallowest;
        }
    }

    // a synchronous geometry read in a callback can flush a newer layout before the next observer
    fn refresh_active_resizes(&mut self, layout: &mut Weak<LayoutDocument>, ids: &[u32]) {
        let next = self.measured.borrow().as_ref().and_then(|m| {
            (!std::ptr::eq(layout.as_ptr(), Rc::as_ptr(&m.layout)))
                .then(|| Rc::downgrade(&m.layout))
        });
        let Some(next) = next else {
            return;
        };
        *layout = next;
        let pinned = self.measure_pinned.replace(true);
        for id in ids {
            let Some(record) = self.observers.get_mut(id) else {
                continue;
            };
            let mut targets = std::mem::take(&mut record.observations);
            for target in &mut targets {
                if let Observation::Resize {
                    node,
                    active: Some(sizes),
                    ..
                } = target
                {
                    *sizes = self.observed_sizes(*node);
                }
            }
            self.observers.get_mut(id).unwrap().observations = targets;
        }
        self.measure_pinned.set(pinned);
    }

    fn resize_entries(&mut self, id: u32) -> Vec<Value> {
        let Some(record) = self.observers.get_mut(&id) else {
            return Vec::new();
        };
        let mut observations = std::mem::take(&mut record.observations);
        let mut entries = Vec::new();
        for target in &mut observations {
            let Observation::Resize {
                node,
                observed,
                last,
                active,
            } = target
            else {
                continue;
            };
            let Some(mut sizes) = active.take() else {
                continue;
            };
            let node = *node;
            if !self.stands_in_a_page(node) {
                sizes = ResizeSizes::default();
            }
            *last = observed.size(&sizes);
            let entry = plain_object([
                ("target".to_string(), self.node_value(node)),
                ("contentRect".to_string(), self.rect_object(sizes.rect)),
                (
                    "borderBoxSize".to_string(),
                    self.size_object(sizes.border.0, sizes.border.1),
                ),
                (
                    "contentBoxSize".to_string(),
                    self.size_object(sizes.content.0, sizes.content.1),
                ),
                (
                    "devicePixelContentBoxSize".to_string(),
                    self.size_object(sizes.physical.0, sizes.physical.1),
                ),
            ]);
            entries.push(self.observer_entry("ResizeObserverEntry", entry));
        }
        self.observers.get_mut(&id).unwrap().observations = observations;
        entries
    }

    // the viewport of the page less its scrollbars
    fn page_port(&self) -> Option<Rect> {
        let (port, _) = self.measure()?.layout.page_sizes();
        Some(Rect {
            x: 0.0,
            y: 0.0,
            width: port.width,
            height: port.height,
        })
    }

    // whether an element is clearly out of the viewport, without a look at what is around it
    fn far_away(&self, node: NodeId, margin: [(f32, bool); 4]) -> bool {
        let port = self.page_port();
        port.zip(self.bounding_box(node))
            .is_some_and(|(port, rect)| passes_by(rect, with_margin(port, margin)))
    }

    // where the root of an observer and an element are, and the part of the element that shows
    // in the root; none for an element that is not rendered or not in the root
    fn sight(
        &mut self,
        node: NodeId,
        root: Option<NodeId>,
        margin: [(f32, bool); 4],
    ) -> Option<(Rect, Rect, Option<Rect>)> {
        if !self.document.borrow().is_connected(node) {
            return None;
        }
        let page = self.document.borrow().root();
        let element_root = root.filter(|&root| root != page);
        let root_box = match element_root {
            Some(root) => {
                let geometry = *self.node_boxes(root).first()?;
                match geometry.clips {
                    [false, false] => geometry.client,
                    _ => padding_box(&geometry),
                }
            }
            None => self.page_port()?,
        };
        let target = self.bounding_box(node).or_else(|| self.empty_place(node))?;
        if self.displays_contents(node) {
            return None;
        }
        let holders: Vec<NodeId> = self.document.borrow().event_ancestors(node).collect();
        self.look_up_boxes(holders.clone());
        let mut seen = Some(target);
        let mut position = self
            .node_boxes(node)
            .first()
            .map_or(Position::Static, |geometry| geometry.position);
        let mut within = element_root.is_none();
        for holder in holders {
            let boxes = self.node_boxes(holder);
            let Some(geometry) = boxes.first() else {
                continue;
            };
            let places = match position {
                Position::Fixed => geometry.contains_fixed,
                Position::Absolute => geometry.contains_absolute,
                _ => true,
            };
            if element_root == Some(holder) {
                within = places;
                break;
            }
            if places {
                if !geometry.inline {
                    seen = seen.and_then(|seen| clipped(seen, geometry));
                }
                position = geometry.position;
            }
        }
        if !within {
            return None;
        }
        let root = with_margin(root_box, margin);
        let overlap = seen.and_then(|seen| intersect(seen, root));
        Some((root, target, overlap))
    }

    // where an inline element with nothing in it stands: it makes no box, but pages put one
    // after a list to learn when its end comes into view
    fn empty_place(&mut self, node: NodeId) -> Option<Rect> {
        let shown = |runtime: &mut Self, node: NodeId| {
            runtime.with_computed_styles(Some(node), |stylesheet, document, state| {
                let (style, _) = stylesheet.computed_style(document, node, state)?;
                (style.display != Display::None
                    && style.content_visibility == ContentVisibility::Visible)
                    .then_some(style.display)
            })
        };
        if shown(self, node)? != Display::Inline {
            return None;
        }
        let (before, holders) = {
            let document = self.document.borrow();
            let siblings = document
                .parent(node)
                .map(|parent| document.children(parent));
            let siblings = siblings.into_iter().flatten().copied();
            let mut before: Vec<_> = siblings.take_while(|&sibling| sibling != node).collect();
            before.reverse();
            let holders = document.event_ancestors(node);
            (
                before,
                holders
                    .take_while(|&holder| document.element(holder).is_some())
                    .collect::<Vec<_>>(),
            )
        };
        let mut start = None;
        for holder in holders {
            shown(self, holder)?;
            if let Some(rect) = self.bounding_box(holder) {
                start = Some((rect.x, rect.y));
                break;
            }
        }
        let (x, top) = start?;
        let y = before
            .into_iter()
            .find_map(|sibling| self.bounding_box(sibling))
            .map_or(top, |rect| rect.y + rect.height);
        Some(Rect {
            x,
            y,
            width: 0.0,
            height: 0.0,
        })
    }

    fn intersection_entries(&mut self, id: u32) -> Vec<Value> {
        let config = self.observers[&id].intersection.clone();
        let nodes = self.observers[&id]
            .observations
            .iter()
            .map(|observation| {
                let unseen = matches!(
                    observation,
                    Observation::Intersection {
                        previous_index: 0,
                        previous_intersecting: false,
                        ..
                    }
                );
                (observation.node(), unseen && config.root.is_none())
            })
            .collect::<Vec<_>>();
        let mut entries = Vec::new();
        for (index, (node, unseen)) in nodes.into_iter().enumerate() {
            crate::host::between::pause();
            // most of them stay out of sight, which there is nothing to say about
            let look = |runtime: &mut Self| {
                let sight = |runtime: &mut Self| runtime.sight(node, config.root, config.margin);
                if unseen && runtime.far_away(node, config.margin) {
                    if cfg!(feature = "recheck") {
                        let seen = sight(runtime).and_then(|(.., overlap)| overlap);
                        assert!(seen.is_none(), "{node:?} is in sight and was passed over");
                    }
                    return None;
                }
                Some(sight(runtime))
            };
            let Some(sight) = self.in_frame(node, look).unwrap_or_else(|| look(self)) else {
                continue;
            };
            let (root, target, overlap) = sight.unwrap_or_default();
            let area = target.width * target.height;
            let ratio = match overlap {
                Some(overlap) if area > 0.0 => f64::from(overlap.width * overlap.height / area),
                Some(_) => 1.0,
                None => 0.0,
            };
            let reached = config
                .thresholds
                .iter()
                .take_while(|&&threshold| threshold <= ratio);
            let threshold_index = overlap.map_or(0, |_| reached.count()) as i64;
            let intersecting = threshold_index > 0;
            let Some(Observation::Intersection {
                previous_index,
                previous_intersecting,
                ..
            }) = self
                .observers
                .get_mut(&id)
                .and_then(|record| record.observations.get_mut(index))
            else {
                continue;
            };
            if threshold_index == *previous_index && intersecting == *previous_intersecting {
                continue;
            }
            *previous_index = threshold_index;
            *previous_intersecting = intersecting;
            let entry = plain_object([
                ("time".to_string(), Value::Number(self.clock as f64)),
                ("rootBounds".to_string(), self.rect_object(root)),
                ("boundingClientRect".to_string(), self.rect_object(target)),
                (
                    "intersectionRect".to_string(),
                    self.rect_object(overlap.unwrap_or_default()),
                ),
                ("isIntersecting".to_string(), Value::Bool(intersecting)),
                ("intersectionRatio".to_string(), Value::Number(ratio)),
                ("target".to_string(), self.node_value(node)),
            ]);
            entries.push(self.observer_entry("IntersectionObserverEntry", entry));
        }
        entries
    }
}

#[cfg(test)]
#[test]
fn old_values_are_independent_of_other_observers_record_options() {
    let doc = Rc::new(RefCell::new(
        Document::parse("<main title=a>text</main>").unwrap(),
    ));
    let mut runtime = ScriptRuntime::new(doc);
    runtime.execute(r#"
    const root=document.querySelector("main");
    const a=Array.from({length:3},()=>new MutationObserver(()=>{}));
    a.forEach((m,i)=>m.observe(root,{subtree:true,attributes:true,characterData:true,characterDataOldValue:i!==1,attributeOldValue:i!==1}));
    root.firstChild.data="after";root.title="b";
    root.firstChild.data="end";root.title="c";
    const records=a.map(m=>m.takeRecords());
    console.log(records[0][0]===records[2][0]);
    for(const list of records)console.log(list.map(r=>String(r.oldValue)).join(","));
 "#).unwrap();
    assert_eq!(
        runtime.logs(),
        [
            "false",
            "text,a,after,b",
            "null,null,null,null",
            "text,a,after,b"
        ]
    );
}

#[test]
fn taking_records_keeps_the_delivery_turn_before_later_promises() {
    let doc = Rc::new(RefCell::new(
        Document::parse("<main><b>x</b></main>").unwrap(),
    ));
    let mut runtime = ScriptRuntime::new(doc);
    runtime
        .execute(
            r#"
    const root=document.querySelector("main"),child=root.firstChild;
    const a=new MutationObserver(()=>console.log('unexpected'));
    a.observe(root,{childList:true,subtree:true,characterData:true});
    child.remove();console.log(a.takeRecords().length);
    Promise.resolve().then(()=>{child.firstChild.data='after';console.log(a.takeRecords().length)});
 "#,
        )
        .unwrap();
    assert_eq!(runtime.logs(), ["1", "0"]);
}

#[test]
fn overlapping_mutation_targets_keep_old_values_once_per_observer() {
    let document = Rc::new(RefCell::new(
        Document::parse("<main><b title='a'>first</b></main>").unwrap(),
    ));
    let mut runtime = ScriptRuntime::new(document);
    runtime
        .execute(
            r#"
    const root=document.querySelector("main"),child=root.firstChild,text=child.firstChild;
    const records=obs=>obs.takeRecords().map(r=>r.type+":"+r.oldValue).join();
    const a=new MutationObserver(()=>{}), b=new MutationObserver(()=>{});
    a.observe(root,{subtree:true,attributes:true,characterData:true});
    a.observe(child,{subtree:true,attributeOldValue:true,characterDataOldValue:true});
    b.observe(child,{attributes:true});
    b.observe(root,{subtree:true,attributeOldValue:true,attributeFilter:["class"]});
    text.appendData("!");
    child.title="b";
    child.className="first";
    child.className="second";
    console.log(records(a));
    console.log(records(b));
 "#,
        )
        .unwrap();
    assert_eq!(
        runtime.logs(),
        [
            "characterData:first,attributes:a,attributes:null,attributes:first",
            "attributes:null,attributes:null,attributes:first"
        ]
    );
}

#[test]
fn a_removed_subtree_stays_observed_until_the_delivery_turn() {
    let doc = Rc::new(RefCell::new(
        Document::parse("<main><b><i>x</i></b></main>").unwrap(),
    ));
    let mut runtime = ScriptRuntime::new(doc);
    runtime.execute(r#"
    const root=document.querySelector("main"),b=root.firstChild,i=b.firstChild,t=i.firstChild;
    const a=new MutationObserver(()=>console.log("unexpected")),second=new MutationObserver(r=>console.log(r.length+":"+r[0].oldValue));
    a.observe(root,{subtree:true,childList:true,characterDataOldValue:true});
    second.observe(root,{subtree:true,characterDataOldValue:true});
    b.remove();
    console.log(a.takeRecords().length);
    i.remove();
    t.data="y";
    console.log(a.takeRecords().map(r=>r.type+":"+r.oldValue).join());
 "#).unwrap();
    runtime
        .execute("t.data='z';console.log(a.takeRecords().length,second.takeRecords().length)")
        .unwrap();
    assert_eq!(
        runtime.logs(),
        ["1", "childList:null,characterData:x", "1:x", "0 0"]
    );
}

#[test]
fn renewing_one_registration_clears_only_its_removed_subtrees() {
    let doc = Rc::new(RefCell::new(
        Document::parse("<main><b>x</b></main><aside></aside>").unwrap(),
    ));
    let mut runtime = ScriptRuntime::new(doc);
    runtime.execute(r#"
    const first=document.querySelector("main"),second=document.querySelector("aside"),child=first.firstChild;
    const a=new MutationObserver(()=>{});
    a.observe(first,{subtree:true,characterDataOldValue:true});
    a.observe(second,{subtree:true,characterData:true});
    second.append(child);
    child.remove();
    a.observe(first,{attributes:true});
    child.firstChild.data="after";
    const list=a.takeRecords();
    console.log(list.length+":"+list[0].oldValue);
 "#).unwrap();
    assert_eq!(runtime.logs(), ["1:null"]);
}

#[test]
fn replacing_children_orders_fragment_and_parent_records() {
    let document = Rc::new(RefCell::new(
        Document::parse("<main><b>first</b><i>second</i></main>").unwrap(),
    ));
    let mut runtime = ScriptRuntime::new(document);
    runtime.execute(r#"
    const root=document.querySelector("main"), first=root.firstChild.firstChild;
    const frag=document.createDocumentFragment();
    frag.append(document.createElement('a'),document.createElement('u'));
    const o=new MutationObserver(()=>{});
    for(const node of [root,frag])o.observe(node,{childList:true,subtree:true,characterDataOldValue:true});
    const names=nodes=>Array.from(nodes,n=>n.nodeName).join(',');
    const read=()=>console.log(o.takeRecords().map(r=>[r.target.nodeName,names(r.removedNodes),names(r.addedNodes),r.previousSibling,r.nextSibling,r.oldValue].join('/')).join('|'));
    root.replaceChildren(frag);
    first.data='changed';
    read();
    root.innerHTML="<sup>x</sup><b>y</b>";
    read();
    root.textContent="new";
    read();
    root.replaceChildren(root.firstChild);
    read();
    root.replaceChildren();root.replaceChildren();read();
 "#).unwrap();
    assert_eq!(
        runtime.logs(),
        [
            "#document-fragment/A,U////|MAIN/B,I/A,U///|#text/////first",
            "MAIN/A,U/SUP,B///",
            "MAIN/SUP,B/#text///",
            "MAIN/#text/#text///",
            "MAIN/#text////",
        ]
    );
}

#[test]
fn text_journals_use_the_current_options_across_isolated_worlds() {
    let doc = Rc::new(RefCell::new(Document::parse("<main>first</main>").unwrap()));
    let mut page = ScriptRuntime::new(doc.clone());
    let mut isolated = ScriptRuntime::new(doc.clone());
    isolated.is_content_script = true;
    for runtime in [&mut page, &mut isolated] {
        runtime
            .execute(
                "const root=document.querySelector('main'),t=root.firstChild;
        const a=new MutationObserver(()=>{});
        a.observe(root,{childList:true,subtree:true});",
            )
            .unwrap();
    }
    let main = doc
        .borrow()
        .descendants(doc.borrow().root())
        .find(|&id| doc.borrow().is_text(id))
        .unwrap();
    doc.borrow_mut().append_character_data(main, "!");
    assert!(!page.has_mutations() && !isolated.has_mutations());
    isolated
        .execute("a.observe(root,{characterDataOldValue:true,subtree:true})")
        .unwrap();
    doc.borrow_mut().append_character_data(main, "?");
    assert!(!page.has_mutations() && isolated.has_mutations());
    isolated
        .execute("console.log(a.takeRecords()[0].oldValue);a.disconnect()")
        .unwrap();
    assert_eq!(isolated.logs(), ["first!"]);
    page.execute("a.observe(root,{characterData:true,subtree:true})")
        .unwrap();
    doc.borrow_mut().append_character_data(main, ".");
    let entries = doc.borrow_mut().take_mutations();
    assert!(
        matches!(&entries[..],[MutationEntry{mutation:Mutation::CharacterData{old},..}] if old.is_empty())
    );
    assert!(!isolated.has_mutations());
}

#[test]
fn mutation_observers_drain_independently_across_content_scripts_and_page() {
    let document = Rc::new(RefCell::new(Document::parse("<main></main>").unwrap()));
    let mut page = ScriptRuntime::new(document.clone());
    let mut first = ScriptRuntime::new(document.clone());
    let mut second = ScriptRuntime::new(document);
    first.is_content_script = true;
    second.is_content_script = true;
    for runtime in [&mut page, &mut first, &mut second] {
        runtime
            .execute(
                "const target = document.querySelector('main');
                 const observer = new MutationObserver(records =>
                     console.log(records.map(r => r.attributeName).join(',')));
                 observer.observe(target, {attributes:true});",
            )
            .unwrap();
    }
    first.execute("target.setAttribute('title', 'a')").unwrap();
    assert_eq!(first.logs(), ["title"]);
    assert!(page.has_mutations() && second.has_mutations());
    page.execute("console.log(observer.takeRecords().length); observer.disconnect()")
        .unwrap();
    assert_eq!(page.logs(), ["1"]);
    first.execute("observer.disconnect()").unwrap();
    page.execute("target.setAttribute('title', 'a'); target.setAttribute('id', 'b')")
        .unwrap();
    assert!(!first.has_mutations() && !page.has_mutations());
    second.drain_microtasks().unwrap();
    assert_eq!(second.logs(), ["title,title,id"]);
    assert!(!second.has_mutations());
}
