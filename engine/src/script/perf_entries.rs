// the performance timeline: marks and measures, what the page loaded, its first paints and its
// navigation, each kept as the one object every list of entries hands out

use super::geometry::WindowMethod;
use super::object::{JsObject, ObjectClass, ObjectHandle, new_object};
use super::operations::is_primitive;
use super::realm::{Builder, Native};
use super::*;
use std::cell::Cell;
use std::sync::Mutex;
use std::time::Instant;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum EntryInterface {
    Entry,
    Mark,
    Measure,
    Resource,
    Navigation,
    Paint,
}

pub(super) const INTERFACES: [(EntryInterface, &str); 6] = [
    (EntryInterface::Entry, "PerformanceEntry"),
    (EntryInterface::Mark, "PerformanceMark"),
    (EntryInterface::Measure, "PerformanceMeasure"),
    (EntryInterface::Resource, "PerformanceResourceTiming"),
    (EntryInterface::Navigation, "PerformanceNavigationTiming"),
    (EntryInterface::Paint, "PerformancePaintTiming"),
];

const ENTRY_FIELDS: &[&str] = &["name", "entryType", "startTime", "duration", "navigationId"];

const RESOURCE_FIELDS: &[&str] = &[
    "initiatorType",
    "deliveryType",
    "nextHopProtocol",
    "renderBlockingStatus",
    "contentType",
    "contentEncoding",
    "workerStart",
    "redirectStart",
    "redirectEnd",
    "fetchStart",
    "domainLookupStart",
    "domainLookupEnd",
    "connectStart",
    "secureConnectionStart",
    "connectEnd",
    "requestStart",
    "responseStart",
    "firstInterimResponseStart",
    "finalResponseHeadersStart",
    "responseEnd",
    "transferSize",
    "encodedBodySize",
    "decodedBodySize",
    "responseStatus",
    "serverTiming",
];

const NAVIGATION_FIELDS: &[&str] = &[
    "unloadEventStart",
    "unloadEventEnd",
    "domInteractive",
    "domContentLoadedEventStart",
    "domContentLoadedEventEnd",
    "domComplete",
    "loadEventStart",
    "loadEventEnd",
    "type",
    "redirectCount",
    "activationStart",
];

const PAINT_FIELDS: &[&str] = &["paintTime", "presentationTime"];

// browsers count 300 bytes for the headers of any response
const HEADER_BYTES: f64 = 300.0;

const RESOURCE_BUFFER: usize = 250;

impl EntryInterface {
    fn of(kind: &str) -> Self {
        match kind {
            "mark" => Self::Mark,
            "measure" => Self::Measure,
            "resource" => Self::Resource,
            "navigation" => Self::Navigation,
            "paint" => Self::Paint,
            _ => Self::Entry,
        }
    }

    fn parent(self) -> Option<Self> {
        match self {
            Self::Entry => None,
            Self::Navigation => Some(Self::Resource),
            _ => Some(Self::Entry),
        }
    }

    fn covers(self, kind: &str) -> bool {
        let mut own = Some(Self::of(kind));
        while let Some(interface) = own {
            if interface == self {
                return true;
            }
            own = interface.parent();
        }
        false
    }

    fn fields(self) -> &'static [&'static str] {
        match self {
            Self::Entry => ENTRY_FIELDS,
            Self::Mark | Self::Measure => &["detail"],
            Self::Resource => RESOURCE_FIELDS,
            Self::Navigation => NAVIGATION_FIELDS,
            Self::Paint => PAINT_FIELDS,
        }
    }

    fn writes_json(self) -> bool {
        !matches!(self, Self::Mark | Self::Measure)
    }
}

// one request a page made, noted where it was made and turned into an entry later
#[derive(Clone, Debug)]
pub(crate) struct Load {
    pub(crate) url: String,
    pub(crate) initiator: &'static str,
    pub(crate) blocking: bool,
    pub(crate) started: Instant,
    // when the answer began, and when all of it was there
    pub(crate) answered: Instant,
    pub(crate) ended: Instant,
    // zero when no answer came
    pub(crate) status: u16,
    pub(crate) mime_type: String,
    pub(crate) size: usize,
    // whether the page may read the answer, and whether it may learn how it came
    pub(crate) readable: bool,
    pub(crate) timed: bool,
}

impl Load {
    // a load that ends now, with nothing known of its answer
    pub(crate) fn begun(started: Instant, url: String, initiator: &'static str) -> Self {
        let now = Instant::now();
        Self {
            url,
            initiator,
            blocking: false,
            started,
            answered: now,
            ended: now,
            status: 0,
            mime_type: String::new(),
            size: 0,
            readable: false,
            timed: false,
        }
    }
}

pub(super) fn initiator_of(kind: &str) -> &'static str {
    match kind {
        "XHR" => "xmlhttprequest",
        "Image" => "img",
        _ => "fetch",
    }
}

// whether an answer's Timing-Allow-Origin lets the page learn how it came
pub(super) fn timing_allowed(header: Option<&str>, page: Option<&str>) -> bool {
    header.is_some_and(|header| {
        header
            .split(',')
            .map(str::trim)
            .any(|origin| origin == "*" || Some(origin) == page)
    })
}

// shared by a page's runtime and the browser, which both load for the page
#[derive(Clone, Debug, Default)]
pub(crate) struct LoadLog(Arc<Mutex<Vec<Load>>>);

impl LoadLog {
    pub(crate) fn note(&self, load: Load) {
        if load.url.starts_with("http") {
            self.0.lock().unwrap().push(load);
        }
    }

    fn take(&self) -> Vec<Load> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.lock().unwrap().is_empty()
    }
}

pub(super) struct EntryData {
    name: String,
    kind: &'static str,
    start: f64,
    duration: f64,
    detail: Value,
    // with the time its answer began
    load: Option<(Load, f64)>,
}

impl EntryData {
    pub(super) fn trace(&self, tracer: &mut super::heap::Tracer) {
        tracer.trace_value(&self.detail);
    }
}

#[derive(Clone)]
pub(super) struct PerformanceEntry {
    data: Rc<EntryData>,
    object: ObjectHandle,
}

impl PerformanceEntry {
    pub(super) fn name(&self) -> &str {
        &self.data.name
    }

    pub(super) fn kind(&self) -> &'static str {
        self.data.kind
    }

    pub(super) fn value(&self) -> Value {
        Value::Object(self.object.clone())
    }

    pub(super) fn trace(&self, tracer: &mut super::heap::Tracer) {
        tracer.mark_object(self.object.clone());
    }
}

pub(super) struct Timeline {
    entries: Vec<PerformanceEntry>,
    navigation: Option<PerformanceEntry>,
    // resources that came once the buffer was full, until the page has heard of it
    overflow: Vec<PerformanceEntry>,
    limit: usize,
    first_paint: Cell<Option<f64>>,
    first_content: Cell<Option<f64>>,
    paints_listed: u8,
}

impl Default for Timeline {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            navigation: None,
            overflow: Vec::new(),
            limit: RESOURCE_BUFFER,
            first_paint: Cell::new(None),
            first_content: Cell::new(None),
            paints_listed: 0,
        }
    }
}

impl Timeline {
    pub(super) fn trace(&self, tracer: &mut super::heap::Tracer) {
        for entry in self
            .entries
            .iter()
            .chain(&self.navigation)
            .chain(&self.overflow)
        {
            entry.trace(tracer);
        }
    }

    fn has_room(&self) -> bool {
        let held = self.entries.iter().filter(|e| e.kind() == "resource");
        held.count() < self.limit
    }
}

pub(super) fn create(
    build: &Builder,
    object_prototype: &ObjectHandle,
    globals: &mut Vec<(&'static str, Value)>,
) -> Vec<ObjectHandle> {
    let mut prototypes: Vec<ObjectHandle> = Vec::new();
    for (interface, name) in INTERFACES {
        let parent = interface
            .parent()
            .map_or(object_prototype, |parent| &prototypes[parent as usize])
            .clone();
        let prototype = new_object(JsObject::with_prototype(
            Some(parent),
            ObjectClass::Ordinary,
        ));
        for field in interface.fields() {
            build.getter(&prototype, field, Native::PerfField(interface, field), None);
        }
        if interface.writes_json() {
            build.method(&prototype, "toJSON", Native::PerfJson(interface), 0);
        }
        let (native, length) = match interface {
            EntryInterface::Mark => (Native::PerfMark, 1),
            _ => (Native::IllegalConstructor, 0),
        };
        let constructor = build.constructor(native, name, length, &prototype);
        build.value(
            &prototype,
            symbol_key!(toStringTag),
            Value::String(name.into()),
        );
        globals.push((name, Value::Object(constructor)));
        prototypes.push(prototype);
    }
    prototypes
}

fn sorted(mut entries: Vec<PerformanceEntry>) -> Vec<PerformanceEntry> {
    entries.sort_by(|a, b| a.data.start.total_cmp(&b.data.start));
    entries
}

pub(super) fn entry_values(
    entries: &[PerformanceEntry],
    filter: impl Fn(&PerformanceEntry) -> bool,
) -> Value {
    let picked = entries.iter().filter(|entry| filter(entry)).cloned();
    let picked = sorted(picked.collect());
    ScriptRuntime::new_array(picked.iter().map(PerformanceEntry::value).collect())
}

fn is_timing_name(name: &str) -> bool {
    matches!(
        name,
        "navigationStart"
            | "unloadEventStart"
            | "unloadEventEnd"
            | "redirectStart"
            | "redirectEnd"
            | "fetchStart"
            | "domainLookupStart"
            | "domainLookupEnd"
            | "connectStart"
            | "connectEnd"
            | "secureConnectionStart"
            | "requestStart"
            | "responseStart"
            | "responseEnd"
            | "domLoading"
            | "domInteractive"
            | "domContentLoadedEventStart"
            | "domContentLoadedEventEnd"
            | "domComplete"
            | "loadEventStart"
            | "loadEventEnd"
    )
}

const ON_MARK: &str = "Failed to execute 'mark' on 'Performance': ";
const ON_MEASURE: &str = "Failed to execute 'measure' on 'Performance': ";

impl ScriptRuntime {
    fn new_entry(&self, data: EntryData) -> PerformanceEntry {
        let interface = EntryInterface::of(data.kind);
        let prototype = self.intrinsics.perf_observers.entries[interface as usize].clone();
        Self::entry_with(data, prototype)
    }

    fn entry_with(data: EntryData, prototype: ObjectHandle) -> PerformanceEntry {
        let data = Rc::new(data);
        PerformanceEntry {
            object: new_object(JsObject::with_prototype(
                Some(prototype),
                ObjectClass::PerfEntry(data.clone()),
            )),
            data,
        }
    }

    // a document has one navigation entry from its start, its times filled in as loading goes
    pub(super) fn navigation_entry(&mut self) -> Option<PerformanceEntry> {
        if self.worker_sender.is_some() {
            return None;
        }
        if self.timeline.navigation.is_none() {
            let name = self.location.borrow().to_string();
            self.timeline.navigation = Some(self.new_entry(EntryData {
                name,
                kind: "navigation",
                start: 0.0,
                duration: 0.0,
                detail: Value::Null,
                load: None,
            }));
        }
        self.timeline.navigation.clone()
    }

    pub(super) fn performance_entry_list(&mut self) -> Vec<PerformanceEntry> {
        self.gather_entries();
        self.navigation_entry()
            .into_iter()
            .chain(self.timeline.entries.iter().cloned())
            .collect()
    }

    fn list_entry(&mut self, entry: PerformanceEntry) {
        let fits = self.timeline.overflow.is_empty() && self.timeline.has_room();
        if fits || entry.kind() != "resource" {
            self.timeline.entries.push(entry.clone());
        } else {
            if self.timeline.overflow.is_empty() {
                self.schedule_native_task(Native::PerfBufferFull);
            }
            self.timeline.overflow.push(entry.clone());
        }
        self.notify_perf_observers(&entry);
    }

    // what was loaded and painted since the last look
    pub(super) fn gather_entries(&mut self) {
        let loads = self
            .resources
            .as_ref()
            .map(|resources| resources.loads().take())
            .unwrap_or_default();
        if !loads.is_empty() {
            let (now, looked) = (self.page_time.now(), Instant::now());
            let at = |instant: Instant| {
                let gone = looked.saturating_duration_since(instant);
                (now - gone.as_micros() as f64 / 1000.0).max(0.0)
            };
            for load in loads {
                let (start, answered) = (at(load.started), at(load.answered));
                let entry = self.new_entry(EntryData {
                    name: load.url.clone(),
                    kind: "resource",
                    start,
                    duration: at(load.ended) - start,
                    detail: Value::Null,
                    load: Some((load, answered)),
                });
                self.list_entry(entry);
            }
        }
        let paints = [
            ("first-paint", self.timeline.first_paint.get()),
            ("first-contentful-paint", self.timeline.first_content.get()),
        ];
        for (index, (name, time)) in paints.into_iter().enumerate() {
            let listed = 1 << index;
            if let Some(start) = time
                && self.timeline.paints_listed & listed == 0
            {
                self.timeline.paints_listed |= listed;
                let entry = self.new_entry(EntryData {
                    name: name.to_string(),
                    kind: "paint",
                    start,
                    duration: 0.0,
                    detail: Value::Null,
                    load: None,
                });
                self.list_entry(entry);
            }
        }
    }

    pub(super) fn note_load(&self, load: Load) {
        if let Some(resources) = &self.resources {
            resources.loads().note(load);
        }
    }

    pub(crate) fn awaits_content(&self) -> bool {
        self.timeline.first_content.get().is_none()
    }

    // a frame showed something of the page, with or without content of its own
    pub(crate) fn note_paint(&self, content: bool) {
        let now = self.page_time.now();
        if self.timeline.first_paint.get().is_none() {
            self.timeline.first_paint.set(Some(now));
        }
        if content && self.awaits_content() {
            self.timeline.first_content.set(Some(now));
        }
    }

    // the page hears that no more resources fit, and what fits after that is kept
    pub(super) fn resource_buffer_full(&mut self) -> Result<Value, ScriptError> {
        if !self.timeline.has_room() {
            let performance = self.performance.clone();
            if let Some(target) = self.listener_target(&performance) {
                self.fire(
                    target,
                    "resourcetimingbufferfull",
                    HostEventFields::default(),
                )?;
            }
        }
        for entry in std::mem::take(&mut self.timeline.overflow) {
            if self.timeline.has_room() {
                self.timeline.entries.push(entry);
            }
        }
        Ok(Value::Undefined)
    }

    fn entry_of(
        &mut self,
        this: &Value,
        interface: EntryInterface,
    ) -> Result<Rc<EntryData>, ScriptError> {
        if let Value::Object(object) = this
            && let ObjectClass::PerfEntry(data) = &object.borrow().class
            && interface.covers(data.kind)
        {
            return Ok(data.clone());
        }
        Err(self.type_error("Illegal invocation"))
    }

    pub(super) fn entry_field(
        &mut self,
        this: &Value,
        interface: EntryInterface,
        field: &str,
    ) -> Result<Value, ScriptError> {
        let data = self.entry_of(this, interface)?;
        Ok(self.read_entry(&data, field))
    }

    pub(super) fn entry_json(
        &mut self,
        this: &Value,
        interface: EntryInterface,
    ) -> Result<Value, ScriptError> {
        let data = self.entry_of(this, interface)?;
        let mut chain = vec![interface];
        while let Some(parent) = chain[chain.len() - 1].parent() {
            chain.push(parent);
        }
        let fields = chain.iter().rev().flat_map(|part| part.fields());
        Ok(plain_object(fields.map(|field| {
            (field.to_string(), self.read_entry(&data, field))
        })))
    }

    fn read_entry(&self, data: &EntryData, field: &str) -> Value {
        let navigation = data.kind == "navigation";
        match field {
            "name" => return Value::String(data.name.clone().into()),
            "entryType" => return Value::String(data.kind.into()),
            "startTime" | "paintTime" | "presentationTime" => return Value::Number(data.start),
            "duration" if navigation => return Value::Number(self.load_times.load_end),
            "duration" => return Value::Number(data.duration),
            "navigationId" => return Value::Number(1.0),
            "detail" => return data.detail.clone(),
            "serverTiming" => return Self::frozen_array(Vec::new()),
            _ => {}
        }
        if navigation {
            return self.read_navigation(field);
        }
        let Some((load, answered)) = &data.load else {
            return Value::Undefined;
        };
        let end = data.start + data.duration;
        let when = |allowed: bool, number: f64| Value::Number(if allowed { number } else { 0.0 });
        let size = load.size as f64;
        match field {
            "initiatorType" => Value::String(load.initiator.into()),
            "renderBlockingStatus" => Value::String(blocking_word(load.blocking).into()),
            "contentType" if load.readable => {
                let bare = load.mime_type.split(';').next().unwrap_or_default();
                Value::String(bare.trim().to_ascii_lowercase().into())
            }
            "deliveryType" | "nextHopProtocol" | "contentType" | "contentEncoding" => {
                Value::String("".into())
            }
            "fetchStart" => Value::Number(data.start),
            "responseEnd" => Value::Number(end),
            // nothing between asking and the whole answer is measured
            "domainLookupStart" | "domainLookupEnd" | "connectStart" | "connectEnd"
            | "requestStart" => when(load.timed, data.start),
            "responseStart" | "finalResponseHeadersStart" => {
                when(load.timed && load.status != 0, *answered)
            }
            "transferSize" => when(load.timed && load.status != 0, size + HEADER_BYTES),
            "encodedBodySize" | "decodedBodySize" => when(load.readable || load.timed, size),
            "responseStatus" => when(load.readable, f64::from(load.status)),
            _ => Value::Number(0.0),
        }
    }

    // the network part is not measured, so it reads as the instant the page timing reports
    fn read_navigation(&self, field: &str) -> Value {
        let size = self.arrival.size as f64;
        Value::Number(match field {
            "initiatorType" => return Value::String("navigation".into()),
            "renderBlockingStatus" => return Value::String(blocking_word(false).into()),
            "contentType" => return Value::String("text/html".into()),
            "type" => return Value::String(self.arrival.kind.to_string().into()),
            "deliveryType" | "nextHopProtocol" | "contentEncoding" => {
                return Value::String("".into());
            }
            "responseStart" | "finalResponseHeadersStart" => 1.0,
            "responseEnd" => 2.0,
            "redirectCount" => self.arrival.redirects as f64,
            "transferSize" => size + HEADER_BYTES,
            "encodedBodySize" | "decodedBodySize" => size,
            "responseStatus" => f64::from(self.arrival.status),
            _ => self
                .load_times
                .named()
                .find(|(name, _)| *name == field)
                .map_or(0.0, |(_, ms)| ms),
        })
    }

    fn named_error(&mut self, name: &str, message: String) -> ScriptError {
        self.throw_value(dom_exception(name, &message))
    }

    fn finite_time(&mut self, value: Value, on: &str, member: &str) -> Result<f64, ScriptError> {
        let number = self.coerce_number(value)?;
        if number.is_finite() {
            return Ok(number);
        }
        Err(self.type_error(format!(
            "{on}Failed to read {member}: The provided double value is non-finite."
        )))
    }

    fn copied_detail(&mut self, options: &Value) -> Result<Option<Value>, ScriptError> {
        match self.get_property(options, "detail")? {
            Value::Undefined => Ok(None),
            value => self
                .clone_payload(&value)
                .and_then(CloneValue::into_value)
                .map(Some),
        }
    }

    fn mark_data(&mut self, arguments: &[Value], on: &str) -> Result<EntryData, ScriptError> {
        let Some(name) = arguments.first() else {
            return Err(self.type_error(format!("{on}1 argument required, but only 0 present.")));
        };
        let name = self.coerce_string(name.clone())?;
        let options = arguments.get(1).map_or(Value::Undefined, Value::resolve);
        let (mut start, mut detail) = (self.page_time.now(), Value::Null);
        if !matches!(options, Value::Undefined | Value::Null) {
            if is_primitive(&options) {
                return Err(self.type_error(format!(
                    "{on}The provided value is not of type 'PerformanceMarkOptions'."
                )));
            }
            detail = self.copied_detail(&options)?.unwrap_or(Value::Null);
            match self.get_property(&options, "startTime")? {
                Value::Undefined => {}
                time => {
                    let member = "the 'startTime' property from 'PerformanceMarkOptions'";
                    start = self.finite_time(time, on, member)?;
                }
            }
        }
        if self.worker_sender.is_none() && is_timing_name(&name) {
            return Err(self.named_error(
                "SyntaxError",
                format!(
                    "{on}'{name}' is part of the PerformanceTiming interface, and cannot be used \
                     as a mark name."
                ),
            ));
        }
        if start < 0.0 {
            return Err(self.type_error(format!("{on}'{name}' cannot have a negative start time.")));
        }
        Ok(EntryData {
            name,
            kind: "mark",
            start,
            duration: 0.0,
            detail,
            load: None,
        })
    }

    pub(super) fn construct_performance_mark(
        &mut self,
        arguments: &[Value],
        new_target: &Value,
    ) -> Result<Value, ScriptError> {
        let data = self.mark_data(arguments, "Failed to construct 'PerformanceMark': ")?;
        let entry = match new_target {
            Value::Object(_) => {
                Self::entry_with(data, self.prototype_from_constructor(new_target)?)
            }
            _ => self.new_entry(data),
        };
        Ok(entry.value())
    }

    // the time a mark of this name was made, or the loading milestone it names
    fn time_of_mark(&mut self, name: &str) -> Result<f64, ScriptError> {
        if self.worker_sender.is_none() && is_timing_name(name) {
            let reached = match name {
                "unloadEventStart" | "unloadEventEnd" | "redirectStart" | "redirectEnd" => None,
                "responseStart" => Some(1.0),
                "responseEnd" | "domLoading" => Some(2.0),
                _ => match self.load_times.named().find(|(known, _)| *known == name) {
                    Some((_, ms)) => (ms > 0.0).then_some(ms),
                    None => Some(0.0),
                },
            };
            return reached.ok_or_else(|| {
                self.named_error(
                    "InvalidAccessError",
                    format!(
                        "{ON_MEASURE}'{name}' is empty: either the event hasn't happened yet, or \
                         it would provide cross-origin timing information."
                    ),
                )
            });
        }
        let marks = self.timeline.entries.iter().rev();
        match marks
            .filter(|entry| entry.kind() == "mark")
            .find(|entry| entry.name() == name)
        {
            Some(entry) => Ok(entry.data.start),
            None => Err(self.named_error(
                "SyntaxError",
                format!("{ON_MEASURE}The mark '{name}' does not exist."),
            )),
        }
    }

    // an option is a time or the name of a mark
    fn option_time(
        &mut self,
        option: &Value,
        member: &str,
        measure: &str,
    ) -> Result<Option<f64>, ScriptError> {
        match option.resolve() {
            Value::Undefined => Ok(None),
            Value::Number(_) => {
                let member = format!("the '{member}' property from 'PerformanceMeasureOptions'");
                let time = self.finite_time(option.resolve(), ON_MEASURE, &member)?;
                if time < 0.0 {
                    return Err(self.type_error(format!(
                        "{ON_MEASURE}'{measure}' cannot have a negative time stamp."
                    )));
                }
                Ok(Some(time))
            }
            other => {
                let name = self.coerce_string(other)?;
                self.time_of_mark(&name).map(Some)
            }
        }
    }

    // a measure takes a start mark and an end mark, or one options object
    fn measure_data(&mut self, arguments: &[Value]) -> Result<EntryData, ScriptError> {
        let now = self.page_time.now();
        let Some(name) = arguments.first() else {
            return Err(self.type_error(format!(
                "{ON_MEASURE}1 argument required, but only 0 present."
            )));
        };
        let name = self.coerce_string(name.clone())?;
        let first = arguments.get(1).map_or(Value::Undefined, Value::resolve);
        let last = arguments.get(2).map_or(Value::Undefined, Value::resolve);
        let last = match last {
            Value::Undefined => None,
            last => Some(self.coerce_string(last)?),
        };
        let (mut start, mut end, mut duration, mut detail) = (None, None, None, None);
        if matches!(first, Value::Undefined | Value::Null) {
        } else if is_primitive(&first) {
            let mark = self.coerce_string(first)?;
            start = Some(self.time_of_mark(&mark)?);
        } else {
            detail = self.copied_detail(&first)?;
            if !matches!(self.get_property(&first, "duration")?, Value::Undefined) {
                let member = "the 'duration' property from 'PerformanceMeasureOptions'";
                let given = self.get_property(&first, "duration")?;
                duration = Some(self.finite_time(given, ON_MEASURE, member)?);
            }
            let given_end = self.get_property(&first, "end")?;
            let given_start = self.get_property(&first, "start")?;
            let has = |value: &Value| !matches!(value, Value::Undefined);
            let bounds = u8::from(has(&given_start)) + u8::from(has(&given_end));
            if bounds > 0 || duration.is_some() || detail.is_some() {
                let wrong = if last.is_some() {
                    "|end_mark| must not be passed."
                } else if bounds == 0 {
                    "at least one of its 'start' or 'end' properties must be present."
                } else if bounds == 2 && duration.is_some() {
                    "it must not have all of its 'start', 'duration', and 'end' properties defined"
                } else {
                    ""
                };
                if !wrong.is_empty() {
                    return Err(self.type_error(format!(
                        "{ON_MEASURE}If a non-empty PerformanceMeasureOptions object was passed, \
                         {wrong}"
                    )));
                }
            }
            end = self.option_time(&given_end, "end", &name)?;
            start = self.option_time(&given_start, "start", &name)?;
        }
        if let Some(mark) = last {
            end = Some(self.time_of_mark(&mark)?);
        }
        let (start, end) = match (start, end, duration) {
            (Some(start), None, Some(duration)) => (start, start + duration),
            (None, Some(end), Some(duration)) => (end - duration, end),
            (start, end, _) => (start.unwrap_or(0.0), end.unwrap_or(now)),
        };
        Ok(EntryData {
            name,
            kind: "measure",
            start,
            duration: end - start,
            detail: detail.unwrap_or(Value::Null),
            load: None,
        })
    }

    #[cfg_attr(debug_assertions, inline(never))]
    pub(super) fn call_performance_method(
        &mut self,
        method: WindowMethod,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let missing = match method {
            _ if !arguments.is_empty() => None,
            WindowMethod::PerformanceEntriesByName => Some("getEntriesByName"),
            WindowMethod::PerformanceEntriesByType => Some("getEntriesByType"),
            WindowMethod::PerformanceSetResourceTimingBufferSize => {
                Some("setResourceTimingBufferSize")
            }
            _ => None,
        };
        if let Some(name) = missing {
            return Err(self.type_error(format!(
                "Failed to execute '{name}' on 'Performance': 1 argument required, but only 0 \
                 present."
            )));
        }
        let first = arguments.first().map_or(Value::Undefined, Value::resolve);
        Ok(match method {
            WindowMethod::PerformanceMark | WindowMethod::PerformanceMeasure => {
                let data = if method == WindowMethod::PerformanceMark {
                    self.mark_data(arguments, ON_MARK)?
                } else {
                    self.measure_data(arguments)?
                };
                let entry = self.new_entry(data);
                self.list_entry(entry.clone());
                entry.value()
            }
            WindowMethod::PerformanceEntries => {
                entry_values(&self.performance_entry_list(), |_| true)
            }
            WindowMethod::PerformanceEntriesByName => {
                let name = self.coerce_string(first)?;
                let kind = match arguments.get(1).map(Value::resolve) {
                    Some(Value::Undefined) | None => None,
                    Some(kind) => Some(self.coerce_string(kind)?),
                };
                entry_values(&self.performance_entry_list(), |entry| {
                    entry.name() == name && kind.as_deref().is_none_or(|kind| entry.kind() == kind)
                })
            }
            WindowMethod::PerformanceEntriesByType => {
                let kind = self.coerce_string(first)?;
                entry_values(&self.performance_entry_list(), |entry| entry.kind() == kind)
            }
            WindowMethod::PerformanceClearMarks | WindowMethod::PerformanceClearMeasures => {
                let kind = if method == WindowMethod::PerformanceClearMarks {
                    "mark"
                } else {
                    "measure"
                };
                let name = match first {
                    Value::Undefined => None,
                    other => Some(self.coerce_string(other)?),
                };
                self.timeline.entries.retain(|entry| {
                    entry.kind() != kind || name.as_ref().is_some_and(|name| name != entry.name())
                });
                Value::Undefined
            }
            WindowMethod::PerformanceClearResourceTimings => {
                self.gather_entries();
                self.timeline
                    .entries
                    .retain(|entry| entry.kind() != "resource");
                Value::Undefined
            }
            WindowMethod::PerformanceSetResourceTimingBufferSize => {
                self.gather_entries();
                self.timeline.limit = self.coerce_uint32(first)? as usize;
                Value::Undefined
            }
            _ => unreachable!("not a method of the timeline"),
        })
    }
}

fn blocking_word(blocking: bool) -> &'static str {
    if blocking { "blocking" } else { "non-blocking" }
}
