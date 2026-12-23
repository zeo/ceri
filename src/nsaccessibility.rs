// macos nsaccessibility projection, notification diffing, and objective-c runtime bridge

use ceri_engine::{
    A11yNode, AccessibilityAction, AccessibilitySnapshot, LivePoliteness, SharedAccessibility,
    Toggle, WindowAccessibility,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

pub const AX_WEB_AREA: &str = "AXWebArea";
pub const AX_BUTTON: &str = "AXButton";
pub const AX_LINK: &str = "AXLink";
pub const AX_HEADING: &str = "AXHeading";
pub const AX_STATIC_TEXT: &str = "AXStaticText";
pub const AX_TEXT_FIELD: &str = "AXTextField";
pub const AX_CHECK_BOX: &str = "AXCheckBox";
pub const AX_RADIO_BUTTON: &str = "AXRadioButton";
pub const AX_SLIDER: &str = "AXSlider";
pub const AX_INCREMENTOR: &str = "AXIncrementor";
pub const AX_POP_UP_BUTTON: &str = "AXPopUpButton";
pub const AX_LIST: &str = "AXList";
pub const AX_MENU_ITEM: &str = "AXMenuItem";
pub const AX_IMAGE: &str = "AXImage";
pub const AX_GROUP: &str = "AXGroup";
pub const AX_TABLE: &str = "AXTable";
pub const AX_ROW: &str = "AXRow";
pub const AX_CELL: &str = "AXCell";
pub const AX_TAB_GROUP: &str = "AXTabGroup";
pub const AX_PROGRESS_INDICATOR: &str = "AXProgressIndicator";
pub const AX_TOOLBAR: &str = "AXToolbar";
pub const AX_MENU: &str = "AXMenu";
pub const AX_SPLITTER: &str = "AXSplitter";
pub const AX_OUTLINE: &str = "AXOutline";
pub const AX_HELP_TAG: &str = "AXHelpTag";

pub const AX_SECURE_TEXT_FIELD: &str = "AXSecureTextField";
pub const AX_SEARCH_FIELD: &str = "AXSearchField";
pub const AX_SWITCH: &str = "AXSwitch";
pub const AX_CONTENT_LIST: &str = "AXContentList";
pub const AX_TAB_BUTTON: &str = "AXTabButton";
pub const AX_TAB_PANEL: &str = "AXTabPanel";
pub const AX_APPLICATION_DIALOG: &str = "AXApplicationDialog";
pub const AX_APPLICATION_ALERT: &str = "AXApplicationAlert";
pub const AX_LANDMARK_NAVIGATION: &str = "AXLandmarkNavigation";
pub const AX_LANDMARK_MAIN: &str = "AXLandmarkMain";
pub const AX_LANDMARK_BANNER: &str = "AXLandmarkBanner";
pub const AX_LANDMARK_CONTENT_INFO: &str = "AXLandmarkContentInfo";
pub const AX_LANDMARK_COMPLEMENTARY: &str = "AXLandmarkComplementary";
pub const AX_LANDMARK_SEARCH: &str = "AXLandmarkSearch";
pub const AX_LANDMARK_REGION: &str = "AXLandmarkRegion";
pub const AX_LANDMARK_FORM: &str = "AXLandmarkForm";
pub const AX_DOCUMENT_ARTICLE: &str = "AXDocumentArticle";

pub const AX_PRESS_ACTION: &str = "AXPress";
pub const AX_CONFIRM_ACTION: &str = "AXConfirm";
pub const AX_SHOW_MENU_ACTION: &str = "AXShowMenu";

pub const AX_FOCUSED_UI_ELEMENT_CHANGED: &str = "AXFocusedUIElementChanged";
pub const AX_VALUE_CHANGED: &str = "AXValueChanged";
pub const AX_TITLE_CHANGED: &str = "AXTitleChanged";
pub const AX_LAYOUT_CHANGED: &str = "AXLayoutChanged";
pub const AX_UI_ELEMENT_DESTROYED: &str = "AXUIElementDestroyed";
pub const AX_LIVE_REGION_CHANGED: &str = "AXLiveRegionChanged";
pub const AX_ANNOUNCEMENT_REQUESTED: &str = "AXAnnouncementRequested";

pub const AX_ANNOUNCEMENT_KEY: &str = "AXAnnouncement";
pub const AX_PRIORITY_KEY: &str = "AXPriority";
pub const AX_PRIORITY_MEDIUM: i64 = 50;
pub const AX_PRIORITY_HIGH: i64 = 90;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RoleMapping {
    pub role: &'static str,
    pub subrole: Option<&'static str>,
}

pub fn map_role(role: &str, is_root: bool, password: bool) -> RoleMapping {
    if is_root {
        return RoleMapping {
            role: AX_WEB_AREA,
            subrole: None,
        };
    }
    if password {
        return RoleMapping {
            role: AX_TEXT_FIELD,
            subrole: Some(AX_SECURE_TEXT_FIELD),
        };
    }
    match role {
        "document" | "webarea" => RoleMapping {
            role: AX_WEB_AREA,
            subrole: None,
        },
        "button" => RoleMapping {
            role: AX_BUTTON,
            subrole: None,
        },
        "link" => RoleMapping {
            role: AX_LINK,
            subrole: None,
        },
        "heading" => RoleMapping {
            role: AX_HEADING,
            subrole: None,
        },
        "text" | "static" | "label" => RoleMapping {
            role: AX_STATIC_TEXT,
            subrole: None,
        },
        "textbox" => RoleMapping {
            role: AX_TEXT_FIELD,
            subrole: None,
        },
        "searchbox" => RoleMapping {
            role: AX_TEXT_FIELD,
            subrole: Some(AX_SEARCH_FIELD),
        },
        "checkbox" => RoleMapping {
            role: AX_CHECK_BOX,
            subrole: None,
        },
        "switch" => RoleMapping {
            role: AX_CHECK_BOX,
            subrole: Some(AX_SWITCH),
        },
        "radio" => RoleMapping {
            role: AX_RADIO_BUTTON,
            subrole: None,
        },
        "slider" => RoleMapping {
            role: AX_SLIDER,
            subrole: None,
        },
        "spinbutton" => RoleMapping {
            role: AX_INCREMENTOR,
            subrole: None,
        },
        "combobox" => RoleMapping {
            role: AX_POP_UP_BUTTON,
            subrole: None,
        },
        "listbox" => RoleMapping {
            role: AX_LIST,
            subrole: None,
        },
        "option" | "menuitem" | "menuitemcheckbox" | "menuitemradio" => RoleMapping {
            role: AX_MENU_ITEM,
            subrole: None,
        },
        "img" | "image" => RoleMapping {
            role: AX_IMAGE,
            subrole: None,
        },
        "list" => RoleMapping {
            role: AX_LIST,
            subrole: Some(AX_CONTENT_LIST),
        },
        "table" => RoleMapping {
            role: AX_TABLE,
            subrole: None,
        },
        "row" => RoleMapping {
            role: AX_ROW,
            subrole: None,
        },
        "cell" | "gridcell" | "columnheader" | "rowheader" => RoleMapping {
            role: AX_CELL,
            subrole: None,
        },
        "tab" => RoleMapping {
            role: AX_RADIO_BUTTON,
            subrole: Some(AX_TAB_BUTTON),
        },
        "tablist" => RoleMapping {
            role: AX_TAB_GROUP,
            subrole: None,
        },
        "tabpanel" => RoleMapping {
            role: AX_GROUP,
            subrole: Some(AX_TAB_PANEL),
        },
        "dialog" | "alertdialog" => RoleMapping {
            role: AX_GROUP,
            subrole: Some(AX_APPLICATION_DIALOG),
        },
        "alert" => RoleMapping {
            role: AX_GROUP,
            subrole: Some(AX_APPLICATION_ALERT),
        },
        "navigation" => RoleMapping {
            role: AX_GROUP,
            subrole: Some(AX_LANDMARK_NAVIGATION),
        },
        "main" => RoleMapping {
            role: AX_GROUP,
            subrole: Some(AX_LANDMARK_MAIN),
        },
        "banner" => RoleMapping {
            role: AX_GROUP,
            subrole: Some(AX_LANDMARK_BANNER),
        },
        "contentinfo" => RoleMapping {
            role: AX_GROUP,
            subrole: Some(AX_LANDMARK_CONTENT_INFO),
        },
        "complementary" => RoleMapping {
            role: AX_GROUP,
            subrole: Some(AX_LANDMARK_COMPLEMENTARY),
        },
        "search" => RoleMapping {
            role: AX_GROUP,
            subrole: Some(AX_LANDMARK_SEARCH),
        },
        "region" => RoleMapping {
            role: AX_GROUP,
            subrole: Some(AX_LANDMARK_REGION),
        },
        "form" => RoleMapping {
            role: AX_GROUP,
            subrole: Some(AX_LANDMARK_FORM),
        },
        "article" => RoleMapping {
            role: AX_GROUP,
            subrole: Some(AX_DOCUMENT_ARTICLE),
        },
        "progressbar" | "meter" => RoleMapping {
            role: AX_PROGRESS_INDICATOR,
            subrole: None,
        },
        "toolbar" => RoleMapping {
            role: AX_TOOLBAR,
            subrole: None,
        },
        "menu" | "menubar" => RoleMapping {
            role: AX_MENU,
            subrole: None,
        },
        "separator" => RoleMapping {
            role: AX_SPLITTER,
            subrole: None,
        },
        "tree" => RoleMapping {
            role: AX_OUTLINE,
            subrole: None,
        },
        "tooltip" => RoleMapping {
            role: AX_HELP_TAG,
            subrole: None,
        },
        _ => RoleMapping {
            role: AX_GROUP,
            subrole: None,
        },
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AxAction {
    Press,
    Confirm,
    ShowMenu,
}

impl AxAction {
    pub fn as_ns_name(self) -> &'static str {
        match self {
            Self::Press => AX_PRESS_ACTION,
            Self::Confirm => AX_CONFIRM_ACTION,
            Self::ShowMenu => AX_SHOW_MENU_ACTION,
        }
    }

    pub fn from_ns_name(name: &str) -> Option<Self> {
        match name {
            AX_PRESS_ACTION => Some(Self::Press),
            AX_CONFIRM_ACTION => Some(Self::Confirm),
            AX_SHOW_MENU_ACTION => Some(Self::ShowMenu),
            _ => None,
        }
    }
}

pub fn supported_actions(node: &A11yNode) -> Vec<AxAction> {
    if node.disabled {
        return Vec::new();
    }
    match node.role.as_str() {
        "button" | "link" | "checkbox" | "switch" | "radio" | "tab" | "menuitem"
        | "menuitemcheckbox" | "menuitemradio" | "option" => vec![AxAction::Press],
        "combobox" => vec![AxAction::Press, AxAction::ShowMenu],
        "textbox" | "searchbox" | "spinbutton" => vec![AxAction::Confirm],
        _ if node.toggle.is_some() => vec![AxAction::Press],
        _ => Vec::new(),
    }
}

pub fn action_to_engine(action: AxAction, node: &A11yNode) -> Option<AccessibilityAction> {
    if node.disabled {
        return None;
    }
    let raw_id = node.node.raw();
    match action {
        AxAction::Press => {
            if node.toggle.is_some()
                || matches!(node.role.as_str(), "checkbox" | "switch" | "radio")
            {
                Some(AccessibilityAction::Toggle(raw_id))
            } else if supported_actions(node).contains(&AxAction::Press) {
                Some(AccessibilityAction::Invoke(raw_id))
            } else {
                None
            }
        }
        AxAction::Confirm => supported_actions(node)
            .contains(&AxAction::Confirm)
            .then_some(AccessibilityAction::Invoke(raw_id)),
        AxAction::ShowMenu => supported_actions(node)
            .contains(&AxAction::ShowMenu)
            .then_some(AccessibilityAction::Invoke(raw_id)),
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AxPoint {
    pub x: f64,
    pub y: f64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AxRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl AxRect {
    pub fn contains(self, point: AxPoint) -> bool {
        self.width > 0.0
            && self.height > 0.0
            && point.x >= self.x
            && point.x < self.x + self.width
            && point.y >= self.y
            && point.y < self.y + self.height
    }
}

// physical window origin/size from winit paired with the primary display height in appkit points
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScreenMetrics {
    pub window_origin_x: f64,
    pub window_origin_y: f64,
    pub window_width: f64,
    pub window_height: f64,
    pub scale: f64,
    pub primary_screen_height: f64,
}

impl Default for ScreenMetrics {
    fn default() -> Self {
        Self {
            window_origin_x: 0.0,
            window_origin_y: 0.0,
            window_width: 800.0,
            window_height: 600.0,
            scale: 1.0,
            primary_screen_height: 900.0,
        }
    }
}

impl ScreenMetrics {
    fn safe_scale(self) -> f64 {
        if self.scale.is_finite() && self.scale > 0.0 {
            self.scale
        } else {
            1.0
        }
    }
}

// appkit screen coordinates place (0, 0) at the bottom-left of the primary display while engine
// bounds are css pixels from the viewport top-left
pub fn viewport_to_appkit_rect(bounds: [f32; 4], metrics: ScreenMetrics) -> AxRect {
    let scale = metrics.safe_scale();
    let origin_x = metrics.window_origin_x / scale;
    let origin_y = metrics.window_origin_y / scale;
    let x = origin_x + f64::from(bounds[0]);
    let top_from_screen_top = origin_y + f64::from(bounds[1]);
    let width = f64::from(bounds[2]).max(0.0);
    let height = f64::from(bounds[3]).max(0.0);
    let y = metrics.primary_screen_height - (top_from_screen_top + height);
    AxRect {
        x,
        y,
        width,
        height,
    }
}

pub fn appkit_point_to_viewport(point: AxPoint, metrics: ScreenMetrics) -> (f32, f32) {
    let scale = metrics.safe_scale();
    let origin_x = metrics.window_origin_x / scale;
    let origin_y = metrics.window_origin_y / scale;
    let vx = point.x - origin_x;
    let vy = (metrics.primary_screen_height - point.y) - origin_y;
    (vx as f32, vy as f32)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AxValue {
    None,
    String(String),
    Int(i64),
}

#[derive(Clone, Debug, PartialEq)]
pub struct AxElement {
    pub raw_id: u64,
    pub parent_id: Option<u64>,
    pub child_ids: Vec<u64>,
    pub role: &'static str,
    pub subrole: Option<&'static str>,
    pub title: String,
    pub label: String,
    pub identifier: Option<String>,
    pub value: AxValue,
    pub heading_level: Option<u8>,
    pub live: LivePoliteness,
    pub live_atomic: bool,
    pub live_root: bool,
    pub live_text: String,
    pub enabled: bool,
    pub focused: bool,
    pub focusable: bool,
    pub editable: bool,
    pub visible: bool,
    pub frame: AxRect,
    pub actions: Vec<AxAction>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AxTree {
    pub root_id: Option<u64>,
    pub focused_id: Option<u64>,
    pub title: String,
    elements: BTreeMap<u64, AxElement>,
    order: Vec<u64>,
}

impl AxTree {
    pub fn from_snapshot(
        snapshot: &AccessibilitySnapshot,
        metrics: ScreenMetrics,
        fallback_title: &str,
    ) -> Self {
        let mut elements = BTreeMap::new();
        let mut seen_ids = BTreeSet::new();
        let mut order = Vec::with_capacity(snapshot.nodes.len());
        let title = if snapshot.title.is_empty() {
            fallback_title.to_string()
        } else {
            snapshot.title.clone()
        };
        for (index, node) in snapshot.nodes.iter().enumerate() {
            let is_root = index == 0;
            let raw_id = node.node.raw();
            if !seen_ids.insert(raw_id) {
                continue;
            }
            let parent_id = node
                .parent
                .and_then(|parent| {
                    (parent != index)
                        .then(|| snapshot.nodes.get(parent))
                        .flatten()
                })
                .map(|n| n.node.raw());
            let child_ids = snapshot
                .children_of(index)
                .into_iter()
                .filter(|&child| child != index)
                .filter_map(|child| snapshot.nodes.get(child).map(|n| n.node.raw()))
                .filter(|&cid| cid != raw_id)
                .collect();
            let mapping = map_role(&node.role, is_root, node.password);
            let value = if let Some(toggle) = node.toggle {
                AxValue::Int(match toggle {
                    Toggle::Off => 0,
                    Toggle::On => 1,
                    Toggle::Indeterminate => 2,
                })
            } else if let Some(level) = node.heading_level {
                AxValue::Int(i64::from(level))
            } else if let Some(text) = &node.value {
                AxValue::String(text.clone())
            } else if mapping.role == AX_STATIC_TEXT && !node.name.is_empty() {
                AxValue::String(node.name.clone())
            } else {
                AxValue::None
            };
            let label = if is_root && node.name.is_empty() {
                title.clone()
            } else {
                node.name.clone()
            };
            let element_title = match mapping.role {
                AX_WEB_AREA | AX_BUTTON | AX_LINK | AX_CHECK_BOX | AX_RADIO_BUTTON | AX_HEADING => {
                    label.clone()
                }
                _ => String::new(),
            };
            let bounds = node.bounds.unwrap_or([
                0.0,
                0.0,
                snapshot.viewport.width,
                snapshot.viewport.height,
            ]);
            let frame = viewport_to_appkit_rect(bounds, metrics);
            let editable = !node.disabled
                && !node.read_only
                && (node.password
                    || matches!(node.role.as_str(), "textbox" | "searchbox" | "spinbutton"));
            let actions = supported_actions(node);
            let live_root = snapshot.is_live_region_root(index);
            let live_text = if live_root {
                snapshot.live_text(index)
            } else {
                String::new()
            };

            order.push(raw_id);
            elements.insert(
                raw_id,
                AxElement {
                    raw_id,
                    parent_id,
                    child_ids,
                    role: mapping.role,
                    subrole: mapping.subrole,
                    title: element_title,
                    label,
                    identifier: node.automation_id.clone(),
                    value,
                    heading_level: node.heading_level,
                    live: node.live,
                    live_atomic: node.live_atomic,
                    live_root,
                    live_text,
                    enabled: !node.disabled,
                    focused: node.focused,
                    focusable: node.focusable,
                    editable,
                    visible: node.visible,
                    frame,
                    actions,
                },
            );
        }
        let root_id = order.first().copied();
        let focused_id = snapshot
            .focused
            .and_then(|idx| snapshot.nodes.get(idx))
            .map(|node| node.node.raw())
            .filter(|id| elements.contains_key(id));
        Self {
            root_id,
            focused_id,
            title,
            elements,
            order,
        }
    }

    pub fn len(&self) -> usize {
        self.order.len()
    }

    pub fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    pub fn root(&self) -> Option<&AxElement> {
        self.root_id.and_then(|id| self.elements.get(&id))
    }

    pub fn element(&self, raw_id: u64) -> Option<&AxElement> {
        self.elements.get(&raw_id)
    }

    pub fn children_of(&self, raw_id: u64) -> Vec<&AxElement> {
        let Some(parent) = self.elements.get(&raw_id) else {
            return Vec::new();
        };
        parent
            .child_ids
            .iter()
            .filter_map(|child| self.elements.get(child))
            .collect()
    }

    pub fn focused(&self) -> Option<&AxElement> {
        self.focused_id.and_then(|id| self.elements.get(&id))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    pub fn hit_test(&self, point: AxPoint) -> Option<&AxElement> {
        let root_id = self.root_id?;
        if !point.x.is_finite() || !point.y.is_finite() {
            return self.elements.get(&root_id);
        }
        let mut visited = BTreeSet::new();
        let mut stack = vec![(root_id, false)];
        while let Some((id, checked_children)) = stack.pop() {
            let Some(elem) = self.elements.get(&id) else {
                continue;
            };
            if checked_children {
                if elem.visible && elem.frame.contains(point) {
                    return Some(elem);
                }
                continue;
            }
            if !visited.insert(id) {
                continue;
            }
            stack.push((id, true));
            for &child in &elem.child_ids {
                if child != id && !visited.contains(&child) {
                    stack.push((child, false));
                }
            }
        }
        self.elements.get(&root_id)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AxNotification {
    pub name: &'static str,
    pub target_id: u64,
    pub announcement: Option<String>,
    pub priority: Option<i64>,
}

impl AxNotification {
    pub fn simple(name: &'static str, target_id: u64) -> Self {
        Self {
            name,
            target_id,
            announcement: None,
            priority: None,
        }
    }

    pub fn announcement(target_id: u64, text: String, politeness: LivePoliteness) -> Self {
        let priority = match politeness {
            LivePoliteness::Assertive => AX_PRIORITY_HIGH,
            LivePoliteness::Polite | LivePoliteness::Off => AX_PRIORITY_MEDIUM,
        };
        Self {
            name: AX_ANNOUNCEMENT_REQUESTED,
            target_id,
            announcement: Some(text),
            priority: Some(priority),
        }
    }
}

#[cfg_attr(debug_assertions, inline(never))]
pub fn diff_trees(prev: Option<&AxTree>, next: &AxTree) -> Vec<AxNotification> {
    let mut events = Vec::new();
    let Some(root_id) = next.root_id.filter(|id| next.elements.contains_key(id)) else {
        return events;
    };
    let Some(prev) = prev else {
        events.push(AxNotification::simple(AX_LAYOUT_CHANGED, root_id));
        if let Some(focused) = next.focused_id.filter(|id| next.elements.contains_key(id)) {
            events.push(AxNotification::simple(
                AX_FOCUSED_UI_ELEMENT_CHANGED,
                focused,
            ));
        }
        for &id in &next.order {
            if let Some(curr) = next.elements.get(&id)
                && curr.live_root
                && curr.subrole == Some(AX_APPLICATION_ALERT)
                && !curr.live_text.is_empty()
            {
                events.push(AxNotification::simple(AX_LIVE_REGION_CHANGED, id));
                events.push(AxNotification::announcement(
                    root_id,
                    curr.live_text.clone(),
                    curr.live,
                ));
            }
        }
        return events;
    };

    if prev.title != next.title {
        events.push(AxNotification::simple(AX_TITLE_CHANGED, root_id));
    }
    if prev.focused_id != next.focused_id
        && let Some(focused) = next.focused_id.filter(|id| next.elements.contains_key(id))
    {
        events.push(AxNotification::simple(
            AX_FOCUSED_UI_ELEMENT_CHANGED,
            focused,
        ));
    }

    let mut layout_changed = prev.order != next.order;
    let mut assertive_live = Vec::new();
    let mut polite_live = Vec::new();
    for &id in &next.order {
        let Some(curr) = next.elements.get(&id) else {
            continue;
        };
        let old = prev.elements.get(&id);
        match old {
            None => {
                layout_changed = true;
            }
            Some(old) => {
                if old.value != curr.value {
                    events.push(AxNotification::simple(AX_VALUE_CHANGED, id));
                }
                if old.child_ids != curr.child_ids
                    || old.frame != curr.frame
                    || old.visible != curr.visible
                {
                    layout_changed = true;
                }
            }
        }
        if curr.live_root && !curr.live_text.is_empty() {
            let changed = match old {
                None => true,
                Some(old) => old.live == LivePoliteness::Off || old.live_text != curr.live_text,
            };
            if changed {
                let pair = (id, curr.live_text.clone(), curr.live);
                match curr.live {
                    LivePoliteness::Assertive => assertive_live.push(pair),
                    LivePoliteness::Polite => polite_live.push(pair),
                    LivePoliteness::Off => {}
                }
            }
        }
    }
    for (id, text, politeness) in assertive_live.into_iter().chain(polite_live) {
        events.push(AxNotification::simple(AX_LIVE_REGION_CHANGED, id));
        events.push(AxNotification::announcement(root_id, text, politeness));
    }
    if layout_changed {
        events.push(AxNotification::simple(AX_LAYOUT_CHANGED, root_id));
    }
    events
}

pub trait AxNotifier: Send + Sync {
    fn notify(&self, notification: &AxNotification);
}

struct NoopNotifier;

impl AxNotifier for NoopNotifier {
    fn notify(&self, _notification: &AxNotification) {}
}

struct BridgeState {
    shared: Arc<SharedAccessibility>,
    title: String,
    metrics: ScreenMetrics,
    last_tree: Option<AxTree>,
}

pub struct MacAccessibilityBridge {
    label: String,
    state: Mutex<BridgeState>,
    closed: AtomicBool,
    notifier: Arc<dyn AxNotifier>,
}

impl MacAccessibilityBridge {
    pub fn new(
        label: impl Into<String>,
        title: impl Into<String>,
        shared: Arc<SharedAccessibility>,
        primary_screen_height: f64,
    ) -> Self {
        Self::with_notifier(
            label,
            title,
            shared,
            primary_screen_height,
            Arc::new(NoopNotifier),
        )
    }

    pub fn with_notifier(
        label: impl Into<String>,
        title: impl Into<String>,
        shared: Arc<SharedAccessibility>,
        primary_screen_height: f64,
        notifier: Arc<dyn AxNotifier>,
    ) -> Self {
        Self {
            label: label.into(),
            state: Mutex::new(BridgeState {
                shared,
                title: title.into(),
                metrics: ScreenMetrics {
                    primary_screen_height,
                    ..ScreenMetrics::default()
                },
                last_tree: None,
            }),
            closed: AtomicBool::new(false),
            notifier,
        }
    }

    pub fn label(&self) -> &str {
        &self.label
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub fn metrics(&self) -> ScreenMetrics {
        self.lock_state().metrics
    }

    pub fn snapshot_tree(&self) -> Option<AxTree> {
        if self.is_closed() {
            return None;
        }
        let (shared, metrics, title) = {
            let state = self.lock_state();
            (state.shared.clone(), state.metrics, state.title.clone())
        };
        let snapshot = shared.activate_and_fetch()?;
        Some(AxTree::from_snapshot(&snapshot, metrics, &title))
    }

    pub fn sync_and_notify(&self) -> Vec<AxNotification> {
        if self.is_closed() {
            return Vec::new();
        }
        let (shared, metrics, title) = {
            let state = self.lock_state();
            (state.shared.clone(), state.metrics, state.title.clone())
        };
        let Some(snapshot) = shared.refresh() else {
            return Vec::new();
        };
        let next = AxTree::from_snapshot(&snapshot, metrics, &title);
        let events = {
            let mut state = self.lock_state();
            let diff = diff_trees(state.last_tree.as_ref(), &next);
            state.last_tree = Some(next);
            diff
        };
        for event in &events {
            self.notifier.notify(event);
        }
        events
    }

    pub fn perform_action(&self, raw_id: u64, action: AxAction) -> bool {
        if self.is_closed() {
            return false;
        }
        let shared = self.lock_state().shared.clone();
        let Some(snapshot) = shared.activate_and_fetch() else {
            return false;
        };
        let Some(index) = snapshot.index_of(raw_id) else {
            return false;
        };
        let Some(node) = snapshot.nodes.get(index) else {
            return false;
        };
        let Some(engine_action) = action_to_engine(action, node) else {
            return false;
        };
        shared.send_action(engine_action)
    }

    pub fn set_value(&self, raw_id: u64, value: String) -> bool {
        if self.is_closed() {
            return false;
        }
        let shared = self.lock_state().shared.clone();
        let Some(snapshot) = shared.activate_and_fetch() else {
            return false;
        };
        let Some(index) = snapshot.index_of(raw_id) else {
            return false;
        };
        let Some(node) = snapshot.nodes.get(index) else {
            return false;
        };
        if node.disabled || node.read_only {
            return false;
        }
        shared.send_action(AccessibilityAction::SetValue(raw_id, value))
    }

    pub fn set_focused(&self, raw_id: u64, focused: bool) -> bool {
        if self.is_closed() || !focused {
            return false;
        }
        let shared = self.lock_state().shared.clone();
        let Some(snapshot) = shared.activate_and_fetch() else {
            return false;
        };
        let Some(index) = snapshot.index_of(raw_id) else {
            return false;
        };
        let Some(node) = snapshot.nodes.get(index) else {
            return false;
        };
        if node.disabled || !node.focusable {
            return false;
        }
        shared.send_action(AccessibilityAction::Focus(raw_id))
    }

    pub fn hit_test(&self, point: AxPoint) -> Option<AxElement> {
        self.snapshot_tree()?.hit_test(point).cloned()
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, BridgeState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl WindowAccessibility for MacAccessibilityBridge {
    fn rebind(&self, shared: Arc<SharedAccessibility>) {
        if self.is_closed() {
            return;
        }
        {
            let mut state = self.lock_state();
            state.shared = shared;
            state.last_tree = None;
        }
        let _ = self.sync_and_notify();
    }

    fn sync_focus(&self) {
        let _ = self.sync_and_notify();
    }

    fn update_bounds(&self, position: (i32, i32), size: (u32, u32), scale: f64) {
        if self.is_closed() {
            return;
        }
        let changed = {
            let mut state = self.lock_state();
            let next = ScreenMetrics {
                window_origin_x: f64::from(position.0),
                window_origin_y: f64::from(position.1),
                window_width: f64::from(size.0),
                window_height: f64::from(size.1),
                scale: if scale.is_finite() && scale > 0.0 {
                    scale
                } else {
                    1.0
                },
                primary_screen_height: state.metrics.primary_screen_height,
            };
            let diff = state.metrics != next;
            state.metrics = next;
            diff
        };
        if changed {
            let _ = self.sync_and_notify();
        }
    }

    fn update_title(&self, title: &str) {
        if self.is_closed() {
            return;
        }
        let changed = {
            let mut state = self.lock_state();
            let diff = state.title != title;
            state.title = title.to_string();
            diff
        };
        if changed {
            let _ = self.sync_and_notify();
        }
    }

    fn close(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        let root_id = {
            let mut state = self.lock_state();
            state.last_tree.take().and_then(|tree| tree.root_id)
        };
        if let Some(root_id) = root_id {
            self.notifier
                .notify(&AxNotification::simple(AX_UI_ELEMENT_DESTROYED, root_id));
        }
    }
}

#[cfg(target_os = "macos")]
pub fn attach_window(
    label: &str,
    title: &str,
    handle: Option<ceri_engine::NativeHandle>,
    shared: Arc<SharedAccessibility>,
) -> Box<dyn WindowAccessibility> {
    platform::attach_window(label, title, handle, shared)
}

#[cfg(target_os = "macos")]
mod platform {
    use super::{
        AX_ANNOUNCEMENT_KEY, AX_PRIORITY_KEY, AX_PRIORITY_MEDIUM, AX_UI_ELEMENT_DESTROYED,
        AxAction, AxNotification, AxNotifier, AxPoint, AxValue, MacAccessibilityBridge,
    };
    use crate::objc::{Point, msg};
    use ceri_engine::{NativeHandle, SharedAccessibility, WindowAccessibility};
    use std::collections::HashMap;
    use std::ffi::{CStr, CString, c_char, c_void};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};

    type Id = *mut c_void;
    type Class = *mut c_void;
    type Sel = *const c_void;
    type Ivar = *const c_void;
    type Imp = *const c_void;
    type Bool = i8;

    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default)]
    struct NSPoint {
        x: f64,
        y: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default)]
    struct NSSize {
        width: f64,
        height: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default)]
    struct NSRect {
        origin: NSPoint,
        size: NSSize,
    }

    #[link(name = "objc")]
    unsafe extern "C" {
        fn objc_getClass(name: *const c_char) -> Class;
        fn sel_registerName(name: *const c_char) -> Sel;
        fn objc_allocateClassPair(
            superclass: Class,
            name: *const c_char,
            extra_bytes: usize,
        ) -> Class;
        fn objc_registerClassPair(cls: Class);
        fn class_addMethod(cls: Class, name: Sel, imp: Imp, types: *const c_char) -> Bool;
        fn class_addIvar(
            cls: Class,
            name: *const c_char,
            size: usize,
            alignment: u8,
            types: *const c_char,
        ) -> Bool;
        fn class_getInstanceVariable(cls: Class, name: *const c_char) -> Ivar;
        fn ivar_getOffset(ivar: Ivar) -> isize;
        fn object_getClass(obj: Id) -> Class;
        fn objc_msgSend();
        #[cfg(target_arch = "x86_64")]
        fn objc_msgSend_stret();
    }

    #[link(name = "AppKit", kind = "framework")]
    unsafe extern "C" {
        fn NSAccessibilityPostNotification(element: Id, notification: Id);
        fn NSAccessibilityPostNotificationWithUserInfo(
            element: Id,
            notification: Id,
            user_info: Id,
        );
    }

    const TOKEN_IVAR: &CStr = c"_ceriAxToken";

    struct ElementEntry {
        bridge: Weak<MacAccessibilityBridge>,
        raw_id: u64,
    }

    struct Registry {
        entries: HashMap<u64, ElementEntry>,
        // keyed by (bridge pointer address, raw_id) to reuse live element tokens for notifications
        by_node: HashMap<(usize, u64), (u64, usize)>,
        // the view each page is drawn in, which is where appkit looks for its elements
        by_view: HashMap<usize, Weak<MacAccessibilityBridge>>,
    }

    static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);
    static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();
    static ELEMENT_CLASS: OnceLock<usize> = OnceLock::new();

    fn registry() -> &'static Mutex<Registry> {
        REGISTRY.get_or_init(|| {
            Mutex::new(Registry {
                entries: HashMap::new(),
                by_node: HashMap::new(),
                by_view: HashMap::new(),
            })
        })
    }

    fn sel(name: &CStr) -> Sel {
        // safety: name is a valid nul-terminated c string
        unsafe { sel_registerName(name.as_ptr()) }
    }

    fn cls(name: &CStr) -> Class {
        // safety: name is a valid nul-terminated c string
        unsafe { objc_getClass(name.as_ptr()) }
    }

    // safety: caller guarantees receiver and selector accept zero arguments and return an object id
    unsafe fn msg_id(obj: Id, selector: Sel) -> Id {
        let f: unsafe extern "C" fn(Id, Sel) -> Id =
            unsafe { std::mem::transmute(objc_msgSend as *const ()) };
        unsafe { f(obj, selector) }
    }

    // safety: caller guarantees receiver and selector accept one c string and return an object id
    unsafe fn msg_id_cstr(obj: Id, selector: Sel, arg: *const c_char) -> Id {
        let f: unsafe extern "C" fn(Id, Sel, *const c_char) -> Id =
            unsafe { std::mem::transmute(objc_msgSend as *const ()) };
        unsafe { f(obj, selector, arg) }
    }

    // safety: caller guarantees receiver and selector accept one i64 and return an object id
    unsafe fn msg_id_i64(obj: Id, selector: Sel, arg: i64) -> Id {
        let f: unsafe extern "C" fn(Id, Sel, i64) -> Id =
            unsafe { std::mem::transmute(objc_msgSend as *const ()) };
        unsafe { f(obj, selector, arg) }
    }

    // safety: caller guarantees receiver and selector return a 32-byte nsrect
    unsafe fn msg_rect(obj: Id, selector: Sel) -> NSRect {
        #[cfg(target_arch = "x86_64")]
        {
            let mut out = NSRect::default();
            let f: unsafe extern "C" fn(*mut NSRect, Id, Sel) =
                unsafe { std::mem::transmute(objc_msgSend_stret as *const ()) };
            unsafe { f(&mut out, obj, selector) };
            out
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            let f: unsafe extern "C" fn(Id, Sel) -> NSRect =
                unsafe { std::mem::transmute(objc_msgSend as *const ()) };
            unsafe { f(obj, selector) }
        }
    }

    // safety: caller guarantees receiver is an nsstring
    unsafe fn ns_string_to_rust(ns: Id) -> Option<String> {
        if ns.is_null() {
            return None;
        }
        let f: unsafe extern "C" fn(Id, Sel) -> *const c_char =
            unsafe { std::mem::transmute(objc_msgSend as *const ()) };
        let ptr = unsafe { f(ns, sel(c"UTF8String")) };
        if ptr.is_null() {
            return None;
        }
        Some(
            unsafe { CStr::from_ptr(ptr) }
                .to_string_lossy()
                .into_owned(),
        )
    }

    fn ns_string(text: &str) -> Id {
        let Ok(cstr) = CString::new(text) else {
            return std::ptr::null_mut();
        };
        let ns_cls = cls(c"NSString");
        if ns_cls.is_null() {
            return std::ptr::null_mut();
        }
        // safety: stringwithutf8string returns an autoreleased nsstring
        unsafe { msg_id_cstr(ns_cls, sel(c"stringWithUTF8String:"), cstr.as_ptr()) }
    }

    fn ns_number_i64(value: i64) -> Id {
        let num_cls = cls(c"NSNumber");
        if num_cls.is_null() {
            return std::ptr::null_mut();
        }
        // safety: numberwithlonglong returns an autoreleased nsnumber
        unsafe { msg_id_i64(num_cls, sel(c"numberWithLongLong:"), value) }
    }

    fn ns_array(items: &[Id]) -> Id {
        let arr_cls = cls(c"NSMutableArray");
        if arr_cls.is_null() {
            return std::ptr::null_mut();
        }
        // safety: creates an autoreleased mutable array and appends non-null elements
        unsafe {
            let array = msg_id(arr_cls, sel(c"array"));
            if array.is_null() {
                return array;
            }
            let add_sel = sel(c"addObject:");
            let add: unsafe extern "C" fn(Id, Sel, Id) =
                std::mem::transmute(objc_msgSend as *const ());
            for &item in items {
                if !item.is_null() {
                    add(array, add_sel, item);
                }
            }
            array
        }
    }

    fn ns_announcement_user_info(text: &str, priority: i64) -> Id {
        let dict_cls = cls(c"NSMutableDictionary");
        if dict_cls.is_null() {
            return std::ptr::null_mut();
        }
        let msg = ns_string(text);
        let msg_key = ns_string(AX_ANNOUNCEMENT_KEY);
        let prio = ns_number_i64(priority);
        let prio_key = ns_string(AX_PRIORITY_KEY);
        if msg.is_null() || msg_key.is_null() || prio.is_null() || prio_key.is_null() {
            return std::ptr::null_mut();
        }
        // safety: populates an autoreleased mutable dictionary with valid objc keys and values
        unsafe {
            let dict = msg_id(dict_cls, sel(c"dictionary"));
            if dict.is_null() {
                return dict;
            }
            let set_sel = sel(c"setObject:forKey:");
            let set: unsafe extern "C" fn(Id, Sel, Id, Id) =
                std::mem::transmute(objc_msgSend as *const ());
            set(dict, set_sel, msg, msg_key);
            set(dict, set_sel, prio, prio_key);
            dict
        }
    }

    fn primary_screen_height() -> f64 {
        let screen_cls = cls(c"NSScreen");
        if screen_cls.is_null() {
            return 900.0;
        }
        // safety: queries primary screen height via arch-specific objc message send
        unsafe {
            let screens = msg_id(screen_cls, sel(c"screens"));
            if screens.is_null() {
                return 900.0;
            }
            let first = msg_id(screens, sel(c"firstObject"));
            if first.is_null() {
                return 900.0;
            }
            let frame = msg_rect(first, sel(c"frame"));
            if frame.size.height.is_finite() && frame.size.height > 0.0 {
                frame.size.height
            } else {
                900.0
            }
        }
    }

    fn read_token(obj: Id) -> u64 {
        if obj.is_null() {
            return 0;
        }
        // safety: token ivar is registered as u64 on the dynamic accessibility element class
        unsafe {
            let ivar = class_getInstanceVariable(object_getClass(obj), TOKEN_IVAR.as_ptr());
            if ivar.is_null() {
                return 0;
            }
            let offset = ivar_getOffset(ivar);
            let slot = (obj as *const u8).offset(offset) as *const u64;
            slot.read()
        }
    }

    fn write_token(obj: Id, token: u64) {
        if obj.is_null() {
            return;
        }
        // safety: token ivar is registered as u64 on the dynamic accessibility element class
        unsafe {
            let ivar = class_getInstanceVariable(object_getClass(obj), TOKEN_IVAR.as_ptr());
            if ivar.is_null() {
                return;
            }
            let offset = ivar_getOffset(ivar);
            let slot = (obj as *mut u8).offset(offset) as *mut u64;
            slot.write(token);
        }
    }

    fn lookup_entry(obj: Id) -> Option<(Arc<MacAccessibilityBridge>, u64)> {
        let token = read_token(obj);
        if token == 0 {
            return None;
        }
        let guard = registry().lock().unwrap_or_else(PoisonError::into_inner);
        let entry = guard.entries.get(&token)?;
        let bridge = entry.bridge.upgrade()?;
        Some((bridge, entry.raw_id))
    }

    // safety: caller holds a live objc object reference (typically under registry lock)
    unsafe fn retain_autoreleased(obj: Id) -> Id {
        if obj.is_null() {
            return obj;
        }
        unsafe {
            let retained = msg_id(obj, sel(c"retain"));
            msg_id(retained, sel(c"autorelease"))
        }
    }

    fn purge_bridge_elements(bridge_addr: usize) {
        let doomed: Vec<Id> = {
            let mut guard = registry().lock().unwrap_or_else(PoisonError::into_inner);
            let keys: Vec<((usize, u64), (u64, usize))> = guard
                .by_node
                .iter()
                .filter(|((addr, _), _)| *addr == bridge_addr)
                .map(|(&k, &v)| (k, v))
                .collect();
            let mut ptrs = Vec::with_capacity(keys.len());
            for (key, (token, obj_ptr)) in keys {
                guard.by_node.remove(&key);
                guard.entries.remove(&token);
                let obj = obj_ptr as Id;
                if !obj.is_null() {
                    ptrs.push(obj);
                }
            }
            ptrs
        };
        for obj in doomed {
            // safety: releases the registry's owning reference outside the registry mutex
            unsafe {
                let _ = msg_id(obj, sel(c"release"));
            }
        }
    }

    fn existing_element_for(bridge: &Arc<MacAccessibilityBridge>, raw_id: u64) -> Id {
        let key = (Arc::as_ptr(bridge) as usize, raw_id);
        let guard = registry().lock().unwrap_or_else(PoisonError::into_inner);
        guard
            .by_node
            .get(&key)
            .map_or(std::ptr::null_mut(), |&(_, ptr)| {
                // safety: retain+autorelease under lock prevents use-after-free if close() races
                unsafe { retain_autoreleased(ptr as Id) }
            })
    }

    fn element_for(bridge: &Arc<MacAccessibilityBridge>, raw_id: u64) -> Id {
        let key = (Arc::as_ptr(bridge) as usize, raw_id);
        {
            let guard = registry().lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(&(_, ptr)) = guard.by_node.get(&key) {
                // safety: retain+autorelease under lock prevents use-after-free if close() races
                return unsafe { retain_autoreleased(ptr as Id) };
            }
        }
        let Some(element_cls) = element_class() else {
            return std::ptr::null_mut();
        };
        // safety: allocates and initializes a dynamic accessibility element with its registry token
        let obj = unsafe {
            let alloc = msg_id(element_cls, sel(c"alloc"));
            if alloc.is_null() {
                return std::ptr::null_mut();
            }
            msg_id(alloc, sel(c"init"))
        };
        if obj.is_null() {
            return obj;
        }
        let token = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
        write_token(obj, token);
        let (returned, duplicate) = {
            let mut guard = registry().lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(&(_, existing)) = guard.by_node.get(&key) {
                // safety: another thread raced to insert this node; retain existing and drop ours
                (unsafe { retain_autoreleased(existing as Id) }, Some(obj))
            } else {
                guard.entries.insert(
                    token,
                    ElementEntry {
                        bridge: Arc::downgrade(bridge),
                        raw_id,
                    },
                );
                guard.by_node.insert(key, (token, obj as usize));
                // safety: registry keeps owning +1 ref; caller gets an autoreleased ref
                (unsafe { retain_autoreleased(obj) }, None)
            }
        };
        if let Some(dup) = duplicate {
            // safety: release uninserted duplicate outside the registry mutex
            unsafe {
                let _ = msg_id(dup, sel(c"release"));
            }
        }
        returned
    }

    unsafe extern "C" fn imp_role(this: Id, _cmd: Sel) -> Id {
        let Some((bridge, raw_id)) = lookup_entry(this) else {
            return ns_string(super::AX_GROUP);
        };
        let role = bridge
            .snapshot_tree()
            .and_then(|tree| tree.element(raw_id).map(|e| e.role))
            .unwrap_or(super::AX_GROUP);
        ns_string(role)
    }

    unsafe extern "C" fn imp_subrole(this: Id, _cmd: Sel) -> Id {
        let Some((bridge, raw_id)) = lookup_entry(this) else {
            return std::ptr::null_mut();
        };
        let subrole = bridge
            .snapshot_tree()
            .and_then(|tree| tree.element(raw_id).and_then(|e| e.subrole));
        subrole.map_or(std::ptr::null_mut(), ns_string)
    }

    unsafe extern "C" fn imp_label(this: Id, _cmd: Sel) -> Id {
        let Some((bridge, raw_id)) = lookup_entry(this) else {
            return ns_string("");
        };
        let label = bridge
            .snapshot_tree()
            .and_then(|tree| tree.element(raw_id).map(|e| e.label.clone()))
            .unwrap_or_default();
        ns_string(&label)
    }

    unsafe extern "C" fn imp_title(this: Id, _cmd: Sel) -> Id {
        let Some((bridge, raw_id)) = lookup_entry(this) else {
            return ns_string("");
        };
        let title = bridge
            .snapshot_tree()
            .and_then(|tree| tree.element(raw_id).map(|e| e.title.clone()))
            .unwrap_or_default();
        ns_string(&title)
    }

    unsafe extern "C" fn imp_identifier(this: Id, _cmd: Sel) -> Id {
        let Some((bridge, raw_id)) = lookup_entry(this) else {
            return std::ptr::null_mut();
        };
        let ident = bridge
            .snapshot_tree()
            .and_then(|tree| tree.element(raw_id).and_then(|e| e.identifier.clone()));
        ident.as_deref().map_or(std::ptr::null_mut(), ns_string)
    }

    unsafe extern "C" fn imp_value(this: Id, _cmd: Sel) -> Id {
        let Some((bridge, raw_id)) = lookup_entry(this) else {
            return std::ptr::null_mut();
        };
        let value = bridge
            .snapshot_tree()
            .and_then(|tree| tree.element(raw_id).map(|e| e.value.clone()))
            .unwrap_or(AxValue::None);
        match value {
            AxValue::None => std::ptr::null_mut(),
            AxValue::String(text) => ns_string(&text),
            AxValue::Int(number) => ns_number_i64(number),
        }
    }

    unsafe extern "C" fn imp_frame(this: Id, _cmd: Sel) -> NSRect {
        let Some((bridge, raw_id)) = lookup_entry(this) else {
            return NSRect::default();
        };
        let rect = bridge
            .snapshot_tree()
            .and_then(|tree| tree.element(raw_id).map(|e| e.frame))
            .unwrap_or_default();
        NSRect {
            origin: NSPoint {
                x: rect.x,
                y: rect.y,
            },
            size: NSSize {
                width: rect.width,
                height: rect.height,
            },
        }
    }

    unsafe extern "C" fn imp_parent(this: Id, _cmd: Sel) -> Id {
        let Some((bridge, raw_id)) = lookup_entry(this) else {
            return std::ptr::null_mut();
        };
        let parent = bridge
            .snapshot_tree()
            .and_then(|tree| tree.element(raw_id).and_then(|e| e.parent_id));
        match parent {
            Some(parent) => element_for(&bridge, parent),
            None => view_of(&bridge),
        }
    }

    fn view_of(bridge: &Arc<MacAccessibilityBridge>) -> Id {
        let guard = registry().lock().unwrap_or_else(PoisonError::into_inner);
        guard
            .by_view
            .iter()
            .find(|(_, held)| std::ptr::eq(held.as_ptr(), Arc::as_ptr(bridge)))
            .map_or(std::ptr::null_mut(), |(&view, _)| {
                // safety: a view leaves the map before its window drops
                unsafe { retain_autoreleased(view as Id) }
            })
    }

    fn bridge_in(view: Id) -> Option<Arc<MacAccessibilityBridge>> {
        let guard = registry().lock().unwrap_or_else(PoisonError::into_inner);
        guard.by_view.get(&(view as usize))?.upgrade()
    }

    unsafe extern "C" fn view_is_element(_this: Id, _cmd: Sel) -> Bool {
        0
    }

    unsafe extern "C" fn view_children(this: Id, _cmd: Sel) -> Id {
        let root = bridge_in(this).and_then(|bridge| {
            let root = bridge.snapshot_tree()?.root_id?;
            Some(element_for(&bridge, root))
        });
        ns_array(root.as_slice())
    }

    unsafe extern "C" fn view_focused(this: Id, _cmd: Sel) -> Id {
        bridge_in(this)
            .and_then(|bridge| {
                let tree = bridge.snapshot_tree()?;
                let focused = tree.focused().map(|element| element.raw_id);
                Some(element_for(&bridge, focused.or(tree.root_id)?))
            })
            .unwrap_or(this)
    }

    unsafe extern "C" fn view_hit_test(this: Id, _cmd: Sel, point: NSPoint) -> Id {
        bridge_in(this)
            .and_then(|bridge| {
                let hit = bridge.hit_test(AxPoint {
                    x: point.x,
                    y: point.y,
                })?;
                Some(element_for(&bridge, hit.raw_id))
            })
            .unwrap_or(this)
    }

    // the window library's view says nothing of the page drawn in it
    fn expose_in(view: Id, bridge: &Arc<MacAccessibilityBridge>) {
        // safety: the view is live, and its class takes these methods once, over what it inherits
        unsafe {
            let class = object_getClass(view);
            for (name, method, types) in [
                (
                    c"isAccessibilityElement",
                    view_is_element as Imp,
                    c"B@:".as_ptr(),
                ),
                (
                    c"accessibilityChildren",
                    view_children as Imp,
                    c"@@:".as_ptr(),
                ),
                (
                    c"accessibilityFocusedUIElement",
                    view_focused as Imp,
                    c"@@:".as_ptr(),
                ),
                (
                    c"accessibilityHitTest:",
                    view_hit_test as Imp,
                    c"@@:{CGPoint=dd}".as_ptr(),
                ),
            ] {
                let _ = class_addMethod(class, sel(name), method, types);
            }
        }
        let mut guard = registry().lock().unwrap_or_else(PoisonError::into_inner);
        guard.by_view.insert(view as usize, Arc::downgrade(bridge));
    }

    // the page starts under the title bar, and the window's own position is that of its frame
    fn page_origin(view: Id, scale: f64) -> Option<(i32, i32)> {
        // safety: the view is live, and both conversions return a pair of doubles in registers
        let corner = unsafe {
            let window = msg!(view, c"window"; Id);
            if window.is_null() {
                return None;
            }
            let corner = msg!(
                view,
                c"convertPoint:toView:",
                Point { x: 0.0, y: 0.0 } => Point,
                std::ptr::null_mut() => Id;
                Point
            );
            msg!(window, c"convertPointToScreen:", corner => Point; Point)
        };
        Some((
            (corner.x * scale).round() as i32,
            ((primary_screen_height() - corner.y) * scale).round() as i32,
        ))
    }

    unsafe extern "C" fn imp_children(this: Id, _cmd: Sel) -> Id {
        let Some((bridge, raw_id)) = lookup_entry(this) else {
            return ns_array(&[]);
        };
        let ids = bridge
            .snapshot_tree()
            .and_then(|tree| tree.element(raw_id).map(|e| e.child_ids.clone()))
            .unwrap_or_default();
        let items: Vec<Id> = ids.into_iter().map(|id| element_for(&bridge, id)).collect();
        ns_array(&items)
    }

    unsafe extern "C" fn imp_enabled(this: Id, _cmd: Sel) -> Bool {
        let Some((bridge, raw_id)) = lookup_entry(this) else {
            return 0;
        };
        let enabled = bridge
            .snapshot_tree()
            .and_then(|tree| tree.element(raw_id).map(|e| e.enabled))
            .unwrap_or(false);
        Bool::from(enabled)
    }

    unsafe extern "C" fn imp_focused(this: Id, _cmd: Sel) -> Bool {
        let Some((bridge, raw_id)) = lookup_entry(this) else {
            return 0;
        };
        let focused = bridge
            .snapshot_tree()
            .and_then(|tree| tree.element(raw_id).map(|e| e.focused))
            .unwrap_or(false);
        Bool::from(focused)
    }

    unsafe extern "C" fn imp_set_focused(this: Id, _cmd: Sel, focused: Bool) {
        if let Some((bridge, raw_id)) = lookup_entry(this) {
            let _ = bridge.set_focused(raw_id, focused != 0);
        }
    }

    unsafe extern "C" fn imp_set_value(this: Id, _cmd: Sel, value: Id) {
        if let Some((bridge, raw_id)) = lookup_entry(this)
            && let Some(text) = unsafe { ns_string_to_rust(value) }
        {
            let _ = bridge.set_value(raw_id, text);
        }
    }

    unsafe extern "C" fn imp_action_names(this: Id, _cmd: Sel) -> Id {
        let Some((bridge, raw_id)) = lookup_entry(this) else {
            return ns_array(&[]);
        };
        let actions = bridge
            .snapshot_tree()
            .and_then(|tree| tree.element(raw_id).map(|e| e.actions.clone()))
            .unwrap_or_default();
        let items: Vec<Id> = actions
            .into_iter()
            .map(|action| ns_string(action.as_ns_name()))
            .collect();
        ns_array(&items)
    }

    unsafe extern "C" fn imp_perform_press(this: Id, _cmd: Sel) -> Bool {
        let Some((bridge, raw_id)) = lookup_entry(this) else {
            return 0;
        };
        Bool::from(bridge.perform_action(raw_id, AxAction::Press))
    }

    unsafe extern "C" fn imp_perform_confirm(this: Id, _cmd: Sel) -> Bool {
        let Some((bridge, raw_id)) = lookup_entry(this) else {
            return 0;
        };
        Bool::from(bridge.perform_action(raw_id, AxAction::Confirm))
    }

    unsafe extern "C" fn imp_hit_test(this: Id, _cmd: Sel, point: NSPoint) -> Id {
        let Some((bridge, _)) = lookup_entry(this) else {
            return this;
        };
        let Some(hit) = bridge.hit_test(AxPoint {
            x: point.x,
            y: point.y,
        }) else {
            return this;
        };
        element_for(&bridge, hit.raw_id)
    }

    fn element_class() -> Option<Class> {
        let ptr = *ELEMENT_CLASS.get_or_init(|| {
            // safety: registers the dynamic accessibility element subclass once
            unsafe {
                let super_cls = cls(c"NSAccessibilityElement");
                if super_cls.is_null() {
                    return 0;
                }
                let created = objc_allocateClassPair(super_cls, c"CeriAXElement".as_ptr(), 0);
                if created.is_null() {
                    return cls(c"CeriAXElement") as usize;
                }
                let _ = class_addIvar(
                    created,
                    TOKEN_IVAR.as_ptr(),
                    std::mem::size_of::<u64>(),
                    std::mem::align_of::<u64>().trailing_zeros() as u8,
                    c"Q".as_ptr(),
                );
                let _ = class_addMethod(
                    created,
                    sel(c"accessibilityRole"),
                    imp_role as Imp,
                    c"@@:".as_ptr(),
                );
                let _ = class_addMethod(
                    created,
                    sel(c"accessibilitySubrole"),
                    imp_subrole as Imp,
                    c"@@:".as_ptr(),
                );
                let _ = class_addMethod(
                    created,
                    sel(c"accessibilityLabel"),
                    imp_label as Imp,
                    c"@@:".as_ptr(),
                );
                let _ = class_addMethod(
                    created,
                    sel(c"accessibilityTitle"),
                    imp_title as Imp,
                    c"@@:".as_ptr(),
                );
                let _ = class_addMethod(
                    created,
                    sel(c"accessibilityIdentifier"),
                    imp_identifier as Imp,
                    c"@@:".as_ptr(),
                );
                let _ = class_addMethod(
                    created,
                    sel(c"accessibilityValue"),
                    imp_value as Imp,
                    c"@@:".as_ptr(),
                );
                let _ = class_addMethod(
                    created,
                    sel(c"accessibilityFrame"),
                    imp_frame as Imp,
                    c"{CGRect={CGPoint=dd}{CGSize=dd}}@:".as_ptr(),
                );
                let _ = class_addMethod(
                    created,
                    sel(c"accessibilityParent"),
                    imp_parent as Imp,
                    c"@@:".as_ptr(),
                );
                let _ = class_addMethod(
                    created,
                    sel(c"accessibilityChildren"),
                    imp_children as Imp,
                    c"@@:".as_ptr(),
                );
                let _ = class_addMethod(
                    created,
                    sel(c"isAccessibilityEnabled"),
                    imp_enabled as Imp,
                    c"B@:".as_ptr(),
                );
                let _ = class_addMethod(
                    created,
                    sel(c"isAccessibilityFocused"),
                    imp_focused as Imp,
                    c"B@:".as_ptr(),
                );
                let _ = class_addMethod(
                    created,
                    sel(c"setAccessibilityFocused:"),
                    imp_set_focused as Imp,
                    c"v@:B".as_ptr(),
                );
                let _ = class_addMethod(
                    created,
                    sel(c"setAccessibilityValue:"),
                    imp_set_value as Imp,
                    c"v@:@".as_ptr(),
                );
                let _ = class_addMethod(
                    created,
                    sel(c"accessibilityActionNames"),
                    imp_action_names as Imp,
                    c"@@:".as_ptr(),
                );
                let _ = class_addMethod(
                    created,
                    sel(c"accessibilityPerformPress"),
                    imp_perform_press as Imp,
                    c"B@:".as_ptr(),
                );
                let _ = class_addMethod(
                    created,
                    sel(c"accessibilityPerformConfirm"),
                    imp_perform_confirm as Imp,
                    c"B@:".as_ptr(),
                );
                let _ = class_addMethod(
                    created,
                    sel(c"accessibilityHitTest:"),
                    imp_hit_test as Imp,
                    c"@@:{CGPoint=dd}".as_ptr(),
                );
                objc_registerClassPair(created);
                created as usize
            }
        });
        (ptr != 0).then_some(ptr as Class)
    }

    struct MacOsNotifier {
        bridge: OnceLock<Weak<MacAccessibilityBridge>>,
    }

    impl AxNotifier for MacOsNotifier {
        fn notify(&self, notification: &AxNotification) {
            let Some(bridge) = self.bridge.get().and_then(Weak::upgrade) else {
                return;
            };
            let target = if notification.name == AX_UI_ELEMENT_DESTROYED {
                existing_element_for(&bridge, notification.target_id)
            } else {
                element_for(&bridge, notification.target_id)
            };
            let name = ns_string(notification.name);
            if !target.is_null() && !name.is_null() {
                if let Some(text) = &notification.announcement {
                    let user_info = ns_announcement_user_info(
                        text,
                        notification.priority.unwrap_or(AX_PRIORITY_MEDIUM),
                    );
                    if !user_info.is_null() {
                        // safety: target, name, and user_info are live autoreleased objc objects
                        unsafe {
                            NSAccessibilityPostNotificationWithUserInfo(target, name, user_info)
                        };
                    } else {
                        // safety: target is a live autoreleased element proxy and name is valid
                        unsafe { NSAccessibilityPostNotification(target, name) };
                    }
                } else {
                    // safety: target is a live autoreleased element proxy and name is a valid nsstring
                    unsafe { NSAccessibilityPostNotification(target, name) };
                }
            }
            if notification.name == AX_UI_ELEMENT_DESTROYED {
                purge_bridge_elements(Arc::as_ptr(&bridge) as usize);
            }
        }
    }

    struct OwnedMacBridge {
        bridge: Arc<MacAccessibilityBridge>,
        view: Option<usize>,
    }

    impl Drop for OwnedMacBridge {
        fn drop(&mut self) {
            self.close();
            purge_bridge_elements(Arc::as_ptr(&self.bridge) as usize);
        }
    }

    impl WindowAccessibility for OwnedMacBridge {
        fn rebind(&self, shared: Arc<SharedAccessibility>) {
            self.bridge.rebind(shared);
        }

        fn sync_focus(&self) {
            self.bridge.sync_focus();
        }

        fn update_bounds(&self, position: (i32, i32), size: (u32, u32), scale: f64) {
            let position = self
                .view
                .and_then(|view| page_origin(view as Id, scale))
                .unwrap_or(position);
            self.bridge.update_bounds(position, size, scale);
        }

        fn update_title(&self, title: &str) {
            self.bridge.update_title(title);
        }

        fn close(&self) {
            self.bridge.close();
            if let Some(view) = self.view {
                let mut guard = registry().lock().unwrap_or_else(PoisonError::into_inner);
                guard.by_view.remove(&view);
            }
        }
    }

    pub(super) fn attach_window(
        label: &str,
        title: &str,
        handle: Option<NativeHandle>,
        shared: Arc<SharedAccessibility>,
    ) -> Box<dyn WindowAccessibility> {
        let notifier = Arc::new(MacOsNotifier {
            bridge: OnceLock::new(),
        });
        let bridge = Arc::new(MacAccessibilityBridge::with_notifier(
            label,
            title,
            shared,
            primary_screen_height(),
            notifier.clone(),
        ));
        let _ = notifier.bridge.set(Arc::downgrade(&bridge));
        let view = match handle {
            Some(NativeHandle::AppKit { view }) => Some(view),
            _ => None,
        };
        if let Some(view) = view {
            expose_in(view as Id, &bridge);
        }
        Box::new(OwnedMacBridge { bridge, view })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ceri_engine::{APP_ORIGIN, Browser, EngineWorker, EngineWorkerEvent, ResourceBundle, Size};

    struct RecordingNotifier {
        events: Mutex<Vec<AxNotification>>,
    }

    impl RecordingNotifier {
        fn new() -> Self {
            Self {
                events: Mutex::new(Vec::new()),
            }
        }

        fn take(&self) -> Vec<AxNotification> {
            std::mem::take(&mut *self.events.lock().unwrap_or_else(PoisonError::into_inner))
        }
    }

    impl AxNotifier for RecordingNotifier {
        fn notify(&self, notification: &AxNotification) {
            self.events
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(notification.clone());
        }
    }

    fn spawn_worker(html: &str) -> EngineWorker {
        let body = format!("<style>body {{ margin: 0 }}</style>{html}");
        let mut worker = EngineWorker::spawn(
            Size {
                width: 400.0,
                height: 300.0,
            },
            move || {
                let mut resources = ResourceBundle::default();
                resources
                    .insert("/index.html", "text/html; charset=utf-8", body.into_bytes())
                    .expect("page should load");
                Ok(Browser::new(resources))
            },
        )
        .expect("worker should start");
        worker
            .navigate(format!("{APP_ORIGIN}/"))
            .expect("navigate should queue");
        loop {
            if matches!(worker.wait(), Ok(EngineWorkerEvent::Navigated { .. })) {
                break;
            }
        }
        worker.render().expect("initial render");
        loop {
            if matches!(worker.wait(), Ok(EngineWorkerEvent::Frame { .. })) {
                break;
            }
        }
        worker
    }

    #[test]
    fn maps_roles_subroles_and_actions_to_appkit_constants() {
        assert_eq!(
            map_role("document", true, false),
            RoleMapping {
                role: AX_WEB_AREA,
                subrole: None,
            }
        );
        assert_eq!(
            map_role("textbox", false, true),
            RoleMapping {
                role: AX_TEXT_FIELD,
                subrole: Some(AX_SECURE_TEXT_FIELD),
            }
        );
        assert_eq!(
            map_role("searchbox", false, false),
            RoleMapping {
                role: AX_TEXT_FIELD,
                subrole: Some(AX_SEARCH_FIELD),
            }
        );
        assert_eq!(
            map_role("switch", false, false),
            RoleMapping {
                role: AX_CHECK_BOX,
                subrole: Some(AX_SWITCH),
            }
        );
        assert_eq!(
            map_role("navigation", false, false),
            RoleMapping {
                role: AX_GROUP,
                subrole: Some(AX_LANDMARK_NAVIGATION),
            }
        );
        assert_eq!(
            map_role("dialog", false, false),
            RoleMapping {
                role: AX_GROUP,
                subrole: Some(AX_APPLICATION_DIALOG),
            }
        );
        assert_eq!(
            AxAction::from_ns_name(AX_PRESS_ACTION),
            Some(AxAction::Press)
        );
        assert_eq!(AxAction::Press.as_ns_name(), AX_PRESS_ACTION);
        assert_eq!(AxAction::from_ns_name("AXUnknown"), None);
    }

    #[test]
    fn appkit_coordinate_conversion_round_trips_top_left_and_bottom_left() {
        let metrics = ScreenMetrics {
            window_origin_x: 200.0,
            window_origin_y: 100.0,
            window_width: 800.0,
            window_height: 600.0,
            scale: 2.0,
            primary_screen_height: 1000.0,
        };
        // window origin in points is (100, 50); css rect [10, 20, 120, 40] has bottom at y=110
        // from top, so appkit bottom-left y = 1000 - 110 = 890
        let rect = viewport_to_appkit_rect([10.0, 20.0, 120.0, 40.0], metrics);
        assert_eq!(
            rect,
            AxRect {
                x: 110.0,
                y: 890.0,
                width: 120.0,
                height: 40.0,
            }
        );
        let center = AxPoint {
            x: rect.x + rect.width * 0.5,
            y: rect.y + rect.height * 0.5,
        };
        assert!(rect.contains(center));
        let (vx, vy) = appkit_point_to_viewport(center, metrics);
        assert!((vx - 70.0).abs() < 1e-3);
        assert!((vy - 40.0).abs() < 1e-3);
    }

    #[test]
    fn bridge_projects_tree_dispatches_actions_and_emits_notification_diffs() {
        let worker = spawn_worker(
            r#"<title>Mac Bridge</title>
            <h1 id="hdr">Settings</h1>
            <button id="save" style="display:block;width:120px;height:36px">Save</button>
            <input id="agree" type="checkbox" aria-label="Agree">
            <input id="name" type="text" value="init" aria-label="Name">
            <input id="secret" type="password" value="pw" aria-label="Secret">
            <script>
                document.getElementById("save").addEventListener("click", () => {
                    document.title = "Saved";
                    document.getElementById("hdr").textContent = "Saved!";
                });
            </script>"#,
        );
        let notifier = Arc::new(RecordingNotifier::new());
        let bridge = MacAccessibilityBridge::with_notifier(
            "main",
            "Fallback",
            worker.accessibility(),
            1000.0,
            notifier.clone(),
        );
        bridge.update_bounds((100, 80), (400, 300), 1.0);
        let initial = notifier.take();
        assert!(
            initial.iter().any(|n| n.name == AX_LAYOUT_CHANGED),
            "initial sync emits AXLayoutChanged: {initial:?}"
        );

        let tree = bridge.snapshot_tree().expect("snapshot tree should exist");
        let root = tree.root().expect("root element");
        assert_eq!(root.role, AX_WEB_AREA);
        assert_eq!(root.label, "Mac Bridge");

        let find_by_id = |id: &str| {
            tree.elements
                .values()
                .find(|elem| elem.identifier.as_deref() == Some(id))
                .unwrap_or_else(|| panic!("missing element #{id}"))
        };
        let heading = find_by_id("hdr");
        assert_eq!(heading.role, AX_HEADING);
        assert_eq!(heading.value, AxValue::Int(1));

        let button = find_by_id("save");
        assert_eq!(button.role, AX_BUTTON);
        assert_eq!(button.title, "Save");
        assert_eq!(button.actions, vec![AxAction::Press]);

        let checkbox = find_by_id("agree");
        assert_eq!(checkbox.role, AX_CHECK_BOX);
        assert_eq!(checkbox.value, AxValue::Int(0));

        let field = find_by_id("name");
        assert_eq!(field.role, AX_TEXT_FIELD);
        assert_eq!(field.subrole, None);
        assert_eq!(field.value, AxValue::String("init".to_string()));
        assert!(field.editable);

        let secret = find_by_id("secret");
        assert_eq!(secret.role, AX_TEXT_FIELD);
        assert_eq!(secret.subrole, Some(AX_SECURE_TEXT_FIELD));

        // hit-test button center in appkit bottom-left coordinates
        let hit = bridge
            .hit_test(AxPoint {
                x: button.frame.x + button.frame.width * 0.5,
                y: button.frame.y + button.frame.height * 0.5,
            })
            .expect("button should hit-test");
        assert_eq!(hit.raw_id, button.raw_id);

        // identical sync produces zero spurious notifications
        assert!(bridge.sync_and_notify().is_empty());

        // toggle checkbox, edit text field, and focus field via bridge actions
        assert!(bridge.perform_action(checkbox.raw_id, AxAction::Press));
        assert!(bridge.set_value(field.raw_id, "updated".to_string()));
        assert!(bridge.set_focused(field.raw_id, true));

        let field_events = bridge.sync_and_notify();
        assert!(
            field_events
                .iter()
                .any(|e| e.name == AX_VALUE_CHANGED && e.target_id == checkbox.raw_id),
            "expected checkbox AXValueChanged: {field_events:?}"
        );
        assert!(
            field_events
                .iter()
                .any(|e| e.name == AX_VALUE_CHANGED && e.target_id == field.raw_id),
            "expected field AXValueChanged: {field_events:?}"
        );
        assert!(
            field_events
                .iter()
                .any(|e| e.name == AX_FOCUSED_UI_ELEMENT_CHANGED && e.target_id == field.raw_id),
            "expected field AXFocusedUIElementChanged: {field_events:?}"
        );

        // pressing button shifts focus to button and updates document title
        assert!(bridge.perform_action(button.raw_id, AxAction::Press));
        let button_events = bridge.sync_and_notify();
        assert!(
            button_events
                .iter()
                .any(|e| e.name == AX_TITLE_CHANGED && e.target_id == root.raw_id),
            "expected AXTitleChanged: {button_events:?}"
        );
        assert!(
            button_events
                .iter()
                .any(|e| e.name == AX_FOCUSED_UI_ELEMENT_CHANGED && e.target_id == button.raw_id),
            "expected button AXFocusedUIElementChanged: {button_events:?}"
        );

        let updated = bridge.snapshot_tree().expect("updated tree");
        assert_eq!(
            updated.element(checkbox.raw_id).unwrap().value,
            AxValue::Int(1)
        );
        assert_eq!(
            updated.element(field.raw_id).unwrap().value,
            AxValue::String("updated".to_string())
        );

        let _ = notifier.take();
        bridge.close();
        assert!(bridge.is_closed());
        let closed_events = notifier.take();
        assert_eq!(
            closed_events,
            vec![AxNotification::simple(AX_UI_ELEMENT_DESTROYED, root.raw_id)]
        );
        assert!(bridge.snapshot_tree().is_none());
        worker.shutdown();
    }

    #[test]
    fn bridge_projects_live_regions_and_emits_announcement_diffs() {
        let worker = spawn_worker(
            r#"<title>Live Mac</title>
            <div id="status" role="status">Idle</div>
            <div id="alert" role="alert"></div>
            <button id="go" style="display:block;width:120px;height:36px">Announce</button>
            <script>
                document.getElementById("go").addEventListener("click", () => {
                    document.getElementById("status").textContent = "Backup complete";
                    document.getElementById("alert").textContent = "Battery critical";
                });
            </script>"#,
        );
        let notifier = Arc::new(RecordingNotifier::new());
        let bridge = MacAccessibilityBridge::with_notifier(
            "main",
            "Live Mac",
            worker.accessibility(),
            1000.0,
            notifier.clone(),
        );
        bridge.update_bounds((0, 0), (400, 300), 1.0);
        let _ = notifier.take();

        let tree0 = bridge.snapshot_tree().expect("initial tree");
        let root_id = tree0.root().expect("root").raw_id;
        let find_id = |id: &str| {
            tree0
                .elements
                .values()
                .find(|elem| elem.identifier.as_deref() == Some(id))
                .unwrap_or_else(|| panic!("missing #{id}"))
        };
        let status = find_id("status");
        assert_eq!(status.live, LivePoliteness::Polite);
        assert!(status.live_atomic);
        assert!(status.live_root);
        assert_eq!(status.live_text, "Idle");

        let alert = find_id("alert");
        assert_eq!(alert.live, LivePoliteness::Assertive);
        assert_eq!(alert.subrole, Some(AX_APPLICATION_ALERT));
        assert!(alert.live_root);

        let go_id = find_id("go").raw_id;
        let status_id = status.raw_id;
        let alert_id = alert.raw_id;

        // pressing the button mutates both live regions; assertive must precede polite
        assert!(bridge.perform_action(go_id, AxAction::Press));
        let events = bridge.sync_and_notify();
        let announcements: Vec<_> = events
            .iter()
            .filter(|e| e.name == AX_ANNOUNCEMENT_REQUESTED)
            .collect();
        assert_eq!(
            announcements,
            vec![
                &AxNotification::announcement(
                    root_id,
                    "Battery critical".to_string(),
                    LivePoliteness::Assertive
                ),
                &AxNotification::announcement(
                    root_id,
                    "Backup complete".to_string(),
                    LivePoliteness::Polite
                ),
            ]
        );
        assert!(
            events
                .iter()
                .any(|e| e.name == AX_LIVE_REGION_CHANGED && e.target_id == alert_id)
        );
        assert!(
            events
                .iter()
                .any(|e| e.name == AX_LIVE_REGION_CHANGED && e.target_id == status_id)
        );
        // repeated sync without mutations emits zero announcements
        assert!(bridge.sync_and_notify().is_empty());
        worker.shutdown();
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn mutate_ax_fuzz_snapshot(base: &AccessibilitySnapshot, seed: u64) -> AccessibilitySnapshot {
        let mut s = seed ^ 0xA5A5_5A5A_1234_5678;
        let mut next_u64 = || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        let mut snap = base.clone();
        if seed.is_multiple_of(50) {
            snap.nodes.clear();
            snap.focused = Some(1);
            return snap;
        }
        if (seed % 80) == 1 {
            // deep chain > 2000 nodes verifies iterative hit_test without stack overflow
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
                node.bounds = Some([0.0, 0.0, 200.0, 200.0]);
                node.visible = true;
                snap.nodes.push(node);
            }
        }
        let n = snap.nodes.len();
        if (seed % 29) == 2 && n >= 2 {
            let dup = snap.nodes[0].node;
            let slot = (next_u64() as usize) % n;
            snap.nodes[slot].node = dup;
        }
        let ops = 1 + ((next_u64() as usize) % 6);
        for _ in 0..ops {
            let idx = (next_u64() as usize) % n;
            let target = match next_u64() % 6 {
                0 => Some(n + ((next_u64() as usize) % 5)),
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
                    0 => Some([f32::NAN, 1.0, 10.0, 10.0]),
                    1 => Some([5.0, 5.0, f32::INFINITY, 20.0]),
                    _ => Some([2.0, 2.0, 80.0, 40.0]),
                };
                snap.nodes[idx].visible = (next_u64() & 2) != 0;
                snap.nodes[idx].value = Some(format!("v{}", next_u64() % 31));
            }
        }
        snap
    }

    #[test]
    fn fuzz_500_nsaccessibility_tree_diff_and_hit_test_never_panic() {
        let worker = spawn_worker(
            r#"<title>AX Fuzz</title>
            <div id="live" role="status">Idle</div>
            <button id="b1">One</button>
            <input id="t1" type="text" value="init">
            <input id="c1" type="checkbox" checked>"#,
        );
        let base = worker
            .accessibility()
            .activate_and_fetch()
            .expect("base snapshot");
        worker.shutdown();

        let metrics = ScreenMetrics {
            window_width: 640.0,
            window_height: 480.0,
            scale: 2.0,
            ..ScreenMetrics::default()
        };
        let mut prev_tree = AxTree::from_snapshot(&base, metrics, "AX Fuzz");
        for case in 0..500u64 {
            let snap = mutate_ax_fuzz_snapshot(&base, case);
            let _ = ceri_engine::diff_accessibility_snapshots(None, &snap);
            let mut tree = AxTree::from_snapshot(&snap, metrics, "AX Fuzz");
            // also inject dangling root/focused/child raw ids directly on tree
            if case.is_multiple_of(17)
                && let Some(first_id) = tree.order.first().copied()
            {
                if let Some(root) = tree.elements.get_mut(&first_id) {
                    root.child_ids.push(0xDEAD_BEEF_CAFE_0000);
                    root.child_ids.push(first_id);
                }
                tree.focused_id = Some(0xDEAD_BEEF_CAFE_1111);
            }
            let _ = diff_trees(None, &tree);
            let _ = diff_trees(Some(&prev_tree), &tree);
            let _ = tree.hit_test(AxPoint { x: 20.0, y: 20.0 });
            let _ = tree.hit_test(AxPoint {
                x: f64::NAN,
                y: 20.0,
            });
            let _ = tree.focused();
            if let Some(root) = tree.root() {
                let _ = tree.children_of(root.raw_id);
            }
            prev_tree = tree;
            if let Some(first) = snap.nodes.first() {
                let _ = first.node.raw();
            }
        }
    }
}
