// semantic accessibility snapshot and host action dispatch shared by platform bridges

use super::{EngineHost, EngineWorkerCommand, InputEvent, KeyModifiers, PointerButton};
use crate::AccessibilityNode;
use crate::dom::{Document, NodeId};
use crate::hashing::{HashMap, HashSet};
use crate::layout::{
    Around, ControlPaint, LayoutBox, Rect, Size, visual_offset_for, visual_rect_for,
};
use crate::navigation::NavigationError;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Toggle {
    Off,
    On,
    Indeterminate,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LivePoliteness {
    #[default]
    Off,
    Polite,
    Assertive,
}

impl LivePoliteness {
    pub fn as_aria_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Polite => "polite",
            Self::Assertive => "assertive",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveAnnouncement {
    pub raw_id: u64,
    pub politeness: LivePoliteness,
    pub text: String,
    pub role: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AccessibilityDiff {
    pub focus_changed: Option<u64>,
    pub title_changed: bool,
    pub structure_changed: bool,
    pub name_changed: Vec<u64>,
    pub value_changed: Vec<u64>,
    pub toggle_changed: Vec<u64>,
    pub live_announcements: Vec<LiveAnnouncement>,
}

impl AccessibilityDiff {
    pub fn is_empty(&self) -> bool {
        self.focus_changed.is_none()
            && !self.title_changed
            && !self.structure_changed
            && self.name_changed.is_empty()
            && self.value_changed.is_empty()
            && self.toggle_changed.is_empty()
            && self.live_announcements.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct A11yNode {
    pub node: NodeId,
    pub parent: Option<usize>,
    pub first_child: Option<usize>,
    pub last_child: Option<usize>,
    pub prev_sibling: Option<usize>,
    pub next_sibling: Option<usize>,
    pub role: String,
    pub name: String,
    pub value: Option<String>,
    pub automation_id: Option<String>,
    pub disabled: bool,
    pub focusable: bool,
    pub focused: bool,
    pub read_only: bool,
    pub password: bool,
    pub toggle: Option<Toggle>,
    pub heading_level: Option<u8>,
    pub live: LivePoliteness,
    pub live_atomic: bool,
    // css pixels relative to the viewport top-left corner: [x, y, width, height]
    pub bounds: Option<[f32; 4]>,
    pub visible: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AccessibilitySnapshot {
    pub title: String,
    pub viewport: Size,
    pub scale: f32,
    pub focused: Option<usize>,
    pub nodes: Vec<A11yNode>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AccessibilityAction {
    Focus(u64),
    Invoke(u64),
    Toggle(u64),
    SetValue(u64, String),
}

// shared between the engine worker thread and platform accessibility bridges; inactive by default
// so windows that never receive an assistive-technology query pay zero per-frame snapshot cost
pub struct SharedAccessibility {
    active: AtomicBool,
    snapshot: Mutex<Option<Arc<AccessibilitySnapshot>>>,
    commands: Mutex<SyncSender<EngineWorkerCommand>>,
}

impl SharedAccessibility {
    pub(crate) fn new(commands: SyncSender<EngineWorkerCommand>) -> Self {
        Self {
            active: AtomicBool::new(false),
            snapshot: Mutex::new(None),
            commands: Mutex::new(commands),
        }
    }

    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    pub fn publish(&self, snapshot: Option<Arc<AccessibilitySnapshot>>) {
        *self.snapshot.lock().unwrap_or_else(PoisonError::into_inner) = snapshot;
    }

    pub fn current(&self) -> Option<Arc<AccessibilitySnapshot>> {
        self.snapshot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn activate_and_fetch(&self) -> Option<Arc<AccessibilitySnapshot>> {
        let was_active = self.active.swap(true, Ordering::AcqRel);
        if was_active && let Some(cached) = self.current() {
            return Some(cached);
        }
        self.fetch_fresh()
    }

    pub fn refresh(&self) -> Option<Arc<AccessibilitySnapshot>> {
        self.active.store(true, Ordering::Release);
        self.fetch_fresh()
    }

    fn fetch_fresh(&self) -> Option<Arc<AccessibilitySnapshot>> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        let sent = self
            .commands
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .try_send(EngineWorkerCommand::AccessibilitySnapshot { reply: reply_tx })
            .is_ok();
        // tolerate heavy cpu contention before falling back to a stale snapshot
        if sent && let Ok(snapshot) = reply_rx.recv_timeout(Duration::from_millis(1500)) {
            self.publish(snapshot.clone());
            return snapshot;
        }
        self.current()
    }

    pub fn send_action(&self, action: AccessibilityAction) -> bool {
        self.commands
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .try_send(EngineWorkerCommand::AccessibilityAction(action))
            .is_ok()
    }
}

struct LayoutMeta {
    rect: Rect,
    focused: bool,
    control_value: Option<String>,
    toggle: Option<Toggle>,
    range_fraction: Option<f32>,
}

fn find_range_track(
    layout: &LayoutBox,
    target: NodeId,
    ancestor_offset: Around,
) -> Option<(f32, f32, f32, f32)> {
    let rect = visual_rect_for(layout, ancestor_offset);
    if layout.node == target
        && let Some(ControlPaint::Range {
            fraction,
            disabled: false,
            travel: (start, length),
            thumb,
            ..
        }) = layout.control
    {
        let track_start = rect.x + start + thumb / 2.0;
        let center_y = rect.y + rect.height / 2.0;
        return Some((track_start, length, fraction, center_y));
    }
    let inside = layout.inside(visual_offset_for(layout, ancestor_offset));
    layout
        .children
        .iter()
        .find_map(|child| find_range_track(child, target, inside))
}

fn union_rect(a: Rect, b: Rect) -> Rect {
    let x = a.x.min(b.x);
    let y = a.y.min(b.y);
    let right = a.right().max(b.right());
    let bottom = a.bottom().max(b.bottom());
    Rect {
        x,
        y,
        width: (right - x).max(0.0),
        height: (bottom - y).max(0.0),
    }
}

fn collect_layout(
    layout: &LayoutBox,
    ancestor_offset: Around,
    out: &mut HashMap<NodeId, LayoutMeta>,
) {
    let rect = visual_rect_for(layout, ancestor_offset);
    let inside = layout.inside(visual_offset_for(layout, ancestor_offset));
    let toggle = match layout.control {
        Some(ControlPaint::Checkbox {
            checked,
            indeterminate,
            ..
        }) => Some(if indeterminate {
            Toggle::Indeterminate
        } else if checked {
            Toggle::On
        } else {
            Toggle::Off
        }),
        Some(ControlPaint::Radio { checked, .. }) => {
            Some(if checked { Toggle::On } else { Toggle::Off })
        }
        _ => None,
    };
    let range_fraction = match layout.control {
        Some(
            ControlPaint::Range { fraction, .. }
            | ControlPaint::Meter { fraction, .. }
            | ControlPaint::Progress {
                fraction: Some(fraction),
                ..
            },
        ) => Some(fraction),
        _ => None,
    };
    out.entry(layout.node)
        .and_modify(|entry| {
            entry.rect = union_rect(entry.rect, rect);
            entry.focused |= layout.control_focused;
            if entry.control_value.is_none() {
                entry.control_value = layout.control_value.clone().map(String::from);
            }
            if entry.toggle.is_none() {
                entry.toggle = toggle;
            }
            if entry.range_fraction.is_none() {
                entry.range_fraction = range_fraction;
            }
        })
        .or_insert_with(|| LayoutMeta {
            rect,
            focused: layout.control_focused,
            control_value: layout.control_value.clone().map(String::from),
            toggle,
            range_fraction,
        });
    for child in &layout.children {
        collect_layout(child, inside, out);
    }
}

fn parse_toggle_attr(value: &str) -> Option<Toggle> {
    if value.eq_ignore_ascii_case("true") {
        Some(Toggle::On)
    } else if value.eq_ignore_ascii_case("false") {
        Some(Toggle::Off)
    } else if value.eq_ignore_ascii_case("mixed") {
        Some(Toggle::Indeterminate)
    } else {
        None
    }
}

fn parse_live_attr(value: &str) -> Option<LivePoliteness> {
    let trimmed = value.trim();
    if trimmed.eq_ignore_ascii_case("assertive") {
        Some(LivePoliteness::Assertive)
    } else if trimmed.eq_ignore_ascii_case("polite") {
        Some(LivePoliteness::Polite)
    } else if trimmed.eq_ignore_ascii_case("off") {
        Some(LivePoliteness::Off)
    } else {
        None
    }
}

fn resolve_live_region(
    element: Option<&crate::dom::Element>,
    role: &str,
    inherited: (LivePoliteness, bool),
) -> (LivePoliteness, bool) {
    let explicit_live = element
        .and_then(|el| el.attr("aria-live"))
        .and_then(parse_live_attr);
    let implicit = match role {
        "alert" => Some((LivePoliteness::Assertive, true)),
        "status" => Some((LivePoliteness::Polite, true)),
        "log" => Some((LivePoliteness::Polite, false)),
        _ if element.is_some_and(|el| el.name == "output") => Some((LivePoliteness::Polite, true)),
        _ => None,
    };
    let explicit_atomic = element
        .and_then(|el| el.attr("aria-atomic"))
        .and_then(|val| {
            let trimmed = val.trim();
            if trimmed.eq_ignore_ascii_case("true") {
                Some(true)
            } else if trimmed.eq_ignore_ascii_case("false") {
                Some(false)
            } else {
                None
            }
        });
    match explicit_live {
        Some(LivePoliteness::Off) => (LivePoliteness::Off, false),
        Some(live) => {
            let default_atomic = implicit.is_some_and(|(_, atomic)| atomic);
            (live, explicit_atomic.unwrap_or(default_atomic))
        }
        None => match implicit {
            Some((live, default_atomic)) => (live, explicit_atomic.unwrap_or(default_atomic)),
            None => {
                if inherited.0 == LivePoliteness::Off {
                    (LivePoliteness::Off, false)
                } else {
                    (inherited.0, explicit_atomic.unwrap_or(inherited.1))
                }
            }
        },
    }
}

fn heading_level(document: &Document, node: NodeId, role: &str) -> Option<u8> {
    if role != "heading" {
        return None;
    }
    let element = document.element(node)?;
    if let Some(level) = element
        .attr("aria-level")
        .and_then(|value| value.trim().parse::<u8>().ok())
        .filter(|level| (1..=6).contains(level))
    {
        return Some(level);
    }
    match element.name.as_str() {
        "h1" => Some(1),
        "h2" => Some(2),
        "h3" => Some(3),
        "h4" => Some(4),
        "h5" => Some(5),
        "h6" => Some(6),
        _ => Some(2),
    }
}

fn rect_visible_in_viewport(rect: [f32; 4], viewport: Size) -> bool {
    let [x, y, width, height] = rect;
    width > 0.0
        && height > 0.0
        && x + width > 0.0
        && y + height > 0.0
        && x < viewport.width
        && y < viewport.height
}

impl AccessibilitySnapshot {
    pub(crate) fn from_host(host: &EngineHost) -> Option<Self> {
        let tree = host.browser.accessibility_tree()?;
        let title = host.title().unwrap_or_default();
        let viewport = host.viewport;
        let scale = host.scale;
        let mut layout_map = HashMap::default();
        if let Ok(layout) = host.browser.layout(viewport) {
            collect_layout(&layout.root, Around::NOTHING, &mut layout_map);
        }
        let document = host.browser.document().ok();
        let mut nodes = Vec::new();
        let mut focused = None;

        #[allow(clippy::too_many_arguments)]
        fn push_node(
            source: &AccessibilityNode,
            parent: Option<usize>,
            host: &EngineHost,
            document: Option<&Document>,
            layout_map: &HashMap<NodeId, LayoutMeta>,
            title: &str,
            viewport: Size,
            nodes: &mut Vec<A11yNode>,
            focused: &mut Option<usize>,
        ) -> usize {
            let index = nodes.len();
            let is_root = parent.is_none();
            let meta = layout_map.get(&source.node);
            let element = document.and_then(|doc| doc.element(source.node));
            let automation_id = element
                .and_then(|el| el.attr("id"))
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_string);
            let password = element.is_some_and(|el| {
                el.name == "input"
                    && el
                        .attr("type")
                        .is_some_and(|kind| kind.eq_ignore_ascii_case("password"))
            });
            let read_only = element.is_some_and(|el| {
                el.attr("readonly").is_some()
                    || el
                        .attr("aria-readonly")
                        .is_some_and(|value| value.eq_ignore_ascii_case("true"))
            });
            let attr_toggle = element.and_then(|el| {
                el.attr("aria-checked")
                    .or_else(|| el.attr("aria-pressed"))
                    .and_then(parse_toggle_attr)
                    .or_else(|| {
                        matches!(source.role.as_str(), "checkbox" | "switch").then_some(
                            if el.attr("checked").is_some() {
                                Toggle::On
                            } else {
                                Toggle::Off
                            },
                        )
                    })
            });
            let toggle = meta.and_then(|m| m.toggle).or(attr_toggle);
            let live_value = host
                .browser
                .control_value(source.node)
                .or_else(|| meta.and_then(|m| m.control_value.clone()))
                .or_else(|| source.value.clone())
                .or_else(|| {
                    meta.and_then(|m| m.range_fraction)
                        .map(|fraction| format!("{:.0}%", (fraction * 100.0).clamp(0.0, 100.0)))
                });
            let bounds = if is_root {
                Some([0.0, 0.0, viewport.width, viewport.height])
            } else {
                meta.map(|m| [m.rect.x, m.rect.y, m.rect.width, m.rect.height])
            };
            let visible = if is_root {
                viewport.width > 0.0 && viewport.height > 0.0
            } else {
                bounds.is_some_and(|rect| rect_visible_in_viewport(rect, viewport))
            };
            let node_focused = meta.is_some_and(|m| m.focused);
            if node_focused {
                *focused = Some(index);
            }
            let name = if is_root && source.name.is_empty() {
                title.to_string()
            } else {
                source.name.clone()
            };
            let heading = document.and_then(|doc| heading_level(doc, source.node, &source.role));
            let inherited_live = parent
                .and_then(|idx| nodes.get(idx))
                .map_or((LivePoliteness::Off, false), |p| (p.live, p.live_atomic));
            let (live, live_atomic) = resolve_live_region(element, &source.role, inherited_live);

            nodes.push(A11yNode {
                node: source.node,
                parent,
                first_child: None,
                last_child: None,
                prev_sibling: None,
                next_sibling: None,
                role: source.role.clone(),
                name,
                value: live_value,
                automation_id,
                disabled: source.disabled,
                focusable: source.focusable,
                focused: node_focused,
                read_only,
                password,
                toggle,
                heading_level: heading,
                live,
                live_atomic,
                bounds,
                visible,
            });

            let mut prev: Option<usize> = None;
            for child in &source.children {
                let child_index = push_node(
                    child,
                    Some(index),
                    host,
                    document,
                    layout_map,
                    title,
                    viewport,
                    nodes,
                    focused,
                );
                if nodes[index].first_child.is_none() {
                    nodes[index].first_child = Some(child_index);
                }
                if let Some(prev_index) = prev {
                    nodes[prev_index].next_sibling = Some(child_index);
                    nodes[child_index].prev_sibling = Some(prev_index);
                }
                prev = Some(child_index);
            }
            nodes[index].last_child = prev;
            index
        }

        let borrowed = document.as_ref().map(|doc| doc.borrow());
        push_node(
            &tree,
            None,
            host,
            borrowed.as_deref(),
            &layout_map,
            &title,
            viewport,
            &mut nodes,
            &mut focused,
        );

        Some(Self {
            title,
            viewport,
            scale,
            focused,
            nodes,
        })
    }

    pub fn index_of(&self, raw_id: u64) -> Option<usize> {
        self.nodes
            .iter()
            .position(|entry| entry.node.raw() == raw_id)
    }

    pub fn children_of(&self, index: usize) -> Vec<usize> {
        let mut out = Vec::new();
        let mut seen = HashSet::default();
        let mut current = self.nodes.get(index).and_then(|node| node.first_child);
        while let Some(child_index) = current {
            if child_index == index || !seen.insert(child_index) {
                break;
            }
            let Some(child) = self.nodes.get(child_index) else {
                break;
            };
            out.push(child_index);
            current = child.next_sibling;
        }
        out
    }

    pub fn child_count(&self, index: usize) -> usize {
        let mut count = 0;
        let mut seen = HashSet::default();
        let mut current = self.nodes.get(index).and_then(|node| node.first_child);
        while let Some(child_index) = current {
            if child_index == index || !seen.insert(child_index) {
                break;
            }
            let Some(child) = self.nodes.get(child_index) else {
                break;
            };
            count += 1;
            current = child.next_sibling;
        }
        count
    }

    pub fn child_at(&self, index: usize, position: usize) -> Option<usize> {
        let mut seen = HashSet::default();
        let mut current = self.nodes.get(index)?.first_child;
        let mut step = 0;
        while let Some(child_index) = current {
            if child_index == index || !seen.insert(child_index) {
                return None;
            }
            let child = self.nodes.get(child_index)?;
            if step == position {
                return Some(child_index);
            }
            step += 1;
            current = child.next_sibling;
        }
        None
    }

    pub fn index_in_parent(&self, index: usize) -> Option<usize> {
        let parent = self.nodes.get(index)?.parent?;
        if parent == index {
            return None;
        }
        let mut seen = HashSet::default();
        let mut current = self.nodes.get(parent)?.first_child;
        let mut step = 0;
        while let Some(child_index) = current {
            if child_index == parent || !seen.insert(child_index) {
                return None;
            }
            if child_index == index {
                return Some(step);
            }
            step += 1;
            current = self.nodes.get(child_index)?.next_sibling;
        }
        None
    }

    pub fn center_of(&self, index: usize) -> Option<(f32, f32)> {
        let [x, y, width, height] = self.nodes.get(index)?.bounds?;
        if !x.is_finite()
            || !y.is_finite()
            || !width.is_finite()
            || !height.is_finite()
            || width <= 0.0
            || height <= 0.0
        {
            return None;
        }
        Some((x + width * 0.5, y + height * 0.5))
    }

    // deepest visible descendant containing the viewport css point, later siblings on top
    #[cfg_attr(debug_assertions, inline(never))]
    pub fn hit_test(&self, css_x: f32, css_y: f32) -> usize {
        if self.nodes.is_empty() || !css_x.is_finite() || !css_y.is_finite() {
            return 0;
        }
        let mut visited = HashSet::default();
        let mut sib_seen = HashSet::default();
        let mut children = Vec::new();
        let mut stack = vec![(0usize, false)];
        while let Some((index, children_checked)) = stack.pop() {
            let Some(node) = self.nodes.get(index) else {
                continue;
            };
            if children_checked {
                if let Some([left, top, width, height]) = node.bounds
                    && left.is_finite()
                    && top.is_finite()
                    && width.is_finite()
                    && height.is_finite()
                    && width > 0.0
                    && height > 0.0
                    && css_x >= left
                    && css_x < left + width
                    && css_y >= top
                    && css_y < top + height
                {
                    return index;
                }
                continue;
            }
            if !visited.insert(index) {
                continue;
            }
            stack.push((index, true));
            children.clear();
            sib_seen.clear();
            let mut child = node.last_child;
            while let Some(child_index) = child {
                if child_index == index
                    || visited.contains(&child_index)
                    || !sib_seen.insert(child_index)
                {
                    break;
                }
                let Some(child_node) = self.nodes.get(child_index) else {
                    break;
                };
                children.push(child_index);
                child = child_node.prev_sibling;
            }
            for &child_index in children.iter().rev() {
                stack.push((child_index, false));
            }
        }
        0
    }

    pub fn supports_invoke(&self, index: usize) -> bool {
        let Some(node) = self.nodes.get(index) else {
            return false;
        };
        !node.disabled
            && node.toggle.is_none()
            && matches!(
                node.role.as_str(),
                "button" | "link" | "menuitem" | "tab" | "option"
            )
    }

    pub fn supports_toggle(&self, index: usize) -> bool {
        let Some(node) = self.nodes.get(index) else {
            return false;
        };
        !node.disabled
            && (node.toggle.is_some() || matches!(node.role.as_str(), "checkbox" | "switch"))
    }

    pub fn supports_value(&self, index: usize) -> bool {
        let Some(node) = self.nodes.get(index) else {
            return false;
        };
        matches!(
            node.role.as_str(),
            "textbox" | "searchbox" | "combobox" | "spinbutton" | "slider"
        )
    }

    pub fn is_live_region_root(&self, index: usize) -> bool {
        let Some(node) = self.nodes.get(index) else {
            return false;
        };
        if node.live == LivePoliteness::Off {
            return false;
        }
        match node.parent.and_then(|parent| self.nodes.get(parent)) {
            None => true,
            Some(parent) => parent.live != node.live || (node.live_atomic && !parent.live_atomic),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    pub fn live_text(&self, index: usize) -> String {
        let Some(root) = self.nodes.get(index) else {
            return String::new();
        };
        let region_live = root.live;
        if region_live == LivePoliteness::Off {
            return String::new();
        }
        let mut parts = Vec::new();
        let mut visited = HashSet::default();
        let mut sib_seen = HashSet::default();
        let mut children = Vec::new();
        let mut stack = vec![(index, true)];
        while let Some((current, is_root)) = stack.pop() {
            let Some(node) = self.nodes.get(current) else {
                continue;
            };
            if !visited.insert(current) {
                continue;
            }
            if !is_root {
                // nested off subtrees stay muted and distinct live roots announce independently
                if node.live == LivePoliteness::Off || self.is_live_region_root(current) {
                    continue;
                }
                if node.live != region_live {
                    continue;
                }
            }
            let own = node.name.trim();
            if !own.is_empty() {
                parts.push(own.to_string());
            } else if !node.password
                && let Some(val) = node.value.as_deref().map(str::trim)
                && !val.is_empty()
            {
                parts.push(val.to_string());
            }
            children.clear();
            sib_seen.clear();
            let mut child = node.first_child;
            while let Some(child_idx) = child {
                if child_idx == current
                    || visited.contains(&child_idx)
                    || !sib_seen.insert(child_idx)
                {
                    break;
                }
                let Some(child_node) = self.nodes.get(child_idx) else {
                    break;
                };
                children.push(child_idx);
                child = child_node.next_sibling;
            }
            for &child_idx in children.iter().rev() {
                stack.push((child_idx, false));
            }
        }
        parts
            .join(" ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    }
}

#[cfg_attr(debug_assertions, inline(never))]
pub fn diff_accessibility_snapshots(
    prev: Option<&AccessibilitySnapshot>,
    next: &AccessibilitySnapshot,
) -> AccessibilityDiff {
    let mut diff = AccessibilityDiff::default();
    let next_focused = next
        .focused
        .and_then(|idx| next.nodes.get(idx))
        .map(|node| node.node.raw());
    let Some(prev) = prev else {
        diff.focus_changed = next_focused;
        diff.structure_changed = !next.nodes.is_empty();
        for (idx, node) in next.nodes.iter().enumerate() {
            if next.is_live_region_root(idx) && node.role == "alert" {
                let text = next.live_text(idx);
                if !text.is_empty() {
                    diff.live_announcements.push(LiveAnnouncement {
                        raw_id: node.node.raw(),
                        politeness: node.live,
                        text,
                        role: node.role.clone(),
                    });
                }
            }
        }
        return diff;
    };

    let prev_focused = prev
        .focused
        .and_then(|idx| prev.nodes.get(idx))
        .map(|node| node.node.raw());
    if prev_focused != next_focused {
        diff.focus_changed = next_focused;
    }
    diff.title_changed = prev.title != next.title;

    let mut prev_by_id: HashMap<u64, usize> = HashMap::default();
    for (idx, node) in prev.nodes.iter().enumerate() {
        prev_by_id.entry(node.node.raw()).or_insert(idx);
    }

    let mut structure_changed = prev.nodes.len() != next.nodes.len();
    let mut assertive = Vec::new();
    let mut polite = Vec::new();

    for (idx, curr) in next.nodes.iter().enumerate() {
        let raw_id = curr.node.raw();
        let prev_idx = prev_by_id
            .get(&raw_id)
            .copied()
            .filter(|&old_idx| old_idx < prev.nodes.len());
        match prev_idx {
            None => {
                structure_changed = true;
            }
            Some(old_idx) => {
                let Some(old) = prev.nodes.get(old_idx) else {
                    structure_changed = true;
                    continue;
                };
                let old_parent = old
                    .parent
                    .and_then(|p| prev.nodes.get(p))
                    .map(|n| n.node.raw());
                let curr_parent = curr
                    .parent
                    .and_then(|p| next.nodes.get(p))
                    .map(|n| n.node.raw());
                if old_parent != curr_parent || old.role != curr.role || old.visible != curr.visible
                {
                    structure_changed = true;
                }
                if old.name != curr.name {
                    diff.name_changed.push(raw_id);
                }
                if old.value != curr.value {
                    diff.value_changed.push(raw_id);
                }
                if old.toggle != curr.toggle {
                    diff.toggle_changed.push(raw_id);
                }
            }
        }

        if next.is_live_region_root(idx) {
            let next_text = next.live_text(idx);
            if next_text.is_empty() {
                continue;
            }
            let should_announce = match prev_idx {
                None => true,
                Some(old_idx) => prev.nodes.get(old_idx).is_none_or(|old_node| {
                    old_node.live == LivePoliteness::Off || prev.live_text(old_idx) != next_text
                }),
            };
            if should_announce {
                let item = LiveAnnouncement {
                    raw_id,
                    politeness: curr.live,
                    text: next_text,
                    role: curr.role.clone(),
                };
                match curr.live {
                    LivePoliteness::Assertive => assertive.push(item),
                    LivePoliteness::Polite => polite.push(item),
                    LivePoliteness::Off => {}
                }
            }
        }
    }

    diff.structure_changed = structure_changed;
    diff.live_announcements.extend(assertive);
    diff.live_announcements.extend(polite);
    diff
}

impl EngineHost {
    pub fn accessibility_snapshot(&self) -> Option<AccessibilitySnapshot> {
        AccessibilitySnapshot::from_host(self)
    }

    pub fn perform_accessibility_action(
        &mut self,
        action: AccessibilityAction,
    ) -> Result<bool, NavigationError> {
        let Some(snapshot) = self.accessibility_snapshot() else {
            return Ok(false);
        };
        match action {
            AccessibilityAction::Focus(raw_id) => {
                let Some(index) = snapshot.index_of(raw_id) else {
                    return Ok(false);
                };
                let node = &snapshot.nodes[index];
                if node.disabled || !node.focusable {
                    return Ok(false);
                }
                let Some((x, y)) = snapshot.center_of(index) else {
                    return Ok(false);
                };
                let down = self.input(InputEvent::PointerDown {
                    x,
                    y,
                    button: PointerButton::Primary,
                })?;
                let up = self.input(InputEvent::PointerUp {
                    x,
                    y,
                    button: PointerButton::Primary,
                })?;
                Ok(down.handled || up.handled)
            }
            AccessibilityAction::Invoke(raw_id) => {
                let Some(index) = snapshot.index_of(raw_id) else {
                    return Ok(false);
                };
                if !snapshot.supports_invoke(index) {
                    return Ok(false);
                }
                if let Some((x, y)) = snapshot.center_of(index) {
                    let down = self.input(InputEvent::PointerDown {
                        x,
                        y,
                        button: PointerButton::Primary,
                    })?;
                    let up = self.input(InputEvent::PointerUp {
                        x,
                        y,
                        button: PointerButton::Primary,
                    })?;
                    let click = self.input(InputEvent::Click { x, y })?;
                    return Ok(down.handled || up.handled || click.handled);
                }
                if let Some(id) = snapshot.nodes[index].automation_id.as_deref() {
                    return self.click_id(id);
                }
                Ok(false)
            }
            AccessibilityAction::Toggle(raw_id) => {
                let Some(index) = snapshot.index_of(raw_id) else {
                    return Ok(false);
                };
                if !snapshot.supports_toggle(index) {
                    return Ok(false);
                }
                if let Some((x, y)) = snapshot.center_of(index) {
                    let down = self.input(InputEvent::PointerDown {
                        x,
                        y,
                        button: PointerButton::Primary,
                    })?;
                    let up = self.input(InputEvent::PointerUp {
                        x,
                        y,
                        button: PointerButton::Primary,
                    })?;
                    let click = self.input(InputEvent::Click { x, y })?;
                    return Ok(down.handled || up.handled || click.handled);
                }
                if let Some(id) = snapshot.nodes[index].automation_id.as_deref() {
                    return self.click_id(id);
                }
                Ok(false)
            }
            AccessibilityAction::SetValue(raw_id, text) => {
                let Some(index) = snapshot.index_of(raw_id) else {
                    return Ok(false);
                };
                let node = &snapshot.nodes[index];
                if !snapshot.supports_value(index) || node.disabled || node.read_only {
                    return Ok(false);
                }
                if node.role == "slider" {
                    let Ok(target) = text.trim().parse::<f64>() else {
                        return Ok(false);
                    };
                    if !target.is_finite() {
                        return Ok(false);
                    }
                    let target_fraction = self
                        .browser
                        .document()
                        .ok()
                        .and_then(|doc| {
                            doc.borrow()
                                .element(node.node)
                                .map(|el| crate::range::RangeBounds::of(el).fraction(target) as f32)
                        })
                        .unwrap_or_else(|| (target / 100.0).clamp(0.0, 1.0) as f32);
                    let layout = self.browser.layout(self.viewport)?;
                    let Some((track_start, length, current_fraction, y)) =
                        find_range_track(&layout.root, node.node, Around::NOTHING)
                    else {
                        return Ok(false);
                    };
                    let thumb_x = track_start + current_fraction * length;
                    let target_x = track_start + target_fraction * length;
                    // grab the thumb center so grab offset is zero before dragging to target_x
                    let down = self.input(InputEvent::PointerDown {
                        x: thumb_x,
                        y,
                        button: PointerButton::Primary,
                    })?;
                    let moved = self.input(InputEvent::PointerMove { x: target_x, y })?;
                    let up = self.input(InputEvent::PointerUp {
                        x: target_x,
                        y,
                        button: PointerButton::Primary,
                    })?;
                    return Ok(down.handled || moved.handled || up.handled);
                }
                let Some((x, y)) = snapshot.center_of(index) else {
                    return Ok(false);
                };
                let _ = self.input(InputEvent::PointerDown {
                    x,
                    y,
                    button: PointerButton::Primary,
                })?;
                let _ = self.input(InputEvent::PointerUp {
                    x,
                    y,
                    button: PointerButton::Primary,
                })?;
                let _ = self.input(InputEvent::Click { x, y })?;
                let _ = self.input(InputEvent::Key {
                    key: "a".to_string(),
                    code: "KeyA".to_string(),
                    modifiers: KeyModifiers {
                        control: true,
                        ..KeyModifiers::default()
                    },
                    repeat: false,
                    pressed: true,
                })?;
                let edited = if text.is_empty() {
                    self.input(InputEvent::KeyDown {
                        key: "Backspace".to_string(),
                    })?
                } else {
                    self.input(InputEvent::TextInput { text })?
                };
                Ok(edited.handled)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::navigation::{Browser, ResourceBundle};

    fn host_for(html: &str) -> EngineHost {
        let mut resources = ResourceBundle::default();
        resources
            .insert("/", "text/html; charset=utf-8", html.as_bytes().to_vec())
            .expect("html resource");
        let browser = Browser::new(resources);
        let mut host = EngineHost::new(
            browser,
            Size {
                width: 640.0,
                height: 480.0,
            },
        );
        host.navigate("https://app.ceri.invalid/")
            .expect("page should load");
        host
    }

    #[test]
    fn snapshot_builds_navigation_bounds_states_and_hit_testing() {
        let host = host_for(
            r#"<!doctype html><title>Settings</title><body style="margin:0">
                <main>
                    <h2 id="hdr" style="margin:0;height:30px">Audio</h2>
                    <button id="go" style="display:block;width:120px;height:32px">Apply</button>
                    <input id="chk" type="checkbox" checked style="display:block;width:20px;height:20px">
                    <input id="pw" type="password" value="secret" readonly style="display:block;width:160px;height:24px">
                    <button id="off" disabled style="display:block;width:80px;height:24px">Locked</button>
                </main>
            </body>"#,
        );
        let snapshot = host.accessibility_snapshot().expect("snapshot");
        assert_eq!(snapshot.title, "Settings");
        assert_eq!(snapshot.nodes[0].role, "document");
        assert_eq!(snapshot.nodes[0].name, "Settings");
        let main_idx = snapshot.nodes[0].first_child.expect("main child");
        assert_eq!(snapshot.nodes[main_idx].role, "main");
        assert_eq!(snapshot.nodes[main_idx].parent, Some(0));

        let hdr_idx = snapshot.nodes[main_idx].first_child.expect("heading");
        assert_eq!(snapshot.nodes[hdr_idx].role, "heading");
        assert_eq!(snapshot.nodes[hdr_idx].heading_level, Some(2));
        assert_eq!(
            snapshot.nodes[hdr_idx].automation_id.as_deref(),
            Some("hdr")
        );

        let btn_idx = snapshot.nodes[hdr_idx].next_sibling.expect("button");
        assert_eq!(snapshot.nodes[btn_idx].role, "button");
        assert_eq!(snapshot.nodes[btn_idx].name, "Apply");
        assert_eq!(snapshot.nodes[btn_idx].prev_sibling, Some(hdr_idx));
        assert!(snapshot.supports_invoke(btn_idx));
        assert!(!snapshot.supports_toggle(btn_idx));

        let chk_idx = snapshot.nodes[btn_idx].next_sibling.expect("checkbox");
        assert_eq!(snapshot.nodes[chk_idx].toggle, Some(Toggle::On));
        assert!(snapshot.supports_toggle(chk_idx));
        assert!(!snapshot.supports_invoke(chk_idx));

        let pw_idx = snapshot.nodes[chk_idx].next_sibling.expect("password");
        assert!(snapshot.nodes[pw_idx].password);
        assert!(snapshot.nodes[pw_idx].read_only);
        assert!(snapshot.supports_value(pw_idx));

        let off_idx = snapshot.nodes[pw_idx].next_sibling.expect("disabled");
        assert!(snapshot.nodes[off_idx].disabled);
        assert!(!snapshot.supports_invoke(off_idx));
        assert_eq!(snapshot.nodes[main_idx].last_child, Some(off_idx));

        let (bx, by) = snapshot.center_of(btn_idx).expect("button center");
        assert_eq!(snapshot.hit_test(bx, by), btn_idx);
        let (cx, cy) = snapshot.center_of(chk_idx).expect("checkbox center");
        assert_eq!(snapshot.hit_test(cx, cy), chk_idx);
    }

    #[test]
    fn accessibility_actions_invoke_toggle_and_set_live_values() {
        let mut host = host_for(
            r#"<!doctype html><body style="margin:0">
                <button id="btn" style="display:block;width:120px;height:32px">Go</button>
                <input id="chk" type="checkbox" style="display:block;width:24px;height:24px">
                <input id="field" type="text" value="old" style="display:block;width:160px;height:28px">
                <input id="ro" type="text" value="fixed" readonly style="display:block;width:160px;height:28px">
                <p id="out">none</p>
                <script>
                    document.getElementById('btn').onclick = () => {
                        document.getElementById('out').textContent = 'clicked';
                    };
                </script>
            </body>"#,
        );
        let snap = host.accessibility_snapshot().expect("snapshot");
        let find = |id: &str| {
            snap.nodes
                .iter()
                .find(|n| n.automation_id.as_deref() == Some(id))
                .expect("node by id")
                .node
                .raw()
        };
        let btn = find("btn");
        let chk = find("chk");
        let field = find("field");
        let ro = find("ro");

        assert!(
            host.perform_accessibility_action(AccessibilityAction::Invoke(btn))
                .expect("invoke")
        );
        let after_invoke = host.accessibility_snapshot().expect("after invoke");
        let out = after_invoke
            .nodes
            .iter()
            .find(|n| n.automation_id.as_deref() == Some("out"))
            .expect("out");
        assert_eq!(out.name, "clicked");

        assert!(
            host.perform_accessibility_action(AccessibilityAction::Toggle(chk))
                .expect("toggle")
        );
        let after_toggle = host.accessibility_snapshot().expect("after toggle");
        assert_eq!(
            after_toggle.nodes[after_toggle.index_of(chk).expect("chk")].toggle,
            Some(Toggle::On)
        );

        assert!(
            host.perform_accessibility_action(AccessibilityAction::Focus(field))
                .expect("focus")
        );
        let after_focus = host.accessibility_snapshot().expect("after focus");
        assert!(after_focus.nodes[after_focus.index_of(field).expect("field")].focused);

        assert!(
            host.perform_accessibility_action(AccessibilityAction::SetValue(
                field,
                "updated".to_string()
            ))
            .expect("set value")
        );
        let after_edit = host.accessibility_snapshot().expect("after edit");
        let field_node = &after_edit.nodes[after_edit.index_of(field).expect("field")];
        assert_eq!(field_node.value.as_deref(), Some("updated"));
        assert!(field_node.focused);
        assert_eq!(after_edit.focused, after_edit.index_of(field));

        // readonly text controls reject set value without mutating
        assert!(
            !host
                .perform_accessibility_action(AccessibilityAction::SetValue(ro, "nope".to_string()))
                .expect("readonly set value")
        );
        let after_ro = host.accessibility_snapshot().expect("after readonly");
        assert_eq!(
            after_ro.nodes[after_ro.index_of(ro).expect("ro")]
                .value
                .as_deref(),
            Some("fixed")
        );
    }

    #[test]
    fn live_regions_inherit_politeness_mute_off_subtrees_and_diff_announcements() {
        let mut host = host_for(
            r#"<!doctype html><title>Live</title><body style="margin:0">
                <div id="status" role="status">Ready</div>
                <div id="polite" aria-live="polite">
                    <span id="p_text">Idle</span>
                    <span id="p_muted" aria-live="off">Muted</span>
                </div>
                <div id="alert" role="alert"></div>
                <button id="go" style="display:block;width:120px;height:32px">Update</button>
                <button id="mute" style="display:block;width:120px;height:32px">MuteChange</button>
                <script>
                    document.getElementById('go').onclick = () => {
                        document.getElementById('status').textContent = 'Saved draft';
                        document.getElementById('p_text').textContent = 'Synced 2 items';
                        document.getElementById('alert').textContent = 'Disk full';
                    };
                    document.getElementById('mute').onclick = () => {
                        document.getElementById('p_muted').textContent = 'Still muted';
                    };
                </script>
            </body>"#,
        );
        let snap0 = host.accessibility_snapshot().expect("initial snapshot");
        fn by_id<'a>(snap: &'a AccessibilitySnapshot, id: &str) -> (usize, &'a A11yNode) {
            snap.nodes
                .iter()
                .enumerate()
                .find(|(_, n)| n.automation_id.as_deref() == Some(id))
                .unwrap_or_else(|| panic!("missing node #{id}"))
        }

        let (status_idx, status_node) = by_id(&snap0, "status");
        assert_eq!(status_node.live, LivePoliteness::Polite);
        assert!(status_node.live_atomic);
        assert!(snap0.is_live_region_root(status_idx));
        assert_eq!(snap0.live_text(status_idx), "Ready");

        let (polite_idx, polite_node) = by_id(&snap0, "polite");
        assert_eq!(polite_node.live, LivePoliteness::Polite);
        assert!(!polite_node.live_atomic);
        assert_eq!(snap0.live_text(polite_idx), "Idle");

        let (_, p_text_node) = by_id(&snap0, "p_text");
        assert_eq!(p_text_node.live, LivePoliteness::Polite);
        let (_, p_muted_node) = by_id(&snap0, "p_muted");
        assert_eq!(p_muted_node.live, LivePoliteness::Off);

        let (_, alert_node) = by_id(&snap0, "alert");
        assert_eq!(alert_node.live, LivePoliteness::Assertive);
        assert!(alert_node.live_atomic);

        // identical snapshots emit an empty diff with zero announcements
        let idle_diff = diff_accessibility_snapshots(Some(&snap0), &snap0);
        assert!(idle_diff.is_empty(), "expected empty diff: {idle_diff:?}");

        // mutating a child inside aria-live="off" must not trigger a live announcement
        let mute_btn = by_id(&snap0, "mute").1.node.raw();
        assert!(
            host.perform_accessibility_action(AccessibilityAction::Invoke(mute_btn))
                .expect("invoke mute")
        );
        let snap1 = host.accessibility_snapshot().expect("after mute");
        let mute_diff = diff_accessibility_snapshots(Some(&snap0), &snap1);
        assert!(
            mute_diff.live_announcements.is_empty(),
            "aria-live=off child must not announce: {:?}",
            mute_diff.live_announcements
        );

        // mutating status, polite container, and alert orders assertive ahead of polite
        let go_btn = by_id(&snap1, "go").1.node.raw();
        assert!(
            host.perform_accessibility_action(AccessibilityAction::Invoke(go_btn))
                .expect("invoke go")
        );
        let snap2 = host.accessibility_snapshot().expect("after go");
        let update_diff = diff_accessibility_snapshots(Some(&snap1), &snap2);
        assert_eq!(update_diff.live_announcements.len(), 3);
        assert_eq!(
            update_diff.live_announcements[0].politeness,
            LivePoliteness::Assertive
        );
        assert_eq!(update_diff.live_announcements[0].text, "Disk full");
        assert_eq!(
            update_diff.live_announcements[1].politeness,
            LivePoliteness::Polite
        );
        assert_eq!(update_diff.live_announcements[1].text, "Saved draft");
        assert_eq!(
            update_diff.live_announcements[2].politeness,
            LivePoliteness::Polite
        );
        assert_eq!(update_diff.live_announcements[2].text, "Synced 2 items");
        assert_eq!(update_diff.focus_changed, Some(go_btn));

        // subsequent unchanged diff does not repeat live announcements
        let repeat_diff = diff_accessibility_snapshots(Some(&snap2), &snap2);
        assert!(repeat_diff.live_announcements.is_empty());
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn mutate_fuzz_snapshot(base: &AccessibilitySnapshot, seed: u64) -> AccessibilitySnapshot {
        let mut s = seed ^ 0x9E37_79B9_7F4A_7C15;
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
        if (seed % 75) == 1 {
            // deep chain > 2500 nodes must stay iterative without stack overflow
            let proto = snap.nodes[0].clone();
            snap.nodes.clear();
            for i in 0..2600usize {
                let mut n = proto.clone();
                n.node = base.nodes[i % base.nodes.len()].node;
                n.parent = i.checked_sub(1);
                n.first_child = (i + 1 < 2600).then_some(i + 1);
                n.last_child = n.first_child;
                n.prev_sibling = None;
                n.next_sibling = None;
                n.live = if i % 40 == 0 {
                    LivePoliteness::Polite
                } else {
                    LivePoliteness::Off
                };
                n.bounds = Some([1.0, 1.0, 100.0, 100.0]);
                snap.nodes.push(n);
            }
        }
        let n = snap.nodes.len();
        if (seed % 31) == 2 && n >= 2 {
            // duplicate raw node ids across arbitrary indices
            let dup = snap.nodes[0].node;
            let slot = (next_u64() as usize) % n;
            snap.nodes[slot].node = dup;
        }
        let mut ops = 1 + ((next_u64() as usize) % 6);
        while ops > 0 {
            ops -= 1;
            let idx = (next_u64() as usize) % n;
            let mode = next_u64() % 11;
            let target = match mode {
                0 => Some(n + ((next_u64() as usize) % 7)),
                1 => Some(usize::MAX),
                2 => Some(idx),
                3 => Some((next_u64() as usize) % n),
                4 => None,
                _ => Some((idx + 1) % n),
            };
            match next_u64() % 7 {
                0 => snap.nodes[idx].parent = target,
                1 => snap.nodes[idx].first_child = target,
                2 => snap.nodes[idx].last_child = target,
                3 => snap.nodes[idx].prev_sibling = target,
                4 => snap.nodes[idx].next_sibling = target,
                5 => snap.focused = target,
                _ => {
                    snap.nodes[idx].bounds = match next_u64() % 4 {
                        0 => None,
                        1 => Some([f32::NAN, 10.0, 20.0, 20.0]),
                        2 => Some([0.0, 0.0, f32::INFINITY, -5.0]),
                        _ => Some([10.0, 10.0, 40.0, 30.0]),
                    };
                }
            }
            if (next_u64() & 1) == 1 {
                snap.nodes[idx].live = match next_u64() % 3 {
                    0 => LivePoliteness::Off,
                    1 => LivePoliteness::Polite,
                    _ => LivePoliteness::Assertive,
                };
                snap.nodes[idx].live_atomic = (next_u64() & 2) != 0;
                snap.nodes[idx].name = format!("n{}", next_u64() % 97);
                snap.nodes[idx].value = Some(format!("v{}", next_u64() % 53));
                snap.nodes[idx].toggle = match next_u64() % 4 {
                    0 => None,
                    1 => Some(Toggle::Off),
                    2 => Some(Toggle::On),
                    _ => Some(Toggle::Indeterminate),
                };
            }
        }
        snap
    }

    #[test]
    fn fuzz_500_a11y_tree_mutations_and_diffs_never_panic() {
        let host = host_for(
            r#"<!doctype html><title>Fuzz</title><body style="margin:0">
                <main id="m">
                    <div id="live" role="status" aria-live="polite">Ready<span>Now</span></div>
                    <button id="b1">One</button>
                    <button id="b2">Two</button>
                    <input id="t1" type="text" value="abc">
                    <input id="c1" type="checkbox" checked>
                    <a id="l1" href="/x">Link</a>
                </main>
            </body>"#,
        );
        let base = host.accessibility_snapshot().expect("base fuzz snapshot");
        assert!(base.nodes.len() >= 6);
        let mut prev = base.clone();
        for case in 0..500u64 {
            let next = mutate_fuzz_snapshot(&base, case);
            let _ = diff_accessibility_snapshots(None, &next);
            let _ = diff_accessibility_snapshots(Some(&prev), &next);
            let _ = next.hit_test(15.0, 15.0);
            let _ = next.hit_test(f32::NAN, 10.0);
            let probe_limit = next.nodes.len().min(12) + 2;
            for idx in 0..probe_limit {
                let _ = next.children_of(idx);
                let _ = next.child_count(idx);
                let _ = next.child_at(idx, 1);
                let _ = next.index_in_parent(idx);
                let _ = next.is_live_region_root(idx);
                let _ = next.live_text(idx);
                let _ = next.center_of(idx);
            }
            if !next.nodes.is_empty() {
                let last = next.nodes.len() - 1;
                let _ = next.live_text(last);
                let _ = next.children_of(last);
            }
            prev = next;
        }
    }
}
