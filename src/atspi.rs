// linux at-spi2 accessibility adapter over the pure-rust d-bus client and engine snapshots

use crate::dbus::{Bus, METHOD_CALL, Message, NO_REPLY_EXPECTED, Value};
use ceri_engine::{
    A11yNode, AccessibilityAction, AccessibilitySnapshot, LivePoliteness, SharedAccessibility,
    Toggle, WindowAccessibility, diff_accessibility_snapshots,
};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

pub const ROOT_PATH: &str = "/org/a11y/atspi/accessible/root";
pub const NULL_PATH: &str = "/org/a11y/atspi/null";
pub const CACHE_PATH: &str = "/org/a11y/atspi/cache";

const A11Y_BUS_NAME: &str = "org.a11y.Bus";
const A11Y_BUS_PATH: &str = "/org/a11y/bus";
const A11Y_STATUS_IFACE: &str = "org.a11y.Status";
const REGISTRY_NAME: &str = "org.a11y.atspi.Registry";

const IFACE_ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const IFACE_APPLICATION: &str = "org.a11y.atspi.Application";
const IFACE_COMPONENT: &str = "org.a11y.atspi.Component";
const IFACE_ACTION: &str = "org.a11y.atspi.Action";
const IFACE_TEXT: &str = "org.a11y.atspi.Text";
const IFACE_EDITABLE_TEXT: &str = "org.a11y.atspi.EditableText";
const IFACE_VALUE: &str = "org.a11y.atspi.Value";
const IFACE_DOCUMENT: &str = "org.a11y.atspi.Document";
const IFACE_CACHE: &str = "org.a11y.atspi.Cache";
const IFACE_SOCKET: &str = "org.a11y.atspi.Socket";
const IFACE_EVENT_OBJECT: &str = "org.a11y.atspi.Event.Object";
const IFACE_EVENT_FOCUS: &str = "org.a11y.atspi.Event.Focus";
const IFACE_PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const IFACE_INTROSPECTABLE: &str = "org.freedesktop.DBus.Introspectable";
const IFACE_PEER: &str = "org.freedesktop.DBus.Peer";

// atspi coordinate spaces from atspi-constants.h
const COORD_TYPE_SCREEN: u32 = 0;
const COORD_TYPE_WINDOW: u32 = 1;
const COORD_TYPE_PARENT: u32 = 2;

// atspi component layers from atspi-constants.h
const LAYER_WIDGET: u32 = 3;
const LAYER_WINDOW: u32 = 7;

// atspi role enum values from atspi-constants.h
const ROLE_CHECK_BOX: u32 = 7;
const ROLE_COLUMN_HEADER: u32 = 10;
const ROLE_COMBO_BOX: u32 = 11;
const ROLE_DIALOG: u32 = 16;
const ROLE_FRAME: u32 = 23;
const ROLE_IMAGE: u32 = 27;
const ROLE_LABEL: u32 = 29;
const ROLE_LIST: u32 = 31;
const ROLE_LIST_ITEM: u32 = 32;
const ROLE_MENU: u32 = 33;
const ROLE_MENU_ITEM: u32 = 35;
const ROLE_PAGE_TAB: u32 = 37;
const ROLE_PAGE_TAB_LIST: u32 = 38;
const ROLE_PASSWORD_TEXT: u32 = 40;
const ROLE_PROGRESS_BAR: u32 = 42;
const ROLE_BUTTON: u32 = 43;
const ROLE_RADIO_BUTTON: u32 = 44;
const ROLE_ROW_HEADER: u32 = 47;
const ROLE_SEPARATOR: u32 = 50;
const ROLE_SLIDER: u32 = 51;
const ROLE_SPIN_BUTTON: u32 = 52;
const ROLE_TABLE: u32 = 55;
const ROLE_TABLE_CELL: u32 = 56;
const ROLE_TOGGLE_BUTTON: u32 = 62;
const ROLE_TOOL_BAR: u32 = 63;
const ROLE_TOOL_TIP: u32 = 64;
const ROLE_TREE: u32 = 65;
const ROLE_PARAGRAPH: u32 = 73;
const ROLE_APPLICATION: u32 = 75;
const ROLE_ENTRY: u32 = 79;
const ROLE_HEADING: u32 = 83;
const ROLE_SECTION: u32 = 85;
const ROLE_FORM: u32 = 87;
const ROLE_LINK: u32 = 88;
const ROLE_TABLE_ROW: u32 = 90;
const ROLE_DOCUMENT_WEB: u32 = 95;
const ROLE_LIST_BOX: u32 = 98;
const ROLE_GROUPING: u32 = 99;
const ROLE_ARTICLE: u32 = 109;
const ROLE_LANDMARK: u32 = 110;
const ROLE_STATIC: u32 = 116;
const ROLE_SWITCH: u32 = 130;

// atspi state bit indices from atspi-constants.h
const STATE_ACTIVE: u32 = 1;
const STATE_CHECKED: u32 = 4;
const STATE_EDITABLE: u32 = 7;
const STATE_ENABLED: u32 = 8;
const STATE_FOCUSABLE: u32 = 11;
const STATE_FOCUSED: u32 = 12;
const STATE_RESIZABLE: u32 = 21;
const STATE_SENSITIVE: u32 = 24;
const STATE_SHOWING: u32 = 25;
const STATE_SINGLE_LINE: u32 = 26;
const STATE_VISIBLE: u32 = 30;
const STATE_INDETERMINATE: u32 = 32;
const STATE_CHECKABLE: u32 = 41;
const STATE_READ_ONLY: u32 = 43;

// atspi live politeness values from atspi-constants.h (AtspiLive)
const ATSPI_LIVE_POLITE: i32 = 1;
const ATSPI_LIVE_ASSERTIVE: i32 = 2;

type Reply = Result<Vec<Value>, (&'static str, String)>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct StateSet([u32; 2]);

impl StateSet {
    fn set(&mut self, bit: u32) {
        let word = (bit / 32) as usize;
        if let Some(slot) = self.0.get_mut(word) {
            *slot |= 1u32 << (bit % 32);
        }
    }

    fn to_dbus(self) -> Value {
        Value::Array(
            "u".into(),
            vec![Value::Uint32(self.0[0]), Value::Uint32(self.0[1])],
        )
    }
}

struct WindowEntry {
    id: u64,
    label: String,
    title: String,
    position: (i32, i32),
    size: (u32, u32),
    scale: f64,
    shared: Arc<SharedAccessibility>,
    last_focused: u64,
    last_snapshot: Option<Arc<AccessibilitySnapshot>>,
}

impl WindowEntry {
    fn frame_path(&self) -> String {
        format!("/org/a11y/atspi/accessible/w{}", self.id)
    }

    fn node_path(&self, raw_id: u64) -> String {
        format!("/org/a11y/atspi/accessible/w{}/n{raw_id}", self.id)
    }
}

struct AdapterState {
    app_name: String,
    app_id: AtomicI32,
    desktop_parent: Mutex<Option<(String, String)>>,
    next_window_id: AtomicU64,
    windows: Mutex<BTreeMap<u64, WindowEntry>>,
}

impl AdapterState {
    fn new(app_name: String) -> Self {
        Self {
            app_name,
            app_id: AtomicI32::new(std::process::id() as i32),
            desktop_parent: Mutex::new(None),
            next_window_id: AtomicU64::new(1),
            windows: Mutex::new(BTreeMap::new()),
        }
    }

    fn lock_windows(&self) -> std::sync::MutexGuard<'_, BTreeMap<u64, WindowEntry>> {
        self.windows.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn parent_ref(&self) -> (String, String) {
        self.desktop_parent
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .unwrap_or_else(|| (String::new(), NULL_PATH.to_string()))
    }
}

pub struct AtSpiAdapter {
    bus: Arc<Bus>,
    state: Arc<AdapterState>,
    embedded: Mutex<bool>,
}

pub struct AtSpiWindowHandle {
    adapter: Arc<AtSpiAdapter>,
    window_id: u64,
}

impl WindowAccessibility for AtSpiWindowHandle {
    fn rebind(&self, shared: Arc<SharedAccessibility>) {
        self.adapter.rebind_window(self.window_id, shared);
    }

    fn sync_focus(&self) {
        self.adapter.sync_focus(self.window_id);
    }

    fn update_bounds(&self, position: (i32, i32), size: (u32, u32), scale: f64) {
        self.adapter
            .update_window_bounds(self.window_id, position, size, scale);
    }

    fn update_title(&self, title: &str) {
        self.adapter.update_window_title(self.window_id, title);
    }

    fn close(&self) {
        self.adapter.detach_window(self.window_id);
    }
}

impl Drop for AtSpiWindowHandle {
    fn drop(&mut self) {
        self.adapter.detach_window(self.window_id);
    }
}

// queries the session bus for the dedicated at-spi2 accessibility bus address
pub fn discover_bus_address() -> Result<String, String> {
    if let Ok(address) = std::env::var("AT_SPI_BUS_ADDRESS")
        && !address.is_empty()
    {
        return Ok(address);
    }
    let session = crate::dbus::session_address()?;
    discover_bus_address_on(&session)
}

pub fn discover_bus_address_on(session_address: &str) -> Result<String, String> {
    let session = Bus::at(session_address, |_, _| {})?;
    let reply = session.call(Message::call(
        A11Y_BUS_NAME,
        A11Y_BUS_PATH,
        A11Y_BUS_NAME,
        "GetAddress",
        Vec::new(),
    ));
    session.close();
    let address = reply?
        .first()
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .ok_or_else(|| "org.a11y.Bus returned no accessibility bus address".to_string())?;
    Ok(address)
}

pub fn accessibility_enabled_on(session_address: &str) -> bool {
    let Ok(session) = Bus::at(session_address, |_, _| {}) else {
        return false;
    };
    let read_flag = |property: &str| {
        session
            .call(Message::call(
                A11Y_BUS_NAME,
                A11Y_BUS_PATH,
                IFACE_PROPERTIES,
                "Get",
                vec![Value::str(A11Y_STATUS_IFACE), Value::str(property)],
            ))
            .ok()
            .and_then(|body| body.first().and_then(Value::as_bool))
            .unwrap_or(false)
    };
    let enabled = read_flag("IsEnabled") || read_flag("ScreenReaderEnabled");
    session.close();
    enabled
}

impl AtSpiAdapter {
    // connects only when assistive technology is active or an explicit a11y bus address is set
    pub fn connect_if_enabled(app_name: impl Into<String>) -> Option<Arc<Self>> {
        let address = if let Ok(explicit) = std::env::var("AT_SPI_BUS_ADDRESS")
            && !explicit.is_empty()
        {
            explicit
        } else {
            let session = crate::dbus::session_address().ok()?;
            if !accessibility_enabled_on(&session) {
                return None;
            }
            discover_bus_address_on(&session).ok()?
        };
        Self::connect_at(&address, app_name).ok()
    }

    pub fn connect_at(bus_address: &str, app_name: impl Into<String>) -> Result<Arc<Self>, String> {
        let state = Arc::new(AdapterState::new(app_name.into()));
        let handler_state = state.clone();
        let bus = Bus::at(bus_address, move |bus, message| {
            handle_message(bus, &handler_state, message);
        })?;
        let embedded = embed_in_registry(&bus, &state);
        Ok(Arc::new(Self {
            bus,
            state,
            embedded: Mutex::new(embedded),
        }))
    }

    pub fn unique_name(&self) -> &str {
        self.bus.unique_name()
    }

    pub fn attach_window(
        self: &Arc<Self>,
        label: impl Into<String>,
        title: impl Into<String>,
        shared: Arc<SharedAccessibility>,
    ) -> AtSpiWindowHandle {
        let id = self.state.next_window_id.fetch_add(1, Ordering::Relaxed);
        let entry = WindowEntry {
            id,
            label: label.into(),
            title: title.into(),
            position: (0, 0),
            size: (0, 0),
            scale: 1.0,
            shared,
            last_focused: 0,
            last_snapshot: None,
        };
        let frame_path = entry.frame_path();
        let index = {
            let mut windows = self.state.lock_windows();
            windows.insert(id, entry);
            windows.keys().position(|key| *key == id).unwrap_or(0) as i32
        };
        self.emit_children_changed(ROOT_PATH, "add", index, &frame_path);
        AtSpiWindowHandle {
            adapter: self.clone(),
            window_id: id,
        }
    }

    pub fn window_frame_path(&self, window_id: u64) -> String {
        format!("/org/a11y/atspi/accessible/w{window_id}")
    }

    pub fn rebind_window(&self, window_id: u64, shared: Arc<SharedAccessibility>) {
        let mut windows = self.state.lock_windows();
        if let Some(entry) = windows.get_mut(&window_id) {
            entry.shared = shared;
            entry.last_focused = 0;
            entry.last_snapshot = None;
        }
    }

    pub fn update_window_bounds(
        &self,
        window_id: u64,
        position: (i32, i32),
        size: (u32, u32),
        scale: f64,
    ) {
        let mut windows = self.state.lock_windows();
        if let Some(entry) = windows.get_mut(&window_id) {
            entry.position = position;
            entry.size = size;
            entry.scale = if scale.is_finite() && scale > 0.0 {
                scale
            } else {
                1.0
            };
        }
    }

    pub fn update_window_title(&self, window_id: u64, title: &str) {
        let changed = {
            let mut windows = self.state.lock_windows();
            let Some(entry) = windows.get_mut(&window_id) else {
                return;
            };
            if entry.title == title {
                return;
            }
            entry.title = title.to_string();
            entry.frame_path()
        };
        self.emit_property_change(&changed, "accessible-name", Value::str(title));
    }

    pub fn sync_focus(&self, window_id: u64) {
        let (focus_transition, announcements) = {
            let mut windows = self.state.lock_windows();
            let Some(entry) = windows.get_mut(&window_id) else {
                return;
            };
            if !entry.shared.is_active() {
                return;
            }
            let Some(snapshot) = entry.shared.current() else {
                return;
            };
            let diff = diff_accessibility_snapshots(entry.last_snapshot.as_deref(), &snapshot);
            entry.last_snapshot = Some(snapshot.clone());

            let focused_raw = snapshot
                .focused
                .and_then(|idx| snapshot.nodes.get(idx))
                .map_or(0, |node| node.node.raw());
            let focus_transition = if focused_raw != entry.last_focused {
                let prev = entry.last_focused;
                entry.last_focused = focused_raw;
                Some((
                    (prev != 0).then(|| entry.node_path(prev)),
                    (focused_raw != 0).then(|| entry.node_path(focused_raw)),
                ))
            } else {
                None
            };
            let announcements: Vec<(String, String, LivePoliteness)> = diff
                .live_announcements
                .into_iter()
                .map(|ann| (entry.node_path(ann.raw_id), ann.text, ann.politeness))
                .collect();
            (focus_transition, announcements)
        };
        if let Some((prev_path, next_path)) = focus_transition {
            if let Some(prev_path) = prev_path {
                self.emit_state_changed(&prev_path, "focused", false);
            }
            if let Some(next_path) = next_path {
                self.emit_state_changed(&next_path, "focused", true);
                self.emit_focus(&next_path);
            }
        }
        for (path, text, politeness) in announcements {
            self.emit_announcement(&path, &text, politeness);
        }
    }

    pub fn detach_window(&self, window_id: u64) {
        let removed = {
            let mut windows = self.state.lock_windows();
            let index = windows.keys().position(|key| *key == window_id);
            windows
                .remove(&window_id)
                .map(|entry| (index.unwrap_or(0) as i32, entry.frame_path()))
        };
        if let Some((index, path)) = removed {
            self.emit_children_changed(ROOT_PATH, "remove", index, &path);
            let _ = self.bus.send(&Message::signal(
                CACHE_PATH,
                IFACE_CACHE,
                "RemoveAccessible",
                vec![obj_ref(self.bus.unique_name(), &path)],
            ));
        }
    }

    pub fn close(&self) {
        let was_embedded = {
            let mut slot = self.embedded.lock().unwrap_or_else(PoisonError::into_inner);
            std::mem::replace(&mut *slot, false)
        };
        if was_embedded {
            let mut unembed = Message::call(
                REGISTRY_NAME,
                ROOT_PATH,
                IFACE_SOCKET,
                "Unembed",
                vec![obj_ref(self.bus.unique_name(), ROOT_PATH)],
            );
            unembed.flags = NO_REPLY_EXPECTED;
            let _ = self.bus.send(&unembed);
        }
        self.bus.close();
    }

    fn emit_state_changed(&self, path: &str, state: &str, active: bool) {
        let _ = self.bus.send(&Message::signal(
            path,
            IFACE_EVENT_OBJECT,
            "StateChanged",
            vec![
                Value::str(state),
                Value::Int32(i32::from(active)),
                Value::Int32(0),
                Value::variant(Value::Int32(0)),
                Value::dict([]),
            ],
        ));
    }

    fn emit_focus(&self, path: &str) {
        let _ = self.bus.send(&Message::signal(
            path,
            IFACE_EVENT_FOCUS,
            "Focus",
            vec![
                Value::str(""),
                Value::Int32(0),
                Value::Int32(0),
                Value::variant(Value::Int32(0)),
                Value::dict([]),
            ],
        ));
    }

    fn emit_children_changed(&self, parent_path: &str, operation: &str, index: i32, child: &str) {
        let _ = self.bus.send(&Message::signal(
            parent_path,
            IFACE_EVENT_OBJECT,
            "ChildrenChanged",
            vec![
                Value::str(operation),
                Value::Int32(index),
                Value::Int32(0),
                Value::variant(obj_ref(self.bus.unique_name(), child)),
                Value::dict([]),
            ],
        ));
    }

    fn emit_property_change(&self, path: &str, property: &str, value: Value) {
        let _ = self.bus.send(&Message::signal(
            path,
            IFACE_EVENT_OBJECT,
            "PropertyChange",
            vec![
                Value::str(property),
                Value::Int32(0),
                Value::Int32(0),
                Value::variant(value),
                Value::dict([]),
            ],
        ));
    }

    fn emit_announcement(&self, path: &str, text: &str, politeness: LivePoliteness) {
        let level = match politeness {
            LivePoliteness::Assertive => ATSPI_LIVE_ASSERTIVE,
            LivePoliteness::Polite | LivePoliteness::Off => ATSPI_LIVE_POLITE,
        };
        let _ = self.bus.send(&Message::signal(
            path,
            IFACE_EVENT_OBJECT,
            "Announcement",
            vec![
                Value::str(""),
                Value::Int32(level),
                Value::Int32(0),
                Value::variant(Value::str(text)),
                Value::dict([]),
            ],
        ));
    }
}

impl Drop for AtSpiAdapter {
    fn drop(&mut self) {
        self.close();
    }
}

impl AtSpiWindowHandle {
    pub fn window_id(&self) -> u64 {
        self.window_id
    }

    pub fn frame_path(&self) -> String {
        self.adapter.window_frame_path(self.window_id)
    }
}

fn embed_in_registry(bus: &Bus, state: &AdapterState) -> bool {
    let reply = bus.call(Message::call(
        REGISTRY_NAME,
        ROOT_PATH,
        IFACE_SOCKET,
        "Embed",
        vec![obj_ref(bus.unique_name(), ROOT_PATH)],
    ));
    let Ok(body) = reply else {
        return false;
    };
    if let Some(socket) = body.first()
        && let [bus_name, path] = socket.items()
        && let (Some(bus_name), Some(path)) = (bus_name.as_str(), path.as_str())
    {
        *state
            .desktop_parent
            .lock()
            .unwrap_or_else(PoisonError::into_inner) =
            Some((bus_name.to_string(), path.to_string()));
    }
    true
}

fn obj_ref(bus_name: &str, path: &str) -> Value {
    Value::Struct(vec![Value::str(bus_name), Value::Path(path.to_string())])
}

fn null_ref() -> Value {
    obj_ref("", NULL_PATH)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TargetPath {
    AppRoot,
    Cache,
    WindowFrame(u64),
    Node(u64, u64),
}

fn parse_path(path: &str) -> Option<TargetPath> {
    if path == ROOT_PATH {
        return Some(TargetPath::AppRoot);
    }
    if path == CACHE_PATH {
        return Some(TargetPath::Cache);
    }
    let rest = path.strip_prefix("/org/a11y/atspi/accessible/w")?;
    if let Some((win, node)) = rest.split_once("/n") {
        let win_id = win.parse::<u64>().ok()?;
        let raw_id = node.parse::<u64>().ok()?;
        return Some(TargetPath::Node(win_id, raw_id));
    }
    let win_id = rest.parse::<u64>().ok()?;
    Some(TargetPath::WindowFrame(win_id))
}

fn handle_message(bus: &Bus, state: &AdapterState, message: Message) {
    if message.kind != METHOD_CALL {
        return;
    }
    let reply = dispatch(bus.unique_name(), state, &message);
    if message.wants_reply() {
        let response = match reply {
            Ok(body) => message.reply(body),
            Err((name, text)) => message.error(name, &text),
        };
        let _ = bus.send(&response);
    }
}

fn invalid_args(text: impl Into<String>) -> (&'static str, String) {
    ("org.freedesktop.DBus.Error.InvalidArgs", text.into())
}

fn unknown_method(path: &str, member: &str) -> (&'static str, String) {
    (
        "org.freedesktop.DBus.Error.UnknownMethod",
        format!("{path} has no method {member}"),
    )
}

fn unknown_object(path: &str) -> (&'static str, String) {
    (
        "org.freedesktop.DBus.Error.UnknownObject",
        format!("no accessible object at {path}"),
    )
}

fn dispatch(bus_name: &str, state: &AdapterState, message: &Message) -> Reply {
    let path = message.path.as_deref().unwrap_or_default();
    let member = message.member.as_deref().unwrap_or_default();
    let interface = message.interface.as_deref();
    let on = |wanted: &str| interface.is_none_or(|iface| iface == wanted);

    if member == "Ping" && on(IFACE_PEER) {
        return Ok(Vec::new());
    }
    if member == "GetMachineId" && on(IFACE_PEER) {
        return Ok(vec![Value::str("ceri")]);
    }
    if member == "Introspect" && on(IFACE_INTROSPECTABLE) {
        return Ok(vec![Value::str(introspection_xml(path, state))]);
    }

    let Some(target) = parse_path(path) else {
        return Err(unknown_object(path));
    };

    if on(IFACE_PROPERTIES) && matches!(member, "Get" | "GetAll" | "Set") {
        return dispatch_properties(bus_name, state, target, member, &message.body);
    }

    match target {
        TargetPath::AppRoot => dispatch_app_root(bus_name, state, member, interface, &message.body),
        TargetPath::Cache => {
            if member == "GetItems" && on(IFACE_CACHE) {
                Ok(vec![build_cache_items(bus_name, state)])
            } else {
                Err(unknown_method(path, member))
            }
        }
        TargetPath::WindowFrame(win_id) => {
            dispatch_window_frame(bus_name, state, win_id, member, interface, &message.body)
        }
        TargetPath::Node(win_id, raw_id) => dispatch_node(
            bus_name,
            state,
            win_id,
            raw_id,
            member,
            interface,
            &message.body,
        ),
    }
}

fn dispatch_properties(
    bus_name: &str,
    state: &AdapterState,
    target: TargetPath,
    member: &str,
    body: &[Value],
) -> Reply {
    let iface = body.first().and_then(Value::as_str).unwrap_or_default();
    let prop = body.get(1).and_then(Value::as_str).unwrap_or_default();

    if member == "Set" {
        let value = body.get(2);
        return match (target, iface, prop) {
            (TargetPath::AppRoot, IFACE_APPLICATION, "Id") => {
                let id = value
                    .and_then(Value::as_i64)
                    .ok_or_else(|| invalid_args("Application.Id expects i32"))?;
                state.app_id.store(id as i32, Ordering::Relaxed);
                Ok(Vec::new())
            }
            (TargetPath::Node(win_id, raw_id), IFACE_VALUE, "CurrentValue") => {
                let next = value
                    .and_then(Value::as_f64)
                    .ok_or_else(|| invalid_args("Value.CurrentValue expects f64"))?;
                set_node_numeric_value(state, win_id, raw_id, next)?;
                Ok(Vec::new())
            }
            _ => Err((
                "org.freedesktop.DBus.Error.PropertyReadOnly",
                format!("{iface}.{prop} is read-only"),
            )),
        };
    }

    let props = properties_for(bus_name, state, target, iface)?;
    match member {
        "GetAll" => Ok(vec![Value::dict(props)]),
        "Get" => props
            .into_iter()
            .find(|(name, _)| *name == prop)
            .map(|(_, value)| vec![Value::variant(value)])
            .ok_or_else(|| invalid_args(format!("no property {iface}.{prop}"))),
        _ => Err(invalid_args(format!("unknown property op {member}"))),
    }
}

fn properties_for(
    bus_name: &str,
    state: &AdapterState,
    target: TargetPath,
    iface: &str,
) -> Result<Vec<(&'static str, Value)>, (&'static str, String)> {
    match target {
        TargetPath::AppRoot => match iface {
            IFACE_ACCESSIBLE => {
                let (p_bus, p_path) = state.parent_ref();
                let count = state.lock_windows().len() as i32;
                Ok(vec![
                    ("Name", Value::str(state.app_name.as_str())),
                    ("Description", Value::str("")),
                    ("Parent", obj_ref(&p_bus, &p_path)),
                    ("ChildCount", Value::Int32(count)),
                    ("Locale", Value::str(default_locale())),
                    ("AccessibleId", Value::str("ceri-app")),
                    ("HelpText", Value::str("")),
                ])
            }
            IFACE_APPLICATION => Ok(vec![
                ("ToolkitName", Value::str("Ceri")),
                ("Version", Value::str(env!("CARGO_PKG_VERSION"))),
                ("AtspiVersion", Value::str("2.1")),
                ("Id", Value::Int32(state.app_id.load(Ordering::Relaxed))),
            ]),
            _ => Ok(Vec::new()),
        },
        TargetPath::Cache => Ok(Vec::new()),
        TargetPath::WindowFrame(win_id) => {
            let (entry_title, label, shared) = {
                let windows = state.lock_windows();
                let entry = windows
                    .get(&win_id)
                    .ok_or_else(|| unknown_object(&format!("w{win_id}")))?;
                (
                    entry.title.clone(),
                    entry.label.clone(),
                    entry.shared.clone(),
                )
            };
            // drop windows mutex before potentially waiting on the engine worker snapshot
            let snap = shared.activate_and_fetch();
            let has_doc = snap.as_ref().is_some_and(|s| !s.nodes.is_empty());
            let title = if entry_title.is_empty() {
                snap.as_ref().map_or_else(String::new, |s| s.title.clone())
            } else {
                entry_title
            };
            match iface {
                IFACE_ACCESSIBLE => Ok(vec![
                    ("Name", Value::str(title)),
                    ("Description", Value::str("")),
                    ("Parent", obj_ref(bus_name, ROOT_PATH)),
                    ("ChildCount", Value::Int32(i32::from(has_doc))),
                    ("Locale", Value::str(default_locale())),
                    ("AccessibleId", Value::str(label)),
                    ("HelpText", Value::str("")),
                ]),
                _ => Ok(Vec::new()),
            }
        }
        TargetPath::Node(win_id, raw_id) => {
            let (snapshot, index, frame_path) = resolve_node(state, win_id, raw_id)?;
            let node = snapshot
                .nodes
                .get(index)
                .ok_or_else(|| unknown_object(&format!("w{win_id}/n{raw_id}")))?;
            match iface {
                IFACE_ACCESSIBLE => {
                    let parent = node
                        .parent
                        .and_then(|parent_idx| snapshot.nodes.get(parent_idx))
                        .map(|parent_node| {
                            obj_ref(
                                bus_name,
                                &format!("{frame_path}/n{}", parent_node.node.raw()),
                            )
                        })
                        .unwrap_or_else(|| obj_ref(bus_name, &frame_path));
                    Ok(vec![
                        ("Name", Value::str(node.name.as_str())),
                        ("Description", Value::str("")),
                        ("Parent", parent),
                        (
                            "ChildCount",
                            Value::Int32(snapshot.child_count(index) as i32),
                        ),
                        ("Locale", Value::str(default_locale())),
                        (
                            "AccessibleId",
                            Value::str(node.automation_id.as_deref().unwrap_or("")),
                        ),
                        ("HelpText", Value::str("")),
                    ])
                }
                IFACE_ACTION => Ok(vec![(
                    "NActions",
                    Value::Int32(i32::from(node_action(&snapshot, index).is_some())),
                )]),
                IFACE_TEXT => {
                    let text = node_text(&snapshot, index);
                    let count = text.chars().count() as i32;
                    Ok(vec![
                        ("CharacterCount", Value::Int32(count)),
                        (
                            "CaretOffset",
                            Value::Int32(if node.focused { count } else { 0 }),
                        ),
                    ])
                }
                IFACE_VALUE => {
                    let (min, max, current, step) = node_numeric_range(node);
                    Ok(vec![
                        ("MinimumValue", Value::Double(min)),
                        ("MaximumValue", Value::Double(max)),
                        ("MinimumIncrement", Value::Double(step)),
                        ("CurrentValue", Value::Double(current)),
                        ("Text", Value::str(node.value.as_deref().unwrap_or(""))),
                    ])
                }
                IFACE_DOCUMENT => Ok(vec![
                    ("CurrentPageNumber", Value::Int32(1)),
                    ("PageCount", Value::Int32(1)),
                ]),
                _ => Ok(Vec::new()),
            }
        }
    }
}

fn dispatch_app_root(
    bus_name: &str,
    state: &AdapterState,
    member: &str,
    interface: Option<&str>,
    body: &[Value],
) -> Reply {
    let on = |wanted: &str| interface.is_none_or(|iface| iface == wanted);
    match member {
        "GetChildAtIndex" if on(IFACE_ACCESSIBLE) => {
            let idx = body.first().and_then(Value::as_i64).unwrap_or(-1);
            let windows = state.lock_windows();
            let child = usize::try_from(idx)
                .ok()
                .and_then(|pos| windows.values().nth(pos))
                .map(|entry| obj_ref(bus_name, &entry.frame_path()))
                .unwrap_or_else(null_ref);
            Ok(vec![child])
        }
        "GetChildren" if on(IFACE_ACCESSIBLE) => {
            let windows = state.lock_windows();
            let children = windows
                .values()
                .map(|entry| obj_ref(bus_name, &entry.frame_path()))
                .collect();
            Ok(vec![Value::Array("(so)".into(), children)])
        }
        "GetIndexInParent" if on(IFACE_ACCESSIBLE) => Ok(vec![Value::Int32(-1)]),
        "GetRelationSet" if on(IFACE_ACCESSIBLE) => {
            Ok(vec![Value::Array("(ua(so))".into(), Vec::new())])
        }
        "GetRole" if on(IFACE_ACCESSIBLE) => Ok(vec![Value::Uint32(ROLE_APPLICATION)]),
        "GetRoleName" | "GetLocalizedRoleName" if on(IFACE_ACCESSIBLE) => {
            Ok(vec![Value::str("application")])
        }
        "GetState" if on(IFACE_ACCESSIBLE) => Ok(vec![StateSet::default().to_dbus()]),
        "GetAttributes" if on(IFACE_ACCESSIBLE) => {
            Ok(vec![Value::string_map([("toolkit", "Ceri")])])
        }
        "GetApplication" if on(IFACE_ACCESSIBLE) => Ok(vec![obj_ref(bus_name, ROOT_PATH)]),
        "GetInterfaces" if on(IFACE_ACCESSIBLE) => Ok(vec![Value::Array(
            "s".into(),
            vec![Value::str(IFACE_ACCESSIBLE), Value::str(IFACE_APPLICATION)],
        )]),
        "GetLocale" if on(IFACE_APPLICATION) => Ok(vec![Value::str(default_locale())]),
        _ => Err(unknown_method(ROOT_PATH, member)),
    }
}

fn dispatch_window_frame(
    bus_name: &str,
    state: &AdapterState,
    win_id: u64,
    member: &str,
    interface: Option<&str>,
    body: &[Value],
) -> Reply {
    let on = |wanted: &str| interface.is_none_or(|iface| iface == wanted);
    let (index_in_app, position, size, scale, frame_path, shared) = {
        let windows = state.lock_windows();
        let Some(entry) = windows.get(&win_id) else {
            return Err(unknown_object(&format!(
                "/org/a11y/atspi/accessible/w{win_id}"
            )));
        };
        let index = windows.keys().position(|key| *key == win_id).unwrap_or(0) as i32;
        (
            index,
            entry.position,
            entry.size,
            entry.scale,
            entry.frame_path(),
            entry.shared.clone(),
        )
    };
    let snapshot = shared.activate_and_fetch();
    let doc_ref = snapshot
        .as_ref()
        .and_then(|s| s.nodes.first())
        .map(|doc| obj_ref(bus_name, &format!("{frame_path}/n{}", doc.node.raw())));

    match member {
        "GetChildAtIndex" if on(IFACE_ACCESSIBLE) => {
            let idx = body.first().and_then(Value::as_i64).unwrap_or(-1);
            let child = if idx == 0 {
                doc_ref.unwrap_or_else(null_ref)
            } else {
                null_ref()
            };
            Ok(vec![child])
        }
        "GetChildren" if on(IFACE_ACCESSIBLE) => Ok(vec![Value::Array(
            "(so)".into(),
            doc_ref.into_iter().collect(),
        )]),
        "GetIndexInParent" if on(IFACE_ACCESSIBLE) => Ok(vec![Value::Int32(index_in_app)]),
        "GetRelationSet" if on(IFACE_ACCESSIBLE) => {
            Ok(vec![Value::Array("(ua(so))".into(), Vec::new())])
        }
        "GetRole" if on(IFACE_ACCESSIBLE) => Ok(vec![Value::Uint32(ROLE_FRAME)]),
        "GetRoleName" | "GetLocalizedRoleName" if on(IFACE_ACCESSIBLE) => {
            Ok(vec![Value::str("frame")])
        }
        "GetState" if on(IFACE_ACCESSIBLE) => Ok(vec![frame_states().to_dbus()]),
        "GetAttributes" if on(IFACE_ACCESSIBLE) => {
            Ok(vec![Value::string_map([("toolkit", "Ceri")])])
        }
        "GetApplication" if on(IFACE_ACCESSIBLE) => Ok(vec![obj_ref(bus_name, ROOT_PATH)]),
        "GetInterfaces" if on(IFACE_ACCESSIBLE) => Ok(vec![Value::Array(
            "s".into(),
            vec![Value::str(IFACE_ACCESSIBLE), Value::str(IFACE_COMPONENT)],
        )]),
        "GetExtents" if on(IFACE_COMPONENT) => {
            let coord = body.first().and_then(Value::as_i64).unwrap_or(0) as u32;
            let (x, y, w, h) = frame_extents(position, size, snapshot.as_deref(), scale, coord);
            Ok(vec![Value::Struct(vec![
                Value::Int32(x),
                Value::Int32(y),
                Value::Int32(w),
                Value::Int32(h),
            ])])
        }
        "GetPosition" if on(IFACE_COMPONENT) => {
            let coord = body.first().and_then(Value::as_i64).unwrap_or(0) as u32;
            let (x, y, _, _) = frame_extents(position, size, snapshot.as_deref(), scale, coord);
            Ok(vec![Value::Int32(x), Value::Int32(y)])
        }
        "GetSize" if on(IFACE_COMPONENT) => {
            let (_, _, w, h) = frame_extents(
                position,
                size,
                snapshot.as_deref(),
                scale,
                COORD_TYPE_WINDOW,
            );
            Ok(vec![Value::Int32(w), Value::Int32(h)])
        }
        "Contains" if on(IFACE_COMPONENT) => {
            let x = body.first().and_then(Value::as_i64).unwrap_or(-1) as i32;
            let y = body.get(1).and_then(Value::as_i64).unwrap_or(-1) as i32;
            let coord = body.get(2).and_then(Value::as_i64).unwrap_or(0) as u32;
            let (rx, ry, rw, rh) = frame_extents(position, size, snapshot.as_deref(), scale, coord);
            Ok(vec![Value::Bool(point_in_rect(x, y, (rx, ry, rw, rh)))])
        }
        "GetAccessibleAtPoint" if on(IFACE_COMPONENT) => {
            let x = body.first().and_then(Value::as_i64).unwrap_or(-1) as i32;
            let y = body.get(1).and_then(Value::as_i64).unwrap_or(-1) as i32;
            let coord = body.get(2).and_then(Value::as_i64).unwrap_or(0) as u32;
            let hit = hit_test_ref(
                bus_name,
                &frame_path,
                position,
                scale,
                snapshot.as_deref(),
                x,
                y,
                coord,
            );
            Ok(vec![hit])
        }
        "GetLayer" if on(IFACE_COMPONENT) => Ok(vec![Value::Uint32(LAYER_WINDOW)]),
        "GetMDIZOrder" if on(IFACE_COMPONENT) => Ok(vec![Value::Int16(0)]),
        "GrabFocus" if on(IFACE_COMPONENT) => Ok(vec![Value::Bool(true)]),
        "GetAlpha" if on(IFACE_COMPONENT) => Ok(vec![Value::Double(1.0)]),
        _ => Err(unknown_method(&frame_path, member)),
    }
}

fn resolve_node(
    state: &AdapterState,
    win_id: u64,
    raw_id: u64,
) -> Result<(Arc<AccessibilitySnapshot>, usize, String), (&'static str, String)> {
    let (shared, frame_path) = {
        let windows = state.lock_windows();
        let entry = windows
            .get(&win_id)
            .ok_or_else(|| unknown_object(&format!("/org/a11y/atspi/accessible/w{win_id}")))?;
        (entry.shared.clone(), entry.frame_path())
    };
    let snapshot = shared
        .activate_and_fetch()
        .ok_or_else(|| unknown_object(&format!("{frame_path}/n{raw_id}")))?;
    let index = snapshot
        .index_of(raw_id)
        .ok_or_else(|| unknown_object(&format!("{frame_path}/n{raw_id}")))?;
    Ok((snapshot, index, frame_path))
}

fn dispatch_node(
    bus_name: &str,
    state: &AdapterState,
    win_id: u64,
    raw_id: u64,
    member: &str,
    interface: Option<&str>,
    body: &[Value],
) -> Reply {
    let on = |wanted: &str| interface.is_none_or(|iface| iface == wanted);
    let (shared, position, scale, frame_path) = {
        let windows = state.lock_windows();
        let Some(entry) = windows.get(&win_id) else {
            return Err(unknown_object(&format!(
                "/org/a11y/atspi/accessible/w{win_id}/n{raw_id}"
            )));
        };
        (
            entry.shared.clone(),
            entry.position,
            entry.scale,
            entry.frame_path(),
        )
    };
    let node_path = format!("{frame_path}/n{raw_id}");
    let Some(snapshot) = shared.activate_and_fetch() else {
        return Err(unknown_object(&node_path));
    };
    let Some(index) = snapshot.index_of(raw_id) else {
        return Err(unknown_object(&node_path));
    };

    if on(IFACE_ACCESSIBLE)
        && let Some(reply) =
            dispatch_node_accessible(bus_name, &frame_path, &snapshot, index, member, body)
    {
        return Ok(reply);
    }
    if on(IFACE_COMPONENT)
        && let Some(reply) = dispatch_node_component(
            bus_name,
            &frame_path,
            position,
            scale,
            &shared,
            &snapshot,
            index,
            raw_id,
            member,
            body,
        )
    {
        return Ok(reply);
    }
    if on(IFACE_ACTION)
        && let Some(reply) = dispatch_node_action(&shared, &snapshot, index, raw_id, member, body)
    {
        return Ok(reply);
    }
    if on(IFACE_TEXT)
        && let Some(reply) = dispatch_node_text(position, scale, &snapshot, index, member, body)
    {
        return Ok(reply);
    }
    if on(IFACE_EDITABLE_TEXT)
        && let Some(reply) =
            dispatch_node_editable_text(&shared, &snapshot, index, raw_id, member, body)
    {
        return Ok(reply);
    }
    if on(IFACE_DOCUMENT)
        && let Some(reply) = dispatch_node_document(&snapshot, member, body)
    {
        return Ok(reply);
    }
    Err(unknown_method(&node_path, member))
}

#[inline(never)]
fn dispatch_node_accessible(
    bus_name: &str,
    frame_path: &str,
    snapshot: &AccessibilitySnapshot,
    index: usize,
    member: &str,
    body: &[Value],
) -> Option<Vec<Value>> {
    let node = snapshot.nodes.get(index)?;
    Some(match member {
        "GetChildAtIndex" => {
            let idx = body.first().and_then(Value::as_i64).unwrap_or(-1);
            let child = usize::try_from(idx)
                .ok()
                .and_then(|pos| snapshot.child_at(index, pos))
                .and_then(|c| snapshot.nodes.get(c))
                .map(|child_node| {
                    obj_ref(
                        bus_name,
                        &format!("{frame_path}/n{}", child_node.node.raw()),
                    )
                })
                .unwrap_or_else(null_ref);
            vec![child]
        }
        "GetChildren" => {
            let children = snapshot
                .children_of(index)
                .into_iter()
                .filter_map(|c| snapshot.nodes.get(c))
                .map(|child_node| {
                    obj_ref(
                        bus_name,
                        &format!("{frame_path}/n{}", child_node.node.raw()),
                    )
                })
                .collect();
            vec![Value::Array("(so)".into(), children)]
        }
        "GetIndexInParent" => {
            let pos = snapshot.index_in_parent(index).unwrap_or(0) as i32;
            vec![Value::Int32(pos)]
        }
        "GetRelationSet" => vec![Value::Array("(ua(so))".into(), Vec::new())],
        "GetRole" => vec![Value::Uint32(atspi_role(node))],
        "GetRoleName" | "GetLocalizedRoleName" => {
            vec![Value::str(atspi_role_name(atspi_role(node)))]
        }
        "GetState" => vec![node_states(snapshot, index).to_dbus()],
        "GetAttributes" => vec![Value::string_map(node_attributes(node))],
        "GetApplication" => vec![obj_ref(bus_name, ROOT_PATH)],
        "GetInterfaces" => {
            let ifaces = node_interfaces(snapshot, index)
                .into_iter()
                .map(Value::str)
                .collect();
            vec![Value::Array("s".into(), ifaces)]
        }
        _ => return None,
    })
}

#[allow(clippy::too_many_arguments)]
#[inline(never)]
fn dispatch_node_component(
    bus_name: &str,
    frame_path: &str,
    position: (i32, i32),
    scale: f64,
    shared: &SharedAccessibility,
    snapshot: &AccessibilitySnapshot,
    index: usize,
    raw_id: u64,
    member: &str,
    body: &[Value],
) -> Option<Vec<Value>> {
    let node = snapshot.nodes.get(index)?;
    Some(match member {
        "GetExtents" => {
            let coord = body.first().and_then(Value::as_i64).unwrap_or(0) as u32;
            let (x, y, w, h) = node_extents(snapshot, index, position, scale, coord);
            vec![Value::Struct(vec![
                Value::Int32(x),
                Value::Int32(y),
                Value::Int32(w),
                Value::Int32(h),
            ])]
        }
        "GetPosition" => {
            let coord = body.first().and_then(Value::as_i64).unwrap_or(0) as u32;
            let (x, y, _, _) = node_extents(snapshot, index, position, scale, coord);
            vec![Value::Int32(x), Value::Int32(y)]
        }
        "GetSize" => {
            let (_, _, w, h) = node_extents(snapshot, index, position, scale, COORD_TYPE_WINDOW);
            vec![Value::Int32(w), Value::Int32(h)]
        }
        "Contains" => {
            let x = body.first().and_then(Value::as_i64).unwrap_or(-1) as i32;
            let y = body.get(1).and_then(Value::as_i64).unwrap_or(-1) as i32;
            let coord = body.get(2).and_then(Value::as_i64).unwrap_or(0) as u32;
            let rect = node_extents(snapshot, index, position, scale, coord);
            vec![Value::Bool(point_in_rect(x, y, rect))]
        }
        "GetAccessibleAtPoint" => {
            let x = body.first().and_then(Value::as_i64).unwrap_or(-1) as i32;
            let y = body.get(1).and_then(Value::as_i64).unwrap_or(-1) as i32;
            let coord = body.get(2).and_then(Value::as_i64).unwrap_or(0) as u32;
            let hit = hit_test_ref(
                bus_name,
                frame_path,
                position,
                scale,
                Some(snapshot),
                x,
                y,
                coord,
            );
            vec![hit]
        }
        "GetLayer" => vec![Value::Uint32(LAYER_WIDGET)],
        "GetMDIZOrder" => vec![Value::Int16(0)],
        "GrabFocus" => {
            if node.disabled || !node.focusable {
                return Some(vec![Value::Bool(false)]);
            }
            let sent = shared.send_action(AccessibilityAction::Focus(raw_id));
            vec![Value::Bool(sent)]
        }
        "GetAlpha" => vec![Value::Double(1.0)],
        "ScrollTo" | "ScrollToPoint" => vec![Value::Bool(false)],
        _ => return None,
    })
}

#[inline(never)]
fn dispatch_node_action(
    shared: &SharedAccessibility,
    snapshot: &AccessibilitySnapshot,
    index: usize,
    raw_id: u64,
    member: &str,
    body: &[Value],
) -> Option<Vec<Value>> {
    Some(match member {
        "GetName" | "GetLocalizedName" => {
            let idx = body.first().and_then(Value::as_i64).unwrap_or(-1);
            let name = if idx == 0 {
                node_action(snapshot, index).map_or("", |(n, _)| n)
            } else {
                ""
            };
            vec![Value::str(name)]
        }
        "GetDescription" => {
            let idx = body.first().and_then(Value::as_i64).unwrap_or(-1);
            let desc = if idx == 0 {
                node_action(snapshot, index).map_or("", |(_, d)| d)
            } else {
                ""
            };
            vec![Value::str(desc)]
        }
        "GetKeyBinding" => vec![Value::str("")],
        "GetActions" => {
            let actions = node_action(snapshot, index)
                .map(|(name, desc)| {
                    Value::Struct(vec![Value::str(name), Value::str(desc), Value::str("")])
                })
                .into_iter()
                .collect();
            vec![Value::Array("(sss)".into(), actions)]
        }
        "DoAction" => {
            let idx = body.first().and_then(Value::as_i64).unwrap_or(-1);
            if idx != 0 {
                return Some(vec![Value::Bool(false)]);
            }
            let action = if snapshot.supports_invoke(index) {
                Some(AccessibilityAction::Invoke(raw_id))
            } else if snapshot.supports_toggle(index) {
                Some(AccessibilityAction::Toggle(raw_id))
            } else {
                None
            };
            let ok = action.is_some_and(|act| shared.send_action(act));
            vec![Value::Bool(ok)]
        }
        _ => return None,
    })
}

#[inline(never)]
fn dispatch_node_text(
    position: (i32, i32),
    scale: f64,
    snapshot: &AccessibilitySnapshot,
    index: usize,
    member: &str,
    body: &[Value],
) -> Option<Vec<Value>> {
    let node = snapshot.nodes.get(index)?;
    Some(match member {
        "GetText" => {
            let start = body.first().and_then(Value::as_i64).unwrap_or(0) as i32;
            let end = body.get(1).and_then(Value::as_i64).unwrap_or(-1) as i32;
            let text = node_text(snapshot, index);
            vec![Value::str(slice_text(&text, start, end))]
        }
        "GetCharacterAtOffset" => {
            let offset = body.first().and_then(Value::as_i64).unwrap_or(-1);
            let text = node_text(snapshot, index);
            let ch = usize::try_from(offset)
                .ok()
                .and_then(|pos| text.chars().nth(pos))
                .map_or(0, |c| c as i32);
            vec![Value::Int32(ch)]
        }
        "GetStringAtOffset" | "GetTextAtOffset" => {
            let offset = body.first().and_then(Value::as_i64).unwrap_or(0) as i32;
            let granularity = body.get(1).and_then(Value::as_i64).unwrap_or(0) as u32;
            let text = node_text(snapshot, index);
            let (slice, start, end) = text_at_offset(&text, offset, granularity);
            vec![Value::str(slice), Value::Int32(start), Value::Int32(end)]
        }
        "GetTextBeforeOffset" | "GetTextAfterOffset" => {
            vec![Value::str(""), Value::Int32(0), Value::Int32(0)]
        }
        "SetCaretOffset" => vec![Value::Bool(node.focusable)],
        "GetAttributes" => {
            let text = node_text(snapshot, index);
            let len = text.chars().count() as i32;
            vec![
                Value::string_map(Vec::<(&str, &str)>::new()),
                Value::Int32(0),
                Value::Int32(len),
            ]
        }
        "GetDefaultAttributes" => vec![Value::string_map(Vec::<(&str, &str)>::new())],
        "GetAttributeValue" => vec![Value::str("")],
        "GetNSelections" => vec![Value::Int32(0)],
        "GetSelection" => vec![Value::Int32(0), Value::Int32(0)],
        "AddSelection" | "RemoveSelection" | "SetSelection" => vec![Value::Bool(false)],
        "GetCharacterExtents" | "GetRangeExtents" => {
            let coord_idx = if member == "GetCharacterExtents" {
                1
            } else {
                2
            };
            let coord = body.get(coord_idx).and_then(Value::as_i64).unwrap_or(0) as u32;
            let (x, y, w, h) = node_extents(snapshot, index, position, scale, coord);
            vec![
                Value::Int32(x),
                Value::Int32(y),
                Value::Int32(w),
                Value::Int32(h),
            ]
        }
        "GetOffsetAtPoint" => vec![Value::Int32(0)],
        _ => return None,
    })
}

#[inline(never)]
fn dispatch_node_editable_text(
    shared: &SharedAccessibility,
    snapshot: &AccessibilitySnapshot,
    index: usize,
    raw_id: u64,
    member: &str,
    body: &[Value],
) -> Option<Vec<Value>> {
    let node = snapshot.nodes.get(index)?;
    Some(match member {
        "SetTextContents" => {
            if !node_is_editable(snapshot, index) {
                return Some(vec![Value::Bool(false)]);
            }
            let next = body
                .first()
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let sent = shared.send_action(AccessibilityAction::SetValue(raw_id, next));
            vec![Value::Bool(sent)]
        }
        "InsertText" => {
            if !node_is_editable(snapshot, index) {
                return Some(vec![Value::Bool(false)]);
            }
            let pos = body.first().and_then(Value::as_i64).unwrap_or(0).max(0) as usize;
            let raw_insert = body.get(1).and_then(Value::as_str).unwrap_or_default();
            let limit = body.get(2).and_then(Value::as_i64).unwrap_or(-1);
            let insert_chars: Vec<char> = if limit >= 0 {
                raw_insert.chars().take(limit as usize).collect()
            } else {
                raw_insert.chars().collect()
            };
            let mut chars: Vec<char> = node.value.as_deref().unwrap_or("").chars().collect();
            let at = pos.min(chars.len());
            chars.splice(at..at, insert_chars);
            let updated: String = chars.into_iter().collect();
            let sent = shared.send_action(AccessibilityAction::SetValue(raw_id, updated));
            vec![Value::Bool(sent)]
        }
        "DeleteText" => {
            if !node_is_editable(snapshot, index) {
                return Some(vec![Value::Bool(false)]);
            }
            let start = body.first().and_then(Value::as_i64).unwrap_or(0).max(0) as usize;
            let end = body.get(1).and_then(Value::as_i64).unwrap_or(0).max(0) as usize;
            let mut chars: Vec<char> = node.value.as_deref().unwrap_or("").chars().collect();
            let lo = start.min(chars.len());
            let hi = end.min(chars.len()).max(lo);
            chars.drain(lo..hi);
            let updated: String = chars.into_iter().collect();
            let sent = shared.send_action(AccessibilityAction::SetValue(raw_id, updated));
            vec![Value::Bool(sent)]
        }
        "CopyText" => Vec::new(),
        "CutText" | "PasteText" => vec![Value::Bool(false)],
        _ => return None,
    })
}

#[inline(never)]
fn dispatch_node_document(
    snapshot: &AccessibilitySnapshot,
    member: &str,
    body: &[Value],
) -> Option<Vec<Value>> {
    Some(match member {
        "GetLocale" => vec![Value::str(default_locale())],
        "GetAttributes" => vec![Value::string_map([
            ("Title", snapshot.title.as_str()),
            ("Toolkit", "Ceri"),
        ])],
        "GetAttributeValue" => {
            let key = body.first().and_then(Value::as_str).unwrap_or_default();
            let val = match key {
                "Title" => snapshot.title.as_str(),
                "Toolkit" => "Ceri",
                _ => "",
            };
            vec![Value::str(val)]
        }
        "GetTextSelections" => vec![Value::Array("((so)i(so)ib)".into(), Vec::new())],
        "SetTextSelections" => vec![Value::Bool(false)],
        _ => return None,
    })
}

fn set_node_numeric_value(
    state: &AdapterState,
    win_id: u64,
    raw_id: u64,
    next: f64,
) -> Result<(), (&'static str, String)> {
    if !next.is_finite() {
        return Err(invalid_args("value must be finite"));
    }
    let shared = {
        let windows = state.lock_windows();
        let entry = windows
            .get(&win_id)
            .ok_or_else(|| unknown_object(&format!("w{win_id}")))?;
        entry.shared.clone()
    };
    let snapshot = shared
        .activate_and_fetch()
        .ok_or_else(|| unknown_object(&format!("w{win_id}/n{raw_id}")))?;
    let index = snapshot
        .index_of(raw_id)
        .ok_or_else(|| unknown_object(&format!("w{win_id}/n{raw_id}")))?;
    let node = snapshot
        .nodes
        .get(index)
        .ok_or_else(|| unknown_object(&format!("w{win_id}/n{raw_id}")))?;
    if node.disabled || node.read_only || !node_supports_numeric_value(node) {
        return Err((
            "org.freedesktop.DBus.Error.PropertyReadOnly",
            "value is read-only".into(),
        ));
    }
    let formatted = if next.fract() == 0.0 {
        format!("{}", next as i64)
    } else {
        format!("{next}")
    };
    let _ = shared.send_action(AccessibilityAction::SetValue(raw_id, formatted));
    Ok(())
}

fn build_cache_items(bus_name: &str, state: &AdapterState) -> Value {
    let app_ref = obj_ref(bus_name, ROOT_PATH);
    let (p_bus, p_path) = state.parent_ref();
    let window_entries: Vec<(String, String, i32, Arc<SharedAccessibility>)> = {
        let windows = state.lock_windows();
        windows
            .values()
            .enumerate()
            .map(|(idx, entry)| {
                (
                    entry.frame_path(),
                    entry.title.clone(),
                    idx as i32,
                    entry.shared.clone(),
                )
            })
            .collect()
    };
    // fetch snapshots after releasing the windows mutex so ui hooks never stall
    let windows_snapshot: Vec<(String, String, i32, Option<Arc<AccessibilitySnapshot>>)> =
        window_entries
            .into_iter()
            .map(|(frame_path, entry_title, idx, shared)| {
                let snap = shared.activate_and_fetch();
                let title = if entry_title.is_empty() {
                    snap.as_ref().map_or_else(String::new, |s| s.title.clone())
                } else {
                    entry_title
                };
                (frame_path, title, idx, snap)
            })
            .collect();

    let mut items = Vec::new();
    // application root cache entry
    items.push(cache_item(
        app_ref.clone(),
        app_ref.clone(),
        obj_ref(&p_bus, &p_path),
        -1,
        windows_snapshot.len() as i32,
        &[IFACE_ACCESSIBLE, IFACE_APPLICATION],
        &state.app_name,
        ROLE_APPLICATION,
        "",
        StateSet::default(),
    ));

    for (frame_path, title, win_idx, snapshot) in windows_snapshot {
        let frame_ref = obj_ref(bus_name, &frame_path);
        let child_count = i32::from(snapshot.as_ref().is_some_and(|s| !s.nodes.is_empty()));
        items.push(cache_item(
            frame_ref.clone(),
            app_ref.clone(),
            app_ref.clone(),
            win_idx,
            child_count,
            &[IFACE_ACCESSIBLE, IFACE_COMPONENT],
            &title,
            ROLE_FRAME,
            "",
            frame_states(),
        ));
        let Some(snapshot) = snapshot else {
            continue;
        };
        for (index, node) in snapshot.nodes.iter().enumerate() {
            let path = format!("{frame_path}/n{}", node.node.raw());
            let parent = node
                .parent
                .and_then(|parent_idx| snapshot.nodes.get(parent_idx))
                .map(|parent_node| {
                    obj_ref(
                        bus_name,
                        &format!("{frame_path}/n{}", parent_node.node.raw()),
                    )
                })
                .unwrap_or_else(|| frame_ref.clone());
            let ifaces = node_interfaces(&snapshot, index);
            items.push(cache_item(
                obj_ref(bus_name, &path),
                app_ref.clone(),
                parent,
                snapshot.index_in_parent(index).unwrap_or(0) as i32,
                snapshot.child_count(index) as i32,
                &ifaces,
                &node.name,
                atspi_role(node),
                "",
                node_states(&snapshot, index),
            ));
        }
    }

    Value::Array("((so)(so)(so)iiassusau)".into(), items)
}

#[allow(clippy::too_many_arguments)]
fn cache_item(
    object: Value,
    app: Value,
    parent: Value,
    index_in_parent: i32,
    child_count: i32,
    interfaces: &[&str],
    name: &str,
    role: u32,
    description: &str,
    states: StateSet,
) -> Value {
    Value::Struct(vec![
        object,
        app,
        parent,
        Value::Int32(index_in_parent),
        Value::Int32(child_count),
        Value::Array(
            "s".into(),
            interfaces.iter().map(|iface| Value::str(*iface)).collect(),
        ),
        Value::str(name),
        Value::Uint32(role),
        Value::str(description),
        states.to_dbus(),
    ])
}

fn atspi_role(node: &A11yNode) -> u32 {
    if node.password {
        return ROLE_PASSWORD_TEXT;
    }
    match node.role.as_str() {
        "document" => ROLE_DOCUMENT_WEB,
        "button" if node.toggle.is_some() => ROLE_TOGGLE_BUTTON,
        "button" => ROLE_BUTTON,
        "link" => ROLE_LINK,
        "textbox" | "searchbox" => ROLE_ENTRY,
        "checkbox" => ROLE_CHECK_BOX,
        "switch" => ROLE_SWITCH,
        "radio" => ROLE_RADIO_BUTTON,
        "combobox" => ROLE_COMBO_BOX,
        "option" | "listitem" => ROLE_LIST_ITEM,
        "slider" => ROLE_SLIDER,
        "spinbutton" => ROLE_SPIN_BUTTON,
        "img" => ROLE_IMAGE,
        "heading" => ROLE_HEADING,
        "label" => ROLE_LABEL,
        "paragraph" => ROLE_PARAGRAPH,
        "list" => ROLE_LIST,
        "listbox" => ROLE_LIST_BOX,
        "table" => ROLE_TABLE,
        "row" => ROLE_TABLE_ROW,
        "cell" => ROLE_TABLE_CELL,
        "columnheader" => ROLE_COLUMN_HEADER,
        "rowheader" => ROLE_ROW_HEADER,
        "tab" => ROLE_PAGE_TAB,
        "tablist" => ROLE_PAGE_TAB_LIST,
        "progressbar" => ROLE_PROGRESS_BAR,
        "dialog" => ROLE_DIALOG,
        "menu" => ROLE_MENU,
        "menuitem" => ROLE_MENU_ITEM,
        "separator" => ROLE_SEPARATOR,
        "toolbar" => ROLE_TOOL_BAR,
        "tooltip" => ROLE_TOOL_TIP,
        "tree" => ROLE_TREE,
        "article" => ROLE_ARTICLE,
        "form" => ROLE_FORM,
        "banner" | "navigation" | "main" | "contentinfo" | "complementary" => ROLE_LANDMARK,
        "region" | "group" => ROLE_GROUPING,
        "text" | "static" => ROLE_STATIC,
        _ => ROLE_SECTION,
    }
}

fn atspi_role_name(role: u32) -> &'static str {
    match role {
        ROLE_APPLICATION => "application",
        ROLE_FRAME => "frame",
        ROLE_DOCUMENT_WEB => "document web",
        ROLE_BUTTON => "push button",
        ROLE_TOGGLE_BUTTON => "toggle button",
        ROLE_LINK => "link",
        ROLE_ENTRY => "text",
        ROLE_PASSWORD_TEXT => "password text",
        ROLE_CHECK_BOX => "check box",
        ROLE_SWITCH => "switch",
        ROLE_RADIO_BUTTON => "radio button",
        ROLE_COMBO_BOX => "combo box",
        ROLE_LIST => "list",
        ROLE_LIST_BOX => "list box",
        ROLE_LIST_ITEM => "list item",
        ROLE_SLIDER => "slider",
        ROLE_SPIN_BUTTON => "spin button",
        ROLE_IMAGE => "image",
        ROLE_HEADING => "heading",
        ROLE_LABEL => "label",
        ROLE_PARAGRAPH => "paragraph",
        ROLE_TABLE => "table",
        ROLE_TABLE_ROW => "table row",
        ROLE_TABLE_CELL => "table cell",
        ROLE_COLUMN_HEADER => "column header",
        ROLE_ROW_HEADER => "row header",
        ROLE_PAGE_TAB => "page tab",
        ROLE_PAGE_TAB_LIST => "page tab list",
        ROLE_PROGRESS_BAR => "progress bar",
        ROLE_DIALOG => "dialog",
        ROLE_MENU => "menu",
        ROLE_MENU_ITEM => "menu item",
        ROLE_SEPARATOR => "separator",
        ROLE_TOOL_BAR => "tool bar",
        ROLE_TOOL_TIP => "tool tip",
        ROLE_TREE => "tree",
        ROLE_ARTICLE => "article",
        ROLE_FORM => "form",
        ROLE_LANDMARK => "landmark",
        ROLE_GROUPING => "grouping",
        ROLE_STATIC => "static",
        _ => "section",
    }
}

fn frame_states() -> StateSet {
    let mut set = StateSet::default();
    set.set(STATE_ACTIVE);
    set.set(STATE_ENABLED);
    set.set(STATE_RESIZABLE);
    set.set(STATE_SENSITIVE);
    set.set(STATE_SHOWING);
    set.set(STATE_VISIBLE);
    set
}

fn node_states(snapshot: &AccessibilitySnapshot, index: usize) -> StateSet {
    let mut set = StateSet::default();
    let Some(node) = snapshot.nodes.get(index) else {
        return set;
    };
    if !node.disabled {
        set.set(STATE_ENABLED);
        set.set(STATE_SENSITIVE);
    }
    if node.visible {
        set.set(STATE_VISIBLE);
        set.set(STATE_SHOWING);
    }
    if node.focusable {
        set.set(STATE_FOCUSABLE);
    }
    if node.focused {
        set.set(STATE_FOCUSED);
    }
    if node.read_only {
        set.set(STATE_READ_ONLY);
    }
    if node_is_editable(snapshot, index) {
        set.set(STATE_EDITABLE);
        set.set(STATE_SINGLE_LINE);
    }
    if node.toggle.is_some() || matches!(node.role.as_str(), "checkbox" | "switch" | "radio") {
        set.set(STATE_CHECKABLE);
        match node.toggle {
            Some(Toggle::On) => set.set(STATE_CHECKED),
            Some(Toggle::Indeterminate) => set.set(STATE_INDETERMINATE),
            Some(Toggle::Off) | None => {}
        }
    }
    set
}

fn node_attributes(node: &A11yNode) -> Vec<(String, String)> {
    let mut attrs = Vec::new();
    if !node.role.is_empty() {
        attrs.push(("xml-roles".into(), node.role.clone()));
    }
    if let Some(id) = &node.automation_id {
        attrs.push(("id".into(), id.clone()));
    }
    if let Some(level) = node.heading_level {
        attrs.push(("level".into(), level.to_string()));
    }
    if node.live != LivePoliteness::Off {
        let live = node.live.as_aria_str();
        attrs.push(("live".into(), live.into()));
        attrs.push(("container-live".into(), live.into()));
    }
    if node.live_atomic {
        attrs.push(("atomic".into(), "true".into()));
        attrs.push(("container-atomic".into(), "true".into()));
    }
    attrs
}

fn node_action(
    snapshot: &AccessibilitySnapshot,
    index: usize,
) -> Option<(&'static str, &'static str)> {
    if snapshot.supports_invoke(index) {
        Some(("click", "Activate element"))
    } else if snapshot.supports_toggle(index) {
        Some(("toggle", "Toggle control state"))
    } else {
        None
    }
}

fn node_is_editable(snapshot: &AccessibilitySnapshot, index: usize) -> bool {
    let Some(node) = snapshot.nodes.get(index) else {
        return false;
    };
    snapshot.supports_value(index) && !node.disabled && !node.read_only
}

fn node_supports_numeric_value(node: &A11yNode) -> bool {
    matches!(node.role.as_str(), "slider" | "spinbutton" | "progressbar")
}

fn node_has_text(snapshot: &AccessibilitySnapshot, index: usize) -> bool {
    let Some(node) = snapshot.nodes.get(index) else {
        return false;
    };
    snapshot.supports_value(index)
        || !node.name.is_empty()
        || matches!(
            node.role.as_str(),
            "heading" | "label" | "paragraph" | "text" | "static" | "link" | "button"
        )
}

fn node_interfaces(snapshot: &AccessibilitySnapshot, index: usize) -> Vec<&'static str> {
    let Some(node) = snapshot.nodes.get(index) else {
        return Vec::new();
    };
    let mut out = vec![IFACE_ACCESSIBLE, IFACE_COMPONENT];
    if index == 0 || node.role == "document" {
        out.push(IFACE_DOCUMENT);
    }
    if node_action(snapshot, index).is_some() {
        out.push(IFACE_ACTION);
    }
    if node_has_text(snapshot, index) {
        out.push(IFACE_TEXT);
    }
    if node_is_editable(snapshot, index) {
        out.push(IFACE_EDITABLE_TEXT);
    }
    if node_supports_numeric_value(node) {
        out.push(IFACE_VALUE);
    }
    out
}

fn node_text(snapshot: &AccessibilitySnapshot, index: usize) -> String {
    let Some(node) = snapshot.nodes.get(index) else {
        return String::new();
    };
    if node.password {
        let len = node.value.as_deref().map_or(0, |v| v.chars().count());
        return "*".repeat(len);
    }
    if snapshot.supports_value(index) {
        return node.value.clone().unwrap_or_default();
    }
    node.name.clone()
}

fn node_numeric_range(node: &A11yNode) -> (f64, f64, f64, f64) {
    let raw = node.value.as_deref().unwrap_or("").trim();
    if let Some(percent) = raw.strip_suffix('%')
        && let Ok(val) = percent.trim().parse::<f64>()
    {
        return (0.0, 100.0, val.clamp(0.0, 100.0), 1.0);
    }
    let current = raw.parse::<f64>().unwrap_or(0.0);
    (0.0, 100.0_f64.max(current), current, 1.0)
}

fn slice_text(text: &str, start: i32, end: i32) -> String {
    let chars: Vec<char> = text.chars().collect();
    let len = chars.len();
    let lo = (start.max(0) as usize).min(len);
    let hi = if end < 0 {
        len
    } else {
        (end as usize).min(len).max(lo)
    };
    chars[lo..hi].iter().collect()
}

fn text_at_offset(text: &str, offset: i32, granularity: u32) -> (String, i32, i32) {
    let chars: Vec<char> = text.chars().collect();
    let len = chars.len();
    if len == 0 {
        return (String::new(), 0, 0);
    }
    let idx = (offset.max(0) as usize).min(len.saturating_sub(1));
    match granularity {
        // char
        0 => (chars[idx].to_string(), idx as i32, (idx + 1) as i32),
        // word
        1 => {
            let mut start = idx;
            while start > 0 && !chars[start - 1].is_whitespace() {
                start -= 1;
            }
            let mut end = idx + 1;
            while end < len && !chars[end].is_whitespace() {
                end += 1;
            }
            (chars[start..end].iter().collect(), start as i32, end as i32)
        }
        // sentence, line, paragraph
        _ => (text.to_string(), 0, len as i32),
    }
}

fn effective_scale(window_scale: f64, snapshot: Option<&AccessibilitySnapshot>) -> f64 {
    if let Some(snap) = snapshot
        && snap.scale.is_finite()
        && snap.scale > 0.0
    {
        return f64::from(snap.scale);
    }
    if window_scale.is_finite() && window_scale > 0.0 {
        window_scale
    } else {
        1.0
    }
}

fn frame_extents(
    position: (i32, i32),
    size: (u32, u32),
    snapshot: Option<&AccessibilitySnapshot>,
    window_scale: f64,
    coord: u32,
) -> (i32, i32, i32, i32) {
    let scale = effective_scale(window_scale, snapshot);
    let (w, h) = if size.0 > 0 && size.1 > 0 {
        (size.0 as i32, size.1 as i32)
    } else if let Some(snap) = snapshot {
        (
            (f64::from(snap.viewport.width) * scale).round().max(0.0) as i32,
            (f64::from(snap.viewport.height) * scale).round().max(0.0) as i32,
        )
    } else {
        (0, 0)
    };
    match coord {
        COORD_TYPE_WINDOW | COORD_TYPE_PARENT => (0, 0, w, h),
        _ => (position.0, position.1, w, h),
    }
}

fn window_rel_rect(bounds: Option<[f32; 4]>, scale: f64) -> (i32, i32, i32, i32) {
    let Some([x, y, width, height]) = bounds else {
        return (0, 0, 0, 0);
    };
    (
        (f64::from(x) * scale).round() as i32,
        (f64::from(y) * scale).round() as i32,
        (f64::from(width) * scale).round().max(0.0) as i32,
        (f64::from(height) * scale).round().max(0.0) as i32,
    )
}

fn node_extents(
    snapshot: &AccessibilitySnapshot,
    index: usize,
    window_position: (i32, i32),
    window_scale: f64,
    coord: u32,
) -> (i32, i32, i32, i32) {
    let scale = effective_scale(window_scale, Some(snapshot));
    let Some(node) = snapshot.nodes.get(index) else {
        return (0, 0, 0, 0);
    };
    let (rx, ry, rw, rh) = window_rel_rect(node.bounds, scale);
    match coord {
        COORD_TYPE_WINDOW => (rx, ry, rw, rh),
        COORD_TYPE_PARENT => {
            let (px, py) = node
                .parent
                .and_then(|parent_idx| snapshot.nodes.get(parent_idx))
                .map_or((0, 0), |parent| {
                    let (x, y, _, _) = window_rel_rect(parent.bounds, scale);
                    (x, y)
                });
            (rx - px, ry - py, rw, rh)
        }
        _ => (window_position.0 + rx, window_position.1 + ry, rw, rh),
    }
}

fn point_in_rect(x: i32, y: i32, (rx, ry, rw, rh): (i32, i32, i32, i32)) -> bool {
    rw > 0 && rh > 0 && x >= rx && x < rx + rw && y >= ry && y < ry + rh
}

#[allow(clippy::too_many_arguments)]
fn hit_test_ref(
    bus_name: &str,
    frame_path: &str,
    window_position: (i32, i32),
    window_scale: f64,
    snapshot: Option<&AccessibilitySnapshot>,
    x: i32,
    y: i32,
    coord: u32,
) -> Value {
    let Some(snapshot) = snapshot else {
        return null_ref();
    };
    let scale = effective_scale(window_scale, Some(snapshot)) as f32;
    let (local_x, local_y) = match coord {
        COORD_TYPE_SCREEN => (x - window_position.0, y - window_position.1),
        _ => (x, y),
    };
    let css_x = local_x as f32 / scale;
    let css_y = local_y as f32 / scale;
    let hit = snapshot.hit_test(css_x, css_y);
    snapshot
        .nodes
        .get(hit)
        .map(|entry| obj_ref(bus_name, &format!("{frame_path}/n{}", entry.node.raw())))
        .unwrap_or_else(null_ref)
}

fn default_locale() -> &'static str {
    "en_US.UTF-8"
}

fn introspection_xml(path: &str, state: &AdapterState) -> String {
    match parse_path(path) {
        Some(TargetPath::AppRoot) => concat!(
            "<node>",
            "<interface name='org.freedesktop.DBus.Introspectable'>",
            "<method name='Introspect'><arg name='data' type='s' direction='out'/></method>",
            "</interface>",
            "<interface name='org.freedesktop.DBus.Properties'>",
            "<method name='Get'><arg name='interface' type='s' direction='in'/><arg name='property' type='s' direction='in'/><arg name='value' type='v' direction='out'/></method>",
            "<method name='Set'><arg name='interface' type='s' direction='in'/><arg name='property' type='s' direction='in'/><arg name='value' type='v' direction='in'/></method>",
            "<method name='GetAll'><arg name='interface' type='s' direction='in'/><arg name='values' type='a{sv}' direction='out'/></method>",
            "</interface>",
            "<interface name='org.a11y.atspi.Accessible'>",
            "<property name='Name' type='s' access='read'/>",
            "<property name='Description' type='s' access='read'/>",
            "<property name='Parent' type='(so)' access='read'/>",
            "<property name='ChildCount' type='i' access='read'/>",
            "<method name='GetChildAtIndex'><arg name='index' type='i' direction='in'/><arg type='(so)' direction='out'/></method>",
            "<method name='GetChildren'><arg type='a(so)' direction='out'/></method>",
            "<method name='GetRole'><arg type='u' direction='out'/></method>",
            "<method name='GetState'><arg type='au' direction='out'/></method>",
            "<method name='GetInterfaces'><arg type='as' direction='out'/></method>",
            "</interface>",
            "<interface name='org.a11y.atspi.Application'>",
            "<property name='ToolkitName' type='s' access='read'/>",
            "<property name='Version' type='s' access='read'/>",
            "<property name='AtspiVersion' type='s' access='read'/>",
            "<property name='Id' type='i' access='readwrite'/>",
            "<method name='GetLocale'><arg name='lctype' type='u' direction='in'/><arg type='s' direction='out'/></method>",
            "</interface>",
            "</node>"
        )
        .to_string(),
        Some(TargetPath::Cache) => concat!(
            "<node>",
            "<interface name='org.a11y.atspi.Cache'>",
            "<method name='GetItems'><arg name='nodes' type='a((so)(so)(so)iiassusau)' direction='out'/></method>",
            "<signal name='AddAccessible'><arg name='nodeAdded' type='((so)(so)(so)iiassusau)'/></signal>",
            "<signal name='RemoveAccessible'><arg name='nodeRemoved' type='(so)'/></signal>",
            "</interface>",
            "</node>"
        )
        .to_string(),
        Some(TargetPath::WindowFrame(_)) => concat!(
            "<node>",
            "<interface name='org.a11y.atspi.Accessible'/>",
            "<interface name='org.a11y.atspi.Component'/>",
            "<interface name='org.freedesktop.DBus.Properties'/>",
            "</node>"
        )
        .to_string(),
        Some(TargetPath::Node(win_id, raw_id)) => {
            let mut xml = String::from("<node><interface name='org.freedesktop.DBus.Properties'/>");
            if let Ok((snapshot, index, _)) = resolve_node(state, win_id, raw_id) {
                for iface in node_interfaces(&snapshot, index) {
                    xml.push_str("<interface name='");
                    xml.push_str(iface);
                    xml.push_str("'/>");
                }
            }
            xml.push_str("</node>");
            xml
        }
        None => "<node/>".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dbus::SIGNAL;
    use ceri_engine::{Browser, EngineWorker, ResourceBundle, Size};
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    struct Daemon(Child);

    impl Drop for Daemon {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn private_bus() -> (Daemon, String) {
        let mut child = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("dbus-daemon should start");
        let mut address = String::new();
        BufReader::new(child.stdout.take().expect("daemon stdout"))
            .read_line(&mut address)
            .expect("daemon prints bus address");
        (Daemon(child), address.trim().to_string())
    }

    fn request_name(bus: &Bus, name: &str) {
        let reply = bus
            .call(Message::call(
                "org.freedesktop.DBus",
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus",
                "RequestName",
                vec![Value::str(name), Value::Uint32(4)],
            ))
            .expect("RequestName should succeed");
        assert_eq!(reply.first(), Some(&Value::Uint32(1)));
    }

    fn sample_worker() -> EngineWorker {
        let html = r#"<!doctype html><title>Controls</title><body style="margin:0">
            <nav><a id="lnk" href="/docs" style="display:block;width:100px;height:24px">Docs</a></nav>
            <main>
                <h2 id="hdr" style="margin:0;height:28px">Settings</h2>
                <button id="btn" style="display:block;width:120px;height:32px">Apply</button>
                <input id="chk" type="checkbox" style="display:block;width:24px;height:24px">
                <input id="txt" type="text" value="alpha" style="display:block;width:160px;height:28px">
                <input id="ro" type="text" value="locked" readonly style="display:block;width:160px;height:28px">
                <input id="pw" type="password" value="secret" style="display:block;width:160px;height:28px">
                <p id="out">idle</p>
            </main>
            <script>
                document.getElementById('btn').onclick = () => {
                    document.getElementById('out').textContent = 'applied';
                };
            </script>
        </body>"#;
        let mut resources = ResourceBundle::default();
        resources
            .insert("/", "text/html; charset=utf-8", html.as_bytes().to_vec())
            .expect("html");
        let mut worker = EngineWorker::spawn_live(
            Size {
                width: 640.0,
                height: 480.0,
            },
            move || Ok(Browser::new(resources)),
            Arc::new(|| {}),
        )
        .expect("spawn worker");
        worker
            .navigate("https://app.ceri.invalid/")
            .expect("navigate");
        // wait until navigation settles so initial snapshot has all elements
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            for event in worker.poll() {
                if matches!(event, ceri_engine::EngineWorkerEvent::Navigated { .. }) {
                    return worker;
                }
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for navigation"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn wait_for_snapshot(
        shared: &SharedAccessibility,
        predicate: impl Fn(&AccessibilitySnapshot) -> bool,
    ) -> Arc<AccessibilitySnapshot> {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(snap) = shared.refresh()
                && predicate(&snap)
            {
                return snap;
            }
            assert!(Instant::now() < deadline, "timed out waiting for snapshot");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn state_set_packs_low_and_high_words_and_text_slices_safely() {
        let mut set = StateSet::default();
        set.set(STATE_ENABLED);
        set.set(STATE_FOCUSED);
        set.set(STATE_INDETERMINATE);
        set.set(STATE_CHECKABLE);
        set.set(STATE_READ_ONLY);
        assert_eq!(set.0[0], (1 << STATE_ENABLED) | (1 << STATE_FOCUSED));
        assert_eq!(
            set.0[1],
            (1 << (STATE_INDETERMINATE - 32))
                | (1 << (STATE_CHECKABLE - 32))
                | (1 << (STATE_READ_ONLY - 32))
        );
        assert_eq!(slice_text("caf\u{e9}", 0, -1), "caf\u{e9}");
        assert_eq!(slice_text("caf\u{e9}", 1, 3), "af");
        assert_eq!(slice_text("caf\u{e9}", -5, 99), "caf\u{e9}");
        assert_eq!(text_at_offset("hello world", 1, 1), ("hello".into(), 0, 5));
        assert_eq!(text_at_offset("hello world", 7, 1), ("world".into(), 6, 11));
        assert_eq!(text_at_offset("hello", 2, 0), ("l".into(), 2, 3));
    }

    #[test]
    fn discovers_bus_embeds_serves_tree_cache_actions_and_focus_signals_over_dbus() {
        let (_session_daemon, session_addr) = private_bus();
        let (_a11y_daemon, a11y_addr) = private_bus();

        // stand-in org.a11y.Bus on the private session bus answering GetAddress and IsEnabled
        let a11y_addr_reply = a11y_addr.clone();
        let a11y_launcher = Bus::at(&session_addr, move |bus, msg| {
            if msg.kind != METHOD_CALL {
                return;
            }
            let reply = match msg.member.as_deref() {
                Some("GetAddress") => msg.reply(vec![Value::str(a11y_addr_reply.as_str())]),
                Some("Get") => msg.reply(vec![Value::variant(Value::Bool(true))]),
                _ => msg.error("org.freedesktop.DBus.Error.UnknownMethod", "unsupported"),
            };
            let _ = bus.send(&reply);
        })
        .expect("connect mock a11y bus launcher");
        request_name(&a11y_launcher, A11Y_BUS_NAME);

        assert!(accessibility_enabled_on(&session_addr));
        let discovered = discover_bus_address_on(&session_addr).expect("discover a11y bus");
        assert_eq!(discovered, a11y_addr);

        // stand-in org.a11y.atspi.Registry on the accessibility bus recording Embed/Unembed
        let (embed_tx, embed_rx) = mpsc::channel();
        let (unembed_tx, unembed_rx) = mpsc::channel();
        let embed_tx = Mutex::new(embed_tx);
        let unembed_tx = Mutex::new(unembed_tx);
        let registry = Bus::at(&a11y_addr, move |bus, msg| {
            if msg.kind != METHOD_CALL {
                return;
            }
            match msg.member.as_deref() {
                Some("Embed") => {
                    if let Some(plug) = msg.body.first()
                        && let [name, path] = plug.items()
                    {
                        let _ = embed_tx.lock().unwrap().send((
                            name.as_str().unwrap_or_default().to_string(),
                            path.as_str().unwrap_or_default().to_string(),
                        ));
                    }
                    let _ = bus.send(&msg.reply(vec![obj_ref(bus.unique_name(), ROOT_PATH)]));
                }
                Some("Unembed") => {
                    if let Some(plug) = msg.body.first()
                        && let [name, path] = plug.items()
                    {
                        let _ = unembed_tx.lock().unwrap().send((
                            name.as_str().unwrap_or_default().to_string(),
                            path.as_str().unwrap_or_default().to_string(),
                        ));
                    }
                }
                _ => {}
            }
        })
        .expect("connect mock registry");
        request_name(&registry, REGISTRY_NAME);

        // screen-reader client subscribed to at-spi2 focus and object signals
        let (sig_tx, sig_rx) = mpsc::channel();
        let sig_tx = Mutex::new(sig_tx);
        let client = Bus::at(&a11y_addr, move |_, msg| {
            if msg.kind == SIGNAL {
                let _ = sig_tx.lock().unwrap().send(msg);
            }
        })
        .expect("connect at-spi2 client");
        for rule in [
            "type='signal',interface='org.a11y.atspi.Event.Object'",
            "type='signal',interface='org.a11y.atspi.Event.Focus'",
        ] {
            client
                .call(Message::call(
                    "org.freedesktop.DBus",
                    "/org/freedesktop/DBus",
                    "org.freedesktop.DBus",
                    "AddMatch",
                    vec![Value::str(rule)],
                ))
                .expect("AddMatch");
        }

        let adapter = AtSpiAdapter::connect_at(&discovered, "CeriTest").expect("connect adapter");
        let app_bus = adapter.unique_name().to_string();
        assert!(!app_bus.is_empty());

        let (embedded_name, embedded_path) = embed_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("Embed");
        assert_eq!(embedded_name, app_bus);
        assert_eq!(embedded_path, ROOT_PATH);

        let worker = sample_worker();
        let shared = worker.accessibility();
        // attaching a window must not force accessibility snapshots until a client queries
        let handle = adapter.attach_window("main", "Controls", shared.clone());
        assert!(!shared.is_active());
        handle.update_bounds((100, 50), (640, 480), 1.0);

        // inspect Application root over real dbus-daemon
        let toolkit = client
            .call(Message::call(
                &app_bus,
                ROOT_PATH,
                IFACE_PROPERTIES,
                "Get",
                vec![Value::str(IFACE_APPLICATION), Value::str("ToolkitName")],
            ))
            .expect("ToolkitName");
        assert_eq!(toolkit[0].as_str(), Some("Ceri"));

        let app_role = client
            .call(Message::call(
                &app_bus,
                ROOT_PATH,
                IFACE_ACCESSIBLE,
                "GetRole",
                Vec::new(),
            ))
            .expect("GetRole");
        assert_eq!(app_role[0], Value::Uint32(ROLE_APPLICATION));

        let app_parent = client
            .call(Message::call(
                &app_bus,
                ROOT_PATH,
                IFACE_PROPERTIES,
                "Get",
                vec![Value::str(IFACE_ACCESSIBLE), Value::str("Parent")],
            ))
            .expect("Parent");
        assert_eq!(app_parent[0].items()[1].as_str(), Some(ROOT_PATH));

        // query bulk cache (activates SharedAccessibility lazily)
        let cache = client
            .call(Message::call(
                &app_bus,
                CACHE_PATH,
                IFACE_CACHE,
                "GetItems",
                Vec::new(),
            ))
            .expect("Cache.GetItems");
        assert!(shared.is_active());
        assert_eq!(cache[0].signature(), "a((so)(so)(so)iiassusau)");
        let items = cache[0].items();
        assert!(
            items.len() >= 8,
            "expected app + frame + document + controls"
        );

        // find controls by AccessibleId via GetChildren traversal / cache entries
        let find_path = |wanted_id: &str| -> String {
            for item in items {
                let path = item.items()[0].items()[1].as_str().unwrap_or_default();
                if !path.contains("/n") {
                    continue;
                }
                let id = client
                    .call(Message::call(
                        &app_bus,
                        path,
                        IFACE_PROPERTIES,
                        "Get",
                        vec![Value::str(IFACE_ACCESSIBLE), Value::str("AccessibleId")],
                    ))
                    .expect("AccessibleId");
                if id[0].as_str() == Some(wanted_id) {
                    return path.to_string();
                }
            }
            panic!("missing node with AccessibleId {wanted_id}");
        };

        let hdr_path = find_path("hdr");
        let btn_path = find_path("btn");
        let chk_path = find_path("chk");
        let txt_path = find_path("txt");
        let ro_path = find_path("ro");
        let pw_path = find_path("pw");

        // heading role + level attribute
        let hdr_role = client
            .call(Message::call(
                &app_bus,
                &hdr_path,
                IFACE_ACCESSIBLE,
                "GetRole",
                Vec::new(),
            ))
            .expect("heading role");
        assert_eq!(hdr_role[0], Value::Uint32(ROLE_HEADING));
        let hdr_attrs = client
            .call(Message::call(
                &app_bus,
                &hdr_path,
                IFACE_ACCESSIBLE,
                "GetAttributes",
                Vec::new(),
            ))
            .expect("heading attrs");
        assert_eq!(hdr_attrs[0].get("level").and_then(Value::as_str), Some("2"));

        // button extents (screen vs window coords) + hit test via Component.GetAccessibleAtPoint
        let btn_win_ext = client
            .call(Message::call(
                &app_bus,
                &btn_path,
                IFACE_COMPONENT,
                "GetExtents",
                vec![Value::Uint32(COORD_TYPE_WINDOW)],
            ))
            .expect("window extents");
        let [wx, wy, ww, wh] = [
            btn_win_ext[0].items()[0].as_i64().unwrap() as i32,
            btn_win_ext[0].items()[1].as_i64().unwrap() as i32,
            btn_win_ext[0].items()[2].as_i64().unwrap() as i32,
            btn_win_ext[0].items()[3].as_i64().unwrap() as i32,
        ];
        assert!(ww >= 100 && wh >= 28);
        let btn_scr_ext = client
            .call(Message::call(
                &app_bus,
                &btn_path,
                IFACE_COMPONENT,
                "GetExtents",
                vec![Value::Uint32(COORD_TYPE_SCREEN)],
            ))
            .expect("screen extents");
        assert_eq!(
            btn_scr_ext[0].items()[0].as_i64(),
            Some(i64::from(wx + 100))
        );
        assert_eq!(btn_scr_ext[0].items()[1].as_i64(), Some(i64::from(wy + 50)));

        let hit = client
            .call(Message::call(
                &app_bus,
                &handle.frame_path(),
                IFACE_COMPONENT,
                "GetAccessibleAtPoint",
                vec![
                    Value::Int32(wx + 100 + ww / 2),
                    Value::Int32(wy + 50 + wh / 2),
                    Value::Uint32(COORD_TYPE_SCREEN),
                ],
            ))
            .expect("GetAccessibleAtPoint");
        assert_eq!(hit[0].items()[1].as_str(), Some(btn_path.as_str()));

        // Action.GetActions + DoAction invokes button onclick handler
        let actions = client
            .call(Message::call(
                &app_bus,
                &btn_path,
                IFACE_ACTION,
                "GetActions",
                Vec::new(),
            ))
            .expect("GetActions");
        assert_eq!(actions[0].items()[0].items()[0].as_str(), Some("click"));
        let did = client
            .call(Message::call(
                &app_bus,
                &btn_path,
                IFACE_ACTION,
                "DoAction",
                vec![Value::Int32(0)],
            ))
            .expect("DoAction click");
        assert_eq!(did[0], Value::Bool(true));
        wait_for_snapshot(&shared, |snap| {
            snap.nodes
                .iter()
                .any(|n| n.automation_id.as_deref() == Some("out") && n.name == "applied")
        });

        // Action.DoAction toggles checkbox and updates GetState CHECKED bit
        let toggled = client
            .call(Message::call(
                &app_bus,
                &chk_path,
                IFACE_ACTION,
                "DoAction",
                vec![Value::Int32(0)],
            ))
            .expect("DoAction toggle");
        assert_eq!(toggled[0], Value::Bool(true));
        wait_for_snapshot(&shared, |snap| {
            snap.nodes
                .iter()
                .any(|n| n.automation_id.as_deref() == Some("chk") && n.toggle == Some(Toggle::On))
        });
        let chk_state = client
            .call(Message::call(
                &app_bus,
                &chk_path,
                IFACE_ACCESSIBLE,
                "GetState",
                Vec::new(),
            ))
            .expect("chk GetState");
        let lo = chk_state[0].items()[0].as_i64().unwrap() as u32;
        let hi = chk_state[0].items()[1].as_i64().unwrap() as u32;
        assert_ne!(lo & (1 << STATE_CHECKED), 0);
        assert_ne!(hi & (1 << (STATE_CHECKABLE - 32)), 0);

        // Text + EditableText mutates text input, masks password, and rejects readonly
        let pw_text = client
            .call(Message::call(
                &app_bus,
                &pw_path,
                IFACE_TEXT,
                "GetText",
                vec![Value::Int32(0), Value::Int32(-1)],
            ))
            .expect("password GetText");
        assert_eq!(pw_text[0].as_str(), Some("******"));

        let ro_set = client
            .call(Message::call(
                &app_bus,
                &ro_path,
                IFACE_EDITABLE_TEXT,
                "SetTextContents",
                vec![Value::str("nope")],
            ))
            .expect("readonly SetTextContents");
        assert_eq!(ro_set[0], Value::Bool(false));

        let set_ok = client
            .call(Message::call(
                &app_bus,
                &txt_path,
                IFACE_EDITABLE_TEXT,
                "SetTextContents",
                vec![Value::str("beta")],
            ))
            .expect("SetTextContents");
        assert_eq!(set_ok[0], Value::Bool(true));
        wait_for_snapshot(&shared, |snap| {
            snap.nodes.iter().any(|n| {
                n.automation_id.as_deref() == Some("txt") && n.value.as_deref() == Some("beta")
            })
        });
        let updated_text = client
            .call(Message::call(
                &app_bus,
                &txt_path,
                IFACE_TEXT,
                "GetText",
                vec![Value::Int32(0), Value::Int32(-1)],
            ))
            .expect("updated GetText");
        assert_eq!(updated_text[0].as_str(), Some("beta"));

        // sync_focus emits StateChanged("focused", 1) + Event.Focus::Focus
        handle.sync_focus();
        let mut saw_focused = false;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if let Ok(sig) = sig_rx.recv_timeout(Duration::from_millis(200))
                && sig.path.as_deref() == Some(txt_path.as_str())
                && sig.member.as_deref() == Some("StateChanged")
                && sig.body.first().and_then(Value::as_str) == Some("focused")
                && sig.body.get(1) == Some(&Value::Int32(1))
            {
                saw_focused = true;
                break;
            }
        }
        assert!(
            saw_focused,
            "expected StateChanged(focused, 1) for focused textbox"
        );

        // introspect succeeds and lists interfaces
        let xml = client
            .call(Message::call(
                &app_bus,
                &txt_path,
                IFACE_INTROSPECTABLE,
                "Introspect",
                Vec::new(),
            ))
            .expect("Introspect");
        assert!(
            xml[0]
                .as_str()
                .unwrap_or_default()
                .contains(IFACE_EDITABLE_TEXT)
        );

        // drop handle + close adapter -> Unembed delivered to registry
        drop(handle);
        adapter.close();
        let (un_name, un_path) = unembed_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("Unembed");
        assert_eq!(un_name, app_bus);
        assert_eq!(un_path, ROOT_PATH);

        worker.shutdown();
        client.close();
        registry.close();
        a11y_launcher.close();
    }

    #[test]
    fn supports_document_value_editable_edits_rebind_title_and_window_lifecycle_signals() {
        let (_daemon, addr) = private_bus();
        let (sig_tx, sig_rx) = mpsc::channel();
        let sig_tx = Mutex::new(sig_tx);
        let client = Bus::at(&addr, move |_, msg| {
            if msg.kind == SIGNAL {
                let _ = sig_tx.lock().unwrap().send(msg);
            }
        })
        .expect("connect client");
        client
            .call(Message::call(
                "org.freedesktop.DBus",
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus",
                "AddMatch",
                vec![Value::str(
                    "type='signal',interface='org.a11y.atspi.Event.Object'",
                )],
            ))
            .expect("AddMatch");

        let adapter = AtSpiAdapter::connect_at(&addr, "CeriLifecycle").expect("connect adapter");
        let app_bus = adapter.unique_name().to_string();

        // Application.Id read/write round-trip
        client
            .call(Message::call(
                &app_bus,
                ROOT_PATH,
                IFACE_PROPERTIES,
                "Set",
                vec![
                    Value::str(IFACE_APPLICATION),
                    Value::str("Id"),
                    Value::variant(Value::Int32(77)),
                ],
            ))
            .expect("set Application.Id");
        let app_id = client
            .call(Message::call(
                &app_bus,
                ROOT_PATH,
                IFACE_PROPERTIES,
                "Get",
                vec![Value::str(IFACE_APPLICATION), Value::str("Id")],
            ))
            .expect("get Application.Id");
        assert_eq!(app_id[0].as_i64(), Some(77));

        let html = r#"<!doctype html><title>Audio</title><body style="margin:0">
            <input id="box" type="text" value="hello" style="display:block;width:160px;height:28px">
            <input id="vol" type="range" min="0" max="100" value="40" style="display:block;width:160px;height:24px">
        </body>"#;
        let mut resources = ResourceBundle::default();
        resources
            .insert("/", "text/html; charset=utf-8", html.as_bytes().to_vec())
            .expect("html");
        let mut worker1 = EngineWorker::spawn_live(
            Size {
                width: 480.0,
                height: 320.0,
            },
            move || Ok(Browser::new(resources)),
            Arc::new(|| {}),
        )
        .expect("spawn worker1");
        worker1.navigate("https://app.ceri.invalid/").expect("nav1");
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if worker1
                .poll()
                .iter()
                .any(|e| matches!(e, ceri_engine::EngineWorkerEvent::Navigated { .. }))
            {
                break;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }

        let shared1 = worker1.accessibility();
        let handle = adapter.attach_window("main", "Audio", shared1.clone());

        // wait for ChildrenChanged("add") on root
        let mut saw_add = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if let Ok(sig) = sig_rx.recv_timeout(Duration::from_millis(100))
                && sig.path.as_deref() == Some(ROOT_PATH)
                && sig.member.as_deref() == Some("ChildrenChanged")
                && sig.body.first().and_then(Value::as_str) == Some("add")
            {
                saw_add = true;
                break;
            }
        }
        assert!(
            saw_add,
            "expected ChildrenChanged(add) when window attached"
        );

        // verify Document interface on root document node
        let frame_children = client
            .call(Message::call(
                &app_bus,
                &handle.frame_path(),
                IFACE_ACCESSIBLE,
                "GetChildren",
                Vec::new(),
            ))
            .expect("frame GetChildren");
        let doc_path = frame_children[0].items()[0].items()[1]
            .as_str()
            .expect("doc path")
            .to_string();
        let doc_title = client
            .call(Message::call(
                &app_bus,
                &doc_path,
                IFACE_DOCUMENT,
                "GetAttributeValue",
                vec![Value::str("Title")],
            ))
            .expect("Document.GetAttributeValue");
        assert_eq!(doc_title[0].as_str(), Some("Audio"));

        // find box + slider children under document
        let doc_children = client
            .call(Message::call(
                &app_bus,
                &doc_path,
                IFACE_ACCESSIBLE,
                "GetChildren",
                Vec::new(),
            ))
            .expect("doc GetChildren");
        let child_paths: Vec<String> = doc_children[0]
            .items()
            .iter()
            .map(|c| c.items()[1].as_str().unwrap_or_default().to_string())
            .collect();
        let box_path = &child_paths[0];
        let vol_path = &child_paths[1];

        // EditableText.InsertText + DeleteText mutate live control value
        let inserted = client
            .call(Message::call(
                &app_bus,
                box_path,
                IFACE_EDITABLE_TEXT,
                "InsertText",
                vec![Value::Int32(5), Value::str(" world!"), Value::Int32(6)],
            ))
            .expect("InsertText");
        assert_eq!(inserted[0], Value::Bool(true));
        wait_for_snapshot(&shared1, |snap| {
            snap.nodes.iter().any(|n| {
                n.automation_id.as_deref() == Some("box")
                    && n.value.as_deref() == Some("hello world")
            })
        });

        let deleted = client
            .call(Message::call(
                &app_bus,
                box_path,
                IFACE_EDITABLE_TEXT,
                "DeleteText",
                vec![Value::Int32(5), Value::Int32(11)],
            ))
            .expect("DeleteText");
        assert_eq!(deleted[0], Value::Bool(true));
        wait_for_snapshot(&shared1, |snap| {
            snap.nodes.iter().any(|n| {
                n.automation_id.as_deref() == Some("box") && n.value.as_deref() == Some("hello")
            })
        });

        // Value interface exposes slider range and current value and rejects non-finite updates
        let vol_cur = client
            .call(Message::call(
                &app_bus,
                vol_path,
                IFACE_PROPERTIES,
                "Get",
                vec![Value::str(IFACE_VALUE), Value::str("CurrentValue")],
            ))
            .expect("Value.CurrentValue");
        assert_eq!(vol_cur[0].as_f64(), Some(40.0));
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let err = client
                .call(Message::call(
                    &app_bus,
                    vol_path,
                    IFACE_PROPERTIES,
                    "Set",
                    vec![
                        Value::str(IFACE_VALUE),
                        Value::str("CurrentValue"),
                        Value::variant(Value::Double(bad)),
                    ],
                ))
                .expect_err("non-finite Value.CurrentValue must fail");
            assert!(err.contains("InvalidArgs"), "unexpected error: {err}");
        }
        client
            .call(Message::call(
                &app_bus,
                vol_path,
                IFACE_PROPERTIES,
                "Set",
                vec![
                    Value::str(IFACE_VALUE),
                    Value::str("CurrentValue"),
                    Value::variant(Value::Double(65.0)),
                ],
            ))
            .expect("finite Value.CurrentValue Set");
        wait_for_snapshot(&shared1, |snap| {
            snap.nodes.iter().any(|n| {
                n.automation_id.as_deref() == Some("vol") && n.value.as_deref() == Some("65")
            })
        });

        // update_title emits PropertyChange("accessible-name")
        handle.update_title("Renamed");
        let mut saw_rename = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if let Ok(sig) = sig_rx.recv_timeout(Duration::from_millis(100))
                && sig.path.as_deref() == Some(handle.frame_path().as_str())
                && sig.member.as_deref() == Some("PropertyChange")
                && sig.body.first().and_then(Value::as_str) == Some("accessible-name")
                && sig.body.get(3).and_then(Value::as_str) == Some("Renamed")
            {
                saw_rename = true;
                break;
            }
        }
        assert!(saw_rename, "expected PropertyChange(accessible-name)");

        // rebind to a fresh worker (simulating worker restart after crash)
        let mut resources2 = ResourceBundle::default();
        resources2
            .insert(
                "/",
                "text/html; charset=utf-8",
                b"<!doctype html><title>Recovered</title><body><p id='msg'>fresh</p></body>"
                    .to_vec(),
            )
            .expect("html2");
        let mut worker2 = EngineWorker::spawn_live(
            Size {
                width: 480.0,
                height: 320.0,
            },
            move || Ok(Browser::new(resources2)),
            Arc::new(|| {}),
        )
        .expect("spawn worker2");
        worker2.navigate("https://app.ceri.invalid/").expect("nav2");
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if worker2
                .poll()
                .iter()
                .any(|e| matches!(e, ceri_engine::EngineWorkerEvent::Navigated { .. }))
            {
                break;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        handle.rebind(worker2.accessibility());
        let new_children = client
            .call(Message::call(
                &app_bus,
                &handle.frame_path(),
                IFACE_ACCESSIBLE,
                "GetChildren",
                Vec::new(),
            ))
            .expect("rebound frame GetChildren");
        let new_doc = new_children[0].items()[0].items()[1]
            .as_str()
            .expect("rebound doc")
            .to_string();
        let new_title = client
            .call(Message::call(
                &app_bus,
                &new_doc,
                IFACE_DOCUMENT,
                "GetAttributeValue",
                vec![Value::str("Title")],
            ))
            .expect("rebound Document title");
        assert_eq!(new_title[0].as_str(), Some("Recovered"));

        // detach emits ChildrenChanged("remove")
        drop(handle);
        let mut saw_remove = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if let Ok(sig) = sig_rx.recv_timeout(Duration::from_millis(100))
                && sig.path.as_deref() == Some(ROOT_PATH)
                && sig.member.as_deref() == Some("ChildrenChanged")
                && sig.body.first().and_then(Value::as_str) == Some("remove")
            {
                saw_remove = true;
                break;
            }
        }
        assert!(
            saw_remove,
            "expected ChildrenChanged(remove) on window close"
        );

        worker1.shutdown();
        worker2.shutdown();
        adapter.close();
        client.close();
    }

    #[test]
    fn exposes_live_region_attributes_and_emits_announcement_signals_over_dbus() {
        let (_daemon, addr) = private_bus();
        let (sig_tx, sig_rx) = mpsc::channel();
        let sig_tx = Mutex::new(sig_tx);
        let client = Bus::at(&addr, move |_, msg| {
            if msg.kind == SIGNAL {
                let _ = sig_tx.lock().unwrap().send(msg);
            }
        })
        .expect("connect client");
        client
            .call(Message::call(
                "org.freedesktop.DBus",
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus",
                "AddMatch",
                vec![Value::str(
                    "type='signal',interface='org.a11y.atspi.Event.Object'",
                )],
            ))
            .expect("AddMatch");

        let adapter = AtSpiAdapter::connect_at(&addr, "CeriLive").expect("connect adapter");
        let app_bus = adapter.unique_name().to_string();

        let html = r#"<!doctype html><title>Live</title><body style="margin:0">
            <div id="status" role="status">Idle</div>
            <div id="alert" role="alert"></div>
            <button id="go" style="display:block;width:120px;height:32px">Go</button>
            <script>
                document.getElementById('go').onclick = () => {
                    document.getElementById('status').textContent = 'Synced';
                    document.getElementById('alert').textContent = 'Connection lost';
                };
            </script>
        </body>"#;
        let mut resources = ResourceBundle::default();
        resources
            .insert("/", "text/html; charset=utf-8", html.as_bytes().to_vec())
            .expect("html");
        let mut worker = EngineWorker::spawn_live(
            Size {
                width: 480.0,
                height: 320.0,
            },
            move || Ok(Browser::new(resources)),
            Arc::new(|| {}),
        )
        .expect("spawn worker");
        worker.navigate("https://app.ceri.invalid/").expect("nav");
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if worker
                .poll()
                .iter()
                .any(|e| matches!(e, ceri_engine::EngineWorkerEvent::Navigated { .. }))
            {
                break;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }

        let shared = worker.accessibility();
        let handle = adapter.attach_window("main", "Live", shared.clone());
        let snap0 = shared.activate_and_fetch().expect("initial snapshot");
        let find_path = |id: &str| {
            let raw = snap0
                .nodes
                .iter()
                .find(|n| n.automation_id.as_deref() == Some(id))
                .expect("node by id")
                .node
                .raw();
            format!("{}/n{raw}", handle.frame_path())
        };
        let status_path = find_path("status");
        let alert_path = find_path("alert");
        let go_path = find_path("go");

        // verify live and atomic object attributes over d-bus
        let status_attrs = client
            .call(Message::call(
                &app_bus,
                &status_path,
                IFACE_ACCESSIBLE,
                "GetAttributes",
                Vec::new(),
            ))
            .expect("status GetAttributes");
        assert_eq!(
            status_attrs[0].get("live").and_then(Value::as_str),
            Some("polite")
        );
        assert_eq!(
            status_attrs[0].get("atomic").and_then(Value::as_str),
            Some("true")
        );
        let alert_attrs = client
            .call(Message::call(
                &app_bus,
                &alert_path,
                IFACE_ACCESSIBLE,
                "GetAttributes",
                Vec::new(),
            ))
            .expect("alert GetAttributes");
        assert_eq!(
            alert_attrs[0].get("live").and_then(Value::as_str),
            Some("assertive")
        );

        // seed baseline snapshot then trigger live mutations via DoAction
        handle.sync_focus();
        let invoked = client
            .call(Message::call(
                &app_bus,
                &go_path,
                IFACE_ACTION,
                "DoAction",
                vec![Value::Int32(0)],
            ))
            .expect("DoAction go");
        assert_eq!(invoked[0], Value::Bool(true));
        wait_for_snapshot(&shared, |snap| {
            snap.nodes
                .iter()
                .any(|n| n.automation_id.as_deref() == Some("alert") && n.name == "Connection lost")
        });

        handle.sync_focus();
        let mut received = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(3);
        while received.len() < 2 && Instant::now() < deadline {
            if let Ok(sig) = sig_rx.recv_timeout(Duration::from_millis(200))
                && sig.member.as_deref() == Some("Announcement")
            {
                let level = sig.body.get(1).and_then(Value::as_i64).unwrap_or(-1) as i32;
                let text = sig
                    .body
                    .get(3)
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                received.push((sig.path.unwrap_or_default(), level, text));
            }
        }
        assert_eq!(
            received,
            vec![
                (alert_path, ATSPI_LIVE_ASSERTIVE, "Connection lost".into()),
                (status_path, ATSPI_LIVE_POLITE, "Synced".into()),
            ]
        );

        drop(handle);
        worker.shutdown();
        adapter.close();
        client.close();
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn mutate_atspi_fuzz_snapshot(
        base: &AccessibilitySnapshot,
        seed: u64,
    ) -> AccessibilitySnapshot {
        let mut s = seed ^ 0x517C_C1B7_2722_0A95;
        let mut next_u64 = || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        let mut snap = base.clone();
        if seed.is_multiple_of(50) {
            snap.nodes.clear();
            snap.focused = Some(0);
            return snap;
        }
        if (seed % 85) == 1 {
            let proto = snap.nodes[0].clone();
            snap.nodes.clear();
            for i in 0..2200usize {
                let mut node = proto.clone();
                node.node = base.nodes[i % base.nodes.len()].node;
                node.parent = i.checked_sub(1);
                node.first_child = (i + 1 < 2200).then_some(i + 1);
                node.last_child = node.first_child;
                node.prev_sibling = None;
                node.next_sibling = None;
                node.bounds = Some([1.0, 1.0, 120.0, 30.0]);
                node.visible = true;
                snap.nodes.push(node);
            }
        }
        let n = snap.nodes.len();
        let ops = 1 + ((next_u64() as usize) % 6);
        for _ in 0..ops {
            let idx = (next_u64() as usize) % n;
            let target = match next_u64() % 6 {
                0 => Some(n + ((next_u64() as usize) % 7)),
                1 => Some(usize::MAX),
                2 => Some(idx),
                3 => None,
                _ => Some((next_u64() as usize) % n),
            };
            match next_u64() % 6 {
                0 => snap.nodes[idx].parent = target,
                1 => snap.nodes[idx].first_child = target,
                2 => snap.nodes[idx].last_child = target,
                3 => snap.nodes[idx].prev_sibling = target,
                4 => snap.nodes[idx].next_sibling = target,
                _ => snap.focused = target,
            }
            if (next_u64() & 1) == 1 {
                snap.nodes[idx].bounds = match next_u64() % 3 {
                    0 => Some([f32::NAN, 0.0, 10.0, 10.0]),
                    1 => Some([0.0, 0.0, f32::INFINITY, 20.0]),
                    _ => Some([4.0, 4.0, 100.0, 24.0]),
                };
                snap.nodes[idx].name = format!("n{}", next_u64() % 43);
                snap.nodes[idx].value = Some(format!("v{}", next_u64() % 29));
            }
        }
        snap
    }

    #[test]
    fn fuzz_500_atspi_tree_mutations_and_cache_queries_never_panic() {
        let mut resources = ResourceBundle::default();
        resources
            .insert(
                "/",
                "text/html; charset=utf-8",
                br#"<!doctype html><title>ATSPI Fuzz</title><body style="margin:0">
                    <div id="status" role="status">Ready</div>
                    <button id="b1">Go</button>
                    <input id="t1" type="text" value="abc">
                    <input id="c1" type="checkbox" checked>
                </body>"#
                    .to_vec(),
            )
            .expect("html");
        let mut worker = EngineWorker::spawn_live(
            Size {
                width: 480.0,
                height: 320.0,
            },
            move || Ok(Browser::new(resources)),
            Arc::new(|| {}),
        )
        .expect("spawn worker");
        worker.navigate("https://app.ceri.invalid/").expect("nav");
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if worker
                .poll()
                .iter()
                .any(|e| matches!(e, ceri_engine::EngineWorkerEvent::Navigated { .. }))
            {
                break;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        let shared = worker.accessibility();
        let base = shared.activate_and_fetch().expect("base snapshot");
        worker.shutdown();

        let mut prev = (*base).clone();
        let adapter_state = AdapterState::new("CeriFuzz".into());
        adapter_state.lock_windows().insert(
            1,
            WindowEntry {
                id: 1,
                label: "main".into(),
                title: "Main".into(),
                position: (0, 0),
                size: (480, 320),
                scale: 1.0,
                shared: shared.clone(),
                last_focused: 0,
                last_snapshot: None,
            },
        );
        for case in 0..500u64 {
            let next = mutate_atspi_fuzz_snapshot(&base, case);
            let _ = diff_accessibility_snapshots(None, &next);
            let _ = diff_accessibility_snapshots(Some(&prev), &next);
            let _ = hit_test_ref(
                ":1.0",
                "/org/a11y/atspi/accessible/w1",
                (0, 0),
                1.0,
                Some(&next),
                10,
                10,
                COORD_TYPE_WINDOW,
            );
            let probe_max = next.nodes.len().min(6) + 2;
            for idx in 0..probe_max {
                let _ = node_states(&next, idx);
                let _ = node_interfaces(&next, idx);
                let _ = node_text(&next, idx);
                let _ = node_extents(&next, idx, (0, 0), 1.0, COORD_TYPE_PARENT);
                let _ = dispatch_node_accessible(
                    ":1.0",
                    "/org/a11y/atspi/accessible/w1",
                    &next,
                    idx,
                    "GetChildren",
                    &[],
                );
                let _ = dispatch_node_accessible(
                    ":1.0",
                    "/org/a11y/atspi/accessible/w1",
                    &next,
                    idx,
                    "GetChildAtIndex",
                    &[Value::Int32(0)],
                );
                let _ = dispatch_node_text((0, 0), 1.0, &next, idx, "GetText", &[]);
            }
            shared.publish(Some(Arc::new(next.clone())));
            let _ = build_cache_items(":1.0", &adapter_state);
            prev = next;
        }
    }
}
