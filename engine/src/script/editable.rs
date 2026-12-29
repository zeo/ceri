// editing inside contenteditable elements: what a key, a command or an input method does to
// the tree and to the caret, and the events a page sees around it
use super::editing::LineGoal;
use super::events::{HostEventFields, ListenerTarget};
use super::*;
use crate::dom::{Boundary, LiveRange};
use crate::text::{
    next_grapheme_boundary, next_word_boundary, previous_grapheme_boundary, previous_word_boundary,
};

mod blocks;
mod looks;
mod travel;

use looks::{Format, Look, format_named};

const UNDO_STEPS: usize = 200;
const UNDO_BYTES: usize = 8 << 20;
const SPACE: u16 = b' ' as u16;
const NEWLINE: u16 = b'\n' as u16;
const NBSP: u16 = 0xa0;

const LINK_TAGS: &[&str] = &["a"];

// the commands other than the formats that an editing host answers
const HOST_COMMANDS: &[&str] = &[
    "selectall",
    "inserttext",
    "delete",
    "forwarddelete",
    "undo",
    "redo",
    "insertparagraph",
    "insertlinebreak",
    "inserthtml",
    "insertimage",
    "inserthorizontalrule",
    "createlink",
    "unlink",
    "removeformat",
    "unselect",
    "insertorderedlist",
    "insertunorderedlist",
    "indent",
    "outdent",
    "justifycenter",
    "justifyfull",
    "justifyleft",
    "justifynone",
    "justifyright",
    "formatblock",
    "forecolor",
    "backcolor",
    "hilitecolor",
    "fontname",
    "fontsize",
    "defaultparagraphseparator",
    "stylewithcss",
    "usecss",
];

pub(super) fn is_host_command(command: &str) -> bool {
    HOST_COMMANDS.contains(&command) || format_named(command).is_some()
}

#[derive(Clone, Copy, PartialEq)]
enum Flow {
    Hidden,
    Inline,
    // stands in a line as one thing: pictures, controls and what is not editable
    Atom,
    Block,
    Break,
    Text,
}

// the nearest thing a caret can stand beside, and whether a block's edge lies on the way
struct Neighbor {
    leaf: Option<(NodeId, Flow)>,
    crossed: bool,
}

enum Removal {
    Nothing,
    Range(LiveRange),
    Merge { upper: Boundary, lower: Boundary },
    Block(NodeId),
}

pub(super) enum Edit {
    Text(String),
    Paragraph,
    LineBreak,
    Delete { forward: bool, word: bool },
    Html(String),
    Toggle(&'static Format),
    Look(Look),
    Link(String),
    Unlink,
    ClearFormats,
    List(&'static str),
    Indent,
    Outdent,
    Align(&'static str),
    Block(&'static str),
}

impl Edit {
    // these report an input even when everything was already as asked
    fn reshapes(&self) -> bool {
        matches!(
            self,
            Edit::Look(_)
                | Edit::List(_)
                | Edit::Indent
                | Edit::Outdent
                | Edit::Align(_)
                | Edit::Block(_)
        )
    }
}

struct HostState {
    html: String,
    anchor: Vec<usize>,
    focus: Vec<usize>,
}

#[derive(Default)]
struct HostHistory {
    undo: Vec<HostState>,
    redo: Vec<HostState>,
    last: Option<(&'static str, Boundary)>,
}

// the inline elements what is typed next goes in, outermost first, while the caret stays put
struct TypingStyle {
    at: Boundary,
    shells: Vec<String>,
}

#[derive(Default)]
pub(super) struct Editables {
    histories: HashMap<NodeId, HostHistory>,
    typing: Option<TypingStyle>,
    style_with_css: bool,
    // new lines get a p rather than a div
    writes_p: bool,
}

impl Editables {
    fn paragraph(&self) -> &'static str {
        if self.writes_p { "p" } else { "div" }
    }

    pub(super) fn retain(&mut self, keep: impl Fn(NodeId) -> bool) {
        self.histories.retain(|&node, _| keep(node));
        if self
            .typing
            .as_ref()
            .is_some_and(|style| !keep(style.at.node))
        {
            self.typing = None;
        }
    }
}

fn is_space(unit: u16) -> bool {
    matches!(unit, SPACE | NEWLINE | 0x9 | 0xd)
}

fn is_blank(units: &[u16]) -> bool {
    units.iter().all(|&unit| is_space(unit))
}

impl ScriptRuntime {
    // the outermost of the editable elements around a node, and whether it takes plain text only
    pub(crate) fn editing_host(&self, node: NodeId) -> Option<(NodeId, bool)> {
        let document = self.document.borrow();
        let mut found = None;
        for node in std::iter::once(node).chain(document.ancestors(node)) {
            match interfaces::content_editable_state(document.attribute(node, "contenteditable")) {
                Some("false") => return found,
                Some(state) => found = Some((node, state == "plaintext-only")),
                None => {}
            }
        }
        // a document in design mode is edited as one host, its body
        self.in_design_mode(node)
            .then(|| document.body_of(document.tree_root(node)))
            .flatten()
            .filter(|&body| document.is_inclusive_ancestor(body, node))
            .map(|body| (body, false))
            .or(found)
    }

    pub(super) fn in_design_mode(&self, node: NodeId) -> bool {
        !self.design_documents.is_empty()
            && self
                .design_documents
                .contains(&self.document.borrow().tree_root(node))
    }

    pub(super) fn is_editing_host(&self, node: NodeId) -> bool {
        self.editing_host(node)
            .is_some_and(|(host, _)| host == node)
    }

    // the host both ends of the selection are in
    pub(super) fn selected_host(&self) -> Option<(NodeId, bool)> {
        self.host_of_selection(&self.current_selection())
    }

    fn host_of_selection(&self, selection: &SelectionHandle) -> Option<(NodeId, bool)> {
        let (anchor, focus) = selection.anchor_focus()?;
        let host = self.editing_host(anchor.node)?;
        (self.editing_host(focus.node)? == host).then_some(host)
    }

    pub(crate) fn focused_host(&self) -> Option<NodeId> {
        let (host, _) = self.selected_host()?;
        // design mode types at the caret whether or not the body was focused
        let focused = self.focused_element == Some(host)
            || (self.in_design_mode(host) && self.key_target() == Some(host));
        focused.then_some(host)
    }

    // the focused host with the node its caret is drawn at: a text, a br or an empty block
    pub(crate) fn host_caret(&self) -> Option<(NodeId, NodeId, usize)> {
        let host = self.focused_host().filter(|_| self.window_focused)?;
        let range = self.selection_of(host).range()?.get();
        let inside = self
            .document
            .borrow()
            .is_inclusive_ancestor(host, range.start.node);
        if range.start != range.end || !inside {
            return None;
        }
        let (node, offset) = self.caret_node(range.start);
        Some((host, node, offset))
    }

    fn caret_node(&self, Boundary { node, offset }: Boundary) -> (NodeId, usize) {
        let document = self.document.borrow();
        if document.is_text(node) {
            return (node, offset);
        }
        let children = document.children(node);
        let before = offset.checked_sub(1).and_then(|index| children.get(index));
        let after = children.get(offset);
        let text = |start: Option<&NodeId>, last: bool| {
            let mut found = *start?;
            while !document.is_text(found) {
                let inner = document.children(found);
                found = *if last { inner.last() } else { inner.first() }?;
            }
            Some(found)
        };
        let is_break = |node: &&NodeId| {
            document
                .element(**node)
                .is_some_and(|element| element.name == "br")
        };
        if let Some(line_break) = after.filter(is_break) {
            return (*line_break, 0);
        }
        if let Some(found) = text(before, true) {
            return (found, document.node_length(found));
        }
        if let Some(found) = text(after, false) {
            return (found, 0);
        }
        let line_break = before.filter(is_break);
        (line_break.copied().unwrap_or(node), 0)
    }

    // an element that takes focus with no caret in it gets one at its start
    pub(super) fn place_first_caret(&mut self, host: NodeId) {
        if self
            .host_of_selection(&self.selection_of(host))
            .is_some_and(|(selected, _)| selected == host)
        {
            return;
        }
        let start = self.settle(
            host,
            Boundary {
                node: host,
                offset: 0,
            },
        );
        self.set_host_selection(start, start);
    }

    fn set_host_selection(&mut self, anchor: Boundary, focus: Boundary) {
        let selection = self.selection_of(anchor.node);
        self.select_points(&selection, anchor, focus, false);
    }

    fn units(&self, node: NodeId) -> Vec<u16> {
        self.document
            .borrow()
            .text(node)
            .unwrap_or_default()
            .encode_utf16()
            .collect()
    }

    fn is_text(&self, node: NodeId) -> bool {
        self.document.borrow().is_text(node)
    }

    fn parent_of(&self, node: NodeId) -> NodeId {
        self.document.borrow().parent(node).unwrap_or(node)
    }

    // one step up towards the host, which a node a script took out of it ends at too
    fn towards(&self, host: NodeId, node: NodeId) -> NodeId {
        self.document.borrow().parent(node).unwrap_or(host)
    }

    fn child_at(&self, parent: NodeId, index: usize) -> Option<NodeId> {
        self.document.borrow().children(parent).get(index).copied()
    }

    fn has_tag(&self, node: NodeId, tags: &[&str]) -> bool {
        self.document
            .borrow()
            .element(node)
            .is_some_and(|element| tags.contains(&element.name.as_str()))
    }

    fn before(&self, node: NodeId) -> Boundary {
        let document = self.document.borrow();
        Boundary {
            node: document.parent(node).unwrap_or(node),
            offset: document.index_in_parent(node).unwrap_or(0),
        }
    }

    fn after(&self, node: NodeId) -> Boundary {
        let before = self.before(node);
        Boundary {
            offset: before.offset + 1,
            ..before
        }
    }

    fn around(&self, node: NodeId) -> LiveRange {
        LiveRange {
            start: self.before(node),
            end: self.after(node),
        }
    }

    fn flow(&mut self, node: NodeId) -> Flow {
        {
            let document = self.document.borrow();
            if document.is_text(node) {
                return Flow::Text;
            }
            let Some(element) = document.element(node) else {
                return Flow::Hidden;
            };
            if element.name == "br" {
                return Flow::Break;
            }
        }
        let display = self.with_computed_styles(Some(node), |stylesheet, document, state| {
            stylesheet
                .computed_style(document, node, state)
                .map(|(style, _)| style.display)
        });
        let atom = {
            let document = self.document.borrow();
            interfaces::content_editable_state(document.attribute(node, "contenteditable"))
                == Some("false")
                || document.element(node).is_some_and(|element| {
                    matches!(
                        element.name.as_str(),
                        "img"
                            | "input"
                            | "button"
                            | "select"
                            | "textarea"
                            | "video"
                            | "audio"
                            | "canvas"
                            | "frame"
                            | "iframe"
                            | "object"
                            | "embed"
                            | "svg"
                            | "hr"
                            | "meter"
                            | "progress"
                            | "math"
                    )
                })
        };
        use crate::Display;
        match display {
            None | Some(Display::None) => Flow::Hidden,
            Some(_) if atom => Flow::Atom,
            Some(
                Display::Inline
                | Display::Contents
                | Display::InlineBlock
                | Display::InlineFlex
                | Display::InlineGrid
                | Display::InlineTable
                | Display::Ruby
                | Display::RubyBase
                | Display::RubyText
                | Display::RubyBaseContainer
                | Display::RubyTextContainer,
            ) => Flow::Inline,
            Some(_) => Flow::Block,
        }
    }

    // whether runs of spaces and line ends in a text or an element show as one space, which
    // plain text is edited as though they do not
    fn collapses(&mut self, node: NodeId) -> bool {
        if self.editing_host(node).is_some_and(|(_, plain)| plain) {
            return false;
        }
        let parent = if self.is_text(node) {
            self.parent_of(node)
        } else {
            node
        };
        self.with_computed_styles(Some(parent), |stylesheet, document, state| {
            stylesheet
                .computed_style(document, parent, state)
                .map(|(style, _)| !style.space_collapse.keeps_breaks())
        })
        .unwrap_or(true)
    }

    fn neighbor(&mut self, host: NodeId, from: Boundary, forward: bool) -> Neighbor {
        let mut crossed = false;
        // spaces between two things on a line show, those at its ends do not
        let mut space = None;
        let mut at = if self.document.borrow().character_data(from.node).is_none() {
            from
        } else if forward {
            self.after(from.node)
        } else {
            self.before(from.node)
        };
        loop {
            let index = if forward {
                Some(at.offset)
            } else {
                at.offset.checked_sub(1)
            };
            let Some(child) = index.and_then(|index| self.child_at(at.node, index)) else {
                if at.node == host || self.document.borrow().parent(at.node).is_none() {
                    return Neighbor {
                        leaf: None,
                        crossed,
                    };
                }
                if self.flow(at.node) == Flow::Block {
                    crossed = true;
                    space = None;
                }
                at = if forward {
                    self.after(at.node)
                } else {
                    self.before(at.node)
                };
                continue;
            };
            let flow = self.flow(child);
            let found = match flow {
                Flow::Hidden => None,
                Flow::Break => Some(child),
                Flow::Atom => Some(space.unwrap_or(child)),
                Flow::Text => {
                    let units = self.units(child);
                    if units.is_empty() {
                        None
                    } else if is_blank(&units) && self.collapses(child) {
                        if !crossed {
                            space = space.or(Some(child));
                        }
                        None
                    } else {
                        Some(space.unwrap_or(child))
                    }
                }
                Flow::Inline | Flow::Block => {
                    if flow == Flow::Block {
                        crossed = true;
                        space = None;
                    }
                    at = Boundary {
                        node: child,
                        offset: if forward {
                            0
                        } else {
                            self.document.borrow().node_length(child)
                        },
                    };
                    continue;
                }
            };
            if let Some(found) = found {
                let flow = if found == child { flow } else { Flow::Text };
                return Neighbor {
                    leaf: Some((found, flow)),
                    crossed,
                };
            }
            at.offset = if forward {
                at.offset + 1
            } else {
                at.offset - 1
            };
        }
    }

    // where the caret stands at one end of a leaf
    fn leaf_edge(&mut self, (node, flow): (NodeId, Flow), end: bool) -> Boundary {
        match flow {
            Flow::Text => {
                let units = self.units(node);
                let collapses = self.collapses(node) && !is_blank(&units);
                let solid = |unit: &u16| !collapses || !is_space(*unit);
                let offset = if end {
                    units.iter().rposition(solid).map_or(0, |last| last + 1)
                } else {
                    units.iter().position(solid).unwrap_or(0)
                };
                Boundary { node, offset }
            }
            Flow::Atom if end => self.after(node),
            _ => self.before(node),
        }
    }

    // the place in a text or on an empty line that a boundary between blocks stands for
    fn settle(&mut self, host: NodeId, at: Boundary) -> Boundary {
        if self.is_text(at.node) {
            let units = self.units(at.node);
            if !is_blank(&units) || units.is_empty() || !self.collapses(at.node) {
                return at;
            }
            let (before, after) = (
                self.neighbor(host, at, false),
                self.neighbor(host, at, true),
            );
            if !before.crossed && !after.crossed && before.leaf.is_some() && after.leaf.is_some() {
                return at;
            }
            let outside = self.before(at.node);
            return self.settle(host, outside);
        }
        let after = self.neighbor(host, at, true);
        let before = self.neighbor(host, at, false);
        match (before.leaf, after.leaf) {
            (Some(leaf), _) if !before.crossed && leaf.1 == Flow::Text => {
                self.leaf_edge(leaf, true)
            }
            (_, Some(leaf)) if !after.crossed && leaf.1 == Flow::Text => {
                self.leaf_edge(leaf, false)
            }
            (Some(_), _) if !before.crossed => at,
            (_, Some(_)) if !after.crossed => at,
            _ if at.node != host && self.flow(at.node) == Flow::Block => at,
            (_, Some(leaf)) => self.leaf_edge(leaf, false),
            (Some(leaf), None) => self.leaf_edge(leaf, true),
            (None, None) => {
                let empty = self.document.borrow().descendants(host).collect::<Vec<_>>();
                let block = empty
                    .into_iter()
                    .filter(|&node| node != host)
                    .find(|&node| self.flow(node) == Flow::Block);
                block.map_or(at, |node| Boundary { node, offset: 0 })
            }
        }
    }

    pub(super) fn block_of(&mut self, host: NodeId, node: NodeId) -> NodeId {
        let mut node = node;
        while node != host && (self.is_text(node) || self.flow(node) != Flow::Block) {
            node = self.towards(host, node);
        }
        node
    }

    // the table cell or the host, whichever a block cannot be split or merged out of
    pub(super) fn enclosure(&self, host: NodeId, node: NodeId) -> NodeId {
        let mut node = node;
        while node != host && !self.has_tag(node, &["td", "th", "caption"]) {
            node = self.towards(host, node);
        }
        node
    }

    fn starts_line(&mut self, host: NodeId, at: Boundary) -> bool {
        if self.is_text(at.node) {
            let units = self.units(at.node);
            let before = &units[..at.offset.min(units.len())];
            if self.collapses(at.node) {
                if !is_blank(before) {
                    return false;
                }
            } else if let Some(&last) = before.last() {
                return last == NEWLINE;
            }
        }
        let before = self.neighbor(host, at, false);
        before.crossed || before.leaf.is_none_or(|(_, flow)| flow == Flow::Break)
    }

    // whether nothing more of the block's line follows, which a br that only holds it open is
    // not counted for
    fn ends_line(&mut self, host: NodeId, at: Boundary) -> bool {
        if self.is_text(at.node) {
            let units = self.units(at.node);
            let after = &units[at.offset.min(units.len())..];
            if !after.is_empty() && !(is_blank(after) && self.collapses(at.node)) {
                return false;
            }
        }
        let after = self.neighbor(host, at, true);
        after.crossed
            || match after.leaf {
                None => true,
                Some((node, Flow::Break)) => self.is_placeholder(host, node),
                Some(_) => false,
            }
    }

    fn is_placeholder(&mut self, host: NodeId, line_break: NodeId) -> bool {
        let from = self.after(line_break);
        let after = self.neighbor(host, from, true);
        after.crossed || after.leaf.is_none()
    }

    fn placeholder_after(&mut self, host: NodeId, at: Boundary) -> Option<NodeId> {
        match self.neighbor(host, at, true) {
            Neighbor {
                leaf: Some((node, Flow::Break)),
                crossed: false,
            } if self.is_placeholder(host, node) => Some(node),
            _ => None,
        }
    }

    fn holds_leaf(&mut self, node: NodeId) -> bool {
        self.neighbor(node, Boundary { node, offset: 0 }, true)
            .leaf
            .is_some()
    }

    fn new_element(&mut self, name: &str) -> NodeId {
        let node = self.document.borrow_mut().create_element(name);
        self.note_created(node);
        node
    }

    fn insert_at(&mut self, at: Boundary, node: NodeId) -> Result<(), ScriptError> {
        let reference = self.child_at(at.node, at.offset);
        self.insert_node(at.node, node, reference).map(drop)
    }

    // a boundary out of any text, splitting one it stands in the middle of
    fn beside(&mut self, at: Boundary) -> Boundary {
        if !self.is_text(at.node) {
            return at;
        }
        if at.offset == 0 {
            return self.before(at.node);
        }
        if at.offset < self.document.borrow().node_length(at.node) {
            self.document.borrow_mut().split_text(at.node, at.offset);
        }
        self.after(at.node)
    }

    // splits what lies between a boundary and one of its ancestors, and stands in that ancestor
    fn split_to(&mut self, at: Boundary, ancestor: NodeId) -> Result<Boundary, ScriptError> {
        let mut at = self.beside(at);
        while at.node != ancestor {
            let node = at.node;
            let length = self.document.borrow().node_length(node);
            at = if at.offset == 0 {
                self.before(node)
            } else {
                if at.offset < length {
                    let rest = self.copy_shell(node)?;
                    self.move_children(node, at.offset, rest)?;
                    let after = self.after(node);
                    self.insert_at(after, rest)?;
                }
                self.after(node)
            };
        }
        Ok(at)
    }

    fn copy_shell(&mut self, node: NodeId) -> Result<NodeId, ScriptError> {
        let copy = self
            .document
            .borrow_mut()
            .clone_node(node, false)
            .ok_or_else(|| runtime_error("the edited node no longer exists"))?;
        self.note_created(copy);
        Ok(copy)
    }

    fn move_children(&mut self, from: NodeId, start: usize, to: NodeId) -> Result<(), ScriptError> {
        let moved = self.document.borrow().children(from)[start..].to_vec();
        for node in moved {
            self.insert_node(to, node, None)?;
        }
        Ok(())
    }

    fn unwrap(&mut self, node: NodeId) -> Result<(), ScriptError> {
        let children = self.document.borrow().children(node).to_vec();
        let parent = self.parent_of(node);
        for child in children {
            self.insert_node(parent, child, Some(node))?;
        }
        self.remove_node(node)
    }

    // takes away an element that holds nothing any more, and those it leaves empty
    fn prune(&mut self, host: NodeId, node: NodeId) -> Result<(), ScriptError> {
        let mut node = node;
        while node != host
            && !self.has_tag(node, &["td", "th", "caption"])
            && self.document.borrow().is_inclusive_ancestor(host, node)
            && !self.holds_leaf(node)
        {
            let parent = self.parent_of(node);
            self.remove_node(node)?;
            node = parent;
        }
        Ok(())
    }

    fn inline_ancestors(&mut self, host: NodeId, node: NodeId) -> Vec<NodeId> {
        let mut found = Vec::new();
        let mut node = if self.is_text(node) {
            self.parent_of(node)
        } else {
            node
        };
        while node != host && self.flow(node) == Flow::Inline {
            found.push(node);
            node = self.towards(host, node);
        }
        found.reverse();
        found
    }

    fn shells(&mut self, host: NodeId, at: Boundary) -> Result<Vec<String>, ScriptError> {
        if let Some(style) = self
            .editables
            .typing
            .as_ref()
            .filter(|style| style.at == at)
        {
            return Ok(style.shells.clone());
        }
        let ancestors = self.inline_ancestors(host, at.node);
        ancestors
            .into_iter()
            .map(|node| {
                let copy = self.copy_shell(node)?;
                Ok(self.document.borrow().outer_html(copy))
            })
            .collect()
    }

    // puts the caret and the tree around it right after something was taken away there
    fn tidy(&mut self, host: NodeId, at: Boundary) -> Result<Boundary, ScriptError> {
        let mut at = at;
        let mut shells = Vec::new();
        let emptied = if self.is_text(at.node) {
            self.document.borrow().node_length(at.node) == 0
        } else {
            at.node != host && self.flow(at.node) == Flow::Inline && !self.holds_leaf(at.node)
        };
        if emptied {
            shells = self.shells(host, at)?;
            loop {
                let node = at.node;
                at = self.before(node);
                self.remove_node(node)?;
                if at.node == host || self.flow(at.node) != Flow::Inline || self.holds_leaf(at.node)
                {
                    break;
                }
            }
        }
        let after = self.neighbor(host, at, true);
        if self.starts_line(host, at) && self.ends_line(host, at) {
            if after.crossed || after.leaf.is_none() {
                let line_break = self.new_element("br");
                at = self.beside(at);
                self.insert_at(at, line_break)?;
            }
        } else if !self.is_text(at.node) {
            let previous = at
                .offset
                .checked_sub(1)
                .and_then(|index| self.child_at(at.node, index))
                .filter(|&node| self.is_text(node));
            let next = self
                .child_at(at.node, at.offset)
                .filter(|&node| self.is_text(node));
            if let Some(node) = previous {
                at = Boundary {
                    node,
                    offset: self.document.borrow().node_length(node),
                };
            } else if let Some(node) = next {
                at = Boundary { node, offset: 0 };
            }
        }
        self.keep_spaces(host, at);
        if !shells.is_empty() {
            self.editables.typing = Some(TypingStyle { at, shells });
        }
        Ok(at)
    }

    // a space next to the caret that would not show becomes one that does
    fn keep_spaces(&mut self, host: NodeId, at: Boundary) {
        if !self.is_text(at.node) || !self.collapses(at.node) {
            return;
        }
        let units = self.units(at.node);
        let (node, offset) = (at.node, at.offset);
        let hold = |runtime: &Self, offset: usize| {
            runtime
                .document
                .borrow_mut()
                .replace_data(node, offset, 1, "\u{a0}");
        };
        let mut held = false;
        if offset > 0 && units[offset - 1] == SPACE {
            let shows = match units.get(offset) {
                Some(&next) => !is_space(next),
                None => self.goes_on(host, at, true),
            };
            if !shows {
                hold(self, offset - 1);
                held = true;
            }
        }
        if units.get(offset) == Some(&SPACE) {
            let shows = match offset.checked_sub(1) {
                Some(previous) => held || !is_space(units[previous]),
                None => self.goes_on(host, at, false),
            };
            if !shows {
                hold(self, offset);
            }
        }
    }

    // whether the line goes on past a text with something other than a space
    fn goes_on(&mut self, host: NodeId, at: Boundary, forward: bool) -> bool {
        match self.neighbor(host, at, forward) {
            Neighbor {
                leaf: Some((node, flow)),
                crossed: false,
            } => match flow {
                Flow::Text => {
                    let units = self.units(node);
                    let edge = if forward { units.first() } else { units.last() };
                    edge.is_some_and(|&unit| !is_space(unit))
                }
                flow => flow == Flow::Atom,
            },
            _ => false,
        }
    }

    fn removal(&mut self, host: NodeId, caret: Boundary, forward: bool, word: bool) -> Removal {
        let mut caret = caret;
        loop {
            let next = self.neighbor(host, caret, forward);
            if self.is_text(caret.node) {
                let units = self.units(caret.node);
                let collapses = self.collapses(caret.node);
                let side = if forward {
                    &units[caret.offset..]
                } else {
                    &units[..caret.offset]
                };
                let shows = !side.is_empty()
                    && (!collapses
                        || !is_blank(side)
                        || (!next.crossed
                            && next.leaf.is_some_and(|(_, flow)| flow != Flow::Break)));
                if shows {
                    let mut to = match (forward, word) {
                        (true, true) => next_word_boundary(&units, caret.offset),
                        (true, false) => next_grapheme_boundary(&units, caret.offset),
                        (false, true) => previous_word_boundary(&units, caret.offset),
                        (false, false) => previous_grapheme_boundary(&units, caret.offset),
                    };
                    if collapses && forward && is_space(units[to - 1]) {
                        while units.get(to).is_some_and(|&unit| is_space(unit)) {
                            to += 1;
                        }
                    } else if collapses && !forward && is_space(units[to]) {
                        while to > 0 && is_space(units[to - 1]) {
                            to -= 1;
                        }
                    }
                    let (start, end) = (caret.offset.min(to), caret.offset.max(to));
                    let at = |offset| Boundary {
                        node: caret.node,
                        offset,
                    };
                    return Removal::Range(LiveRange {
                        start: at(start),
                        end: at(end),
                    });
                }
            }
            let next = match next {
                Neighbor {
                    leaf: Some((node, Flow::Break)),
                    crossed: false,
                } if forward && self.is_placeholder(host, node) => {
                    let from = self.after(node);
                    self.neighbor(host, from, true)
                }
                next => next,
            };
            let Some(leaf) = next.leaf else {
                let block = self.block_of(host, caret.node);
                let blank = self.starts_line(host, caret) && self.ends_line(host, caret);
                return if blank && !forward && block != self.enclosure(host, block) {
                    Removal::Block(block)
                } else {
                    Removal::Nothing
                };
            };
            if !next.crossed {
                if leaf.1 != Flow::Text {
                    return Removal::Range(self.around(leaf.0));
                }
                caret = Boundary {
                    node: leaf.0,
                    offset: if forward {
                        0
                    } else {
                        self.document.borrow().node_length(leaf.0)
                    },
                };
                continue;
            }
            if self.enclosure(host, leaf.0) != self.enclosure(host, caret.node) {
                return Removal::Nothing;
            }
            let mut other = self.leaf_edge(leaf, !forward);
            if !forward
                && leaf.1 == Flow::Break
                && let Neighbor {
                    leaf: Some(before),
                    crossed: false,
                } = self.neighbor(host, other, false)
                && before.1 != Flow::Break
            {
                other = self.leaf_edge(before, true);
            }
            return if forward {
                Removal::Merge {
                    upper: caret,
                    lower: other,
                }
            } else {
                Removal::Merge {
                    upper: other,
                    lower: caret,
                }
            };
        }
    }

    // what getTargetRanges reports a removal to cover
    fn removal_range(&mut self, host: NodeId, caret: Boundary, removal: &Removal) -> LiveRange {
        match *removal {
            Removal::Range(range) => range,
            Removal::Merge { upper, lower } => {
                let block = self.block_of(host, lower.node);
                let end = if block == host {
                    let mut top = lower.node;
                    while top != host && self.parent_of(top) != host {
                        top = self.parent_of(top);
                    }
                    if top == host { lower } else { self.before(top) }
                } else {
                    Boundary {
                        node: block,
                        offset: 0,
                    }
                };
                LiveRange { start: upper, end }
            }
            Removal::Nothing | Removal::Block(_) => LiveRange::collapsed(caret),
        }
    }

    // brings the line at lower up to the end of the one at upper
    fn merge(
        &mut self,
        host: NodeId,
        upper: Boundary,
        lower: Boundary,
        keep_upper: bool,
    ) -> Result<Boundary, ScriptError> {
        if !keep_upper && self.starts_line(host, upper) && self.ends_line(host, upper) {
            let block = self.block_of(host, upper.node);
            if let Some(line_break) = self.placeholder_after(host, upper) {
                self.remove_node(line_break)?;
            }
            self.prune(host, block)?;
            return Ok(lower);
        }
        let from = self.block_of(host, lower.node);
        let lower_text = self.is_text(lower.node).then_some(lower.node);
        let mut first = lower;
        while first.node != from {
            first = self.before(first.node);
        }
        let mut line = Vec::new();
        let rest = self.document.borrow().children(from)[first.offset..].to_vec();
        for node in rest {
            match self.flow(node) {
                Flow::Block => break,
                Flow::Break => {
                    self.remove_node(node)?;
                    break;
                }
                _ => line.push(node),
            }
        }
        if let Some(line_break) = self.placeholder_after(host, upper) {
            self.remove_node(line_break)?;
        }
        let into = self.block_of(host, upper.node);
        let mut at = upper;
        if at.node != into {
            while self.parent_of(at.node) != into {
                at = self.after(at.node);
            }
            at = self.after(at.node);
        }
        let reference = self.child_at(at.node, at.offset);
        for node in line {
            self.insert_node(into, node, reference)?;
        }
        self.prune(host, from)?;
        let next = self.document.borrow().sibling(upper.node, true);
        if let Some(next) = next.filter(|_| self.is_text(upper.node))
            && lower_text == Some(next)
        {
            self.join_texts(upper.node, next)?;
        }
        Ok(upper)
    }

    fn join_texts(&mut self, first: NodeId, second: NodeId) -> Result<(), ScriptError> {
        let (length, data) = {
            let document = self.document.borrow();
            (
                document.node_length(first),
                document.text(second).unwrap_or_default().to_string(),
            )
        };
        self.document
            .borrow_mut()
            .replace_data(first, length, 0, &data);
        self.remove_node(second)
    }

    // the selection from the first thing in it to the last
    fn trimmed(&mut self, host: NodeId, range: LiveRange) -> LiveRange {
        let mut range = range;
        if !self.is_text(range.start.node)
            && let Some(leaf) = self.neighbor(host, range.start, true).leaf
        {
            range.start = self.leaf_edge(leaf, false);
        }
        if !self.is_text(range.end.node)
            && let Some(leaf) = self.neighbor(host, range.end, false).leaf
        {
            range.end = match leaf {
                (node, Flow::Break) => self.after(node),
                leaf => self.leaf_edge(leaf, true),
            };
        }
        let positions = (
            self.boundary_position(range.start),
            self.boundary_position(range.end),
        );
        if matches!(positions, (Some(start), Some(end)) if start > end) {
            range.end = range.start;
        }
        range
    }

    fn delete_range(&mut self, host: NodeId, range: LiveRange) -> Result<Boundary, ScriptError> {
        let LiveRange { start, end } = self.trimmed(host, range);
        if start == end {
            return Ok(start);
        }
        let (upper, lower) = (
            self.block_of(host, start.node),
            self.block_of(host, end.node),
        );
        let apart =
            upper != lower && self.enclosure(host, start.node) == self.enclosure(host, end.node);
        let record = self.new_range(LiveRange { start, end });
        self.delete_range_contents(&record)?;
        let kept = {
            let document = self.document.borrow();
            document.is_inclusive_ancestor(host, end.node)
        };
        let at = if apart && kept {
            let lower = if self.is_text(end.node) {
                Boundary {
                    node: end.node,
                    offset: 0,
                }
            } else {
                record.get().end
            };
            self.merge(host, start, lower, true)?
        } else {
            start
        };
        let end_parent = kept
            .then(|| self.parent_of(end.node))
            .filter(|&parent| end.node != start.node && self.is_text(end.node) && parent != host);
        if let Some(parent) = end_parent
            && self.document.borrow().node_length(end.node) == 0
        {
            self.remove_node(end.node)?;
            if self.flow(parent) == Flow::Inline
                && !self
                    .document
                    .borrow()
                    .is_inclusive_ancestor(parent, at.node)
            {
                self.prune(host, parent)?;
            }
        }
        self.tidy(host, at)
    }

    fn delete_step(
        &mut self,
        host: NodeId,
        caret: Boundary,
        removal: Removal,
    ) -> Result<Option<Boundary>, ScriptError> {
        let at = match removal {
            Removal::Nothing => return Ok(None),
            Removal::Range(range) => {
                let record = self.new_range(range);
                self.delete_range_contents(&record)?;
                range.start
            }
            Removal::Merge { upper, lower } => self.merge(host, upper, lower, false)?,
            Removal::Block(block) => {
                let at = self.before(block);
                if let Some(line_break) = self.placeholder_after(host, caret) {
                    self.remove_node(line_break)?;
                }
                self.prune(host, block)?;
                let at = if self.document.borrow().is_inclusive_ancestor(host, at.node) {
                    at
                } else {
                    Boundary {
                        node: host,
                        offset: 0,
                    }
                };
                return Ok(Some(self.settle(host, at)));
            }
        };
        self.tidy(host, at).map(Some)
    }

    fn type_at(
        &mut self,
        host: NodeId,
        caret: Boundary,
        text: &str,
    ) -> Result<Boundary, ScriptError> {
        let mut at = caret;
        let shells = self
            .editables
            .typing
            .take()
            .filter(|style| style.at == caret)
            .map(|style| style.shells);
        if self.starts_line(host, at)
            && let Some(line_break) = self.placeholder_after(host, at)
        {
            self.remove_node(line_break)?;
        }
        if let Some(shells) = shells {
            let block = self.block_of(host, at.node);
            at = self.split_to(at, block)?;
            for shell in shells {
                let fragment = self.parse_fragment(&shell)?;
                let Some(node) = self.child_at(fragment, 0) else {
                    continue;
                };
                self.insert_at(at, node)?;
                at = Boundary { node, offset: 0 };
            }
        }
        if !self.is_text(at.node) {
            let previous = at
                .offset
                .checked_sub(1)
                .and_then(|index| self.child_at(at.node, index))
                .filter(|&node| self.is_text(node));
            let next = self
                .child_at(at.node, at.offset)
                .filter(|&node| self.is_text(node));
            at = if let Some(node) = previous {
                Boundary {
                    node,
                    offset: self.document.borrow().node_length(node),
                }
            } else {
                let node = match next {
                    Some(node) => node,
                    None => {
                        let node = self.document.borrow_mut().create_text("");
                        self.insert_at(at, node)?;
                        node
                    }
                };
                Boundary { node, offset: 0 }
            };
        }
        let units = self.units(at.node);
        let collapses = self.collapses(at.node);
        // the line end that only held an empty last line open goes once the line has text
        let held_open = !collapses
            && units[at.offset..] == [NEWLINE]
            && units[..at.offset]
                .last()
                .is_none_or(|&unit| unit == NEWLINE)
            && !text.ends_with('\n');
        if collapses
            && !text.starts_with(' ')
            && at.offset >= 2
            && units[at.offset - 1] == NBSP
            && units[at.offset - 2] != SPACE
        {
            self.document
                .borrow_mut()
                .replace_data(at.node, at.offset - 1, 1, " ");
        }
        // keep leading and repeated spaces visible when a paste inserts a whole line at once
        let protected;
        let text = if collapses && (text.starts_with(' ') || text.contains("  ")) {
            let mut space = text.starts_with(' ')
                && match at.offset.checked_sub(1) {
                    Some(index) => is_space(units[index]),
                    None => !self.goes_on(host, at, false),
                };
            protected = text
                .chars()
                .map(|ch| {
                    let ch = if space && ch == ' ' { '\u{a0}' } else { ch };
                    space = ch == ' ';
                    ch
                })
                .collect::<String>();
            protected.as_str()
        } else {
            text
        };
        self.document
            .borrow_mut()
            .replace_data(at.node, at.offset, usize::from(held_open), text);
        at.offset += text.encode_utf16().count();
        self.keep_spaces(host, at);
        Ok(at)
    }

    fn insert_lines(
        &mut self,
        host: NodeId,
        plain: bool,
        caret: Boundary,
        text: &str,
    ) -> Result<Boundary, ScriptError> {
        let mut at = caret;
        let raw = !self.collapses(at.node);
        for (index, line) in text.split('\n').enumerate() {
            if index > 0 {
                at = if raw {
                    self.break_line(host, at)?
                } else {
                    self.split_paragraph(host, plain, at)?
                };
            }
            if !line.is_empty() {
                at = self.type_at(host, at, line)?;
            }
        }
        Ok(at)
    }

    fn break_line(&mut self, host: NodeId, at: Boundary) -> Result<Boundary, ScriptError> {
        let ends = self.ends_line(host, at);
        if !self.collapses(at.node) {
            let held = self.placeholder_after(host, at).is_some();
            let mut at = self.type_at(host, at, if ends && !held { "\n\n" } else { "\n" })?;
            if ends && !held {
                at.offset -= 1;
            }
            return Ok(at);
        }
        let held = self.placeholder_after(host, at).is_some();
        let at = self.beside(at);
        let line_break = self.new_element("br");
        self.insert_at(at, line_break)?;
        let at = self.after(line_break);
        if ends && !held {
            let holder = self.new_element("br");
            self.insert_at(at, holder)?;
        }
        Ok(match self.child_at(at.node, at.offset) {
            Some(node) if self.is_text(node) => Boundary { node, offset: 0 },
            _ => at,
        })
    }

    fn first_place(&mut self, block: NodeId) -> Boundary {
        let start = Boundary {
            node: block,
            offset: 0,
        };
        match self.neighbor(block, start, true).leaf {
            Some(leaf) => self.leaf_edge(leaf, false),
            None => start,
        }
    }

    fn empty_block(&mut self, name: &str) -> Result<NodeId, ScriptError> {
        let block = self.new_element(name);
        let line_break = self.new_element("br");
        self.insert_node(block, line_break, None)?;
        Ok(block)
    }

    fn split_paragraph(
        &mut self,
        host: NodeId,
        plain: bool,
        caret: Boundary,
    ) -> Result<Boundary, ScriptError> {
        if plain || self.flow(host) == Flow::Inline {
            return self.break_line(host, caret);
        }
        let block = self.block_of(host, caret.node);
        let starts = self.starts_line(host, caret);
        let ends = self.ends_line(host, caret);
        if block == self.enclosure(host, block) {
            return self.split_bare_line(host, block, caret, starts, ends);
        }
        if starts && ends && self.has_tag(block, &["li"]) {
            return self.leave_list(host, block);
        }
        let shells = self.shells(host, caret)?;
        let opens = starts && {
            let before = self.neighbor(block, caret, false);
            before.leaf.is_none()
        };
        if opens && !ends {
            let above = self.copy_shell(block)?;
            let line_break = self.new_element("br");
            self.insert_node(above, line_break, None)?;
            let at = self.before(block);
            self.insert_at(at, above)?;
            return Ok(caret);
        }
        let at = self.split_to(caret, block)?;
        let holder = self.placeholder_after(host, at);
        let tail = self.neighbor(block, holder.map_or(at, |node| self.after(node)), true);
        let heading = self.has_tag(block, &["h1", "h2", "h3", "h4", "h5", "h6"]);
        let below = if heading && ends && tail.leaf.is_none() {
            self.new_element(self.editables.paragraph())
        } else {
            self.copy_shell(block)?
        };
        self.move_children(block, at.offset, below)?;
        if ends && holder.is_none() {
            let line_break = self.new_element("br");
            let first = self.child_at(below, 0);
            self.insert_node(below, line_break, first)?;
        }
        let next = self.after(block);
        self.insert_at(next, below)?;
        if !self.holds_leaf(block) {
            let line_break = self.new_element("br");
            self.insert_node(block, line_break, None)?;
        }
        let at = self.first_place(below);
        if ends && !shells.is_empty() {
            self.editables.typing = Some(TypingStyle { at, shells });
        }
        Ok(at)
    }

    // the first line of a host stays bare text and those after it get a div each
    fn split_bare_line(
        &mut self,
        host: NodeId,
        block: NodeId,
        caret: Boundary,
        starts: bool,
        ends: bool,
    ) -> Result<Boundary, ScriptError> {
        if starts && !ends {
            let above = self.empty_block(self.editables.paragraph())?;
            let mut top = self.beside(caret);
            while top.node != block {
                top = self.before(top.node);
            }
            self.insert_at(top, above)?;
            return Ok(caret);
        }
        let shells = self.shells(host, caret)?;
        let mut at = self.split_to(caret, block)?;
        if let Some(line_break) = self.placeholder_after(host, at) {
            self.remove_node(line_break)?;
        }
        if starts {
            let above = self.empty_block(self.editables.paragraph())?;
            self.insert_at(at, above)?;
            at.offset += 1;
        }
        let rest = self.document.borrow().children(block)[at.offset..].to_vec();
        let below = self.new_element(self.editables.paragraph());
        if !ends {
            for node in rest {
                match self.flow(node) {
                    Flow::Block => break,
                    Flow::Break => {
                        self.remove_node(node)?;
                        break;
                    }
                    _ => {
                        self.insert_node(below, node, None)?;
                    }
                }
            }
        } else {
            let line_break = self.new_element("br");
            self.insert_node(below, line_break, None)?;
        }
        self.insert_at(at, below)?;
        let at = self.first_place(below);
        if ends && !shells.is_empty() {
            self.editables.typing = Some(TypingStyle { at, shells });
        }
        Ok(at)
    }

    // Enter on an empty item ends its list there
    fn leave_list(&mut self, host: NodeId, item: NodeId) -> Result<Boundary, ScriptError> {
        let list = self.parent_of(item);
        if list == host {
            return Ok(self.first_place(item));
        }
        let outer = self.parent_of(list);
        let nested = outer != host && self.has_tag(outer, &["li"]);
        let next = self.after(item);
        if self.holds_later(list, next.offset) {
            let rest = self.copy_shell(list)?;
            self.move_children(list, next.offset, rest)?;
            let after = self.after(list);
            self.insert_at(after, rest)?;
        }
        let block = self.empty_block(if nested {
            "li"
        } else {
            self.editables.paragraph()
        })?;
        let after = self.after(if nested { outer } else { list });
        self.insert_at(after, block)?;
        self.remove_node(item)?;
        self.prune(host, list)?;
        Ok(self.first_place(block))
    }

    fn holds_later(&mut self, node: NodeId, offset: usize) -> bool {
        self.neighbor(node, Boundary { node, offset }, true)
            .leaf
            .is_some()
    }

    fn insert_markup(
        &mut self,
        host: NodeId,
        caret: Boundary,
        source: &str,
    ) -> Result<Boundary, ScriptError> {
        let fragment = self.parse_fragment(source)?;
        let nodes = self.document.borrow().children(fragment).to_vec();
        let Some(&last) = nodes.last() else {
            return Ok(caret);
        };
        let mut at = self.beside(caret);
        let blank = self.starts_line(host, at) && self.ends_line(host, at);
        let holder = self.placeholder_after(host, at).filter(|_| blank);
        self.insert_at(at, fragment)?;
        let blocks = nodes
            .iter()
            .any(|&node| self.flow(node) == Flow::Block || self.has_tag(node, &["hr"]));
        let block = self.block_of(host, at.node);
        if let Some(holder) = holder {
            self.remove_node(holder)?;
        }
        if blocks && block != self.enclosure(host, block) && !self.has_tag(block, &["li"]) {
            // blocks do not go inside a paragraph, so it ends before them and goes on after
            let start = self.before(nodes[0]);
            at = self.split_to(start, self.parent_of(block))?;
            for node in &nodes {
                self.insert_at(at, *node)?;
                at = self.after(*node);
            }
            let next = self.child_at(at.node, at.offset);
            self.prune(host, block)?;
            if let Some(next) = next {
                self.prune(host, next)?;
            }
        }
        let end = self.after(last);
        Ok(match self.neighbor(host, end, false).leaf {
            Some(leaf) if leaf.1 != Flow::Break => self.leaf_edge(leaf, true),
            _ => end,
        })
    }

    // the texts a range covers, split so that each is covered whole
    fn covered_texts(&mut self, host: NodeId, range: LiveRange) -> Vec<NodeId> {
        let LiveRange { mut start, mut end } = self.trimmed(host, range);
        if self.is_text(end.node) && end.offset < self.document.borrow().node_length(end.node) {
            self.document.borrow_mut().split_text(end.node, end.offset);
        }
        if self.is_text(start.node) && start.offset > 0 {
            let rest = self
                .document
                .borrow_mut()
                .split_text(start.node, start.offset);
            if let Some(rest) = rest {
                if end.node == start.node {
                    end = Boundary {
                        node: rest,
                        offset: end.offset - start.offset,
                    };
                }
                start = Boundary {
                    node: rest,
                    offset: 0,
                };
            }
        }
        self.touched_texts(host, LiveRange { start, end })
    }

    fn touched_texts(&mut self, host: NodeId, range: LiveRange) -> Vec<NodeId> {
        let texts = {
            let document = self.document.borrow();
            document
                .descendants(host)
                .filter(|&node| document.is_text(node) && document.node_length(node) > 0)
                .collect::<Vec<_>>()
        };
        let mut covered = Vec::new();
        for node in texts {
            let length = self.document.borrow().node_length(node);
            let inside = if node == range.start.node || node == range.end.node {
                (node != range.start.node || range.start.offset < length)
                    && (node != range.end.node || range.end.offset > 0)
            } else {
                self.contained(node, range)
            };
            if inside && (!is_blank(&self.units(node)) || !self.is_between_blocks(host, node)) {
                covered.push(node);
            }
        }
        covered
    }

    fn is_between_blocks(&mut self, host: NodeId, node: NodeId) -> bool {
        let at = Boundary { node, offset: 0 };
        let (before, after) = (
            self.neighbor(host, at, false),
            self.neighbor(host, at, true),
        );
        before.crossed || after.crossed || before.leaf.is_none() || after.leaf.is_none()
    }

    fn tagged_ancestor(&self, host: NodeId, node: NodeId, tags: &[&str]) -> Option<NodeId> {
        let document = self.document.borrow();
        document
            .ancestors(node)
            .take_while(|&ancestor| ancestor != host)
            .find(|&ancestor| self.has_tag(ancestor, tags))
    }

    // takes a node out of every tagged element around it, leaving its neighbours in theirs
    fn untag(&mut self, host: NodeId, node: NodeId, tags: &[&str]) -> Result<(), ScriptError> {
        while let Some(tagged) = self.tagged_ancestor(host, node, tags) {
            let parent = self.parent_of(tagged);
            let alone = self.isolate(node, node, parent)?;
            self.unwrap(alone)?;
        }
        Ok(())
    }

    fn wrap(&mut self, texts: &[NodeId], shell: &str) -> Result<(), ScriptError> {
        let mut wrapper = None;
        for &text in texts {
            let previous = self.document.borrow().sibling(text, false);
            let into = match wrapper.filter(|&wrapper| previous == Some(wrapper)) {
                Some(wrapper) => wrapper,
                None => {
                    let fragment = self.parse_fragment(shell)?;
                    let Some(node) = self.child_at(fragment, 0) else {
                        return Ok(());
                    };
                    let at = self.before(text);
                    self.insert_at(at, node)?;
                    node
                }
            };
            self.insert_node(into, text, None)?;
            wrapper = Some(into);
        }
        Ok(())
    }

    fn format_texts(
        &mut self,
        host: NodeId,
        range: LiveRange,
        edit: &Edit,
    ) -> Result<Option<LiveRange>, ScriptError> {
        let texts = self.covered_texts(host, range);
        let (Some(&first), Some(&last)) = (texts.first(), texts.last()) else {
            return Ok(None);
        };
        match edit {
            Edit::Toggle(format) => self.toggle_format(host, &texts, format)?,
            Edit::Look(look) => self.restyle(host, &texts, look)?,
            Edit::Link(address) => {
                for &text in &texts {
                    self.untag(host, text, LINK_TAGS)?;
                }
                let link = self.new_element("a");
                self.document
                    .borrow_mut()
                    .set_attribute(link, "href", address.clone());
                let shell = self.document.borrow().outer_html(link);
                self.wrap(&texts, &shell)?;
            }
            Edit::Unlink => {
                for &text in &texts {
                    self.untag(host, text, LINK_TAGS)?;
                }
            }
            _ => self.clear_looks(host, &texts)?,
        }
        Ok(Some(LiveRange {
            start: Boundary {
                node: first,
                offset: 0,
            },
            end: Boundary {
                node: last,
                offset: self.document.borrow().node_length(last),
            },
        }))
    }

    fn commanded_range(&mut self) -> Option<(NodeId, LiveRange)> {
        let (host, _) = self.selected_host()?;
        Some((host, self.host_range(host)?))
    }

    fn apply_edit(
        &mut self,
        (host, plain): (NodeId, bool),
        range: LiveRange,
        edit: Edit,
    ) -> Result<Option<LiveRange>, ScriptError> {
        let collapsed = range.start == range.end;
        match edit {
            _ if edit.reshapes() && plain => return Ok(None),
            Edit::Look(ref look) if look.is_empty() => return Ok(Some(range)),
            Edit::Look(_) => return self.format_texts(host, range, &edit),
            _ if edit.reshapes() => return self.edit_lines(host, range, &edit).map(Some),
            _ => {}
        }
        if let Edit::Toggle(_) | Edit::Link(_) | Edit::Unlink | Edit::ClearFormats = edit {
            return if collapsed || plain {
                Ok(None)
            } else {
                self.format_texts(host, range, &edit)
            };
        }
        if collapsed && let Edit::Delete { forward, word } = edit {
            let removal = self.removal(host, range.start, forward, word);
            let at = self.delete_step(host, range.start, removal)?;
            return Ok(at.map(LiveRange::collapsed));
        }
        let at = if collapsed {
            range.start
        } else {
            self.delete_range(host, range)?
        };
        let at = match edit {
            Edit::Text(text) => self.insert_lines(host, plain, at, &text)?,
            Edit::Paragraph => self.split_paragraph(host, plain, at)?,
            Edit::LineBreak => self.break_line(host, at)?,
            Edit::Html(source) => self.insert_markup(host, at, &source)?,
            _ => at,
        };
        Ok(Some(LiveRange::collapsed(at)))
    }

    fn host_range(&mut self, host: NodeId) -> Option<LiveRange> {
        let range = self.selection_of(host).range()?.get();
        Some(if range.start == range.end {
            LiveRange::collapsed(self.settle(host, range.start))
        } else {
            range
        })
    }

    // beforeinput with the ranges an edit is about to change; true when the page took it over
    fn refuses_input(
        &mut self,
        (host, plain): (NodeId, bool),
        input_type: &'static str,
        (data, moved): (&str, Option<&str>),
        range: Option<LiveRange>,
    ) -> Result<bool, ScriptError> {
        let ranges = match range.filter(|_| !plain) {
            Some(range) => vec![self.static_range(range)],
            None => Vec::new(),
        };
        let fields = HostEventFields {
            data: data.to_string(),
            input_type,
            ranges,
            value: moved.map(transfer::text_transfer),
            ..HostEventFields::default()
        };
        let asked = self.fire(ListenerTarget::Node(host), "beforeinput", fields)?;
        self.drain_microtasks()?;
        Ok(asked.default_prevented || self.selected_host() != Some((host, plain)))
    }

    // makes one edit where the selection is; an edit a script asked for sends no beforeinput
    pub(super) fn edit_host(
        &mut self,
        edit: Edit,
        input_type: &'static str,
        data: &str,
        by_user: bool,
    ) -> Result<bool, ScriptError> {
        let Some(target) = self.selected_host() else {
            return Ok(false);
        };
        let host = target.0;
        let Some(range) = self.host_range(host) else {
            return Ok(false);
        };
        // pasted and dropped text reaches the page as a data transfer
        let moved = match &edit {
            Edit::Text(text) if matches!(input_type, "insertFromPaste" | "insertFromDrop") => {
                Some(text.clone())
            }
            _ => None,
        };
        if by_user {
            let covered = match edit {
                Edit::Delete { forward, word } if range.start == range.end => {
                    let removal = self.removal(host, range.start, forward, word);
                    self.removal_range(host, range.start, &removal)
                }
                _ if range.start == range.end => range,
                _ => self.trimmed(host, range),
            };
            if self.refuses_input(target, input_type, (data, moved.as_deref()), Some(covered))? {
                return Ok(true);
            }
        }
        let Some(range) = self.host_range(host) else {
            return Ok(true);
        };
        if range.start == range.end
            && let Edit::Toggle(_) | Edit::Look(_) = edit
        {
            if !target.1 {
                match &edit {
                    Edit::Toggle(format) => {
                        self.toggle_typing_format(host, range.start, format)?;
                    }
                    Edit::Look(look) if !look.is_empty() => {
                        self.set_typing_look(host, range.start, look)?;
                    }
                    _ => {}
                }
                self.set_host_selection(range.start, range.start);
            }
            return Ok(true);
        }
        let composing = input_type == "insertCompositionText"
            && self.composition.as_ref().is_some_and(|text| text.end > 0);
        let typing = range.start == range.end
            && matches!(
                input_type,
                "insertText" | "deleteContentBackward" | "deleteContentForward"
            );
        let continues = (typing || composing)
            && self
                .editables
                .histories
                .get(&host)
                .is_some_and(|history| history.last == Some((input_type, range.end)));
        let before = (!continues).then(|| self.host_state(host));
        let reshapes = edit.reshapes();
        let Some(selected) = self.apply_edit(target, range, edit)? else {
            return Ok(true);
        };
        self.set_host_selection(selected.start, selected.end);
        let unchanged = reshapes
            && before
                .as_ref()
                .is_some_and(|before| before.html == self.host_state(host).html);
        if !unchanged {
            self.remember_edit(host, before, input_type, selected.end);
        }
        let fields = HostEventFields {
            data: data.to_string(),
            input_type,
            value: moved.as_deref().map(transfer::text_transfer),
            ..HostEventFields::default()
        };
        self.fire(ListenerTarget::Node(host), "input", fields)?;
        self.drain_microtasks()?;
        self.reveal_host_caret();
        Ok(true)
    }

    fn remember_edit(
        &mut self,
        host: NodeId,
        before: Option<HostState>,
        input_type: &'static str,
        caret: Boundary,
    ) {
        let history = self.editables.histories.entry(host).or_default();
        if let Some(before) = before {
            history.undo.push(before);
            let mut bytes = 0;
            let kept = history
                .undo
                .iter()
                .rev()
                .take(UNDO_STEPS)
                .take_while(|state| {
                    bytes += state.html.len();
                    bytes <= UNDO_BYTES
                })
                .count()
                .max(1);
            history.undo.drain(..history.undo.len() - kept);
        }
        history.redo.clear();
        history.last = Some((input_type, caret));
    }

    fn host_state(&self, host: NodeId) -> HostState {
        let (anchor, focus) = self.selection_of(host).anchor_focus().unwrap_or_else(|| {
            let start = Boundary {
                node: host,
                offset: 0,
            };
            (start, start)
        });
        HostState {
            html: self.document.borrow().inner_html(host),
            anchor: self.path_to(host, anchor),
            focus: self.path_to(host, focus),
        }
    }

    // a boundary by position, with texts next to each other counted as the one text they
    // are once the markup is read back
    fn path_to(&self, host: NodeId, at: Boundary) -> Vec<usize> {
        let document = self.document.borrow();
        let groups = |parent: NodeId, end: usize| {
            let mut count = 0;
            let mut in_text = false;
            for &child in &document.children(parent)[..end] {
                if document.is_text(child) {
                    if document.node_length(child) == 0 {
                        continue;
                    }
                    count += usize::from(!in_text);
                    in_text = true;
                } else {
                    count += 1;
                    in_text = false;
                }
            }
            (count, in_text)
        };
        let mut path = Vec::new();
        let mut node = at.node;
        if document.is_text(node) {
            let parent = document.parent(node).unwrap_or(host);
            let index = document.index_in_parent(node).unwrap_or(0);
            let earlier = document.children(parent)[..index]
                .iter()
                .rev()
                .take_while(|&&sibling| document.is_text(sibling))
                .map(|&sibling| document.node_length(sibling))
                .sum::<usize>();
            path.push(earlier + at.offset);
            let (count, in_text) = groups(parent, index);
            path.push(count - usize::from(in_text));
            node = parent;
        } else {
            path.push(groups(node, at.offset.min(document.children(node).len())).0);
        }
        while node != host {
            let Some(parent) = document.parent(node) else {
                break;
            };
            path.push(groups(parent, document.index_in_parent(node).unwrap_or(0)).0);
            node = parent;
        }
        path.reverse();
        path
    }

    fn at_path(&self, host: NodeId, path: &[usize]) -> Boundary {
        let document = self.document.borrow();
        let mut node = host;
        let Some((&offset, steps)) = path.split_last() else {
            return Boundary {
                node: host,
                offset: 0,
            };
        };
        for (depth, &step) in steps.iter().enumerate() {
            let mut group = Vec::new();
            let mut index = 0;
            for &child in document.children(node) {
                let text = document.is_text(child);
                if text && document.node_length(child) == 0 {
                    continue;
                }
                let joins = text && group.last().is_some_and(|&last| document.is_text(last));
                if !joins && !group.is_empty() {
                    if index == step {
                        break;
                    }
                    index += 1;
                    group.clear();
                }
                group.push(child);
            }
            if index != step || group.is_empty() {
                return Boundary { node, offset: 0 };
            }
            if depth + 1 == steps.len() && document.is_text(group[0]) {
                let mut offset = offset;
                for (position, &text) in group.iter().enumerate() {
                    let length = document.node_length(text);
                    if offset <= length || position + 1 == group.len() {
                        return Boundary {
                            node: text,
                            offset: offset.min(length),
                        };
                    }
                    offset -= length;
                }
            }
            node = group[0];
        }
        Boundary {
            node,
            offset: offset.min(document.node_length(node)),
        }
    }

    // puts back an earlier state, leaving the children it shares with the present one alone
    fn restore_host(&mut self, host: NodeId, state: &HostState) -> Result<(), ScriptError> {
        let fragment = self.parse_fragment_in(host, &state.html)?;
        let (wanted, present, ahead, behind) = {
            let document = self.document.borrow();
            let wanted = document.children(fragment).to_vec();
            let present = document.children(host).to_vec();
            let same = |pair: &(&NodeId, &NodeId)| {
                document.outer_html(*pair.0) == document.outer_html(*pair.1)
            };
            let ahead = wanted.iter().zip(&present).take_while(same).count();
            let behind = wanted[ahead..]
                .iter()
                .rev()
                .zip(present[ahead..].iter().rev())
                .take_while(same)
                .count();
            (wanted, present, ahead, behind)
        };
        for &node in &present[ahead..present.len() - behind] {
            self.remove_node(node)?;
        }
        let reference = self.child_at(host, ahead);
        for &node in &wanted[ahead..wanted.len() - behind] {
            self.insert_node(host, node, reference)?;
        }
        let (anchor, focus) = (
            self.at_path(host, &state.anchor),
            self.at_path(host, &state.focus),
        );
        self.set_host_selection(anchor, focus);
        Ok(())
    }

    pub(super) fn host_has_steps(&self, host: NodeId, redo: bool) -> bool {
        self.editables
            .histories
            .get(&host)
            .is_some_and(|history| !if redo { &history.redo } else { &history.undo }.is_empty())
    }

    pub(super) fn undo_host_edit(
        &mut self,
        redo: bool,
        by_user: bool,
    ) -> Result<bool, ScriptError> {
        let Some(target) = self.selected_host() else {
            return Ok(false);
        };
        let host = target.0;
        let input_type = if redo { "historyRedo" } else { "historyUndo" };
        if !self.host_has_steps(host, redo) {
            return Ok(false);
        }
        if by_user && self.refuses_input(target, input_type, ("", None), None)? {
            return Ok(true);
        }
        let now = self.host_state(host);
        let Some(history) = self.editables.histories.get_mut(&host) else {
            return Ok(true);
        };
        let (from, to) = if redo {
            (&mut history.redo, &mut history.undo)
        } else {
            (&mut history.undo, &mut history.redo)
        };
        let Some(state) = from.pop() else {
            return Ok(true);
        };
        to.push(now);
        history.last = None;
        self.editables.typing = None;
        self.restore_host(host, &state)?;
        self.fire_input_event(host, "input", input_type, "")?;
        self.drain_microtasks()?;
        Ok(true)
    }

    pub(crate) fn select_host_contents(&mut self, host: NodeId) {
        let start = self.first_place(host);
        let end = self.last_place(host);
        self.set_host_selection(start, end);
    }

    fn last_place(&mut self, host: NodeId) -> Boundary {
        let end = Boundary {
            node: host,
            offset: self.document.borrow().node_length(host),
        };
        match self.neighbor(host, end, false).leaf {
            Some(leaf) => self.leaf_edge(leaf, true),
            None => end,
        }
    }

    // a key that edits or formats; true once the host has dealt with it
    pub(super) fn press_host_key(
        &mut self,
        host: NodeId,
        key: &str,
        modifiers: KeyModifiers,
    ) -> Result<bool, ScriptError> {
        let command = modifiers.control || modifiers.meta;
        let letter = key.to_ascii_lowercase();
        if command && !modifiers.alt {
            let format = match letter.as_str() {
                "z" => return self.undo_host_edit(modifiers.shift, true),
                "y" => return self.undo_host_edit(true, true),
                "a" => {
                    if self.starts_selection(host)? {
                        self.select_host_contents(host);
                    }
                    return Ok(true);
                }
                "x" => return self.copy_selection(true),
                "v" => return self.paste_into_host(),
                "b" => format_named("bold"),
                "i" => format_named("italic"),
                "u" => format_named("underline"),
                _ => None,
            };
            if let Some(format) = format {
                return self.edit_host(Edit::Toggle(format), format.input_type, "", true);
            }
        }
        let to_edge = modifiers.meta && cfg!(target_os = "macos");
        match key {
            // cmd with an arrow goes to the edge on macos
            "ArrowLeft" | "ArrowRight" if to_edge && !modifiers.alt => {
                let key = if key == "ArrowLeft" { "Home" } else { "End" };
                let line = KeyModifiers {
                    meta: false,
                    ..modifiers
                };
                self.move_host_caret(host, key, line)
            }
            "ArrowLeft" | "ArrowRight" if !modifiers.alt || word_modifier(modifiers) => {
                self.step_host_caret(host, key == "ArrowRight", modifiers)
            }
            "ArrowUp" | "ArrowDown" | "Home" | "End" if !modifiers.alt => {
                self.move_host_caret(host, key, modifiers)
            }
            "Enter" if modifiers.shift => {
                self.edit_host(Edit::LineBreak, "insertLineBreak", "", true)
            }
            "Enter" if !command => {
                let plain = self.selected_host().is_some_and(|(_, plain)| plain);
                if plain {
                    self.edit_host(Edit::LineBreak, "insertLineBreak", "", true)
                } else {
                    self.edit_host(Edit::Paragraph, "insertParagraph", "", true)
                }
            }
            "Backspace" | "Delete" => {
                let forward = key == "Delete";
                let bare = self
                    .selection
                    .range()
                    .is_some_and(|range| Self::is_collapsed(range.get()));
                let word = bare && word_modifier(modifiers);
                let input_type = match (forward, word) {
                    (false, false) => "deleteContentBackward",
                    (false, true) => "deleteWordBackward",
                    (true, false) => "deleteContentForward",
                    (true, true) => "deleteWordForward",
                };
                self.edit_host(Edit::Delete { forward, word }, input_type, "", true)
            }
            _ => Ok(false),
        }
    }

    // the left and right arrows, with shift to extend the selection
    fn step_host_caret(
        &mut self,
        host: NodeId,
        forward: bool,
        modifiers: KeyModifiers,
    ) -> Result<bool, ScriptError> {
        let Some((anchor, focus)) = self.selection_of(host).anchor_focus() else {
            return Ok(false);
        };
        if modifiers.shift && anchor == focus && !self.starts_selection(host)? {
            return Ok(true);
        }
        let Some(range) = self.host_range(host) else {
            return Ok(true);
        };
        self.editables.typing = None;
        if anchor != focus && !modifiers.shift {
            let covered = self.trimmed(host, range);
            let at = if forward { covered.end } else { covered.start };
            self.set_host_selection(at, at);
            return Ok(true);
        }
        let from = self.settle(host, focus);
        let to = self.step_caret(host, from, forward, word_modifier(modifiers));
        self.set_host_selection(if modifiers.shift { anchor } else { to }, to);
        Ok(true)
    }

    // the caret by lines, as the page is laid out now; past the first or last one it goes to
    // the edge of the text
    fn move_host_caret(
        &mut self,
        host: NodeId,
        key: &str,
        modifiers: KeyModifiers,
    ) -> Result<bool, ScriptError> {
        let Some((anchor, focus)) = self.selection_of(host).anchor_focus() else {
            return Ok(false);
        };
        if modifiers.shift && anchor == focus && !self.starts_selection(host)? {
            return Ok(true);
        }
        self.editables.typing = None;
        let down = matches!(key, "ArrowDown" | "End");
        let to_edge = modifiers.meta && cfg!(target_os = "macos");
        let by_line = key.starts_with("Arrow") && !to_edge;
        let at_edge = to_edge || (!by_line && modifiers.control);
        let mut x = None;
        let to = if by_line {
            let kept = self.kept_x(focus);
            let (to, kept) = self.step_line(host, focus, kept, down);
            x = kept;
            to
        } else if at_edge {
            self.edge_place(host, down)
        } else {
            self.line_edge(host, focus, down)
        };
        self.line_goal = x.map(|x| LineGoal {
            node: to.node,
            caret: to.offset,
            x,
        });
        self.set_host_selection(if modifiers.shift { anchor } else { to }, to);
        Ok(true)
    }

    // scrolls what the caret of the focused host is in until it shows
    pub(super) fn reveal_host_caret(&mut self) {
        let Some((_, node, offset)) = self.host_caret() else {
            return;
        };
        let caret = |runtime: &Self, node| {
            runtime
                .measure()
                .and_then(|measured| measured.layout.host_caret_rect(node, offset))
        };
        let rect = match self.frame_of_node(node) {
            Some(_) => self
                .in_frame(node, |runtime| caret(runtime, node))
                .flatten(),
            None => caret(self, node),
        };
        let Some(rect) = rect else {
            return;
        };
        let holders = {
            let document = self.document.borrow();
            std::iter::once(node)
                .chain(document.event_ancestors(node))
                .collect()
        };
        self.scroll_rect_into(rect, holders, ("nearest", "nearest"), Some(false));
    }

    // a drop puts its text in where it was let go
    pub(super) fn drop_in_host(
        &mut self,
        host: NodeId,
        at: Boundary,
        text: &str,
    ) -> Result<(), ScriptError> {
        self.focus_node(host)?;
        let at = self.settle(host, at);
        self.set_host_selection(at, at);
        self.type_into_host(text, "insertFromDrop", "")?;
        Ok(())
    }

    // puts an input method's text where its last text was; gives whether anything changed
    pub(super) fn compose_in_host(
        &mut self,
        composition: &TextComposition,
        text: &str,
    ) -> Result<bool, ScriptError> {
        let host = composition.node;
        if self.focused_host() != Some(host) || (composition.end == 0 && text.is_empty()) {
            return Ok(false);
        }
        if composition.end > 0
            && let Some((_, focus)) = self.selection_of(host).anchor_focus()
            && let Some(start) = focus.offset.checked_sub(composition.end)
        {
            self.set_host_selection(
                Boundary {
                    offset: start,
                    ..focus
                },
                focus,
            );
        }
        let edit = if text.is_empty() {
            Edit::Delete {
                forward: false,
                word: false,
            }
        } else {
            Edit::Text(text.to_string())
        };
        let edited = self.edit_host(edit, "insertCompositionText", text, true)?;
        self.composition = Some(TextComposition {
            node: host,
            start: 0,
            end: text.encode_utf16().count(),
        });
        Ok(edited)
    }

    fn clipboard_text(&mut self, range: LiveRange) -> String {
        if let Some(text) = self.in_frame(range.start.node, |runtime| runtime.clipboard_text(range))
        {
            return text;
        }
        let Some(layout) = self.measure_layout() else {
            return self.selected_text(range);
        };
        let document = self.document.borrow();
        let Some((start, end)) = document
            .boundary_text_position(range.start)
            .zip(document.boundary_text_position(range.end))
        else {
            return String::new();
        };
        // selecting a br alone spans no characters in the document's flat text
        if start == end {
            drop(document);
            return self.selected_text(range);
        }
        crate::selection::ProseText::new(&layout, &document).text_between(start, end)
    }

    pub(super) fn copy_selection(&mut self, cut: bool) -> Result<bool, ScriptError> {
        let Some(range) = self.current_selection().range().map(|range| range.get()) else {
            return Ok(false);
        };
        let Some(clipboard) = self.clipboard_provider.clone() else {
            return Ok(false);
        };
        if Self::is_collapsed(range) {
            return Ok(cut);
        }
        let text = self.clipboard_text(range);
        if text.is_empty() && !cut {
            return Ok(false);
        }
        clipboard
            .write_text(&text)
            .map_err(|error| runtime_error(format!("clipboard write failed: {error}")))?;
        if !cut {
            return Ok(true);
        }
        let cut = Edit::Delete {
            forward: false,
            word: false,
        };
        self.edit_host(cut, "deleteByCut", "", true)
    }

    fn paste_into_host(&mut self) -> Result<bool, ScriptError> {
        let Some(clipboard) = self.clipboard_provider.clone() else {
            return Ok(false);
        };
        let text = clipboard
            .read_text()
            .map_err(|error| runtime_error(format!("clipboard read failed: {error}")))?;
        if text.is_empty() {
            return Ok(true);
        }
        self.type_into_host(&text, "insertFromPaste", "")
    }

    pub(super) fn type_into_host(
        &mut self,
        text: &str,
        input_type: &'static str,
        data: &str,
    ) -> Result<bool, ScriptError> {
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        self.edit_host(Edit::Text(text), input_type, data, true)
    }

    // document.execCommand where the selection is in an editing host
    pub(super) fn run_host_command(
        &mut self,
        command: &str,
        value: &str,
    ) -> Result<bool, ScriptError> {
        match command {
            "stylewithcss" | "usecss" => {
                let off = value.eq_ignore_ascii_case("false");
                self.editables.style_with_css = off == (command == "usecss");
                return Ok(true);
            }
            "defaultparagraphseparator" => {
                match value.to_ascii_lowercase().as_str() {
                    "p" => self.editables.writes_p = true,
                    "div" => self.editables.writes_p = false,
                    _ => {}
                }
                return Ok(true);
            }
            "unselect" => {
                self.clear_selection(self.current_frame())?;
                return Ok(true);
            }
            _ => {}
        }
        let Some((host, _)) = self.selected_host() else {
            return Ok(false);
        };
        if let Some(format) = format_named(command) {
            return self.edit_host(Edit::Toggle(format), format.input_type, "", false);
        }
        let delete = |forward| Edit::Delete {
            forward,
            word: false,
        };
        let (edit, input_type, data) = match command {
            "cut" => return self.copy_selection(true),
            "selectall" => {
                self.select_host_contents(host);
                return Ok(true);
            }
            "undo" => return self.undo_host_edit(false, false),
            "redo" => return self.undo_host_edit(true, false),
            "inserttext" => {
                let text = value.replace("\r\n", "\n").replace('\r', "\n");
                (Edit::Text(text), "insertText", value)
            }
            "delete" => (delete(false), "deleteContentBackward", ""),
            "forwarddelete" => (delete(true), "deleteContentForward", ""),
            "insertparagraph" => (Edit::Paragraph, "insertParagraph", ""),
            "insertlinebreak" => (Edit::LineBreak, "insertLineBreak", ""),
            "inserthtml" => (Edit::Html(value.to_string()), "", ""),
            "inserthorizontalrule" => {
                let rule = self.new_element("hr");
                if !value.is_empty() {
                    self.document
                        .borrow_mut()
                        .set_attribute(rule, "id", value.to_string());
                }
                let source = self.document.borrow().outer_html(rule);
                (Edit::Html(source), "", "")
            }
            "insertimage" => {
                let picture = self.new_element("img");
                self.document
                    .borrow_mut()
                    .set_attribute(picture, "src", value.to_string());
                let source = self.document.borrow().outer_html(picture);
                (Edit::Html(source), "", "")
            }
            "createlink" if value.is_empty() => return Ok(false),
            "createlink" => (Edit::Link(value.to_string()), "insertLink", ""),
            "unlink" => (Edit::Unlink, "", ""),
            "removeformat" => (Edit::ClearFormats, "formatRemove", ""),
            "insertorderedlist" => (Edit::List("ol"), "insertOrderedList", ""),
            "insertunorderedlist" => (Edit::List("ul"), "insertUnorderedList", ""),
            "indent" => (Edit::Indent, "formatIndent", ""),
            "outdent" => (Edit::Outdent, "formatOutdent", ""),
            "justifycenter" => (Edit::Align("center"), "formatJustifyCenter", ""),
            "justifyfull" => (Edit::Align("justify"), "formatJustifyFull", ""),
            "justifyright" => (Edit::Align("right"), "formatJustifyRight", ""),
            "justifyleft" | "justifynone" => (Edit::Align("left"), "formatJustifyLeft", ""),
            "formatblock" => match blocks::block_format(value) {
                Some(tag) => (Edit::Block(tag), "", ""),
                None => return Ok(false),
            },
            _ => match Look::asked_for(command, value) {
                Some(look) => (Edit::Look(look), "", ""),
                None => return Ok(false),
            },
        };
        self.edit_host(edit, input_type, data, false)
    }
}
