// the parts of navigator and window an app reaches for beside the page itself:
// navigator.permissions, navigator.storage, navigator.locks, navigator.userActivation,
// navigator.sendBeacon, and the scheduler with postTask and yield

use super::cookies::CookieMember;
use super::custom::RegistryMethod;
use super::gamepad::GamepadMember;
use super::geolocation::{PlaceInterfaces, PlaceMember};
use super::media_session::SessionMember;
use super::object::{
    JsObject, ObjectClass, ObjectHandle, PRIVATE_PREFIX, Property, Slot, new_object,
};
use super::operations::{is_callable, is_primitive, plain_object};
use super::realm::{Builder, Native, fixed};
use super::scheduler::PostedTask;
use super::wake_lock::WakeLockMember;
use super::*;
use crate::PageFeature;

// how long a press or key keeps the page transiently activated, as in Chromium
const ACTIVATION_MILLISECONDS: u64 = 5000;

const WINDOW_BARS: [&str; 6] = [
    "locationbar",
    "menubar",
    "personalbar",
    "scrollbars",
    "statusbar",
    "toolbar",
];

#[derive(Clone)]
pub(super) enum NavFunction {
    PermissionsQuery,
    StorageEstimate,
    StoragePersisted,
    LocksRequest,
    LocksQuery,
    HasBeenActive,
    IsActive,
    SendBeacon,
    KeySystemAccess,
    JavaEnabled,
    Connection(&'static str),
    MediaError(&'static str),
    DeviceField(&'static str),
    DeviceJson,
    DeviceCapabilities,
    // a member of navigator.plugins or navigator.mimeTypes, which are empty as ceri has none
    NoPlugins { mimes: bool, member: &'static str },
    BarVisible,
    PostTask,
    Yield,
    SetPriority,
    AnyTaskSignal,
    EnumerateDevices,
    GetUserMedia,
    // ceri captures no screen, as the permissions answer
    GetDisplayMedia,
    SupportedConstraints,
    // a granted lock's callback runs
    GrantLock(Rc<LockRequest>),
    // the promise a lock's callback handed back settled, and the lock goes
    LockSettled(Rc<LockRequest>, bool),
    LockGivenUp(Rc<LockRequest>, AbortSignalHandle),
    // a posted task's delay is over
    RunTask(Rc<PostedTask>),
    WakeLock(WakeLockMember),
    PictureInPictureSize { height: bool },
    MediaInfo { encoding: bool },
    Gamepad(GamepadMember),
    CryptoKey(&'static str),
    MediaSession(SessionMember),
    Place(PlaceMember),
    Cookies(CookieMember),
    // the signal a posted task or lock request was given aborted
    Aborted(Rc<PostedTask>),
}

pub(super) struct LockRequest {
    name: String,
    shared: bool,
    callback: Value,
    result: PromiseHandle,
    granted: Cell<bool>,
    // its callback has been called, until when it can be given up
    taken: Cell<bool>,
    // what the host knows it by, where others of the origin take locks as well
    id: u64,
}

// what becomes of a request for a lock that the host decides on
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum LockWord {
    Granted,
    // somebody has it, and the request does not wait
    Busy,
    Stolen,
}

impl LockRequest {
    pub(super) fn trace(self: &Rc<Self>, tracer: &mut super::heap::Tracer) {
        if !tracer.visit_rc(self) {
            return;
        }
        tracer.trace_value(&self.callback);
        tracer.trace_promise(&self.result);
    }
}

impl NavFunction {
    pub(super) fn trace(&self, tracer: &mut super::heap::Tracer) {
        match self {
            Self::GrantLock(req) | Self::LockSettled(req, _) => req.trace(tracer),
            Self::LockGivenUp(req, signal) => {
                req.trace(tracer);
                tracer.trace_abort_signal(signal);
            }
            Self::RunTask(task) | Self::Aborted(task) => task.trace(tracer),
            _ => {}
        }
    }
}

pub(super) struct NavigatorInterfaces {
    pub(super) permissions: ObjectHandle,
    pub(super) storage: ObjectHandle,
    pub(super) locks: ObjectHandle,
    pub(super) plugins: ObjectHandle,
    pub(super) mime_types: ObjectHandle,
    pub(super) user_activation: ObjectHandle,
    permission_status: ObjectHandle,
    pub(super) media_devices: ObjectHandle,
    pub(super) connection: ObjectHandle,
    #[cfg_attr(not(feature = "media"), allow(dead_code))]
    input_device_info: ObjectHandle,
    pub(super) overconstrained_error: ObjectHandle,
    pub(super) cookie_store: ObjectHandle,
    pub(super) media_capabilities: ObjectHandle,
    pub(super) media_session: ObjectHandle,
    pub(super) media_metadata: ObjectHandle,
    pub(super) wake_lock: ObjectHandle,
    pub(super) wake_lock_sentinel: ObjectHandle,
    #[cfg_attr(not(feature = "media"), allow(dead_code))]
    pub(super) picture_in_picture_window: ObjectHandle,
    pub(super) clipboard: ObjectHandle,
    pub(super) custom_elements: ObjectHandle,
    pub(super) scheduler: ObjectHandle,
    pub(super) bar: ObjectHandle,
    #[cfg_attr(not(feature = "media"), allow(dead_code))]
    media_error: ObjectHandle,
    pub(super) crypto_key: ObjectHandle,
    pub(super) gamepad: ObjectHandle,
    pub(super) gamepad_button: ObjectHandle,
    pub(super) gamepad_haptics: ObjectHandle,
    pub(super) places: PlaceInterfaces,
}

use std::cell::Cell;

pub(super) fn native(function: NavFunction) -> Native {
    Native::Nav(Rc::new(function))
}

impl From<NavFunction> for Native {
    fn from(function: NavFunction) -> Self {
        native(function)
    }
}

pub(super) fn create(
    build: &Builder,
    object_prototype: &ObjectHandle,
    event_target: &ObjectHandle,
    globals: &mut Vec<(&'static str, Value)>,
) -> NavigatorInterfaces {
    let plain = |prototype: &ObjectHandle, tag: &str| {
        let object = new_object(JsObject::with_prototype(
            Some(prototype.clone()),
            ObjectClass::Ordinary,
        ));
        object.borrow_mut().define(
            symbol_key!(toStringTag).to_string(),
            Property {
                writable: false,
                ..Property::hidden(Value::String(tag.into()))
            },
        );
        object
    };
    let method = |target: &ObjectHandle, name: &str, function: NavFunction, length: u32| {
        let made = build.function(native(function), name, length);
        target
            .borrow_mut()
            .define(name.to_string(), Property::hidden(Value::Object(made)));
    };
    let permissions = plain(object_prototype, "Permissions");
    method(&permissions, "query", NavFunction::PermissionsQuery, 1);
    let storage = plain(object_prototype, "StorageManager");
    method(&storage, "estimate", NavFunction::StorageEstimate, 0);
    let root = Native::FileSystem(super::filesystem::FileMember::Root);
    build.method(&storage, "getDirectory", root, 0);
    method(&storage, "persisted", NavFunction::StoragePersisted, 0);
    method(&storage, "persist", NavFunction::StoragePersisted, 0);
    let locks = plain(object_prototype, "LockManager");
    method(&locks, "request", NavFunction::LocksRequest, 2);
    method(&locks, "query", NavFunction::LocksQuery, 0);
    let plugins = plain(object_prototype, "PluginArray");
    let none = |mimes: bool, member: &'static str| NavFunction::NoPlugins { mimes, member };
    method(&plugins, "refresh", none(false, "refresh"), 0);
    let mime_types = plain(object_prototype, "MimeTypeArray");
    for (list, mimes) in [(&plugins, false), (&mime_types, true)] {
        build.getter(list, "length", native(none(mimes, "length")), None);
        method(list, "item", none(mimes, "item"), 1);
        method(list, "namedItem", none(mimes, "namedItem"), 1);
        build.method(list, symbol_key!(iterator), Native::ArrayValues, 0);
    }
    let user_activation = plain(object_prototype, "UserActivation");
    for (name, function) in [
        ("hasBeenActive", NavFunction::HasBeenActive),
        ("isActive", NavFunction::IsActive),
    ] {
        let get = build.function(native(function), &format!("get {name}"), 0);
        user_activation.borrow_mut().define(
            name.to_string(),
            Property {
                slot: Slot::accessor(Some(Value::Object(get)), None),
                enumerable: true,
                writable: false,
                configurable: true,
            },
        );
    }
    let scheduler = plain(object_prototype, "Scheduler");
    method(&scheduler, "postTask", NavFunction::PostTask, 1);
    method(&scheduler, "yield", NavFunction::Yield, 0);
    globals.push((
        "scheduler",
        Value::Object(super::wake_lock::instance(&scheduler)),
    ));
    let bar = plain(object_prototype, "BarProp");
    build.getter(&bar, "visible", native(NavFunction::BarVisible), None);
    for name in WINDOW_BARS {
        let own = new_object(JsObject::with_prototype(
            Some(bar.clone()),
            ObjectClass::Ordinary,
        ));
        globals.push((name, Value::Object(own)));
    }
    let permission_status = plain(event_target, "PermissionStatus");
    let connection = plain(event_target, "NetworkInformation");
    for name in ["effectiveType", "rtt", "downlink", "saveData"] {
        build.getter(
            &connection,
            name,
            native(NavFunction::Connection(name)),
            None,
        );
    }
    let media_devices = plain(event_target, "MediaDevices");
    method(
        &media_devices,
        "enumerateDevices",
        NavFunction::EnumerateDevices,
        0,
    );
    method(&media_devices, "getUserMedia", NavFunction::GetUserMedia, 0);
    method(
        &media_devices,
        "getDisplayMedia",
        NavFunction::GetDisplayMedia,
        0,
    );
    method(
        &media_devices,
        "getSupportedConstraints",
        NavFunction::SupportedConstraints,
        0,
    );
    let cookie_store = plain(event_target, "CookieStore");
    for (name, member, length) in [
        ("delete", CookieMember::Delete, 1),
        ("get", CookieMember::Get, 0),
        ("getAll", CookieMember::GetAll, 0),
        ("set", CookieMember::Set, 1),
    ] {
        method(&cookie_store, name, NavFunction::Cookies(member), length);
    }
    let media_capabilities = plain(object_prototype, "MediaCapabilities");
    for (name, encoding) in [("decodingInfo", false), ("encodingInfo", true)] {
        method(
            &media_capabilities,
            name,
            NavFunction::MediaInfo { encoding },
            1,
        );
    }
    let media_session = plain(object_prototype, "MediaSession");
    for (name, get, set) in [
        (
            "metadata",
            SessionMember::Metadata,
            SessionMember::SetMetadata,
        ),
        (
            "playbackState",
            SessionMember::PlaybackState,
            SessionMember::SetPlaybackState,
        ),
    ] {
        let get = native(NavFunction::MediaSession(get));
        let set = native(NavFunction::MediaSession(set));
        build.getter(&media_session, name, get, Some(set));
    }
    for (name, member, length) in [
        ("setActionHandler", SessionMember::SetActionHandler, 2),
        (
            "setCameraActive",
            SessionMember::SetActive("setCameraActive"),
            1,
        ),
        (
            "setMicrophoneActive",
            SessionMember::SetActive("setMicrophoneActive"),
            1,
        ),
        ("setPositionState", SessionMember::SetPositionState, 0),
    ] {
        method(
            &media_session,
            name,
            NavFunction::MediaSession(member),
            length,
        );
    }
    let media_metadata = plain(object_prototype, "MediaMetadata");
    for (index, name) in super::media_session::TEXTS.into_iter().enumerate() {
        let get = native(NavFunction::MediaSession(SessionMember::Text(index)));
        let set = native(NavFunction::MediaSession(SessionMember::SetText(index)));
        build.getter(&media_metadata, name, get, Some(set));
    }
    let get = native(NavFunction::MediaSession(SessionMember::Artwork));
    let set = native(NavFunction::MediaSession(SessionMember::SetArtwork));
    build.getter(&media_metadata, "artwork", get, Some(set));
    let get = native(NavFunction::MediaSession(SessionMember::ChapterInfo));
    build.getter(&media_metadata, "chapterInfo", get, None);
    let constructor = build.constructor(Native::MediaMetadata, "MediaMetadata", 0, &media_metadata);
    globals.push(("MediaMetadata", Value::Object(constructor)));
    let wake_lock = plain(object_prototype, "WakeLock");
    method(
        &wake_lock,
        "request",
        NavFunction::WakeLock(WakeLockMember::Request),
        0,
    );
    let wake_lock_sentinel = plain(event_target, "WakeLockSentinel");
    for (name, member) in [
        ("released", WakeLockMember::Released),
        ("type", WakeLockMember::Type),
    ] {
        let get = native(NavFunction::WakeLock(member));
        build.getter(&wake_lock_sentinel, name, get, None);
    }
    method(
        &wake_lock_sentinel,
        "release",
        NavFunction::WakeLock(WakeLockMember::Release),
        0,
    );
    let picture_in_picture_window = plain(event_target, "PictureInPictureWindow");
    for (name, height) in [("width", false), ("height", true)] {
        let get = native(NavFunction::PictureInPictureSize { height });
        build.getter(&picture_in_picture_window, name, get, None);
    }
    let crypto_key = plain(object_prototype, "CryptoKey");
    for name in ["type", "extractable", "algorithm", "usages"] {
        build.getter(
            &crypto_key,
            name,
            native(NavFunction::CryptoKey(name)),
            None,
        );
    }

    let gamepad = plain(object_prototype, "Gamepad");
    let gamepad_button = plain(object_prototype, "GamepadButton");
    let gamepad_haptics = plain(object_prototype, "GamepadHapticActuator");
    for (prototype, name, member) in [
        (&gamepad, "id", GamepadMember::Id),
        (&gamepad, "index", GamepadMember::Index),
        (&gamepad, "connected", GamepadMember::Connected),
        (&gamepad, "timestamp", GamepadMember::Timestamp),
        (&gamepad, "mapping", GamepadMember::Mapping),
        (&gamepad, "axes", GamepadMember::Axes),
        (&gamepad, "buttons", GamepadMember::Buttons),
        (
            &gamepad,
            "vibrationActuator",
            GamepadMember::VibrationActuator,
        ),
        (&gamepad_button, "pressed", GamepadMember::Pressed),
        (&gamepad_button, "touched", GamepadMember::Touched),
        (&gamepad_button, "value", GamepadMember::Value),
        (&gamepad_haptics, "effects", GamepadMember::Effects),
        (&gamepad_haptics, "type", GamepadMember::Type),
    ] {
        build.getter(prototype, name, native(NavFunction::Gamepad(member)), None);
    }
    for (name, member, length) in [
        ("playEffect", GamepadMember::PlayEffect, 1),
        ("reset", GamepadMember::Reset, 0),
    ] {
        method(&gamepad_haptics, name, NavFunction::Gamepad(member), length);
    }
    let clipboard = plain(event_target, "Clipboard");
    for (name, builtin) in [
        ("read", Builtin::ClipboardRead),
        ("readText", Builtin::ClipboardReadText),
        ("write", Builtin::ClipboardWrite),
        ("writeText", Builtin::ClipboardWriteText),
    ] {
        clipboard
            .borrow_mut()
            .define(name.to_string(), Property::hidden(Value::builtin(builtin)));
    }
    let custom_elements = plain(object_prototype, "CustomElementRegistry");
    for (name, member, length) in [
        ("define", RegistryMethod::Define, 2),
        ("get", RegistryMethod::Get, 1),
        ("getName", RegistryMethod::GetName, 1),
        ("whenDefined", RegistryMethod::WhenDefined, 1),
        ("upgrade", RegistryMethod::Upgrade, 1),
    ] {
        build.method(
            &custom_elements,
            name,
            Native::CustomElements(member),
            length,
        );
    }
    let media_error = plain(object_prototype, "MediaError");
    for name in ["code", "message"] {
        let get = native(NavFunction::MediaError(name));
        build.getter(&media_error, name, get, None);
    }
    let media_device_info = plain(object_prototype, "MediaDeviceInfo");
    for name in DEVICE_FIELDS {
        let get = native(NavFunction::DeviceField(name));
        build.getter(&media_device_info, name, get, None);
    }
    method(&media_device_info, "toJSON", NavFunction::DeviceJson, 0);
    let input_device_info = plain(&media_device_info, "InputDeviceInfo");
    method(
        &input_device_info,
        "getCapabilities",
        NavFunction::DeviceCapabilities,
        0,
    );
    let overconstrained_error = plain(object_prototype, "OverconstrainedError");
    let constructor = build.constructor(
        Native::OverconstrainedError,
        "OverconstrainedError",
        1,
        &overconstrained_error,
    );
    globals.push(("OverconstrainedError", Value::Object(constructor)));
    for (prototype, name) in [
        (&permissions, "Permissions"),
        (&storage, "StorageManager"),
        (&locks, "LockManager"),
        (&user_activation, "UserActivation"),
        (&media_device_info, "MediaDeviceInfo"),
        (&input_device_info, "InputDeviceInfo"),
        (&clipboard, "Clipboard"),
        (&custom_elements, "CustomElementRegistry"),
        (&media_error, "MediaError"),
        (&bar, "BarProp"),
        (&crypto_key, "CryptoKey"),
        (&gamepad, "Gamepad"),
        (&gamepad_button, "GamepadButton"),
        (&gamepad_haptics, "GamepadHapticActuator"),
        (&media_capabilities, "MediaCapabilities"),
        (&media_session, "MediaSession"),
        (&scheduler, "Scheduler"),
        (&wake_lock, "WakeLock"),
        (&wake_lock_sentinel, "WakeLockSentinel"),
        (&picture_in_picture_window, "PictureInPictureWindow"),
        (&media_devices, "MediaDevices"),
        (&connection, "NetworkInformation"),
        (&cookie_store, "CookieStore"),
        (&permission_status, "PermissionStatus"),
        (&plugins, "PluginArray"),
        (&mime_types, "MimeTypeArray"),
    ] {
        let constructor = build.constructor(Native::IllegalConstructor, name, 0, prototype);
        if name == "MediaError" {
            for (code, constant) in (1..).zip([
                "MEDIA_ERR_ABORTED",
                "MEDIA_ERR_NETWORK",
                "MEDIA_ERR_DECODE",
                "MEDIA_ERR_SRC_NOT_SUPPORTED",
            ]) {
                for object in [&constructor, prototype] {
                    object.borrow_mut().define(
                        constant.to_string(),
                        Property {
                            enumerable: true,
                            ..fixed(Value::Number(f64::from(code)))
                        },
                    );
                }
            }
        }
        globals.push((name, Value::Object(constructor)));
    }
    let places = super::geolocation::create(build, object_prototype, globals);
    NavigatorInterfaces {
        permissions: super::wake_lock::instance(&permissions),
        storage: super::wake_lock::instance(&storage),
        locks: super::wake_lock::instance(&locks),
        plugins: super::wake_lock::instance(&plugins),
        mime_types: super::wake_lock::instance(&mime_types),
        user_activation: super::wake_lock::instance(&user_activation),
        permission_status,
        media_devices,
        connection,
        input_device_info,
        overconstrained_error,
        cookie_store,
        media_capabilities: super::wake_lock::instance(&media_capabilities),
        media_session: super::wake_lock::instance(&media_session),
        media_metadata,
        wake_lock: super::wake_lock::instance(&wake_lock),
        wake_lock_sentinel,
        picture_in_picture_window,
        clipboard,
        custom_elements,
        scheduler,
        bar,
        media_error,
        crypto_key,
        gamepad,
        gamepad_button,
        gamepad_haptics,
        places,
    }
}

const DEVICE_FIELDS: [&str; 4] = ["deviceId", "kind", "label", "groupId"];

fn media_error_slot(name: &str) -> String {
    format!("{PRIVATE_PREFIX}{name}")
}

// what a permission nobody is asked about answers: what ceri grants, and what it cannot give
fn permission_state(name: &str, wake_lock: &'static str) -> Option<&'static str> {
    Some(match name {
        "screen-wake-lock" => wake_lock,
        "clipboard-read" | "clipboard-write" | "persistent-storage" => "granted",
        "storage-access" => "prompt",
        "midi"
        | "background-sync"
        | "background-fetch"
        | "local-fonts"
        | "window-management"
        | "accelerometer"
        | "gyroscope"
        | "magnetometer"
        | "ambient-light-sensor"
        | "top-level-storage-access"
        | "idle-detection"
        | "nfc"
        | "display-capture"
        | "payment-handler"
        | "speaker-selection" => "denied",
        _ => return None,
    })
}

impl ScriptRuntime {
    // protected media has no key system to play with here, which is what players look for
    // before they show a message of their own
    fn refuse_key_system(&mut self, arguments: &[Value]) -> Result<Value, ScriptError> {
        const FAILED: &str = "Failed to execute 'requestMediaKeySystemAccess' on 'Navigator'";
        let [system, configurations, ..] = arguments else {
            return Err(self.type_error(format!(
                "{FAILED}: 2 arguments required, but only {} present.",
                arguments.len()
            )));
        };
        let system = self.coerce_string(system.clone())?;
        let configurations = self.iterate_to_vec(configurations.clone())?;
        if system.is_empty() {
            return Err(self.type_error("The keySystem parameter is empty."));
        }
        if configurations.is_empty() {
            return Err(self.type_error("The supportedConfigurations parameter is empty."));
        }
        Ok(dom_exception(
            "NotSupportedError",
            "Unsupported keySystem or supportedConfigurations.",
        ))
    }

    fn get_user_media(&mut self, constraints: &Value) -> Result<PromiseHandle, ScriptError> {
        const FAILED: &str = "Failed to execute 'getUserMedia' on 'MediaDevices': ";
        let [audio, video] = if matches!(constraints, Value::Undefined | Value::Null) {
            [Value::Undefined, Value::Undefined]
        } else if is_primitive(constraints) {
            return Err(self.type_error(format!(
                "{FAILED}The provided value is not of type 'UserMediaStreamConstraints'."
            )));
        } else {
            [
                self.get_property(constraints, "audio")?,
                self.get_property(constraints, "video")?,
            ]
        };
        if !audio.truthy() && !video.truthy() {
            return Err(self.type_error(format!(
                "{FAILED}At least one of audio and video must be requested"
            )));
        }
        self.open_devices(&audio, &video)
    }

    fn device_field(&mut self, this: &Value, name: &str) -> Result<Value, ScriptError> {
        if let Value::Object(info) = this
            && let Some(Slot::Data(value)) = info
                .borrow()
                .property(&media_error_slot(name))
                .map(|property| property.slot.clone())
        {
            return Ok(value);
        }
        Err(self.type_error("Illegal invocation"))
    }

    #[cfg(feature = "media")]
    pub(super) fn device_info(&self, fields: [String; 4]) -> Value {
        let info = super::wake_lock::instance(&self.intrinsics.navigator_apis.input_device_info);
        for (name, value) in DEVICE_FIELDS.into_iter().zip(fields) {
            info.borrow_mut().define(
                media_error_slot(name),
                Property::hidden(Value::String(value.into())),
            );
        }
        Value::Object(info)
    }

    pub(super) fn overconstrained(&self, constraint: &str, message: &str) -> Value {
        let error =
            super::wake_lock::instance(&self.intrinsics.navigator_apis.overconstrained_error);
        for (name, value) in [
            ("name", Value::String("OverconstrainedError".into())),
            ("message", Value::String(message.into())),
            ("code", Value::Number(0.0)),
            ("constraint", Value::String(constraint.into())),
        ] {
            error
                .borrow_mut()
                .define(name.to_string(), Property::hidden(value));
        }
        Value::Object(error)
    }

    pub(super) fn construct_overconstrained(
        &mut self,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let [constraint, message] = [0, 1].map(|index| arguments.get(index).cloned());
        let Some(constraint) = constraint else {
            return Err(self.type_error(
                "Failed to construct 'OverconstrainedError': 1 argument required, but only 0 present.",
            ));
        };
        let constraint = self.coerce_string(constraint)?;
        let message = match message {
            None | Some(Value::Undefined) => String::new(),
            Some(message) => self.coerce_string(message)?,
        };
        Ok(self.overconstrained(&constraint, &message))
    }

    // a trusted press or key marks the page as activated by its user
    pub(crate) fn note_activation(&mut self) {
        self.activated_at = Some(self.clock);
        self.window_opened = false;
    }

    // whether the user pressed or typed into the page in the last few seconds
    pub(super) fn transiently_active(&self) -> bool {
        self.activated_at
            .is_some_and(|at| self.clock.saturating_sub(at) <= ACTIVATION_MILLISECONDS)
    }

    // a click is part of the press before it, except where the host sends clicks alone
    pub(crate) fn note_click(&mut self) {
        let opened = std::mem::take(&mut self.pressed) && self.window_opened;
        self.note_activation();
        self.window_opened = opened;
    }

    pub(crate) fn windows_want_a_click(&mut self, wanted: bool) {
        self.windows_want_a_click = wanted;
    }

    // whether a frame, or the page, may open a window now
    pub(super) fn may_open_window(&mut self, frame: Option<NodeId>) -> bool {
        let sandbox = self.sandbox_in(frame);
        if !self.unless_sandboxed(sandbox.popups, "opening a new window", "allow-popups") {
            return false;
        }
        if !self.windows_want_a_click {
            return true;
        }
        let allowed =
            self.transiently_active() && !std::mem::replace(&mut self.window_opened, true);
        if !allowed {
            self.report("A window was not opened, as no click or key press asked for it.");
        }
        allowed
    }

    pub(crate) fn fullscreen_requested(&self) -> bool {
        self.fullscreen_element.is_some()
    }

    pub(crate) fn fullscreen_node(&self) -> Option<NodeId> {
        self.fullscreen_element
    }

    // an iframe whose page went fullscreen, which was asked there
    pub(crate) fn fill_with_frame(&mut self, node: NodeId) -> Result<(), ScriptError> {
        let _heap = super::heap::enter(self.heap_id);
        self.note_activation();
        self.request_fullscreen(node)?;
        self.drain_microtasks()
    }

    // leaves fullscreen and tells the element that held it
    pub(crate) fn leave_fullscreen(&mut self) -> Result<bool, ScriptError> {
        let _heap = super::heap::enter(self.heap_id);
        let Some(node) = self.fullscreen_element.take() else {
            return Ok(false);
        };
        self.activated_at = None;
        let target = if self.document.borrow().is_connected(node) {
            node
        } else {
            self.document_node()
        };
        let event = self.new_event(
            "Event",
            "fullscreenchange".to_string(),
            true,
            false,
            true,
            true,
        );
        self.dispatch(&event, super::events::ListenerTarget::Node(target))?;
        Ok(true)
    }

    pub(super) fn request_fullscreen(&mut self, node: NodeId) -> Result<Value, ScriptError> {
        if !self.transiently_active()
            || !self.visible
            || self.popovers.contains(&node)
            || !self.document.borrow().is_connected(node)
            || self
                .document
                .borrow()
                .element(node)
                .is_none_or(|tag| tag.name == "dialog")
        {
            return Ok(Value::Promise(
                self.rejected_promise("Permissions check failed"),
            ));
        }
        self.activated_at = None;
        if self.fullscreen_element != Some(node) {
            self.fullscreen_element = Some(node);
            let event = self.new_event(
                "Event",
                "fullscreenchange".to_string(),
                true,
                false,
                true,
                true,
            );
            self.dispatch(&event, super::events::ListenerTarget::Node(node))?;
        }
        Ok(Value::Promise(self.fulfilled_promise(Value::Undefined)))
    }

    fn lock_info(&self, request: &LockRequest) -> Value {
        plain_object([
            (
                "name".to_string(),
                Value::String(request.name.clone().into()),
            ),
            (
                "mode".to_string(),
                Value::String(
                    if request.shared {
                        "shared"
                    } else {
                        "exclusive"
                    }
                    .into(),
                ),
            ),
            (
                "clientId".to_string(),
                Value::String(self.service_worker.name.as_deref().unwrap_or("ceri").into()),
            ),
        ])
    }

    // the same of what the host says of all pages and workers of the origin
    pub(super) fn lock_list(&self, locks: &serde_json::Value) -> Value {
        let listed = |name: &str| {
            let items = locks[name].as_array().into_iter().flatten().map(|lock| {
                plain_object(["name", "mode", "clientId"].map(|key| {
                    let text = lock[key].as_str().unwrap_or_default();
                    (key.to_string(), Value::String(text.into()))
                }))
            });
            (name.to_string(), Self::new_array(items.collect()))
        };
        plain_object([listed("held"), listed("pending")])
    }

    // grants every waiting request whose lock is free, in the order they were made
    fn grant_locks(&mut self) {
        let queue = self.lock_queue.borrow().clone();
        let mut granted_now = Vec::new();
        for (index, request) in queue.iter().enumerate() {
            if request.granted.get() || request.id != 0 {
                continue;
            }
            let held = queue
                .iter()
                .filter(|other| other.granted.get() && other.name == request.name);
            let earlier = queue[..index]
                .iter()
                .filter(|other| !other.granted.get() && other.name == request.name);
            let free = if request.shared {
                held.clone().all(|other| other.shared) && earlier.clone().all(|other| other.shared)
            } else {
                held.clone().next().is_none() && earlier.clone().next().is_none()
            };
            if free {
                request.granted.set(true);
                granted_now.push(request.clone());
            }
        }
        for request in granted_now {
            self.schedule_native_task(native(NavFunction::GrantLock(request)));
        }
    }

    fn request_lock(&mut self, arguments: Vec<Value>) -> Result<Value, ScriptError> {
        let mut arguments = arguments.into_iter();
        let name = arguments.next().unwrap_or(Value::Undefined);
        let name = self.coerce_string(name)?;
        let (options, callback) = match (arguments.next(), arguments.next()) {
            (Some(callback), None) => (Value::Undefined, callback),
            (Some(options), Some(callback)) => (options, callback),
            _ => (Value::Undefined, Value::Undefined),
        };
        if !is_callable(&callback) {
            return Ok(Value::Promise(self.rejected_promise("Failed to execute 'request' on 'LockManager': The callback provided as parameter 2 is not a function.")));
        }
        if name.starts_with('-') {
            let error = dom_exception("NotSupportedError", "Names starting with '-' are reserved.");
            return Ok(Value::Promise(self.rejected_promise_value(error)));
        }
        let option = |runtime: &mut Self, key: &str| -> Result<Value, ScriptError> {
            if is_primitive(&options) {
                return Ok(Value::Undefined);
            }
            runtime.get_property(&options, key)
        };
        let shared = match option(self, "mode")? {
            Value::Undefined => false,
            mode => {
                match self.coerce_string(mode)?.as_str() {
                    "shared" => true,
                    "exclusive" => false,
                    other => {
                        return Err(self.type_error(format!("The provided value '{other}' is not a valid enum value of type LockMode.")));
                    }
                }
            }
        };
        let if_available = option(self, "ifAvailable")?.truthy();
        let steal = option(self, "steal")?.truthy();
        let signal = match option(self, "signal")? {
            Value::AbortSignal(signal) => Some(signal),
            Value::Undefined => None,
            _ => {
                return Err(self.type_error("Failed to execute 'request' on 'LockManager': Failed to read the 'signal' property from 'LockOptions': Failed to convert value to 'AbortSignal'."));
            }
        };
        let unsupported = if steal && if_available {
            Some("The 'steal' and 'ifAvailable' options cannot be used together.")
        } else if steal && shared {
            Some("The 'steal' option may only be used with 'exclusive' locks.")
        } else if signal.is_some() && (steal || if_available) {
            Some("The 'signal' option may not be used with 'steal' or 'ifAvailable'.")
        } else {
            None
        };
        if let Some(reason) = unsupported {
            let error = dom_exception("NotSupportedError", reason);
            return Ok(Value::Promise(self.rejected_promise_value(error)));
        }
        if let Some(signal) = signal.as_ref().filter(|signal| signal.borrow().aborted) {
            let reason = signal
                .borrow()
                .reason
                .clone()
                .unwrap_or_else(abort_error_value);
            return Ok(Value::Promise(self.rejected_promise_value(reason)));
        }
        let asks_host = self.service_worker.line.is_some();
        let request = Rc::new(LockRequest {
            name,
            shared,
            callback,
            result: Self::pending_promise(),
            granted: Cell::new(false),
            taken: Cell::new(false),
            id: if asks_host {
                self.service_worker.next_ask()
            } else {
                0
            },
        });
        if let Some(signal) = signal {
            let given_up = NavFunction::LockGivenUp(request.clone(), signal.clone());
            let listener = self.native_function(native(given_up), "", 1);
            signal.borrow_mut().steps.push(listener);
        }
        self.lock_queue.borrow_mut().push(request.clone());
        if asks_host {
            self.tell_neighbors(
                serde_json::json!({
                    "do": "lock", "lock": request.id, "name": request.name, "shared": shared,
                    "available": if_available, "steal": steal,
                }),
                Vec::new(),
            );
            return Ok(Value::Promise(request.result.clone()));
        }
        if steal {
            let held: Vec<_> = (self.lock_queue.borrow().iter())
                .filter(|other| other.granted.get() && other.name == request.name)
                .cloned()
                .collect();
            for other in held {
                self.decide_lock(&other, LockWord::Stolen)?;
            }
        }
        self.grant_locks();
        if if_available && !request.granted.get() {
            self.decide_lock(&request, LockWord::Busy)?;
        }
        Ok(Value::Promise(request.result.clone()))
    }

    pub(super) fn hear_of_lock(&mut self, id: u64, word: LockWord) -> Result<(), ScriptError> {
        let request = (self.lock_queue.borrow().iter())
            .find(|request| request.id == id)
            .cloned();
        match request {
            Some(request) => self.decide_lock(&request, word),
            None => Ok(()),
        }
    }

    fn decide_lock(
        &mut self,
        request: &Rc<LockRequest>,
        word: LockWord,
    ) -> Result<(), ScriptError> {
        if word == LockWord::Granted {
            request.granted.set(true);
            self.schedule_native_task(native(NavFunction::GrantLock(request.clone())));
            return Ok(());
        }
        self.lock_queue
            .borrow_mut()
            .retain(|other| !Rc::ptr_eq(other, request));
        if word == LockWord::Stolen {
            let reason = dom_exception(
                "AbortError",
                "Lock broken by another request with the 'steal' option.",
            );
            self.settle_promise(&request.result, PromiseOutcome::Rejected(reason));
            return Ok(());
        }
        let outcome = self.call_function(
            request.callback.clone(),
            Value::Undefined,
            vec![Value::Null],
        );
        match outcome {
            Ok(value) => self.resolve_promise(&request.result, value)?,
            Err(error) => {
                let reason = self.take_thrown(error);
                self.settle_promise(&request.result, PromiseOutcome::Rejected(reason));
            }
        }
        Ok(())
    }

    // whether it was still there to let go of
    fn release_lock(&mut self, request: &Rc<LockRequest>) -> bool {
        let before = self.lock_queue.borrow().len();
        self.lock_queue
            .borrow_mut()
            .retain(|other| !Rc::ptr_eq(other, request));
        let released = self.lock_queue.borrow().len() < before;
        if released && request.id != 0 {
            let head = serde_json::json!({"do": "unlock", "lock": request.id});
            self.tell_neighbors(head, Vec::new());
        }
        self.grant_locks();
        released
    }

    #[cfg(feature = "media")]
    pub(super) fn media_error(&self, code: u16) -> ObjectHandle {
        let error = super::wake_lock::instance(&self.intrinsics.navigator_apis.media_error);
        for (name, value) in [
            ("code", Value::Number(f64::from(code))),
            (
                "message",
                Value::String("MEDIA_ELEMENT_ERROR: Format error".into()),
            ),
        ] {
            error
                .borrow_mut()
                .define(media_error_slot(name), Property::hidden(value));
        }
        error
    }

    pub(super) fn call_nav(
        &mut self,
        function: NavFunction,
        this: Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        let first = arguments.first().cloned().unwrap_or(Value::Undefined);
        match function {
            NavFunction::MediaError(name) => {
                let slot = media_error_slot(name);
                let held = match &this {
                    Value::Object(error) => error
                        .borrow()
                        .property(&slot)
                        .map(|property| property.slot.clone()),
                    _ => None,
                };
                match held {
                    Some(Slot::Data(value)) => Ok(value),
                    _ => Err(self.type_error("Illegal invocation")),
                }
            }
            NavFunction::PermissionsQuery => {
                if is_primitive(&first) {
                    return Ok(Value::Promise(self.rejected_promise("Failed to execute 'query' on 'Permissions': parameter 1 is not of type 'object'.")));
                }
                let name = self.get_property(&first, "name")?;
                let name = self.coerce_string(name)?;
                let feature = match name.as_str() {
                    "push" => Some(PageFeature::Notifications),
                    name => PageFeature::from_name(name),
                };
                let state = match feature {
                    Some(feature) => Some(self.feature_state(feature)),
                    None => permission_state(&name, self.wake_lock_permission()),
                };
                let Some(state) = state else {
                    return Ok(Value::Promise(self.rejected_promise(format!("Failed to execute 'query' on 'Permissions': The provided value '{name}' is not a valid enum value of type PermissionName."))));
                };
                let prototype = self.intrinsics.navigator_apis.permission_status.clone();
                let status = self.new_event_target(prototype);
                {
                    let mut status = status.borrow_mut();
                    status.insert("name".to_string(), Value::String(name.into()));
                    status.insert("state".to_string(), Value::String(state.into()));
                }
                if let Some(feature) = feature {
                    self.follow_status(&status, feature, state);
                }
                Ok(Value::Promise(
                    self.fulfilled_promise(Value::Object(status)),
                ))
            }
            NavFunction::StorageEstimate => {
                let usage = match self.lookup_global("localStorage") {
                    Some(Value::Storage(storage)) => storage.borrow().byte_size(),
                    _ => 0,
                };
                let (file_bytes, file_quota) = self.files.usage();
                let (cached, cache_quota) = (self.caches.used(), self.caches.quota());
                let estimate = plain_object([
                    (
                        "usage".to_string(),
                        Value::Number(usage as f64 + file_bytes as f64 + cached as f64),
                    ),
                    (
                        "quota".to_string(),
                        Value::Number(
                            MAX_STORAGE_FILE_BYTES as f64 + file_quota as f64 + cache_quota as f64,
                        ),
                    ),
                ]);
                Ok(Value::Promise(self.fulfilled_promise(estimate)))
            }
            // an app's storage lives in its own profile, which nothing clears behind its back
            NavFunction::StoragePersisted => {
                Ok(Value::Promise(self.fulfilled_promise(Value::Bool(true))))
            }
            NavFunction::LocksRequest => {
                let outcome = self.request_lock(arguments);
                self.promised(outcome)
            }
            NavFunction::EnumerateDevices => {
                let listed = self.list_devices();
                Ok(Value::Promise(listed.unwrap_or_else(|| {
                    self.fulfilled_promise(Self::new_array(Vec::new()))
                })))
            }
            NavFunction::GetUserMedia => {
                let constraints = arguments.first().cloned().unwrap_or(Value::Undefined);
                Ok(Value::Promise(match self.get_user_media(&constraints) {
                    Ok(opening) => opening,
                    Err(error) => {
                        let reason = self.take_thrown(error);
                        self.rejected_promise_value(reason)
                    }
                }))
            }
            NavFunction::GetDisplayMedia => Ok(Value::Promise(
                self.rejected_promise_value(dom_exception("NotAllowedError", "Permission denied")),
            )),
            NavFunction::DeviceField(name) => self.device_field(&this, name),
            NavFunction::DeviceJson => {
                let mut fields = Vec::with_capacity(DEVICE_FIELDS.len());
                for name in DEVICE_FIELDS {
                    fields.push((name.to_string(), self.device_field(&this, name)?));
                }
                Ok(plain_object(fields))
            }
            NavFunction::DeviceCapabilities => {
                let mut fields = Vec::new();
                for name in ["deviceId", "groupId"] {
                    fields.push((name.to_string(), self.device_field(&this, name)?));
                }
                Ok(plain_object(fields))
            }
            NavFunction::SupportedConstraints => Ok(plain_object(
                super::user_media::constraints()
                    .into_iter()
                    .map(|name| (name.to_string(), Value::Bool(true))),
            )),
            NavFunction::JavaEnabled => Ok(Value::Bool(false)),
            NavFunction::NoPlugins { member, .. } => Ok(match member {
                "length" => Value::Number(0.0),
                "refresh" => Value::Undefined,
                _ => Value::Null,
            }),
            NavFunction::LocksQuery if self.service_worker.line.is_some() => Ok(Value::Promise(
                self.ask_host(serde_json::json!({"do": "locks"}), Vec::new()),
            )),
            NavFunction::LocksQuery => {
                let queue = self.lock_queue.borrow().clone();
                let (held, pending): (Vec<_>, Vec<_>) =
                    queue.iter().partition(|request| request.granted.get());
                let held = held.iter().map(|request| self.lock_info(request)).collect();
                let pending = pending
                    .iter()
                    .map(|request| self.lock_info(request))
                    .collect();
                let snapshot = plain_object([
                    ("held".to_string(), Self::new_array(held)),
                    ("pending".to_string(), Self::new_array(pending)),
                ]);
                Ok(Value::Promise(self.fulfilled_promise(snapshot)))
            }
            NavFunction::GrantLock(request) => {
                if !request.granted.get() {
                    return Ok(Value::Undefined);
                }
                request.taken.set(true);
                let lock = self.host_record(
                    "Lock",
                    [
                        ("name", Value::String(request.name.clone().into())),
                        (
                            "mode",
                            Value::String(
                                if request.shared {
                                    "shared"
                                } else {
                                    "exclusive"
                                }
                                .into(),
                            ),
                        ),
                    ],
                );
                let outcome =
                    self.call_function(request.callback.clone(), Value::Undefined, vec![lock]);
                let promise = match outcome {
                    Ok(value) => self.promise_resolve(value)?,
                    Err(error) => {
                        let reason = self.take_thrown(error);
                        self.rejected_promise_value(reason)
                    }
                };
                let fulfilled = self.native_function(
                    native(NavFunction::LockSettled(request.clone(), true)),
                    "",
                    1,
                );
                let rejected =
                    self.native_function(native(NavFunction::LockSettled(request, false)), "", 1);
                self.promise_then(promise, Some(&fulfilled), Some(&rejected))?;
                Ok(Value::Undefined)
            }
            NavFunction::LockGivenUp(request, signal) => {
                if !request.taken.get() && self.release_lock(&request) {
                    request.granted.set(false);
                    let reason = signal
                        .borrow()
                        .reason
                        .clone()
                        .unwrap_or_else(abort_error_value);
                    self.settle_promise(&request.result, PromiseOutcome::Rejected(reason));
                }
                Ok(Value::Undefined)
            }
            NavFunction::LockSettled(request, fulfilled) => {
                // one that was stolen has its answer
                if !self.release_lock(&request) {
                    return Ok(Value::Undefined);
                }
                let outcome = if fulfilled {
                    PromiseOutcome::Fulfilled(first)
                } else {
                    PromiseOutcome::Rejected(first)
                };
                self.settle_promise(&request.result, outcome);
                Ok(Value::Undefined)
            }
            // every page is told of the same fast connection: a measured one would tell people apart
            NavFunction::Connection(name) => Ok(match name {
                "effectiveType" => Value::String("4g".into()),
                "rtt" => Value::Number(50.0),
                "downlink" => Value::Number(10.0),
                _ => Value::Bool(false),
            }),
            NavFunction::HasBeenActive => Ok(Value::Bool(self.activated_at.is_some())),
            NavFunction::IsActive => {
                Ok(Value::Bool(self.activated_at.is_some_and(|at| {
                    self.clock.saturating_sub(at) <= ACTIVATION_MILLISECONDS
                })))
            }
            NavFunction::KeySystemAccess => {
                let refusal = match self.refuse_key_system(&arguments) {
                    Ok(refusal) => refusal,
                    Err(error) => self.take_thrown(error),
                };
                Ok(Value::Promise(self.rejected_promise_value(refusal)))
            }
            NavFunction::SendBeacon => {
                let failed = "Failed to execute 'sendBeacon' on 'Navigator'";
                if arguments.is_empty() {
                    return Err(self.too_few_arguments(failed, 1, 0));
                }
                let url = Value::String(self.coerce_js_str(first)?);
                let target = self
                    .script_base()
                    .map(|base| extension_fetch::resolve(&base, &url.string_value()));
                if let Some(Err(_)) = target {
                    let url = url.string_value();
                    return Err(self.type_error(format!(
                        "{failed}: The URL argument is ill-formed or unsupported: {url}"
                    )));
                }
                let mut init = vec![
                    ("method".to_string(), Value::String("POST".into())),
                    ("keepalive".to_string(), Value::Bool(true)),
                    ("credentials".to_string(), Value::String("include".into())),
                    // only a blob can have a type that needs the server's leave
                    (
                        "mode".to_string(),
                        Value::String(
                            match arguments.get(1) {
                                Some(Value::Blob(_)) => "cors",
                                _ => "no-cors",
                            }
                            .into(),
                        ),
                    ),
                ];
                if let Some(body) = arguments
                    .get(1)
                    .filter(|body| !matches!(body, Value::Undefined | Value::Null))
                {
                    init.push(("body".to_string(), body.clone()));
                }
                // the engine's own fetch, whatever the page has put in its place
                let sent =
                    self.call_builtin(Rc::new(Builtin::Fetch), vec![url, plain_object(init)])?;
                if let Value::Promise(sent) = sent {
                    sent.borrow_mut().handled = true;
                }
                Ok(Value::Bool(true))
            }
            NavFunction::BarVisible => Ok(Value::Bool(true)),
            NavFunction::PostTask => Ok(self.post_task(&arguments)),
            NavFunction::Yield => Ok(self.yield_task()),
            NavFunction::SetPriority => self.set_task_priority(&this, &arguments),
            NavFunction::AnyTaskSignal => self.any_signal("TaskSignal", &arguments),
            NavFunction::RunTask(task) => {
                self.run_posted(&task)?;
                Ok(Value::Undefined)
            }
            NavFunction::Aborted(task) => {
                self.abort_posted(&task);
                Ok(Value::Undefined)
            }
            NavFunction::MediaInfo { encoding } => {
                Ok(self.media_capabilities_info(encoding, &this, &first))
            }
            NavFunction::WakeLock(member) => self.call_wake_lock(member, &this, &first),
            NavFunction::PictureInPictureSize { height } => {
                let size = self.picture_in_picture_size(&this)?;
                Ok(Value::Number(f64::from(if height {
                    size.1
                } else {
                    size.0
                })))
            }
            NavFunction::Cookies(member) => self.call_cookie_store(member, &this, &arguments),
            NavFunction::CryptoKey(member) => self.crypto_key_member(member, &this),
            NavFunction::Gamepad(member) => self.call_gamepad(member, &this, &arguments),
            NavFunction::MediaSession(member) => self.call_media_session(member, &this, &arguments),
            NavFunction::Place(member) => self.call_places(member, &this, &arguments),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protected_media_is_refused_the_way_players_look_for() {
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(Document::new())));
        runtime
            .execute(
                r#"
                const ask = (...given) => navigator.requestMediaKeySystemAccess(...given)
                    .then(() => "granted", (error) => error.name + ": " + error.message);
                (async () => {
                    for (const given of [["com.widevine.alpha", [{}]], ["", [{}]], ["a", []], ["a"]])
                        console.log(await ask(...given));
                })();
                "#,
            )
            .expect("the script should run");
        assert_eq!(
            runtime.logs(),
            [
                "NotSupportedError: Unsupported keySystem or supportedConfigurations.",
                "TypeError: The keySystem parameter is empty.",
                "TypeError: The supportedConfigurations parameter is empty.",
                "TypeError: Failed to execute 'requestMediaKeySystemAccess' on 'Navigator': 2 arguments required, but only 1 present.",
            ]
        );
    }

    #[cfg(feature = "webgpu")]
    #[test]
    fn capture_and_webgpu_answer_that_ceri_has_none_and_a_page_without_a_host_has_no_service_worker()
     {
        let document =
            crate::dom::Document::parse(r#"<p id="out"></p>"#).expect("document should parse");
        let document = Rc::new(RefCell::new(document));
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime
            .execute(
                r#"
                const seen = [];
                (async () => {
                    seen.push(navigator.mediaDevices instanceof MediaDevices, navigator.mediaDevices instanceof EventTarget);
                    seen.push((await navigator.mediaDevices.enumerateDevices()).length);
                    await navigator.mediaDevices.getUserMedia({ video: true }).catch((error) => seen.push(error.name));
                    await navigator.mediaDevices.getUserMedia({}).catch((error) => seen.push(error.name));
                    seen.push(navigator.serviceWorker.controller, (await navigator.serviceWorker.getRegistrations()).length);
                    await navigator.serviceWorker.register("/sw.js").catch((error) => seen.push(error.name));
                    seen.push(navigator.gpu instanceof GPU, (await navigator.gpu.requestAdapter()) instanceof GPUAdapter, navigator.gpu.getPreferredCanvasFormat());
                    seen.push(new DOMQuad() instanceof DOMQuad);
                    document.getElementById("out").textContent = seen.join("|");
                })();
                "#,
            )
            .expect("script should run");
        let out = document.borrow().find_element_by_id("out").unwrap();
        assert_eq!(
            document.borrow().element_text_content(out).as_deref(),
            Some(
                "true|true|0|NotAllowedError|TypeError||0|NotSupportedError|true|true|bgra8unorm|true"
            )
        );
    }

    #[test]
    fn navigator_apis_answer_and_locks_take_turns() {
        let document =
            crate::dom::Document::parse(r#"<p id="out">idle</p>"#).expect("document should parse");
        let document = Rc::new(RefCell::new(document));
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime
            .execute(
                r#"
                const seen = [];
                (async () => {
                    const clipboard = await navigator.permissions.query({ name: "clipboard-read" });
                    const camera = await navigator.permissions.query({ name: "camera" });
                    seen.push(clipboard.state, camera.state, clipboard instanceof EventTarget);
                    try { await navigator.permissions.query({ name: "nonsense" }); } catch (error) { seen.push(error.name); }
                    const estimate = await navigator.storage.estimate();
                    seen.push(typeof estimate.usage, estimate.quota > 0, await navigator.storage.persisted());
                    const order = [];
                    const first = navigator.locks.request("doc", async (lock) => {
                        order.push("a:" + lock.mode);
                        await new Promise((done) => setTimeout(done, 5));
                        order.push("a-done");
                        return "first";
                    });
                    const second = navigator.locks.request("doc", () => { order.push("b"); return "second"; });
                    const skipped = await navigator.locks.request("doc", { ifAvailable: true }, (lock) => lock === null ? "skipped" : "got");
                    const snapshot = await navigator.locks.query();
                    seen.push(skipped, snapshot.held.length + "/" + snapshot.pending.length);
                    seen.push(await first, await second, order.join(","));
                    const giver = new AbortController();
                    const given = navigator.locks.request("doc", { signal: giver.signal }, () => order.push("c"));
                    const next = navigator.locks.request("doc", () => "next");
                    giver.abort("given up");
                    seen.push(await given.catch((reason) => reason), await next, order.length);
                    await navigator.locks.request("doc", { mode: "x" }, () => {}).catch((error) => seen.push(error.name));
                    seen.push(navigator.userActivation.hasBeenActive, navigator.userActivation.isActive);
                    const steps = [];
                    const later = scheduler.postTask(() => { steps.push("task"); return 7; }, { delay: 2 });
                    await scheduler.yield();
                    steps.push("yielded");
                    steps.push(await later);
                    const controller = new AbortController();
                    const dropped = scheduler.postTask(() => "ran", { delay: 50, signal: controller.signal });
                    controller.abort();
                    try { await dropped; } catch (error) { steps.push(error.name); }
                    seen.push(steps.join(","), typeof navigator.sendBeacon);
                    document.getElementById("out").textContent = seen.join("|");
                })();
                "#,
            )
            .expect("script should run");
        for _ in 0..20 {
            runtime.advance_time(5).expect("timers should run");
        }
        let out = document.borrow().find_element_by_id("out").unwrap();
        assert_eq!(
            document.borrow().element_text_content(out).as_deref(),
            Some(
                "granted|denied|true|TypeError|number|true|true|skipped|1/1|first|second|a:exclusive,a-done,b|given up|next|3|TypeError|false|false|yielded,task,7,AbortError|function"
            )
        );
        runtime.set_pointer_button(0, true);
        runtime
            .execute("document.getElementById('out').textContent = [navigator.userActivation.hasBeenActive, navigator.userActivation.isActive].join();")
            .expect("script should run");
        assert_eq!(
            document.borrow().element_text_content(out).as_deref(),
            Some("true,true")
        );
    }

    #[test]
    fn the_connection_tells_every_page_the_same() {
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(
            Document::parse("<p></p>").expect("document should parse"),
        )));
        runtime
            .execute(
                r#"
                const { connection } = navigator;
                console.log(connection instanceof NetworkInformation, connection instanceof EventTarget, String(connection));
                console.log(connection.effectiveType, connection.rtt, connection.downlink, connection.saveData, connection.onchange);
                console.log(connection === navigator.connection, "connection" in navigator);
                try { Object.getOwnPropertyDescriptor(NetworkInformation.prototype, "saveData").get.call({}); }
                catch (error) { console.log(error.name); }
                "#,
            )
            .expect("script should run");
        assert_eq!(
            runtime.logs(),
            [
                "true true [object NetworkInformation]",
                "4g 50 10 false null",
                "true true",
                "TypeError"
            ]
        );
    }
}
