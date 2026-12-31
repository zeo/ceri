// navigator.geolocation over the positions the host reports while some request waits for one

use super::navigator_apis::{NavFunction, native};
use super::object::{JsObject, ObjectClass, ObjectHandle, PRIVATE_PREFIX, Property, new_object};
use super::operations::{is_callable, is_primitive, plain_object};
use super::realm::{Builder, Native, fixed};
use super::*;
use crate::{PageFeature, PagePosition, PositionError, Standing};
use std::sync::mpsc::{Receiver, TryRecvError, channel};

const POSITION: &[&str] = &["coords", "timestamp"];
const COORDINATES: &[&str] = &[
    "latitude",
    "longitude",
    "altitude",
    "accuracy",
    "altitudeAccuracy",
    "heading",
    "speed",
];
const ERRORS: [(&str, f64); 3] = [
    ("PERMISSION_DENIED", 1.0),
    ("POSITION_UNAVAILABLE", 2.0),
    ("TIMEOUT", 3.0),
];

#[derive(Clone, Copy)]
pub(super) enum PlaceMember {
    Current,
    Watch,
    Clear,
    Field(&'static str),
    Json(&'static [&'static str]),
    // the wait of a request, numbered so that an earlier one's end says nothing
    TimedOut(u32, u32),
    // answers what can be answered without waiting for the device
    Settle,
}

pub(super) struct PlaceInterfaces {
    pub(super) geolocation: ObjectHandle,
    position: ObjectHandle,
    coordinates: ObjectHandle,
    error: ObjectHandle,
}

pub(super) fn create(
    build: &Builder,
    object_prototype: &ObjectHandle,
    globals: &mut Vec<(&'static str, Value)>,
) -> PlaceInterfaces {
    let mut interface = |name: &'static str, fields: &[&'static str]| {
        let prototype = new_object(JsObject::with_prototype(
            Some(object_prototype.clone()),
            ObjectClass::Ordinary,
        ));
        build.value(
            &prototype,
            symbol_key!(toStringTag),
            Value::String(name.into()),
        );
        for &field in fields {
            let get = native(NavFunction::Place(PlaceMember::Field(field)));
            build.getter(&prototype, field, get, None);
        }
        let constructor = build.constructor(Native::IllegalConstructor, name, 0, &prototype);
        globals.push((name, Value::Object(constructor.clone())));
        (prototype, constructor)
    };
    let (geolocation, _) = interface("Geolocation", &[]);
    let (position, _) = interface("GeolocationPosition", POSITION);
    let (coordinates, _) = interface("GeolocationCoordinates", COORDINATES);
    let (error, constructor) = interface("GeolocationPositionError", &["code", "message"]);
    for (name, member, length) in [
        ("getCurrentPosition", PlaceMember::Current, 1),
        ("watchPosition", PlaceMember::Watch, 1),
        ("clearWatch", PlaceMember::Clear, 1),
    ] {
        build.method(
            &geolocation,
            name,
            native(NavFunction::Place(member)),
            length,
        );
    }
    for (prototype, fields) in [(&position, POSITION), (&coordinates, COORDINATES)] {
        let json = native(NavFunction::Place(PlaceMember::Json(fields)));
        build.method(prototype, "toJSON", json, 0);
    }
    for (name, code) in ERRORS {
        for object in [&constructor, &error] {
            object.borrow_mut().define(
                name.to_string(),
                Property {
                    enumerable: true,
                    ..fixed(Value::Number(code))
                },
            );
        }
    }
    PlaceInterfaces {
        geolocation: super::wake_lock::instance(&geolocation),
        position,
        coordinates,
        error,
    }
}

struct Request {
    success: Value,
    failure: Value,
    watches: bool,
    precise: bool,
    // milliseconds, none for as long as it takes
    timeout: Option<f64>,
    oldest: f64,
    waits: u32,
    // some position was reported to it
    answered: bool,
}

struct Following {
    precise: bool,
    reports: Receiver<Result<PagePosition, PositionError>>,
    // the host stops looking once this is dropped
    _device: Box<dyn std::any::Any>,
}

#[derive(Default)]
pub(super) struct Places {
    next: u32,
    requests: BTreeMap<u32, Request>,
    asking: Option<Receiver<bool>>,
    following: Option<Following>,
    latest: Option<PagePosition>,
}

impl Places {
    pub(super) fn is_idle(&self) -> bool {
        self.requests.is_empty()
    }

    pub(super) fn trace(&self, tracer: &mut heap::Tracer) {
        for request in self.requests.values() {
            tracer.trace_value(&request.success);
            tracer.trace_value(&request.failure);
        }
    }
}

fn slot(name: &str) -> String {
    format!("{PRIVATE_PREFIX}{name}")
}

fn optional(number: Option<f64>) -> Value {
    number.map_or(Value::Null, Value::Number)
}

fn holder(
    prototype: &ObjectHandle,
    fields: impl IntoIterator<Item = (&'static str, Value)>,
) -> Value {
    let object = super::wake_lock::instance(prototype);
    for (name, value) in fields {
        (object.borrow_mut()).define(slot(name), Property::hidden(value));
    }
    Value::Object(object)
}

impl ScriptRuntime {
    fn position_value(&self, position: &PagePosition) -> Value {
        let interfaces = &self.intrinsics.navigator_apis.places;
        let coordinates = holder(
            &interfaces.coordinates,
            [
                ("latitude", Value::Number(position.latitude)),
                ("longitude", Value::Number(position.longitude)),
                ("altitude", optional(position.altitude)),
                ("accuracy", Value::Number(position.accuracy)),
                ("altitudeAccuracy", optional(position.altitude_accuracy)),
                ("heading", optional(position.heading)),
                ("speed", optional(position.speed)),
            ],
        );
        holder(
            &interfaces.position,
            [
                ("coords", coordinates),
                ("timestamp", Value::Number(position.time.floor())),
            ],
        )
    }

    fn position_error(&self, code: f64, message: &str) -> Value {
        holder(
            &self.intrinsics.navigator_apis.places.error,
            [
                ("code", Value::Number(code)),
                ("message", Value::String(message.into())),
            ],
        )
    }

    pub(super) fn call_places(
        &mut self,
        member: PlaceMember,
        this: &Value,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        match member {
            PlaceMember::Field(name) => self.place_field(this, name),
            PlaceMember::Json(names) => {
                let mut fields = Vec::with_capacity(names.len());
                for name in names {
                    let mut value = self.place_field(this, name)?;
                    if *name == "coords" {
                        value = self.call_places(PlaceMember::Json(COORDINATES), &value, &[])?;
                    }
                    fields.push(((*name).to_string(), value));
                }
                Ok(plain_object(fields))
            }
            PlaceMember::Current | PlaceMember::Watch => self.request_place(member, arguments),
            PlaceMember::Clear => {
                let id = arguments.first().cloned().unwrap_or(Value::Undefined);
                let id = self.coerce_number(id)?;
                let watched = (self.places.requests.iter())
                    .find(|(known, request)| request.watches && f64::from(**known) == id)
                    .map(|(known, _)| *known);
                if let Some(id) = watched {
                    self.places.requests.remove(&id);
                    self.rest_places();
                }
                Ok(Value::Undefined)
            }
            PlaceMember::TimedOut(id, wait) => {
                let waiting = (self.places.requests.get(&id))
                    .is_some_and(|request| request.waits == wait && self.places.asking.is_none());
                if waiting {
                    self.fail_place(id, 3.0, "Timeout expired")?;
                }
                Ok(Value::Undefined)
            }
            PlaceMember::Settle => {
                self.start_places()?;
                Ok(Value::Undefined)
            }
        }
    }

    fn place_field(&mut self, this: &Value, name: &str) -> Result<Value, ScriptError> {
        if let Value::Object(object) = this
            && let Some(object::Slot::Data(value)) = object
                .borrow()
                .property(&slot(name))
                .map(|property| property.slot.clone())
        {
            return Ok(value);
        }
        Err(self.type_error("Illegal invocation"))
    }

    fn request_place(
        &mut self,
        member: PlaceMember,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let watches = matches!(member, PlaceMember::Watch);
        let called = if watches {
            "watchPosition"
        } else {
            "getCurrentPosition"
        };
        let failed = format!("Failed to execute '{called}' on 'Geolocation': ");
        let argument = |index: usize| arguments.get(index).cloned().unwrap_or(Value::Undefined);
        let (success, failure, options) = (argument(0), argument(1), argument(2));
        if !is_callable(&success) {
            return Err(self.type_error(format!("{failed}parameter 1 is not of type 'Function'.")));
        }
        let no_failure = matches!(failure, Value::Undefined | Value::Null);
        if !no_failure && !is_callable(&failure) {
            return Err(self.type_error(format!("{failed}parameter 2 is not of type 'Function'.")));
        }
        let mut request = Request {
            success,
            failure,
            watches,
            precise: false,
            timeout: None,
            oldest: 0.0,
            waits: 0,
            answered: false,
        };
        if !matches!(options, Value::Undefined | Value::Null) {
            if is_primitive(&options) {
                return Err(self.type_error(format!(
                    "{failed}The provided value is not of type 'PositionOptions'."
                )));
            }
            request.precise = self.get_property(&options, "enableHighAccuracy")?.truthy();
            request.oldest = self.place_span(&options, "maximumAge")?.unwrap_or(0.0);
            request.timeout =
                (self.place_span(&options, "timeout")?).filter(|most| *most < f64::from(u32::MAX));
        }
        self.places.next += 1;
        let id = self.places.next;
        self.places.requests.insert(id, request);
        self.schedule_native_task(native(NavFunction::Place(PlaceMember::Settle)));
        Ok(if watches {
            Value::Number(f64::from(id))
        } else {
            Value::Undefined
        })
    }

    // a [Clamp] unsigned long
    fn place_span(&mut self, options: &Value, name: &str) -> Result<Option<f64>, ScriptError> {
        match self.get_property(options, name)? {
            Value::Undefined => Ok(None),
            value => {
                let number = self.coerce_number(value)?;
                Ok(Some(number.max(0.0).min(f64::from(u32::MAX)).round()))
            }
        }
    }

    // sees to the requests that no wait has begun for
    fn start_places(&mut self) -> Result<(), ScriptError> {
        if self.places.asking.is_some() {
            return Ok(());
        }
        let fresh: Vec<u32> = (self.places.requests.iter())
            .filter(|(_, request)| request.waits == 0)
            .map(|(id, _)| *id)
            .collect();
        if fresh.is_empty() {
            return Ok(());
        }
        match self.standing(PageFeature::Location) {
            Standing::Denied => {
                for id in fresh {
                    self.refuse_place(id)?;
                }
                return Ok(());
            }
            Standing::Prompt => {
                let host = self
                    .access
                    .host
                    .clone()
                    .expect("only a host leaves it open");
                let origin = self.access.origin.clone();
                let waker = self.socket_waker();
                self.places.asking = Some(page_access::ask(waker, move || {
                    host.ask(&[PageFeature::Location], &origin)
                }));
                return Ok(());
            }
            Standing::Granted => {}
        }
        let now = self.now_milliseconds();
        for id in fresh {
            let Some(request) = self.places.requests.get(&id) else {
                continue;
            };
            let held = (self.places.latest)
                .filter(|position| request.oldest > 0.0 && now - position.time <= request.oldest);
            self.wait_for_place(id);
            if let Some(position) = held {
                self.report_place(id, &position)?;
            }
        }
        self.rest_places();
        let Some(precise) = (self.places.requests.values().map(|request| request.precise)).max()
        else {
            return Ok(());
        };
        if (self.places.following.as_ref()).is_none_or(|following| precise && !following.precise)
            && let Some(host) = self.access.host.clone()
        {
            let (sender, reports) = channel();
            // a report may come from any thread at any time
            let sender = std::sync::Mutex::new(sender);
            let waker = self.socket_waker();
            let report = Box::new(move |found| {
                let sender = sender.lock().unwrap_or_else(|held| held.into_inner());
                if sender.send(found).is_ok()
                    && let Some(waker) = &waker
                {
                    waker();
                }
            });
            // the one before stops first
            self.places.following = None;
            let device = host.locate(precise, &self.access.origin, report);
            self.places.following = Some(Following {
                precise,
                reports,
                _device: device,
            });
        }
        Ok(())
    }

    fn wait_for_place(&mut self, id: u32) {
        let Some(request) = self.places.requests.get_mut(&id) else {
            return;
        };
        request.waits += 1;
        // a watch that is told once hears of changes, however long they take
        if let Some(timeout) = request.timeout.filter(|_| !request.answered) {
            let ended = native(NavFunction::Place(PlaceMember::TimedOut(id, request.waits)));
            let due = self.clock.saturating_add(timeout as u64);
            self.enqueue_task(
                due,
                Value::builtin(Builtin::native(ended)),
                Vec::new(),
                TaskKind::Timeout,
                None,
            );
        }
    }

    // lets the device go once nobody waits for it
    fn rest_places(&mut self) {
        if self.places.requests.is_empty() {
            self.places.following = None;
        }
    }

    fn report_place(&mut self, id: u32, position: &PagePosition) -> Result<(), ScriptError> {
        let Some(request) = self.places.requests.get_mut(&id) else {
            return Ok(());
        };
        let success = request.success.clone();
        request.answered = true;
        // ends the wait in progress
        request.waits += 1;
        if !request.watches {
            self.places.requests.remove(&id);
        }
        let position = self.position_value(position);
        self.tell_place(success, position)
    }

    fn fail_place(&mut self, id: u32, code: f64, message: &str) -> Result<(), ScriptError> {
        let Some(request) = self.places.requests.get(&id) else {
            return Ok(());
        };
        let failure = request.failure.clone();
        if !request.watches || code == 1.0 {
            self.places.requests.remove(&id);
            self.rest_places();
        }
        if !is_callable(&failure) {
            return Ok(());
        }
        let error = self.position_error(code, message);
        self.tell_place(failure, error)
    }

    fn refuse_place(&mut self, id: u32) -> Result<(), ScriptError> {
        let message = if self.secure_context {
            "User denied Geolocation"
        } else {
            "Only secure origins are allowed."
        };
        self.fail_place(id, 1.0, message)
    }

    fn tell_place(&mut self, callback: Value, argument: Value) -> Result<(), ScriptError> {
        if let Err(error) = self.call_function(callback, Value::Undefined, vec![argument]) {
            self.report_exception(error);
        }
        self.drain_microtasks()
    }

    pub(super) fn pump_places(&mut self) -> Result<(), ScriptError> {
        if let Some(asking) = &self.places.asking {
            let allowed = match asking.try_recv() {
                Err(TryRecvError::Empty) => return Ok(()),
                answer => answer.unwrap_or(false),
            };
            self.places.asking = None;
            if allowed {
                self.start_places()?;
            } else {
                let waiting: Vec<u32> = self.places.requests.keys().copied().collect();
                for id in waiting {
                    self.refuse_place(id)?;
                }
            }
        }
        let Some(following) = &self.places.following else {
            return Ok(());
        };
        let reports: Vec<_> = following.reports.try_iter().collect();
        for report in reports {
            if let Ok(position) = &report {
                self.places.latest = Some(*position);
            }
            let waiting: Vec<u32> = self.places.requests.keys().copied().collect();
            for id in waiting {
                match &report {
                    Ok(position) => self.report_place(id, position)?,
                    Err(PositionError::Denied) => self.refuse_place(id)?,
                    Err(PositionError::Unavailable) => {
                        self.fail_place(id, 2.0, "Position unavailable")?;
                    }
                }
            }
            self.rest_places();
        }
        Ok(())
    }
}
