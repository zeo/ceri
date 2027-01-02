// DOM events: event objects with interface prototypes, one listener registry for nodes and
// the window, and the capture, target and bubble dispatch of the DOM standard

use super::object::{
    ATTR_ACCESSOR, ATTR_ENUMERABLE, JsObject, ObjectClass, ObjectHandle, Property, Shape, Slot,
    new_object,
};
use super::operations::{is_callable, is_primitive, to_int32_number};
use super::realm::{Builder, Native};
use super::*;
use crate::navigation::OpenIn;
use std::cell::Cell;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum EventAccess {
    Get,
    Set,
    Call,
}

#[derive(Clone, Copy, Debug)]
enum Field {
    // type, target and the rest of the dispatch state
    Core,
    // a core member that scripts may also write
    CoreWritable,
    Number(f64),
    // an integer that wraps around at its width
    Whole(Width),
    // follows from other members, and no init sets it
    Derived,
    Flag,
    Text,
    TextOrNull,
    // a text member that scripts may also write
    TextWritable,
    // any value, null until set
    Any,
    // null, or an object of an interface
    Of(&'static str),
    Method(u32),
}

#[derive(Clone, Copy, Debug)]
enum Width {
    Short,
    UShort,
    Long,
    ULong,
}

impl Width {
    fn wrap(self, value: f64) -> f64 {
        let long = to_int32_number(value);
        match self {
            Self::Short => f64::from(long as i16),
            Self::UShort => f64::from(long as u16),
            Self::Long => f64::from(long),
            Self::ULong => f64::from(long as u32),
        }
    }
}

// one member of one event interface; the entry points into the static tables
#[derive(Clone, Copy, Debug)]
pub(super) struct EventMember {
    entry: &'static (&'static str, Field),
    access: EventAccess,
}

struct EventInterface {
    name: &'static str,
    parent: &'static str,
    members: &'static [(&'static str, Field)],
}

use Field::{
    Any, Core, CoreWritable, Derived, Flag, Method, Number, Of, Text, TextOrNull, TextWritable,
    Whole,
};

// events a window hears whose target is its document
const ABOUT_THE_DOCUMENT: &[&str] = &["beforeunload", "load", "pagehide", "pageshow", "unload"];

// the events whose handler attribute on body sets the window's handler
const BODY_SETS_ON_WINDOW: [&str; 22] = [
    "blur",
    "error",
    "focus",
    "load",
    "resize",
    "scroll",
    "afterprint",
    "beforeprint",
    "beforeunload",
    "hashchange",
    "languagechange",
    "message",
    "messageerror",
    "offline",
    "online",
    "pagehide",
    "pageshow",
    "popstate",
    "rejectionhandled",
    "storage",
    "unhandledrejection",
    "unload",
];

const PREFIXED_EVENTS: [(&str, &str); 6] = [
    ("animationend", "webkitAnimationEnd"),
    ("animationiteration", "webkitAnimationIteration"),
    ("animationstart", "webkitAnimationStart"),
    ("fullscreenchange", "webkitfullscreenchange"),
    ("fullscreenerror", "webkitfullscreenerror"),
    ("transitionend", "webkitTransitionEnd"),
];

// the event a handler property is for, which is its name but for the few with capitals in them
pub(super) fn handled_event(property: &str) -> &str {
    let event = property.strip_prefix("on").unwrap_or(property);
    PREFIXED_EVENTS
        .iter()
        .find(|(_, old)| old.eq_ignore_ascii_case(event))
        .map_or(event, |(_, old)| old)
}

const MODIFIERS: [(&str, Field); 5] = [
    ("ctrlKey", Flag),
    ("shiftKey", Flag),
    ("altKey", Flag),
    ("metaKey", Flag),
    ("getModifierState", Method(1)),
];

// the modifiers getModifierState alone tells, by their keys
const LOCK_MODIFIERS: &[(&str, &str)] = &[
    ("AltGraph", "modifierAltGraph"),
    ("CapsLock", "modifierCapsLock"),
    ("Fn", "modifierFn"),
    ("FnLock", "modifierFnLock"),
    ("Hyper", "modifierHyper"),
    ("NumLock", "modifierNumLock"),
    ("ScrollLock", "modifierScrollLock"),
    ("Super", "modifierSuper"),
    ("Symbol", "modifierSymbol"),
    ("SymbolLock", "modifierSymbolLock"),
];

static EVENT_INTERFACES: &[EventInterface] = &[
    EventInterface {
        name: "Event",
        parent: "",
        members: &[
            ("type", Core),
            ("target", Core),
            ("currentTarget", Core),
            ("srcElement", Core),
            ("eventPhase", Core),
            ("bubbles", Core),
            ("cancelable", Core),
            ("defaultPrevented", Core),
            ("composed", Core),
            ("timeStamp", Core),
            ("returnValue", CoreWritable),
            ("cancelBubble", CoreWritable),
            ("preventDefault", Method(0)),
            ("stopPropagation", Method(0)),
            ("stopImmediatePropagation", Method(0)),
            ("composedPath", Method(0)),
            ("initEvent", Method(1)),
        ],
    },
    EventInterface {
        name: "CustomEvent",
        parent: "Event",
        members: &[("detail", Any), ("initCustomEvent", Method(1))],
    },
    EventInterface {
        name: "UIEvent",
        parent: "Event",
        members: &[
            ("view", Of("Window")),
            ("detail", Whole(Width::Long)),
            ("which", Derived),
            ("initUIEvent", Method(1)),
        ],
    },
    EventInterface {
        name: "FocusEvent",
        parent: "UIEvent",
        members: &[("relatedTarget", Of("EventTarget"))],
    },
    EventInterface {
        name: "MouseEvent",
        parent: "UIEvent",
        members: &[
            ("screenX", Number(0.0)),
            ("screenY", Number(0.0)),
            ("clientX", Number(0.0)),
            ("clientY", Number(0.0)),
            ("pageX", Number(0.0)),
            ("pageY", Number(0.0)),
            ("offsetX", Number(0.0)),
            ("offsetY", Number(0.0)),
            ("x", Number(0.0)),
            ("y", Number(0.0)),
            ("movementX", Number(0.0)),
            ("movementY", Number(0.0)),
            ("layerX", Derived),
            ("layerY", Derived),
            ("button", Whole(Width::Short)),
            ("buttons", Whole(Width::UShort)),
            ("relatedTarget", Of("EventTarget")),
            ("fromElement", Any),
            ("toElement", Any),
            ("initMouseEvent", Method(1)),
            MODIFIERS[0],
            MODIFIERS[1],
            MODIFIERS[2],
            MODIFIERS[3],
            MODIFIERS[4],
        ],
    },
    EventInterface {
        name: "PointerEvent",
        parent: "MouseEvent",
        members: &[
            ("pointerId", Whole(Width::Long)),
            ("width", Number(1.0)),
            ("height", Number(1.0)),
            ("pressure", Number(0.0)),
            ("tangentialPressure", Number(0.0)),
            ("tiltX", Whole(Width::Long)),
            ("tiltY", Whole(Width::Long)),
            ("twist", Whole(Width::Long)),
            ("pointerType", Text),
            ("isPrimary", Flag),
            ("altitudeAngle", Number(std::f64::consts::FRAC_PI_2)),
            ("azimuthAngle", Number(0.0)),
            ("persistentDeviceId", Whole(Width::Long)),
            ("getCoalescedEvents", Method(0)),
            ("getPredictedEvents", Method(0)),
        ],
    },
    EventInterface {
        name: "DragEvent",
        parent: "MouseEvent",
        members: &[("dataTransfer", Of("DataTransfer"))],
    },
    EventInterface {
        name: "WheelEvent",
        parent: "MouseEvent",
        members: &[
            ("deltaX", Number(0.0)),
            ("deltaY", Number(0.0)),
            ("deltaZ", Number(0.0)),
            ("deltaMode", Whole(Width::ULong)),
            ("wheelDeltaX", Whole(Width::Long)),
            ("wheelDeltaY", Whole(Width::Long)),
            ("wheelDelta", Derived),
        ],
    },
    EventInterface {
        name: "KeyboardEvent",
        parent: "UIEvent",
        members: &[
            ("key", Text),
            ("code", Text),
            ("location", Whole(Width::ULong)),
            ("repeat", Flag),
            ("isComposing", Flag),
            ("charCode", Whole(Width::ULong)),
            ("keyCode", Whole(Width::ULong)),
            ("initKeyboardEvent", Method(1)),
            MODIFIERS[0],
            MODIFIERS[1],
            MODIFIERS[2],
            MODIFIERS[3],
            MODIFIERS[4],
        ],
    },
    EventInterface {
        name: "InputEvent",
        parent: "UIEvent",
        members: &[
            ("data", TextOrNull),
            ("inputType", Text),
            ("isComposing", Flag),
            ("dataTransfer", Of("DataTransfer")),
            ("getTargetRanges", Method(0)),
        ],
    },
    EventInterface {
        name: "CompositionEvent",
        parent: "UIEvent",
        members: &[("data", Text), ("initCompositionEvent", Method(1))],
    },
    EventInterface {
        name: "TextEvent",
        parent: "UIEvent",
        members: &[("data", Text), ("initTextEvent", Method(1))],
    },
    EventInterface {
        name: "TouchEvent",
        parent: "UIEvent",
        members: &[
            ("touches", Any),
            ("targetTouches", Any),
            ("changedTouches", Any),
            MODIFIERS[0],
            MODIFIERS[1],
            MODIFIERS[2],
            MODIFIERS[3],
        ],
    },
    EventInterface {
        name: "DeviceMotionEvent",
        parent: "Event",
        members: &[
            ("acceleration", Any),
            ("accelerationIncludingGravity", Any),
            ("rotationRate", Any),
            ("interval", Number(0.0)),
        ],
    },
    EventInterface {
        name: "DeviceOrientationEvent",
        parent: "Event",
        members: &[
            ("alpha", Any),
            ("beta", Any),
            ("gamma", Any),
            ("absolute", Flag),
        ],
    },
    EventInterface {
        name: "TrackEvent",
        parent: "Event",
        members: &[("track", Any)],
    },
    EventInterface {
        name: "MediaStreamTrackEvent",
        parent: "Event",
        members: &[("track", Of("MediaStreamTrack"))],
    },
    EventInterface {
        name: "TransitionEvent",
        parent: "Event",
        members: &[
            ("propertyName", Text),
            ("elapsedTime", Number(0.0)),
            ("pseudoElement", Text),
        ],
    },
    EventInterface {
        name: "AnimationEvent",
        parent: "Event",
        members: &[
            ("animationName", Text),
            ("elapsedTime", Number(0.0)),
            ("pseudoElement", Text),
        ],
    },
    EventInterface {
        name: "AnimationPlaybackEvent",
        parent: "Event",
        members: &[("currentTime", Any), ("timelineTime", Any)],
    },
    EventInterface {
        name: "MessageEvent",
        parent: "Event",
        members: &[
            ("data", Any),
            ("origin", Text),
            ("lastEventId", Text),
            ("source", Of("EventTarget")),
            ("ports", Any),
            ("initMessageEvent", Method(1)),
        ],
    },
    EventInterface {
        name: "WebGLContextEvent",
        parent: "Event",
        members: &[("statusMessage", Text)],
    },
    EventInterface {
        name: "CloseEvent",
        parent: "Event",
        members: &[
            ("wasClean", Flag),
            ("code", Whole(Width::UShort)),
            ("reason", Text),
        ],
    },
    EventInterface {
        name: "ErrorEvent",
        parent: "Event",
        members: &[
            ("message", Text),
            ("filename", Text),
            ("lineno", Whole(Width::ULong)),
            ("colno", Whole(Width::ULong)),
            ("error", Any),
        ],
    },
    EventInterface {
        name: "PromiseRejectionEvent",
        parent: "Event",
        members: &[("promise", Any), ("reason", Any)],
    },
    EventInterface {
        name: "ClipboardEvent",
        parent: "Event",
        members: &[("clipboardData", Of("DataTransfer"))],
    },
    EventInterface {
        name: "ToggleEvent",
        parent: "Event",
        members: &[("oldState", Text), ("newState", Text), ("source", Any)],
    },
    EventInterface {
        name: "CommandEvent",
        parent: "Event",
        members: &[("command", Text), ("source", Any)],
    },
    EventInterface {
        name: "PopStateEvent",
        parent: "Event",
        members: &[("state", Any), ("hasUAVisualTransition", Flag)],
    },
    EventInterface {
        name: "NavigateEvent",
        parent: "Event",
        members: &[
            ("navigationType", Text),
            ("destination", Any),
            ("canIntercept", Flag),
            ("userInitiated", Flag),
            ("hashChange", Flag),
            ("signal", Any),
            ("formData", Of("FormData")),
            ("downloadRequest", Any),
            ("info", Any),
            ("hasUAVisualTransition", Flag),
            ("sourceElement", Any),
            ("intercept", Method(0)),
            ("scroll", Method(0)),
        ],
    },
    EventInterface {
        name: "NavigationCurrentEntryChangeEvent",
        parent: "Event",
        members: &[("navigationType", Any), ("from", Any)],
    },
    EventInterface {
        name: "TaskPriorityChangeEvent",
        parent: "Event",
        members: &[("previousPriority", Text)],
    },
    EventInterface {
        name: "CookieChangeEvent",
        parent: "Event",
        members: &[("changed", Any), ("deleted", Any)],
    },
    EventInterface {
        name: "GamepadEvent",
        parent: "Event",
        members: &[("gamepad", Of("Gamepad"))],
    },
    EventInterface {
        name: "HashChangeEvent",
        parent: "Event",
        members: &[("oldURL", Text), ("newURL", Text)],
    },
    EventInterface {
        name: "IDBVersionChangeEvent",
        parent: "Event",
        members: &[
            ("dataLoss", Text),
            ("dataLossMessage", Text),
            ("newVersion", Any),
            ("oldVersion", Number(0.0)),
        ],
    },
    EventInterface {
        name: "BeforeUnloadEvent",
        parent: "Event",
        members: &[("returnValue", TextWritable)],
    },
    EventInterface {
        name: "PageTransitionEvent",
        parent: "Event",
        members: &[("persisted", Flag)],
    },
    EventInterface {
        name: "AudioProcessingEvent",
        parent: "Event",
        members: &[
            ("playbackTime", Number(0.0)),
            ("inputBuffer", Any),
            ("outputBuffer", Any),
        ],
    },
    EventInterface {
        name: "FontFaceSetLoadEvent",
        parent: "Event",
        members: &[("fontfaces", Any)],
    },
    EventInterface {
        name: "OfflineAudioCompletionEvent",
        parent: "Event",
        members: &[("renderedBuffer", Of("AudioBuffer"))],
    },
    EventInterface {
        name: "SecurityPolicyViolationEvent",
        parent: "Event",
        members: &[
            ("documentURI", Text),
            ("referrer", Text),
            ("blockedURI", Text),
            ("effectiveDirective", Text),
            ("violatedDirective", Text),
            ("originalPolicy", Text),
            ("sourceFile", Text),
            ("sample", Text),
            ("disposition", Text),
            ("statusCode", Whole(Width::UShort)),
            ("lineNumber", Whole(Width::ULong)),
            ("columnNumber", Whole(Width::ULong)),
        ],
    },
    EventInterface {
        name: "ProgressEvent",
        parent: "Event",
        members: &[
            ("lengthComputable", Flag),
            ("loaded", Number(0.0)),
            ("total", Number(0.0)),
        ],
    },
    EventInterface {
        name: "MediaQueryListEvent",
        parent: "Event",
        members: &[("media", Text), ("matches", Flag)],
    },
    EventInterface {
        name: "PictureInPictureEvent",
        parent: "Event",
        members: &[("pictureInPictureWindow", Of("PictureInPictureWindow"))],
    },
    EventInterface {
        name: "SubmitEvent",
        parent: "Event",
        members: &[("submitter", Of("HTMLElement"))],
    },
    EventInterface {
        name: "StorageEvent",
        parent: "Event",
        members: &[
            ("key", TextOrNull),
            ("oldValue", TextOrNull),
            ("newValue", TextOrNull),
            ("url", Text),
            ("storageArea", Of("Storage")),
            ("initStorageEvent", Method(1)),
        ],
    },
    EventInterface {
        name: "FormDataEvent",
        parent: "Event",
        members: &[("formData", Of("FormData"))],
    },
];

const PHASES: &[(&str, f64)] = &[
    ("NONE", 0.0),
    ("CAPTURING_PHASE", 1.0),
    ("AT_TARGET", 2.0),
    ("BUBBLING_PHASE", 3.0),
];

const KEY_LOCATIONS: &[(&str, f64)] = &[
    ("DOM_KEY_LOCATION_STANDARD", 0.0),
    ("DOM_KEY_LOCATION_LEFT", 1.0),
    ("DOM_KEY_LOCATION_RIGHT", 2.0),
    ("DOM_KEY_LOCATION_NUMPAD", 3.0),
];

const DELTA_MODES: &[(&str, f64)] = &[
    ("DOM_DELTA_PIXEL", 0.0),
    ("DOM_DELTA_LINE", 1.0),
    ("DOM_DELTA_PAGE", 2.0),
];

static IS_TRUSTED: (&str, Field) = ("isTrusted", Core);

const TOUCH_ATTRIBUTES: [&str; 12] = [
    "identifier",
    "target",
    "screenX",
    "screenY",
    "clientX",
    "clientY",
    "pageX",
    "pageY",
    "radiusX",
    "radiusY",
    "rotationAngle",
    "force",
];

pub(super) struct EventInterfaces {
    prototypes: HashMap<&'static str, ObjectHandle>,
    // reads isTrusted, which every event has as a property of its own
    trusted_getter: ObjectHandle,
}

impl EventInterfaces {
    pub(super) fn prototype(&self, name: &str) -> ObjectHandle {
        self.prototypes
            .get(name)
            .cloned()
            .unwrap_or_else(|| self.prototypes["Event"].clone())
    }
}

pub(super) fn create(
    build: &Builder,
    object_prototype: &ObjectHandle,
    globals: &mut Vec<(&'static str, Value)>,
) -> EventInterfaces {
    let mut prototypes: HashMap<&'static str, ObjectHandle> = HashMap::default();
    let mut constructors: HashMap<&'static str, ObjectHandle> = HashMap::default();
    for interface in EVENT_INTERFACES {
        let parent = if interface.parent.is_empty() {
            object_prototype.clone()
        } else {
            prototypes[interface.parent].clone()
        };
        let prototype = new_object(JsObject::with_prototype(
            Some(parent),
            ObjectClass::Ordinary,
        ));
        for entry in interface.members {
            let (name, field) = *entry;
            let member = |access| Native::Event(EventMember { entry, access });
            if let Method(length) = field {
                let function = build.function(member(EventAccess::Call), name, length);
                prototype.borrow_mut().define(
                    name.to_string(),
                    Property {
                        enumerable: true,
                        ..Property::data(Value::Object(function))
                    },
                );
                continue;
            }
            let get =
                Value::Object(build.function(member(EventAccess::Get), &format!("get {name}"), 0));
            let set = matches!(field, CoreWritable | TextWritable).then(|| {
                Value::Object(build.function(member(EventAccess::Set), &format!("set {name}"), 1))
            });
            prototype.borrow_mut().define(
                name.to_string(),
                Property {
                    slot: Slot::accessor(Some(get), set),
                    enumerable: true,
                    writable: false,
                    configurable: true,
                },
            );
        }
        prototype.borrow_mut().define(
            symbol_key!(toStringTag).to_string(),
            Property {
                writable: false,
                ..Property::hidden(Value::String(interface.name.into()))
            },
        );
        let (construct, length) = match interface.name {
            "BeforeUnloadEvent" | "TextEvent" => (Native::IllegalConstructor, 0),
            name => (
                Native::EventConstructor(name),
                constructor_arguments(name) as u32,
            ),
        };
        let constructor = build.constructor(construct, interface.name, length, &prototype);
        if let Some(parent) = constructors.get(interface.parent) {
            constructor.borrow_mut().set_prototype(Some(parent.clone()));
        }
        constructors.insert(interface.name, constructor.clone());
        let constants = match interface.name {
            "Event" => PHASES,
            "KeyboardEvent" => KEY_LOCATIONS,
            "WheelEvent" => DELTA_MODES,
            _ => &[],
        };
        for &(name, value) in constants {
            for target in [&constructor, &prototype] {
                target.borrow_mut().define(
                    name.to_string(),
                    Property {
                        slot: Slot::Data(Value::Number(value)),
                        enumerable: true,
                        writable: false,
                        configurable: false,
                    },
                );
            }
        }
        globals.push((interface.name, Value::Object(constructor)));
        prototypes.insert(interface.name, prototype);
    }
    for (name, attributes) in [
        ("Touch", &TOUCH_ATTRIBUTES[..]),
        ("TouchList", &["length"]),
        ("DeviceMotionEventAcceleration", &["x", "y", "z"]),
        ("DeviceMotionEventRotationRate", &["alpha", "beta", "gamma"]),
    ] {
        let prototype = new_object(JsObject::with_prototype(
            Some(object_prototype.clone()),
            ObjectClass::Ordinary,
        ));
        super::records::define_attributes(build, &prototype, name, attributes);
        build.value(
            &prototype,
            symbol_key!(toStringTag),
            Value::String(name.into()),
        );
        let (construct, length) = match name {
            "Touch" => (Native::EventConstructor(name), 1),
            _ => (Native::IllegalConstructor, 0),
        };
        if name == "TouchList" {
            build.method(&prototype, "item", Native::TouchListItem, 1);
            build.method(&prototype, symbol_key!(iterator), Native::ArrayValues, 0);
        }
        let constructor = build.constructor(construct, name, length, &prototype);
        globals.push((name, Value::Object(constructor)));
        prototypes.insert(name, prototype);
    }
    let trusted = Native::Event(EventMember {
        entry: &IS_TRUSTED,
        access: EventAccess::Get,
    });
    EventInterfaces {
        prototypes,
        trusted_getter: build.function(trusted, "get isTrusted", 0),
    }
}

// how many arguments the constructor of an event takes, two where its init has to say something
fn constructor_arguments(interface: &str) -> usize {
    match interface {
        "AudioProcessingEvent"
        | "FormDataEvent"
        | "MediaStreamTrackEvent"
        | "NavigateEvent"
        | "NavigationCurrentEntryChangeEvent"
        | "OfflineAudioCompletionEvent"
        | "PictureInPictureEvent"
        | "PromiseRejectionEvent"
        | "TaskPriorityChangeEvent" => 2,
        _ => 1,
    }
}

// where a pen points, from how far it leans over each axis and back, as Pointer Events gives it
fn tilt_to_angles(tilt_x: f64, tilt_y: f64) -> (f64, f64) {
    use std::f64::consts::{FRAC_PI_2, PI, TAU};
    let (x, y) = (tilt_x.to_radians(), tilt_y.to_radians());
    let azimuth = if tilt_x == 0.0 {
        match tilt_y {
            y if y > 0.0 => FRAC_PI_2,
            y if y < 0.0 => 3.0 * FRAC_PI_2,
            _ => 0.0,
        }
    } else if tilt_y == 0.0 {
        if tilt_x < 0.0 { PI } else { 0.0 }
    } else if tilt_x.abs() == 90.0 || tilt_y.abs() == 90.0 {
        0.0
    } else {
        let angle = y.tan().atan2(x.tan());
        if angle < 0.0 { angle + TAU } else { angle }
    };
    let altitude = if tilt_x.abs() == 90.0 || tilt_y.abs() == 90.0 {
        0.0
    } else if tilt_x == 0.0 {
        FRAC_PI_2 - y.abs()
    } else if tilt_y == 0.0 {
        FRAC_PI_2 - x.abs()
    } else {
        (1.0 / (x.tan().powi(2) + y.tan().powi(2)).sqrt()).atan()
    };
    (altitude, azimuth)
}

fn angles_to_tilt(altitude: f64, azimuth: f64) -> (f64, f64) {
    use std::f64::consts::FRAC_PI_2;
    let lean = |along: f64| {
        let tilt = if altitude == 0.0 {
            if along.abs() < 1e-12 {
                0.0
            } else {
                FRAC_PI_2.copysign(along)
            }
        } else {
            (along / altitude.tan()).atan()
        };
        tilt.to_degrees().round()
    };
    (lean(azimuth.cos()), lean(azimuth.sin()))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CallbackKind {
    Listener,
    Handler,
    // window.onerror, which takes the message, source, line, column and error
    ErrorHandler,
}

// where listeners live: a node, or the window
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum ListenerTarget {
    Node(NodeId),
    Window,
    // a script object that is an EventTarget, such as `new EventTarget()` or a MediaQueryList
    Object(u32),
}

// all worlds of one document dispatch on the same thread
fn listener_order() -> u64 {
    thread_local! {
        static NEXT: Cell<u64> = const { Cell::new(1) };
    }
    NEXT.with(|next| next.replace(next.get() + 1))
}

pub(super) struct Listener {
    order: u64,
    pub(super) event: String,
    // the callback, or nothing for the slot an on* handler property holds
    callback: Option<Value>,
    capture: bool,
    once: bool,
    passive: bool,
    pub(super) signal: Option<AbortSignalHandle>,
    removed: Rc<Cell<bool>>,
}

impl Listener {
    pub(super) fn calls(&self, is: impl Fn(&Value) -> bool) -> bool {
        self.callback.as_ref().is_some_and(is)
    }
}

pub(super) fn object_target(object: &ObjectHandle) -> Option<u32> {
    match object.borrow().class {
        ObjectClass::EventTarget(id) => Some(id),
        ObjectClass::Offscreen(ref canvas) => Some(canvas.target),
        _ => None,
    }
}

impl Listener {
    pub(super) fn trace(&self, tracer: &mut super::heap::Tracer) {
        if let Some(cb) = &self.callback {
            tracer.trace_value(cb);
        }
        if let Some(signal) = &self.signal {
            tracer.trace_abort_signal(signal);
        }
    }
}

#[derive(Default)]
struct DispatchState {
    target: Option<Value>,
    current_target: Option<Value>,
    phase: u8,
    stop: bool,
    stop_immediate: bool,
    canceled: bool,
    passive: bool,
    dispatching: bool,
    path: Vec<Value>,
    // the node dispatch started at, kept for retargeting across shadow boundaries
    origin: Option<NodeId>,
}

struct EventMeta {
    event_type: String,
    bubbles: bool,
    cancelable: bool,
    initialized: bool,
}

pub(super) struct EventRecord {
    // the wrapper that carries the interface prototype and expando properties
    pub(super) object: ObjectHandle,
    pub(super) interface: &'static str,
    meta: RefCell<EventMeta>,
    composed: bool,
    trusted: bool,
    time_stamp: f64,
    // interface fields such as key, clientX or detail, from the host or an init dictionary
    fields: RefCell<HashMap<String, Value>>,
    state: RefCell<DispatchState>,
}

impl EventRecord {
    pub(super) fn set_course(&self, bubbles: bool, cancelable: bool) {
        let mut meta = self.meta.borrow_mut();
        meta.bubbles = bubbles;
        meta.cancelable = cancelable;
    }

    // no listener after this one hears it
    pub(super) fn stop_at_once(&self) {
        let mut state = self.state.borrow_mut();
        state.stop = true;
        state.stop_immediate = true;
    }

    pub(super) fn trace(&self, tracer: &mut super::heap::Tracer) {
        tracer.mark_object(self.object.clone());
        for value in self.fields.borrow().values() {
            tracer.trace_value(value);
        }
        let state = self.state.borrow();
        if let Some(target) = &state.target {
            tracer.trace_value(target);
        }
        if let Some(current) = &state.current_target {
            tracer.trace_value(current);
        }
        for value in &state.path {
            tracer.trace_value(value);
        }
    }

    pub(super) fn set_field(&self, name: &str, value: Value) {
        self.fields.borrow_mut().insert(name.to_string(), value);
    }

    pub(super) fn event_type(&self) -> String {
        self.meta.borrow().event_type.clone()
    }

    pub(super) fn bubbles(&self) -> bool {
        self.meta.borrow().bubbles
    }

    pub(super) fn is_trusted(&self) -> bool {
        self.trusted
    }

    pub(super) fn is_dispatching(&self) -> bool {
        self.state.borrow().dispatching
    }

    pub(super) fn canceled(&self) -> bool {
        self.state.borrow().canceled
    }

    fn finish_dispatch(&self) {
        let mut state = self.state.borrow_mut();
        state.dispatching = false;
        state.phase = 0;
        state.current_target = None;
        state.stop = false;
        state.stop_immediate = false;
        state.path.clear();
    }

    pub(super) fn field(&self, name: &str) -> Option<Value> {
        self.fields.borrow().get(name).cloned()
    }
}

// the interface, bubbles and cancelable of an event the host fires
fn event_defaults(event_type: &str) -> (&'static str, bool, bool) {
    match event_type {
        "click" | "auxclick" | "contextmenu" => ("PointerEvent", true, true),
        "dblclick" | "mousedown" | "mouseup" | "mousemove" | "mouseover" | "mouseout" => {
            ("MouseEvent", true, true)
        }
        "mouseenter" | "mouseleave" => ("MouseEvent", false, false),
        "pointerdown" | "pointerup" | "pointermove" | "pointerover" | "pointerout" => {
            ("PointerEvent", true, true)
        }
        "pointercancel" | "gotpointercapture" | "lostpointercapture" => {
            ("PointerEvent", true, false)
        }
        "pointerenter" | "pointerleave" => ("PointerEvent", false, false),
        "wheel" => ("WheelEvent", true, true),
        "dragstart" | "drag" | "dragenter" | "dragover" | "drop" => ("DragEvent", true, true),
        "dragleave" | "dragend" => ("DragEvent", true, false),
        "keydown" | "keyup" | "keypress" => ("KeyboardEvent", true, true),
        "beforeinput" => ("InputEvent", true, true),
        "slotchange" => ("Event", true, false),
        "input" => ("InputEvent", true, false),
        "focus" | "blur" => ("FocusEvent", false, false),
        "focusin" | "focusout" => ("FocusEvent", true, false),
        "compositionstart" => ("CompositionEvent", true, true),
        "compositionupdate" | "compositionend" => ("CompositionEvent", true, false),
        "transitionrun" | "transitionstart" | "transitionend" | "transitioncancel" => {
            ("TransitionEvent", true, false)
        }
        "animationstart" | "animationend" | "animationiteration" | "animationcancel" => {
            ("AnimationEvent", true, false)
        }
        "submit" => ("SubmitEvent", true, true),
        "reset" | "selectstart" => ("Event", true, true),
        "beforematch" | "change" | "select" | "selectionchange" | "DOMContentLoaded" => {
            ("Event", true, false)
        }
        "invalid" => ("Event", false, true),
        "copy" | "cut" | "paste" => ("ClipboardEvent", true, true),
        "popstate" => ("PopStateEvent", false, false),
        "prioritychange" => ("TaskPriorityChangeEvent", false, false),
        "beforeunload" => ("BeforeUnloadEvent", false, true),
        "pagehide" | "pageshow" => ("PageTransitionEvent", true, true),
        "visibilitychange" => ("Event", true, false),
        "beforetoggle" => ("ToggleEvent", false, true),
        "toggle" => ("ToggleEvent", false, false),
        "hashchange" => ("HashChangeEvent", false, false),
        "gamepadconnected" | "gamepaddisconnected" => ("GamepadEvent", false, true),
        "message" | "messageerror" | "connect" => ("MessageEvent", false, false),
        "error" => ("ErrorEvent", false, true),
        "unhandledrejection" | "rejectionhandled" => ("PromiseRejectionEvent", false, true),
        "resize" => ("UIEvent", false, false),
        _ => ("Event", false, false),
    }
}

// a KeyboardEvent code for a key, assuming a US layout
fn key_code_name(key: &str) -> String {
    let mut characters = key.chars();
    match (characters.next(), characters.next()) {
        (Some(letter), None) if letter.is_ascii_alphabetic() => {
            format!("Key{}", letter.to_ascii_uppercase())
        }
        (Some(digit), None) if digit.is_ascii_digit() => format!("Digit{digit}"),
        (Some(' '), None) => "Space".to_string(),
        (Some(symbol), None) => match symbol {
            '-' | '_' => "Minus",
            '=' | '+' => "Equal",
            '[' | '{' => "BracketLeft",
            ']' | '}' => "BracketRight",
            ';' | ':' => "Semicolon",
            '\'' | '"' => "Quote",
            ',' | '<' => "Comma",
            '.' | '>' => "Period",
            '/' | '?' => "Slash",
            '\\' | '|' => "Backslash",
            '`' | '~' => "Backquote",
            _ => "",
        }
        .to_string(),
        _ => match key {
            "Shift" => "ShiftLeft",
            "Control" => "ControlLeft",
            "Alt" => "AltLeft",
            "Meta" => "MetaLeft",
            other => other,
        }
        .to_string(),
    }
}

// where the pointer is and which buttons are down, as the host last reported
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct PointerState {
    pub(super) x: f32,
    pub(super) y: f32,
    // whether the host has reported a position yet
    placed: bool,
    // the iframe whose document x and y are in, none in the page
    frame: Option<NodeId>,
    // the same place in the page, and where the pointer last was over the page itself
    page: (f32, f32),
    page_seen: (f32, f32),
    // how far the last move went
    movement: (f32, f32),
    #[cfg(feature = "media")]
    pub(super) moved_at: u64,
    // the button of the current press: 0 primary, 1 auxiliary, 2 secondary
    button: i16,
    buttons: u16,
    // a canceled pointerdown suppresses compatibility mouse events until the pointerup
    suppress_mouse: bool,
    // the element pointer events go to instead of the one under the pointer
    capture: Option<NodeId>,
    // what script asked for, which takes over at the next pointer event
    pending_capture: Option<NodeId>,
    // the capture the last release had, which its click goes to
    released_capture: Option<NodeId>,
    middle_down: Option<NodeId>,
    middle_up: Option<NodeId>,
    // keyboard modifiers active for pointer, mouse, wheel, and drag events
    pub(super) modifiers: KeyModifiers,
    // wheel delta carried while dispatching a trusted wheel event
    wheel_delta: (f32, f32),
    // whether a press came ahead of the next click and settled the focus for it
    pressed: bool,
    // whether a listener canceled the mousedown of the last press, which keeps the focus and
    // the selection where they were
    press_prevented: bool,
    // whether the press is on a resize grip, which reaches the page but neither focuses nor
    // selects
    on_grip: bool,
}

// the legacy keyCode of a key, which older code still compares against: that of the physical
// key for a character, as on a US keyboard
fn legacy_key_code(key: &str, code: &str) -> f64 {
    let named = |name: &str| {
        Some(match name {
            "Backspace" => 8,
            "Tab" => 9,
            "Enter" | "NumpadEnter" => 13,
            "Shift" => 16,
            "Control" => 17,
            "Alt" => 18,
            "Pause" => 19,
            "CapsLock" => 20,
            "Escape" => 27,
            "Space" | " " => 32,
            "PageUp" => 33,
            "PageDown" => 34,
            "End" => 35,
            "Home" => 36,
            "ArrowLeft" => 37,
            "ArrowUp" => 38,
            "ArrowRight" => 39,
            "ArrowDown" => 40,
            "PrintScreen" => 44,
            "Insert" => 45,
            "Delete" => 46,
            "Meta" => 91,
            "ContextMenu" => 93,
            "NumLock" => 144,
            "ScrollLock" => 145,
            _ => return None,
        })
    };
    let physical = || {
        Some(match code {
            "NumpadMultiply" => 106,
            "NumpadAdd" => 107,
            "NumpadSubtract" => 109,
            "NumpadDecimal" => 110,
            "NumpadDivide" => 111,
            "Semicolon" => 186,
            "Equal" => 187,
            "Comma" => 188,
            "Minus" => 189,
            "Period" => 190,
            "Slash" => 191,
            "Backquote" => 192,
            "BracketLeft" => 219,
            "Backslash" => 220,
            "BracketRight" => 221,
            "Quote" => 222,
            "IntlBackslash" => 226,
            _ => {
                if let Some(digit) = code.strip_prefix("Numpad") {
                    96 + digit.parse::<u32>().ok()?
                } else {
                    let letter = code
                        .strip_prefix("Key")
                        .or_else(|| code.strip_prefix("Digit"))?;
                    u32::from(letter.chars().next()?)
                }
            }
        })
    };
    let function = || {
        let number = key.strip_prefix('F')?.parse::<u32>().ok()?;
        (1..=24).contains(&number).then_some(111 + number)
    };
    let typed = || {
        let mut characters = key.chars();
        let (Some(character), None) = (characters.next(), characters.next()) else {
            return None;
        };
        character
            .is_ascii_alphanumeric()
            .then(|| u32::from(character.to_ascii_uppercase()))
    };
    let typed = if code.starts_with("Numpad") {
        None
    } else {
        typed()
    };
    f64::from(
        named(key)
            .or_else(function)
            .or(typed)
            .or_else(physical)
            .unwrap_or(0),
    )
}

// fields a host sets on a trusted event
#[derive(Default)]
pub(super) struct HostEventFields {
    pub(super) key: String,
    pub(super) data: String,
    // an InputEvent's inputType
    pub(super) input_type: &'static str,
    pub(super) modifiers: KeyModifiers,
    pub(super) value: Option<Value>,
    pub(super) state: Option<Value>,
    pub(super) message: Option<String>,
    pub(super) error: Option<Value>,
    // where an ErrorEvent's error was thrown
    pub(super) place: Option<super::debugger::Place>,
    pub(super) related_target: Option<Value>,
    // a MessageEvent's origin and source
    pub(super) origin: Option<String>,
    pub(super) source: Option<Value>,
    pub(super) ports: Vec<Value>,
    // what an InputEvent's getTargetRanges gives
    pub(super) ranges: Vec<Value>,
    // whether what it tells of happens anyway, so that it cannot be called off
    pub(super) inevitable: bool,
}

impl ScriptRuntime {
    // the object of an event, with the one property that no prototype holds
    fn event_object(&self, prototype: ObjectHandle) -> ObjectHandle {
        thread_local! {
            static EVENT: Rc<Shape> = Shape::root()
                .with_key_attrs("isTrusted", ATTR_ENUMERABLE | ATTR_ACCESSOR);
        }
        let getter = Value::Object(self.intrinsics.events.trusted_getter.clone());
        new_object(JsObject::from_shape_with_class(
            EVENT.with(Rc::clone),
            vec![Slot::accessor(Some(getter), None)],
            Some(prototype),
            ObjectClass::Ordinary,
        ))
    }

    pub(super) fn new_event_with_prototype(
        &mut self,
        prototype: ObjectHandle,
        event_type: String,
        trusted: bool,
    ) -> Rc<EventRecord> {
        Rc::new(EventRecord {
            object: self.event_object(prototype),
            interface: "Event",
            meta: RefCell::new(EventMeta {
                event_type,
                bubbles: false,
                cancelable: false,
                initialized: true,
            }),
            composed: false,
            trusted,
            time_stamp: self.event_time(false),
            fields: RefCell::new(HashMap::default()),
            state: RefCell::new(DispatchState::default()),
        })
    }

    pub(super) fn new_event(
        &mut self,
        interface: &'static str,
        event_type: String,
        bubbles: bool,
        cancelable: bool,
        composed: bool,
        trusted: bool,
    ) -> Rc<EventRecord> {
        Rc::new(EventRecord {
            object: self.event_object(self.intrinsics.events.prototype(interface)),
            interface,
            meta: RefCell::new(EventMeta {
                event_type,
                bubbles,
                cancelable,
                initialized: true,
            }),
            composed,
            trusted,
            time_stamp: self.event_time(
                trusted
                    && matches!(
                        interface,
                        "PointerEvent" | "MouseEvent" | "KeyboardEvent" | "WheelEvent"
                    ),
            ),
            fields: RefCell::new(HashMap::default()),
            state: RefCell::new(DispatchState::default()),
        })
    }

    // a trusted event for something the host saw happen, with its usual interface and flags
    pub(super) fn host_event(
        &mut self,
        event_type: &str,
        fields: HostEventFields,
    ) -> Rc<EventRecord> {
        let (interface, bubbles, cancelable) = event_defaults(event_type);
        // what a user does reaches past a shadow root, what an element reports about itself stays
        let composed = matches!(
            interface,
            "ClipboardEvent"
                | "CompositionEvent"
                | "DragEvent"
                | "FocusEvent"
                | "InputEvent"
                | "KeyboardEvent"
                | "MouseEvent"
                | "PointerEvent"
                | "SubmitEvent"
                | "WheelEvent"
        );
        let event = self.new_event(
            interface,
            event_type.to_string(),
            bubbles,
            cancelable && !fields.inevitable,
            composed,
            true,
        );
        {
            let mut values = event.fields.borrow_mut();
            let mut set = |name: &str, value: Value| {
                values.insert(name.to_string(), value);
            };
            match interface {
                "KeyboardEvent" => {
                    let (code, repeat) = self
                        .key_detail
                        .clone()
                        .unwrap_or_else(|| (key_code_name(&fields.key), false));
                    let key_code = if event_type == "keypress" {
                        let typed = match fields.key.as_str() {
                            "Enter" => '\r',
                            key => key.chars().next().unwrap_or_default(),
                        };
                        set("charCode", Value::Number(f64::from(u32::from(typed))));
                        f64::from(u32::from(typed))
                    } else {
                        legacy_key_code(&fields.key, &code)
                    };
                    set("code", Value::String(code.into()));
                    set("key", Value::String(fields.key.clone().into()));
                    set("repeat", Value::Bool(repeat));
                    set("keyCode", Value::Number(key_code));
                    set("which", Value::Number(key_code));
                }
                "InputEvent" => {
                    set(
                        "data",
                        if fields.data.is_empty() {
                            Value::Null
                        } else {
                            Value::String(fields.data.clone().into())
                        },
                    );
                    set("inputType", Value::String(fields.input_type.into()));
                }
                "CompositionEvent" => set("data", Value::String(fields.data.clone().into())),
                "PointerEvent" | "MouseEvent" | "WheelEvent" | "DragEvent" => {
                    let pointer = self.pointer;
                    let scroll = (pointer.frame)
                        .and_then(|owner| self.frame_paint_root(owner))
                        .map_or_else(
                            || self.document_scroll_offset(),
                            |root| self.scroll_offset(root),
                        );
                    set("screenX", Value::Number(f64::from(pointer.page.0)));
                    set("screenY", Value::Number(f64::from(pointer.page.1)));
                    for name in ["clientX", "x", "offsetX"] {
                        set(name, Value::Number(f64::from(pointer.x)));
                    }
                    for name in ["clientY", "y", "offsetY"] {
                        set(name, Value::Number(f64::from(pointer.y)));
                    }
                    set("pageX", Value::Number(f64::from(pointer.x + scroll.0)));
                    set("pageY", Value::Number(f64::from(pointer.y + scroll.1)));
                    if matches!(event_type, "pointermove" | "mousemove") {
                        set("movementX", Value::Number(f64::from(pointer.movement.0)));
                        set("movementY", Value::Number(f64::from(pointer.movement.1)));
                    }
                    let button = match event_type {
                        "pointerdown" | "pointerup" | "mousedown" | "mouseup" | "auxclick"
                        | "contextmenu" => pointer.button,
                        // a pointer event with no button change reports -1
                        other if other.starts_with("pointer") => -1,
                        _ => 0,
                    };
                    set("button", Value::Number(f64::from(button)));
                    let which = match event_type {
                        "mousemove" if pointer.buttons == 0 => 0,
                        "mousemove" => pointer.button + 1,
                        _ => button + 1,
                    };
                    set("which", Value::Number(f64::from(which)));
                    set("buttons", Value::Number(f64::from(pointer.buttons)));
                    let detail = click_detail_for(event_type, self.click_detail);
                    set("detail", Value::Number(f64::from(detail)));
                    if interface == "PointerEvent" {
                        set("pointerId", Value::Number(1.0));
                        set("pointerType", Value::String("mouse".into()));
                        set(
                            "pressure",
                            Value::Number(if pointer.buttons == 0 { 0.0 } else { 0.5 }),
                        );
                        set("isPrimary", Value::Bool(true));
                    }
                    if interface == "WheelEvent" {
                        set("deltaX", Value::Number(f64::from(pointer.wheel_delta.0)));
                        set("deltaY", Value::Number(f64::from(pointer.wheel_delta.1)));
                        set("deltaZ", Value::Number(0.0));
                        set("deltaMode", Value::Number(0.0));
                        // a notch is 120 units of the wheel, which scroll 100 pixels
                        let units = |delta: f32| f64::from((-delta * 1.2).round()) + 0.0;
                        set("wheelDeltaX", Value::Number(units(pointer.wheel_delta.0)));
                        set("wheelDeltaY", Value::Number(units(pointer.wheel_delta.1)));
                    }
                }
                "TransitionEvent" | "AnimationEvent" => {
                    if let Some(motion) = &self.motion_detail {
                        let name = if interface == "TransitionEvent" {
                            "propertyName"
                        } else {
                            "animationName"
                        };
                        set(name, Value::String(motion.0.clone().into()));
                        set("elapsedTime", Value::Number(motion.1));
                    }
                }
                _ => {}
            }
            if matches!(
                interface,
                "KeyboardEvent" | "InputEvent" | "CompositionEvent"
            ) {
                set("isComposing", Value::Bool(self.composition.is_some()));
            }
            let modifiers = if matches!(
                interface,
                "PointerEvent" | "MouseEvent" | "WheelEvent" | "DragEvent"
            ) {
                self.pointer.modifiers
            } else {
                fields.modifiers
            };
            for (name, on) in [
                ("ctrlKey", modifiers.control),
                ("shiftKey", modifiers.shift),
                ("altKey", modifiers.alt),
                ("metaKey", modifiers.meta),
            ] {
                set(name, Value::Bool(on));
            }
            if !fields.ranges.is_empty() {
                set("targetRanges", Self::new_array(fields.ranges));
            }
            // a rejection event carries its promise and reason where others carry data and error
            let rejection = interface == "PromiseRejectionEvent";
            if let Some(value) = fields.value {
                let name = match interface {
                    "PromiseRejectionEvent" => "promise",
                    "ClipboardEvent" => "clipboardData",
                    "GamepadEvent" => "gamepad",
                    "DragEvent" | "InputEvent" => "dataTransfer",
                    _ => "data",
                };
                set(name, value);
            }
            if let Some(state) = fields.state {
                set("state", state);
            }
            if let Some(message) = fields.message {
                set("message", Value::String(message.into()));
            }
            if let Some(error) = fields.error {
                set(if rejection { "reason" } else { "error" }, error);
            }
            if let Some(place) = fields.place {
                set("filename", Value::String(place.url.into()));
                set("lineno", Value::Number(place.line as f64));
                set("colno", Value::Number(place.column as f64));
            }
            if let Some(related) = fields.related_target {
                set("relatedTarget", related);
            }
            if let Some(origin) = fields.origin {
                set("origin", Value::String(origin.into()));
            }
            if let Some(source) = fields.source {
                set("source", source);
            }
            if !fields.ports.is_empty() {
                set("ports", Self::frozen_array(fields.ports));
            }
            set("view", Value::Window);
        }
        event
    }

    pub(super) fn listener_target(&self, value: &Value) -> Option<ListenerTarget> {
        match value.resolve() {
            Value::Element(handle) => Some(ListenerTarget::Node(handle.id)),
            Value::Document => Some(ListenerTarget::Node(self.document_node())),
            Value::Window => Some(ListenerTarget::Window),
            Value::AbortSignal(signal) => {
                object_target(&signal.borrow().object).map(ListenerTarget::Object)
            }
            Value::Object(object) => match object.borrow().class {
                ObjectClass::EventTarget(id) => Some(ListenerTarget::Object(id)),
                ObjectClass::Offscreen(ref canvas) => Some(ListenerTarget::Object(canvas.target)),
                ObjectClass::WebCodecs(ref inner) => {
                    inner.event_target_id().map(ListenerTarget::Object)
                }
                ObjectClass::IndexedDb(ref item) => {
                    item.event_target_id().map(ListenerTarget::Object)
                }
                ObjectClass::Proxy(ref proxy) => self
                    .frame_target(&object, proxy)
                    .map(ListenerTarget::Object),
                _ => None,
            },
            _ => None,
        }
    }

    // the document a page's or an iframe's window shows
    fn shown_document(&self, target: ListenerTarget) -> Option<NodeId> {
        match target {
            ListenerTarget::Node(_) => None,
            ListenerTarget::Window => Some(self.document_node()),
            ListenerTarget::Object(id) => {
                let document = self.frame_by_target(id)?.document.as_ref()?;
                Some(document.id)
            }
        }
    }

    fn target_value(&self, target: ListenerTarget) -> Value {
        match target {
            ListenerTarget::Node(node) => self.node_value(node),
            ListenerTarget::Window => Value::Window,
            ListenerTarget::Object(id)
                if let Some(signal) = self.signals.get(&id).and_then(std::rc::Weak::upgrade) =>
            {
                Value::AbortSignal(signal)
            }
            ListenerTarget::Object(id) => self
                .frame_by_target(id)
                .map(|frame| frame.window.clone())
                .or_else(|| {
                    self.event_targets
                        .get(&id)
                        .and_then(super::object::ObjectWeak::upgrade)
                })
                .map_or(Value::Null, Value::Object),
        }
    }

    // a fresh object that can hold listeners, with the given prototype
    pub(super) fn new_event_target(&mut self, prototype: ObjectHandle) -> ObjectHandle {
        self.new_target_with_class(prototype, ObjectClass::EventTarget)
    }

    pub(super) fn new_target_with_class(
        &mut self,
        prototype: ObjectHandle,
        class: impl FnOnce(u32) -> ObjectClass,
    ) -> ObjectHandle {
        self.next_event_target += 1;
        let id = self.next_event_target;
        let object = new_object(JsObject::with_prototype(Some(prototype), class(id)));
        self.event_targets.insert(id, object.downgrade());
        object
    }

    pub(super) fn live_target(&self, id: u32) -> Option<ObjectHandle> {
        self.event_targets.get(&id)?.upgrade()
    }

    // forgets listeners of event target objects that script can no longer reach
    pub(super) fn prune_event_targets(&mut self) {
        if !super::heap::take_swept(self.heap_id) {
            return;
        }
        self.attribute_objects.borrow_mut().retain(|_, objects| {
            objects.retain(super::object::ObjectWeak::is_alive);
            !objects.is_empty()
        });
        let before = self.event_targets.len();
        self.event_targets.retain(|_, object| object.is_alive());
        if self.event_targets.len() == before {
            return;
        }
        let live = &self.event_targets;
        let alive = |target: &ListenerTarget| match target {
            ListenerTarget::Object(id) => live.contains_key(id),
            _ => true,
        };
        self.event_listeners.retain(|target, _| alive(target));
        self.event_handlers.retain(|(target, _), _| alive(target));
        self.signals.retain(|id, _| live.contains_key(id));
        self.xhr.retain(|id, _| live.contains_key(id));
        self.sockets.states.retain(|id, _| live.contains_key(id));
        self.notices.retain(|id| live.contains_key(id));
        self.animations.retain(|id| live.contains_key(&id));
        self.navigation.prune(|id| live.contains_key(id));
        self.ports.prune(|id| live.contains_key(id));
        self.channels.prune(|id| live.contains_key(id));
        self.prune_audio();
        self.prune_media_recorder();
        #[cfg(feature = "media")]
        self.prune_media_sources();
    }

    // the targets an event visits, innermost first; a composed event leaves a shadow tree
    // through its host, and the window follows a connected node
    fn event_path(
        &self,
        target: ListenerTarget,
        event_type: &str,
        composed: bool,
    ) -> Vec<ListenerTarget> {
        let node = match target {
            ListenerTarget::Node(node) => node,
            ListenerTarget::Object(_) => return self.object_event_path(target),
            ListenerTarget::Window => return vec![target],
        };
        let document = self.document.borrow();
        let boundary = (!composed && document.has_shadow_roots())
            .then(|| document.tree_root(node))
            .filter(|&root| document.shadow_host(root).is_some());
        let mut path = vec![ListenerTarget::Node(node)];
        let mut current = node;
        while Some(current) != boundary
            && let Some(next) = document.event_parent(current)
        {
            path.push(ListenerTarget::Node(next));
            current = next;
        }
        if current == document.root() && event_type != "load" {
            path.push(ListenerTarget::Window);
        } else if event_type != "load"
            && let Some(id) = self.frame_target_of_root(current)
        {
            path.push(ListenerTarget::Object(id));
        }
        path
    }

    // a database request's events go on to its transaction and that one's connection
    fn object_event_path(&self, target: ListenerTarget) -> Vec<ListenerTarget> {
        let mut path = vec![target];
        let mut current = self.target_value(target);
        while let Value::Object(object) = &current {
            let parent = match &object.borrow().class {
                ObjectClass::IndexedDb(item) => item.event_parent(),
                _ => None,
            };
            let Some(parent) = parent else {
                break;
            };
            current = Value::Object(parent);
            path.extend(self.listener_target(&current));
        }
        path
    }

    fn related_node(&self, event: &EventRecord) -> Option<NodeId> {
        if !self.document.borrow().has_shadow_roots() {
            return None;
        }
        match event.field("relatedTarget") {
            Some(Value::Element(related)) => Some(related.id),
            _ => None,
        }
    }

    fn stands_for(&self, event: &EventRecord, item: ListenerTarget) -> bool {
        let origin = event.state.borrow().origin;
        origin.is_some_and(|origin| ListenerTarget::Node(self.retarget(origin, item)) == item)
    }

    // the target as listeners at a node see it: a node inside a shadow tree they are not
    // part of shows up as its host
    pub(super) fn retarget(&self, origin: NodeId, listener: ListenerTarget) -> NodeId {
        let document = self.document.borrow();
        let mut target = origin;
        loop {
            let root = document.tree_root(target);
            let Some((host, _)) = document.shadow_host(root) else {
                return target;
            };
            let inside = match listener {
                ListenerTarget::Node(node) => {
                    let mut current = Some(node);
                    let mut found = false;
                    while let Some(candidate) = current {
                        if candidate == root {
                            found = true;
                            break;
                        }
                        current = document.event_parent(candidate);
                    }
                    found
                }
                _ => false,
            };
            if inside {
                return target;
            }
            target = host;
        }
    }

    fn listener_arguments(
        &mut self,
        method: &str,
        arguments: &[Value],
    ) -> Result<(String, Value), ScriptError> {
        let [event, callback, ..] = arguments else {
            return Err(self.type_error(format!(
                "Failed to execute '{method}' on 'EventTarget': 2 arguments required, but only {} present.",
                arguments.len()
            )));
        };
        Ok((self.coerce_string(event.clone())?, callback.resolve()))
    }

    pub(super) fn add_event_listener(
        &mut self,
        target: ListenerTarget,
        arguments: &[Value],
    ) -> Result<(), ScriptError> {
        let (event, callback) = self.listener_arguments("addEventListener", arguments)?;
        if matches!(callback, Value::Null | Value::Undefined) {
            return Ok(());
        }
        if is_primitive(&callback) {
            return Err(self.type_error(
                "Failed to execute 'addEventListener' on 'EventTarget': parameter 2 is not of type 'Object'.",
            ));
        }
        let (capture, once, passive, signal) = self.listener_flags(arguments.get(2))?;
        if self.detached_window(target).is_some() {
            return Ok(());
        }
        let passive = passive.unwrap_or_else(|| self.passive_unless_told(target, &event));
        if signal
            .as_ref()
            .is_some_and(|signal| signal.borrow().aborted)
        {
            return Ok(());
        }
        if event == "slotchange" {
            self.follow_slots();
        }
        let listeners = self.event_listeners.entry(target).or_default();
        let duplicate = listeners.iter().any(|listener| {
            listener.event == event
                && listener.capture == capture
                && listener
                    .callback
                    .as_ref()
                    .is_some_and(|existing| values_equal(existing, &callback))
        });
        if let ListenerTarget::Object(id) = target
            && !self.signals.contains_key(&id)
            && let Some(object) = self
                .event_targets
                .get(&id)
                .and_then(super::object::ObjectWeak::upgrade)
        {
            self.held_targets.insert(id, object);
        }
        let listeners = self.event_listeners.entry(target).or_default();
        if !duplicate {
            listeners.push(Listener {
                order: listener_order(),
                event,
                callback: Some(callback),
                capture,
                once,
                passive,
                signal,
                removed: Rc::new(Cell::new(false)),
            });
        }
        Ok(())
    }

    // a listener on the whole page that watches the user scroll does not hold it up
    fn passive_unless_told(&self, target: ListenerTarget, event: &str) -> bool {
        if !matches!(event, "wheel" | "mousewheel" | "touchstart" | "touchmove") {
            return false;
        }
        match target {
            ListenerTarget::Window => true,
            ListenerTarget::Node(node) => {
                let document = self.document.borrow();
                node == document.root()
                    || document.document_element() == Some(node)
                    || document.body() == Some(node)
            }
            ListenerTarget::Object(_) => false,
        }
    }

    // capture, once, passive if it says so, and signal from a boolean or an options object
    fn listener_flags(
        &mut self,
        options: Option<&Value>,
    ) -> Result<(bool, bool, Option<bool>, Option<AbortSignalHandle>), ScriptError> {
        let options = options.map(Value::resolve).unwrap_or(Value::Undefined);
        if is_primitive(&options) {
            return Ok((options.truthy(), false, None, None));
        }
        let flag = |runtime: &mut Self, name: &str| -> Result<bool, ScriptError> {
            Ok(runtime.get_property(&options, name)?.truthy())
        };
        let capture = flag(self, "capture")?;
        let once = flag(self, "once")?;
        let passive = match self.get_property(&options, "passive")? {
            Value::Undefined => None,
            value => Some(value.truthy()),
        };
        let signal = match self.get_property(&options, "signal")? {
            Value::Undefined => None,
            Value::AbortSignal(signal) => Some(signal),
            _ => {
                return Err(self.type_error(
                    "Failed to execute 'addEventListener' on 'EventTarget': member signal is not of type 'AbortSignal'.",
                ));
            }
        };
        Ok((capture, once, passive, signal))
    }

    pub(super) fn remove_event_listener(
        &mut self,
        target: ListenerTarget,
        arguments: &[Value],
    ) -> Result<(), ScriptError> {
        let (event, callback) = self.listener_arguments("removeEventListener", arguments)?;
        let capture = match arguments.get(2).map(Value::resolve) {
            Some(options) if !is_primitive(&options) => {
                self.get_property(&options, "capture")?.truthy()
            }
            Some(flag) => flag.truthy(),
            None => false,
        };
        if let Some(listeners) = self.event_listeners.get_mut(&target) {
            listeners.retain(|listener| {
                let matches = listener.event == event
                    && listener.capture == capture
                    && listener
                        .callback
                        .as_ref()
                        .is_some_and(|existing| values_equal(existing, &callback));
                if matches {
                    listener.removed.set(true);
                }
                !matches
            });
        }
        if let ListenerTarget::Object(id) = target
            && !self.has_listeners(target)
        {
            self.held_targets.remove(&id);
        }
        Ok(())
    }

    // completes the first part of a page's loading, once its scripts have run: the document
    // turns interactive and announces that its content is there, and the end of loading is
    // put behind the image deliveries and timers already waiting
    pub(crate) fn finish_parsing(&mut self) -> Result<(), ScriptError> {
        let _heap = super::heap::enter(self.heap_id);
        let document = self.document_node();
        self.become_interactive()?;
        self.load_times.content_start = self.load_times.interactive.max(self.clock as f64);
        self.note_load_times();
        self.dispatch_event(document, "DOMContentLoaded")?;
        if let Some(watch) = &mut self.navigation_watch {
            watch.parsed();
        }
        self.drain_microtasks()?;
        self.load_times.content_end = self.load_times.content_start.max(self.clock as f64);
        self.note_load_times();
        self.start_worker_messages()?;
        Ok(())
    }

    pub(crate) fn schedule_page_load(&mut self) -> Result<(), ScriptError> {
        let _heap = super::heap::enter(self.heap_id);
        // with nothing due there is nothing for the end of loading to come after
        if !self.tasks.iter().any(|task| task.due <= self.clock) {
            self.finish_loading()?;
            self.drain_microtasks()?;
        } else {
            self.schedule_native_task(Native::PageLoad);
        }
        Ok(())
    }

    // the parser is done, before the deferred and module scripts run
    pub(crate) fn become_interactive(&mut self) -> Result<(), ScriptError> {
        if self.ready_state.get() != "loading" {
            return Ok(());
        }
        let _heap = super::heap::enter(self.heap_id);
        let document = self.document_node();
        self.ready_state.set("interactive");
        // never before the response that performance.timing places at 2 ms
        self.load_times.interactive = (self.clock as f64).max(3.0);
        self.note_load_times();
        self.dispatch_event(document, "readystatechange")?;
        self.run_content_scripts(crate::ScriptTiming::End);
        self.drain_microtasks()
    }

    pub(super) fn finish_loading(&mut self) -> Result<Value, ScriptError> {
        self.start_smil();
        // a script, sheet or image that began to load while this waited is waited for in turn
        let loading = self.tasks.iter().any(|task| {
            matches!(&task.callback, Value::Builtin(builtin)
            if matches!(builtin.as_ref(), Builtin::Native(native)
                if matches!(
                    &**native,
                    Native::ScriptElement(_)
                        | Native::AsyncScript(_)
                        | Native::LinkElement(..)
                        | Native::ParsedLink(..)
                        | Native::Frame(
                            super::frames::FrameMethod::Load(..)
                                | super::frames::FrameMethod::Loaded(..)
                                | super::frames::FrameMethod::Fetch(..)
                        )
                        | Native::ImageDeliver(..)
                )))
        });
        if loading {
            self.schedule_native_task(Native::PageLoad);
            return Ok(Value::Undefined);
        }
        // what is waited for calls for the event again once it is there
        if self.page_load_waits() {
            self.load_held = true;
            return Ok(Value::Undefined);
        }
        if !self.location.borrow().fragment().is_empty() {
            self.scroll_to_fragment()?;
        }
        let document = self.document_node();
        self.ready_state.set("complete");
        let complete = (self.clock as f64).max(self.load_times.content_end + 1.0);
        self.load_times.complete = complete;
        self.note_load_times();
        self.dispatch_event(document, "readystatechange")?;
        self.load_times.load_start = complete;
        self.note_load_times();
        self.fire(ListenerTarget::Window, "load", HostEventFields::default())?;
        if let Some(watch) = &mut self.navigation_watch {
            watch.completed();
        }
        self.load_times.load_end = complete.max(self.clock as f64);
        self.note_load_times();
        self.fire(
            ListenerTarget::Window,
            "pageshow",
            HostEventFields::default(),
        )?;
        if let Some(entry) = self.navigation_entry() {
            self.notify_perf_observers(&entry);
        }
        self.schedule_refresh();
        if std::mem::take(&mut self.print_once_loaded) {
            self.print_window(None)?;
        }
        Ok(Value::Undefined)
    }

    // the window whose handlers a body element's on* members stand for
    fn body_window(&self, target: ListenerTarget, event: &str) -> Option<ListenerTarget> {
        let ListenerTarget::Node(node) = target else {
            return None;
        };
        if !BODY_SETS_ON_WINDOW.contains(&event) {
            return None;
        }
        let root = {
            let document = self.document.borrow();
            let body = super::interfaces::interface_of(&document, node) == "HTMLBodyElement";
            body.then(|| document.tree_root(node))?
        };
        if let Some(id) = self.frame_target_of_root(root) {
            return Some(ListenerTarget::Object(id));
        }
        // a parsed document has no window
        let parsed = matches!(self.document.borrow().kind(root), Some(NodeKind::Document));
        (!parsed || root == self.document_node()).then_some(ListenerTarget::Window)
    }

    // an on* member as script reads it
    pub(super) fn handler_member(&mut self, target: ListenerTarget, event: &str) -> Value {
        let target = self.body_window(target, event).unwrap_or(target);
        self.event_handler(target, event)
    }

    // an on* member as script sets it
    pub(super) fn set_handler_member(
        &mut self,
        target: ListenerTarget,
        event: &str,
        value: Value,
    ) -> Result<(), ScriptError> {
        let Some(window) = self.body_window(target, event) else {
            self.set_event_handler(target, event, value);
            return Ok(());
        };
        let window = self.target_value(window);
        let value = if is_primitive(&value) {
            Value::Null
        } else {
            value
        };
        self.with_realm(0, |runtime| {
            runtime.set_property(&window, &format!("on{event}"), value, false)
        })
    }

    // the on* handler of a node or the window; a node without a script-set handler falls back
    // to its inline attribute
    pub(super) fn event_handler(&mut self, target: ListenerTarget, event: &str) -> Value {
        let node = match target {
            ListenerTarget::Window => {
                let set = self.page_global().borrow().handler(&format!("on{event}"));
                if set.is_some()
                    || !BODY_SETS_ON_WINDOW.contains(&event)
                    || self
                        .event_handlers
                        .contains_key(&(target, event.to_string()))
                {
                    return set.unwrap_or(Value::Null);
                }
                let body = self.document.borrow().body();
                return body
                    .and_then(|body| self.attribute_handler(body, event))
                    .unwrap_or(Value::Null);
            }
            // heard at the window
            ListenerTarget::Node(_) if self.body_window(target, event).is_some() => {
                return Value::Null;
            }
            ListenerTarget::Node(node) => Some(node),
            ListenerTarget::Object(id) => {
                let frame = self.frame_by_target(id).is_some();
                let key = if frame {
                    format!("on{event}")
                } else {
                    handlers::handler_key(event)
                };
                let handler = self
                    .event_targets
                    .get(&id)
                    .and_then(super::object::ObjectWeak::upgrade)
                    .and_then(|object| object.borrow().get(&key).cloned())
                    .unwrap_or(Value::Null);
                if !is_primitive(&handler) {
                    return handler;
                }
                if !frame || !BODY_SETS_ON_WINDOW.contains(&event) {
                    return Value::Null;
                }
                return self
                    .frame_body(id)
                    .and_then(|body| self.attribute_handler(body, event))
                    .unwrap_or(Value::Null);
            }
        };
        if let Some(handler) = self.event_handlers.get(&(target, event.to_string())) {
            return handler.clone();
        }
        node.and_then(|node| self.attribute_handler(node, event))
            .unwrap_or(Value::Null)
    }

    // the nodes whose listeners could call off what a wheel over them does, none when the
    // window's could
    pub(crate) fn wheel_refusers(&self) -> Option<Vec<NodeId>> {
        self.event_listeners
            .iter()
            .chain(
                self.content_worlds
                    .iter()
                    .flat_map(|world| &world.runtime.event_listeners),
            )
            .filter(|(_, listeners)| {
                (listeners.iter()).any(|listener| listener.event == "wheel" && !listener.passive)
            })
            .filter_map(|(target, _)| match target {
                ListenerTarget::Node(node) => Some(Some(*node)),
                ListenerTarget::Window => Some(None),
                // a frame is asked about its own wheels
                ListenerTarget::Object(_) => None,
            })
            .collect()
    }

    // an image load stops at the document and only reaches ancestors during capture
    pub(super) fn observes_image_load(&self, node: NodeId) -> bool {
        let document = self.document.borrow();
        if !self.content_worlds.is_empty()
            || document.has_shadow_roots()
            || self.frame_of_node(node).is_some()
            || self.has_handler(ListenerTarget::Node(node), "load")
        {
            return true;
        }
        std::iter::once(node)
            .chain(document.event_ancestors(node))
            .any(|item| {
                self.event_listeners
                    .get(&ListenerTarget::Node(item))
                    .is_some_and(|listeners| {
                        listeners.iter().any(|listener| {
                            listener.event == "load" && (item == node || listener.capture)
                        })
                    })
            })
    }

    // whether script added a listener to the target, its on* handlers aside
    pub(super) fn window_listens(&self, event: &str) -> bool {
        self.event_listeners
            .get(&ListenerTarget::Window)
            .is_some_and(|listeners| {
                (listeners.iter())
                    .any(|listener| listener.event == event && listener.callback.is_some())
            })
    }

    pub(super) fn has_listeners(&self, target: ListenerTarget) -> bool {
        self.event_listeners
            .get(&target)
            .is_some_and(|listeners| listeners.iter().any(|listener| listener.callback.is_some()))
    }

    pub(super) fn set_event_handler(&mut self, target: ListenerTarget, event: &str, value: Value) {
        if let (ListenerTarget::Object(id), "message") = (target, event) {
            self.start_port(id);
            if (self.service_workers.as_ref())
                .is_some_and(|container| object_target(container) == Some(id))
                && let Err(error) = self.start_worker_messages()
            {
                self.report_exception(error);
            }
        }
        let cleared = is_primitive(&value);
        let value = if cleared { Value::Null } else { value };
        let had = match target {
            // kept on the object, so a handler that closes over its target can be collected
            ListenerTarget::Object(id) => {
                let Some(object) = self
                    .event_targets
                    .get(&id)
                    .and_then(super::object::ObjectWeak::upgrade)
                else {
                    return;
                };
                // a channel hears others for as long as something listens, held by script or not
                if !cleared && event == "message" && self.channels.is_open(id) {
                    self.held_targets.insert(id, object.clone());
                }
                let key = handlers::handler_key(event);
                let mut object = object.borrow_mut();
                let had = object.get(&key).is_some_and(|value| !is_primitive(value));
                object.define(key, Property::hidden(value));
                had
            }
            _ => {
                let had = self.has_handler(target, event);
                self.event_handlers
                    .insert((target, event.to_string()), value);
                had
            }
        };
        self.place_handler(target, event, had, !cleared);
    }

    // whether a node or the window has a handler, set by script or by an attribute; a null
    // that script set stands in the attribute's way
    pub(super) fn has_handler(&self, target: ListenerTarget, event: &str) -> bool {
        if target == ListenerTarget::Window
            && self
                .page_global()
                .borrow()
                .handler(&format!("on{event}"))
                .is_some()
        {
            return true;
        }
        if let Some(handler) = self.event_handlers.get(&(target, event.to_string())) {
            return !is_primitive(handler);
        }
        if self.is_content_script {
            return false;
        }
        let document = self.document.borrow();
        let node = match target {
            ListenerTarget::Node(node) => Some(node),
            _ => document
                .body()
                .filter(|_| BODY_SETS_ON_WINDOW.contains(&event)),
        };
        node.is_some_and(|node| document.attribute(node, &format!("on{event}")).is_some())
    }

    // a handler runs where it was first set among the listeners, and loses its place once cleared
    fn place_handler(&mut self, target: ListenerTarget, event: &str, had: bool, has: bool) {
        if !has {
            if let Some(listeners) = self.event_listeners.get_mut(&target) {
                listeners.retain(|listener| {
                    let slot = listener.callback.is_none() && listener.event == event;
                    if slot {
                        listener.removed.set(true);
                    }
                    !slot
                });
            }
            return;
        }
        if event == "slotchange" {
            self.follow_slots();
        }
        if !had {
            let passive = self.passive_unless_told(target, event);
            self.event_listeners
                .entry(target)
                .or_default()
                .push(Listener {
                    order: listener_order(),
                    event: event.to_string(),
                    callback: None,
                    capture: false,
                    once: false,
                    passive,
                    signal: None,
                    removed: Rc::new(Cell::new(false)),
                });
        }
    }

    // script is about to give the page's window an on* member
    pub(super) fn window_handler_set(&mut self, event: &str, value: &Value) {
        let target = ListenerTarget::Window;
        let had = self.has_handler(target, event);
        let has = !is_primitive(value);
        if has {
            self.event_handlers.remove(&(target, event.to_string()));
        } else {
            self.event_handlers
                .insert((target, event.to_string()), Value::Null);
        }
        self.place_handler(target, event, had, has);
    }

    // an on* attribute that is set or taken out replaces the handler script gave
    pub(super) fn with_handler_attribute(
        &mut self,
        node: NodeId,
        name: &str,
        has: bool,
        change: impl FnOnce(&mut Self) -> bool,
    ) -> bool {
        if self.is_content_script {
            return change(self);
        }
        let event = name
            .get(..2)
            .filter(|on| on.eq_ignore_ascii_case("on"))
            .map(|_| name[2..].to_ascii_lowercase());
        let Some(event) = event else {
            return change(self);
        };
        let target = match self.body_window(ListenerTarget::Node(node), &event) {
            None => ListenerTarget::Node(node),
            Some(ListenerTarget::Window) if self.document.borrow().body() == Some(node) => {
                ListenerTarget::Window
            }
            Some(_) => return change(self),
        };
        let had = self.has_handler(target, &event);
        let changed = change(self);
        if has || changed {
            self.event_handlers.remove(&(target, event.clone()));
            if target == ListenerTarget::Window {
                self.page_global()
                    .borrow_mut()
                    .clear_handler(&format!("on{event}"));
            }
            self.place_handler(target, &event, had, has);
        }
        changed
    }

    // a handler from an inline on* attribute, compiled once per source text
    fn attribute_handler(&mut self, node: NodeId, event: &str) -> Option<Value> {
        if self.is_content_script {
            return None;
        }
        let source = self
            .document
            .borrow()
            .attribute(node, &format!("on{event}"))?
            .to_string();
        let key = (node, event.to_string());
        if let Some((cached, handler)) = self.attribute_handlers.get(&key)
            && *cached == source
        {
            return (!matches!(handler, Value::Undefined)).then(|| handler.clone());
        }
        let realm = self.node_realm(node)?;
        let check = self.script_policies(node).inline(
            crate::csp::Directive::ScriptAttr,
            &source,
            crate::csp::Initiator::default(),
        );
        if !self.permits(check) {
            // refused once per source text, as it would compile once
            self.attribute_handlers
                .insert(key, (source, Value::Undefined));
            return None;
        }
        let parameters = if event == "error"
            && self
                .body_window(ListenerTarget::Node(node), event)
                .is_some()
        {
            "event, source, lineno, colno, error"
        } else {
            "event"
        };
        // the names in a handler are looked for in its element, the form that belongs to it and
        // its document before the window
        let mut scopes = Vec::new();
        let root = self.document.borrow().tree_root(node);
        if matches!(self.document.borrow().kind(root), Some(NodeKind::Document)) {
            scopes.push(self.node_value(root));
        }
        scopes.extend(self.form_of(node).map(|form| self.node_value(form)));
        scopes.push(self.node_value(node));
        let compiled = self.with_realm(realm, |runtime| {
            runtime.compile_handler_text(event, parameters, &source, scopes)
        });
        match compiled {
            Ok(handler) => {
                self.attribute_handlers
                    .insert(key, (source, handler.clone()));
                Some(handler)
            }
            Err(error) => {
                self.report_exception(error);
                None
            }
        }
    }

    fn compile_handler_text(
        &mut self,
        event: &str,
        parameters: &str,
        source: &str,
        scopes: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        // what does not read as the body of a function must not close the one around it
        self.compile_function_text(parameters, source)?;
        let names: Vec<String> = (0..scopes.len()).map(|scope| format!("s{scope}")).collect();
        let within: String = names.iter().map(|name| format!("with ({name}) ")).collect();
        let maker = self.compile_function_text(
            &names.join(", "),
            &format!("{within}return function on{event}({parameters}) {{\n{source}\n}}"),
        )?;
        self.call_function(maker, Value::Undefined, scopes)
    }

    // only plain data crosses heaps. nodes and the event itself get this world's wrappers
    fn project_event(
        &mut self,
        source: &EventRecord,
        path: &[ListenerTarget],
        payload: Option<(&str, &CloneValue)>,
    ) -> Rc<EventRecord> {
        let meta = source.meta.borrow();
        let mut event = self.new_event(
            source.interface,
            meta.event_type.clone(),
            meta.bubbles,
            meta.cancelable,
            source.composed,
            source.trusted,
        );
        Rc::get_mut(&mut event)
            .expect("a new event is unshared")
            .time_stamp = source.time_stamp;
        for (name, value) in source.fields.borrow().iter() {
            if let Some((field, data)) = payload
                && name == field
            {
                event.set_field(name, data.clone().into_value().unwrap_or(Value::Null));
                continue;
            }
            if source.trusted && source.interface == "PopStateEvent" && name == "state" {
                event.set_field(name, self.history.borrow().state.clone());
                continue;
            }
            let projected = match value {
                Value::Undefined
                | Value::Null
                | Value::Bool(_)
                | Value::Number(_)
                | Value::String(_)
                | Value::BigInt(_)
                | Value::Window
                | Value::Document => value.clone(),
                Value::Element(node)
                    if self.document.borrow().shadow_including_root(node.id)
                        == self.document_node() =>
                {
                    self.node_value(node.id)
                }
                _ => continue,
            };
            event.set_field(name, projected);
        }
        {
            let mut state = event.state.borrow_mut();
            let original = source.state.borrow();
            state.dispatching = true;
            state.origin = original.origin;
            state.target = Some(match &original.target {
                Some(Value::Document) => Value::Document,
                Some(Value::Element(node)) if self.shown_document(path[0]) == Some(node.id) => {
                    self.node_value(node.id)
                }
                _ => self.target_value(path[0]),
            });
            state.path = path.iter().map(|&item| self.target_value(item)).collect();
        }
        event
    }

    // runs an event through its path; listener errors are reported, not thrown
    pub(super) fn dispatch(
        &mut self,
        event: &Rc<EventRecord>,
        target: ListenerTarget,
    ) -> Result<bool, ScriptError> {
        let _heap = super::heap::enter(self.heap_id);
        let event_type = event.event_type();
        let mut path = self.event_path(target, &event_type, event.composed);
        if let ListenerTarget::Node(node) = target
            && let Some(related) = self.related_node(event)
        {
            // a move between two nodes of one shadow tree is nothing to those outside it
            let same = path.iter().position(|&item| {
                let shown = self.retarget(node, item);
                shown == self.retarget(related, item) && (shown != node || related != node)
            });
            path.truncate(same.unwrap_or(path.len()));
        }
        if path.is_empty() {
            return Ok(false);
        }
        {
            let mut state = event.state.borrow_mut();
            state.dispatching = true;
            state.origin = match target {
                ListenerTarget::Node(node) if self.document.borrow().has_shadow_roots() => {
                    Some(node)
                }
                _ => None,
            };
            state.target = Some(match self.shown_document(target) {
                Some(root) if event.trusted && ABOUT_THE_DOCUMENT.contains(&&*event_type) => {
                    self.node_value(root)
                }
                _ => self.target_value(target),
            });
            state.path = path.iter().map(|&item| self.target_value(item)).collect();
        }
        let mut projected = Vec::new();
        let in_world = |item: ListenerTarget, window: Option<u32>| match (item, window) {
            (ListenerTarget::Object(_), Some(id)) => ListenerTarget::Object(id),
            _ => item,
        };
        if !self.content_worlds.is_empty() {
            let frame = match target {
                ListenerTarget::Node(node) => self.frame_of_node(node),
                ListenerTarget::Window => None,
                ListenerTarget::Object(id) => {
                    self.frame_windows.iter().find_map(|(&owner, frame)| {
                        (frame.target == id && frame.document.is_some()).then_some(owner)
                    })
                }
            };
            let field = match event.interface {
                "CustomEvent" => Some("detail"),
                "MessageEvent" => Some("data"),
                _ => None,
            };
            let mut payload = None;
            let source = if event.trusted
                && event.interface == "MessageEvent"
                && let Some(Value::Object(window)) = event.field("source")
            {
                self.frame_windows
                    .values()
                    .find(|f| f.window == window)
                    .map(|f| &f.link)
            } else {
                None
            };
            for (index, world) in self.content_worlds.iter_mut().enumerate() {
                let runtime = &mut world.runtime;
                let window = match frame {
                    Some(owner) => {
                        let Some(local) = runtime.frame_windows.get(&owner) else {
                            continue;
                        };
                        Some(local.target)
                    }
                    None if matches!(target, ListenerTarget::Object(_)) => continue,
                    None => None,
                };
                let _heap = super::heap::enter(runtime.heap_id);
                runtime.ready_state.set(self.ready_state.get());
                let local_path;
                let path = if window.is_some() {
                    local_path = path
                        .iter()
                        .map(|&item| in_world(item, window))
                        .collect::<Vec<_>>();
                    &local_path
                } else {
                    &path
                };
                if !path.iter().any(|item| {
                    runtime.event_listeners.get(item).is_some_and(|listeners| {
                        listeners
                            .iter()
                            .any(|listener| listener.event == event_type)
                    }) || runtime.has_handler(*item, &event_type)
                }) {
                    continue;
                }
                // snapshot once on the page heap, then give each listening world its own copy
                if payload.is_none()
                    && let Some(name) = field
                {
                    let _page = super::heap::enter(self.heap_id);
                    let context = CloneContext {
                        target: CloneTarget::ExtensionEvent,
                        ..CloneContext::new(MAX_CLONE_BYTES)
                    };
                    let value = event.field(name).unwrap_or(Value::Null);
                    payload = Some(clone_in(&value, context).unwrap_or(CloneValue::Null));
                }
                let copy = runtime.project_event(event, path, field.zip(payload.as_ref()));
                if let Some(link) = source {
                    copy.set_field("source", runtime.window_of(link));
                }
                let base = runtime.temp_roots.len();
                runtime.temp_roots.push(Value::Event(copy.clone()));
                projected.push((index, copy, base, window));
            }
        }
        let inhibit_gc = event.interface == "MediaQueryListEvent";
        if inhibit_gc {
            self.gc_inhibit += 1;
        }
        let root_base = self.temp_roots.len();
        self.temp_roots.push(Value::Event(event.clone()));
        let activation = self.activation_target(event, target, &path);
        let toggled = activation.and_then(|node| self.pre_activate(node));
        let mut invoked = false;
        let outcome = (|| -> Result<bool, ScriptError> {
            // a host is the target too for an event from inside its shadow tree
            let stops = path
                .iter()
                .map(|&item| (item, item == target || self.stands_for(event, item)))
                .collect::<Vec<_>>();
            // one path and one activation, with cancellation visible at each stop
            let mut order = Vec::new();
            let mut invoke = |item, phase, capture| -> Result<bool, ScriptError> {
                if projected.is_empty() {
                    return self.invoke_listeners(
                        event,
                        item,
                        phase,
                        capture,
                        &event_type,
                        0..=u64::MAX,
                    );
                }
                // snapshot only registration numbers, keeping callbacks in their own heaps
                order.clear();
                if !capture {
                    order.push((0, None));
                }
                let mut collect = |runtime: &Self, world, item| {
                    if let Some(listeners) = runtime.event_listeners.get(&item) {
                        order.extend(
                            listeners
                                .iter()
                                .filter(|listener| {
                                    listener.event == event_type && listener.capture == capture
                                })
                                .map(|listener| (listener.order, world)),
                        );
                    }
                };
                collect(self, None, item);
                for (slot, (index, _, _, window)) in projected.iter().enumerate() {
                    collect(
                        &self.content_worlds[*index].runtime,
                        Some(slot),
                        in_world(item, *window),
                    );
                }
                order.sort_unstable_by_key(|entry| entry.0);
                let mut heard = false;
                for group in order.chunk_by(|a, b| a.1 == b.1) {
                    if event.state.borrow().stop_immediate {
                        break;
                    }
                    let orders = group[0].0..=group[group.len() - 1].0;
                    let Some(slot) = group[0].1 else {
                        heard |= self.invoke_listeners(
                            event,
                            item,
                            phase,
                            capture,
                            &event_type,
                            orders,
                        )?;
                        continue;
                    };
                    let (index, copy, _, window) = &projected[slot];
                    let runtime = &mut self.content_worlds[*index].runtime;
                    let _heap = super::heap::enter(runtime.heap_id);
                    {
                        let source = event.state.borrow();
                        let mut state = copy.state.borrow_mut();
                        state.stop = source.stop;
                        state.canceled = source.canceled;
                    }
                    match runtime.invoke_listeners(
                        copy,
                        in_world(item, *window),
                        phase,
                        capture,
                        &event_type,
                        orders,
                    ) {
                        Ok(invoked) => heard |= invoked,
                        Err(error) => runtime.report_exception(error),
                    }
                    drop(_heap);
                    self.take_content_navigation(*index)?;
                    let mut state = event.state.borrow_mut();
                    let other = copy.state.borrow();
                    state.canceled |= other.canceled;
                    state.stop |= other.stop;
                    state.stop_immediate |= other.stop_immediate;
                }
                Ok(heard)
            };
            for &(item, targeted) in stops.iter().rev() {
                if event.state.borrow().stop {
                    break;
                }
                let phase = if targeted { 2 } else { 1 };
                invoked |= invoke(item, phase, true)?;
            }
            let bubbles = event.meta.borrow().bubbles;
            for &(item, targeted) in &stops {
                if event.state.borrow().stop {
                    break;
                }
                if targeted || bubbles {
                    let phase = if targeted { 2 } else { 3 };
                    invoked |= invoke(item, phase, false)?;
                }
            }
            Ok(invoked)
        })();
        if inhibit_gc {
            self.gc_inhibit -= 1;
        }
        event.finish_dispatch();
        if !self.smil.is_empty()
            && let ListenerTarget::Node(node) = target
        {
            self.note_smil_event(node, &event_type);
        }
        for (index, copy, base, _) in projected {
            let runtime = &mut self.content_worlds[index].runtime;
            let _heap = super::heap::enter(runtime.heap_id);
            copy.state.borrow_mut().canceled = event.canceled();
            copy.finish_dispatch();
            runtime.temp_roots.truncate(base);
        }
        let outcome = outcome.and_then(|invoked| {
            let (Some(node), ListenerTarget::Node(target)) = (activation, target) else {
                return Ok(invoked);
            };
            if event.canceled() {
                if let Some(toggled) = &toggled {
                    self.undo_pre_activation(node, toggled);
                }
                return Ok(invoked);
            }
            if self.is_leaving() {
                return Ok(invoked);
            }
            Ok(self.activate(node, target, toggled.as_ref(), event)? || invoked)
        });
        self.temp_roots.truncate(root_base);
        outcome
    }

    // the capturing or non-capturing listeners of one target, with the event in phase 1
    // (capturing), 2 (at target) or 3 (bubbling)
    // an event of the engine's own that nothing listens for is told once more under the name it had
    // while it was webkit's alone
    fn invoke_listeners(
        &mut self,
        event: &Rc<EventRecord>,
        target: ListenerTarget,
        phase: u8,
        capture: bool,
        event_type: &str,
        orders: std::ops::RangeInclusive<u64>,
    ) -> Result<bool, ScriptError> {
        let invoked =
            self.invoke_listeners_for(event, target, phase, capture, event_type, orders.clone())?;
        let old = PREFIXED_EVENTS.iter().find(|(name, _)| *name == event_type);
        let Some((_, old)) = old.filter(|_| !invoked && event.trusted) else {
            return Ok(invoked);
        };
        let name = std::mem::replace(&mut event.meta.borrow_mut().event_type, (*old).to_string());
        let heard = self.invoke_listeners_for(event, target, phase, capture, old, orders);
        event.meta.borrow_mut().event_type = name;
        heard
    }

    fn invoke_listeners_for(
        &mut self,
        event: &Rc<EventRecord>,
        target: ListenerTarget,
        phase: u8,
        capture: bool,
        event_type: &str,
        orders: std::ops::RangeInclusive<u64>,
    ) -> Result<bool, ScriptError> {
        let current = self.target_value(target);
        let origin = event.state.borrow().origin;
        let retargeted = origin.map(|origin| self.node_value(self.retarget(origin, target)));
        if let Some(related) = self.related_node(event) {
            let related = self.node_value(self.retarget(related, target));
            event.set_field("relatedTarget", related);
        }
        {
            let mut state = event.state.borrow_mut();
            state.phase = phase;
            state.current_target = Some(current.clone());
            if let Some(retargeted) = retargeted {
                state.target = Some(retargeted);
            }
        }
        let mut invoked = false;
        let handler_kind = if event.interface == "ErrorEvent"
            && match target {
                ListenerTarget::Window => true,
                ListenerTarget::Node(_) => false,
                ListenerTarget::Object(id) => self.frame_by_target(id).is_some(),
            } {
            CallbackKind::ErrorHandler
        } else {
            CallbackKind::Handler
        };
        // a handler from markup, or a frame window's, has no place among the listeners and runs
        // ahead of them
        let implicit = !capture
            && *orders.start() == 0
            && match target {
                ListenerTarget::Object(id) => self.frame_by_target(id).is_some(),
                _ => !self.event_listeners.get(&target).is_some_and(|listeners| {
                    listeners
                        .iter()
                        .any(|listener| listener.callback.is_none() && listener.event == event_type)
                }),
            };
        if implicit {
            let handler = self.event_handler(target, event_type);
            if !matches!(handler, Value::Null) {
                invoked = true;
                self.call_listener(event, target, &handler, &current, handler_kind)?;
                if event.state.borrow().stop_immediate {
                    return Ok(true);
                }
            }
        }
        let snapshot = self
            .event_listeners
            .get(&target)
            .map(|listeners| {
                let start = if *orders.start() == 0 {
                    0
                } else {
                    listeners.partition_point(|listener| listener.order < *orders.start())
                };
                listeners[start..]
                    .iter()
                    .take_while(|listener| listener.order <= *orders.end())
                    .filter(|listener| listener.event == event_type && listener.capture == capture)
                    .map(|listener| {
                        (
                            listener.callback.clone(),
                            listener.once,
                            listener.passive,
                            listener.removed.clone(),
                        )
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let root_base = self.temp_roots.len();
        self.temp_roots.push(current.clone());
        self.temp_roots
            .extend(snapshot.iter().filter_map(|(cb, ..)| cb.clone()));
        let mut outcome = Ok(invoked);
        for (callback, once, passive, removed) in snapshot {
            if removed.get() {
                continue;
            }
            if once {
                removed.set(true);
                if let Some(listeners) = self.event_listeners.get_mut(&target) {
                    listeners.retain(|listener| !Rc::ptr_eq(&listener.removed, &removed));
                }
            }
            let (callback, handler) = match callback {
                Some(callback) => (callback, false),
                None => (self.event_handler(target, event_type), true),
            };
            if matches!(callback, Value::Null | Value::Undefined) {
                continue;
            }
            invoked = true;
            event.state.borrow_mut().passive = passive;
            let kind = if handler {
                handler_kind
            } else {
                CallbackKind::Listener
            };
            let step = self.call_listener(event, target, &callback, &current, kind);
            event.state.borrow_mut().passive = false;
            if let Err(error) = step {
                outcome = Err(error);
                break;
            }
            if event.state.borrow().stop_immediate {
                break;
            }
        }
        self.temp_roots.truncate(root_base);
        outcome.map(|_| invoked)
    }

    // window.event answers with the event while its listener runs, except for one in a shadow tree
    fn call_listener(
        &mut self,
        event: &Rc<EventRecord>,
        target: ListenerTarget,
        callback: &Value,
        current: &Value,
        kind: CallbackKind,
    ) -> Result<(), ScriptError> {
        let shadowed = matches!(target, ListenerTarget::Node(node) if {
            let document = self.document.borrow();
            document.has_shadow_roots() && document.shadow_host(document.tree_root(node)).is_some()
        });
        if shadowed || self.worker_sender.is_some() {
            return self.run_listener(event, callback, current, kind);
        }
        let realm = match callback {
            Value::Object(object) if !is_callable(callback) => self.object_realm(object),
            _ => self.get_function_realm(callback).unwrap_or(0),
        };
        self.current_events.push((realm, event.clone()));
        let outcome = self.run_listener(event, callback, current, kind);
        self.current_events.pop();
        outcome
    }

    pub(super) fn current_event(&self, realm: u16) -> Value {
        self.current_events
            .iter()
            .rev()
            .find(|(shown, _)| *shown == realm)
            .map_or(Value::Undefined, |(_, event)| Value::Event(event.clone()))
    }

    fn run_listener(
        &mut self,
        event: &Rc<EventRecord>,
        callback: &Value,
        current: &Value,
        kind: CallbackKind,
    ) -> Result<(), ScriptError> {
        let argument = Value::Event(event.clone());
        let prev_gc = self.gc_safepoint_allowed;
        self.gc_safepoint_allowed = self.outermost();
        let outcome = if kind == CallbackKind::ErrorHandler && is_callable(callback) {
            let field = |name: &str, fallback: Value| event.field(name).unwrap_or(fallback);
            let arguments = vec![
                field("message", Value::String("".into())),
                field("filename", Value::String("".into())),
                field("lineno", Value::Number(0.0)),
                field("colno", Value::Number(0.0)),
                field("error", Value::Null),
            ];
            self.call_function(callback.clone(), current.clone(), arguments)
        } else if is_callable(callback) {
            self.call_function(callback.clone(), current.clone(), vec![argument])
        } else if kind != CallbackKind::Listener {
            Ok(Value::Undefined)
        } else {
            match self.get_property(callback, "handleEvent") {
                Ok(method) if is_callable(&method) => {
                    self.call_function(method, callback.clone(), vec![argument])
                }
                Ok(_) => Err(self.type_error("The listener's handleEvent is not a function")),
                Err(error) => Err(error),
            }
        };
        self.gc_safepoint_allowed = prev_gc;
        match outcome {
            // an onbeforeunload handler objects by returning anything
            Ok(value)
                if kind == CallbackKind::Handler && event.interface == "BeforeUnloadEvent" =>
            {
                if !matches!(value, Value::Undefined | Value::Null) {
                    self.cancel_event(event);
                    let unset = !matches!(event.field("returnValue"),
                        Some(Value::String(text)) if !text.is_empty());
                    if unset {
                        match self.coerce_string(value) {
                            Ok(reason) => {
                                event.set_field("returnValue", Value::String(reason.into()));
                            }
                            Err(error) => self.report_exception(error),
                        }
                    }
                }
            }
            // window.onerror cancels by returning true, other handlers by returning false
            Ok(Value::Bool(true)) if kind == CallbackKind::ErrorHandler => self.cancel_event(event),
            Ok(Value::Bool(false)) if kind == CallbackKind::Handler => self.cancel_event(event),
            Ok(_) => {}
            Err(error) if self.interrupted => return Err(error),
            Err(error) => {
                self.indexed_db.thrown += 1;
                self.report_exception(error);
            }
        }
        // a listener called from the host is the outermost script, so its microtasks run now
        if self.nested_runs == 0 {
            self.drain_microtasks()?;
        }
        Ok(())
    }

    fn cancel_event(&self, event: &EventRecord) {
        let cancelable = event.meta.borrow().cancelable;
        let mut state = event.state.borrow_mut();
        if cancelable && !state.passive {
            state.canceled = true;
        }
    }

    // fires a trusted event at a node or the window and reports what listeners did
    pub(super) fn fire(
        &mut self,
        target: ListenerTarget,
        event_type: &str,
        fields: HostEventFields,
    ) -> Result<EventDispatch, ScriptError> {
        let event = self.host_event(event_type, fields);
        let handled = self.dispatch(&event, target)?;
        Ok(EventDispatch {
            handled,
            default_prevented: event.canceled(),
        })
    }

    pub(super) fn call_event_member(
        &mut self,
        member: EventMember,
        this: Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        let (name, field) = *member.entry;
        let Value::Event(event) = this.resolve() else {
            return Err(self.type_error(format!(
                "Illegal invocation of '{name}' on a value that is not an Event"
            )));
        };
        if let (Method(needs), EventAccess::Call) = (field, member.access)
            && arguments.len() < needs as usize
        {
            let holds = |interface: &&EventInterface| {
                interface
                    .members
                    .iter()
                    .any(|entry| std::ptr::eq(entry, member.entry))
            };
            let interface = EVENT_INTERFACES.iter().find(holds);
            let interface = interface.map_or(event.interface, |interface| interface.name);
            let failed = format!("Failed to execute '{name}' on '{interface}'");
            return Err(self.too_few_arguments(&failed, needs as usize, arguments.len()));
        }
        let first = arguments.first().cloned().unwrap_or(Value::Undefined);
        // offsets run from the target's padding edge in its own untransformed units, wherever it
        // is when they are read; an svg child's from its outermost svg's
        if matches!(name, "offsetX" | "offsetY")
            && member.access == EventAccess::Get
            && let Some(Value::Element(target)) = event.state.borrow().target.clone()
        {
            let mut node = target.id;
            while self.is_svg(node)
                && let Some(parent) = self.document.borrow().parent_element(node)
                && self.is_svg(parent)
            {
                node = parent;
            }
            let geometry = self
                .in_frame(node, |runtime| runtime.node_boxes(node).first().copied())
                .unwrap_or_else(|| self.node_boxes(node).first().copied());
            if let Some(geometry) = geometry {
                let (client, start, scale, border) = if name == "offsetX" {
                    let scale = geometry.rect.width / geometry.client.width;
                    ("clientX", geometry.client.x, scale, geometry.border.left)
                } else {
                    let scale = geometry.rect.height / geometry.client.height;
                    ("clientY", geometry.client.y, scale, geometry.border.top)
                };
                let scale = if scale.is_finite() { scale } else { 1.0 };
                let position = event.field(client).and_then(|value| value.number().ok());
                let local = (position.unwrap_or(0.0) - f64::from(start)) * f64::from(scale);
                return Ok(Value::Number(
                    (local - f64::from(border)) / f64::from(geometry.zoom),
                ));
            }
        }
        match (name, member.access) {
            ("intercept", EventAccess::Call) => self.intercept_navigation(&event, first),
            ("scroll", EventAccess::Call) => self.scroll_navigation(&event),
            ("preventDefault", EventAccess::Call) => {
                self.cancel_event(&event);
                Ok(Value::Undefined)
            }
            ("stopPropagation", EventAccess::Call) | ("cancelBubble", EventAccess::Set) => {
                if member.access == EventAccess::Call || first.truthy() {
                    event.state.borrow_mut().stop = true;
                }
                Ok(Value::Undefined)
            }
            ("stopImmediatePropagation", EventAccess::Call) => {
                let mut state = event.state.borrow_mut();
                state.stop = true;
                state.stop_immediate = true;
                Ok(Value::Undefined)
            }
            (_, EventAccess::Set) if matches!(field, TextWritable) => {
                let text = self.coerce_string(first)?;
                event.set_field(name, Value::String(text.into()));
                Ok(Value::Undefined)
            }
            ("returnValue", EventAccess::Set) => {
                if !first.truthy() {
                    self.cancel_event(&event);
                }
                Ok(Value::Undefined)
            }
            ("composedPath", EventAccess::Call) => {
                Ok(Self::new_array(event.state.borrow().path.clone()))
            }
            ("initEvent", EventAccess::Call) | ("initCustomEvent", EventAccess::Call) => {
                if !event.state.borrow().dispatching {
                    let event_type = self.coerce_string(first)?;
                    let mut meta = event.meta.borrow_mut();
                    meta.event_type = event_type;
                    meta.bubbles = arguments.get(1).is_some_and(Value::truthy);
                    meta.cancelable = arguments.get(2).is_some_and(Value::truthy);
                    meta.initialized = true;
                    drop(meta);
                    event.state.borrow_mut().canceled = false;
                    if name == "initCustomEvent" {
                        let detail = arguments.get(3).cloned().unwrap_or(Value::Null);
                        event
                            .fields
                            .borrow_mut()
                            .insert("detail".to_string(), detail);
                    }
                }
                Ok(Value::Undefined)
            }
            (
                "initMessageEvent" | "initStorageEvent" | "initCompositionEvent" | "initTextEvent",
                EventAccess::Call,
            ) => {
                if event.state.borrow().dispatching {
                    return Ok(Value::Undefined);
                }
                let event_type = self.coerce_string(first)?;
                let names: &[&str] = match name {
                    "initMessageEvent" => &["data", "origin", "lastEventId", "source", "ports"],
                    "initStorageEvent" => &["key", "oldValue", "newValue", "url", "storageArea"],
                    _ => &["view", "data"],
                };
                let mut fields = Vec::new();
                for (name, value) in names.iter().zip(arguments.iter().skip(3)) {
                    let value = match *name {
                        "ports" => match value {
                            Value::Null | Value::Undefined => Self::frozen_array(Vec::new()),
                            ports => Self::frozen_array(self.iterate_to_vec(ports.clone())?),
                        },
                        "key" | "oldValue" | "newValue" if matches!(value, Value::Null) => {
                            Value::Null
                        }
                        "data" if name == &"data" && names[0] == "data" => value.clone(),
                        "source" | "storageArea" | "view" => match value {
                            Value::Undefined => Value::Null,
                            value => value.clone(),
                        },
                        _ => Value::String(self.coerce_string(value.clone())?.into()),
                    };
                    fields.push((*name, value));
                }
                let mut meta = event.meta.borrow_mut();
                meta.event_type = event_type;
                meta.bubbles = arguments.get(1).is_some_and(Value::truthy);
                meta.cancelable = arguments.get(2).is_some_and(Value::truthy);
                meta.initialized = true;
                drop(meta);
                event.state.borrow_mut().canceled = false;
                for (name, value) in fields {
                    event.set_field(name, value);
                }
                Ok(Value::Undefined)
            }
            ("initUIEvent" | "initMouseEvent" | "initKeyboardEvent", EventAccess::Call) => {
                if event.state.borrow().dispatching {
                    return Ok(Value::Undefined);
                }
                let event_type = self.coerce_string(first)?;
                let argument = |index: usize| arguments.get(index).cloned();
                let mut fields = vec![(
                    "view",
                    argument(3)
                        .filter(|view| !matches!(view, Value::Undefined | Value::Null))
                        .unwrap_or(Value::Null),
                )];
                let long = |runtime: &mut Self, index: usize| -> Result<f64, ScriptError> {
                    let value = argument(index).unwrap_or(Value::Undefined);
                    Ok(f64::from(runtime.coerce_int32(value)?))
                };
                // the legacy signatures put the modifier flags at different positions
                let modifiers = match name {
                    "initKeyboardEvent" => {
                        fields.push(("location", Value::Number(long(self, 5)?)));
                        Some(6)
                    }
                    "initMouseEvent" => {
                        let (x, y) = (long(self, 7)?, long(self, 8)?);
                        let (scroll_x, scroll_y) = self.document_scroll_offset();
                        // the button argument is a short
                        let button = f64::from(long(self, 13)? as i32 as i16);
                        let numbers = [
                            ("detail", long(self, 4)?),
                            ("screenX", long(self, 5)?),
                            ("screenY", long(self, 6)?),
                            ("clientX", x),
                            ("clientY", y),
                            ("x", x),
                            ("y", y),
                            ("offsetX", x),
                            ("offsetY", y),
                            ("pageX", x + f64::from(scroll_x)),
                            ("pageY", y + f64::from(scroll_y)),
                            ("button", button),
                            ("which", button + 1.0),
                        ];
                        fields.extend(numbers.map(|(name, value)| (name, Value::Number(value))));
                        fields.push((
                            "relatedTarget",
                            argument(14)
                                .filter(|target| !matches!(target, Value::Undefined | Value::Null))
                                .unwrap_or(Value::Null),
                        ));
                        Some(9)
                    }
                    _ => {
                        fields.push(("detail", Value::Number(long(self, 4)?)));
                        None
                    }
                };
                if let Some(start) = modifiers {
                    for (offset, flag) in ["ctrlKey", "altKey", "shiftKey", "metaKey"]
                        .into_iter()
                        .enumerate()
                    {
                        fields.push((
                            flag,
                            Value::Bool(
                                argument(start + offset).is_some_and(|value| value.truthy()),
                            ),
                        ));
                    }
                }
                let mut meta = event.meta.borrow_mut();
                meta.event_type = event_type;
                meta.bubbles = arguments.get(1).is_some_and(Value::truthy);
                meta.cancelable = arguments.get(2).is_some_and(Value::truthy);
                meta.initialized = true;
                drop(meta);
                event.state.borrow_mut().canceled = false;
                let mut values = event.fields.borrow_mut();
                for (name, value) in fields {
                    values.insert(name.to_string(), value);
                }
                Ok(Value::Undefined)
            }
            ("getCoalescedEvents" | "getPredictedEvents", EventAccess::Call) => {
                let key = if name == "getCoalescedEvents" {
                    "coalescedEvents"
                } else {
                    "predictedEvents"
                };
                let given = event.field(key);
                let events = match given {
                    Some(list) => self.iterate_to_vec(list)?,
                    // a pointermove the host fired stands for itself among its coalesced events
                    None if event.trusted
                        && name == "getCoalescedEvents"
                        && event.meta.borrow().event_type == "pointermove" =>
                    {
                        vec![this.clone()]
                    }
                    None => Vec::new(),
                };
                Ok(Self::new_array(events))
            }
            ("getTargetRanges", EventAccess::Call) => {
                let ranges = match event.field("targetRanges") {
                    Some(list) => self.iterate_to_vec(list)?,
                    None => Vec::new(),
                };
                Ok(Self::new_array(ranges))
            }
            ("getModifierState", EventAccess::Call) => {
                let key = self.coerce_string(first)?;
                let field = match key.as_str() {
                    "Control" => "ctrlKey",
                    "Shift" => "shiftKey",
                    "Alt" => "altKey",
                    "Meta" => "metaKey",
                    "Accel" => "ctrlKey",
                    other => match LOCK_MODIFIERS.iter().find(|(key, _)| *key == other) {
                        Some((_, member)) => member,
                        None => return Ok(Value::Bool(false)),
                    },
                };
                Ok(Value::Bool(
                    event.field(field).is_some_and(|value| value.truthy()),
                ))
            }
            ("fromElement" | "toElement", EventAccess::Get) => {
                let leaving = matches!(
                    event.meta.borrow().event_type.as_str(),
                    "mouseout" | "mouseleave"
                );
                if leaving == (name == "toElement") {
                    return Ok(event.field("relatedTarget").unwrap_or(Value::Null));
                }
                Ok(event.state.borrow().target.clone().unwrap_or(Value::Null))
            }
            ("layerX" | "layerY", EventAccess::Get) => {
                let same = if name == "layerX" { "pageX" } else { "pageY" };
                Ok(event.field(same).unwrap_or(Value::Number(0.0)))
            }
            ("wheelDelta", EventAccess::Get) => {
                let moved = |name| {
                    let value = event.field(name).and_then(|value| value.number().ok());
                    value.filter(|&units| units != 0.0)
                };
                Ok(Value::Number(
                    moved("wheelDeltaY")
                        .or_else(|| moved("wheelDeltaX"))
                        .unwrap_or(0.0),
                ))
            }
            ("ports" | "changed" | "deleted", EventAccess::Get) => {
                Ok(event.field(name).unwrap_or_else(|| {
                    let none = Self::frozen_array(Vec::new());
                    event.set_field(name, none.clone());
                    none
                }))
            }
            (_, EventAccess::Get) => Ok(match field {
                Core | CoreWritable => {
                    let meta = event.meta.borrow();
                    let state = event.state.borrow();
                    match name {
                        "type" => Value::String(meta.event_type.clone().into()),
                        "target" | "srcElement" => state.target.clone().unwrap_or(Value::Null),
                        "currentTarget" => state.current_target.clone().unwrap_or(Value::Null),
                        "eventPhase" => Value::Number(f64::from(state.phase)),
                        "bubbles" => Value::Bool(meta.bubbles),
                        "cancelable" => Value::Bool(meta.cancelable),
                        "defaultPrevented" => Value::Bool(state.canceled),
                        "returnValue" => Value::Bool(!state.canceled),
                        "cancelBubble" => Value::Bool(state.stop),
                        "composed" => Value::Bool(event.composed),
                        "isTrusted" => Value::Bool(event.trusted),
                        _ => Value::Number(event.time_stamp),
                    }
                }
                Number(default) => event.field(name).unwrap_or(Value::Number(default)),
                Whole(_) | Derived => event.field(name).unwrap_or(Value::Number(0.0)),
                Flag => event.field(name).unwrap_or(Value::Bool(false)),
                Text | TextWritable => event.field(name).unwrap_or_else(|| {
                    let unset = match name {
                        "disposition" => "enforce",
                        "dataLoss" => "none",
                        _ => "",
                    };
                    Value::String(unset.into())
                }),
                _ => event.field(name).unwrap_or(Value::Null),
            }),
            _ => Ok(Value::Undefined),
        }
    }

    pub(super) fn construct_event(
        &mut self,
        interface: &'static str,
        arguments: Vec<Value>,
        new_target: Value,
    ) -> Result<Value, ScriptError> {
        let needed = constructor_arguments(interface);
        let (Some(event_type), true) = (arguments.first().cloned(), arguments.len() >= needed)
        else {
            return Err(self.type_error(format!(
                "Failed to construct '{interface}': {needed} argument{} required, but only {} present.",
                if needed == 1 { "" } else { "s" },
                arguments.len()
            )));
        };
        if interface == "Touch" {
            return self.construct_touch(&event_type);
        }
        let event_type = self.coerce_string(event_type)?;
        let init = arguments
            .get(1)
            .map(Value::resolve)
            .unwrap_or(Value::Undefined);
        if is_primitive(&init) && !matches!(init, Value::Undefined | Value::Null) {
            return Err(self.type_error(format!(
                "Failed to construct '{interface}': The provided value is not of type '{interface}Init'."
            )));
        }
        let read = |runtime: &mut Self, name: &str| -> Result<Value, ScriptError> {
            if is_primitive(&init) {
                Ok(Value::Undefined)
            } else {
                runtime.get_property(&init, name)
            }
        };
        let required: &[(&str, &str, &str)] = match interface {
            "AudioProcessingEvent" => &[
                ("inputBuffer", "AudioProcessingEventInit", "AudioBuffer"),
                ("outputBuffer", "AudioProcessingEventInit", "AudioBuffer"),
                ("playbackTime", "AudioProcessingEventInit", "double"),
            ],
            "TaskPriorityChangeEvent" => &[(
                "previousPriority",
                "TaskPriorityChangeEventInit",
                "TaskPriority",
            )],
            "NavigateEvent" => &[
                ("destination", "NavigateEventInit", "NavigationDestination"),
                ("signal", "NavigateEventInit", "AbortSignal"),
            ],
            "NavigationCurrentEntryChangeEvent" => &[(
                "from",
                "NavigationCurrentEntryChangeEventInit",
                "NavigationHistoryEntry",
            )],
            "PromiseRejectionEvent" => &[("promise", "PromiseRejectionEventInit", "any")],
            "PictureInPictureEvent" => &[(
                "pictureInPictureWindow",
                "PictureInPictureEventInit",
                "PictureInPictureWindow",
            )],
            "OfflineAudioCompletionEvent" => &[(
                "renderedBuffer",
                "OfflineAudioCompletionEventInit",
                "AudioBuffer",
            )],
            "FormDataEvent" => &[("formData", "FormDataEventInit", "FormData")],
            "MediaStreamTrackEvent" => {
                &[("track", "MediaStreamTrackEventInit", "MediaStreamTrack")]
            }
            _ => &[],
        };
        for (member, dictionary, class) in required {
            let value = read(self, member)?;
            let suits = match *class {
                "any" => !matches!(value, Value::Undefined),
                "PictureInPictureWindow" | "FormData" | "MediaStreamTrack" => {
                    self.event_member_is(class, &value)?
                }
                class => self.navigation_value_is(class, &value),
            };
            if !suits {
                let reason = match value {
                    Value::Undefined => "Required member is undefined.".to_string(),
                    value if *class == "TaskPriority" => format!(
                        "The provided value '{}' is not a valid enum value of type TaskPriority.",
                        self.coerce_string(value)?
                    ),
                    _ => format!("Failed to convert value to '{class}'."),
                };
                return Err(self.type_error(format!(
                    "Failed to construct '{interface}': Failed to read the '{member}' property from '{dictionary}': {reason}"
                )));
            }
        }
        let bubbles = read(self, "bubbles")?.truthy();
        let cancelable = read(self, "cancelable")?.truthy();
        let composed = read(self, "composed")?.truthy();
        let event = self.new_event(interface, event_type, bubbles, cancelable, composed, false);
        // the interface chain's fields, read from the init dictionary when present
        let mut current = interface;
        while let Some(definition) = EVENT_INTERFACES
            .iter()
            .find(|candidate| candidate.name == current)
        {
            for &(name, field) in definition.members {
                if matches!(field, Core | CoreWritable | Method(_) | Derived) {
                    continue;
                }
                let value = read(self, name)?;
                if matches!(value, Value::Undefined) {
                    if name == "fontfaces" {
                        event.set_field(name, Self::frozen_array(Vec::new()));
                    }
                    continue;
                }
                let value = match field {
                    _ if name == "fontfaces" => {
                        let faces = self.iterate_to_vec(value)?;
                        if faces.iter().any(|face| Self::face_state(face).is_none()) {
                            return Err(self.type_error(
                                "FontFaceSetLoadEvent requires a sequence of FontFace objects",
                            ));
                        }
                        Self::frozen_array(faces)
                    }
                    Number(_) => {
                        let number = self.coerce_number(value)?;
                        if !number.is_finite() {
                            return Err(self.type_error(format!(
                                "Failed to construct '{interface}': Failed to read the '{name}' property from '{current}Init': The provided double value is non-finite."
                            )));
                        }
                        Value::Number(number)
                    }
                    Whole(width) => Value::Number(width.wrap(self.coerce_number(value)?)),
                    Of(class) => {
                        if !matches!(value, Value::Null) && !self.event_member_is(class, &value)? {
                            return Err(self.type_error(format!(
                                "Failed to construct '{interface}': Failed to read the '{name}' property from '{current}Init': Failed to convert value to '{class}'."
                            )));
                        }
                        value
                    }
                    TextOrNull if matches!(value, Value::Null) => Value::Null,
                    TextOrNull => Value::String(self.coerce_string(value)?.into()),
                    Flag => Value::Bool(value.truthy()),
                    Text if name == "inputType" && matches!(value, Value::Null) => {
                        Value::String("".into())
                    }
                    _ if name == "promise" => Value::Promise(self.promise_resolve(value)?),
                    _ if matches!(name, "touches" | "targetTouches" | "changedTouches") => {
                        let touches = self.iterate_to_vec(value)?;
                        if !touches.iter().all(|touch| Self::is_record(touch, "Touch")) {
                            return Err(self.type_error(format!(
                                "Failed to construct 'TouchEvent': Failed to read the '{name}' property from 'TouchEventInit': Failed to convert value to 'Touch'."
                            )));
                        }
                        self.touch_list(touches)
                    }
                    _ if matches!(
                        name,
                        "acceleration" | "accelerationIncludingGravity" | "rotationRate"
                    ) =>
                    {
                        let (class, parts) = match name {
                            "rotationRate" => {
                                ("DeviceMotionEventRotationRate", ["alpha", "beta", "gamma"])
                            }
                            _ => ("DeviceMotionEventAcceleration", ["x", "y", "z"]),
                        };
                        let mut fields = Vec::new();
                        for part in parts {
                            fields.push((part, self.optional_double(&value, part)?));
                        }
                        self.make_record(class, self.intrinsics.events.prototype(class), fields)
                    }
                    _ if matches!(name, "alpha" | "beta" | "gamma") => {
                        self.optional_double(&init, name)?
                    }
                    Text => Value::String(self.coerce_string(value)?.into()),
                    _ if name == "ports" => {
                        let ports = self.iterate_to_vec(value)?;
                        if ports.iter().any(|port| self.port_id(port).is_none()) {
                            return Err(self.type_error(
                                "Failed to construct 'MessageEvent': Failed to read the 'ports' property from 'MessageEventInit': Failed to convert value to 'MessagePort'.",
                            ));
                        }
                        Self::frozen_array(ports)
                    }
                    _ if matches!(name, "changed" | "deleted") => {
                        Self::frozen_array(self.iterate_to_vec(value)?)
                    }
                    _ => value,
                };
                event
                    .fields
                    .borrow_mut()
                    .entry(name.to_string())
                    .or_insert(value);
            }
            current = definition.parent;
        }
        let mut chain = std::iter::successors(Some(interface), |name| {
            EVENT_INTERFACES
                .iter()
                .find(|candidate| candidate.name == *name)
                .map(|definition| definition.parent)
        });
        if interface == "NavigateEvent" {
            let mut fields = event.fields.borrow_mut();
            fields
                .entry("navigationType".to_string())
                .or_insert(Value::String("push".into()));
            fields.entry("info".to_string()).or_insert(Value::Undefined);
        }
        if interface == "ErrorEvent" {
            let mut fields = event.fields.borrow_mut();
            fields
                .entry("error".to_string())
                .or_insert(Value::Undefined);
        }
        if interface == "TouchEvent" {
            for key in ["touches", "targetTouches", "changedTouches"] {
                if event.field(key).is_none() {
                    event.set_field(key, self.touch_list(Vec::new()));
                }
            }
        }
        if interface == "KeyboardEvent"
            && let Some(code) = event.field("keyCode")
        {
            event.set_field("which", code);
        }
        let number = |name: &str| event.field(name).and_then(|value| value.number().ok());
        if interface == "WheelEvent" {
            for (delta, units) in [("deltaX", "wheelDeltaX"), ("deltaY", "wheelDeltaY")] {
                match (number(units), number(delta)) {
                    (Some(turned), None) => event.set_field(delta, Value::Number(-turned)),
                    (None, Some(moved)) => event.set_field(units, Value::Number(moved.trunc())),
                    _ => {}
                }
            }
        }
        if interface == "PointerEvent" {
            let tilted = number("tiltX").is_some() || number("tiltY").is_some();
            let angled = number("altitudeAngle").is_some() || number("azimuthAngle").is_some();
            let or_zero = |name| number(name).unwrap_or(0.0);
            if tilted && !angled {
                let (altitude, azimuth) = tilt_to_angles(or_zero("tiltX"), or_zero("tiltY"));
                event.set_field("altitudeAngle", Value::Number(altitude));
                event.set_field("azimuthAngle", Value::Number(azimuth));
            } else if angled && !tilted {
                let altitude = number("altitudeAngle").unwrap_or(std::f64::consts::FRAC_PI_2);
                let (x, y) = angles_to_tilt(altitude, or_zero("azimuthAngle"));
                event.set_field("tiltX", Value::Number(x));
                event.set_field("tiltY", Value::Number(y));
            }
            for key in ["coalescedEvents", "predictedEvents"] {
                let list = read(self, key)?;
                if !matches!(list, Value::Undefined) {
                    event.fields.borrow_mut().insert(key.to_string(), list);
                }
            }
        }
        // x, offsetX and pageX are not init members, they follow clientX
        if chain.any(|name| name == "MouseEvent") {
            // a pointer event alone keeps where between two pixels it was
            if interface != "PointerEvent" {
                for name in [
                    "screenX",
                    "screenY",
                    "clientX",
                    "clientY",
                    "movementX",
                    "movementY",
                ] {
                    if let Some(position) = number(name) {
                        event.set_field(name, Value::Number(position.floor()));
                    }
                }
            }
            event.set_field(
                "which",
                Value::Number(number("button").unwrap_or(0.0) + 1.0),
            );
            for (_, member) in LOCK_MODIFIERS {
                if read(self, member)?.truthy() {
                    event.set_field(member, Value::Bool(true));
                }
            }
            let (scroll_x, scroll_y) = self.document_scroll_offset();
            let mut values = event.fields.borrow_mut();
            for (client, scroll, derived) in [
                ("clientX", scroll_x, ["x", "offsetX", "pageX"]),
                ("clientY", scroll_y, ["y", "offsetY", "pageY"]),
            ] {
                let position = values
                    .get(client)
                    .map_or(0.0, |value| value.number().unwrap_or(0.0));
                values.insert(derived[0].to_string(), Value::Number(position));
                values.insert(derived[1].to_string(), Value::Number(position));
                values.insert(
                    derived[2].to_string(),
                    Value::Number(position + f64::from(scroll)),
                );
            }
        }
        if let Value::Object(_) = new_target {
            let prototype = self.prototype_from_constructor(&new_target)?;
            event.object.borrow_mut().set_prototype(Some(prototype));
        }
        Ok(Value::Event(event))
    }

    // whether a value is what a member of an event's init has to be
    fn event_member_is(&mut self, class: &str, value: &Value) -> Result<bool, ScriptError> {
        let value = value.resolve();
        Ok(match class {
            "HTMLElement" => match &value {
                Value::Element(handle) => (self.document.borrow().element(handle.id))
                    .is_some_and(|element| element.namespace == crate::dom::Namespace::Html),
                _ => false,
            },
            "Storage" => matches!(value, Value::Storage(_)),
            "FormData" => matches!(value, Value::FormData(_)),
            "DataTransfer" => transfer::is_data_transfer(&value),
            "AudioBuffer" => self.is_audio_buffer(&value),
            "Gamepad" => gamepad::is_gamepad(&value),
            "EventTarget" if self.listener_target(&value).is_some() => true,
            _ if is_primitive(&value) => false,
            // another page's window and the like stand behind objects of their own
            _ => {
                let class = if class == "EventTarget" {
                    "Window"
                } else {
                    class
                };
                self.object_to_string(&value)? == format!("[object {class}]")
            }
        })
    }

    // a member of a dictionary that is a number or null
    fn optional_double(&mut self, init: &Value, name: &str) -> Result<Value, ScriptError> {
        if is_primitive(init) {
            return Ok(Value::Null);
        }
        match self.get_property(init, name)? {
            Value::Null | Value::Undefined => Ok(Value::Null),
            value => {
                let number = self.coerce_number(value)?;
                if !number.is_finite() {
                    return Err(self.type_error(format!(
                        "Failed to read the '{name}' property: The provided double value is non-finite."
                    )));
                }
                Ok(Value::Number(number))
            }
        }
    }

    fn touch_list(&self, touches: Vec<Value>) -> Value {
        let list = self.make_record(
            "TouchList",
            self.intrinsics.events.prototype("TouchList"),
            [("length", Value::Number(touches.len() as f64))],
        );
        if let Value::Object(list) = &list {
            for (index, touch) in touches.into_iter().enumerate() {
                let item = Property {
                    writable: false,
                    ..Property::data(touch)
                };
                list.borrow_mut().define(index.to_string(), item);
            }
        }
        list
    }

    pub(super) fn touch_list_item(
        &mut self,
        this: &Value,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        if !Self::is_record(this, "TouchList") {
            return Err(self.type_error("Illegal invocation"));
        }
        let Some(index) = arguments.first() else {
            return Err(self.too_few_arguments("Failed to execute 'item' on 'TouchList'", 1, 0));
        };
        let index = self.coerce_uint32(index.clone())?;
        match self.get_property(this, &index.to_string())? {
            Value::Undefined => Ok(Value::Null),
            touch => Ok(touch),
        }
    }

    fn construct_touch(&mut self, init: &Value) -> Result<Value, ScriptError> {
        if is_primitive(init) {
            return Err(self.type_error(
                "Failed to construct 'Touch': The provided value is not of type 'TouchInit'.",
            ));
        }
        let failed = |name: &str, reason: &str| {
            format!(
                "Failed to construct 'Touch': Failed to read the '{name}' property from 'TouchInit': {reason}"
            )
        };
        let mut fields = Vec::new();
        for name in TOUCH_ATTRIBUTES {
            let value = self.get_property(init, name)?;
            let value = match (name, value) {
                ("identifier" | "target", Value::Undefined) => {
                    return Err(self.type_error(failed(name, "Required member is undefined.")));
                }
                ("identifier", value) => Value::Number(f64::from(self.coerce_int32(value)?)),
                ("target", value) => {
                    if !self.event_member_is("EventTarget", &value)? {
                        return Err(self.type_error(failed(
                            name,
                            "Failed to convert value to 'EventTarget'.",
                        )));
                    }
                    value
                }
                (_, Value::Undefined) => Value::Number(0.0),
                (_, value) => {
                    let number = self.coerce_number(value)?;
                    if !number.is_finite() {
                        let reason = "The provided double value is non-finite.";
                        return Err(self.type_error(failed(name, reason)));
                    }
                    Value::Number(number)
                }
            };
            fields.push((name, value));
        }
        let prototype = self.intrinsics.events.prototype("Touch");
        Ok(self.make_record("Touch", prototype, fields))
    }

    // EventTarget.prototype.dispatchEvent, for nodes and the window
    pub(super) fn dispatch_event_from_script(
        &mut self,
        target: ListenerTarget,
        event: &Value,
    ) -> Result<Value, ScriptError> {
        let Value::Event(event) = event.resolve() else {
            return Err(self.type_error(
                "Failed to execute 'dispatchEvent' on 'EventTarget': parameter 1 is not of type 'Event'.",
            ));
        };
        if event.state.borrow().dispatching || !event.meta.borrow().initialized {
            return Err(self.throw_value(dom_exception(
                "InvalidStateError",
                "The event is already being dispatched.",
            )));
        }
        if let Some(window) = self.detached_window(target) {
            event.state.borrow_mut().target = Some(Value::Object(window));
        } else {
            self.dispatch(&event, target)?;
        }
        Ok(Value::Bool(!event.canceled()))
    }

    // document.createEvent, the legacy way to make an event before initEvent
    pub(super) fn create_legacy_event(&mut self, interface: &str) -> Result<Value, ScriptError> {
        let name = match interface.to_ascii_lowercase().as_str() {
            "event" | "events" | "htmlevents" | "svgevents" => "Event",
            "customevent" => "CustomEvent",
            "uievent" | "uievents" => "UIEvent",
            "mouseevent" | "mouseevents" => "MouseEvent",
            "keyboardevent" => "KeyboardEvent",
            "focusevent" => "FocusEvent",
            "messageevent" => "MessageEvent",
            "beforeunloadevent" => "BeforeUnloadEvent",
            "compositionevent" => "CompositionEvent",
            "devicemotionevent" => "DeviceMotionEvent",
            "deviceorientationevent" => "DeviceOrientationEvent",
            "dragevent" => "DragEvent",
            "hashchangeevent" => "HashChangeEvent",
            "storageevent" => "StorageEvent",
            "textevent" => "TextEvent",
            "transitionevent" => "TransitionEvent",
            _ => {
                return Err(self.throw_value(dom_exception(
                    "NotSupportedError",
                    &format!("Failed to execute 'createEvent' on 'Document': The provided event type ('{interface}') is invalid."),
                )));
            }
        };
        let event = self.new_event(name, String::new(), false, false, false, false);
        event.meta.borrow_mut().initialized = false;
        Ok(Value::Event(event))
    }

    // the error event at the global object for an uncaught exception; true when script
    // canceled it, which keeps it out of the console
    pub(super) fn report_error_event(
        &mut self,
        message: String,
        error: Value,
        place: super::debugger::Place,
    ) -> bool {
        if self.reporting_error || self.interrupted {
            return false;
        }
        self.reporting_error = true;
        let fields = HostEventFields {
            message: Some(message),
            error: Some(error),
            place: Some(place),
            ..HostEventFields::default()
        };
        let target = self
            .frame_of_realm(self.active_realm)
            .map_or(ListenerTarget::Window, |(_, id)| ListenerTarget::Object(id));
        let dispatch = self.fire(target, "error", fields);
        self.reporting_error = false;
        dispatch.is_ok_and(|dispatch| dispatch.default_prevented)
    }

    // blur then focusout, or focus then focusin, with the other element as relatedTarget
    pub(super) fn fire_focus_change(
        &mut self,
        node: NodeId,
        event_type: &str,
        related: Option<NodeId>,
    ) -> Result<(), ScriptError> {
        let paired = if event_type == "blur" {
            "focusout"
        } else {
            "focusin"
        };
        for name in [event_type, paired] {
            let fields = HostEventFields {
                related_target: Some(self.optional_node_value(related)),
                ..HostEventFields::default()
            };
            self.fire(ListenerTarget::Node(node), name, fields)?;
        }
        self.drain_microtasks()
    }

    // the window of an iframe, or the page's, hears that it has or lost the focus
    pub(super) fn fire_window_focus(
        &mut self,
        frame: Option<NodeId>,
        event_type: &str,
    ) -> Result<(), ScriptError> {
        let target = match frame {
            Some(owner) => match self.frame_windows.get(&owner) {
                Some(frame) => ListenerTarget::Object(frame.target),
                None => return Ok(()),
            },
            None => ListenerTarget::Window,
        };
        let event = self.new_event("Event", event_type.into(), false, false, false, true);
        self.dispatch(&event, target)?;
        self.drain_microtasks()
    }

    pub(super) fn optional_node_value(&self, node: Option<NodeId>) -> Value {
        node.filter(|&node| self.document.borrow().contains(node))
            .map_or(Value::Null, |node| self.node_value(node))
    }

    pub(super) fn remove_signal_listeners(&mut self, signal: &AbortSignalHandle) {
        self.event_listeners.retain(|_, listeners| {
            listeners.retain(|listener| {
                let aborted = listener
                    .signal
                    .as_ref()
                    .is_some_and(|candidate| Rc::ptr_eq(candidate, signal));
                if aborted {
                    listener.removed.set(true);
                }
                !aborted
            });
            !listeners.is_empty()
        });
    }

    // the element that has captured the pointer or is about to
    pub(crate) fn pointer_captor(&self) -> Option<NodeId> {
        self.pointer.pending_capture.or(self.pointer.capture)
    }

    // puts the pointer at a point of the document an iframe shows, or of the page
    pub(crate) fn place_pointer(
        &mut self,
        frame: Option<NodeId>,
        (x, y): (f32, f32),
        page: (f32, f32),
    ) {
        #[cfg(feature = "media")]
        {
            self.pointer.moved_at = self.clock;
        }
        let last = if frame.is_none() {
            self.pointer.placed.then_some(self.pointer.page_seen)
        } else {
            (self.pointer.frame == frame).then_some((self.pointer.x, self.pointer.y))
        };
        self.pointer.movement = last.map_or((0.0, 0.0), |last| (x - last.0, y - last.1));
        if frame.is_none() {
            self.pointer.placed = true;
            self.pointer.page_seen = page;
        }
        self.pointer.frame = frame;
        self.pointer.page = page;
        self.pointer.x = x;
        self.pointer.y = y;
    }

    // motion of a locked pointer, which stays where it is
    pub(crate) fn set_pointer_movement(&mut self, x: f32, y: f32) {
        self.pointer.movement = (x, y);
    }

    pub(crate) fn set_press_on_grip(&mut self, on_grip: bool) {
        self.pointer.on_grip = on_grip;
    }

    // a press or release of button 0 (primary), 1 (auxiliary) or 2 (secondary)
    pub(crate) fn set_pointer_button(&mut self, button: i16, pressed: bool) {
        let bit = match button {
            0 => 1,
            1 => 4,
            2 => 2,
            _ => 0,
        };
        self.pointer.button = button;
        if pressed {
            self.note_activation();
            self.pressed = true;
            self.pointer.buttons |= bit;
        } else {
            self.pointer.buttons &= !bit;
        }
    }

    pub(crate) fn set_pointer_modifiers(&mut self, modifiers: KeyModifiers) {
        self.pointer.modifiers = modifiers;
    }

    pub(crate) fn dispatch_wheel_event(
        &mut self,
        node: NodeId,
        delta: (f32, f32),
        asks: bool,
    ) -> Result<(bool, bool), ScriptError> {
        self.pointer.wheel_delta = delta;
        let dispatch = self.fire(
            ListenerTarget::Node(node),
            "wheel",
            HostEventFields {
                inevitable: !asks,
                ..HostEventFields::default()
            },
        );
        self.pointer.wheel_delta = (0.0, 0.0);
        let dispatch = dispatch?;
        self.drain_microtasks()?;
        Ok((dispatch.handled, dispatch.default_prevented))
    }

    pub(crate) fn context_menu_target(
        &mut self,
        node: NodeId,
        point: (f32, f32),
        dispatch: bool,
    ) -> Result<(bool, Option<Box<crate::ContextMenuTarget>>), ScriptError> {
        let _heap = heap::enter(self.heap_id);
        let frame = self.frame_of_node(node);
        let document_id = self.navigation_document(frame);
        let mut handled = false;
        if dispatch {
            let event = self.fire(
                ListenerTarget::Node(node),
                "contextmenu",
                HostEventFields::default(),
            )?;
            self.drain_microtasks()?;
            handled = event.handled;
            if event.default_prevented
                || self.is_leaving()
                || !self.connected_to_document(node)
                || frame != self.frame_of_node(node)
                || document_id != self.navigation_document(frame)
            {
                return Ok((handled, None));
            }
        }
        let mut target = crate::ContextMenuTarget {
            document_id,
            editable: if self.is_text_control(node) {
                !self.is_disabled(node) && !self.is_readonly(node)
            } else {
                self.editing_host(node).is_some()
            },
            selection_text: self
                .context_selection(node)
                .map(|text| text.chars().take(1_000_000).collect()),
            ..Default::default()
        };
        if let Some((link, url)) = self.link_target(node).filter(|(_, url)| url.len() <= 65536) {
            target.link_url = Some(url);
            let text = self.document.borrow().text_content(link);
            let text: String = text.trim().chars().take(120).collect();
            target.link_text = Some(text.split_whitespace().collect::<Vec<_>>().join(" "));
        }
        let document = self.document.borrow();
        let source = || {
            let reference = document.attribute(node, "src")?.trim();
            if reference.is_empty() || reference.len() > 65536 {
                return None;
            }
            self.resolve_node_url(node, reference)
                .map(|url| url.to_string())
        };
        match document.element(node).map(|e| e.name.as_str()) {
            Some("img") => {
                target.image_url = self
                    .chosen_image_source(node)
                    .map(|(src, _)| src.to_owned())
                    .or_else(source)
                    .filter(|url| url.len() <= 65536);
            }
            Some(tag @ ("video" | "audio")) => {
                target.media_type = Some(tag.into());
                #[cfg(feature = "media")]
                let current = self.current_media_url(node);
                #[cfg(not(feature = "media"))]
                let current: Option<String> = None;
                target.media_url = current.or_else(source).filter(|url| url.len() <= 65536);
            }
            _ => {}
        }
        #[cfg(feature = "media")]
        {
            target.video = frame.is_none() && self.video_under_pointer(point);
        }
        #[cfg(not(feature = "media"))]
        let _ = point;
        Ok((handled, Some(Box::new(target))))
    }

    // a pointer event followed by its compatibility mouse event
    pub(crate) fn dispatch_pointer_event(
        &mut self,
        node: NodeId,
        event_type: &str,
    ) -> Result<bool, ScriptError> {
        let target = ListenerTarget::Node(node);
        let mut closed_menu = None;
        if event_type == "pointerdown" {
            closed_menu = self.begin_press();
        }
        match event_type {
            "pointerdown" if self.pointer.button == 0 => self.active_node = Some(node),
            "pointerup" => self.active_node = None,
            _ => {}
        }
        let pointer = self.fire(target, event_type, HostEventFields::default())?;
        // a release ends any capture once its pointerup has gone out
        if event_type == "pointerup" {
            self.pointer.released_capture = self.pointer.capture;
            self.pointer.pending_capture = None;
            self.process_pointer_capture()?;
        }
        let mouse = match event_type {
            "pointerdown" => {
                self.pointer.suppress_mouse = pointer.default_prevented;
                Some("mousedown")
            }
            "pointermove" => Some("mousemove"),
            "pointerup" => Some("mouseup"),
            _ => None,
        };
        let mut handled = pointer.handled;
        if event_type == "auxclick"
            && self.pointer.button == 1
            && self.web_mode
            && !pointer.default_prevented
            && !self.is_leaving()
            && self.connected_to_document(node)
        {
            let href = self.document.borrow().link_reference(node);
            if let Some(url) = href.and_then(|href| self.resolve_document_url(&href)) {
                let place = match self.pointer.modifiers.shift {
                    true => OpenIn::Tab,
                    false => OpenIn::BackgroundTab,
                };
                self.open_apart(url.to_string(), place, self.frame_of_node(node));
                handled = true;
            }
        }
        let mut prevented = false;
        if let Some(mouse) = mouse
            && !self.pointer.suppress_mouse
            && self.connected_to_document(node)
        {
            let mouse = self.fire(target, mouse, HostEventFields::default())?;
            handled |= mouse.handled;
            prevented = mouse.default_prevented;
        }
        if event_type == "pointerdown" {
            self.pointer.pressed = true;
            self.pointer.press_prevented = prevented;
            if !prevented && !self.pointer.on_grip {
                handled |= self.focus_for_press(node)?;
                if self.pointer.button == 0 {
                    handled |= self.press_select(node, closed_menu)?;
                }
            }
        }
        if event_type == "pointermove" {
            handled |= self.drag_select(node);
        }
        if event_type == "pointerup" {
            self.pointer.suppress_mouse = false;
            handled |= self.release_select()?;
        }
        self.drain_microtasks()?;
        Ok(handled)
    }

    // a press focuses the nearest thing that takes focus, and takes it from everything else
    // when nothing there does
    fn focus_for_press(&mut self, node: NodeId) -> Result<bool, ScriptError> {
        if self.in_design_mode(node) {
            let body = {
                let document = self.document.borrow();
                document.body_of(document.tree_root(node))
            };
            return self.change_focus(self.frame_of_node(node), body);
        }
        let holders = {
            let document = self.document.borrow();
            std::iter::successors(Some(node), |&node| document.composed_parent(node))
                .collect::<Vec<_>>()
        };
        let focusable = holders.into_iter().find(|&node| {
            self.is_focusable(node)
                || (self.delegates_focus(node)
                    && (self.holds_focus(node) || self.focus_delegate(node).is_some()))
        });
        match focusable {
            Some(focusable) => self.focus_node(focusable),
            None => self.change_focus(self.frame_of_node(node), None),
        }
    }

    pub(super) fn take_press(&mut self) -> bool {
        std::mem::take(&mut self.pointer.pressed)
    }

    pub(crate) fn press_prevented(&self) -> bool {
        self.pointer.press_prevented
    }

    #[cfg(feature = "media")]
    pub(crate) fn primary_pointer(&self) -> bool {
        self.pointer.button == 0 && self.pointer.capture.is_none()
    }

    // where a pointer event goes: the capturing element, else the one under the pointer
    pub(crate) fn pointer_target(
        &mut self,
        hit: Option<NodeId>,
    ) -> Result<Option<NodeId>, ScriptError> {
        self.process_pointer_capture()?;
        Ok(self.pointer.capture.or(hit))
    }

    pub(crate) fn pointer_event_target(
        &mut self,
        hit: Option<NodeId>,
        event: &str,
    ) -> Result<Option<NodeId>, ScriptError> {
        if self.pointer.button != 1 {
            return self.pointer_target(hit);
        }
        if event == "auxclick" {
            let down = self.pointer.middle_down.take();
            let up = self.pointer.middle_up.take();
            return Ok(down.zip(up).and_then(|(down, up)| {
                self.pointer
                    .released_capture
                    .or_else(|| self.document.borrow().common_ancestor(down, up))
                    .filter(|&node| self.connected_to_document(node))
            }));
        }
        let target = self.pointer_target(hit)?;
        match event {
            "pointerdown" => self.pointer.middle_down = target,
            "pointerup" => self.pointer.middle_up = target,
            _ => {}
        }
        Ok(target)
    }

    // a click after a captured release goes to the element that had the capture
    pub(crate) fn click_target(&self, hit: Option<NodeId>) -> Option<NodeId> {
        self.pointer
            .released_capture
            .filter(|&node| self.connected_to_document(node))
            .or(hit)
    }

    // hands capture over to what script last asked for, with lost and got events
    pub(super) fn release_pointer_capture(&mut self) -> Result<(), ScriptError> {
        self.pointer.pending_capture = None;
        self.process_pointer_capture()
    }

    fn process_pointer_capture(&mut self) -> Result<(), ScriptError> {
        if self
            .pointer
            .pending_capture
            .is_some_and(|node| !self.connected_to_document(node))
        {
            self.pointer.pending_capture = None;
        }
        if self.pointer.capture == self.pointer.pending_capture {
            return Ok(());
        }
        let lost = std::mem::replace(&mut self.pointer.capture, self.pointer.pending_capture);
        if let Some(lost) = lost {
            // an element that left the document hands its lost event to the document
            let node = if self.connected_to_document(lost) {
                lost
            } else {
                self.document_node()
            };
            self.fire(
                ListenerTarget::Node(node),
                "lostpointercapture",
                HostEventFields::default(),
            )?;
        }
        if let Some(got) = self.pointer.capture {
            self.fire(
                ListenerTarget::Node(got),
                "gotpointercapture",
                HostEventFields::default(),
            )?;
        }
        Ok(())
    }

    pub(super) fn pointer_capture_member(
        &mut self,
        node: NodeId,
        name: &str,
        pointer: Value,
    ) -> Result<Value, ScriptError> {
        // the mouse is the only pointer, and its id is 1 as in browsers
        if self.coerce_number(pointer)? != 1.0 {
            return Err(self.throw_value(dom_exception(
                "NotFoundError",
                "No active pointer with the given id is found.",
            )));
        }
        let held = self.pointer.pending_capture == Some(node);
        match name {
            "hasPointerCapture" => return Ok(Value::Bool(held)),
            "releasePointerCapture" if held => self.pointer.pending_capture = None,
            "setPointerCapture" if !self.connected_to_document(node) => {
                return Err(self.throw_value(dom_exception(
                    "InvalidStateError",
                    "The element is not in a document.",
                )));
            }
            // capture only holds while a button is down
            "setPointerCapture" if self.pointer.buttons != 0 => {
                self.pointer.pending_capture = Some(node);
            }
            _ => {}
        }
        Ok(Value::Undefined)
    }

    // a drag takes the pointer from the page: the press it began with is over
    pub(super) fn cancel_pointer(&mut self, over: NodeId) -> Result<(), ScriptError> {
        self.active_node = None;
        self.fire(
            ListenerTarget::Node(over),
            "pointercancel",
            HostEventFields::default(),
        )?;
        self.pointer.pending_capture = None;
        self.process_pointer_capture()?;
        self.drain_microtasks()
    }

    // the same for a pointer at a point of the page or of the document an iframe shows, which
    // then goes back to where it was
    pub(crate) fn dispatch_hover_change_at(
        &mut self,
        frame: Option<NodeId>,
        point: (f32, f32),
        previous: Option<NodeId>,
        next: Option<NodeId>,
    ) -> Result<bool, ScriptError> {
        let held = (self.pointer.frame, self.pointer.x, self.pointer.y);
        (self.pointer.frame, self.pointer.x, self.pointer.y) = (frame, point.0, point.1);
        let handled = self.dispatch_hover_change(previous, next);
        (self.pointer.frame, self.pointer.x, self.pointer.y) = held;
        handled
    }

    // out, leave, over and enter events as the pointer moves from one node to another
    pub(super) fn dispatch_hover_change(
        &mut self,
        previous: Option<NodeId>,
        next: Option<NodeId>,
    ) -> Result<bool, ScriptError> {
        if self.pointer.frame.is_some() {
            self.frame_hovered = next;
        } else {
            self.hovered_node = next;
        }
        let (previous, next, left, entered) = {
            let document = self.document.borrow();
            let live = |node: Option<NodeId>| node.filter(|&node| self.connected_to_document(node));
            let chain = |node: Option<NodeId>| -> Vec<NodeId> {
                node.map(|node| {
                    std::iter::once(node)
                        .chain(document.ancestors(node))
                        .filter(|&node| document.element(node).is_some())
                        .collect()
                })
                .unwrap_or_default()
            };
            let (previous, next) = (live(previous), live(next));
            (previous, next, chain(previous), chain(next))
        };
        let mut handled = false;
        let mut fire = |node: NodeId, name: &str, related| {
            let fields = HostEventFields {
                related_target: Some(self.optional_node_value(related)),
                ..HostEventFields::default()
            };
            handled |= self.fire(ListenerTarget::Node(node), name, fields)?.handled;
            Ok::<(), ScriptError>(())
        };
        for [out, leave, over, enter] in [
            ["pointerout", "pointerleave", "pointerover", "pointerenter"],
            ["mouseout", "mouseleave", "mouseover", "mouseenter"],
        ] {
            if let Some(previous) = previous {
                fire(previous, out, next)?;
                for &node in left.iter().filter(|node| !entered.contains(node)) {
                    fire(node, leave, next)?;
                }
            }
            if let Some(next) = next {
                fire(next, over, previous)?;
                for &node in entered.iter().rev().filter(|node| !left.contains(node)) {
                    fire(node, enter, previous)?;
                }
            }
        }
        self.drain_microtasks()?;
        Ok(handled)
    }

    // a keydown with the physical code and repeat flag the host saw
    pub(crate) fn key_down_with_code(
        &mut self,
        key: &str,
        code: &str,
        modifiers: KeyModifiers,
        repeat: bool,
    ) -> Result<bool, ScriptError> {
        self.key_detail = Some((code.to_string(), repeat));
        // keys that only modify another, and escape, do not activate the page
        if !matches!(
            key,
            "Escape" | "Shift" | "Control" | "Alt" | "Meta" | "AltGraph" | "CapsLock"
        ) {
            self.note_activation();
        }
        let handled = self.key_down_with_modifiers(key, modifiers);
        self.key_detail = None;
        handled
    }

    // a keyup at the focused element, or the body when nothing has focus
    pub(crate) fn key_up(
        &mut self,
        key: &str,
        code: &str,
        modifiers: KeyModifiers,
    ) -> Result<bool, ScriptError> {
        self.key_text_suppressed = false;
        let Some(target) = self.key_target() else {
            return Ok(false);
        };
        let fields = HostEventFields {
            key: key.to_string(),
            modifiers,
            ..HostEventFields::default()
        };
        self.key_detail = Some((code.to_string(), false));
        let dispatch = self.fire(ListenerTarget::Node(target), "keyup", fields);
        self.key_detail = None;
        let dispatch = dispatch?;
        self.drain_microtasks()?;
        let clicked = if key == " " && !dispatch.default_prevented {
            self.release_space(target)?
        } else {
            false
        };
        Ok(dispatch.handled || clicked)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::script::html_dom::tests::seen;

    fn heard(html: &str, source: &str) -> String {
        let document = Document::parse(html).expect("a page");
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
        runtime.execute(source).expect("the script runs");
        runtime.logs().join(" ")
    }

    #[test]
    fn a_handler_runs_where_it_was_first_set_among_the_listeners() {
        let on_window = |source: &str| {
            heard(
                "<body><p>x</p></body>",
                &format!(
                    "const log = console.log, L = name => addEventListener('hashchange', () => log(name)), b = document.body; {source}; dispatchEvent(new Event('hashchange'));"
                ),
            )
        };
        for (source, expected) in [
            ("L('1'); onhashchange = () => log('H'); L('2')", "1 H 2"),
            (
                "onhashchange = () => log('A'); L('1'); window.onhashchange = () => log('B')",
                "B 1",
            ),
            (
                "onhashchange = () => log('A'); L('1'); onhashchange = 5; onhashchange = () => log('B')",
                "1 B",
            ),
            (
                "L('1'); b.setAttribute('onhashchange', 'console.log(\"B\")'); L('2')",
                "1 B 2",
            ),
            (
                "onhashchange = () => log('W'); L('1'); b.setAttribute('onhashchange', 'console.log(\"B\")')",
                "B 1",
            ),
            (
                "b.setAttribute('onhashchange', 'console.log(\"B\")'); L('1'); onhashchange = () => log('W')",
                "W 1",
            ),
            (
                "onhashchange = () => log('W'); b.setAttribute('onhashchange', ''); b.removeAttribute('onhashchange'); log(window.onhashchange)",
                "null",
            ),
            (
                "b.setAttribute('onhashchange', 'console.log(\"B\")'); window.onhashchange = null",
                "",
            ),
        ] {
            assert_eq!(on_window(source), expected, "{source}");
        }
        let on_node = |attribute: &str, source: &str| {
            heard(
                &format!("<body><div id=d {attribute}>x</div></body>"),
                &format!(
                    "const log = console.log, d = document.getElementById('d'), L = name => d.addEventListener('click', () => log(name)); {source}; d.click();"
                ),
            )
        };
        let inline = "onclick='console.log(\"A\")'";
        for (attribute, source, expected) in [
            (
                "",
                "L('1'); d.setAttribute('onclick', 'console.log(\"H\")'); L('2')",
                "1 H 2",
            ),
            (
                "",
                "d.onclick = () => log('P'); L('1'); d.setAttribute('onclick', 'console.log(\"H\")')",
                "H 1",
            ),
            (inline, "L('1'); d.onclick = () => log('P')", "P 1"),
            (
                inline,
                "d.onclick = () => log('P'); L('1'); d.removeAttribute('onclick'); log(d.onclick)",
                "null 1",
            ),
            (
                inline,
                "L('1'); d.removeAttribute('onclick'); d.setAttribute('onclick', 'console.log(\"H\")')",
                "1 H",
            ),
            (inline, "d.onclick = null; log(d.onclick)", "null"),
            (
                inline,
                "d.onclick = null; d.setAttribute('onclick', d.getAttribute('onclick'))",
                "A",
            ),
            (
                inline,
                "d.onclick = () => log('P'); d.attributes.onclick.value = 'console.log(\"V\")'",
                "V",
            ),
        ] {
            assert_eq!(on_node(attribute, source), expected, "{source}");
        }
    }

    #[test]
    fn events_convert_their_init_and_refuse_what_does_not_fit() {
        assert_eq!(
            seen(
                "<div id=d></div>",
                r#"
                fails(() => new Event("x", 1)), new MouseEvent("x", { clientX: 1.5 }).clientX, new MouseEvent("x", { clientX: -1.5 }).clientX,
                new PointerEvent("x", { clientX: 1.5 }).clientX, new MouseEvent("x", { clientX: 1.7 }).pageX,
                fails(() => new MouseEvent("x", { clientX: NaN })), new MouseEvent("x", { button: 65537 }).button, new MouseEvent("x", { buttons: -1 }).buttons,
                new MouseEvent("x", { button: 2 }).which, new MouseEvent("x").which, new KeyboardEvent("x", { keyCode: 65 }).which,
                new KeyboardEvent("x", { location: "x" }).location, new UIEvent("x", { which: 5 }).which, new UIEvent("x", { detail: "5" }).detail,
                fails(() => new MouseEvent("x", { relatedTarget: {} })), new MouseEvent("x", { relatedTarget: window }).relatedTarget === window,
                fails(() => new UIEvent("x", { view: 5 })), new MouseEvent("x", { modifierCapsLock: true }).getModifierState("CapsLock"),
                new InputEvent("x", { data: 5 }).data === "5", new InputEvent("x", { inputType: null }).inputType, new CloseEvent("x", { code: 70000 }).code,
                new ErrorEvent("x").error, new ErrorEvent("x", { lineno: -1 }).lineno, new StorageEvent("x", { key: 5 }).key === "5",
                fails(() => new StorageEvent("x", { storageArea: {} })), fails(() => new SubmitEvent("x", { submitter: {} })),
                fails(() => new PromiseRejectionEvent("x")), new PromiseRejectionEvent("x", { promise: 5 }).promise, fails(() => new FormDataEvent("x", { formData: 5 })),
                Math.round(new PointerEvent("x", { tiltX: 20, tiltY: 30 }).altitudeAngle * 1e6), new PointerEvent("x", { altitudeAngle: .5, azimuthAngle: 1 }).tiltX,
                new PointerEvent("x", { altitudeAngle: .5, azimuthAngle: 1 }).tiltY
                "#,
            ),
            "TypeError|1|-2|1.5|1|TypeError|1|65535|3|1|65|0|0|5|TypeError|true|TypeError|true|true||4464|undefined|4294967295|true|TypeError|TypeError|TypeError|[object Promise]|TypeError|971911|45|57"
        );
    }

    #[test]
    fn an_event_owns_only_whether_it_is_trusted() {
        assert_eq!(
            seen(
                "",
                r#"
                Object.keys(new Event("x")), JSON.stringify(new Event("x")), "isTrusted" in Event.prototype,
                fails(() => Object.defineProperty(new Event("x"), "isTrusted", { value: 1 })),
                Object.getOwnPropertyDescriptor(new Event("x"), "isTrusted").get === Object.getOwnPropertyDescriptor(new Event("y"), "isTrusted").get
                "#,
            ),
            "isTrusted|{\"isTrusted\":false}|false|TypeError|true"
        );
    }

    #[test]
    fn wheel_touch_and_device_events_tell_what_old_scripts_read() {
        assert_eq!(
            seen(
                "",
                r#"
                WheelEvent.DOM_DELTA_LINE, new WheelEvent("x").DOM_DELTA_PAGE, new WheelEvent("x", { deltaX: 3, deltaY: 5.5 }).wheelDelta,
                new WheelEvent("x", { deltaX: 3 }).wheelDeltaX, new WheelEvent("x", { wheelDeltaY: 120 }).deltaY, new WheelEvent("x", { wheelDeltaX: 7 }).wheelDelta,
                (globalThis.o = new Touch({ identifier: 1, target: document.body, clientX: 3.5 })).clientX, o.force, o.target === document.body,
                (globalThis.e = new TouchEvent("x", { touches: [o], ctrlKey: true })).touches.length, e.touches[0] === o, e.touches.item(0) === o, e.touches.item(1),
                e.changedTouches.length, e.ctrlKey, [...e.touches].length, Object.keys(e.touches), fails(() => new TouchEvent("x", { touches: [1] })),
                fails(() => new Touch({})), fails(() => new Touch({ identifier: 1, target: 5 })), "ontouchstart" in window,
                new DeviceMotionEvent("x", { acceleration: { x: 1 } }).acceleration.x, new DeviceMotionEvent("x", { acceleration: { x: 1 } }).acceleration.y,
                new DeviceOrientationEvent("x", { alpha: 1 }).alpha, new DeviceOrientationEvent("x").beta, new TrackEvent("x").track, fails(() => new TextEvent("x"))
                "#,
            ),
            "1|2|5|3|-120|7|3.5|0|true|1|true|true|null|0|true|1|0|TypeError|TypeError|TypeError|false|1|null|1|null|null|TypeError"
        );
    }

    #[test]
    fn the_old_ways_to_make_events_still_do() {
        assert_eq!(
            seen(
                "",
                r#"
                ["DragEvent", "HashChangeEvent", "StorageEvent", "TextEvent", "CompositionEvent", "SVGEvents", "TransitionEvent"].map(n => document.createEvent(n).constructor.name),
                fails(() => document.createEvent("TouchEvent")), fails(() => document.createEvent("Event").initEvent()),
                (globalThis.m = document.createEvent("MessageEvent"), m.initMessageEvent("m", true, false, 1, "o", "l", null, []), [m.type, m.data, m.origin, m.lastEventId, m.bubbles]),
                (globalThis.s = document.createEvent("StorageEvent"), s.initStorageEvent("s", true, false, "k", null, "n", "u"), [s.key, s.oldValue, s.newValue, s.url]),
                (globalThis.c = document.createEvent("CompositionEvent"), c.initCompositionEvent("c", true, false, window, "d"), [c.type, c.data])
                "#,
            ),
            "DragEvent,HashChangeEvent,StorageEvent,TextEvent,CompositionEvent,Event,TransitionEvent|NotSupportedError|TypeError|m,1,o,l,true|k,,n,u|c,d"
        );
    }

    #[test]
    fn a_handler_attribute_sees_its_element_form_and_document() {
        assert_eq!(
            seen(
                "<form id=f name=ff><input id=q name=aa value=5 onclick=\"window.told = [aa.value, value, typeof elements, typeof body, this === event.target, remove === window.remove]\"></form>",
                r#"
                (window.remove = 1, $("q").click(), told), String($("q").onclick).split("\n")[0],
                ($("f").setAttribute("onreset", "return ("), $("f").onreset), ($("f").setAttribute("onsubmit", "} alert(1); {"), $("f").onsubmit)
                "#,
            ),
            "5,5,object,object,true,true|function onclick(event) {|null|null"
        );
    }
}
