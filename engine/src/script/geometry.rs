// what script can measure: element boxes from a layout of the current document, computed
// style, media queries, the performance timeline and idle callbacks

use super::object::{JsObject, ObjectClass, ObjectHandle, Property, Slot, new_object};
use super::operations::{is_callable, is_primitive, number_to_string, plain_object};
use super::realm::Native;
use super::reflect::{ProxyData, key_value, proxy_of};
use super::specified::{computed_text, hangs_on_element};
use super::*;
use crate::css::{
    Alignment, FlexDirection, FontWeight, Position, Style, StyleState, Stylesheet, TextAlign,
    TextTransform,
};
use crate::font::FontSet;
use crate::layout::{
    BoxGeometry, LayoutDocument, Rect, ResolvedEdges, Size, layout_with_state, resolve_edges,
    resolve_margins, use_unit_font, used_border,
};

// what the embedder adds to a layout beyond the document and the runtime's own state
pub(crate) struct LayoutInputs {
    pub(crate) stylesheet: Rc<Stylesheet>,
    // each style element and stylesheet link the sheet was built from with the text it gave,
    // and the document version they were last compared at
    pub(crate) sheets: Vec<(crate::navigation::SheetSource, crate::navigation::SheetText)>,
    pub(crate) sheets_version: u64,
    // while the page's scripts run, the sheets known before the parser got to them
    pub(crate) unparsed_sheets: Option<crate::navigation::ParserSheets>,
    // what rebuilding the sheet dropped or failed to load, for the page's log
    pub(crate) notes: Vec<String>,
    pub(crate) fonts: Rc<FontSet>,
    // which change of the document's script fonts the font set holds
    pub(crate) fonts_stamp: u64,
    // hover, preferences, running transitions and animations, and decoded image sizes
    pub(crate) extras: StyleState,
    pub(crate) motion: crate::motion::Motion,
}

impl LayoutInputs {
    // has styles draw what is in motion as it now stands
    pub(crate) fn show_motion(&mut self) {
        self.extras.transitions = self.motion.transitions().clone();
        self.extras.animation_clocks = self.motion.clocks().clone();
    }

    // a frame starts with no sheet of its own and the page's fonts
    pub(crate) fn for_frame(page: &Self) -> Self {
        let fonts = page.fonts.without_web_faces();
        fonts.set_web_font_fetcher(page.fonts.web_font_fetcher());
        Self {
            stylesheet: Rc::new(Stylesheet::default()),
            sheets: Vec::new(),
            sheets_version: u64::MAX,
            unparsed_sheets: None,
            notes: Vec::new(),
            fonts: Rc::new(fonts),
            fonts_stamp: 0,
            extras: StyleState {
                overlay_scrollbars: page.extras.overlay_scrollbars,
                forced_colors: page.extras.forced_colors,
                ..Default::default()
            },
            motion: crate::motion::Motion::default(),
        }
    }
}

// the boxes asked for so far, or every node's once that is the cheaper way
#[derive(Default)]
struct BoxCache {
    found: HashMap<NodeId, Vec<BoxGeometry>>,
    whole: bool,
    // how often the page was walked for some of them
    walks: usize,
}

impl BoxCache {
    const MOST_WALKS: usize = 256;

    fn index(&mut self, layout: &LayoutDocument) {
        if !self.whole {
            self.found = layout.box_index();
            self.whole = true;
        }
    }
}

// a layout of the document as it stood, shared with the frame and indexed lazily on box reads
pub(super) struct MeasuredLayout {
    version: u64,
    stamp: u64,
    // the last check of the styles
    checked: u64,
    // how often the page's own fonts had changed
    faces: u64,
    // told apart by these, the first of which is the same where something only moved since
    pub(super) sized: u64,
    pub(super) placed: u64,
    // the sheet it was styled by, which devtools can replace while the document stays
    stylesheet: crate::navigation::SheetIdentity,
    state: StyleState,
    // nothing in it sampled motion, so it holds at any clock time
    timeless: bool,
    // the clock time an animation in it next changes what it shows, when it steps or waits
    holds_until: Option<u64>,
    // when the next animation step or tick is due, even if transitions also run
    wake_at: Option<u64>,
    // what is in motion, where its next frame can be patched in
    motion: Option<crate::css::Motion>,
    // boxes are painted otherwise since this layout was built
    paint_dirty: bool,
    sizes_dirty: bool,
    boxes: RefCell<BoxCache>,
    // the lines of the inline elements asked for, which have no box to look up
    lines: RefCell<HashMap<NodeId, Vec<BoxGeometry>>>,
    pub(super) layout: Rc<LayoutDocument>,
}

impl MeasuredLayout {
    // puts the next moment of the same boxes in place of the last
    fn show(&mut self, layout: Rc<LayoutDocument>) {
        self.layout = layout;
        self.boxes = RefCell::new(BoxCache::default());
        self.lines = RefCell::default();
        self.placed = crate::css::next_identity();
        // what a drawing holds can also grow
        if (self.motion.as_ref()).is_some_and(|motion| !motion.scenes.is_empty()) {
            self.sized = self.placed;
        }
    }
    fn lookup_boxes(&self, document: &Document, node: NodeId) -> Vec<BoxGeometry> {
        self.look_up_all(document, std::iter::once(node));
        let cache = self.boxes.borrow();
        cache.found.get(&node).cloned().unwrap_or_default()
    }

    // has the boxes of all these nodes found, in one walk for those that are not yet
    fn look_up_all(&self, document: &Document, nodes: impl Iterator<Item = NodeId>) {
        let mut cache = self.boxes.borrow_mut();
        if cache.whole {
            return;
        }
        let wanted: HashSet<NodeId> = nodes
            .filter(|node| !cache.found.contains_key(node))
            .collect();
        if wanted.is_empty() {
            return;
        }
        if cache.walks >= BoxCache::MOST_WALKS {
            cache.index(&self.layout);
            return;
        }
        cache.walks += 1;
        let mut boxes = self.layout.boxes_of(document, &wanted);
        for node in wanted {
            let found = boxes.remove(&node).unwrap_or_default();
            if cfg!(feature = "recheck") {
                assert!(
                    found == self.layout.find_node_boxes(node),
                    "a box of {node:?} stands outside its ancestors"
                );
            }
            cache.found.insert(node, found);
        }
    }

    fn has_boxes(&self, node: NodeId) -> bool {
        let cache = self.boxes.borrow();
        cache.found.get(&node).is_some_and(|own| !own.is_empty())
    }

    // the same for what is inside those of them that have no box, down to the first that have
    fn look_up_inside(&self, document: &Document, mut nodes: Vec<NodeId>) {
        loop {
            self.look_up_all(document, nodes.iter().copied());
            nodes.retain(|&node| !self.has_boxes(node));
            if nodes.is_empty() {
                return;
            }
            nodes = (nodes.iter())
                .flat_map(|&node| document.flat_children(node).into_owned())
                .collect();
        }
    }

    // the outermost boxes inside a node, in the order of the document, shadow trees and what their
    // slots take included
    fn boxes_inside(&self, document: &Document, node: NodeId) -> Vec<BoxGeometry> {
        let mut waiting = document.flat_children(node).into_owned();
        self.look_up_inside(document, waiting.clone());
        waiting.reverse();
        let cache = self.boxes.borrow();
        let mut found = Vec::new();
        while let Some(node) = waiting.pop() {
            match cache.found.get(&node).filter(|own| !own.is_empty()) {
                Some(own) => found.extend_from_slice(own),
                None => waiting.extend(document.flat_children(node).iter().rev()),
            }
        }
        found
    }
}

type TextSpans = HashMap<NodeId, (usize, usize, usize)>;

// what a range covers, each with its place among the rest: the elements it selects whose parent
// it does not, and of each text the part from one offset to another
fn range_parts(
    document: &Document,
    range: crate::dom::LiveRange,
) -> (Vec<(usize, NodeId)>, TextSpans) {
    let (start, end) = (range.start, range.end);
    let mut elements = Vec::new();
    let mut spans = TextSpans::default();
    let mut place = 0;
    let mut cover = |node: NodeId| {
        if document.is_text(node) {
            let from = if node == start.node { start.offset } else { 0 };
            let to = if node == end.node {
                end.offset
            } else {
                document.node_length(node)
            };
            spans.insert(node, (place, from, to));
        }
        place += 1;
        place - 1
    };
    let path = |node: NodeId| std::iter::once(node).chain(document.ancestors(node));
    let to_end: HashSet<NodeId> = path(end.node).collect();
    // the nodes still to come, the nearest last: children, the next of them, and whether the
    // range selects what they are in
    let mut rest: Vec<(&[NodeId], usize, bool)> = Vec::new();
    let mut inner = None;
    let mut meets = false;
    for node in path(start.node) {
        let children = document.children(node);
        let next = match inner {
            None => start.offset,
            Some(inner) => (children.iter())
                .position(|&child| child == inner)
                .map_or(children.len(), |at| at + 1),
        };
        let last = if node == end.node {
            end.offset.min(children.len())
        } else {
            children.len()
        };
        rest.push((&children[..last], next, false));
        inner = Some(node);
        if to_end.contains(&node) {
            meets = true;
            break;
        }
    }
    if !meets {
        return (elements, spans);
    }
    rest.reverse();
    cover(start.node);
    while let Some((children, next, selected)) = rest.last_mut() {
        let Some(&node) = children.get(*next) else {
            rest.pop();
            continue;
        };
        *next += 1;
        let selected = *selected;
        let place = cover(node);
        let children = document.children(node);
        if to_end.contains(&node) {
            // nothing beside or after the way to the end is in the range
            rest.clear();
            let last = if node == end.node {
                end.offset.min(children.len())
            } else {
                children.len()
            };
            rest.push((&children[..last], 0, false));
            continue;
        }
        let element = document.element(node).is_some();
        if element && !selected {
            elements.push((place, node));
        }
        rest.push((children, 0, true));
    }
    (elements, spans)
}

// the least rectangle around two
fn rect_around(a: Rect, b: Rect) -> Rect {
    let (left, top) = (a.x.min(b.x), a.y.min(b.y));
    let right = (a.x + a.width).max(b.x + b.width);
    let bottom = (a.y + a.height).max(b.y + b.height);
    Rect {
        x: left,
        y: top,
        width: right - left,
        height: bottom - top,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ComputedStyleTrap {
    Get,
    Set,
    Has,
    DeleteProperty,
    OwnKeys,
    GetOwnPropertyDescriptor,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WindowMethod {
    GetComputedStyle,
    MatchMedia,
    MediaAddListener,
    MediaRemoveListener,
    PropertyPriority,
    PropertyItem,
    PropertyValue(Option<(NodeId, Option<crate::css::PseudoElement>)>),
    ComputedStyleTrap(ComputedStyleTrap, NodeId, Option<crate::css::PseudoElement>),
    // what would write to a computed style, by name
    ComputedWrite(&'static str),
    PerformanceNow,
    // a visualViewport getter, by name
    VisualViewport(&'static str),
    // a getter of window.screen or of its orientation, by name
    Screen(&'static str),
    OrientationLock,
    OrientationUnlock,
    PerformanceToJson,
    PerformancePartToJson,
    PerformanceMark,
    PerformanceMeasure,
    PerformanceEntries,
    PerformanceEntriesByName,
    PerformanceEntriesByType,
    PerformanceClearMarks,
    PerformanceClearMeasures,
    PerformanceClearResourceTimings,
    PerformanceSetResourceTimingBufferSize,
    RequestIdleCallback,
    CancelIdleCallback,
    IdleTimeRemaining,
}

pub(super) struct MediaQueryRecord {
    object: super::object::ObjectWeak,
    query: String,
    matches: bool,
    // the frame whose code asked, which answers for its own size
    frame: Option<NodeId>,
}

// longhand properties getComputedStyle reports, with the value used when nothing sets them;
// inherited ones fall back to the nearest ancestor that declares them
const PLAIN: &[(&str, &str)] = &[
    ("alignment-baseline", "auto"),
    ("anchor-scope", "none"),
    ("animation-range-end", "normal"),
    ("animation-range-start", "normal"),
    ("animation-timeline", "auto"),
    ("animation-trigger", "none"),
    ("baseline-shift", "0px"),
    ("baseline-source", "auto"),
    ("border-image-outset", "0"),
    ("border-image-repeat", "stretch"),
    ("border-image-slice", "100%"),
    ("border-image-width", "1"),
    ("break-after", "auto"),
    ("break-before", "auto"),
    ("column-fill", "balance"),
    ("column-span", "none"),
    ("contain-intrinsic-height", "none"),
    ("contain-intrinsic-width", "none"),
    ("counter-increment", "none"),
    ("counter-reset", "none"),
    ("counter-set", "none"),
    ("cx", "0px"),
    ("cy", "0px"),
    ("d", "none"),
    ("field-sizing", "fixed"),
    ("scroll-behavior", "auto"),
    ("flood-opacity", "1"),
    ("initial-letter", "normal"),
    ("margin-trim", "none"),
    ("mask-clip", "border-box"),
    ("mask-composite", "add"),
    ("mask-origin", "border-box"),
    ("mask-type", "luminance"),
    ("object-view-box", "none"),
    ("offset-anchor", "auto"),
    ("offset-distance", "0px"),
    ("offset-path", "none"),
    ("offset-position", "normal"),
    ("offset-rotate", "auto 0deg"),
    ("overlay", "none"),
    ("position-anchor", "normal"),
    ("position-area", "none"),
    ("position-try-fallbacks", "none"),
    ("position-try-order", "normal"),
    ("position-visibility", "anchor-visible"),
    ("r", "0px"),
    ("reading-flow", "normal"),
    ("reading-order", "0"),
    ("rx", "auto"),
    ("ry", "auto"),
    ("scroll-initial-target", "none"),
    ("scroll-marker-group", "none"),
    ("scroll-snap-stop", "normal"),
    ("scroll-target-group", "none"),
    ("scroll-timeline-axis", "block"),
    ("scroll-timeline-name", "none"),
    ("shape-image-threshold", "0"),
    ("shape-margin", "0px"),
    ("stop-opacity", "1"),
    ("text-box-trim", "none"),
    ("timeline-scope", "none"),
    ("transform-box", "view-box"),
    ("vector-effect", "none"),
    ("view-timeline-axis", "block"),
    ("view-timeline-inset", "auto"),
    ("view-timeline-name", "none"),
    ("view-transition-class", "none"),
    ("view-transition-group", "normal"),
    ("view-transition-scope", "none"),
    ("x", "0px"),
    ("y", "0px"),
    ("box-sizing", "content-box"),
    ("transition-property", "all"),
    ("transition-duration", "0s"),
    ("transition-timing-function", "ease"),
    ("transition-delay", "0s"),
    ("animation-name", "none"),
    ("animation-duration", "0s"),
    ("animation-timing-function", "ease"),
    ("animation-delay", "0s"),
    ("animation-iteration-count", "1"),
    ("animation-direction", "normal"),
    ("animation-fill-mode", "none"),
    ("animation-play-state", "running"),
    ("transform", "none"),
    ("flex-wrap", "nowrap"),
    ("flex-shrink", "1"),
    ("flex-basis", "auto"),
    ("order", "0"),
    ("-webkit-line-clamp", "none"),
    ("-webkit-box-align", "stretch"),
    ("-webkit-box-pack", "start"),
    ("min-width", "auto"),
    ("min-height", "auto"),
    ("max-width", "none"),
    ("max-height", "none"),
    ("float", "none"),
    ("clear", "none"),
    ("text-decoration-line", "none"),
    ("background-image", "none"),
    ("background-repeat", "repeat"),
    ("background-size", "auto"),
    ("background-position", "0% 0%"),
    ("text-decoration-color", "currentcolor"),
    ("column-rule-color", "currentcolor"),
    ("stop-color", "rgb(0, 0, 0)"),
    ("flood-color", "rgb(0, 0, 0)"),
    ("lighting-color", "rgb(255, 255, 255)"),
    ("content", "normal"),
    ("will-change", "auto"),
    ("unicode-bidi", "normal"),
    ("user-select", "auto"),
    ("object-fit", "fill"),
    ("object-position", "50% 50%"),
    ("vertical-align", "baseline"),
    ("text-overflow", "clip"),
    ("resize", "none"),
    ("appearance", "none"),
    ("field-sizing", "fixed"),
    ("clip-path", "none"),
    ("mask-image", "none"),
    ("mask-size", "auto"),
    ("mask-repeat", "repeat"),
    ("mask-position", "0% 0%"),
    ("mask-mode", "match-source"),
    ("grid-column-start", "auto"),
    ("grid-column-end", "auto"),
    ("grid-row-start", "auto"),
    ("grid-row-end", "auto"),
    ("grid-template-columns", "none"),
    ("grid-template-rows", "none"),
    ("grid-template-areas", "none"),
    ("grid-auto-flow", "row"),
    ("grid-auto-columns", "auto"),
    ("grid-auto-rows", "auto"),
    ("translate", "none"),
    ("scale", "none"),
    ("rotate", "none"),
    ("will-change", "auto"),
    ("container-type", "normal"),
    ("container-name", "none"),
    ("aspect-ratio", "auto"),
    ("isolation", "auto"),
    ("mix-blend-mode", "normal"),
    ("backdrop-filter", "none"),
    ("filter", "none"),
    ("perspective", "none"),
    ("backface-visibility", "visible"),
    ("transform-style", "flat"),
    ("scroll-behavior", "auto"),
    ("overscroll-behavior-x", "auto"),
    ("overscroll-behavior-y", "auto"),
    ("scroll-snap-type", "none"),
    ("scroll-snap-align", "none"),
    ("touch-action", "auto"),
    ("text-decoration-style", "solid"),
    ("text-decoration-thickness", "auto"),
    ("table-layout", "auto"),
    ("column-count", "auto"),
    ("column-width", "auto"),
    ("column-rule-style", "none"),
    ("column-rule-width", "3px"),
    ("clip", "auto"),
    ("background-attachment", "scroll"),
    ("background-origin", "padding-box"),
    ("background-clip", "border-box"),
    ("background-blend-mode", "normal"),
    ("outline-offset", "0px"),
    ("box-decoration-break", "slice"),
    ("scrollbar-width", "auto"),
    ("scrollbar-gutter", "auto"),
    ("content-visibility", "visible"),
    ("overflow-clip-margin", "0px"),
    ("border-image-source", "none"),
    ("break-inside", "auto"),
    ("shape-outside", "none"),
    ("animation-composition", "replace"),
    ("transition-behavior", "normal"),
    ("view-transition-name", "none"),
    ("anchor-name", "none"),
    ("zoom", "1"),
];

// properties whose computed value keeps a declared percentage or auto, where the resolved
// value getComputedStyle reports is a length
const DECLARED_WHEN_TYPED: &[&str] = &[
    "width",
    "height",
    "min-width",
    "min-height",
    "max-width",
    "max-height",
    "margin-top",
    "margin-right",
    "margin-bottom",
    "margin-left",
    "padding-top",
    "padding-right",
    "padding-bottom",
    "padding-left",
    "top",
    "right",
    "bottom",
    "left",
    "flex-basis",
    "text-indent",
];

// shorthands getComputedStyle reports from their computed longhands, as few values as say
// them all
const DERIVED_SHORTHANDS: &[(&str, &[&str])] = &[
    ("overflow", &["overflow-x", "overflow-y"]),
    ("gap", &["row-gap", "column-gap"]),
    (
        "font-synthesis",
        &[
            "font-synthesis-weight",
            "font-synthesis-style",
            "font-synthesis-small-caps",
        ],
    ),
    ("inset", &["top", "right", "bottom", "left"]),
    (
        "margin",
        &["margin-top", "margin-right", "margin-bottom", "margin-left"],
    ),
    (
        "padding",
        &[
            "padding-top",
            "padding-right",
            "padding-bottom",
            "padding-left",
        ],
    ),
    (
        "border-width",
        &[
            "border-top-width",
            "border-right-width",
            "border-bottom-width",
            "border-left-width",
        ],
    ),
    (
        "border-style",
        &[
            "border-top-style",
            "border-right-style",
            "border-bottom-style",
            "border-left-style",
        ],
    ),
    (
        "border-color",
        &[
            "border-top-color",
            "border-right-color",
            "border-bottom-color",
            "border-left-color",
        ],
    ),
    (
        "border",
        &[
            "border-top-width",
            "border-right-width",
            "border-bottom-width",
            "border-left-width",
            "border-top-style",
            "border-right-style",
            "border-bottom-style",
            "border-left-style",
            "border-top-color",
            "border-right-color",
            "border-bottom-color",
            "border-left-color",
        ],
    ),
    (
        "border-top",
        &["border-top-width", "border-top-style", "border-top-color"],
    ),
    (
        "border-right",
        &[
            "border-right-width",
            "border-right-style",
            "border-right-color",
        ],
    ),
    (
        "border-bottom",
        &[
            "border-bottom-width",
            "border-bottom-style",
            "border-bottom-color",
        ],
    ),
    (
        "border-left",
        &[
            "border-left-width",
            "border-left-style",
            "border-left-color",
        ],
    ),
    (
        "border-block-start",
        &[
            "border-block-start-width",
            "border-block-start-style",
            "border-block-start-color",
        ],
    ),
    (
        "border-block-end",
        &[
            "border-block-end-width",
            "border-block-end-style",
            "border-block-end-color",
        ],
    ),
    (
        "border-inline-start",
        &[
            "border-inline-start-width",
            "border-inline-start-style",
            "border-inline-start-color",
        ],
    ),
    (
        "border-inline-end",
        &[
            "border-inline-end-width",
            "border-inline-end-style",
            "border-inline-end-color",
        ],
    ),
    (
        "border-block-width",
        &["border-block-start-width", "border-block-end-width"],
    ),
    (
        "border-block-style",
        &["border-block-start-style", "border-block-end-style"],
    ),
    (
        "border-block-color",
        &["border-block-start-color", "border-block-end-color"],
    ),
    (
        "border-block",
        &[
            "border-block-start-width",
            "border-block-end-width",
            "border-block-start-style",
            "border-block-end-style",
            "border-block-start-color",
            "border-block-end-color",
        ],
    ),
    ("margin-block", &["margin-block-start", "margin-block-end"]),
    (
        "padding-block",
        &["padding-block-start", "padding-block-end"],
    ),
    ("inset-block", &["inset-block-start", "inset-block-end"]),
    (
        "border-inline-width",
        &["border-inline-start-width", "border-inline-end-width"],
    ),
    (
        "border-inline-style",
        &["border-inline-start-style", "border-inline-end-style"],
    ),
    (
        "border-inline-color",
        &["border-inline-start-color", "border-inline-end-color"],
    ),
    (
        "border-inline",
        &[
            "border-inline-start-width",
            "border-inline-end-width",
            "border-inline-start-style",
            "border-inline-end-style",
            "border-inline-start-color",
            "border-inline-end-color",
        ],
    ),
    (
        "margin-inline",
        &["margin-inline-start", "margin-inline-end"],
    ),
    (
        "padding-inline",
        &["padding-inline-start", "padding-inline-end"],
    ),
    ("inset-inline", &["inset-inline-start", "inset-inline-end"]),
    (
        "border-radius",
        &[
            "border-top-left-radius",
            "border-top-right-radius",
            "border-bottom-right-radius",
            "border-bottom-left-radius",
        ],
    ),
    (
        "outline",
        &["outline-color", "outline-style", "outline-width"],
    ),
    ("flex", &["flex-grow", "flex-shrink", "flex-basis"]),
    ("flex-flow", &["flex-direction", "flex-wrap"]),
    (
        "font",
        &[
            "font-style",
            "font-variant",
            "font-weight",
            "font-stretch",
            "font-size",
            "line-height",
            "font-family",
            "font-variant-numeric",
            "font-variant-ligatures",
        ],
    ),
    (
        "list-style",
        &["list-style-position", "list-style-image", "list-style-type"],
    ),
    (
        "text-decoration",
        &[
            "text-decoration-line",
            "text-decoration-thickness",
            "text-decoration-style",
            "text-decoration-color",
            "color",
        ],
    ),
    (
        "background",
        &[
            "background-color",
            "background-image",
            "background-repeat",
            "background-attachment",
            "background-position",
            "background-size",
            "background-origin",
            "background-clip",
        ],
    ),
    ("grid-row", &["grid-row-start", "grid-row-end"]),
    ("grid-column", &["grid-column-start", "grid-column-end"]),
    (
        "grid-area",
        &[
            "grid-row-start",
            "grid-column-start",
            "grid-row-end",
            "grid-column-end",
        ],
    ),
    (
        "grid-template",
        &[
            "grid-template-areas",
            "grid-template-rows",
            "grid-template-columns",
        ],
    ),
    (
        "grid",
        &[
            "grid-template-rows",
            "grid-template-columns",
            "grid-template-areas",
            "grid-auto-flow",
            "grid-auto-rows",
            "grid-auto-columns",
        ],
    ),
    ("place-items", &["align-items", "justify-items"]),
    ("place-content", &["align-content", "justify-content"]),
    ("place-self", &["align-self", "justify-self"]),
    ("columns", &["column-width", "column-count"]),
    (
        "column-rule",
        &[
            "column-rule-width",
            "column-rule-style",
            "column-rule-color",
        ],
    ),
    (
        "scroll-margin",
        &[
            "scroll-margin-top",
            "scroll-margin-right",
            "scroll-margin-bottom",
            "scroll-margin-left",
        ],
    ),
    (
        "scroll-padding",
        &[
            "scroll-padding-top",
            "scroll-padding-right",
            "scroll-padding-bottom",
            "scroll-padding-left",
        ],
    ),
    (
        "overscroll-behavior",
        &["overscroll-behavior-x", "overscroll-behavior-y"],
    ),
    (
        "mask",
        &[
            "mask-image",
            "mask-position",
            "mask-size",
            "mask-repeat",
            "mask-origin",
            "mask-clip",
            "mask-composite",
            "mask-mode",
        ],
    ),
    (
        "border-image",
        &[
            "border-image-source",
            "border-image-slice",
            "border-image-width",
            "border-image-outset",
            "border-image-repeat",
        ],
    ),
    (
        "text-emphasis",
        &["text-emphasis-style", "text-emphasis-color"],
    ),
    (
        "-webkit-text-stroke",
        &["-webkit-text-stroke-width", "-webkit-text-stroke-color"],
    ),
    ("container", &["container-name", "container-type"]),
    (
        "offset",
        &["offset-path", "offset-distance", "offset-rotate"],
    ),
    (
        "contain-intrinsic-size",
        &["contain-intrinsic-width", "contain-intrinsic-height"],
    ),
    (
        "animation",
        &[
            "animation-duration",
            "animation-timing-function",
            "animation-delay",
            "animation-iteration-count",
            "animation-direction",
            "animation-fill-mode",
            "animation-play-state",
            "animation-name",
        ],
    ),
    (
        "transition",
        &[
            "transition-property",
            "transition-duration",
            "transition-timing-function",
            "transition-delay",
            "transition-behavior",
        ],
    ),
];

fn derived_shorthand(shorthand: &str, parts: Vec<String>) -> String {
    match shorthand {
        "animation" => motion_list(
            &parts,
            (7, 0),
            &["0s", "ease", "0s", "1", "normal", "none", "running", "none"],
            "none",
        ),
        "transition" => motion_list(
            &parts,
            (0, 1),
            &["all", "0s", "ease", "0s", "normal"],
            "all",
        ),
        "font-synthesis" => {
            let on = crate::font::SYNTHESIS_KEYWORDS
                .iter()
                .zip(&parts)
                .filter(|(_, part)| *part == "auto")
                .map(|(&kind, _)| kind)
                .collect::<Vec<_>>();
            match on.is_empty() {
                true => "none".to_string(),
                false => on.join(" "),
            }
        }
        "border-top"
        | "border-right"
        | "border-bottom"
        | "border-left"
        | "border-block-start"
        | "border-block-end"
        | "border-inline-start"
        | "border-inline-end"
        | "outline"
        | "flex"
        | "flex-flow"
        | "list-style"
        | "text-emphasis"
        | "-webkit-text-stroke"
        | "offset" => parts.join(" "),
        // sides that differ have no text as one border
        "border" | "border-block" | "border-inline" => {
            let mut sides = parts.chunks(parts.len() / 3);
            match sides.all(|of| of.iter().all(|side| *side == of[0])) {
                true => parts
                    .chunks(parts.len() / 3)
                    .map(|of| of[0].as_str())
                    .collect::<Vec<_>>()
                    .join(" "),
                false => String::new(),
            }
        }
        "border-radius" => {
            let (across, down): (Vec<_>, Vec<_>) = parts
                .iter()
                .map(|corner| {
                    let words = crate::css::split_words(corner);
                    let down = words.get(1).unwrap_or(&words[0]);
                    (words[0].to_string(), down.to_string())
                })
                .unzip();
            let (across, down) = (shortest_sides(across), shortest_sides(down));
            match across == down {
                true => across,
                false => format!("{across} / {down}"),
            }
        }
        "font" => {
            let [
                style,
                variant,
                weight,
                stretch,
                size,
                line,
                family,
                numeric,
                ligatures,
            ] = parts.as_slice()
            else {
                return String::new();
            };
            let stretch = crate::css::parse_font_stretch(stretch);
            let stretch = crate::css::FONT_WIDTHS
                .iter()
                .find_map(|&(name, width)| (Some(width) == stretch).then_some(name));
            let (Some(stretch), "normal" | "small-caps", "normal", "normal") = (
                stretch,
                variant.as_str(),
                numeric.as_str(),
                ligatures.as_str(),
            ) else {
                return String::new();
            };
            let weight = if weight == "400" { "normal" } else { weight };
            let size = match line.as_str() {
                "normal" => size.clone(),
                line => format!("{size} / {line}"),
            };
            [style, variant, weight, stretch]
                .into_iter()
                .filter(|part| *part != "normal")
                .chain([size.as_str(), family])
                .collect::<Vec<_>>()
                .join(" ")
        }
        "text-decoration" => {
            let plain = ["", "auto", "solid", &parts[4]];
            said(&parts[..4], &plain)
        }
        "columns" => match said(&parts, &["auto"; 2]) {
            none if none.is_empty() => "auto".to_string(),
            columns => columns,
        },
        "column-rule" => said(&parts, &["", "none", ""]),
        "container" => match parts[1].as_str() {
            "normal" => parts[0].clone(),
            kind => format!("{} / {kind}", parts[0]),
        },
        "grid" => parts.join(" / "),
        "grid-row" | "grid-column" | "grid-area" => {
            let last = parts.iter().rposition(|line| line != "auto").unwrap_or(0);
            parts[..=last].join(" / ")
        }
        "grid-template" => {
            let [areas, rows, columns] = [&parts[0], &parts[1], &parts[2]];
            if areas == "none" {
                return match rows == "none" && columns == "none" {
                    true => "none".to_string(),
                    false => format!("{rows} / {columns}"),
                };
            }
            let sizes = crate::css::split_words(rows);
            let lines = areas.split('"').filter(|line| !line.trim().is_empty());
            let lines = lines.enumerate().map(|(at, line)| match sizes.get(at) {
                Some(size) if *size != "none" => format!("\"{line}\" {size}"),
                _ => format!("\"{line}\""),
            });
            let lines = lines.collect::<Vec<_>>().join(" ");
            match columns.as_str() {
                "none" => lines,
                columns => format!("{lines} / {columns}"),
            }
        }
        "background" => layers(&parts, 1, |at, count, part| {
            let color = (at + 1 == count).then(|| part(0));
            let image = [part(1), part(2), part(3), part(4), "/"];
            let boxes = [part(5), part(6), part(7)];
            let parts = color.into_iter().chain(image).chain(boxes);
            parts.collect::<Vec<_>>().join(" ")
        }),
        "mask" => layers(&parts, 0, |_, _, part| {
            let mut said = vec![part(0).to_string()];
            match (part(1), part(2)) {
                ("0% 0%", "auto") => {}
                (position, "auto") => said.push(position.to_string()),
                (position, size) => said.push(format!("{position} / {size}")),
            }
            let plain = ["repeat", "border-box", "border-box", "add", "match-source"];
            let rest = (3..8).filter(|&at| part(at) != plain[at - 3]);
            said.extend(rest.map(|at| part(at).to_string()));
            said.join(" ")
        }),
        "border-image" => match parts[0].as_str() {
            "none" => "none".to_string(),
            source => format!(
                "{source} {} / {} / {} {}",
                parts[1], parts[2], parts[3], parts[4]
            ),
        },
        _ => shortest_sides(parts),
    }
}

// the parts that differ from what leaving them out means
fn said(parts: &[String], plain: &[&str]) -> String {
    let said = parts
        .iter()
        .zip(plain)
        .filter(|(part, plain)| part != *plain);
    said.map(|(part, _)| part.as_str())
        .collect::<Vec<_>>()
        .join(" ")
}

// the text of each layer of a list, as many as there are images
fn layers<'a>(
    parts: &'a [String],
    images: usize,
    text: impl Fn(usize, usize, &dyn Fn(usize) -> &'a str) -> String,
) -> String {
    let lists = parts
        .iter()
        .map(|part| crate::css::split_top_level(part))
        .collect::<Vec<_>>();
    let count = lists[images].len();
    let layers = (0..count).map(|at| {
        // the color is one value, commas and all
        text(at, count, &|part| match (images, part) {
            (1, 0) => parts[0].as_str(),
            _ => lists[part][at % lists[part].len()].trim(),
        })
    });
    layers.collect::<Vec<_>>().join(", ")
}

// one entry for each item of the list that names them, the shorter lists starting over, with
// the parts that say anything; a delay is read as the duration unless one stands before it
fn motion_list(
    parts: &[String],
    (names, duration): (usize, usize),
    initial: &[&str],
    nothing: &str,
) -> String {
    let lists = parts
        .iter()
        .map(|part| crate::css::split_top_level(part))
        .collect::<Vec<_>>();
    let entries = (0..lists[names].len()).map(|entry| {
        let part = |at: usize| lists[at][entry % lists[at].len()].trim();
        let said = (0..lists.len())
            .filter(|&at| part(at) != initial[at] || (at == duration && part(at + 2) != "0s"))
            .map(part)
            .collect::<Vec<_>>();
        match said.is_empty() {
            true => nothing.to_string(),
            false => said.join(" "),
        }
    });
    entries.collect::<Vec<_>>().join(", ")
}

// one to four values that repeat the way css shorthands do: the second stands for the
// fourth, the first for the third and the first for the second
pub(super) fn shortest_sides(mut parts: Vec<String>) -> String {
    if parts.len() == 4 && parts[3] == parts[1] {
        parts.pop();
    }
    if parts.len() == 3 && parts[2] == parts[0] {
        parts.pop();
    }
    if parts.len() == 2 && parts[1] == parts[0] {
        parts.pop();
    }
    parts.join(" ")
}

const LOGICAL: &[&str] = &[
    "scroll-margin-block-start",
    "scroll-margin-block-end",
    "scroll-margin-inline-start",
    "scroll-margin-inline-end",
    "scroll-padding-block-start",
    "scroll-padding-block-end",
    "scroll-padding-inline-start",
    "scroll-padding-inline-end",
    "overscroll-behavior-block",
    "overscroll-behavior-inline",
    "contain-intrinsic-block-size",
    "contain-intrinsic-inline-size",
    "margin-block-start",
    "padding-block-start",
    "inset-block-start",
    "border-block-start-width",
    "border-block-start-style",
    "border-block-start-color",
    "margin-block-end",
    "padding-block-end",
    "inset-block-end",
    "border-block-end-width",
    "border-block-end-style",
    "border-block-end-color",
    "margin-inline-start",
    "padding-inline-start",
    "inset-inline-start",
    "border-inline-start-width",
    "border-inline-start-style",
    "border-inline-start-color",
    "margin-inline-end",
    "padding-inline-end",
    "inset-inline-end",
    "border-inline-end-width",
    "border-inline-end-style",
    "border-inline-end-color",
    "border-start-start-radius",
    "border-start-end-radius",
    "border-end-start-radius",
    "border-end-end-radius",
    "block-size",
    "min-block-size",
    "max-block-size",
    "overflow-block",
    "inline-size",
    "min-inline-size",
    "max-inline-size",
    "overflow-inline",
];

// the prefixed content-size keywords compute to the plain ones
// a declared value through the css-wide keywords, walking from the element up its ancestors
fn cascaded<'a>(
    levels: impl IntoIterator<Item = &'a BTreeMap<String, String>>,
    property: &str,
    inherits: bool,
    initial: &str,
) -> String {
    for values in levels {
        let value = values.get(property);
        match value.map(|value| crate::css::css_wide_keyword(value)) {
            None | Some(Some("unset" | "revert" | "revert-layer")) if inherits => continue,
            Some(Some("inherit")) => continue,
            None | Some(Some(_)) => break,
            Some(None) => return value.cloned().unwrap_or_default(),
        }
    }
    initial.to_string()
}

// an aspect ratio as it computes: auto first, and both numbers of the ratio around a spaced slash
fn aspect_ratio_text(value: &str) -> String {
    let lower = value.trim().to_ascii_lowercase();
    let ratio = lower
        .strip_prefix("auto")
        .or_else(|| lower.strip_suffix("auto"))
        .unwrap_or(&lower)
        .trim();
    let (width, height) = ratio.split_once('/').unwrap_or((ratio, "1"));
    match (width.trim().parse::<f64>(), height.trim().parse::<f64>()) {
        (Ok(width), Ok(height)) => format!(
            "{}{} / {}",
            if ratio.len() < lower.len() {
                "auto "
            } else {
                ""
            },
            css_number(width),
            css_number(height)
        ),
        _ => value.to_string(),
    }
}

fn unprefixed_size(value: &str) -> Option<&'static str> {
    match value.to_ascii_lowercase().as_str() {
        "-webkit-fit-content" => Some("fit-content"),
        "-webkit-min-content" => Some("min-content"),
        "-webkit-max-content" => Some("max-content"),
        _ => None,
    }
}

// colors getComputedStyle resolves, currentcolor and an auto caret against the element's own
// color even where an ancestor declared them
const RESOLVED_COLORS: &[&str] = &[
    "caret-color",
    "text-decoration-color",
    "text-emphasis-color",
    "column-rule-color",
    "fill",
    "stroke",
    "stop-color",
    "flood-color",
    "lighting-color",
    "-webkit-text-fill-color",
    "-webkit-text-stroke-color",
    "-webkit-tap-highlight-color",
];

fn resolved_color(property: &str, value: &str, color: crate::Color) -> Option<String> {
    if property == "accent-color" && value != "auto" {
        return crate::css::parse_color_with_current(value, color).map(color_text);
    }
    if !RESOLVED_COLORS.contains(&property) {
        return None;
    }
    let value = if value == "auto" {
        "currentcolor"
    } else {
        value
    };
    crate::css::parse_color_with_current(value, color).map(color_text)
}

// properties whose colors sit among other values, each of which getComputedStyle gives as rgb()
const EMBEDDED_COLORS: &[&str] = &[
    "background-image",
    "border-image-source",
    "mask-image",
    "list-style-image",
    "filter",
    "backdrop-filter",
    "text-shadow",
];

fn resolved_colors_in(property: &str, value: &str, color: crate::Color) -> Option<String> {
    if !EMBEDDED_COLORS.contains(&property) || value == "none" {
        return None;
    }
    let recolored = legacy_colors_resolved(value, color);
    Some(match property {
        "text-shadow" => crate::css::split_top_level(&recolored)
            .into_iter()
            .map(|shadow| color_first(shadow, Some(color_text(color)), 3))
            .collect::<Vec<_>>()
            .join(", "),
        "filter" | "backdrop-filter" => {
            let mut out = String::new();
            let mut rest = recolored.as_str();
            while let Some(at) = rest.find("drop-shadow(") {
                let open = at + "drop-shadow".len();
                out.push_str(&rest[..=open]);
                rest = &rest[open..];
                // the end of the value closes what it leaves open
                let (shadow, after) = match closing_paren(rest) {
                    Some(close) => (&rest[1..close - 1], &rest[close..]),
                    None => (&rest[1..], ""),
                };
                out.push_str(&color_first(shadow, None, 3));
                out.push(')');
                rest = after;
            }
            out.push_str(rest);
            out
        }
        _ => recolored,
    })
}

// a shadow's color ahead of its lengths, the way chromium serializes one, with the lengths it
// leaves out given as zero
fn color_first(shadow: &str, current: Option<String>, lengths: usize) -> String {
    let (numbers, colors): (Vec<&str>, Vec<&str>) = crate::css::split_words(shadow.trim())
        .into_iter()
        .partition(|word| {
            word.starts_with(|c: char| c.is_ascii_digit() || matches!(c, '-' | '+' | '.'))
        });
    let mut numbers = numbers
        .into_iter()
        .map(|number| {
            if number == "0" {
                "0px".to_string()
            } else {
                number.to_string()
            }
        })
        .collect::<Vec<_>>();
    while numbers.len() < lengths {
        numbers.push("0px".to_string());
    }
    let color = colors.first().map(|color| color.to_string()).or(current);
    color
        .into_iter()
        .chain(numbers)
        .collect::<Vec<_>>()
        .join(" ")
}

// the index just past the parenthesis that closes the one a text starts with
fn closing_paren(text: &str) -> Option<usize> {
    let mut depth = 0_usize;
    for (index, byte) in text.bytes().enumerate() {
        match byte {
            b'(' => depth += 1,
            b')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(index + 1);
                }
            }
            _ => {}
        }
    }
    None
}

// the named, hex, rgb, hsl and hwb colors of a value in rgb() form, currentcolor among them; urls
// and the other color functions stay as written
fn legacy_colors_resolved(value: &str, current: crate::Color) -> String {
    let color_of = |text: &str| crate::css::parse_color_with_current(text, current).map(color_text);
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(first) = rest.chars().next() {
        if first == '#' {
            let end = 1 + rest[1..]
                .find(|c: char| !c.is_ascii_alphanumeric())
                .unwrap_or(rest.len() - 1);
            out.push_str(&color_of(&rest[..end]).unwrap_or_else(|| rest[..end].to_string()));
            rest = &rest[end..];
        } else if first.is_ascii_alphabetic() || first == '-' {
            let end = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
                .unwrap_or(rest.len());
            let name = &rest[..end];
            if rest[end..].starts_with('(') {
                if matches!(
                    name.to_ascii_lowercase().as_str(),
                    "rgb" | "rgba" | "hsl" | "hsla" | "hwb"
                ) {
                    let close = closing_paren(&rest[end..]).map_or(rest.len(), |close| end + close);
                    out.push_str(
                        &color_of(&rest[..close]).unwrap_or_else(|| rest[..close].to_string()),
                    );
                    rest = &rest[close..];
                } else if name.to_ascii_lowercase().ends_with("gradient")
                    || name.eq_ignore_ascii_case("drop-shadow")
                {
                    out.push_str(&rest[..=end]);
                    rest = &rest[end + 1..];
                } else {
                    let close = closing_paren(&rest[end..]).map_or(rest.len(), |close| end + close);
                    out.push_str(&rest[..close]);
                    rest = &rest[close..];
                }
            } else {
                out.push_str(&color_of(name).unwrap_or_else(|| name.to_string()));
                rest = &rest[end..];
            }
        } else if first == ',' {
            out.push_str(", ");
            rest = rest[1..].trim_start();
        } else {
            out.push(first);
            rest = &rest[first.len_utf8()..];
        }
    }
    out
}

// the svg lengths that take a bare number as pixels
fn svg_length(property: &str, value: &str) -> Option<String> {
    if property == "stroke-dasharray" && value != "none" && !value.contains('(') {
        let dashes = value.split(|letter: char| letter == ',' || letter.is_whitespace());
        let dashes = dashes.filter(|dash| !dash.is_empty());
        let dashes = dashes.map(|dash| match dash.parse::<f64>() {
            Ok(number) => format!("{number}px"),
            Err(_) => dash.to_string(),
        });
        return Some(dashes.collect::<Vec<_>>().join(", "));
    }
    matches!(
        property,
        "x" | "y" | "cx" | "cy" | "r" | "rx" | "ry" | "stroke-width" | "stroke-dashoffset"
    )
    .then(|| value.trim().parse::<f64>().ok())
    .flatten()
    .map(|number| format!("{number}px"))
}

// a page reads its own zoom back as a number
fn zoom_factor(property: &str, value: &str) -> Option<String> {
    (property == "zoom").then(|| {
        let factor = crate::zoom::parse_factor(value).unwrap_or(1.0);
        css_number(f64::from(factor))
    })
}

// a style in the element's own pixels, which is how getComputedStyle reports a zoomed one
fn unzoomed_style(compute: impl Fn() -> Option<(Style, f32)>) -> Option<(Style, f32)> {
    let computed = compute()?;
    if computed.0.zoom == 1.0 {
        return Some(computed);
    }
    let _zoom = crate::css::use_zoom(1.0);
    compute()
}

fn insert_logical_values(values: &mut BTreeMap<String, String>, style: &Style) {
    for &logical in LOGICAL {
        if let Some(value) = crate::css::physical_longhand(logical, style.writing_mode, style.rtl)
            .and_then(|physical| values.get(physical).cloned())
        {
            values.insert(logical.to_string(), value);
        }
    }
}

const INHERITED: &[(&str, &str)] = &[
    ("text-emphasis-color", "currentcolor"),
    ("fill", "rgb(0, 0, 0)"),
    ("-webkit-text-fill-color", "currentcolor"),
    ("-webkit-text-stroke-color", "currentcolor"),
    ("clip-rule", "nonzero"),
    ("color-interpolation", "srgb"),
    ("color-interpolation-filters", "linearrgb"),
    ("color-rendering", "auto"),
    ("dominant-baseline", "auto"),
    ("fill-opacity", "1"),
    ("fill-rule", "nonzero"),
    ("font-language-override", "normal"),
    ("font-palette", "normal"),
    ("font-size-adjust", "none"),
    ("font-synthesis-small-caps", "auto"),
    ("font-synthesis-style", "auto"),
    ("font-synthesis-weight", "auto"),
    ("font-variant-alternates", "normal"),
    ("font-variant-caps", "normal"),
    ("font-variant-east-asian", "normal"),
    ("font-variant-emoji", "normal"),
    ("font-variant-ligatures", "normal"),
    ("font-variant-numeric", "normal"),
    ("font-variant-position", "normal"),
    ("font-variation-settings", "normal"),
    ("forced-color-adjust", "auto"),
    ("image-rendering", "auto"),
    ("hyphenate-character", "auto"),
    ("hyphenate-limit-chars", "auto"),
    ("image-orientation", "from-image"),
    ("interpolate-size", "numeric-only"),
    ("marker-end", "none"),
    ("marker-mid", "none"),
    ("marker-start", "none"),
    ("math-depth", "0"),
    ("math-shift", "normal"),
    ("math-style", "normal"),
    ("print-color-adjust", "economy"),
    ("-webkit-font-smoothing", "auto"),
    ("-webkit-tap-highlight-color", "rgba(0, 0, 0, 0.18)"),
    ("ruby-align", "space-around"),
    ("ruby-overhang", "auto"),
    ("shape-rendering", "auto"),
    ("speak", "normal"),
    ("stroke-dasharray", "none"),
    ("stroke-dashoffset", "0px"),
    ("stroke-linecap", "butt"),
    ("stroke-linejoin", "miter"),
    ("stroke-miterlimit", "4"),
    ("stroke-opacity", "1"),
    ("text-anchor", "start"),
    ("text-autospace", "no-autospace"),
    ("text-combine-upright", "none"),
    ("text-decoration-skip-ink", "auto"),
    ("text-emphasis-position", "over"),
    ("text-justify", "auto"),
    ("text-spacing-trim", "normal"),
    ("text-underline-position", "auto"),
    ("scrollbar-color", "auto"),
    ("text-box-edge", "auto"),
    ("cursor", "auto"),
    ("pointer-events", "auto"),
    ("white-space", "normal"),
    ("word-break", "normal"),
    ("overflow-wrap", "normal"),
    ("word-spacing", "0px"),
    ("direction", "ltr"),
    ("font-variant", "normal"),
    ("list-style-type", "disc"),
    ("text-indent", "0px"),
    ("caret-color", "auto"),
    ("color-scheme", "normal"),
    ("list-style-position", "outside"),
    ("list-style-image", "none"),
    ("text-shadow", "none"),
    ("hyphens", "manual"),
    ("tab-size", "8"),
    ("writing-mode", "horizontal-tb"),
    ("text-rendering", "auto"),
    ("border-collapse", "separate"),
    ("border-spacing", "0px"),
    ("empty-cells", "show"),
    ("caption-side", "top"),
    ("accent-color", "auto"),
    ("font-feature-settings", "normal"),
    ("font-kerning", "auto"),
    ("line-break", "auto"),
    ("image-rendering", "auto"),
    ("text-align-last", "auto"),
    ("text-underline-offset", "auto"),
    ("text-underline-position", "auto"),
    ("font-optical-sizing", "auto"),
    ("text-orientation", "mixed"),
    ("orphans", "2"),
    ("widows", "2"),
    ("paint-order", "normal"),
    ("stroke", "none"),
    ("stroke-width", "1px"),
    ("text-size-adjust", "auto"),
    ("ruby-position", "over"),
    ("text-emphasis-style", "none"),
];

const COMPUTED: &[&str] = &[
    "visibility",
    "-webkit-text-stroke-width",
    "contain",
    "display",
    "text-wrap",
    "text-wrap-mode",
    "text-wrap-style",
    "white-space-collapse",
    "quotes",
    "font-style",
    "font-stretch",
    "position",
    "color",
    "background-color",
    "box-shadow",
    "opacity",
    "font-size",
    "font-weight",
    "font-family",
    "line-height",
    "width",
    "height",
    "margin-top",
    "margin-right",
    "margin-bottom",
    "margin-left",
    "padding-top",
    "padding-right",
    "padding-bottom",
    "padding-left",
    "border-top-width",
    "border-right-width",
    "border-bottom-width",
    "border-left-width",
    "border-top-style",
    "border-right-style",
    "border-bottom-style",
    "border-left-style",
    "outline-color",
    "scroll-margin-top",
    "scroll-margin-right",
    "scroll-margin-bottom",
    "scroll-margin-left",
    "scroll-padding-top",
    "scroll-padding-right",
    "scroll-padding-bottom",
    "scroll-padding-left",
    "transform-origin",
    "perspective-origin",
    "outline-style",
    "outline-width",
    "border-top-color",
    "border-right-color",
    "border-bottom-color",
    "border-left-color",
    "border-top-left-radius",
    "border-top-right-radius",
    "border-bottom-right-radius",
    "border-bottom-left-radius",
    "top",
    "right",
    "bottom",
    "left",
    "z-index",
    "overflow-anchor",
    "overflow-x",
    "overflow-y",
    "flex-direction",
    "flex-grow",
    "justify-content",
    "align-content",
    "align-items",
    "align-self",
    "justify-items",
    "justify-self",
    "row-gap",
    "column-gap",
    "text-align",
    "text-transform",
    "text-indent",
    "tab-size",
    "letter-spacing",
    "word-spacing",
];

// blink prints css numbers to six significant digits
// a number as Blink prints CSS numbers, printf's %g with six significant digits: exponent
// form below 1e-4 or from 1e6, and no trailing zeros
pub(super) fn css_number(value: f64) -> String {
    if value == 0.0 || !value.is_finite() {
        return if value.is_finite() {
            "0".into()
        } else {
            number_to_string(value)
        };
    }
    let formatted = format!("{:.5e}", value.abs());
    let (mantissa, exponent) = formatted.split_once('e').expect("exponent form");
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let exponent: i32 = exponent.parse().expect("an exponent");
    let sign = if value < 0.0 { "-" } else { "" };
    let trim = |text: String| {
        if !text.contains('.') {
            return text;
        }
        text.trim_end_matches('0').trim_end_matches('.').to_string()
    };
    if !(-4..6).contains(&exponent) {
        let mantissa = trim(format!("{}.{}", &digits[..1], &digits[1..]));
        let exponent_sign = if exponent < 0 { '-' } else { '+' };
        return format!("{sign}{mantissa}e{exponent_sign}{:02}", exponent.abs());
    }
    let point = exponent + 1;
    let text = if point <= 0 {
        format!("0.{}{digits}", "0".repeat((-point) as usize))
    } else {
        let point = point as usize;
        format!("{}.{}", &digits[..point], &digits[point..])
    };
    format!("{sign}{}", trim(text))
}

// url() references made absolute and quoted, as computed values carry them
fn absolute_urls(value: &str, base: &crate::AppUrl) -> String {
    let mut output = String::new();
    let mut rest = value;
    while let Some(start) = rest.find("url(") {
        let Some((reference, end)) = crate::css::url_body(&rest[start + 4..]) else {
            break;
        };
        output.push_str(&rest[..start]);
        let resolved = base
            .resolve(&reference)
            .map_or(reference, |url| url.to_string());
        output.push_str(&format!("url(\"{}\")", resolved.replace('"', "\\\"")));
        rest = &rest[start + 4 + end + 1..];
    }
    output.push_str(rest);
    output
}

// a transform list resolved against the border box, as matrix() or matrix3d()
fn transform_matrix(value: &str, width: f32, height: f32, font_size: f32) -> Option<String> {
    let ops = crate::transform::parse_transform_list(value)?;
    let matrix = ops
        .iter()
        .fold(crate::transform::Matrix::IDENTITY, |matrix, op| {
            matrix.multiply(&op.matrix(width, height, font_size))
        });
    let m = matrix.0;
    let flat = [2, 3, 6, 7, 8, 9, 11, 14]
        .iter()
        .all(|&index| m[index] == 0.0)
        && m[10] == 1.0
        && m[15] == 1.0;
    let text = |indices: &[usize]| {
        indices
            .iter()
            .map(|&index| css_number(f64::from(m[index])))
            .collect::<Vec<_>>()
            .join(", ")
    };
    Some(if flat {
        format!("matrix({})", text(&[0, 1, 4, 5, 12, 13]))
    } else {
        format!("matrix3d({})", text(&(0..16).collect::<Vec<_>>()))
    })
}

// a laid out grid's tracks in pixels, with the line names the template gave between them
fn grid_track_text(tracks: &crate::layout::GridTracks, axis: usize, zoom: f32) -> Option<String> {
    let sizes = &tracks.sizes[axis];
    if sizes.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    for line in 0..=sizes.len() {
        let names = tracks.names[axis]
            .iter()
            .filter(|(at, _)| *at == line)
            .map(|(_, name)| name.as_str())
            .collect::<Vec<_>>();
        if !names.is_empty() {
            parts.push(format!("[{}]", names.join(" ")));
        }
        if let Some(&size) = sizes.get(line) {
            parts.push(px(size / zoom));
        }
    }
    Some(parts.join(" "))
}

fn px(value: f32) -> String {
    format!("{}px", css_number(f64::from(value)))
}

pub(super) fn color_text(color: crate::Color) -> String {
    if color.alpha == 255 {
        format!("rgb({}, {}, {})", color.red, color.green, color.blue)
    } else {
        // the shortest alpha of two or three places that names the same byte
        let exact = f64::from(color.alpha) / 255.0;
        let short = (exact * 100.0).round() / 100.0;
        let alpha = if (short * 255.0).round() as u8 == color.alpha {
            short
        } else {
            (exact * 1000.0).round() / 1000.0
        };
        format!(
            "rgba({}, {}, {}, {})",
            color.red,
            color.green,
            color.blue,
            number_to_string(alpha)
        )
    }
}

pub(super) fn camel_case(property: &str) -> String {
    let mut result = String::new();
    let mut upper = false;
    for character in property.chars() {
        if character == '-' {
            upper = true;
        } else if upper {
            result.push(character.to_ascii_uppercase());
            upper = false;
        } else {
            result.push(character);
        }
    }
    result
}

// the layout a script's read of a box last made, together with its wake time and repaint-only motion
pub(crate) type MeasuredFrame = (Rc<LayoutDocument>, Option<u64>, Option<crate::css::Motion>);

#[cfg_attr(debug_assertions, inline(never))]
fn parent_display(
    stylesheet: &crate::css::Stylesheet,
    document: &Document,
    node: NodeId,
    state: &StyleState,
) -> Option<crate::Display> {
    // an element without a box of its own leaves its children to the element around it
    document
        .event_ancestors(node)
        .filter(|&above| document.element(above).is_some())
        .filter_map(|above| stylesheet.computed_style(document, above, state))
        .map(|(style, _)| style.display)
        .find(|&display| display != crate::Display::Contents)
}

fn current_declarations(
    sheet: &Stylesheet,
    document: &Document,
    state: &StyleState,
    node: NodeId,
    pseudo: Option<crate::css::PseudoElement>,
) -> Rc<BTreeMap<String, String>> {
    sheet.current_values(crate::css::StyleContext {
        document,
        node,
        pseudo,
        parent_font_size: 16.0,
        parent_color: crate::Color::BLACK,
        parent_weight: FontWeight::NORMAL,
        parent_text: crate::css::SharedText::default(),
        state,
    })
}

fn css_zoom(
    sheet: &Stylesheet,
    document: &Document,
    state: &StyleState,
    mut node: NodeId,
) -> Option<f32> {
    // svg coordinates stay in user space even when a nested element has its own zoom
    let mut factor = 1.0;
    while crate::css::inside_drawing(document, node) {
        if let Some(zoom) = current_declarations(sheet, document, state, node, None)
            .get("zoom")
            .and_then(|v| crate::zoom::parse_factor(v))
        {
            factor *= zoom;
        }
        node = document.parent(node)?;
    }
    let (style, _) = sheet.computed_style(document, node, state)?;
    Some(factor * style.zoom)
}

fn is_flex_or_grid(display: Option<crate::Display>) -> bool {
    is_grid(display)
        || matches!(
            display,
            Some(crate::Display::Flex | crate::Display::InlineFlex)
        )
}

fn is_grid(display: Option<crate::Display>) -> bool {
    matches!(
        display,
        Some(crate::Display::Grid | crate::Display::InlineGrid)
    )
}

// when a page's document reached each part of its loading, zero until it does
#[derive(Clone, Copy, Default)]
pub(super) struct ResizeSizes {
    pub(super) rect: Rect,
    pub(super) content: (f32, f32),
    pub(super) border: (f32, f32),
    pub(super) physical: (f32, f32),
}

#[derive(Default)]
pub(super) struct LoadTimes {
    pub(super) interactive: f64,
    pub(super) content_start: f64,
    pub(super) content_end: f64,
    pub(super) complete: f64,
    pub(super) load_start: f64,
    pub(super) load_end: f64,
}

impl LoadTimes {
    pub(super) fn named(&self) -> impl Iterator<Item = (&'static str, f64)> + use<> {
        [
            ("domInteractive", self.interactive),
            ("domContentLoadedEventStart", self.content_start),
            ("domContentLoadedEventEnd", self.content_end),
            ("domComplete", self.complete),
            ("loadEventStart", self.load_start),
            ("loadEventEnd", self.load_end),
        ]
        .into_iter()
    }
}

impl ScriptRuntime {
    pub(crate) fn set_layout_inputs(&mut self, inputs: Rc<RefCell<LayoutInputs>>) {
        self.layout_inputs = Some(inputs);
        *self.measured.borrow_mut() = None;
    }

    // the style state a layout of the document runs with right now
    pub(crate) fn current_style_state(&self) -> Option<StyleState> {
        let inputs = self.layout_inputs.as_ref()?.borrow();
        Some(self.layout_state(&inputs))
    }

    // starts, replaces and cancels what the styles call for as they stand now, as a frame and
    // a script that reads a style or a box both do first
    pub(crate) fn settle_motion(&self, viewport: Size) -> bool {
        let Some(inputs) = self
            .layout_inputs
            .as_ref()
            .filter(|_| !self.frame_unrendered)
        else {
            return false;
        };
        let state = StyleState {
            viewport_width: viewport.width,
            viewport_height: viewport.height,
            ..self.selected_state(&inputs.borrow())
        };
        let inputs = &mut *inputs.borrow_mut();
        let changed = inputs
            .motion
            .settle(&self.document.borrow(), &inputs.stylesheet, state);
        inputs.show_motion();
        changed
    }

    pub(super) fn settle_motion_for_read(&self) -> bool {
        let _profile = crate::profile::scope("script: motion settled for a read");
        self.settle_motion(Size {
            width: self.viewport.width,
            height: self.viewport.height,
        })
    }

    // what selectors and conditions match against, with nothing in motion
    fn selected_state(&self, inputs: &LayoutInputs) -> StyleState {
        let extras = &inputs.extras;
        // a frame's inputs hold what its elements' state is by the nodes of its copy
        let mut state = if self.in_frame_view {
            StyleState {
                transitions: Shared::default(),
                animation_clocks: Shared::default(),
                image_sizes: Shared::default(),
                marker_images: Shared::default(),
                pictures: Shared::default(),
                ..extras.clone()
            }
        } else {
            self.style_state(extras.hovered)
        };
        state.hovered_part = extras.hovered_part;
        state.active_part = extras.active_part;
        state.viewport_width = self.viewport.width;
        state.viewport_height = self.viewport.height;
        state.color_scheme = extras.color_scheme;
        state.reduced_motion = extras.reduced_motion;
        state.overlay_scrollbars = extras.overlay_scrollbars;
        state.forced_colors = extras.forced_colors;
        state.font_sizes = extras.font_sizes;
        if !self.in_frame_view {
            state.clock = self.clock;
        }
        // the last measurement knows container sizes the page's own layout may not yet
        state.container_sizes = self.measured.borrow().as_ref().map_or_else(
            || extras.container_sizes.clone(),
            |measured| measured.state.container_sizes.clone(),
        );
        state
    }

    fn layout_state(&self, inputs: &LayoutInputs) -> StyleState {
        let extras = &inputs.extras;
        let mut state = self.selected_state(inputs);
        state.transitions = extras.transitions.clone();
        state.animation_clocks = extras.animation_clocks.clone();
        state.image_sizes = extras.image_sizes.clone();
        state.marker_images = extras.marker_images.clone();
        state.pictures = extras.pictures.clone();
        state.revealed = self.revealed.borrow().clone();
        // a canvas and a video know their own sizes before the page has first laid out
        let lists = self.element_lists();
        if !lists[2].is_empty() || !lists[3].is_empty() {
            let mut update = |node, natural| {
                if state.image_sizes.get(&node) != Some(&natural) {
                    state.image_sizes.make_mut().insert(node, natural);
                }
            };
            let document = self.document.borrow();
            for &node in &lists[2] {
                let size = super::canvas_size(&document, node);
                update(node, crate::image::Natural::of(size));
            }
            drop(document);
            if !self.in_frame_view {
                for &node in &lists[3] {
                    update(node, self.natural_video(node));
                }
            }
        }
        state
    }

    // script reads styles as the document's style elements and stylesheet links now stand
    pub(super) fn refresh_stylesheet(&self) {
        let Some(inputs) = &self.layout_inputs else {
            return;
        };
        if inputs.borrow().sheets_version == self.document.borrow().sheets_version() {
            return;
        }
        let base = self
            .document_base()
            .unwrap_or_else(|| self.location.borrow().clone());
        self.refresh_sheet_of(&self.document.borrow(), inputs, &base);
    }

    pub(super) fn refresh_sheet_of(
        &self,
        document: &Document,
        inputs: &RefCell<LayoutInputs>,
        base: &AppUrl,
    ) {
        // borrowed, as the bundle holds every asset of the app and this runs on each read of
        // a box or a style
        let empty = crate::navigation::ResourceBundle::default();
        let resources = self.resources.as_ref().unwrap_or(&empty);
        let provider = self.resource_provider.as_deref();
        let page = self.cors_page();
        let load = crate::navigation::SheetLoader::Page {
            resources,
            provider,
            origin: page.as_deref(),
            client: None,
        };
        crate::navigation::refresh_stylesheet(document, inputs, base, &load);
    }

    // takes the last measured layout on to the document as it is now where what was written since
    // left every box as it was, and says whether any of them is painted otherwise
    fn follow_writes(&self, inputs: &LayoutInputs, state: &StyleState) -> bool {
        let document = self.document.borrow();
        let version = document.version();
        let sheet = &inputs.stylesheet;
        let stylesheet = crate::navigation::SheetIdentity::of(sheet);
        let Ok(mut measured) = self.measured.try_borrow_mut() else {
            return false;
        };
        let Some(last) = measured
            .as_mut()
            .filter(|last| last.version != version || last.stylesheet != stylesheet)
        else {
            return false;
        };
        let head = document.plain_head();
        let Some(last) = Some(last).filter(|last| {
            let before = last.stylesheet.sheet();
            before.lineage() == sheet.lineage()
                // the sizes of query containers are written down only where the sheet asks
                && (before.reads_container_sizes() || !sheet.reads_container_sizes())
                && last.faces == inputs.fonts.web_face_changes()
                && !last.sizes_dirty
                && document.reads_alike_since(last.stamp, head)
                && !sheet.may_read_written(&document, last.stamp)
        }) else {
            return false;
        };
        let styles = crate::css::memoize_styles();
        let root = (state.root).or_else(|| crate::css::root_element(&document));
        let rooted = StyleState {
            root,
            ..state.clone()
        };
        let checked = sheet.check_styles(&document, &rooted);
        let restyles = sheet.restyled_since(last.checked);
        let head = head.filter(|&head| sheet.hides_head(&document, head, &rooted, &restyles));
        if head.is_none() && !document.reads_alike_since(last.stamp, None) {
            return false;
        }
        let shown =
            |node| Some(node) != head && !document.ancestors(node).any(|above| Some(above) == head);
        let Some(repainted) = restyles.repaint_only(shown) else {
            return false;
        };
        drop(styles);
        if cfg!(feature = "recheck") && last.state.eq_for_measured(state) {
            let clock = last.state.clock;
            let again = StyleState {
                clock,
                ..state.clone()
            };
            let again = self.run_layout(inputs, &again);
            assert!(
                again.box_index() == last.layout.box_index(),
                "a write moved a box and was taken not to"
            );
        }
        last.version = version;
        last.stylesheet = stylesheet;
        last.stamp = document.change_stamp();
        last.checked = checked;
        last.paint_dirty |= repainted;
        repainted
    }

    // takes the last measured layout on to the clock as it is now where only transforms move, and
    // says whether it could
    fn follow_motion_of_boxes(&self, inputs: &LayoutInputs, state: &StyleState) -> bool {
        let document = self.document.borrow();
        let mut measured = self.measured.borrow_mut();
        let Some(last) = measured.as_mut().filter(|last| {
            !last.sizes_dirty
                && last.version == document.version()
                && last.stylesheet == crate::navigation::SheetIdentity::of(&inputs.stylesheet)
                && last.state.eq_for_measured(state)
        }) else {
            return false;
        };
        let Some(motion) = last.motion.as_ref().filter(|motion| motion.moves) else {
            return false;
        };
        let viewport = Size {
            width: self.viewport.width,
            height: self.viewport.height,
        };
        let _fonts = self.viewport_fonts();
        let mut now = state.clone();
        inputs
            .stylesheet
            .populate_custom_properties(&document, &mut now);
        let before = StyleState {
            clock: last.state.clock,
            ..now.clone()
        };

        let outer = crate::css::take_animation_wake();
        let layout = crate::layout::repaint_motion(
            &document,
            &inputs.stylesheet,
            viewport,
            [&before, &now],
            (motion, &last.layout),
        );
        let wake = crate::css::take_animation_wake();
        crate::css::restore_animation_wake(outer.into_iter().chain(wake).min());
        let Some(layout) = layout else {
            return false;
        };
        #[cfg(feature = "recheck")]
        {
            let fresh = self.run_layout(inputs, state);
            crate::layout::assert_patched(&layout, &fresh);
        }
        last.state.clock = state.clock;
        last.wake_at = wake.map(|delay| state.clock.saturating_add(delay));
        last.holds_until = last.wake_at.filter(|_| state.transitions.is_empty());
        last.show(Rc::new(layout));
        true
    }

    pub(super) fn viewport_fonts(&self) -> Option<crate::font::ActiveFonts> {
        self.layout_inputs.as_ref().map(|inputs| {
            crate::font::use_fonts(
                inputs.borrow().fonts.clone(),
                self.viewport.device_pixel_ratio,
            )
        })
    }

    // a scroll offset depends on the limits even before the next layout moves the descendants
    pub(super) fn fixed_scroll_metrics(
        &self,
        node: NodeId,
    ) -> Option<(crate::layout::ScrollSpan, f32)> {
        if self.frame_unrendered || self.in_frame_view || self.measure_pinned.get() {
            return None;
        }
        let inputs = self.layout_inputs.as_ref()?;
        self.refresh_stylesheet();
        let inputs = inputs.borrow();
        let measured = self.measured.borrow();
        let measured = measured.as_ref()?;
        if measured.sizes_dirty
            || measured.version != self.document.borrow().version()
            || measured.stylesheet != crate::navigation::SheetIdentity::of(&inputs.stylesheet)
        {
            return None;
        }
        let mut state = self.layout_state(&inputs);
        if measured.timeless {
            state.clock = measured.state.clock;
        }
        if !measured.state.eq_ignoring_scroll(&state) {
            return None;
        }
        measured.layout.fixed_scroll_metrics(node)
    }

    pub(super) fn tracked_scroller(&self, node: NodeId) -> bool {
        self.measured
            .borrow()
            .as_ref()
            .is_some_and(|last| last.layout.scroll_paths.contains_key(&node))
    }

    // keep the previous geometry until a late image or font has moved the anchor
    pub(super) fn invalidate_sizes(&mut self) {
        let scrolled = self.has_scrolled();
        if let Some(measured) = self.measured.get_mut().as_mut()
            && (scrolled || !measured.layout.scroll_paths.is_empty())
        {
            measured.sizes_dirty = true;
            self.computed_styles = None;
            self.computed_style_template = None;
        } else {
            self.clear_measured();
        }
    }

    // script reads and painted frames share one previous layout and one scroll position
    pub(crate) fn anchor_scroll(
        &self,
        state: &mut StyleState,
        layout: &mut LayoutDocument,
        rebuild: impl FnOnce(&StyleState) -> LayoutDocument,
    ) {
        if state.scroll_offsets.is_empty() && layout.scroll_paths.is_empty() {
            return;
        }
        let measured = self.measured.borrow();
        let Some(last) = measured.as_ref() else {
            return;
        };
        if last.layout.viewport != layout.viewport
            || last.state.resolution != state.resolution
            || last.layout.root.node != layout.root.node
        {
            return;
        }
        let _fonts = self.viewport_fonts();
        let document = self.document.borrow();
        let mut scrolls = self.scrolls.borrow_mut();
        let positions = state.scroll_offsets.clone();
        let mut changed = Vec::new();
        let snapped = layout
            .scroll_paths
            .keys()
            .filter(|id| !positions.contains_key(id));
        for &node in positions.keys().chain(snapped) {
            if self.smooth_scrolls.contains_key(&node) {
                continue;
            }
            let preferred = scrolls.anchors.get(&node).copied();
            let Some(followed) = layout.scroll_adjustment(
                &document,
                &last.layout,
                node,
                preferred,
                &last.state,
                state,
            ) else {
                scrolls.anchors.remove(&node);
                continue;
            };
            scrolls.anchors.insert(node, followed.anchor);
            if followed.moved != (0.0, 0.0) {
                let way = scrolls.followed.entry(node).or_default();
                *way = (way.0 + followed.moved.0, way.1 + followed.moved.1);
            }
            if let Some(offset) = followed.offset {
                state.scroll_offsets.make_mut().insert(node, offset);
                scrolls.offsets.insert(node, offset);
                if !scrolls.adjusted.contains(&node) {
                    scrolls.adjusted.push(node);
                }
                changed.push((node, offset));
            }
        }
        drop(scrolls);
        if changed
            .into_iter()
            .any(|(node, offset)| !layout.apply_scroll_adjustment(node, offset))
        {
            *layout = rebuild(state);
        }
    }

    pub(crate) fn take_followed(&self) -> BTreeMap<NodeId, (f32, f32)> {
        std::mem::take(&mut self.scrolls.borrow_mut().followed)
    }

    // a fresh layout when the document or its state changed since the last measurement
    pub(super) fn measure(&self) -> Option<std::cell::Ref<'_, MeasuredLayout>> {
        let _profile = crate::profile::scope("script: measure");
        if self.frame_unrendered {
            return None;
        }
        if self.measure_pinned.get() && self.measured.borrow().is_some() {
            return std::cell::Ref::filter_map(self.measured.borrow(), Option::as_ref).ok();
        }
        self.refresh_stylesheet();
        let inputs_cell = self.layout_inputs.as_ref()?;
        let mut inputs = inputs_cell.borrow();
        let mut state = self.layout_state(&inputs);
        if self.follow_writes(&inputs, &state) {
            // a transition starts from the styles that a read has seen
            drop(inputs);
            self.settle_motion_for_read();
            inputs = inputs_cell.borrow();
            state = self.layout_state(&inputs);
        }
        let stylesheet = crate::navigation::SheetIdentity::of(&inputs.stylesheet);
        let version = self.document.borrow().version();
        // whether the time since left every box where it was
        let stands = |measured: &MeasuredLayout, clock: u64| {
            // a stepping animation shows the same thing until its next step
            let held = measured
                .holds_until
                .is_some_and(|until| (measured.state.clock..until).contains(&clock));
            // motion that draws no box elsewhere leaves the geometry as it is, and one that only
            // does that leaves the sizes
            let paint_only = measured.motion.as_ref().is_some_and(|motion| {
                !motion.moves || self.sizes_only.get() && motion.scenes.is_empty()
            });
            measured.state.clock == clock || measured.timeless || held || paint_only
        };
        let stale = self.measured.borrow().as_ref().is_none_or(|measured| {
            measured.sizes_dirty
                || measured.version != version
                || measured.stylesheet != stylesheet
                || !measured.state.eq_for_measured(&state)
                || !stands(measured, state.clock)
        });
        // what has moved as well since is followed from where the page is scrolled to
        let scrolled = self.measured.borrow().as_ref().and_then(|measured| {
            if !stale
                || measured.sizes_dirty
                || measured.version != version
                || measured.stylesheet != stylesheet
                || measured.state.scroll_offsets == state.scroll_offsets
            {
                return None;
            }
            let then = StyleState {
                clock: measured.state.clock,
                ..state.clone()
            };
            if !measured.state.eq_ignoring_scroll(&then) {
                return None;
            }
            let _fonts = self.viewport_fonts();
            crate::layout::rescroll(&measured.layout, &state.scroll_offsets)
        });
        if let Some(layout) = scrolled {
            let settled = self.measured.borrow_mut().as_mut().is_some_and(|measured| {
                measured.state.scroll_offsets = state.scroll_offsets.clone();
                measured.boxes = RefCell::new(BoxCache::default());
                measured.lines = RefCell::default();
                measured.layout = Rc::new(layout);
                measured.placed = crate::css::next_identity();
                stands(measured, state.clock)
            });
            if settled {
                return std::cell::Ref::filter_map(self.measured.borrow(), Option::as_ref).ok();
            }
        }
        if stale {
            drop(inputs);
            self.settle_motion_for_read();
            let mut marker_images = None;
            let inputs = inputs_cell.borrow();
            let mut state = self.layout_state(&inputs);
            if self.follow_motion_of_boxes(&inputs, &state) {
                return std::cell::Ref::filter_map(self.measured.borrow(), Option::as_ref).ok();
            }
            if let Some(measured) = self.measured.borrow().as_ref() {
                crate::profile::count(if measured.version != version {
                    "measure: again, document changed"
                } else if measured.stylesheet != stylesheet {
                    "measure: again, sheet changed"
                } else if measured.state.eq_for_measured(&state) {
                    "measure: again, clock moved under a timed layout"
                } else {
                    "measure: again, state changed"
                });
            }
            let reported = crate::css::clock_reads();
            let outer_wake = crate::css::take_animation_wake();
            let outer_motion = crate::css::push_motion();
            let mut layout = self.run_layout(&inputs, &state);
            if crate::navigation::size_markers(&layout, &mut state, |url| self.held_image(url)) {
                layout = self.run_layout(&inputs, &state);
                marker_images = Some(state.marker_images.clone());
            }
            crate::layout::settle_containers(
                &inputs.stylesheet,
                &mut state,
                &mut layout,
                |state| self.run_layout(&inputs, state),
            );
            self.anchor_scroll(&mut state, &mut layout, |state| {
                self.run_layout(&inputs, state)
            });
            let motion = crate::css::pop_motion(outer_motion);
            let wake = crate::css::take_animation_wake();
            crate::css::restore_animation_wake(match (outer_wake, wake) {
                (Some(outer), Some(own)) => Some(outer.min(own)),
                (outer, own) => outer.or(own),
            });
            let wake_at = wake.map(|delay| state.clock.saturating_add(delay));
            *self.measured.borrow_mut() = Some(MeasuredLayout {
                version,
                stamp: self.document.borrow().change_stamp(),
                checked: stylesheet.sheet().last_check(),
                faces: inputs.fonts.web_face_changes(),
                sized: crate::css::next_identity(),
                placed: crate::css::next_identity(),
                stylesheet,
                timeless: crate::css::clock_reads() == reported && state.transitions.is_empty(),
                holds_until: wake_at.filter(|_| state.transitions.is_empty()),
                wake_at,
                motion,
                paint_dirty: false,
                sizes_dirty: false,
                state,
                boxes: RefCell::new(BoxCache::default()),
                lines: RefCell::default(),
                layout: Rc::new(layout),
            });
            drop(inputs);
            if let Some(marker_images) = marker_images {
                inputs_cell.borrow_mut().extras.marker_images = marker_images;
            }
        }
        std::cell::Ref::filter_map(self.measured.borrow(), Option::as_ref).ok()
    }

    pub(crate) fn measure_layout(&self) -> Option<Rc<LayoutDocument>> {
        self.measure().map(|m| m.layout.clone())
    }

    #[cfg_attr(debug_assertions, inline(never))]
    pub(super) fn view_transition_timing(&self, names: &[String]) -> (u64, bool, bool) {
        let Some(inputs_cell) = &self.layout_inputs else {
            return (0, false, false);
        };
        self.refresh_stylesheet();
        let inputs = inputs_cell.borrow();
        let state = self.layout_state(&inputs);
        if state.reduced_motion {
            return (0, false, true);
        }
        let document = self.document.borrow();
        let Some(root_el) = document.document_element() else {
            return (0, false, false);
        };
        let default_timing = (250_u64, 0_u64, crate::css::Timing::EASE);
        let parent = (
            16.0_f32,
            crate::css::Color::BLACK,
            crate::css::FontWeight::NORMAL,
            crate::css::SharedText::default(),
        );
        let mut max_end = 0_u64;
        let mut has_author_rule = false;
        let pseudos_for = |vt_name: crate::css::ViewTransitionName| {
            let target = crate::css::ViewTransitionTarget::Named(vt_name);
            [
                crate::css::PseudoElement::ViewTransitionGroup(target),
                crate::css::PseudoElement::ViewTransitionImagePair(target),
                crate::css::PseudoElement::ViewTransitionOld(target),
                crate::css::PseudoElement::ViewTransitionNew(target),
            ]
        };
        for name in names {
            let vt_name = crate::css::ViewTransitionName::intern(name);
            let mut inherited = default_timing.clone();
            for (idx, pseudo) in pseudos_for(vt_name).into_iter().enumerate() {
                let (_, dur, del, tim, custom) = inputs.stylesheet.view_transition_pseudo_style(
                    &document,
                    root_el,
                    pseudo,
                    false,
                    crate::css::PointerEvents::Auto,
                    0,
                    parent.clone(),
                    &state,
                    &inherited,
                );
                if custom || dur != default_timing.0 || del != 0 {
                    has_author_rule = true;
                }
                max_end = max_end.max(del.saturating_add(dur));
                if idx < 2 {
                    inherited = (dur, del, tim);
                }
            }
        }
        (max_end, has_author_rule, false)
    }

    // the layout a script's read of a box last made, when the frame about to be laid out is
    // that same layout: the same document, sheet, state and effective clock
    pub(crate) fn measured_layout(
        &self,
        stylesheet: crate::navigation::SheetIdentity,
        state: &mut StyleState,
    ) -> Option<MeasuredFrame> {
        if let Some(inputs) = &self.layout_inputs {
            self.follow_writes(&inputs.borrow(), state);
        }
        let version = self.document.borrow().version();
        let measured = self.measured.borrow();
        let measured = measured.as_ref()?;
        let same = measured.state.eq_for_measured(state);
        let held = measured
            .holds_until
            .is_some_and(|until| (measured.state.clock..until).contains(&state.clock));
        let same_moment = measured.timeless || measured.state.clock == state.clock || held;
        (!measured.paint_dirty
            && !measured.sizes_dirty
            && measured.version == version
            && measured.stylesheet == stylesheet
            && same
            && same_moment)
            .then(|| {
                // keep subsequent box reads from comparing equal image tables entry by entry
                state.image_sizes = measured.state.image_sizes.clone();
                (
                    measured.layout.clone(),
                    measured.wake_at,
                    measured.motion.clone(),
                )
            })
    }

    // adopts a fresh frame layout so subsequent script reads share the same tree
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn adopt_measured_layout(
        &self,
        version: u64,
        stylesheet: crate::navigation::SheetIdentity,
        state: StyleState,
        timeless: bool,
        wake_at: Option<u64>,
        motion: Option<crate::css::Motion>,
        layout: Rc<LayoutDocument>,
    ) {
        if state.viewport_width != self.viewport.width
            || state.viewport_height != self.viewport.height
        {
            return;
        }
        let Some(inputs) = &self.layout_inputs else {
            return;
        };
        let faces = inputs.borrow().fonts.web_face_changes();
        let holds_until = wake_at.filter(|_| state.transitions.is_empty());
        *self.revealed.borrow_mut() = Default::default();
        *self.measured.borrow_mut() = Some(MeasuredLayout {
            version,
            stamp: self.document.borrow().change_stamp(),
            checked: stylesheet.sheet().last_check(),
            faces,
            sized: crate::css::next_identity(),
            placed: crate::css::next_identity(),
            stylesheet,
            timeless,
            holds_until,
            wake_at,
            motion,
            paint_dirty: false,
            sizes_dirty: false,
            state,
            boxes: RefCell::new(BoxCache::default()),
            lines: RefCell::default(),
            layout,
        });
    }

    // the boxes of the last measured layout and when they next change by themselves, where it is
    // of the state's own moment and of a page in motion
    pub(crate) fn boxes_in_motion(
        &self,
        stylesheet: &crate::navigation::SheetIdentity,
        state: &StyleState,
    ) -> Option<(Rc<LayoutDocument>, Option<u64>)> {
        let measured = self.measured.borrow();
        let measured = measured.as_ref()?;
        (measured.motion.is_some()
            && measured.state.clock == state.clock
            && !measured.paint_dirty
            && !measured.sizes_dirty
            && measured.version == self.document.borrow().version()
            && measured.stylesheet == *stylesheet
            && measured.state.eq_for_measured(state))
        .then(|| (measured.layout.clone(), measured.wake_at))
    }

    // takes over a frame that motion was patched into, for the reads of this moment to come
    pub(crate) fn adopt_motion(
        &self,
        stylesheet: &crate::navigation::SheetIdentity,
        state: &StyleState,
        (layout, wake_at): (&Rc<LayoutDocument>, Option<u64>),
    ) {
        let version = self.document.borrow().version();
        let mut measured = self.measured.borrow_mut();
        let Some(last) = measured.as_mut().filter(|last| {
            last.motion.is_some()
                && !last.paint_dirty
                && !last.sizes_dirty
                && last.version == version
                && last.stylesheet == *stylesheet
                && last.state.eq_for_measured(state)
        }) else {
            return;
        };
        last.state.clock = state.clock;
        last.wake_at = wake_at;
        last.holds_until = wake_at.filter(|_| state.transitions.is_empty());
        last.show(layout.clone());
    }

    // reads boxes through one measurement taken at the start, for a pass that runs no script
    pub(super) fn with_pinned_measure<T>(&mut self, pass: impl FnOnce(&mut Self) -> T) -> T {
        drop(self.measure());
        let outer = self.measure_pinned.replace(true);
        let result = pass(self);
        self.measure_pinned.set(outer);
        result
    }

    fn run_layout(&self, inputs: &LayoutInputs, state: &StyleState) -> LayoutDocument {
        let _fonts = crate::font::use_fonts(inputs.fonts.clone(), self.viewport.device_pixel_ratio);
        layout_with_state(
            &self.document.borrow(),
            &inputs.stylesheet,
            Size {
                width: self.viewport.width,
                height: self.viewport.height,
            },
            state,
        )
    }

    // lays out the contents that content-visibility: auto skipped around an element a script
    // asks about, which stands where it would once scrolled to
    fn reveal(&self, node: NodeId) {
        while let Some(skipping) = self.skipping_ancestor(node) {
            if !self.revealed.borrow_mut().make_mut().insert(skipping) {
                return;
            }
            let pinned = self.measure_pinned.replace(false);
            drop(self.measure());
            self.measure_pinned.set(pinned);
        }
    }

    // the innermost box around an element without one, when it is one that skips its contents
    fn skipping_ancestor(&self, node: NodeId) -> Option<NodeId> {
        let holder = {
            let measured = self.measure()?;
            if !measured.layout.root.has_auto_visibility {
                return None;
            }
            let document = self.document.borrow();
            if !measured.lookup_boxes(&document, node).is_empty() {
                return None;
            }
            std::iter::successors(document.event_parent(node), |&node| {
                document.event_parent(node)
            })
            .find(|&holder| !measured.lookup_boxes(&document, holder).is_empty())
            .filter(|&holder| measured.boxes_inside(&document, holder).is_empty())?
        };
        self.with_style(holder, |style, _| {
            style.content_visibility == crate::css::ContentVisibility::Auto
        })
        .filter(|&skips| skips)
        .map(|_| holder)
    }

    // finds at once what reading the boxes of each of these nodes would look for
    pub(super) fn look_up_boxes(&self, nodes: Vec<NodeId>) {
        if let Some(measured) = self.measure() {
            measured.look_up_inside(&self.document.borrow(), nodes);
        }
    }

    pub(super) fn node_boxes(&self, node: NodeId) -> Vec<BoxGeometry> {
        // frameworks read the sizes of elements they have yet to insert
        if !self.document.borrow().is_connected(node) {
            return Vec::new();
        }
        let Some(measured) = self.measure() else {
            return Vec::new();
        };
        let document = self.document.borrow();
        let found = measured.lookup_boxes(&document, node);
        if !found.is_empty() {
            return found;
        }
        // an inline element has no box of its own: it is the text and boxes inside it, one
        // rectangle per line
        // but a part of a drawing that draws nothing has no size, whatever is in it
        if document
            .element(node)
            .is_none_or(|element| element.namespace == crate::dom::Namespace::Svg)
        {
            return Vec::new();
        }
        if let Some(lines) = measured.lines.borrow().get(&node) {
            return lines.clone();
        }
        let mut lines: Vec<BoxGeometry> = Vec::new();
        // the lines by the half pixel they start in, as a page inside an inline has thousands
        let mut starting: HashMap<i64, Vec<usize>> = HashMap::default();
        for part in measured.boxes_inside(&document, node) {
            let rect = part.rect;
            let start = (f64::from(rect.y) * 2.0).floor() as i64;
            let near = (start - 1..=start + 1)
                .filter_map(|start| starting.get(&start))
                .flatten()
                .copied()
                .filter(|&line| (lines[line].rect.y - rect.y).abs() < 0.5)
                .min();
            match near {
                Some(line) => {
                    let line = &mut lines[line];
                    let left = line.rect.x.min(rect.x);
                    let right = (line.rect.x + line.rect.width).max(rect.x + rect.width);
                    let bottom = (line.rect.y + line.rect.height).max(rect.y + rect.height);
                    line.rect = Rect {
                        x: left,
                        y: line.rect.y,
                        width: right - left,
                        height: bottom - line.rect.y,
                    };
                    line.scrollport = line.rect;
                    let (a, b) = (line.client, part.client);
                    let (left, top) = (a.x.min(b.x), a.y.min(b.y));
                    line.client = Rect {
                        x: left,
                        y: top,
                        width: (a.x + a.width).max(b.x + b.width) - left,
                        height: (a.y + a.height).max(b.y + b.height) - top,
                    };
                }
                None => {
                    starting.entry(start).or_default().push(lines.len());
                    lines.push(BoxGeometry {
                        pixel_origin: part.pixel_origin,
                        rect,
                        client: part.client,
                        transform: part.transform,
                        border: Default::default(),
                        client_insets: (0.0, 0.0),
                        position: part.position,
                        scrollport: rect,
                        scroll_size: part.scroll_size,
                        margin: Default::default(),
                        inset: Default::default(),
                        moved: part.moved,
                        contains_absolute: false,
                        contains_fixed: false,
                        clips: [false; 2],
                        edge_base: None,
                        inline: true,
                        zoom: part.zoom,
                        content: None,
                    });
                }
            }
        }
        let mut kept = measured.lines.borrow_mut();
        kept.insert(node, lines.clone());
        lines
    }

    // the element on top at a viewport point, as cssom view's elementFromPoint finds it: text
    // answers with its element and a point over nothing with the root element
    pub(super) fn element_from_point(&self, x: f64, y: f64) -> Option<NodeId> {
        let (width, height) = (
            f64::from(self.viewport.width),
            f64::from(self.viewport.height),
        );
        if !(0.0..=width).contains(&x) || !(0.0..=height).contains(&y) {
            return None;
        }
        let measured = self.measure()?;
        let document = self.document.borrow();
        let hit = measured.layout.hit_test_where(x as f32, y as f32, |node| {
            crate::layout::is_inert(&document, node)
        });
        hit.into_iter()
            .flat_map(|node| std::iter::once(node).chain(document.ancestors(node)))
            .find(|&node| document.element(node).is_some())
            .or_else(|| document.document_element())
    }

    // the caret position at a viewport point, snapped to the nearest line as a click would place it
    pub(super) fn caret_from_point(&self, x: f64, y: f64) -> Option<(NodeId, usize, Rect)> {
        let (width, height) = (
            f64::from(self.viewport.width),
            f64::from(self.viewport.height),
        );
        if !(0.0..=width).contains(&x) || !(0.0..=height).contains(&y) {
            return None;
        }
        self.measure()?.layout.caret_at_point(x as f32, y as f32)
    }

    // every element with a box at a viewport point from the top down, ending with the root
    pub(super) fn elements_from_point(&self, x: f64, y: f64) -> Vec<NodeId> {
        let (width, height) = (
            f64::from(self.viewport.width),
            f64::from(self.viewport.height),
        );
        if !(0.0..=width).contains(&x) || !(0.0..=height).contains(&y) {
            return Vec::new();
        }
        let hits = self
            .measure()
            .map(|measured| measured.layout.hit_test_all(x as f32, y as f32))
            .unwrap_or_default();
        let document = self.document.borrow();
        let mut found = Vec::new();
        for hit in hits {
            if crate::layout::is_inert(&document, hit) {
                continue;
            }
            if let Some(element) = std::iter::once(hit)
                .chain(document.ancestors(hit))
                .find(|&node| document.element(node).is_some())
                && !found.contains(&element)
            {
                found.push(element);
            }
        }
        if let Some(root) = document.document_element()
            && found.last() != Some(&root)
        {
            found.push(root);
        }
        found
    }

    // an empty inline can take focus without any text or box geometry
    pub(super) fn is_shown(&mut self, node: NodeId) -> bool {
        use crate::css::{ContentVisibility, Display, Visibility};

        if let Some(found) = self.in_frame(node, |runtime| runtime.is_shown(node)) {
            return found;
        }
        // without layout the frame document has its own root and cannot stand in for the page
        if self.layout_inputs.is_none()
            && let Some(owner) = self.frame_of_node(node)
        {
            return self.document.borrow().is_connected(owner);
        }
        let mut chain = vec![node];
        {
            let document = self.document.borrow();
            if self.frame_unrendered || !document.is_connected(node) {
                return false;
            }
            let mut child = node;
            for parent in document.event_ancestors(node) {
                let Some(element) = document.element(parent) else {
                    continue;
                };
                if element.name == "details"
                    && element.attr("open").is_none()
                    && self.details_of_summary(child) != Some(parent)
                {
                    return false;
                }
                if (document.shadow_root(parent).is_some() || element.name == "slot")
                    && !document.flat_children(parent).contains(&child)
                {
                    return false;
                }
                chain.push(parent);
                child = parent;
            }
        }
        self.with_computed_styles(Some(node), |sheet, document, state| {
            let root = chain.pop()?;
            let (mut style, mut size) = sheet.computed_style(document, root, state)?;
            for child in chain.into_iter().rev() {
                if style.display == Display::None
                    || style.content_visibility == ContentVisibility::Hidden
                {
                    return Some(false);
                }
                (style, size) = sheet.child_style(document, child, &style, size, state);
            }
            Some(
                !matches!(style.display, Display::None | Display::Contents)
                    && style.visibility == Visibility::Visible,
            )
        })
        .unwrap_or(true)
    }

    // whether an element is rendered, as Element.checkVisibility answers: it needs a box, and
    // the options can also ask for a nonzero opacity up its ancestry and a visible visibility
    pub(super) fn check_visibility(
        &mut self,
        node: NodeId,
        options: &Value,
    ) -> Result<bool, ScriptError> {
        let mut asked = |names: [&str; 2]| -> Result<bool, ScriptError> {
            if is_primitive(options) {
                return Ok(false);
            }
            for name in names {
                if self.get_property(options, name)?.truthy() {
                    return Ok(true);
                }
            }
            Ok(false)
        };
        let opacity = asked(["checkOpacity", "opacityProperty"])?;
        let visibility = asked(["checkVisibilityCSS", "visibilityProperty"])?;
        if asked(["contentVisibilityAuto"; 2])? && self.skipping_ancestor(node).is_some() {
            return Ok(false);
        }
        Ok(self.renders(node, opacity, visibility))
    }

    // whether an element has no box only because content-visibility: auto skips it for now
    fn waits_to_be_laid_out(&mut self, node: NodeId) -> bool {
        let Some(holder) = self.skipping_ancestor(node) else {
            return false;
        };
        let within: Vec<NodeId> = {
            let document = self.document.borrow();
            std::iter::successors(Some(node), |&node| document.event_parent(node))
                .take_while(|&node| node != holder)
                .filter(|&node| document.element(node).is_some())
                .collect()
        };
        within
            .into_iter()
            .all(|node| self.computed_single_property(node, "display").as_deref() != Some("none"))
    }

    pub(super) fn renders(&mut self, node: NodeId, opacity: bool, visibility: bool) -> bool {
        if let Some(found) = self.in_frame(node, |rt| rt.renders(node, opacity, visibility)) {
            return found;
        }
        if self.displays_contents(node)
            || self.node_boxes(node).is_empty() && !self.waits_to_be_laid_out(node)
        {
            return false;
        }
        if visibility
            && self.computed_single_property(node, "visibility").as_deref() != Some("visible")
        {
            return false;
        }
        if opacity {
            let ancestry: Vec<NodeId> = {
                let document = self.document.borrow();
                std::iter::once(node)
                    .chain(document.ancestors(node))
                    .filter(|&ancestor| document.element(ancestor).is_some())
                    .collect()
            };
            for ancestor in ancestry {
                if self
                    .computed_single_property(ancestor, "opacity")
                    .as_deref()
                    == Some("0")
                {
                    return false;
                }
            }
        }
        true
    }

    // what a resize grip drags from: the width and height an element computes to, which are
    // in the terms of its own box-sizing
    pub(crate) fn resize_basis(&mut self, node: NodeId) -> Option<(f32, f32)> {
        let width = self.computed_single_property(node, "width")?;
        let height = self.computed_single_property(node, "height")?;
        let px = |value: &str| value.strip_suffix("px")?.parse::<f32>().ok();
        let (width, height) = (px(&width)?, px(&height)?);
        // a size set in terms of the content includes the scrollbars, which the computed one
        // leaves out
        let border_box = self.with_style(node, |style, _| {
            style.box_sizing == crate::css::BoxSizing::BorderBox
        })?;
        let bars = match self.node_boxes(node).first() {
            Some(geometry) if !border_box => geometry.unzoomed().scrollbars(),
            _ => (0.0, 0.0),
        };
        Some((width + bars.0, height + bars.1))
    }

    // a resize grip's drag writes the size it reached into the style attribute, as script would
    pub(crate) fn resize_element(&mut self, node: NodeId, width: Option<f32>, height: Option<f32>) {
        for (name, size) in [("width", width), ("height", height)] {
            if let Some(size) = size {
                let size = (size * 100.0).round() / 100.0;
                self.set_inline_style(node, name, &format!("{size}px"), false);
            }
        }
    }

    // scrolls each box around an element, innermost first, until the element shows where the
    // block and inline alignments put it, as Element.scrollIntoView does
    pub(super) fn scroll_into_view(
        &mut self,
        node: NodeId,
        options: &Value,
    ) -> Result<(), ScriptError> {
        let (block, inline, smooth) = match options {
            Value::Bool(false) => ("end".to_string(), "nearest".to_string(), None),
            options if !is_primitive(options) => {
                let mut read = |name: &str, default: &str| -> Result<String, ScriptError> {
                    match self.get_property(options, name)? {
                        Value::Undefined => Ok(default.to_string()),
                        value => self.coerce_string(value),
                    }
                };
                let smooth =
                    super::scroll_behavior(&Value::String(read("behavior", "auto")?.into()));
                (read("block", "start")?, read("inline", "nearest")?, smooth)
            }
            _ => ("start".to_string(), "nearest".to_string(), None),
        };
        self.scroll_into_alignment(node, &block, &inline, smooth)
    }

    // Element.scrollIntoViewIfNeeded: no scroll for a box in view, the nearest edge for one
    // partly in view, and with centerIfNeeded the center for one out of view
    pub(super) fn scroll_into_view_if_needed(
        &mut self,
        node: NodeId,
        center: bool,
    ) -> Result<(), ScriptError> {
        let alignment = if center {
            "center-if-needed"
        } else {
            "nearest"
        };
        self.scroll_into_alignment(node, alignment, alignment, Some(false))
    }

    fn scroll_into_alignment(
        &mut self,
        node: NodeId,
        block: &str,
        inline: &str,
        smooth: Option<bool>,
    ) -> Result<(), ScriptError> {
        let place = |runtime: &mut Self, node| {
            runtime.reveal(node);
            let rect = runtime.bounding_box(node)?;
            Some((rect, runtime.measure()?.layout.scroll_margin(node)))
        };
        let placed = match self.in_frame(node, |runtime| place(runtime, node)) {
            Some(placed) => placed,
            None => place(self, node),
        };
        let Some((rect, margin)) = placed else {
            return Ok(());
        };
        let ancestors = self.document.borrow().event_ancestors(node).collect();
        let rect = Rect {
            x: rect.x - margin.left,
            y: rect.y - margin.top,
            width: rect.width + margin.left + margin.right,
            height: rect.height + margin.top + margin.bottom,
        };
        self.scroll_rect_into(rect, ancestors, (block, inline), smooth);
        Ok(())
    }

    // scrolls the boxes a rectangle is in, innermost first, until it shows, and then what the
    // iframe is in when they are in one
    pub(super) fn scroll_rect_into(
        &mut self,
        mut rect: Rect,
        ancestors: Vec<NodeId>,
        (block, inline): (&str, &str),
        smooth: Option<bool>,
    ) {
        let owner = (ancestors.first()).and_then(|&holder| self.frame_of_node(holder));
        let boxes: Vec<_> = match owner {
            Some(_) => self
                .in_frame(ancestors[0], |runtime| {
                    let layout = runtime.measure_layout()?;
                    let scroller = |&ancestor: &NodeId| layout.scroll_box(ancestor);
                    Some(ancestors.iter().filter_map(scroller).collect())
                })
                .flatten()
                .unwrap_or_default(),
            None => match self.measure() {
                Some(measured) => ancestors
                    .into_iter()
                    .filter_map(|ancestor| measured.layout.scroll_box(ancestor))
                    .collect(),
                None => return,
            },
        };
        for (target, port) in boxes {
            let x = align_delta(rect.x, rect.width, port.x, port.width, inline);
            let y = align_delta(rect.y, rect.height, port.y, port.height, block);
            let offset = target
                .span
                .clamp((target.offset.0 + x, target.offset.1 + y));
            rect.x -= offset.0 - target.offset.0;
            rect.y -= offset.1 - target.offset.1;
            self.scroll_element(target.node, offset, smooth);
        }
        if let Some(owner) = owner
            && let Some(frame) = self.node_boxes(owner).first().copied()
            && let Some((_, padding)) = self.box_sizes(owner)
        {
            rect.x += frame.client.x + frame.border.left + padding.x * frame.zoom;
            rect.y += frame.client.y + frame.border.top + padding.y * frame.zoom;
            let ancestors = self.document.borrow().event_ancestors(owner).collect();
            self.scroll_rect_into(rect, ancestors, (block, inline), smooth);
        }
    }

    // a range's rects as cssom view lists them: the boxes of each element it selects whose
    // parent it does not, then the selected part of each text node, one rect per line
    pub(super) fn range_rects(&mut self, range: crate::dom::LiveRange) -> Vec<Rect> {
        if let Some(rects) = self.in_frame(range.start.node, |runtime| runtime.range_rects(range)) {
            return rects;
        }
        let Some(measured) = self.measure() else {
            return Vec::new();
        };
        let (elements, spans) = range_parts(&self.document.borrow(), range);
        let runs = measured
            .layout
            .text_runs_of(&self.document.borrow(), &spans);
        drop(measured);
        let mut rects = Vec::new();
        for (place, element) in elements {
            rects.extend(
                self.node_boxes(element)
                    .iter()
                    .map(|geometry| (place, geometry.client)),
            );
        }
        // text measures with the page's fonts, which only layout and paint have active
        let _active = self.viewport_fonts();
        let fonts = crate::font::active_fonts();
        let mut texts: Vec<(NodeId, Rect, bool)> = Vec::new();
        for prose in &runs {
            let (_, from, to) = spans[&prose.node];
            let run = &prose.run;
            let length = run.text.encode_utf16().count();
            let prefix = run.prefix_units();
            // the run's own text indices for node offsets, a collapsed range keeping its caret
            let units = if from == to {
                (run.node_offset..=run.node_offset + run.source_len)
                    .contains(&from)
                    .then(|| {
                        let at = (prefix + from - run.node_offset).min(length);
                        (at, at)
                    })
            } else {
                run.selected_units(from, to, false)
            };
            let Some((first, last)) = units else {
                continue;
            };
            let x_at = |index: usize| {
                crate::paint::width_of_characters(
                    run,
                    crate::paint::utf16_char_offset(&run.text, index),
                )
            };
            let (left, right) = if !run.rtl {
                (x_at(first), x_at(last))
            } else if first < last {
                crate::layout::run_selection_span(run, first, last, &fonts)
            } else {
                [crate::layout::run_caret_x(run, first, &fonts); 2].into()
            };
            let rect = Rect {
                x: run.x + left,
                y: run.y,
                width: right - left,
                height: fonts
                    .metrics(run.font_stack, run.font_size, run.font)
                    .content_height(),
            };
            let rect = prose.transforms.iter().rev().fold(rect, |rect, transform| {
                let corners = [
                    (rect.x, rect.y),
                    (rect.x + rect.width, rect.y),
                    (rect.x, rect.y + rect.height),
                    (rect.x + rect.width, rect.y + rect.height),
                ]
                .map(|(x, y)| transform.map_point(x, y).unwrap_or((x, y)));
                let left = corners.iter().map(|point| point.0).fold(f32::MAX, f32::min);
                let top = corners.iter().map(|point| point.1).fold(f32::MAX, f32::min);
                let right = corners.iter().map(|point| point.0).fold(f32::MIN, f32::max);
                let bottom = corners.iter().map(|point| point.1).fold(f32::MIN, f32::max);
                Rect {
                    x: left,
                    y: top,
                    width: right - left,
                    height: bottom - top,
                }
            });
            // layout keeps a run per word; chrome reports a text node's line as one box
            match texts.last_mut() {
                Some((node, line, rtl))
                    if *node == prose.node
                        && (line.y - rect.y).abs() < 0.5
                        && *rtl == run.rtl
                        && (rect.x >= line.x) != run.rtl =>
                {
                    let right = (line.x + line.width).max(rect.x + rect.width);
                    line.x = line.x.min(rect.x);
                    line.width = right - line.x;
                }
                _ => texts.push((prose.node, rect, run.rtl)),
            }
        }
        let texts = texts.into_iter().map(|(node, rect, _)| (node, rect));
        rects.extend(texts.map(|(node, rect)| (spans[&node].0, rect)));
        // tree order, an element before the text inside it
        rects.sort_by_key(|(place, _)| *place);
        rects.into_iter().map(|(_, rect)| rect).collect()
    }

    pub(super) fn bounding_box(&self, node: NodeId) -> Option<Rect> {
        let boxes = self.node_boxes(node);
        let mut parts = boxes.iter().map(|geometry| geometry.client);
        let first = parts.next()?;
        // the parts that take no room count only when none does
        let takes_room = |rect: &Rect| rect.width > 0.0 && rect.height > 0.0;
        let around = std::iter::once(first)
            .chain(parts)
            .filter(takes_room)
            .reduce(rect_around);
        Some(around.unwrap_or(first))
    }

    // the used padding and whether lines run downwards, of an element with sizes to observe
    fn content_as_styled(&mut self, node: NodeId, edge_base: f32) -> Option<(ResolvedEdges, bool)> {
        self.with_styles_as_laid_out(|sheet, document, state| {
            let (style, font_size) = sheet.computed_style(document, node, state)?;
            if matches!(
                style.display,
                crate::Display::None | crate::Display::Contents
            ) {
                return None;
            }
            if style.display == crate::Display::Inline
                && style.replaced_by.is_none()
                && !takes_size(document, node, &style, false)
                && style.float == crate::css::Float::None
                && !style.position.is_out_of_flow()
                && document.document_element() != Some(node)
                && !is_flex_or_grid(parent_display(sheet, document, node, state))
            {
                return None;
            }
            let _unit_font = use_unit_font(&style, font_size);
            let padding = resolve_edges(style.used_padding(), edge_base, font_size);
            Some((padding, style.writing_mode.is_vertical()))
        })
    }

    // an element's border box, and its content box relative to the padding edge as
    // ResizeObserver reports it
    pub(super) fn resize_sizes(&mut self, node: NodeId) -> Option<ResizeSizes> {
        let _fonts = self.viewport_fonts();
        let scale = self.viewport.device_pixel_ratio;
        if crate::css::inside_drawing(&self.document.borrow(), node) {
            let (_, scene) = self.svg_scene(node)?;
            let [x, y, right, bottom] = scene.bounding_box(&self.document.borrow(), node)?;
            let zoom = self.with_styles_as_laid_out(|sheet, document, state| {
                css_zoom(sheet, document, state, node)
            })?;
            let width = right - x;
            let height = bottom - y;
            let pixels = |n: f32| (n * zoom * scale).round();
            return Some(ResizeSizes {
                rect: Rect {
                    width,
                    height,
                    ..Rect::default()
                },
                content: (width, height),
                border: (width, height),
                physical: (pixels(width), pixels(height)),
            });
        }
        let geometry = *self
            .measure()?
            .lookup_boxes(&self.document.borrow(), node)
            .first()?;
        let (padding, vertical) = match geometry.content {
            Some(known) => known,
            None => self.content_as_styled(node, geometry.edge_base.unwrap_or(0.0))?,
        };
        if cfg!(feature = "recheck") {
            let styled = self.content_as_styled(node, geometry.edge_base.unwrap_or(0.0));
            assert_eq!(
                styled,
                Some((padding, vertical)),
                "a box has another padding"
            );
        }
        let BoxGeometry {
            rect,
            pixel_origin,
            border,
            scrollport,
            zoom,
            ..
        } = geometry;
        let width =
            (scrollport.width - border.left - border.right - padding.left - padding.right).max(0.0);
        let height =
            (scrollport.height - border.top - border.bottom - padding.top - padding.bottom)
                .max(0.0);
        let logical = |w, h| if vertical { (h, w) } else { (w, h) };
        // unzoom after recovering the device layout units, then truncate to css units
        let units = |v: f32| (v * scale * 64.0).round();
        let css = |v: f32| (units(v) / (scale * zoom)).trunc() / 64.0;
        // snap both edges in the same painting space, including fractional offsets
        let pixels = |start: f32, size: f32| {
            let start = units(start);
            let snap = |v: f32| ((v + 32.0) / 64.0).floor();
            snap(start + units(size)) - snap(start)
        };
        let content = Rect {
            x: css(padding.left),
            y: css(padding.top),
            width: css(width),
            height: css(height),
        };
        Some(ResizeSizes {
            rect: content,
            content: logical(content.width, content.height),
            border: logical(css(rect.width), css(rect.height)),
            physical: logical(
                pixels(rect.x - pixel_origin.0, width),
                pixels(rect.y - pixel_origin.1, height),
            ),
        })
    }

    pub(super) fn box_sizes(&self, node: NodeId) -> Option<(Rect, Rect)> {
        let geometry = *self.node_boxes(node).first()?;
        let known = geometry.content.map(|(padding, _)| padding);
        let padding = known.or_else(|| {
            self.with_style(node, |style, font_size| {
                let base = geometry.edge_base.unwrap_or(0.0);
                resolve_edges(style.used_padding(), base, font_size)
            })
        })?;
        let zoom = geometry.zoom;
        let BoxGeometry { rect, border, .. } = geometry.unzoomed();
        let (left, top) = (padding.left / zoom, padding.top / zoom);
        let (right, bottom) = (padding.right / zoom, padding.bottom / zoom);
        Some((
            rect,
            Rect {
                x: left,
                y: top,
                width: (rect.width - border.left - border.right - left - right).max(0.0),
                height: (rect.height - border.top - border.bottom - top - bottom).max(0.0),
            },
        ))
    }

    // an element whose display is contents has no box, only its children have
    pub(super) fn displays_contents(&mut self, node: NodeId) -> bool {
        self.measure().is_some_and(|measured| {
            measured
                .lookup_boxes(&self.document.borrow(), node)
                .is_empty()
        }) && self
            .with_computed_styles(Some(node), |stylesheet, document, state| {
                let (style, _) = stylesheet.computed_style(document, node, state)?;
                Some(style.display == crate::Display::Contents)
            })
            .unwrap_or(false)
    }

    // the nearest ancestor that places absolute boxes or is zoomed apart from the element, or the
    // body, that offsetTop and offsetLeft measure from
    // the first of a node's boxes, without the rest of what an inline element holds
    fn first_box(&self, node: NodeId) -> Option<BoxGeometry> {
        let measured = self.measure()?;
        let document = self.document.borrow();
        let first = |node| measured.lookup_boxes(&document, node).first().copied();
        first(node).or_else(|| {
            // a part of a drawing that draws nothing has no size, whatever is in it
            document
                .element(node)
                .filter(|element| element.namespace != crate::dom::Namespace::Svg)?;
            let part = document.descendants(node).find_map(first)?;
            Some(BoxGeometry {
                contains_absolute: false,
                contains_fixed: false,
                clips: [false; 2],
                ..part
            })
        })
    }

    fn offset_parent(&self, node: NodeId) -> Option<NodeId> {
        let own = *self.node_boxes(node).first()?;
        let document = self.document.borrow();
        let tag = document.element(node)?.name.clone();
        if tag == "body" || tag == "html" {
            return None;
        }
        let ancestors = document.ancestors(node).collect::<Vec<_>>();
        drop(document);
        for ancestor in ancestors {
            if own.position == Position::Fixed {
                match self.first_box(ancestor) {
                    Some(geometry) if geometry.contains_fixed => return Some(ancestor),
                    _ => continue,
                }
            }
            let name = self.document.borrow().element(ancestor)?.name.clone();
            if name == "body" {
                return Some(ancestor);
            }
            let positioned = self
                .first_box(ancestor)
                .is_some_and(|geometry| geometry.contains_absolute || geometry.zoom != own.zoom);
            // a table and its cells are only offset parents of a box that is not positioned
            if positioned
                || own.position == Position::Static
                    && matches!(name.as_str(), "td" | "th" | "table")
            {
                return Some(ancestor);
            }
        }
        None
    }

    // the outermost svg around a node and what it draws
    pub(super) fn svg_scene(&self, node: NodeId) -> Option<(NodeId, Rc<crate::svg::Scene>)> {
        let root = {
            let document = self.document.borrow();
            std::iter::once(node)
                .chain(document.ancestors(node))
                .filter(|id| {
                    document.element(*id).is_some_and(|element| {
                        element.namespace == crate::dom::Namespace::Svg && element.name == "svg"
                    })
                })
                .last()?
        };
        let scene = self.measure()?.layout.svg_scene(root)?;
        Some((root, scene))
    }

    // SVGGraphicsElement.getBBox: what an element inside an svg draws, in its own user space
    pub(super) fn svg_bounding_box(&self, node: NodeId) -> Value {
        let extent = self
            .svg_scene(node)
            .and_then(|(_, scene)| scene.bounding_box(&self.document.borrow(), node));
        let [left, top, right, bottom] = extent.unwrap_or_default();
        self.svg_rect_value([left, top, right - left, bottom - top])
    }

    // the size an svg image is drawn at, which its computed width and height give
    fn drawn_picture_side(&self, node: NodeId, property: &str) -> Option<String> {
        if !super::images::is_drawn_image(&self.document.borrow(), node) {
            return None;
        }
        let reference = self.svg_viewport(node);
        let picture = (self.layout_inputs.as_ref()?.borrow().extras.pictures)
            .get(&node)
            .cloned();
        let [left, top, right, bottom] = self.with_style(node, |style, font_size| {
            let document = self.document.borrow();
            let element = document.element(node)?;
            let shown = picture.as_ref().map(|picture| &*picture.0);
            Some(crate::svg::picture_rect(
                element, style, reference, font_size, shown,
            ))
        })??;
        Some(px(match property {
            "width" => right - left,
            _ => bottom - top,
        }))
    }

    // the computed transform or transform-origin of a part of a drawing, against the box that
    // transform-box names
    fn drawn_transform(&self, node: NodeId, property: &str, value: &str) -> Option<String> {
        use crate::svg::{self, ReferenceBox};
        if !crate::css::inside_drawing(&self.document.borrow(), node) {
            return None;
        }
        let viewport = self.svg_viewport(node);
        let scene = self.svg_scene(node).map(|(_, scene)| scene);
        self.with_style(node, |style, font_size| {
            let document = self.document.borrow();
            let element = document.element(node)?;
            let (width, height) = if style.svg.reference_box == ReferenceBox::View {
                viewport
            } else {
                let mut held = scene
                    .and_then(|scene| scene.bounding_box(&document, node))
                    .unwrap_or_default();
                if style.svg.reference_box == ReferenceBox::Stroke {
                    held = svg::stroke_box(held, element, style, font_size, viewport);
                }
                (held[2] - held[0], held[3] - held[1])
            };
            if property == "transform-origin" {
                let (x, y) = style.transform_origin;
                let side = |length: crate::css::Length, whole| {
                    px(length.resolve(whole, font_size).unwrap_or(0.0))
                };
                return Some(format!("{} {}", side(x, width), side(y, height)));
            }
            if value != "none" {
                return transform_matrix(value, width, height, font_size);
            }
            let matrix = svg::attribute_transform(element, style)?.map(|part| part.to_string());
            transform_matrix(
                &format!("matrix({})", matrix.join(",")),
                0.0,
                0.0,
                font_size,
            )
        })?
    }

    // runs with an element's computed style and font size, and the units they resolve in
    pub(super) fn with_style<T>(
        &self,
        node: NodeId,
        read: impl FnOnce(&crate::css::Style, f32) -> T,
    ) -> Option<T> {
        let inputs = self.layout_inputs.as_ref()?.borrow();
        let mut state = self.layout_state(&inputs);
        let document = self.document.borrow();
        let _environment = self.use_viewport_environment(INITIAL_ROOT);
        let _fonts = self.viewport_fonts();
        inputs
            .stylesheet
            .populate_custom_properties(&document, &mut state);
        let _styles = crate::css::memoize_styles();
        let root = self.root_metrics(&inputs.stylesheet, &document, &state);
        let _root_environment = self.use_viewport_environment(root);
        let (style, font_size) = inputs.stylesheet.computed_style(&document, node, &state)?;
        let _unit_font = use_unit_font(&style, font_size);
        Some(read(&style, font_size))
    }

    // element measurements such as getBoundingClientRect and offsetWidth; None hands the
    // member on
    pub(super) fn element_geometry(
        &mut self,
        node: NodeId,
        name: &str,
    ) -> Result<Option<Value>, ScriptError> {
        // only the page's and a frame's layout answer these, and reading a frame's costs a
        // look at its state
        if !matches!(
            name,
            "offsetParent"
                | "getBoundingClientRect"
                | "getClientRects"
                | "offsetWidth"
                | "offsetHeight"
                | "offsetTop"
                | "offsetLeft"
                | "clientWidth"
                | "clientHeight"
                | "clientTop"
                | "clientLeft"
                | "scrollWidth"
                | "scrollHeight"
                | "currentCSSZoom"
        ) {
            return Ok(None);
        }
        if name == "offsetParent" {
            let parent = match self.in_frame(node, |runtime| {
                (!runtime.displays_contents(node)).then(|| runtime.offset_parent(node))?
            }) {
                Some(parent) => parent,
                None if self.displays_contents(node) => None,
                None => self.offset_parent(node),
            };
            return Ok(Some(
                parent.map_or(Value::Null, |parent| self.node_value(parent)),
            ));
        }
        if let Some(found) = self.in_frame(node, |rt| rt.element_geometry(node, name)) {
            return found;
        }
        self.with_pinned_measure(|runtime| runtime.own_geometry(node, name))
    }

    fn own_geometry(&mut self, node: NodeId, name: &str) -> Result<Option<Value>, ScriptError> {
        if matches!(
            name,
            "getBoundingClientRect"
                | "getClientRects"
                | "offsetWidth"
                | "offsetHeight"
                | "offsetTop"
                | "offsetLeft"
        ) && self.displays_contents(node)
        {
            return Ok(Some(match name {
                "getBoundingClientRect" => self.rect_object(Rect::default()),
                "getClientRects" => Self::new_array(Vec::new()),
                _ => Value::Number(0.0),
            }));
        }
        if matches!(
            name,
            "getBoundingClientRect"
                | "getClientRects"
                | "offsetWidth"
                | "offsetHeight"
                | "offsetTop"
                | "offsetLeft"
                | "clientWidth"
                | "clientHeight"
                | "scrollWidth"
                | "scrollHeight"
        ) {
            self.reveal(node);
        }
        let number = |value: f32| Value::Number(f64::from(value.round()));
        // the root element answers for the viewport, and for all there is to scroll in it, or
        // the body does in quirks mode
        if matches!(
            name,
            "clientWidth"
                | "clientHeight"
                | "clientTop"
                | "clientLeft"
                | "scrollWidth"
                | "scrollHeight"
        ) && self.answers_for_viewport(node, name.starts_with("scroll"))
            && let Some(layout) = self.measure_layout()
        {
            let (port, content) = layout.page_sizes();
            return Ok(Some(number(match name {
                "clientWidth" => port.width,
                "clientHeight" => port.height,
                "scrollWidth" => content.width.max(port.width),
                "scrollHeight" => content.height.max(port.height),
                _ => 0.0,
            })));
        }
        let boxes = || self.node_boxes(node);
        Ok(Some(match name {
            "getBoundingClientRect" => {
                self.rect_object(self.bounding_box(node).unwrap_or_default())
            }
            "getClientRects" => Self::new_array(
                boxes()
                    .into_iter()
                    .map(|geometry| self.rect_object(geometry.client))
                    .collect(),
            ),
            "clientWidth" | "clientHeight" | "clientTop" | "clientLeft" => {
                let Some(geometry) = boxes().first().copied().filter(|found| !found.inline) else {
                    return Ok(Some(Value::Number(0.0)));
                };
                let geometry = geometry.unzoomed();
                let (border, (left, right)) = (geometry.border, geometry.client_insets);
                // a table element counts its borders in
                let table = matches!(name, "clientWidth" | "clientHeight")
                    && (self.document.borrow().element(node))
                        .is_some_and(|element| element.name == "table")
                    && self.with_style(node, |style, _| {
                        matches!(
                            style.display,
                            crate::Display::Table | crate::Display::InlineTable
                        )
                    }) == Some(true);
                number(match name {
                    "clientWidth" if table => geometry.scrollport.width,
                    "clientHeight" if table => geometry.scrollport.height,
                    "clientWidth" => (geometry.scrollport.width - left - right).max(0.0),
                    "clientHeight" => {
                        (geometry.scrollport.height - border.top - border.bottom).max(0.0)
                    }
                    "clientTop" => border.top,
                    _ => left + geometry.scrollport.x - geometry.rect.x,
                })
            }
            "scrollWidth" | "scrollHeight" => {
                let Some(geometry) = boxes().first().copied().filter(|found| !found.inline) else {
                    return Ok(Some(Value::Number(0.0)));
                };
                let geometry = geometry.unzoomed();
                let (border, (left, right)) = (geometry.border, geometry.client_insets);
                // the scroll size and scrollport both span the borders, which scrollWidth leaves out
                number(
                    if name == "scrollWidth" {
                        geometry.scroll_size.width.max(geometry.scrollport.width) - left - right
                    } else {
                        geometry.scroll_size.height.max(geometry.scrollport.height)
                            - border.top
                            - border.bottom
                    }
                    .max(0.0),
                )
            }
            "offsetWidth" | "offsetHeight" => {
                let _profile = crate::profile::scope("dom: offsetHeight");
                let rect = self
                    .node_boxes(node)
                    .iter()
                    .map(|geometry| geometry.unzoomed().rect)
                    .filter(|rect| (rect.width, rect.height) != (0.0, 0.0))
                    .reduce(rect_around)
                    .unwrap_or_default();
                number(if name == "offsetWidth" {
                    rect.width
                } else {
                    rect.height
                })
            }
            "offsetTop" | "offsetLeft" => {
                // where layout placed the box, before scrolling and transforms move it
                let placed = |geometry: &BoxGeometry| {
                    let (x, y) = geometry.moved;
                    (geometry.rect.x - x, geometry.rect.y - y)
                };
                let is_body = |node: NodeId| {
                    (self.document.borrow().element(node))
                        .is_some_and(|element| element.name == "body")
                };
                let Some(geometry) = boxes().first().copied().filter(|_| !is_body(node)) else {
                    return Ok(Some(Value::Number(0.0)));
                };
                let own = placed(&geometry);
                // a body no absolute box is placed against measures from the page's corner
                let origin = self
                    .offset_parent(node)
                    .and_then(|parent| {
                        let found = self.node_boxes(parent).first().copied()?;
                        (found.contains_absolute || !is_body(parent)).then_some(found)
                    })
                    .map_or((0.0, 0.0), |parent| {
                        let (x, y) = placed(&parent);
                        (x + parent.border.left, y + parent.border.top)
                    });
                let distance = if name == "offsetTop" {
                    own.1 - origin.1
                } else {
                    own.0 - origin.0
                };
                number(distance / geometry.zoom)
            }
            "currentCSSZoom" => {
                let zoom = self.with_computed_styles(Some(node), |stylesheet, document, state| {
                    css_zoom(stylesheet, document, state, node)
                });
                Value::Number(f64::from(zoom.unwrap_or(1.0)))
            }
            _ => return Ok(None),
        }))
    }

    // runs work over the page's styles as getComputedStyle sees them; script often reads the
    // styles of many elements between two changes, and each one cascades its ancestors, so the
    // styles worked out stay for the next read. Text-only edits leave selector, style and rule
    // versions unchanged
    // a read about one element names it as the scope, and lays the page out first only when
    // the element sits in a size container, whose laid out size its style may answer to
    pub(super) fn with_computed_styles<R>(
        &mut self,
        scope: Option<NodeId>,
        work: impl FnOnce(&Stylesheet, &Document, &StyleState) -> Option<R>,
    ) -> Option<R> {
        let inputs = self.layout_inputs.clone()?;
        self.refresh_stylesheet();
        if (inputs.borrow().stylesheet.reads_container_sizes()
            && scope.is_none_or(|node| self.in_size_container(node)))
            || self.scroll_timelines_moved()
        {
            drop(self.measure());
        }
        self.with_styles_as_laid_out(work)
    }

    // whether something scrolled since the layout that says where scroll driven animations stand
    fn scroll_timelines_moved(&self) -> bool {
        let Some(inputs) = &self.layout_inputs else {
            return false;
        };
        let inputs = inputs.borrow();
        let timelines = inputs.stylesheet.has_scroll_timelines()
            || self.document.borrow().has_inline_scroll_timeline();
        timelines
            && self.measured.borrow().as_ref().is_none_or(|measured| {
                measured.state.scroll_offsets != self.layout_state(&inputs).scroll_offsets
            })
    }

    fn in_size_container(&mut self, node: NodeId) -> bool {
        self.with_styles_as_laid_out(|stylesheet, document, state| {
            Some(
                std::iter::once(node)
                    .chain(document.ancestors(node))
                    .filter(|&ancestor| document.element(ancestor).is_some())
                    .any(|ancestor| {
                        stylesheet
                            .computed_style(document, ancestor, state)
                            .is_none_or(|(style, _)| style.container_type.is_some())
                    }),
            )
        })
        .unwrap_or(true)
    }

    // viewport units resolve against this runtime's viewport, and rem and rlh against the
    // root font size and line height given, while the guard lives
    fn use_viewport_environment(
        &self,
        (root_font_size, root_line_height): (f32, f32),
    ) -> crate::css::ActiveEnvironment {
        crate::css::use_layout_environment(crate::css::LayoutEnvironment {
            viewport: Size {
                width: self.viewport.width,
                height: self.viewport.height,
            },
            root_font_size,
            root_line_height,
            zoom: None,
        })
    }

    // container units resolve against the query containers around the node as last laid out
    fn use_container_environment(
        &self,
        node: NodeId,
    ) -> Option<crate::css::ActiveContainerEnvironment> {
        let containers = self.measured.borrow().as_ref().map_or_else(
            || {
                self.layout_inputs
                    .as_ref()
                    .map(|inputs| inputs.borrow().extras.container_sizes.clone())
                    .unwrap_or_default()
            },
            |measured| measured.state.container_sizes.clone(),
        );
        crate::css::push_container_env_from_map(self.document.borrow().ancestors(node), &containers)
    }

    fn root_metrics(
        &self,
        stylesheet: &Stylesheet,
        document: &Document,
        state: &StyleState,
    ) -> (f32, f32) {
        let _environment = self.use_viewport_environment(INITIAL_ROOT);
        let viewport = Size {
            width: self.viewport.width,
            height: self.viewport.height,
        };
        crate::layout::root_metrics(document, stylesheet, viewport, state)
    }

    // the root metrics of the styles last worked out, which follow the document between reads
    fn kept_root(&self) -> (f32, f32) {
        self.computed_styles
            .as_ref()
            .and_then(|kept| kept.root)
            .unwrap_or(INITIAL_ROOT)
    }

    fn with_styles_as_laid_out<R>(
        &mut self,
        work: impl FnOnce(&Stylesheet, &Document, &StyleState) -> Option<R>,
    ) -> Option<R> {
        let inputs_cell = self.layout_inputs.clone()?;
        let _fonts = self.viewport_fonts();
        let mut state = self.layout_state(&inputs_cell.borrow());
        let sheet = crate::navigation::SheetIdentity::of(&inputs_cell.borrow().stylesheet);
        let version = computed_style_version(sheet.sheet(), &self.document.borrow());
        let progress = crate::layout::last_scroll_progress(&self.document.borrow());
        let progress_id = progress.as_ref().map(|progress| progress.id());
        let _environment = self.use_viewport_environment(INITIAL_ROOT);
        let mut kept = self.computed_styles.take();
        let stands = kept.as_ref().is_some_and(|kept| {
            // custom properties follow from the rest of what is compared
            state.custom_properties = kept.state.custom_properties.clone();
            state.root = kept.state.root;
            kept.version == version
                && kept.sheet == sheet
                && kept.scrolled == progress_id
                && *kept.state == state
        });
        if !stands {
            (state.custom_properties, state.root) = (Shared::default(), None);
            if self.settle_motion_for_read() {
                state = self.layout_state(&inputs_cell.borrow());
            }
        }
        let _scrolled = progress.map(crate::css::ScrollTimelineGuard::install);
        let inputs = inputs_cell.borrow();
        let document = self.document.borrow();
        if !stands {
            let stylesheet = &inputs.stylesheet;
            stylesheet.populate_custom_properties(&document, &mut state);
            state.root = (state.root).or_else(|| crate::css::root_element(&document));
            let checked = {
                let _styles = crate::css::memoize_styles();
                stylesheet.check_styles(&document, &state)
            };
            let last = kept.take().filter(|last| {
                last.scrolled == progress_id && last.sheet.sheet().lineage() == stylesheet.lineage()
            });
            let followed = last.and_then(|mut last| {
                let since = (last.checked, last.stamp);
                let states = [&*last.state, &state];
                let follows = last.styles.follow(stylesheet, &document, states, since);
                #[cfg(feature = "recheck")]
                if follows {
                    last.styles.recheck(stylesheet, &document, &state);
                }
                // a scroll moves no value that is read from the styles alone
                let alike = last.sheet == sheet && last.state.stands_but_for_scroll(&state);
                let values = match alike {
                    true => last.values,
                    false => Default::default(),
                };
                *last.state = state.clone();
                follows.then_some((last.state, last.styles, values))
            });
            let (state, styles, values) = followed.unwrap_or_else(|| {
                let styles = crate::css::KeptStyles::default();
                (Box::new(state), styles, Default::default())
            });
            kept = Some(KeptComputed {
                version,
                checked,
                stamp: document.change_stamp(),
                sheet,
                scrolled: progress_id,
                state,
                styles,
                pseudo_values: HashMap::default(),
                root: None,
                values,
            });
        }
        let mut kept = kept?;
        let KeptComputed {
            state,
            styles,
            root,
            ..
        } = &mut kept;
        let state: &StyleState = state;
        let root = *root.get_or_insert_with(|| {
            crate::css::with_kept_styles(styles, || {
                self.root_metrics(&inputs.stylesheet, &document, state)
            })
        });
        let _root_environment = self.use_viewport_environment(root);
        let worked_out =
            crate::css::with_kept_styles(styles, || work(&inputs.stylesheet, &document, state));
        self.computed_styles = Some(kept);
        worked_out
    }

    // innerText: the text as the page lays it out, or the text content of what is not rendered
    pub(super) fn rendered_text(&mut self, node: NodeId) -> String {
        if let Some(text) = self.in_frame(node, |runtime| runtime.rendered_text(node)) {
            return text;
        }
        self.rendered_text_in(node, None)
    }

    // the rendered text of what a selection holds, without what is inert
    pub(super) fn selected_text(&mut self, range: crate::dom::LiveRange) -> String {
        if let Some(text) = self.in_frame(range.start.node, |runtime| runtime.selected_text(range))
        {
            return text;
        }
        let root = {
            let document = self.document.borrow();
            std::iter::successors(Some(range.start.node), |&node| document.parent(node))
                .find(|&node| document.is_inclusive_ancestor(node, range.end.node))
                .and_then(|node| {
                    std::iter::once(node)
                        .chain(document.ancestors(node))
                        .find(|&node| document.element(node).is_some())
                        .or_else(|| document.document_element())
                })
        };
        match root {
            Some(root) if range.start != range.end => self.rendered_text_in(root, Some(range)),
            _ => String::new(),
        }
    }

    fn rendered_text_in(&mut self, node: NodeId, range: Option<crate::dom::LiveRange>) -> String {
        let unrendered = |runtime: &Self| match range {
            Some(range) => runtime.range_text(range),
            None => runtime.document.borrow().text_content(node),
        };
        if self.frame_unrendered || !self.document.borrow().is_connected(node) {
            return unrendered(self);
        }
        let collected = self.with_computed_styles(None, |stylesheet, document, state| {
            let style = |target: NodeId| stylesheet.computed_style(document, target, state);
            let own = style(node)?;
            let hidden = document.ancestors(node).any(|ancestor| {
                document.element(ancestor).is_some()
                    && style(ancestor)
                        .is_none_or(|(style, _)| style.display == crate::Display::None)
            });
            if own.0.display == crate::Display::None || hidden {
                return None;
            }
            let child = |node: NodeId, parent: &crate::css::Style, font_size: f32| {
                stylesheet.child_style(document, node, parent, font_size, state)
            };
            let mut items = Vec::new();
            collect_rendered(
                document,
                node,
                &own,
                &child,
                &|text_node, text| range_part(document, range, text_node, text),
                range.is_some(),
                &mut items,
            );
            Some(join_rendered(&items))
        });
        collected.unwrap_or_else(|| unrendered(self))
    }

    fn computed_snapshot(
        &mut self,
        node: NodeId,
        pseudo: Option<crate::css::PseudoElement>,
    ) -> BTreeMap<String, String> {
        let mut values = self.computed_values(node, pseudo, false);
        for &(shorthand, longhands) in DERIVED_SHORTHANDS {
            let parts = longhands
                .iter()
                .map(|longhand| values.get(*longhand).cloned())
                .collect::<Option<Vec<_>>>();
            if let Some(parts) = parts {
                values.insert(shorthand.to_string(), derived_shorthand(shorthand, parts));
            }
        }
        values
    }

    // the values getComputedStyle reports, or with typed the computed values the Typed OM
    // reifies, which keep declared percentages, auto, a unitless line-height and the
    // transform functions where getComputedStyle resolves them
    // a pseudo-element's values come from its own cascade under its element's style, with no
    // box of its own to resolve against
    pub(super) fn computed_values(
        &mut self,
        node: NodeId,
        pseudo: Option<crate::css::PseudoElement>,
        typed: bool,
    ) -> BTreeMap<String, String> {
        if let Some(values) = self.in_frame(node, |rt| rt.computed_values(node, pseudo, typed)) {
            return values;
        }
        let mut values = BTreeMap::new();
        if self.layout_inputs.is_none() {
            return values;
        }
        let worked_out = self.with_computed_styles(Some(node), |stylesheet, document, state| {
            let (style, font_size) = unzoomed_style(|| match pseudo {
                Some(pseudo) => stylesheet.computed_pseudo_style(document, node, pseudo, state),
                None => stylesheet.computed_style(document, node, state),
            })?;
            let declared_as = |target: NodeId, pseudo| {
                current_declarations(stylesheet, document, state, target, pseudo)
            };
            let own = declared_as(node, pseudo);
            let ancestors = pseudo
                .map(|_| node)
                .into_iter()
                .chain(document.event_ancestors(node))
                .filter(|&ancestor| document.element(ancestor).is_some())
                .map(|ancestor| declared_as(ancestor, None))
                .collect::<Vec<_>>();
            let custom = stylesheet.resolved_custom_properties(document, node, state);
            let own_display = pseudo
                .and_then(|_| stylesheet.computed_style(document, node, state))
                .map(|(style, _)| style.display)
                .filter(|&display| display != crate::Display::Contents);
            let parent_display =
                own_display.or_else(|| parent_display(stylesheet, document, node, state));
            let grid_item = is_grid(parent_display);
            let item = is_flex_or_grid(parent_display);
            let root = pseudo.is_none() && document.document_element() == Some(node);
            let undisplayed = pseudo.is_some()
                || matches!(
                    style.display,
                    crate::Display::None | crate::Display::Contents
                )
                || undisplayed_ancestor(stylesheet, document, node, state);
            Some((
                style,
                font_size,
                own,
                ancestors,
                custom,
                item || root,
                grid_item,
                undisplayed,
            ))
        });
        let Some((style, font_size, own, ancestors, custom, item, grid_item, undisplayed)) =
            worked_out
        else {
            return values;
        };
        let blockified =
            item || style.float != crate::css::Float::None || style.position.is_out_of_flow();
        let inherited = |property: &str| {
            std::iter::once(&own)
                .chain(&ancestors)
                .find_map(|values| values.get(property).cloned())
        };
        let geometry = match pseudo {
            // an inline pseudo-element has no size of its own to report, as an inline element
            Some(_) if style.display == crate::Display::Inline && !blockified => None,
            Some(pseudo) => self
                .measure()
                .and_then(|measured| measured.layout.find_pseudo_box(node, pseudo.tag())),
            None => self.node_boxes(node).first().copied(),
        };
        let zoom = geometry.map_or(1.0, |geometry| geometry.zoom);
        let geometry = geometry.map(BoxGeometry::unzoomed);
        let _environment = self.use_viewport_environment(self.kept_root());
        let _containers = self.use_container_environment(node);
        let _fonts = self.viewport_fonts();
        let _unit_font = use_unit_font(&style, font_size);
        let (padding, margin) = used_edges(&style, geometry, font_size);
        let computed = ComputedInputs {
            style: &style,
            font_size,
            geometry,
            padding,
            margin,
            own: &own,
            blockified,
            grid_item,
            undisplayed: undisplayed || self.frame_unrendered,
            sized: pseudo.is_some()
                || takes_size(&self.document.borrow(), node, &style, blockified),
        };
        for &property in COMPUTED {
            let value = computed_value(property, &computed);
            values.insert(property.to_string(), value);
        }
        let computed = |property: &str, value: &str| computed_text(property, value, font_size);
        for &(property, initial) in PLAIN {
            let value = cascaded(
                std::iter::once(&own).chain(&ancestors).map(Rc::as_ref),
                property,
                false,
                initial,
            );
            values.insert(property.to_string(), computed(property, &value));
        }
        for &(property, initial) in INHERITED {
            let value = cascaded(
                std::iter::once(&own).chain(&ancestors).map(Rc::as_ref),
                property,
                true,
                initial,
            );
            values.insert(property.to_string(), computed(property, &value));
        }
        for (property, value) in own.iter() {
            values
                .entry(property.clone())
                .or_insert_with(|| computed(property, value));
        }
        for (property, value) in custom {
            values.entry(property).or_insert(value);
        }
        for (property, value) in values.iter_mut() {
            if let Some(resolved) = resolved_color(property, value, style.color)
                .or_else(|| svg_length(property, value))
                .or_else(|| zoom_factor(property, value))
                .or_else(|| crate::css::keyword_case(property, value))
                .or_else(|| resolved_colors_in(property, value, style.color))
            {
                *value = resolved;
            }
        }
        insert_logical_values(&mut values, &style);
        if let Some(content) = values.get_mut("content") {
            *content = crate::css::computed_content(content, self.document.borrow().element(node));
        }
        if let Some(base) = self.base_url.clone() {
            for property in [
                "background-image",
                "list-style-image",
                "border-image-source",
                "mask-image",
                "content",
                "cursor",
            ] {
                if let Some(value) = values.get_mut(property) {
                    *value = absolute_urls(value, &base);
                }
            }
        }
        if typed {
            // a side's declared value, from its longhand or the 1-4 values of its shorthand
            let declared = |property: &str| -> Option<String> {
                if let Some(value) = own.get(property) {
                    return Some(value.clone());
                }
                let (shorthand, side) = property.rsplit_once('-').unwrap_or(("inset", property));
                let index = ["top", "right", "bottom", "left"]
                    .iter()
                    .position(|&found| found == side)?;
                let parts: Vec<&str> = own.get(shorthand)?.split_ascii_whitespace().collect();
                let pick = match (parts.len(), index) {
                    (1, _) => 0,
                    (2, index) => index % 2,
                    (3, 3) => 1,
                    (_, index) => index,
                };
                parts.get(pick).map(|part| part.to_string())
            };
            for &property in DECLARED_WHEN_TYPED {
                match declared(property).map(|value| value.trim().to_ascii_lowercase()) {
                    Some(value) if value.ends_with('%') || value == "auto" => {
                        values.insert(property.to_string(), value);
                    }
                    // the box laid out last can be another size, as while a transition runs
                    Some(value) => {
                        if let Some(length) = crate::css::parse_length(&value)
                            .filter(|length| !length.has_percent())
                            .and_then(|length| length.resolve(0.0, font_size))
                        {
                            values.insert(property.to_string(), px(length));
                        }
                    }
                    None if matches!(
                        property,
                        "width" | "height" | "top" | "right" | "bottom" | "left"
                    ) =>
                    {
                        values.insert(property.to_string(), "auto".to_string());
                    }
                    _ => {}
                }
            }
            if let Some(line_height) = inherited("line-height")
                .map(|value| value.trim().to_ascii_lowercase())
                .filter(|value| value == "normal" || value.parse::<f64>().is_ok())
            {
                values.insert("line-height".to_string(), line_height);
            }
            return values;
        }
        for property in ["min-width", "min-height", "max-width", "max-height"] {
            if let Some(value) = values.get_mut(property)
                && let Some(plain) = unprefixed_size(value)
            {
                *value = plain.to_string();
            }
        }
        if !self.min_size_stays_auto(node, pseudo.is_some()) {
            for property in ["min-width", "min-height"] {
                if let Some(value) = values.get_mut(property)
                    && value == "auto"
                {
                    *value = "0px".to_string();
                }
            }
        }
        if pseudo.is_none()
            && let Some(tracks) = self
                .measure()
                .and_then(|measured| measured.layout.grid_tracks(node))
        {
            for (axis, property) in ["grid-template-columns", "grid-template-rows"]
                .into_iter()
                .enumerate()
            {
                if let Some(text) = grid_track_text(&tracks, axis, zoom) {
                    values.insert(property.to_string(), text);
                }
            }
        }
        if pseudo.is_none() {
            for property in ["transform", "transform-origin"] {
                let value = values.get(property).map_or("none", String::as_str);
                if let Some(text) = self.drawn_transform(node, property, value) {
                    values.insert(property.to_string(), text);
                }
            }
            for property in ["width", "height"] {
                if let Some(text) = self.drawn_picture_side(node, property) {
                    values.insert(property.to_string(), text);
                }
            }
        }
        if let Some(value) = values.get_mut("transform")
            && value != "none"
        {
            let (width, height) =
                geometry.map_or((0.0, 0.0), |found| (found.rect.width, found.rect.height));
            if let Some(matrix) = transform_matrix(value, width, height, font_size) {
                *value = matrix;
            }
        }
        values
    }

    // min-width and min-height auto resolve to 0px outside a flex or grid item, and a
    // pseudo-element is an item of its own element's container
    fn min_size_stays_auto(&mut self, node: NodeId, pseudo: bool) -> bool {
        self.with_computed_styles(Some(node), |stylesheet, document, state| {
            let (style, _) = stylesheet.computed_style(document, node, state)?;
            let container = |display| {
                matches!(
                    display,
                    crate::Display::Flex
                        | crate::Display::InlineFlex
                        | crate::Display::Grid
                        | crate::Display::InlineGrid
                )
            };
            Some(if pseudo {
                container(style.display)
            } else {
                style.display != crate::Display::None
                    && is_flex_or_grid(parent_display(stylesheet, document, node, state))
            })
        })
        .unwrap_or(false)
    }

    pub(super) fn computed_custom_property(&mut self, node: NodeId, name: &str) -> Option<String> {
        if let Some(value) = self.in_frame(node, |rt| rt.computed_custom_property(node, name)) {
            return value;
        }
        let inputs = self.layout_inputs.clone()?;
        self.refresh_stylesheet();
        if inputs.borrow().stylesheet.has_container_queries() || self.scroll_timelines_moved() {
            drop(self.measure());
        }
        let inputs = inputs.borrow();
        let state = self.layout_state(&inputs);
        let document = self.document.borrow();
        document.element(node)?;
        let _environment = self.use_viewport_environment(self.kept_root());
        let _fonts = self.viewport_fonts();
        let _scrolled = crate::layout::last_scroll_progress(&document)
            .map(crate::css::ScrollTimelineGuard::install);
        inputs
            .stylesheet
            .custom_property_value(&document, node, name, &state)
    }

    // a cascaded value that holds units of the element's font or of what is around it
    fn sized_text(&mut self, node: NodeId, property: &str, value: &str) -> String {
        let sized = self.with_computed_styles(Some(node), |stylesheet, document, state| {
            unzoomed_style(|| stylesheet.computed_style(document, node, state)).map(Box::new)
        });
        let Some((style, font_size)) = sized.as_deref() else {
            return value.to_string();
        };
        let _environment = self.use_viewport_environment(self.kept_root());
        let _containers = self.use_container_environment(node);
        let _fonts = self.viewport_fonts();
        let _unit_font = use_unit_font(style, *font_size);
        computed_text(property, value, *font_size)
    }

    fn computed_single_property(&mut self, node: NodeId, property: &str) -> Option<String> {
        if let Some(value) = self.in_frame(node, |rt| rt.computed_single_property(node, property)) {
            return value;
        }
        if property.starts_with("--") {
            return self.computed_custom_property(node, property);
        }
        let property = property.to_ascii_lowercase();
        let property = property.as_str();
        if LOGICAL.contains(&property) {
            let physical =
                self.with_computed_styles(Some(node), |stylesheet, document, state| {
                    let (style, _) = stylesheet.computed_style(document, node, state)?;
                    crate::css::physical_longhand(property, style.writing_mode, style.rtl)
                })?;
            return self.computed_single_property(node, physical);
        }
        if let Some(&(_, longhands)) = DERIVED_SHORTHANDS
            .iter()
            .find(|&&(shorthand, _)| shorthand == property)
        {
            let parts = longhands
                .iter()
                .map(|longhand| self.computed_single_property(node, longhand))
                .collect::<Option<Vec<_>>>()?;
            return Some(derived_shorthand(property, parts));
        }
        let is_computed = COMPUTED.contains(&property);
        let plain_initial = PLAIN
            .iter()
            .find_map(|&(name, initial)| (name == property).then_some(initial));
        let inherited_initial = INHERITED
            .iter()
            .find_map(|&(name, initial)| (name == property).then_some(initial));
        let needs_own =
            !is_computed || matches!(property, "transform-origin" | "perspective-origin");
        let worked_out = self.with_computed_styles(Some(node), |stylesheet, document, state| {
            document.element(node)?;
            let declared =
                |target: NodeId| current_declarations(stylesheet, document, state, target, None);
            let own = match needs_own {
                true => declared(node),
                false => Default::default(),
            };
            let keyworded = own
                .get(property)
                .is_some_and(|value| crate::css::css_wide_keyword(value).is_some());
            let ancestors = if inherited_initial.is_some() || keyworded {
                document
                    .event_ancestors(node)
                    .filter(|&ancestor| document.element(ancestor).is_some())
                    .map(declared)
                    .collect::<Vec<_>>()
            } else {
                Vec::new()
            };
            let root = document.document_element() == Some(node);
            if is_computed {
                let computed = unzoomed_style(|| stylesheet.computed_style(document, node, state))
                    .map(Box::new)?;
                // a flex or grid item is blockified, which gives it a size and an origin within it
                let sizes = matches!(
                    property,
                    "display" | "width" | "height" | "transform-origin" | "perspective-origin"
                );
                let parent = (sizes || property.starts_with("margin-"))
                    .then(|| parent_display(stylesheet, document, node, state))
                    .flatten();
                let item = sizes && is_flex_or_grid(parent);
                let undisplayed =
                    matches!(
                        property,
                        "width" | "height" | "top" | "right" | "bottom" | "left"
                    ) && (matches!(
                        computed.0.display,
                        crate::Display::None | crate::Display::Contents
                    ) || undisplayed_ancestor(stylesheet, document, node, state));
                Some((
                    Some(computed),
                    own,
                    ancestors,
                    item || root,
                    is_grid(parent),
                    undisplayed,
                ))
            } else {
                Some((None, own, ancestors, false, false, false))
            }
        });
        let (computed_style, own, ancestors, item, grid_item, undisplayed) = worked_out?;
        let blockified = if let Some(ref boxed) = computed_style {
            let (ref style, _) = **boxed;
            item || style.float != crate::css::Float::None || style.position.is_out_of_flow()
        } else {
            false
        };
        let mut value = if let Some(boxed) = computed_style {
            let (style, font_size) = *boxed;
            let needs_edges = matches!(
                property,
                "width"
                    | "height"
                    | "margin-top"
                    | "margin-right"
                    | "margin-bottom"
                    | "margin-left"
                    | "padding-top"
                    | "padding-right"
                    | "padding-bottom"
                    | "padding-left"
            );
            let needs_geometry = needs_edges
                || matches!(property, "top" | "right" | "bottom" | "left")
                || property.ends_with("-radius")
                || property.ends_with("-width")
                || property.ends_with("-origin");
            let geometry = needs_geometry
                .then(|| self.node_boxes(node).first().copied())
                .flatten();
            let geometry = geometry.map(BoxGeometry::unzoomed);
            let _environment = self.use_viewport_environment(self.kept_root());
            let _containers = self.use_container_environment(node);
            // a box that is not laid out still snaps its border widths to device pixels
            let _fonts = self.viewport_fonts();
            let _unit_font = use_unit_font(&style, font_size);
            let (padding, margin) = if needs_edges {
                used_edges(&style, geometry, font_size)
            } else {
                (Default::default(), Default::default())
            };
            let computed = ComputedInputs {
                style: &style,
                font_size,
                geometry,
                padding,
                margin,
                own: &own,
                blockified,
                grid_item,
                undisplayed: undisplayed || self.frame_unrendered,
                sized: takes_size(&self.document.borrow(), node, &style, blockified),
            };
            computed_value(property, &computed)
        } else if let Some(initial) = plain_initial {
            cascaded(
                std::iter::once(&own).chain(&ancestors).map(Rc::as_ref),
                property,
                false,
                initial,
            )
        } else if let Some(initial) = inherited_initial {
            cascaded(
                std::iter::once(&own).chain(&ancestors).map(Rc::as_ref),
                property,
                true,
                initial,
            )
        } else {
            own.get(property).cloned()?
        };
        if !is_computed {
            value = match hangs_on_element(&value) {
                true => self.sized_text(node, property, &value),
                false => computed_text(property, &value, 16.0),
            };
        }
        if RESOLVED_COLORS.contains(&property) || property == "accent-color" {
            let color = self
                .computed_single_property(node, "color")
                .and_then(|color| crate::css::parse_color(&color))
                .unwrap_or(crate::Color::BLACK);
            if let Some(resolved) = resolved_color(property, &value, color) {
                value = resolved;
            }
        }
        if EMBEDDED_COLORS.contains(&property) {
            let color = self
                .computed_single_property(node, "color")
                .and_then(|color| crate::css::parse_color(&color))
                .unwrap_or(crate::Color::BLACK);
            if let Some(resolved) = resolved_colors_in(property, &value, color) {
                value = resolved;
            }
        }
        if let Some(pixels) = svg_length(property, &value).or_else(|| zoom_factor(property, &value))
        {
            value = pixels;
        }
        if let Some(lower) = crate::css::keyword_case(property, &value) {
            value = lower;
        }
        if property == "aspect-ratio" {
            value = aspect_ratio_text(&value);
        }
        if matches!(
            property,
            "min-width" | "min-height" | "max-width" | "max-height"
        ) && let Some(plain) = unprefixed_size(&value)
        {
            value = plain.to_string();
        }
        if matches!(property, "min-width" | "min-height")
            && value == "auto"
            && !self.min_size_stays_auto(node, false)
        {
            value = "0px".to_string();
        }
        if property == "content" {
            value = crate::css::computed_content(&value, self.document.borrow().element(node));
        }
        if matches!(
            property,
            "background-image"
                | "list-style-image"
                | "border-image-source"
                | "mask-image"
                | "content"
                | "cursor"
        ) && let Some(base) = self.base_url.clone()
        {
            value = absolute_urls(&value, &base);
        }
        if let Some(axis) = ["grid-template-columns", "grid-template-rows"]
            .iter()
            .position(|&grid| grid == property)
            && let Some(text) = self
                .measure()
                .and_then(|measured| measured.layout.grid_tracks(node))
                .and_then(|tracks| {
                    let zoom = self
                        .node_boxes(node)
                        .first()
                        .map_or(1.0, |found| found.zoom);
                    grid_track_text(&tracks, axis, zoom)
                })
        {
            value = text;
        }
        if matches!(property, "transform" | "transform-origin")
            && let Some(text) = self.drawn_transform(node, property, &value)
        {
            return Some(text);
        }
        if matches!(property, "width" | "height")
            && let Some(text) = self.drawn_picture_side(node, property)
        {
            return Some(text);
        }
        if property == "transform" && value != "none" {
            let geometry = self.node_boxes(node).first().map(|found| found.unzoomed());
            let font_size = self
                .computed_single_property(node, "font-size")
                .and_then(|size| size.strip_suffix("px")?.parse::<f32>().ok())
                .unwrap_or(16.0);
            let (width, height) =
                geometry.map_or((0.0, 0.0), |found| (found.rect.width, found.rect.height));
            if let Some(matrix) = transform_matrix(&value, width, height, font_size) {
                value = matrix;
            }
        }
        Some(value)
    }

    fn build_computed_js_object(
        &mut self,
        values: BTreeMap<String, String>,
        listed: bool,
    ) -> JsObject {
        let mut entries = Vec::with_capacity(values.len() * 3 + 2);
        let mut names = Vec::new();
        for (property, value) in &values {
            let value = Value::String(value.clone().into());
            entries.push((property.clone(), Property::data(value.clone())));
            if property.contains('-') && !property.starts_with("--") {
                entries.push((camel_case(property), Property::data(value)));
            }
            if listed && !property.starts_with("--") {
                names.push(Value::String(property.clone().into()));
            }
        }
        // custom properties follow the standard ones in the list
        if listed {
            names.extend(
                values
                    .keys()
                    .filter(|property| property.starts_with("--"))
                    .map(|property| Value::String(property.clone().into())),
            );
        }
        entries.push((
            "length".to_string(),
            Property::hidden(Value::Number(names.len() as f64)),
        ));
        for (index, name) in names.into_iter().enumerate() {
            entries.push((index.to_string(), Property::hidden(name)));
        }
        let values = self
            .intrinsics
            .array_prototype
            .borrow()
            .get("values")
            .cloned();
        if let Some(values) = values {
            entries.push((symbol_key!(iterator).to_string(), Property::hidden(values)));
        }
        entries.push((
            "getPropertyValue".to_string(),
            Property::hidden(self.native_function(
                Native::Window(WindowMethod::PropertyValue(None)),
                "getPropertyValue",
                1,
            )),
        ));
        for (name, method, arity) in [
            ("getPropertyPriority", WindowMethod::PropertyPriority, 1),
            ("item", WindowMethod::PropertyItem, 1),
            ("setProperty", WindowMethod::ComputedWrite("setProperty"), 2),
            (
                "removeProperty",
                WindowMethod::ComputedWrite("removeProperty"),
                1,
            ),
        ] {
            let function = self.native_function(Native::Window(method), name, arity);
            entries.push((name.to_string(), Property::hidden(function)));
        }
        // a computed declaration serializes to nothing
        entries.push((
            "cssText".to_string(),
            Property::hidden(Value::String("".into())),
        ));
        entries.push(("parentRule".to_string(), Property::hidden(Value::Null)));
        // elements read one after another mostly report the same properties, so the object
        // takes the last one's keys whole instead of adding hundreds of them one at a time
        match &self.computed_style_template {
            Some(template) if template.has_keys(entries.iter().map(|(key, _)| key.as_str())) => {
                JsObject::with_shape_of(
                    template,
                    entries.into_iter().map(|(_, property)| property).collect(),
                )
            }
            _ => {
                let mut object = JsObject::default();
                object.reserve(entries.len());
                for (key, property) in entries {
                    object.define(key, property);
                }
                object.set_prototype(Some(self.intrinsics.hosts["CSSStyleDeclaration"].clone()));
                self.computed_style_template = Some(object.clone());
                object
            }
        }
    }

    // the full declaration of an element or pseudo-element, filled again when stale
    fn computed_declaration(
        &mut self,
        node: NodeId,
        pseudo: Option<crate::css::PseudoElement>,
    ) -> ObjectHandle {
        // counted by the page's document, as each copy of a frame's starts its own count
        let version = self.document.borrow().version();
        let stamp_of = |runtime: &mut Self| {
            runtime.refresh_stylesheet();
            ComputedStamp {
                version,
                sheet: runtime.layout_inputs.as_ref().map(|inputs| {
                    crate::navigation::SheetIdentity::of(&inputs.borrow().stylesheet)
                }),
                viewport: (runtime.viewport.width, runtime.viewport.height),
            }
        };
        let in_frame = self.in_frame(node, |runtime| stamp_of(runtime));
        let framed = in_frame.is_some();
        let stamp = in_frame.unwrap_or_else(|| stamp_of(self));
        if !self.computed_style_handlers.contains_key(&(node, pseudo)) {
            self.cache_computed_style_handler(node, pseudo);
        }
        let shared = &self.computed_style_handlers[&(node, pseudo)];
        let declaration = shared.declaration.clone();
        if shared.filled_at.as_ref() == Some(&stamp) {
            return declaration;
        }
        let first = shared.filled_at.is_none();
        let mut values = self
            .in_frame(node, |rt| rt.style_snapshot(node, pseudo))
            .unwrap_or_else(|| self.style_snapshot(node, pseudo));
        // an element out of the document has no style: every property reads empty and none
        // are listed
        let connected = framed || self.document.borrow().in_flat_tree(node);
        if !connected {
            values.retain(|property, _| !property.starts_with("--"));
            values.values_mut().for_each(String::clear);
        }
        // a name, its camel case twin and its index for each property
        let held = values.len() * 3;
        let populated = self.build_computed_js_object(values, connected);
        // filled in place, so the declaration it replaces is freed now and not at a collection;
        // only the first filling adds to what the heap holds
        if first {
            super::heap::charge_allocations(held);
        }
        *declaration.borrow_mut() = populated;
        if let Some(shared) = self.computed_style_handlers.get_mut(&(node, pseudo)) {
            shared.filled_at = Some(stamp);
        }
        declaration
    }

    fn style_snapshot(
        &mut self,
        node: NodeId,
        pseudo: Option<crate::css::PseudoElement>,
    ) -> BTreeMap<String, String> {
        match pseudo {
            Some(pseudo) => (*self.pseudo_values(node, pseudo)).clone(),
            None => self.read_style_snapshot(node, None),
        }
    }

    // a pseudo-element's declaration in full, read again only once styles or the document change
    fn pseudo_values(
        &mut self,
        node: NodeId,
        pseudo: crate::css::PseudoElement,
    ) -> Rc<BTreeMap<String, String>> {
        // drops the kept styles, and the values with them, when they no longer hold
        self.with_computed_styles(Some(node), |_, _, _| Some(()));
        let version = self.document.borrow().version();
        let kept = self
            .computed_styles
            .as_ref()
            .and_then(|kept| kept.pseudo_values.get(&(node, pseudo)))
            .filter(|(at, _)| *at == version)
            .map(|(_, values)| values.clone());
        if let Some(values) = kept {
            return values;
        }
        let values = Rc::new(self.read_style_snapshot(node, Some(pseudo)));
        if let Some(kept) = self.computed_styles.as_mut() {
            if kept.pseudo_values.len() >= 64 {
                kept.pseudo_values.clear();
            }
            kept.pseudo_values
                .insert((node, pseudo), (version, values.clone()));
        }
        values
    }

    fn read_style_snapshot(
        &mut self,
        node: NodeId,
        pseudo: Option<crate::css::PseudoElement>,
    ) -> BTreeMap<String, String> {
        let mut values = self.computed_snapshot(node, pseudo);
        // content: normal computes to none on these two
        if matches!(
            pseudo,
            Some(crate::css::PseudoElement::Before | crate::css::PseudoElement::After)
        ) && values.get("content").is_some_and(|value| value == "normal")
        {
            values.insert("content".to_string(), "none".to_string());
        }
        values
    }

    // a pseudo-element's object reads afresh like its element's, from a whole snapshot as the
    // single-property path knows no pseudo-elements
    // the value script gets, worked out once while the styles and the document stand where no
    // box has a part in it
    pub(super) fn computed_text(&mut self, node: NodeId, name: &'static str) -> Value {
        let text = |found: Option<JsStr>| found.map_or(Value::Undefined, Value::String);
        self.with_computed_styles(Some(node), |_, _, _| Some(()));
        let version = self.document.borrow().version();
        if let Some(kept) = &self.computed_styles
            && kept.values.0 == version
            && let Some(known) = kept.values.1.get(&(node, name)).cloned()
        {
            if cfg!(feature = "recheck") {
                let fresh = self.live_computed_property(node, None, name);
                assert_eq!(
                    known.as_ref().map(|known| known.as_str()),
                    fresh.as_deref(),
                    "a kept {name} went stale"
                );
            }
            return text(known);
        }
        let value = (self.live_computed_property(node, None, name)).map(JsStr::from);
        if of_style_alone(name)
            && self.frame_of_node(node).is_none()
            && let Some(kept) = &mut self.computed_styles
        {
            if kept.values.0 != version {
                kept.values = (version, HashMap::default());
            }
            kept.values.1.insert((node, name), value.clone());
        }
        text(value)
    }

    fn live_computed_property(
        &mut self,
        node: NodeId,
        pseudo: Option<crate::css::PseudoElement>,
        name: &str,
    ) -> Option<String> {
        if let Some(value) = self.in_frame(node, |rt| rt.live_computed_property(node, pseudo, name))
        {
            return value;
        }
        if !self.document.borrow().in_flat_tree(node) {
            return Some(String::new());
        }
        match pseudo {
            None => self.computed_single_property(node, name),
            Some(pseudo) => {
                let name = if name.starts_with("--") {
                    name.to_string()
                } else {
                    name.to_ascii_lowercase()
                };
                self.pseudo_values(node, pseudo).get(&name).cloned()
            }
        }
    }

    fn computed_style_object(
        &mut self,
        node: NodeId,
        pseudo: Option<crate::css::PseudoElement>,
    ) -> Value {
        let handler = match self.computed_style_handlers.get(&(node, pseudo)) {
            Some(shared) => shared.handler.clone(),
            None => self.cache_computed_style_handler(node, pseudo),
        };
        let node_alone = pseudo.is_none().then_some(node);
        let mut target = JsObject::default();
        target.set_prototype(Some(self.intrinsics.hosts["CSSStyleDeclaration"].clone()));
        let proxy = Rc::new(ProxyData {
            target: RefCell::new(Some(Value::Object(new_object(target)))),
            handler: RefCell::new(Some(Value::Object(handler))),
            callable: false,
            constructor: false,
            stand_in: false,
            styles_of: node_alone,
        });
        self.has_proxies = true;
        Value::Object(new_object(JsObject::with_prototype(
            None,
            ObjectClass::Proxy(proxy),
        )))
    }

    pub(super) fn prune_computed_style_handlers(&mut self) {
        let document = self.document.borrow();
        self.computed_style_handlers
            .retain(|&(node, _), _| document.is_connected(node));
        self.computed_style_recheck_at = (self.computed_style_handlers.len() * 2).max(1024);
        if self.computed_style_handlers.capacity() > self.computed_style_recheck_at * 2 {
            self.computed_style_handlers
                .shrink_to(self.computed_style_recheck_at);
        }
    }

    fn cache_computed_style_handler(
        &mut self,
        node: NodeId,
        pseudo: Option<crate::css::PseudoElement>,
    ) -> ObjectHandle {
        if self.computed_style_handlers.len() >= self.computed_style_recheck_at {
            self.prune_computed_style_handlers();
        }
        let mut handler = JsObject::default();
        handler.reserve(6);
        for (name, trap, arity) in [
            ("get", ComputedStyleTrap::Get, 3),
            ("set", ComputedStyleTrap::Set, 4),
            ("has", ComputedStyleTrap::Has, 2),
            ("deleteProperty", ComputedStyleTrap::DeleteProperty, 2),
            ("ownKeys", ComputedStyleTrap::OwnKeys, 1),
            (
                "getOwnPropertyDescriptor",
                ComputedStyleTrap::GetOwnPropertyDescriptor,
                2,
            ),
        ] {
            handler.define(
                name.to_string(),
                Property::data(self.native_function(
                    Native::Window(WindowMethod::ComputedStyleTrap(trap, node, pseudo)),
                    name,
                    arity,
                )),
            );
        }
        let handler = new_object(handler);
        self.computed_style_handlers.insert(
            (node, pseudo),
            ComputedStyleShared {
                handler: handler.clone(),
                declaration: new_object(JsObject::default()),
                filled_at: None,
            },
        );
        handler
    }

    // a media query list from script, kept so a change in the answer fires its change event
    pub(super) fn match_media(&mut self, query: String, frame: Option<NodeId>) -> Value {
        let prototype = match &self.media_list_prototype {
            Some(prototype) => prototype.clone(),
            None => {
                let prototype = self.intrinsics.hosts["MediaQueryList"].clone();
                prototype
                    .borrow_mut()
                    .set_prototype(Some(self.intrinsics.dom.prototype("EventTarget")));
                {
                    let mut prototype = prototype.borrow_mut();
                    prototype.define(
                        "addListener".to_string(),
                        Property::data(self.native_function(
                            Native::Window(WindowMethod::MediaAddListener),
                            "addListener",
                            1,
                        )),
                    );
                    prototype.define(
                        "removeListener".to_string(),
                        Property::data(self.native_function(
                            Native::Window(WindowMethod::MediaRemoveListener),
                            "removeListener",
                            1,
                        )),
                    );
                    prototype.define(
                        symbol_key!(toStringTag).to_string(),
                        Property::hidden(Value::String("MediaQueryList".into())),
                    );
                }
                self.media_list_prototype = Some(prototype.clone());
                prototype
            }
        };
        let query = super::cssom::rules::media_text(&query);
        let matches = self.media_matches(&query, frame);
        let object = self.new_event_target(prototype);
        {
            let mut list = object.borrow_mut();
            list.define(
                "media".to_string(),
                Property::data(Value::String(query.clone().into())),
            );
            list.define("matches".to_string(), Property::data(Value::Bool(matches)));
        }
        self.media_queries.retain(|record| record.object.is_alive());
        self.media_queries.push(MediaQueryRecord {
            object: object.downgrade(),
            query,
            matches,
            frame,
        });
        Value::Object(object)
    }

    pub(crate) fn media_matches(&self, query: &str, frame: Option<NodeId>) -> bool {
        let viewport = self.viewport_of(frame);
        let extras = self
            .layout_inputs
            .as_ref()
            .map(|inputs| inputs.borrow().extras.clone())
            .unwrap_or_default();
        let state = StyleState {
            viewport_width: viewport.width,
            viewport_height: viewport.height,
            screen: self.current_display().size,
            resolution: self.viewport.device_pixel_ratio,
            in_browser: self.web_mode,
            color_scheme: extras.color_scheme,
            reduced_motion: extras.reduced_motion,
            overlay_scrollbars: extras.overlay_scrollbars,
            forced_colors: extras.forced_colors,
            font_sizes: extras.font_sizes,
            ..StyleState::default()
        };
        let _print = crate::css::use_print_media(self.print_media);
        crate::css::media_query_matches(query, &state)
    }

    // re-evaluates live media query lists after the viewport or preferences change, firing
    // change at each whose answer flipped
    // a query something listens to answers even when script holds nothing else of it
    pub(super) fn trace_media_queries(&self, tracer: &mut super::heap::Tracer) {
        for object in (self.media_queries.iter()).filter_map(|record| record.object.upgrade()) {
            let heard = super::events::object_target(&object).is_some_and(|id| {
                let target = ListenerTarget::Object(id);
                self.event_listeners.contains_key(&target)
                    || (self.event_handlers).contains_key(&(target, "change".to_string()))
            });
            if heard {
                tracer.mark_object(object);
            }
        }
    }

    pub(super) fn queries_media_in(&self, frame: NodeId) -> bool {
        (self.media_queries.iter())
            .any(|record| record.frame == Some(frame) && record.object.is_alive())
    }

    pub(crate) fn evaluate_media_queries(&mut self) -> Result<(), ScriptError> {
        self.tell_media_queries()?;
        self.report_display()?;
        self.drain_microtasks()
    }

    pub(super) fn tell_media_queries(&mut self) -> Result<(), ScriptError> {
        let frames = &self.frame_windows;
        self.media_queries.retain(|record| {
            record.object.is_alive() && record.frame.is_none_or(|owner| frames.contains_key(&owner))
        });
        let mut changed = Vec::new();
        for index in 0..self.media_queries.len() {
            let record = &self.media_queries[index];
            let matches = self.media_matches(&record.query, record.frame);
            let record = &mut self.media_queries[index];
            if matches != record.matches {
                record.matches = matches;
                if let Some(object) = record.object.upgrade() {
                    changed.push((object, record.query.clone(), matches));
                }
            }
        }
        for (object, query, matches) in changed {
            object
                .borrow_mut()
                .define("matches".to_string(), Property::data(Value::Bool(matches)));
            let event = self.new_event(
                "MediaQueryListEvent",
                "change".to_string(),
                false,
                false,
                false,
                true,
            );
            event.set_field("matches", Value::Bool(matches));
            event.set_field("media", Value::String(query.into()));
            if let Some(target) = self.listener_target(&Value::Object(object)) {
                self.dispatch(&event, target)?;
            }
        }
        Ok(())
    }

    pub(crate) fn set_arrival(&mut self, arrival: Arrival) {
        let kind = match arrival.kind {
            "reload" => 1.0,
            "back_forward" => 2.0,
            _ => 0.0,
        };
        let redirects = arrival.redirects as f64;
        self.arrival = arrival;
        self.set_performance_numbers(
            "navigation",
            [("type", kind), ("redirectCount", redirects)].into_iter(),
        );
    }

    // brings performance.timing up to the milestones the document has reached
    pub(super) fn note_load_times(&self) {
        let origin = self.time_origin.round();
        let reached = self.load_times.named().filter(|(_, ms)| *ms > 0.0);
        self.set_performance_numbers("timing", reached.map(|(name, ms)| (name, origin + ms)));
    }

    fn set_performance_numbers(
        &self,
        part: &str,
        numbers: impl Iterator<Item = (&'static str, f64)>,
    ) {
        let Value::Object(performance) = &self.performance else {
            return;
        };
        let Some(Value::Object(part)) = performance.borrow().get(part).cloned() else {
            return;
        };
        for (name, number) in numbers {
            part.borrow_mut()
                .define(name.to_string(), Property::data(Value::Number(number)));
        }
    }

    pub(super) fn fill_performance_prototype(&self) {
        let methods = [
            ("now", WindowMethod::PerformanceNow),
            ("mark", WindowMethod::PerformanceMark),
            ("measure", WindowMethod::PerformanceMeasure),
            ("getEntries", WindowMethod::PerformanceEntries),
            ("getEntriesByName", WindowMethod::PerformanceEntriesByName),
            ("getEntriesByType", WindowMethod::PerformanceEntriesByType),
            ("clearMarks", WindowMethod::PerformanceClearMarks),
            ("clearMeasures", WindowMethod::PerformanceClearMeasures),
            (
                "clearResourceTimings",
                WindowMethod::PerformanceClearResourceTimings,
            ),
            (
                "setResourceTimingBufferSize",
                WindowMethod::PerformanceSetResourceTimingBufferSize,
            ),
            ("toJSON", WindowMethod::PerformanceToJson),
        ];
        let methods: Vec<(String, Value)> = methods
            .into_iter()
            .map(|(name, method)| {
                let length = u32::from(!matches!(
                    method,
                    WindowMethod::PerformanceNow
                        | WindowMethod::PerformanceToJson
                        | WindowMethod::PerformanceEntries
                        | WindowMethod::PerformanceClearResourceTimings
                ));
                (
                    name.to_string(),
                    self.native_function(Native::Window(method), name, length),
                )
            })
            .collect();
        let prototype = &self.intrinsics.hosts["Performance"];
        // the methods belong to the prototype, where a script that replaces one on the
        // object still finds the original
        for (name, method) in methods {
            prototype.borrow_mut().define(name, Property::data(method));
        }
    }

    pub(super) fn performance_object(&mut self) -> Value {
        let t0 = self.time_origin.round();
        let timing = plain_object(
            [
                ("navigationStart", t0),
                ("unloadEventStart", 0.0),
                ("unloadEventEnd", 0.0),
                ("redirectStart", 0.0),
                ("redirectEnd", 0.0),
                ("fetchStart", t0),
                ("domainLookupStart", t0),
                ("domainLookupEnd", t0),
                ("connectStart", t0),
                ("connectEnd", t0),
                ("secureConnectionStart", t0),
                ("requestStart", t0),
                ("responseStart", t0 + 1.0),
                ("responseEnd", t0 + 2.0),
                ("domLoading", t0 + 2.0),
            ]
            .into_iter()
            .chain(self.load_times.named())
            .map(|(name, ms)| (name.to_string(), Value::Number(ms))),
        );
        let timing = self.host_object(timing, "PerformanceTiming");
        let navigation = plain_object(
            [
                ("type", 0.0),
                ("redirectCount", 0.0),
                ("TYPE_NAVIGATE", 0.0),
                ("TYPE_RELOAD", 1.0),
                ("TYPE_BACK_FORWARD", 2.0),
                ("TYPE_RESERVED", 255.0),
            ]
            .into_iter()
            .map(|(name, n)| (name.to_string(), Value::Number(n))),
        );
        let navigation = self.host_object(navigation, "PerformanceNavigation");
        for part in [&timing, &navigation] {
            if let Value::Object(part) = part {
                let method = Native::Window(WindowMethod::PerformancePartToJson);
                part.borrow_mut().define(
                    "toJSON".to_string(),
                    Property::hidden(self.native_function(method, "toJSON", 0)),
                );
            }
        }
        let prototype = self.intrinsics.hosts["Performance"].clone();
        let performance = self.new_event_target(prototype);
        for (name, value) in [
            ("timeOrigin", Value::Number(self.time_origin)),
            ("timing", timing),
            ("navigation", navigation),
        ] {
            performance
                .borrow_mut()
                .define(name.to_string(), Property::data(value));
        }
        Value::Object(performance)
    }

    pub(super) fn call_window_method(
        &mut self,
        method: WindowMethod,
        this: Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        let of_performance = matches!(
            method,
            WindowMethod::PerformanceNow
                | WindowMethod::PerformanceMark
                | WindowMethod::PerformanceMeasure
                | WindowMethod::PerformanceEntries
                | WindowMethod::PerformanceEntriesByName
                | WindowMethod::PerformanceEntriesByType
                | WindowMethod::PerformanceClearMarks
                | WindowMethod::PerformanceClearMeasures
                | WindowMethod::PerformanceClearResourceTimings
                | WindowMethod::PerformanceSetResourceTimingBufferSize
                | WindowMethod::PerformanceToJson
        );
        if of_performance && !self.belongs_to(&this.resolve(), "Performance") {
            return Err(self.type_error("Illegal invocation"));
        }
        let first = arguments.first().cloned().unwrap_or(Value::Undefined);
        Ok(match method {
            WindowMethod::GetComputedStyle => match first.resolve() {
                Value::Element(handle) => match arguments.get(1).map(Value::resolve) {
                    None | Some(Value::Undefined | Value::Null) => {
                        self.computed_style_object(handle.id, None)
                    }
                    Some(name) => {
                        let name = self.coerce_string(name)?;
                        match computed_pseudo_element(&name) {
                            Ok(None) => self.computed_style_object(handle.id, None),
                            Ok(Some(pseudo)) => self.computed_style_object(handle.id, Some(pseudo)),
                            // a name that is no pseudo-element gets a declaration that lists no
                            // properties and reads each one empty
                            Err(()) => {
                                let values: BTreeMap<String, String> = self
                                    .computed_snapshot(handle.id, None)
                                    .into_keys()
                                    .filter(|property| !property.starts_with("--"))
                                    .map(|property| (property, String::new()))
                                    .collect();
                                super::heap::charge_allocations(values.len() * 2);
                                let empty = self.build_computed_js_object(values, false);
                                Value::Object(new_object(empty))
                            }
                        }
                    }
                },
                _ => {
                    return Err(self.type_error(
                        "Failed to execute 'getComputedStyle' on 'Window': parameter 1 is not of type 'Element'.",
                    ));
                }
            },
            WindowMethod::MatchMedia => {
                let query = self.coerce_string(first)?;
                self.match_media(query, None)
            }
            WindowMethod::MediaAddListener | WindowMethod::MediaRemoveListener => {
                let Some(target) = self.listener_target(&this) else {
                    return Err(self.type_error("Illegal invocation"));
                };
                let arguments = vec![Value::String("change".into()), first];
                if method == WindowMethod::MediaAddListener {
                    self.add_event_listener(target, &arguments)?;
                } else {
                    self.remove_event_listener(target, &arguments)?;
                }
                Value::Undefined
            }
            WindowMethod::PropertyPriority => Value::String("".into()),
            WindowMethod::ComputedWrite(name) => {
                let needs = if name == "setProperty" { 2 } else { 1 };
                if arguments.len() < needs {
                    let failed = format!("Failed to execute '{name}' on 'CSSStyleDeclaration'");
                    return Err(self.too_few_arguments(&failed, needs, arguments.len()));
                }
                let property = self.coerce_string(first)?;
                return Err(self.refused_computed_write(&format!("execute '{name}'"), &property));
            }
            WindowMethod::PropertyItem => {
                let index = super::operations::to_uint32_number(self.coerce_number(first)?);
                match self.get_property(&this, &index.to_string())? {
                    Value::Undefined => Value::String("".into()),
                    name => name,
                }
            }
            WindowMethod::PropertyValue(lazy_node) => {
                let mut lookup = self.coerce_string(first)?;
                if !lookup.starts_with("--") {
                    lookup.make_ascii_lowercase();
                    lookup = crate::properties::standard(&lookup).to_string();
                }
                if let Some((node, None)) = lazy_node
                    && let Some(name) = known_css_property_key(&lookup)
                {
                    return Ok(match self.computed_text(node, name) {
                        Value::Undefined => Value::String("".into()),
                        value => value,
                    });
                }
                if let Some((node, pseudo)) = lazy_node {
                    let value = self
                        .live_computed_property(node, pseudo, &lookup)
                        .unwrap_or_default();
                    return Ok(Value::String(value.into()));
                }
                let value = match &this {
                    Value::Object(object) => {
                        if let Some(proxy) = proxy_of(object)
                            && let Some(Value::Object(target)) = proxy.target.borrow().as_ref()
                        {
                            target.borrow().get(&lookup).cloned()
                        } else {
                            object.borrow().get(&lookup).cloned()
                        }
                    }
                    _ => None,
                };
                value.unwrap_or_else(|| Value::String("".into()))
            }
            WindowMethod::ComputedStyleTrap(trap, node, pseudo) => {
                self.call_computed_style_trap(trap, node, pseudo, first, &arguments)?
            }
            WindowMethod::PerformanceNow => Value::Number(self.page_time.now()),
            WindowMethod::PerformancePartToJson => {
                let mut entries = self.enumerable_own_properties(&this, true, false)?;
                entries.retain(|(name, _)| !name.starts_with("TYPE_"));
                self.object_from_entries(entries)
            }
            WindowMethod::PerformanceToJson => {
                let mut entries = Vec::new();
                for name in ["timeOrigin", "timing", "navigation"] {
                    entries.push((name.to_string(), self.get_property(&this, name)?));
                }
                self.object_from_entries(entries)
            }
            WindowMethod::Screen(name) => self.screen_member(&this, name)?,
            WindowMethod::OrientationLock => {
                let wanted = self.coerce_string(first)?;
                let known = matches!(
                    wanted.as_str(),
                    "any"
                        | "natural"
                        | "landscape"
                        | "portrait"
                        | "portrait-primary"
                        | "portrait-secondary"
                        | "landscape-primary"
                        | "landscape-secondary"
                );
                Value::Promise(if known {
                    self.rejected_promise_value(dom_exception(
                        "NotSupportedError",
                        "screen.orientation.lock() is not available on this device.",
                    ))
                } else {
                    self.rejected_promise(format!("Failed to execute 'lock' on 'ScreenOrientation': The provided value '{wanted}' is not a valid enum value of type OrientationLockType."))
                })
            }
            // a window's display is never held to an orientation
            WindowMethod::OrientationUnlock => Value::Undefined,
            WindowMethod::VisualViewport(name) => {
                let root = self.document.borrow().root();
                let (left, top) = self.scroll_position(root);
                Value::Number(f64::from(match name {
                    "width" => self.viewport.width,
                    "height" => self.viewport.height,
                    "pageLeft" => left,
                    "pageTop" => top,
                    "scale" => 1.0,
                    _ => 0.0,
                }))
            }
            WindowMethod::PerformanceClearResourceTimings
            | WindowMethod::PerformanceSetResourceTimingBufferSize
            | WindowMethod::PerformanceMark
            | WindowMethod::PerformanceMeasure
            | WindowMethod::PerformanceEntries
            | WindowMethod::PerformanceEntriesByName
            | WindowMethod::PerformanceEntriesByType
            | WindowMethod::PerformanceClearMarks
            | WindowMethod::PerformanceClearMeasures => {
                self.call_performance_method(method, &arguments)?
            }
            WindowMethod::RequestIdleCallback => {
                if !is_callable(&first) {
                    return Err(self.type_error(
                        "Failed to execute 'requestIdleCallback' on 'Window': The callback provided as parameter 1 is not a function.",
                    ));
                }
                let timeout = match arguments.get(1) {
                    None | Some(Value::Null | Value::Undefined) => 0,
                    Some(options) if is_primitive(options) => {
                        return Err(self.type_error("IdleRequestOptions must be an object"));
                    }
                    Some(options) => {
                        let timeout = self.get_property(options, "timeout")?;
                        super::operations::to_uint32_number(self.coerce_number(timeout)?)
                    }
                };
                let expires = (timeout > 0)
                    .then(|| self.idle_now().saturating_add(u64::from(timeout) * 1000));
                self.schedule_task(vec![first], TaskKind::Idle(expires))?
            }
            WindowMethod::CancelIdleCallback => {
                self.cancel_task(first, TaskHandle::Idle(self.active_realm))?;
                Value::Undefined
            }
            WindowMethod::IdleTimeRemaining => {
                let end = records::field_of(&this, "IdleDeadline", "end");
                let Some(Value::Number(end)) = end else {
                    return Err(self.type_error("Illegal invocation"));
                };
                Value::Number(((end as u64).saturating_sub(self.idle_now()) / 1000) as f64)
            }
        })
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn refused_computed_write(&mut self, failed: &str, property: &str) -> ScriptError {
        self.throw_value(dom_exception(
            "NoModificationAllowedError",
            &format!(
                "Failed to {failed} on 'CSSStyleDeclaration': These styles are computed, and therefore the '{property}' property is read-only."
            ),
        ))
    }

    fn call_computed_style_trap(
        &mut self,
        trap: ComputedStyleTrap,
        node: NodeId,
        pseudo: Option<crate::css::PseudoElement>,
        first: Value,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let Value::Object(target) = first else {
            return Ok(Value::Undefined);
        };
        Ok(match trap {
            ComputedStyleTrap::Get => {
                let key = arguments.get(1).cloned().unwrap_or(Value::Undefined);
                let receiver = arguments.get(2).cloned().unwrap_or(Value::Undefined);
                // property reads stay live once the list of names has been worked out
                if let Value::String(name) = &key {
                    let key_str = name.as_str();
                    if key_str == "getPropertyValue" {
                        return Ok(self.native_function(
                            Native::Window(WindowMethod::PropertyValue(Some((node, pseudo)))),
                            "getPropertyValue",
                            1,
                        ));
                    }
                    if key_str.starts_with("--") {
                        let value = match pseudo {
                            _ if self.frame_of_node(node).is_none()
                                && !self.document.borrow().in_flat_tree(node) =>
                            {
                                None
                            }
                            None => self.computed_custom_property(node, key_str),
                            Some(_) => self.live_computed_property(node, pseudo, key_str),
                        };
                        return Ok(match value {
                            Some(value) => Value::String(value.into()),
                            None => Value::Undefined,
                        });
                    }
                    if let Some(css_name) = known_css_property_key(key_str) {
                        if pseudo.is_none() {
                            return Ok(self.computed_text(node, css_name));
                        }
                        return Ok(match self.live_computed_property(node, pseudo, css_name) {
                            Some(value) => Value::String(value.into()),
                            None => Value::Undefined,
                        });
                    }
                }
                let key = match key {
                    Value::Symbol(symbol) => symbol.to_string(),
                    other => self.coerce_string(other)?,
                };
                if target.borrow().property(&key).is_some() {
                    self.ordinary_get(target, &key, &receiver)?
                } else {
                    let declaration = self.computed_declaration(node, pseudo);
                    self.ordinary_get(declaration, &key, &receiver)?
                }
            }
            ComputedStyleTrap::Set => {
                let key = arguments.get(1).cloned().unwrap_or(Value::Undefined);
                let value = arguments.get(2).cloned().unwrap_or(Value::Undefined);
                let receiver = arguments.get(3).cloned().unwrap_or(Value::Undefined);
                let key = match key {
                    Value::Symbol(symbol) => symbol.to_string(),
                    other => self.coerce_string(other)?,
                };
                if key == "cssText" {
                    return Err(self.throw_value(dom_exception(
                        "NoModificationAllowedError",
                        "Failed to set the 'cssText' property on 'CSSStyleDeclaration': These styles are computed, and therefore read-only.",
                    )));
                }
                if let Some(css) = crate::properties::scripted(&key) {
                    return Err(
                        self.refused_computed_write(&format!("set a named property '{key}'"), css)
                    );
                }
                self.ordinary_set(target, &key, value, &receiver, false)?;
                Value::Bool(true)
            }
            ComputedStyleTrap::Has => {
                let key = arguments.get(1).cloned().unwrap_or(Value::Undefined);
                let key = match key {
                    Value::Symbol(symbol) => symbol.to_string(),
                    other => self.coerce_string(other)?,
                };
                let declaration = self.computed_declaration(node, pseudo);
                Value::Bool(
                    target.borrow().property(&key).is_some()
                        || self.has_property(&Value::Object(declaration), &key)?,
                )
            }
            ComputedStyleTrap::DeleteProperty => {
                let key = arguments.get(1).cloned().unwrap_or(Value::Undefined);
                let key = match key {
                    Value::Symbol(symbol) => symbol.to_string(),
                    other => self.coerce_string(other)?,
                };
                Value::Bool(self.delete_property(&Value::Object(target), &key, false)?)
            }
            ComputedStyleTrap::OwnKeys => {
                let declaration = Value::Object(self.computed_declaration(node, pseudo));
                let target_val = Value::Object(target);
                let mut keys = self.own_property_keys(&declaration, false)?;
                for key in self.own_property_keys(&target_val, false)? {
                    if !keys.contains(&key) {
                        keys.push(key);
                    }
                }
                keys.extend(self.own_property_keys(&declaration, true)?);
                keys.extend(self.own_property_keys(&target_val, true)?);
                Self::new_array(keys.into_iter().map(|key| key_value(&key)).collect())
            }
            ComputedStyleTrap::GetOwnPropertyDescriptor => {
                let key = arguments.get(1).cloned().unwrap_or(Value::Undefined);
                let key = match key {
                    Value::Symbol(symbol) => symbol.to_string(),
                    other => self.coerce_string(other)?,
                };
                let own = match self.own_property_of(&Value::Object(target), &key)? {
                    Some(property) => Some(property),
                    None => {
                        let declaration = self.computed_declaration(node, pseudo);
                        self.own_property_of(&Value::Object(declaration), &key)?
                    }
                };
                match own {
                    Some(property) => {
                        let value = match property.slot {
                            Slot::Data(value) => value,
                            _ => Value::Undefined,
                        };
                        plain_object([
                            ("value".to_string(), value),
                            ("writable".to_string(), Value::Bool(property.writable)),
                            ("enumerable".to_string(), Value::Bool(property.enumerable)),
                            (
                                "configurable".to_string(),
                                Value::Bool(property.configurable),
                            ),
                        ])
                    }
                    None => Value::Undefined,
                }
            }
        })
    }

    // the IdleDeadline handed to an idle callback; the page clock stands still while a task
    // runs, so the whole idle period remains
    pub(super) fn idle_now(&self) -> u64 {
        (self.page_time.now() * 1000.0) as u64
    }

    pub(super) fn idle_deadline(&self, expires: Option<u64>, end: u64) -> Value {
        let timed_out = expires.is_some_and(|due| self.idle_now() >= due);
        let end = if timed_out { 0 } else { end };
        self.host_record(
            "IdleDeadline",
            [
                ("didTimeout", Value::Bool(timed_out)),
                ("end", Value::Number(end as f64)),
            ],
        )
    }
}

// the longest idle period the HTML standard allows a callback
pub(super) const IDLE_PERIOD: u64 = 50_000;

// what one element's computed values are read from
struct ComputedInputs<'a> {
    style: &'a Style,
    font_size: f32,
    geometry: Option<BoxGeometry>,
    padding: crate::layout::ResolvedEdges,
    margin: crate::layout::ResolvedEdges,
    own: &'a BTreeMap<String, String>,
    // a flex or grid item, a float, an out of flow box and the root compute to a block-level
    // display whatever they declare
    blockified: bool,
    grid_item: bool,
    // display: none on it or an ancestor, the one way browsers leave an element without a box
    undisplayed: bool,
    // width and height apply to it, which they do not to an inline box that is not replaced
    sized: bool,
}

fn takes_size(document: &Document, node: NodeId, style: &Style, blockified: bool) -> bool {
    style.display != crate::Display::Inline
        || blockified
        || document.element(node).is_some_and(|element| {
            matches!(
                element.name.as_str(),
                "img"
                    | "canvas"
                    | "video"
                    | "audio"
                    | "iframe"
                    | "embed"
                    | "object"
                    | "svg"
                    | "input"
                    | "select"
                    | "textarea"
                    | "button"
            )
        })
}

fn undisplayed_ancestor(
    stylesheet: &Stylesheet,
    document: &crate::dom::Document,
    node: NodeId,
    state: &StyleState,
) -> bool {
    document.event_ancestors(node).any(|ancestor| {
        document.element(ancestor).is_some()
            && stylesheet
                .computed_style(document, ancestor, state)
                .is_none_or(|(style, _)| style.display == crate::Display::None)
    })
}

fn edge_index(side: &str) -> usize {
    ["top", "right", "bottom", "left"]
        .iter()
        .position(|&edge| side.ends_with(edge))
        .unwrap_or_default()
}

fn edge_values(edges: crate::layout::ResolvedEdges) -> [f32; 4] {
    [edges.top, edges.right, edges.bottom, edges.left]
}

// the used paddings and margins of a box, percentages taken of what layout took them of
fn used_edges(
    style: &Style,
    geometry: Option<BoxGeometry>,
    font_size: f32,
) -> (crate::layout::ResolvedEdges, crate::layout::ResolvedEdges) {
    let base = geometry
        .and_then(|geometry| geometry.edge_base)
        .unwrap_or(0.0);
    let margin_base = if style.used_margin() == style.margin {
        base
    } else {
        0.0
    };
    (
        resolve_edges(style.padding, base, font_size),
        resolve_margins(style.margin, margin_base, font_size),
    )
}

// a length as computed, where a percentage stays one, alone or in a function with the rest
fn computed_length(length: crate::css::Length, font_size: f32) -> String {
    crate::css::math::length_text(length, font_size, &css_number)
        .unwrap_or_else(|| "auto".to_string())
}

// a length that is never below zero. one with a percentage in it is only known once there is a box
// to take the percentage of
fn computed_size(length: crate::css::Length, font_size: f32) -> String {
    if length.has_percent() {
        return computed_length(length, font_size);
    }
    (length.resolve(0.0, font_size)).map_or_else(|| "auto".to_string(), |size| px(size.max(0.0)))
}

fn computed_value(property: &str, inputs: &ComputedInputs<'_>) -> String {
    let ComputedInputs {
        style,
        font_size,
        geometry,
        padding,
        margin,
        own,
        blockified,
        grid_item,
        undisplayed,
        sized,
    } = *inputs;
    // a table's collapsed borders are laid out as halves, and computed as they were asked for
    let border = match geometry {
        Some(geometry)
            if !(style.display.is_table_part()
                || style.border_collapse
                    && matches!(
                        style.display,
                        crate::Display::Table | crate::Display::InlineTable
                    )) =>
        {
            geometry.border
        }
        _ => used_border(style),
    };
    let border_widths = [border.top, border.right, border.bottom, border.left];
    // a percentage stays one where no box gives it a width to be taken of
    let edge = |length: crate::css::Length, used: f32| {
        if !length.has_percent() {
            let value = length.resolve(0.0, font_size).unwrap_or(used);
            px(if property.starts_with("padding-") {
                value.max(0.0)
            } else {
                value
            })
        } else if geometry.and_then(|geometry| geometry.edge_base).is_none() {
            computed_length(length, font_size)
        } else {
            px(used)
        }
    };
    let side_index = |name: &str| {
        ["top", "right", "bottom", "left"].iter().position(|side| {
            name.strip_prefix("border-")
                .is_some_and(|rest| rest.starts_with(side))
        })
    };
    let length = |value: crate::css::Length, basis: f32| {
        value
            .resolve(basis, font_size)
            .map_or_else(|| "auto".to_string(), px)
    };
    match property {
        "visibility" => match style.visibility {
            crate::css::Visibility::Visible => "visible",
            crate::css::Visibility::Hidden => "hidden",
            crate::css::Visibility::Collapse => "collapse",
        }
        .to_string(),
        "display"
            if style.old_box.shown
                && matches!(style.display, crate::Display::Block | crate::Display::Flex) =>
        {
            "-webkit-box".to_string()
        }
        "display"
            if style.old_box.shown
                && matches!(
                    style.display,
                    crate::Display::InlineBlock | crate::Display::InlineFlex
                ) =>
        {
            match blockified {
                true => "-webkit-box".to_string(),
                false => "-webkit-inline-box".to_string(),
            }
        }
        "-webkit-box-orient" => match style.old_box.vertical {
            true => "vertical",
            false => "horizontal",
        }
        .to_string(),
        "-webkit-box-direction" => match style.old_box.reversed {
            true => "reverse",
            false => "normal",
        }
        .to_string(),
        "-webkit-box-flex" => css_number(f64::from(style.old_box.flex)),
        "-webkit-box-ordinal-group" => style.old_box.group.to_string(),
        "display" => match (style.alt_box.or(style.told_display)).unwrap_or(style.display) {
            display if blockified => display.blockified(),
            display => display,
        }
        .name()
        .to_string(),
        "position" => match style.position {
            Position::Static => "static",
            Position::Relative => "relative",
            Position::Sticky => "sticky",
            Position::Absolute => "absolute",
            Position::Fixed => "fixed",
        }
        .to_string(),
        "color" => color_text(style.color),
        "background-color" => color_text(style.background),
        "opacity" => css_number(f64::from(style.opacity)),
        "font-size" => px(font_size),
        "font-weight" => style.font_weight.0.to_string(),
        "font-style" => if style.italic { "italic" } else { "normal" }.to_string(),
        "font-stretch" => {
            let percent = css_number(f64::from(style.font_stretch) / 100.0);
            format!("{percent}%")
        }
        "font-family" => crate::font::font_stack_names(style.font_family).map_or_else(
            || "\"Times New Roman\"".to_string(),
            |names| names.join(", "),
        ),
        // each shadow as its colour, offsets, blur and spread, inset last
        "box-shadow" => style.shadows.map_or_else(
            || "none".to_string(),
            |list| {
                list.shadows()
                    .iter()
                    .map(|shadow| {
                        let lengths =
                            [shadow.offset_x, shadow.offset_y, shadow.blur, shadow.spread]
                                .map(|value| length(value, 0.0))
                                .join(" ");
                        let inset = if shadow.inset { " inset" } else { "" };
                        format!("{} {lengths}{inset}", color_text(shadow.color))
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            },
        ),
        "quotes" => style.quotes.serialize(),
        "text-wrap" | "text-wrap-mode" | "text-wrap-style" => {
            let mode = if style.wrap { "wrap" } else { "nowrap" };
            let wrap_style = match style.text_wrap_style {
                crate::css::TextWrapStyle::Auto => "auto",
                crate::css::TextWrapStyle::Balance => "balance",
                crate::css::TextWrapStyle::Pretty => "pretty",
                crate::css::TextWrapStyle::Stable => "stable",
            };
            match property {
                "text-wrap-mode" => mode.to_string(),
                "text-wrap-style" => wrap_style.to_string(),
                _ if wrap_style == "auto" => mode.to_string(),
                _ if style.wrap => wrap_style.to_string(),
                _ => format!("{mode} {wrap_style}"),
            }
        }
        "white-space-collapse" => match style.space_collapse {
            crate::css::SpaceCollapse::Collapse => "collapse",
            crate::css::SpaceCollapse::Preserve => "preserve",
            crate::css::SpaceCollapse::PreserveBreaks => "preserve-breaks",
            crate::css::SpaceCollapse::BreakSpaces => "break-spaces",
        }
        .to_string(),
        "line-height" => style
            .line_height
            .resolve(font_size, font_size)
            .map_or_else(|| "normal".to_string(), |height| px(height.max(0.0))),
        "width" | "height" => match geometry.filter(|_| sized) {
            Some(geometry) => {
                let padding = if style.used_padding() == style.padding {
                    padding
                } else {
                    crate::layout::ResolvedEdges::default()
                };
                let bars = geometry.scrollbars();
                let (extent, edges) = if property == "width" {
                    (
                        geometry.rect.width,
                        padding.left
                            + padding.right
                            + geometry.border.left
                            + geometry.border.right
                            + bars.0,
                    )
                } else {
                    (
                        geometry.rect.height,
                        padding.top
                            + padding.bottom
                            + geometry.border.top
                            + geometry.border.bottom
                            + bars.1,
                    )
                };
                // the resolved value is the size box-sizing names: the border box or the content
                if style.box_sizing == crate::css::BoxSizing::BorderBox {
                    px(extent)
                } else {
                    px((extent - edges).max(0.0))
                }
            }
            // a displayed element that layout left without a box reads auto rather than a size
            // it does not have
            None if !undisplayed && sized => "auto".to_string(),
            None if style.stretched[usize::from(property == "height")] => "stretch".to_string(),
            // with no box the resolved value is the computed one
            None => match style.content_size[usize::from(property == "height")] {
                crate::css::ContentSize::Fit => "fit-content".to_string(),
                crate::css::ContentSize::Max => "max-content".to_string(),
                crate::css::ContentSize::Min => "min-content".to_string(),
                crate::css::ContentSize::Stretch => "stretch".to_string(),
                crate::css::ContentSize::None => match if property == "width" {
                    style.width
                } else {
                    style.height
                } {
                    // a size calc() takes below zero computes to zero
                    crate::css::Length::Percent(percent) => {
                        format!("{}%", css_number(f64::from(percent.max(0.0))))
                    }
                    size => computed_size(size, font_size),
                },
            },
        },
        side @ ("margin-top" | "margin-right" | "margin-bottom" | "margin-left") => {
            let index = edge_index(side);
            let declared = style.margin;
            let declared = [declared.top, declared.right, declared.bottom, declared.left];
            match geometry {
                _ if declared[index] != crate::css::Length::Auto => {
                    edge(declared[index], edge_values(margin)[index])
                }
                // a grid item's auto margins align it without being kept as margins
                Some(_) if grid_item => px(0.0),
                Some(geometry) => px(edge_values(geometry.margin)[index]),
                None => "auto".to_string(),
            }
        }
        "padding-top" => edge(style.padding.top, padding.top),
        "padding-right" => edge(style.padding.right, padding.right),
        "padding-bottom" => edge(style.padding.bottom, padding.bottom),
        "padding-left" => edge(style.padding.left, padding.left),
        corner if corner.ends_with("-radius") => {
            let index = match corner {
                "border-top-left-radius" => 0,
                "border-top-right-radius" => 1,
                "border-bottom-right-radius" => 2,
                _ => 3,
            };
            let (horizontal, vertical) = style.border_radius[index];
            // a percentage computes to itself, whatever it comes to on this box
            let horizontal = computed_size(horizontal, font_size);
            let vertical = computed_size(vertical, font_size);
            if horizontal == vertical {
                horizontal
            } else {
                format!("{horizontal} {vertical}")
            }
        }
        "outline-color" => color_text(style.outline.side.color.unwrap_or(style.color)),
        side if side.starts_with("scroll-margin-") || side.starts_with("scroll-padding-") => {
            let data = style.scroll_snap.map(|handle| handle.data());
            let edges = if side.starts_with("scroll-margin-") {
                data.map_or_else(crate::css::Edges::zero, |data| data.margin)
            } else {
                data.map_or_else(crate::css::Edges::auto, |data| data.padding)
            };
            let value = match side.rsplit('-').next() {
                Some("top") => edges.top,
                Some("right") => edges.right,
                Some("bottom") => edges.bottom,
                _ => edges.left,
            };
            computed_length(value, font_size)
        }
        // an origin resolves against the border box, which an inline box has none of
        "transform-origin" | "perspective-origin" => {
            let (x, y) = if property == "transform-origin" {
                style.transform_origin
            } else {
                style.perspective_origin
            };
            match geometry {
                Some(found) if !undisplayed => {
                    let (width, height) = if sized {
                        (found.rect.width, found.rect.height)
                    } else {
                        (0.0, 0.0)
                    };
                    let depth = own
                        .get(property)
                        .and_then(|value| crate::css::split_words(value).get(2).copied())
                        .and_then(crate::css::parse_length)
                        .and_then(|z| z.resolve(0.0, font_size))
                        .filter(|&z| z != 0.0);
                    let mut text = format!("{} {}", length(x, width), length(y, height));
                    if property == "transform-origin"
                        && let Some(z) = depth
                    {
                        text = format!("{text} {}", px(z));
                    }
                    text
                }
                _ => own
                    .get(property)
                    .cloned()
                    .unwrap_or_else(|| "50% 50%".to_string()),
            }
        }
        "outline-style" => style.outline.side.style.name().to_string(),
        // unlike a border, an outline keeps its width with no style to draw
        "-webkit-text-stroke-width" => px(style.text_decoration.stroke.width),
        "outline-width" => {
            let width = style.outline.side.width;
            let scale = crate::font::device_scale();
            px(if width > 0.0 {
                (width * scale).floor().max(1.0) / scale
            } else {
                0.0
            })
        }
        side if side.ends_with("-width") => {
            px(side_index(side).map_or(0.0, |index| border_widths[index]))
        }
        side if side.ends_with("-style") => side_index(side)
            .map_or("none", |index| style.border[index].style.name())
            .to_string(),
        side if side.ends_with("-color") => color_text(
            side_index(side)
                .and_then(|index| style.border[index].color)
                .unwrap_or(style.color),
        ),
        // an absolute box reports the offsets layout used, and so does a relative one whose offset
        // is a percentage, less any bare translate it is drawn with
        side @ ("top" | "right" | "bottom" | "left")
            if let Some(geometry) = geometry
                && !undisplayed
                && matches!(
                    style.position,
                    Position::Absolute | Position::Fixed | Position::Relative
                ) =>
        {
            let inset = style.inset;
            let declared = [inset.top, inset.right, inset.bottom, inset.left][edge_index(side)];
            if !declared.has_percent()
                && let Some(value) = declared.resolve(0.0, font_size)
            {
                return px(value);
            }
            let used = edge_values(geometry.inset);
            if style.position != Position::Relative {
                return px(used[edge_index(side)]);
            }
            let (x, y) = if style.has_transform() {
                (0.0, 0.0)
            } else {
                (
                    style
                        .translate
                        .0
                        .resolve(geometry.rect.width, font_size)
                        .unwrap_or(0.0),
                    style
                        .translate
                        .1
                        .resolve(geometry.rect.height, font_size)
                        .unwrap_or(0.0),
                )
            };
            px([used[0] - y, used[1] + x, used[2] + y, used[3] - x][edge_index(side)])
        }
        // a relatively positioned box reports an auto offset as the negation of the opposite one
        side @ ("top" | "right" | "bottom" | "left")
            if style.position == Position::Relative && !undisplayed =>
        {
            let inset = style.inset;
            let declared = [inset.top, inset.right, inset.bottom, inset.left]
                .map(|value| value.resolve(0.0, font_size));
            let index = edge_index(side);
            px(declared[index]
                .or(declared[(index + 2) % 4].map(|offset| 0.0 - offset))
                .unwrap_or_default())
        }
        side @ ("top" | "right" | "bottom" | "left") => {
            let inset = style.inset;
            computed_length(
                [inset.top, inset.right, inset.bottom, inset.left][edge_index(side)],
                font_size,
            )
        }
        "z-index" => style
            .z_index
            .map_or_else(|| "auto".to_string(), |index| index.to_string()),
        "contain" => style.contain.name(),
        "overflow-anchor" => if style.overflow_anchor_none {
            "none"
        } else {
            "auto"
        }
        .to_string(),
        "overflow-x" => style.overflow_axes()[0].name().to_string(),
        "overflow-y" => style.overflow_axes()[1].name().to_string(),
        "flex-direction" => match style.flex_direction {
            FlexDirection::Row => "row",
            FlexDirection::RowReverse => "row-reverse",
            FlexDirection::Column => "column",
            FlexDirection::ColumnReverse => "column-reverse",
        }
        .to_string(),
        "flex-grow" => css_number(f64::from(style.flex_grow)),
        "justify-content" => style.justify_content.name(),
        "align-content" => style.align_content.name(),
        "align-items" => style.align_items.name(),
        "justify-items" => style.justify_items.name(),
        "align-self" | "justify-self" => {
            let align = if property == "align-self" {
                style.align_self
            } else {
                style.justify_self
            };
            if style.anchor.is_some_and(|handle| {
                let anchor = handle.data();
                if property == "align-self" {
                    anchor.align_self_anchor_center
                } else {
                    anchor.justify_self_anchor_center
                }
            }) {
                "anchor-center".to_string()
            } else {
                align.map_or_else(|| "auto".to_string(), Alignment::name)
            }
        }
        "row-gap" | "column-gap" => {
            let gap = match property {
                "row-gap" => style.row_gap,
                _ => style.gap,
            };
            match gap {
                crate::css::Length::Auto => "normal".to_string(),
                gap => computed_size(gap, font_size),
            }
        }
        "text-align" => match style.text_align {
            TextAlign::Start => "start".to_string(),
            TextAlign::Justify => "justify".to_string(),
            TextAlign::End => "end".to_string(),
            TextAlign::Left => "left".to_string(),
            TextAlign::Center => "center".to_string(),
            TextAlign::Right => "right".to_string(),
            TextAlign::WebkitLeft => "-webkit-left".to_string(),
            TextAlign::WebkitCenter => "-webkit-center".to_string(),
            TextAlign::WebkitRight => "-webkit-right".to_string(),
        },
        "text-indent" => computed_length(style.text_indent, font_size),
        "tab-size" => match style.tab_size {
            crate::css::TabSize::Spaces(spaces) => css_number(f64::from(spaces)),
            crate::css::TabSize::Length(length) => computed_length(length, font_size),
        },
        "text-transform" => match style.text_transform {
            TextTransform::None => "none",
            TextTransform::Uppercase => "uppercase",
            TextTransform::Lowercase => "lowercase",
            TextTransform::Capitalize => "capitalize",
        }
        .to_string(),
        "word-spacing" => computed_length(style.word_spacing, font_size),
        _ => match style.letter_spacing.resolve(0.0, font_size) {
            Some(0.0) | None if !style.letter_spacing.has_percent() => "normal".to_string(),
            _ => computed_length(style.letter_spacing, font_size),
        },
    }
}

// how far a scrollport moves so a span inside it lines up as the alignment asks; nearest
// moves the least that shows the span, or not at all when it already shows or overfills
fn align_delta(start: f32, size: f32, port: f32, port_size: f32, alignment: &str) -> f32 {
    let (end, port_end) = (start + size, port + port_size);
    match alignment {
        "start" => start - port,
        "end" => end - port_end,
        "center" => (start + end - port - port_end) / 2.0,
        "center-if-needed" if end <= port || start >= port_end => {
            (start + end - port - port_end) / 2.0
        }
        _ if (start < port) == (end > port_end) => 0.0,
        _ if (start < port) == (size <= port_size) => start - port,
        _ => end - port_end,
    }
}

fn computed_style_version(stylesheet: &Stylesheet, document: &Document) -> (u64, u64, u64, u64) {
    if stylesheet.follows_versions() && !document.has_shadow_roots() {
        (
            document.selector_version(),
            document.custom_style_version(),
            document.inline_style_version(),
            document.rules_version(),
        )
    } else {
        (document.version(), 0, 0, document.rules_version())
    }
}

// whether the value is one of the element's box as it was laid out
fn of_the_box(property: &str) -> bool {
    matches!(
        property,
        "width"
            | "height"
            | "top"
            | "right"
            | "bottom"
            | "left"
            | "transform"
            | "grid-template-columns"
            | "grid-template-rows"
    ) || property.starts_with("margin-")
        || property.starts_with("padding-")
        || ["-radius", "-width", "-origin"]
            .iter()
            .any(|end| property.ends_with(end))
}

fn of_style_alone(property: &str) -> bool {
    let longhands = DERIVED_SHORTHANDS
        .iter()
        .find(|&&(shorthand, _)| shorthand == property);
    match longhands {
        Some((_, longhands)) => longhands.iter().all(|longhand| of_style_alone(longhand)),
        // the text of content names attributes of the element
        None => property != "content" && !LOGICAL.contains(&property) && !of_the_box(property),
    }
}

pub(super) fn known_css_property_key(key: &str) -> Option<&'static str> {
    let css = crate::properties::standard(crate::properties::scripted(key)?);
    computes_property(css).then_some(css)
}

pub(super) fn computes_property(css: &str) -> bool {
    COMPUTED.contains(&css)
        || DERIVED_SHORTHANDS.iter().any(|&(name, _)| name == css)
        || PLAIN.iter().any(|&(name, _)| name == css)
        || INHERITED.iter().any(|&(name, _)| name == css)
        || LOGICAL.contains(&css)
}

// the styles getComputedStyle worked out, kept for the next read while the style versions,
// sheet and state they were worked out under stand
type Declaration = Rc<BTreeMap<String, String>>;

// one element's computed declaration: the handler of every proxy getComputedStyle hands out
// for it, and the full declaration they list from, filled in place again once what it was
// filled from moves; each proxy keeps a target of its own for what a page sets on it
pub(super) struct ComputedStyleShared {
    pub(super) handler: ObjectHandle,
    pub(super) declaration: ObjectHandle,
    filled_at: Option<ComputedStamp>,
}

#[derive(Clone, PartialEq)]
struct ComputedStamp {
    version: u64,
    sheet: Option<crate::navigation::SheetIdentity>,
    viewport: (f32, f32),
}

pub(super) struct KeptComputed {
    version: (u64, u64, u64, u64),
    // the last check of the cascades, and the stamp of the writes so far
    checked: u64,
    stamp: u64,
    sheet: crate::navigation::SheetIdentity,
    // the scroll driven animations the styles were worked out with
    scrolled: Option<u64>,
    state: Box<StyleState>,
    styles: crate::css::KeptStyles,
    // pseudo-element declarations read in full, by the document version they were read at
    pseudo_values: HashMap<(NodeId, crate::css::PseudoElement), (u64, Declaration)>,
    // the root element's font size and line height, which rem and rlh measure
    root: Option<(f32, f32)>,
    // what script was told of elements' styles, by the document version it was read at
    values: (u64, HashMap<(NodeId, &'static str), Option<JsStr>>),
}

const INITIAL_ROOT: (f32, f32) = (16.0, crate::css::INITIAL_LINE_HEIGHT);

enum Rendered<'a> {
    Text(&'a str),
    // collapsible white space, which shows as one space between words on a line
    Space,
    // a preserved newline or a br
    LineFeed,
    // newlines a block or paragraph needs around it, which merge with their neighbours'
    Breaks(usize),
}

// the part of a text node's text a range holds, none where it holds none or the text is inert,
// and all of it without a range
fn range_part<'a>(
    document: &Document,
    range: Option<crate::dom::LiveRange>,
    text_node: NodeId,
    text: &'a str,
) -> Option<&'a str> {
    let Some(range) = range else {
        return Some(text);
    };
    if crate::layout::is_inert(document, text_node) {
        return None;
    }
    let length = text.encode_utf16().count();
    let at = |offset| crate::dom::Boundary {
        node: text_node,
        offset,
    };
    let (start, end) = (range.start, range.end);
    if (text_node != start.node
        && document.compare_boundaries(at(length), start) != Some(std::cmp::Ordering::Greater))
        || (text_node != end.node
            && document.compare_boundaries(at(0), end) != Some(std::cmp::Ordering::Less))
    {
        return None;
    }
    let from = if text_node == start.node {
        start.offset
    } else {
        0
    };
    let to = if text_node == end.node {
        end.offset
    } else {
        length
    };
    let byte = |units: usize| {
        let mut seen = 0;
        text.char_indices()
            .find(|(_, character)| {
                seen += character.len_utf16();
                seen > units
            })
            .map_or(text.len(), |(index, _)| index)
    };
    Some(&text[byte(from)..byte(to).max(byte(from))])
}

// a node's rendered text, each element styled from its parent's style as the cascade goes
fn collect_rendered<'a>(
    document: &'a Document,
    node: NodeId,
    (own, font_size): &(crate::css::Style, f32),
    child_style: &dyn Fn(NodeId, &crate::css::Style, f32) -> (crate::css::Style, f32),
    within: &dyn Fn(NodeId, &'a str) -> Option<&'a str>,
    selecting: bool,
    items: &mut Vec<Rendered<'a>>,
) {
    use crate::Display;
    use crate::css::SpaceCollapse;
    let children = document.children(node);
    // a shadow host shows the light children its slots take and none of the others
    let host = document.shadow_root(node).is_some();
    // the children of a flex or grid container are blocks, whatever display they ask for
    let items_are_blocks = matches!(
        own.display,
        Display::Flex | Display::InlineFlex | Display::Grid | Display::InlineGrid
    );
    let styles = children
        .iter()
        .map(|&child| {
            document
                .element(child)
                .map(|_| child_style(child, own, *font_size))
        })
        .collect::<Vec<_>>();
    for (index, &child) in children.iter().enumerate() {
        if host && document.assigned_slot(child).is_none() {
            continue;
        }
        if let Some(text) = document.text(child) {
            if own.visibility != crate::css::Visibility::Visible {
                continue;
            }
            let Some(text) = within(child, text) else {
                continue;
            };
            let keeps_spaces = matches!(
                own.space_collapse,
                SpaceCollapse::Preserve | SpaceCollapse::BreakSpaces
            );
            let keeps_breaks = own.space_collapse != SpaceCollapse::Collapse;
            for (line_index, line) in text.split('\n').enumerate() {
                if line_index > 0 {
                    items.push(if keeps_breaks {
                        Rendered::LineFeed
                    } else {
                        Rendered::Space
                    });
                }
                if keeps_spaces {
                    items.push(Rendered::Text(line));
                    continue;
                }
                let mut rest = line;
                while !rest.is_empty() {
                    let word = rest.trim_start_matches([' ', '\t', '\r', '\x0c']);
                    if word.len() < rest.len() {
                        items.push(Rendered::Space);
                    }
                    let end = word.find([' ', '\t', '\r', '\x0c']).unwrap_or(word.len());
                    if end > 0 {
                        items.push(Rendered::Text(&word[..end]));
                    }
                    rest = &word[end..];
                }
            }
            continue;
        }
        let (Some(element), Some(styled)) = (document.element(child), &styles[index]) else {
            continue;
        };
        let display = styled.0.display;
        if display == Display::None {
            continue;
        }
        if element.name == "br" {
            if within(child, "").is_some() {
                items.push(Rendered::LineFeed);
            }
            continue;
        }
        let blockified = items_are_blocks
            || styled.0.float != crate::css::Float::None
            || styled.0.position.is_out_of_flow();
        let breaks = match display {
            _ if element.name == "p" => 2,
            _ if blockified => 1,
            Display::Block
            | Display::Flex
            | Display::Grid
            | Display::FlowRoot
            | Display::ListItem
            | Display::Table
            | Display::TableCaption
            | Display::TableRow => 1,
            _ => 0,
        };
        // a selection's text gives a paragraph one line before it and two after
        let leading = if selecting && breaks == 2 { 1 } else { breaks };
        items.push(Rendered::Breaks(leading));
        collect_rendered(
            document,
            child,
            styled,
            child_style,
            within,
            selecting,
            items,
        );
        let cell_follows = display == Display::TableCell
            && styles[index + 1..]
                .iter()
                .flatten()
                .any(|(next, _)| next.display == Display::TableCell);
        if cell_follows {
            items.push(Rendered::Text("\t"));
        }
        items.push(Rendered::Breaks(breaks));
    }
}

fn join_rendered(items: &[Rendered<'_>]) -> String {
    let mut text = String::new();
    let mut space = false;
    let mut breaks = 0;
    for item in items {
        match item {
            Rendered::Breaks(count) => breaks = breaks.max(*count),
            Rendered::Space => space = true,
            Rendered::Text("") => {}
            Rendered::Text(_) | Rendered::LineFeed => {
                if breaks > 0 && !text.is_empty() {
                    text.extend(std::iter::repeat_n('\n', breaks));
                } else if space
                    && matches!(item, Rendered::Text(_))
                    && !text.is_empty()
                    && !text.ends_with('\n')
                {
                    text.push(' ');
                }
                breaks = 0;
                space = false;
                match item {
                    Rendered::Text(words) => text.push_str(words),
                    _ => text.push('\n'),
                }
            }
        }
    }
    text
}

// the pseudo-element getComputedStyle's second argument names: none for a name without a leading
// colon such as the false older scripts pass, before and after also with one colon or none as
// browsers still take them, and an error for a colon name that is no pseudo-element
fn computed_pseudo_element(name: &str) -> Result<Option<crate::css::PseudoElement>, ()> {
    use crate::css::PseudoElement;
    if name.is_empty() {
        return Ok(None);
    }
    let lower = name.to_ascii_lowercase();
    let bare = lower.trim_start_matches(':');
    let colons = lower.len() - bare.len();
    // a functional name answers for any argument, closed or left open at the end
    let (bare, functional) = match bare.split_once('(') {
        Some((head, _)) => (head, true),
        None => (bare, false),
    };
    match (bare, colons, functional) {
        ("before", 0..=2, false) => Ok(Some(PseudoElement::Before)),
        ("after", 0..=2, false) => Ok(Some(PseudoElement::After)),
        ("first-letter", 1..=2, false) => Ok(Some(PseudoElement::FirstLetter)),
        ("first-line", 1..=2, false) => Ok(Some(PseudoElement::Unstyled)),
        (_, 0, _) => Ok(None),
        (_, 1 | 3.., _) => Err(()),
        ("marker", _, false) => Ok(Some(PseudoElement::Marker)),
        ("placeholder", _, false) => Ok(Some(PseudoElement::Placeholder)),
        ("selection", _, false) => Ok(Some(PseudoElement::Selection)),
        ("highlight", _, true) => {
            let argument = name.split_once('(').map_or("", |(_, argument)| argument);
            let argument = argument.strip_suffix(')').unwrap_or(argument).trim();
            Ok(Some(PseudoElement::Highlight(
                crate::css::ViewTransitionName::intern(argument),
            )))
        }
        ("backdrop", _, false) => Ok(Some(PseudoElement::Backdrop)),
        ("-webkit-scrollbar", _, false) => Ok(Some(PseudoElement::Scrollbar)),
        ("-webkit-scrollbar-track", _, false) => Ok(Some(PseudoElement::ScrollbarTrack)),
        ("-webkit-scrollbar-thumb", _, false) => Ok(Some(PseudoElement::ScrollbarThumb)),
        ("-webkit-scrollbar-corner", _, false) => Ok(Some(PseudoElement::ScrollbarCorner)),
        ("-webkit-slider-thumb", _, false) => Ok(Some(PseudoElement::SliderThumb)),
        ("-webkit-slider-runnable-track", _, false) => Ok(Some(PseudoElement::SliderTrack)),
        // names chrome reads as the element itself
        ("cue" | "-webkit-input-placeholder", _, false) => Ok(None),
        ("view-transition", _, false) => Ok(Some(PseudoElement::ViewTransition)),
        ("view-transition-group", _, true) => Ok(Some(PseudoElement::ViewTransitionGroup(
            crate::css::ViewTransitionTarget::Any,
        ))),
        ("view-transition-image-pair", _, true) => Ok(Some(
            PseudoElement::ViewTransitionImagePair(crate::css::ViewTransitionTarget::Any),
        )),
        ("view-transition-old", _, true) => Ok(Some(PseudoElement::ViewTransitionOld(
            crate::css::ViewTransitionTarget::Any,
        ))),
        ("view-transition-new", _, true) => Ok(Some(PseudoElement::ViewTransitionNew(
            crate::css::ViewTransitionTarget::Any,
        ))),
        (
            "file-selector-button"
            | "spelling-error"
            | "grammar-error"
            | "target-text"
            | "search-text"
            | "details-content"
            | "checkmark"
            | "picker-icon"
            | "column"
            | "-webkit-scrollbar-button"
            | "-webkit-scrollbar-track-piece"
            | "-webkit-resizer",
            _,
            false,
        )
        | ("picker" | "scroll-button", _, true) => Ok(Some(PseudoElement::Unstyled)),
        _ => Err(()),
    }
}

#[cfg(test)]
mod tests {
    use super::{css_number, range_parts, resolved_colors_in};
    use crate::css::Stylesheet;
    use crate::dom::{Boundary, Document, LiveRange};
    use crate::script::{LayoutInputs, ScriptRuntime};
    use std::cell::RefCell;
    use std::rc::Rc;

    #[test]
    fn the_parts_of_a_range_are_those_its_boundary_points_give() {
        let document = Document::parse(
            "<div>ab<p>c<b></b><i>d<!--e--><u>f</u></i></p><br>g<s><q>h</q></s></div><p>i</p>",
        )
        .unwrap();
        let root = document.descendants(document.root()).next().unwrap();
        let nodes: Vec<_> = document.descendants(document.tree_root(root)).collect();
        let points: Vec<_> = (nodes.iter())
            .flat_map(|&node| {
                (0..=document.node_length(node)).map(move |offset| Boundary { node, offset })
            })
            .collect();
        let order = |a, b| document.compare_boundaries(a, b).unwrap();
        let mut looked = 0;
        for &start in &points {
            for &end in &points {
                if order(start, end).is_gt() {
                    continue;
                }
                looked += 1;
                let contained = |node| {
                    let offset = document.node_length(node);
                    order(Boundary { node, offset: 0 }, start).is_gt()
                        && order(Boundary { node, offset }, end).is_lt()
                };
                let elements: Vec<_> = (nodes.iter().copied())
                    .filter(|&node| document.element(node).is_some() && contained(node))
                    .filter(|&node| !document.parent(node).is_some_and(contained))
                    .collect();
                let texts: Vec<_> = (nodes.iter().copied())
                    .filter(|&node| document.is_text(node))
                    .filter(|&node| node == start.node || node == end.node || contained(node))
                    .map(|node| {
                        let from = if node == start.node { start.offset } else { 0 };
                        let length = document.node_length(node);
                        let to = if node == end.node { end.offset } else { length };
                        (node, from, to)
                    })
                    .collect();
                let (found, spans) = range_parts(&document, LiveRange { start, end });
                let mut spans: Vec<_> = spans.into_iter().collect();
                spans.sort_by_key(|(_, (place, ..))| *place);
                let place = |node| nodes.iter().position(|&other| other == node);
                let mut together: Vec<_> = (found.iter().map(|&(place, node)| (place, node)))
                    .chain(spans.iter().map(|&(node, (place, ..))| (place, node)))
                    .collect();
                together.sort_unstable_by_key(|(place, _)| *place);
                assert!(together.is_sorted_by_key(|&(_, node)| place(node)));
                let found: Vec<_> = found.into_iter().map(|(_, node)| node).collect();
                let spans: Vec<_> = (spans.into_iter())
                    .map(|(node, (_, from, to))| (node, from, to))
                    .collect();
                assert_eq!((found, spans), (elements, texts), "{start:?} to {end:?}");
            }
        }
        assert!(looked > 500);
    }

    #[test]
    fn boxes_looked_up_together_are_those_of_the_whole_page() {
        use crate::css::random_pages::{Dice, nested_boxes, seeds};
        use crate::layout::BoxGeometry;

        fn outermost(
            document: &Document,
            all: &crate::hashing::HashMap<crate::NodeId, Vec<BoxGeometry>>,
            node: crate::NodeId,
            found: &mut Vec<BoxGeometry>,
        ) {
            for &child in document.flat_children(node).iter() {
                match all.get(&child) {
                    Some(own) => found.extend(own),
                    None => outermost(document, all, child, found),
                }
            }
        }
        let (mut without, mut shaded) = (0, 0);
        for seed in seeds(120) {
            let mut dice = Dice(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
            let markup = nested_boxes(&mut dice, 3);
            let document = Rc::new(RefCell::new(Document::parse(&markup).unwrap()));
            let mut runtime = ScriptRuntime::new(document.clone());
            runtime.layout_inputs = Some(Rc::new(RefCell::new(LayoutInputs {
                stylesheet: Rc::new(Stylesheet::parse("").unwrap()),
                sheets: Vec::new(),
                sheets_version: document.borrow().sheets_version(),
                unparsed_sheets: None,
                notes: Vec::new(),
                fonts: Rc::new(crate::font::FontSet::default()),
                fonts_stamp: 0,
                extras: crate::css::StyleState::default(),
                motion: crate::motion::Motion::default(),
            })));
            let measured = runtime.measure().expect("the page should be laid out");
            let all = measured.layout.box_index();
            let document = document.borrow();
            let nodes: Vec<_> = (document.descendants(document.root()))
                .flat_map(|node| std::iter::once(node).chain(document.shadow_root(node)))
                .flat_map(|node| std::iter::once(node).chain(document.descendants(node)))
                .collect();
            let some: Vec<_> = (nodes.iter().copied())
                .filter(|_| dice.below(3) == 0)
                .collect();
            measured.look_up_inside(&document, some);
            for &node in &nodes {
                let own = all.get(&node).cloned().unwrap_or_default();
                without += usize::from(own.is_empty());
                shaded += usize::from(document.shadow_root(node).is_some());
                let mut inside = Vec::new();
                outermost(&document, &all, node, &mut inside);
                assert!(
                    measured.boxes_inside(&document, node) == inside
                        && measured.lookup_boxes(&document, node) == own,
                    "seed {seed}: {node:?} of {markup}"
                );
            }
        }
        assert!(without > 300 && shaded > 50, "{without}, {shaded}");
    }

    #[test]
    fn a_shadow_left_open_is_closed_by_the_end_of_its_value() {
        let resolved =
            |value: &str| resolved_colors_in("filter", value, crate::Color::BLACK).unwrap();
        for (value, expected) in [
            (
                "drop-shadow(1px 2px red)",
                "drop-shadow(rgb(255, 0, 0) 1px 2px 0px)",
            ),
            (
                "drop-shadow(1px 2px red",
                "drop-shadow(rgb(255, 0, 0) 1px 2px 0px)",
            ),
            ("url(x) drop-shadow(", "url(x) drop-shadow(0px 0px 0px)"),
            ("drop-shadow(\u{e9}", "drop-shadow(\u{e9} 0px 0px 0px)"),
        ] {
            assert_eq!(resolved(value), expected, "{value}");
        }
    }

    #[test]
    fn css_numbers_print_as_percent_g_with_six_digits() {
        let printed: Vec<String> = [
            1.0,
            0.5,
            1.0 / 3.0,
            1e21,
            -0.0,
            1234567.5,
            123456.7,
            0.0001,
            0.00001234,
            -2.5,
        ]
        .into_iter()
        .map(css_number)
        .collect();
        assert_eq!(
            printed,
            [
                "1",
                "0.5",
                "0.333333",
                "1e+21",
                "0",
                "1.23457e+06",
                "123457",
                "0.0001",
                "1.234e-05",
                "-2.5"
            ]
        );
    }

    #[test]
    fn lazy_computed_style_resolves_custom_properties_and_skips_text_versions() {
        let css = ":root { --accent: #9e9e9e; --live: var(--accent); } .box { color: rgb(10, 20, 30); --own: 42px; }";
        let html = format!(
            "<!doctype html><html><head><style>{css}</style></head><body><div id=\"a\" class=\"box\"><span id=\"t\">100</span></div></body></html>"
        );
        let document = Rc::new(RefCell::new(Document::parse(&html).unwrap()));
        let stylesheet = Rc::new(Stylesheet::parse(css).unwrap());
        let inputs = Rc::new(RefCell::new(LayoutInputs {
            stylesheet,
            sheets: Vec::new(),
            sheets_version: document.borrow().sheets_version(),
            unparsed_sheets: None,
            notes: Vec::new(),
            fonts: Rc::new(crate::font::FontSet::default()),
            fonts_stamp: 0,
            extras: crate::css::StyleState::default(),
            motion: crate::motion::Motion::default(),
        }));
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime.layout_inputs = Some(inputs);
        runtime
            .execute(
                r##"(() => {
                    const a = document.getElementById("a");
                    const cs = getComputedStyle(a);
                    const p1 = cs.getPropertyValue("--live");
                    const p2 = cs.getPropertyValue("--own");
                    const col = cs.color;
                    const ownKeysLen = Object.keys(cs).length;
                    const hasColor = "color" in cs;
                    const len = cs.length;
                    const zero = cs[0];
                    a.style.setProperty("--accent", "#ffffff");
                    const p3 = ["--accent", "--live"].map(name => cs.getPropertyValue(name));
                    a.setAttribute("data-out", [p1, p2, col, ownKeysLen > 10, hasColor, len > 10, typeof zero === "string", p3].join("|"));
                })()"##,
            )
            .expect("script should succeed");
        let out = {
            let doc = document.borrow();
            let a = doc.find_element_by_id("a").unwrap();
            doc.element(a)
                .unwrap()
                .attr("data-out")
                .unwrap()
                .to_string()
        };
        assert_eq!(
            out,
            "#9e9e9e|42px|rgb(10, 20, 30)|true|true|true|true|#ffffff,#9e9e9e"
        );
        let before = {
            let doc = document.borrow();
            (
                doc.selector_version(),
                doc.custom_style_version(),
                doc.inline_style_version(),
            )
        };
        runtime
            .execute(r#"document.getElementById("t").firstChild.data = "200";"#)
            .expect("text update should succeed");
        let after = {
            let doc = document.borrow();
            (
                doc.selector_version(),
                doc.custom_style_version(),
                doc.inline_style_version(),
            )
        };
        assert_eq!(
            before, after,
            "text-only edit should not bump style versions"
        );
    }

    #[test]
    fn a_boxless_element_reports_its_content_size_keywords() {
        let document = Rc::new(RefCell::new(
            Document::parse(r#"<div style="display: none"><span id="a" style="height: max-content; width: fit-content; min-height: min-content"></span><span id="c" style="height: stretch; width: -webkit-fill-available"></span></div>"#).unwrap(),
        ));
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime.layout_inputs = Some(Rc::new(RefCell::new(LayoutInputs {
            stylesheet: Rc::new(Stylesheet::parse("").unwrap()),
            sheets: Vec::new(),
            sheets_version: document.borrow().sheets_version(),
            unparsed_sheets: None,
            notes: Vec::new(),
            fonts: Rc::new(crate::font::FontSet::default()),
            fonts_stamp: 0,
            extras: crate::css::StyleState::default(),
            motion: crate::motion::Motion::default(),
        })));
        let read = runtime
            .evaluate_script(
                r#"['a', 'c'].map((id) => { const s = getComputedStyle(document.getElementById(id)); return [s.height, s.width, s.minHeight].join(' '); }).join(',')"#,
            )
            .expect("script should succeed");
        assert_eq!(
            read,
            "max-content fit-content min-content,stretch stretch 0px"
        );
    }

    #[test]
    fn a_second_argument_without_a_colon_reads_the_element_itself() {
        let document = Rc::new(RefCell::new(
            Document::parse(r#"<div id="box" style="width: 200px">box</div>"#).unwrap(),
        ));
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime.layout_inputs = Some(Rc::new(RefCell::new(LayoutInputs {
            stylesheet: Rc::new(Stylesheet::parse("").unwrap()),
            sheets: Vec::new(),
            sheets_version: document.borrow().sheets_version(),
            unparsed_sheets: None,
            notes: Vec::new(),
            fonts: Rc::new(crate::font::FontSet::default()),
            fonts_stamp: 0,
            extras: crate::css::StyleState::default(),
            motion: crate::motion::Motion::default(),
        })));
        let read = runtime
            .evaluate_script(
                r#"const box = document.getElementById('box');
                [false, 0, 'foo', ' ::before', '', null, '::bogus', ':marker', '::before '].map((arg) => getComputedStyle(box, arg).width).join(',')
                + '|' + getComputedStyle(box, '::bogus').length + ',' + getComputedStyle(box, '::bogus')[0] + ',' + (getComputedStyle(box).length > 0)"#,
            )
            .expect("script should succeed");
        assert_eq!(
            read,
            "200px,200px,200px,200px,200px,200px,,,|0,undefined,true"
        );
    }

    #[test]
    fn known_pseudo_elements_read_as_styles_and_unknown_ones_as_empty() {
        let document = Rc::new(RefCell::new(
            Document::parse(
                r#"<div id="box" style="width: 200px; overflow: scroll; color: rgb(9, 9, 9)">box</div>"#,
            )
            .unwrap(),
        ));
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime.layout_inputs = Some(Rc::new(RefCell::new(LayoutInputs {
            stylesheet: Rc::new(
                Stylesheet::parse(r#"#box::-webkit-scrollbar{width:7px}#box::before{content:"x"}"#)
                    .unwrap(),
            ),
            sheets: Vec::new(),
            sheets_version: document.borrow().sheets_version(),
            unparsed_sheets: None,
            notes: Vec::new(),
            fonts: Rc::new(crate::font::FontSet::default()),
            fonts_stamp: 0,
            extras: crate::css::StyleState::default(),
            motion: crate::motion::Motion::default(),
        })));
        let read = runtime
            .evaluate_script(
                r#"const box = document.getElementById('box');
                ['before', ':before', '::first-line', ':first-letter', '::-webkit-scrollbar', '::file-selector-button', '::highlight(x)', '::highlight(x', '::cue', '::-webkit-input-placeholder', '::view-transition', '::view-transition-group(x)', '::-moz-selection', '::part(x)', ':::before']
                    .map((n) => { const s = getComputedStyle(box, n); return [s.display, s.width, s.color, s.content, s.length > 0].join('/'); }).join(' ')"#,
            )
            .expect("script should succeed");
        assert_eq!(
            read,
            [
                r#"inline/auto/rgb(9, 9, 9)/"x"/true"#,
                r#"inline/auto/rgb(9, 9, 9)/"x"/true"#,
                "inline/auto/rgb(9, 9, 9)/normal/true",
                "inline/auto/rgb(9, 9, 9)/normal/true",
                "inline/7px/rgb(9, 9, 9)/normal/true",
                "inline/auto/rgb(9, 9, 9)/normal/true",
                "inline/auto/rgb(9, 9, 9)/normal/true",
                "inline/auto/rgb(9, 9, 9)/normal/true",
                "block/193px/rgb(9, 9, 9)/normal/true",
                "block/193px/rgb(9, 9, 9)/normal/true",
                "block/auto/rgb(9, 9, 9)/normal/true",
                "block/auto/rgb(9, 9, 9)/normal/true",
                "////false",
                "////false",
                "////false",
            ]
            .join(" ")
        );
    }

    #[test]
    fn pseudo_elements_merge_their_own_custom_properties_over_what_they_inherit() {
        let document = Rc::new(RefCell::new(
            Document::parse(r#"<div id="box"><p id="a">a</p><p id="b">b</p></div>"#).unwrap(),
        ));
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime.layout_inputs = Some(Rc::new(RefCell::new(LayoutInputs {
            stylesheet: Rc::new(
                Stylesheet::parse(
                    "#box{--base:rgb(1, 1, 1);--tone:rgb(9, 9, 9)}\
                     p::before{content:'x';--own:rgb(2, 2, 2);color:var(--own)}\
                     p::after{content:'y';--own:rgb(3, 3, 3);color:var(--own);\
                     background-color:var(--base)}\
                     #b::before{--tone:rgb(4, 4, 4);border-top-color:var(--tone)}",
                )
                .unwrap(),
            ),
            sheets: Vec::new(),
            sheets_version: document.borrow().sheets_version(),
            unparsed_sheets: None,
            notes: Vec::new(),
            fonts: Rc::new(crate::font::FontSet::default()),
            fonts_stamp: 0,
            extras: crate::css::StyleState::default(),
            motion: crate::motion::Motion::default(),
        })));
        let read = runtime
            .evaluate_script(
                r#"const style = (id, pseudo, name) =>
                    getComputedStyle(document.getElementById(id), pseudo)[name];
                const seen = () => [style("a", "::before", "color"), style("a", "::after", "color"),
                    style("b", "::before", "color"), style("a", "::after", "backgroundColor"),
                    style("b", "::before", "borderTopColor")].join(" ");
                const first = seen();
                document.getElementById("box").style.setProperty("--base", "rgb(5, 5, 5)");
                [first, seen()].join(" | ")"#,
            )
            .expect("script should succeed");
        assert_eq!(
            read,
            "rgb(2, 2, 2) rgb(3, 3, 3) rgb(2, 2, 2) rgb(1, 1, 1) rgb(4, 4, 4) | \
             rgb(2, 2, 2) rgb(3, 3, 3) rgb(2, 2, 2) rgb(5, 5, 5) rgb(4, 4, 4)"
        );
    }

    #[test]
    fn kept_pseudo_element_values_follow_changes_in_the_same_task() {
        let document = Rc::new(RefCell::new(
            Document::parse(r#"<div id="box" style="color: rgb(1, 1, 1)">box</div>"#).unwrap(),
        ));
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime.layout_inputs = Some(Rc::new(RefCell::new(LayoutInputs {
            stylesheet: Rc::new(
                Stylesheet::parse(r#"#box::before{content:"a"}#box.on::before{content:"b"}"#)
                    .unwrap(),
            ),
            sheets: Vec::new(),
            sheets_version: document.borrow().sheets_version(),
            unparsed_sheets: None,
            notes: Vec::new(),
            fonts: Rc::new(crate::font::FontSet::default()),
            fonts_stamp: 0,
            extras: crate::css::StyleState::default(),
            motion: crate::motion::Motion::default(),
        })));
        let read = runtime
            .evaluate_script(
                r#"const box = document.getElementById('box');
                const before = getComputedStyle(box, '::before');
                const seen = [before.content, before.color];
                box.style.color = 'rgb(2, 2, 2)';
                seen.push(before.color);
                box.classList.add('on');
                seen.push(before.content, getComputedStyle(box, '::before').content, before.content);
                seen.join(',')"#,
            )
            .expect("script should succeed");
        assert_eq!(read, r#""a",rgb(1, 1, 1),rgb(2, 2, 2),"b","b","b""#);
    }

    #[test]
    fn a_computed_style_is_a_declaration_that_nothing_is_written_to() {
        let document = Rc::new(RefCell::new(Document::parse("<p id=p>x</p>").unwrap()));
        let mut runtime = ScriptRuntime::new(document);
        let read = runtime
            .evaluate_script(
                r#"const s = getComputedStyle(p);
                const fails = (f) => { try { return f() } catch (e) { return e.name + ': ' + e.message.split(' on ')[0] } };
                [String(s), Object.prototype.toString.call(s), s instanceof CSSStyleDeclaration,
                 Object.getPrototypeOf(s) === CSSStyleDeclaration.prototype, s.constructor === CSSStyleDeclaration,
                 typeof s.toString, s.parentRule, 'toString' in s, String(getComputedStyle(document.body)), s.valueOf() === s,
                 fails(() => { s.color = 'red' }), fails(() => { s.cssText = 'color: red' }),
                 fails(() => s.setProperty('--a', 'red')), fails(() => s.setProperty('color')),
                 fails(() => s.removeProperty('color')), (s.mark = 4, s.mark), s.nothing].join('|')"#,
            )
            .expect("script should succeed");
        assert_eq!(
            read,
            "[object CSSStyleDeclaration]|[object CSSStyleDeclaration]|true|true|true|function||true|[object CSSStyleDeclaration]|true|\
             NoModificationAllowedError: Failed to set a named property 'color'|\
             NoModificationAllowedError: Failed to set the 'cssText' property|\
             NoModificationAllowedError: Failed to execute 'setProperty'|TypeError: Failed to execute 'setProperty'|\
             NoModificationAllowedError: Failed to execute 'removeProperty'|4|"
        );
    }

    #[test]
    fn computed_declarations_are_filled_in_place_and_keep_expandos_apart() {
        let document = Rc::new(RefCell::new(
            Document::parse("<div id=\"a\"></div>").unwrap(),
        ));
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime.layout_inputs = Some(Rc::new(RefCell::new(LayoutInputs {
            stylesheet: Rc::new(Stylesheet::parse("").unwrap()),
            sheets: Vec::new(),
            sheets_version: document.borrow().sheets_version(),
            unparsed_sheets: None,
            notes: Vec::new(),
            fonts: Rc::new(crate::font::FontSet::default()),
            fonts_stamp: 0,
            extras: crate::css::StyleState::default(),
            motion: crate::motion::Motion::default(),
        })));
        let charged = crate::script::heap::allocs_since_gc(runtime.heap_id);
        let listed = runtime
            .evaluate_script(
                r#"const el = document.getElementById('a');
                let total = 0;
                Array.from({ length: 200 }).forEach((_, i) => {
                    el.style.width = (100 + i) + 'px';
                    total += getComputedStyle(el).length + getComputedStyle(el, '::after').length;
                });
                const cs = getComputedStyle(el);
                const before = cs.length;
                el.style.setProperty('--fresh', '1');
                cs.mark = 1;
                [cs.length - before, cs[cs.length - 1], getComputedStyle(el).mark, total > 0].join()"#,
            )
            .expect("script should succeed");
        assert_eq!(listed, "1,--fresh,,true");
        // four hundred reads that each built a whole declaration charged over a hundred
        // thousand allocations
        let grown = crate::script::heap::allocs_since_gc(runtime.heap_id).saturating_sub(charged);
        assert!(grown < 40_000, "{grown}");
    }

    #[test]
    fn computed_alignment_keeps_its_names_and_overflow_modifiers() {
        let document=Rc::new(RefCell::new(Document::parse(r#"<div id="a" style="place-content: safe flow-start;place-self:end safe flex-end;place-items:flex-end start"></div>"#).unwrap()));
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime.layout_inputs = Some(Rc::new(RefCell::new(LayoutInputs {
            stylesheet: Rc::new(Stylesheet::parse("").unwrap()),
            sheets: Vec::new(),
            sheets_version: document.borrow().sheets_version(),
            unparsed_sheets: None,
            notes: Vec::new(),
            fonts: Rc::new(crate::font::FontSet::default()),
            fonts_stamp: 0,
            extras: crate::css::StyleState::default(),
            motion: crate::motion::Motion::default(),
        })));
        let result=runtime.evaluate_script(r#"
            const el=document.getElementById('a'), cs=getComputedStyle(el);
            const before=[cs.placeContent,cs.placeSelf,cs.placeItems];
            void cs.length;
            before.concat(cs.alignContent,cs.justifyContent,cs.alignSelf,cs.justifySelf,cs.alignItems,cs.justifyItems).join('|')
        "#).unwrap();
        assert_eq!(
            result,
            "safe flow-start|end safe flex-end|flex-end start|safe flow-start|safe flow-start|end|safe flex-end|flex-end|start"
        );
    }

    #[test]
    fn margins_and_insets_read_back_as_layout_used_them() {
        let row = "position: relative; width: 600px; height: 100px";
        let abs = "position: absolute; width: 20px; height: 20px";
        let document = Rc::new(RefCell::new(
            Document::parse_markup(&format!(
                "<div style=\"{row}\"><p id=\"a\" style=\"width: 200px; margin: 0 auto\"></p></div>\
                 <div style=\"{row}; display: flex\"><p id=\"b\" style=\"width: 100px; height: 20px; margin: auto\"></p></div>\
                 <div style=\"{row}; display: grid\"><p id=\"c\" style=\"width: 100px; height: 20px; margin: auto\"></p></div>\
                 <div style=\"{row}; padding: 10px 20px; border: 3px solid\"><p id=\"d\" style=\"{abs}; margin: 0; bottom: 5%; left: 5px\"></p></div>\
                 <div style=\"{row}\"><p id=\"e\" style=\"position: relative; margin: 0; top: 10%; left: 5%; transform: translateY(50%); height: 10px\"></p></div>\
                 <div style=\"{row}\"><p id=\"f\" style=\"margin: 0; top: 10%; left: 3px\"></p></div>\
                 <div style=\"display: none\"><p id=\"g\" style=\"margin: auto; position: relative; top: 5%\"></p></div>",
            ))
            .unwrap(),
        ));
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime.layout_inputs = Some(Rc::new(RefCell::new(LayoutInputs {
            stylesheet: Rc::new(Stylesheet::parse("").unwrap()),
            sheets: Vec::new(),
            sheets_version: document.borrow().sheets_version(),
            unparsed_sheets: None,
            notes: Vec::new(),
            fonts: Rc::new(crate::font::FontSet::default()),
            fonts_stamp: 0,
            extras: crate::css::StyleState::default(),
            motion: crate::motion::Motion::default(),
        })));
        let read = runtime
            .evaluate_script(
                r#"[...'abcdefg'].map(id => {
                    const el = document.getElementById(id);
                    const all = ['margin-top', 'margin-left', 'top', 'right', 'bottom', 'left'];
                    const whole = getComputedStyle(el);
                    return all.map(name => {
                        const one = getComputedStyle(el).getPropertyValue(name);
                        return whole[name] === one ? one : whole[name] + '!=' + one;
                    }).join(' ');
                }).join(' | ')"#,
            )
            .expect("script should succeed");
        assert_eq!(
            read,
            "0px 200px auto auto auto auto | 40px 250px auto auto auto auto | \
             0px 0px auto auto auto auto | 0px 0px 94px 615px 6px 5px | \
             0px 0px 10px -30px -10px 30px | 0px 0px 10% auto auto 3px | \
             auto auto 5% auto auto auto"
        );
    }

    #[test]
    fn boxless_and_detached_elements_read_computed_values_or_nothing() {
        let document = Rc::new(RefCell::new(
            Document::parse(
                "<div id=\"c\" style=\"display: contents; width: 100px; height: 20px\"></div>\
                 <div id=\"d\" style=\"display: none; width: calc(50% - 10px)\"></div>",
            )
            .unwrap(),
        ));
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime.layout_inputs = Some(Rc::new(RefCell::new(LayoutInputs {
            stylesheet: Rc::new(Stylesheet::parse("").unwrap()),
            sheets: Vec::new(),
            sheets_version: document.borrow().sheets_version(),
            unparsed_sheets: None,
            notes: Vec::new(),
            fonts: Rc::new(crate::font::FontSet::default()),
            fonts_stamp: 0,
            extras: crate::css::StyleState::default(),
            motion: crate::motion::Motion::default(),
        })));
        let read = runtime
            .evaluate_script(
                r#"const c = getComputedStyle(document.getElementById('c'));
                const d = getComputedStyle(document.getElementById('d'));
                const loose = document.createElement('div');
                loose.style.color = 'red';
                loose.style.setProperty('--x', '2');
                const cs = getComputedStyle(loose);
                const out = [c.width, c.height, d.width, cs.length, JSON.stringify(cs.color),
                    JSON.stringify(cs.getPropertyValue('--x')), 'color' in cs, String(cs['--x'])];
                document.body.appendChild(loose);
                out.push(cs.length > 0, cs.color);
                out.join('|')"#,
            )
            .expect("script should succeed");
        assert_eq!(
            read,
            "100px|20px|calc(50% - 10px)|0|\"\"|\"\"|true|undefined|true|rgb(255, 0, 0)"
        );
    }

    #[test]
    fn computed_styles_follow_the_boxes_through_shadow_trees_and_display_contents() {
        let document = Rc::new(RefCell::new(
            Document::parse("<div style='display: flex'><div style='display: contents'><b id='item' style='display: inline-flex'></b></div></div><p id='host' style='color: red'><u id='slotted'></u></p>").unwrap(),
        ));
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime.layout_inputs = Some(Rc::new(RefCell::new(LayoutInputs {
            stylesheet: Rc::new(Stylesheet::parse("").unwrap()),
            sheets: Vec::new(),
            sheets_version: document.borrow().sheets_version(),
            unparsed_sheets: None,
            notes: Vec::new(),
            fonts: Rc::new(crate::font::FontSet::default()),
            fonts_stamp: 0,
            extras: crate::css::StyleState::default(),
            motion: crate::motion::Motion::default(),
        })));
        let read = runtime
            .evaluate_script(
                r#"const id = (name) => document.getElementById(name);
                const root = id('host').attachShadow({ mode: 'open' });
                root.innerHTML = '<span></span><div style="font-weight: 700"><slot></slot></div>';
                const inner = getComputedStyle(root.firstChild);
                [getComputedStyle(id('item')).display, inner.color, inner.getPropertyValue('color'),
                    getComputedStyle(id('slotted')).fontWeight].join('|')"#,
            )
            .expect("script should succeed");
        assert_eq!(read, "flex|rgb(255, 0, 0)|rgb(255, 0, 0)|700");
    }

    #[test]
    fn large_live_style_caches_do_not_sweep_on_every_lookup() {
        let document = Rc::new(RefCell::new(Document::parse("<body>").unwrap()));
        let mut runtime = ScriptRuntime::new(document);
        let result = runtime
            .evaluate_script(
                r#"const rows = [];
             function addRow() {
                 const row = document.body.appendChild(document.createElement('span'));
                 rows.push(row);
                 return getComputedStyle(row);
             }
             const first = addRow();
             while (rows.length < 1024) addRow();
             rows[0].remove();
             addRow();
             rows[1].remove();
             addRow();
             first.display"#,
            )
            .unwrap();
        assert_eq!(result, "");
        assert_eq!(runtime.computed_style_handlers.len(), 1025);
    }

    #[test]
    fn computed_style_handlers_let_go_of_removed_elements() {
        let document = Rc::new(RefCell::new(
            Document::parse("<div id=\"a\"></div>").unwrap(),
        ));
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime.layout_inputs = Some(Rc::new(RefCell::new(LayoutInputs {
            stylesheet: Rc::new(Stylesheet::parse("").unwrap()),
            sheets: Vec::new(),
            sheets_version: document.borrow().sheets_version(),
            unparsed_sheets: None,
            notes: Vec::new(),
            fonts: Rc::new(crate::font::FontSet::default()),
            fonts_stamp: 0,
            extras: crate::css::StyleState::default(),
            motion: crate::motion::Motion::default(),
        })));
        runtime
            .evaluate_script(
                r#"for (let i = 0; i < 3000; i++) {
                    const probe = document.body.appendChild(document.createElement('span'));
                    getComputedStyle(probe).display;
                    probe.remove();
                }
                getComputedStyle(document.getElementById('a')).display"#,
            )
            .expect("script should succeed");
        assert!(runtime.computed_style_handlers.len() <= 1024);
    }

    #[test]
    fn text_wrap_and_space_collapse_read_from_the_style() {
        let document = Rc::new(RefCell::new(
            Document::parse(
                r#"<div id="a">x</div><div id="b" style="text-wrap: balance">x</div><div id="c" style="white-space: nowrap">x</div><div id="d" style="white-space: pre-wrap">x</div>"#,
            )
            .unwrap(),
        ));
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime.layout_inputs = Some(Rc::new(RefCell::new(LayoutInputs {
            stylesheet: Rc::new(Stylesheet::parse("").unwrap()),
            sheets: Vec::new(),
            sheets_version: document.borrow().sheets_version(),
            unparsed_sheets: None,
            notes: Vec::new(),
            fonts: Rc::new(crate::font::FontSet::default()),
            fonts_stamp: 0,
            extras: crate::css::StyleState::default(),
            motion: crate::motion::Motion::default(),
        })));
        let read = runtime
            .evaluate_script(
                r#"['a', 'b', 'c', 'd'].map((id) => {
                    const s = getComputedStyle(document.getElementById(id));
                    return [s.textWrap, s.textWrapMode, s.textWrapStyle, s.whiteSpaceCollapse, s.getPropertyValue('text-wrap')].join('/');
                }).join(' ')"#,
            )
            .expect("script should succeed");
        assert_eq!(
            read,
            "wrap/wrap/auto/collapse/wrap balance/wrap/balance/collapse/balance nowrap/nowrap/auto/collapse/nowrap wrap/wrap/auto/preserve/wrap"
        );
    }

    #[test]
    fn computed_edges_resolve_viewport_units_against_the_viewport() {
        let document = Rc::new(RefCell::new(
            Document::parse(
                r#"<div id="box" style="padding-left: calc(1em + 1.5vw); margin-top: 2vh">box</div>"#,
            )
            .unwrap(),
        ));
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime.set_viewport_metrics(crate::script::ViewportMetrics {
            width: 1280.0,
            height: 500.0,
            ..crate::script::ViewportMetrics::default()
        });
        runtime.layout_inputs = Some(Rc::new(RefCell::new(LayoutInputs {
            stylesheet: Rc::new(Stylesheet::parse("").unwrap()),
            sheets: Vec::new(),
            sheets_version: document.borrow().sheets_version(),
            unparsed_sheets: None,
            notes: Vec::new(),
            fonts: Rc::new(crate::font::FontSet::default()),
            fonts_stamp: 0,
            extras: crate::css::StyleState::default(),
            motion: crate::motion::Motion::default(),
        })));
        let read = runtime
            .evaluate_script(
                r#"const style = getComputedStyle(document.getElementById('box'));
                const box = document.getElementById('box');
                [style.paddingLeft, style.marginTop, box.computedStyleMap().get('padding-left').toString()].join(',')"#,
            )
            .expect("script should succeed");
        assert_eq!(read, "35.2px,10px,35.2px");
    }

    // the answers are chromium's
    #[test]
    fn math_is_written_simplified_and_computes_to_plain_values() {
        let document = Rc::new(RefCell::new(
            Document::parse_markup("<div id=\"box\"></div><p id=\"sheet\"></p>").unwrap(),
        ));
        let face = crate::font::FontFace::parse(
            include_bytes!("../../tests/fixtures/fonts/ceri-test.ttf").to_vec(),
        )
        .unwrap();
        let sheet = "#sheet { font-size: 20px; transition-delay: .25s,500ms; \
            grid-template-columns: repeat(2,1fr); background-size: 1.5em,10% 2em; \
            font-variation-settings: 'wght' 1 }";
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime.layout_inputs = Some(Rc::new(RefCell::new(LayoutInputs {
            stylesheet: Rc::new(Stylesheet::parse(sheet).unwrap()),
            sheets: Vec::new(),
            sheets_version: document.borrow().sheets_version(),
            unparsed_sheets: None,
            notes: Vec::new(),
            fonts: Rc::new(crate::font::FontSet::new(Rc::new(face), None)),
            fonts_stamp: 0,
            extras: crate::css::StyleState::default(),
            motion: crate::motion::Motion::default(),
        })));
        for (property, value, written, computed) in [
            (
                "transition-duration",
                "calc(0.3s * 2), max(1s, 200ms)",
                "calc(0.6s), calc(1s)",
                "0.6s, 1s",
            ),
            ("animation-iteration-count", "calc(-1)", "calc(-1)", "0"),
            ("order", "calc(2.5)", "calc(2.5)", "3"),
            ("order", "calc(-1.5)", "calc(-1.5)", "-1"),
            ("z-index", "calc(infinity)", "calc(infinity)", "2147483647"),
            (
                "flex",
                "calc(1 + 1) calc(-1)",
                "calc(2) calc(-1) 0%",
                "2 0 0%",
            ),
            ("line-height", "calc(-1)", "calc(-1)", "0px"),
            ("opacity", "calc(1 / 3)", "calc(0.333333)", "0.333333"),
            ("fill-opacity", "calc(1 + 1)", "calc(2)", "1"),
            (
                "scale",
                "calc(1 + .5) calc(50% * 1)",
                "calc(1.5) calc(50%)",
                "1.5 0.5",
            ),
            (
                "rotate",
                "atan2(1em, 20px)",
                "calc(atan2(1em, 20px))",
                "45deg",
            ),
            (
                "translate",
                "calc(1em + 10% - 2px)",
                "calc(10% + 1em - 2px)",
                "calc(10% + 18px)",
            ),
            ("aspect-ratio", "calc(3 / 2)", "calc(1.5) / 1", "1.5 / 1"),
            (
                "grid-row",
                "calc(1 + 1) / span calc(1 - 4)",
                "calc(2) / span calc(-3)",
                "2 / span 1",
            ),
            (
                "grid-template-columns",
                "repeat(calc(1 + 1), minmax(calc(1em * 2), 1fr))",
                "repeat(calc(2), minmax(calc(2em), 1fr))",
                "repeat(2, minmax(40px, 1fr))",
            ),
            (
                "filter",
                "brightness(calc(1 + .5)) opacity(calc(2)) blur(max(1px, 1em))",
                "brightness(calc(1.5)) opacity(calc(2)) blur(max(1px, 1em))",
                "brightness(1.5) opacity(1) blur(20px)",
            ),
            (
                "border-radius",
                "calc(10px / 3) calc((100% - 2em) / 2)",
                "calc(3.33333px) calc(50% - 1em)",
                "3.33333px calc(50% - 20px)",
            ),
            (
                "background-position",
                "calc(1em + 5px) calc(10% * 2), calc(100% - 1em) calc(10px * 2)",
                "calc(1em + 5px) calc(20%), calc(100% - 1em) calc(20px)",
                "25px 20%, calc(100% - 20px) 20px",
            ),
            (
                "background-image",
                "linear-gradient(calc(1turn / 4), red calc(10% + 5%), blue calc(1em * 2))",
                "linear-gradient(calc(90deg), red calc(15%), blue calc(2em))",
                "linear-gradient(90deg, rgb(255, 0, 0) 15%, rgb(0, 0, 255) 40px)",
            ),
            (
                "text-shadow",
                "calc(1px + 1px) calc(1em * 2) red",
                "red calc(2px) calc(2em)",
                "rgb(255, 0, 0) 2px 40px 0px",
            ),
            (
                "counter-increment",
                "a calc(1 + 1) b calc(-3)",
                "a calc(2) b calc(-3)",
                "a 2 b -3",
            ),
            (
                "transition-timing-function",
                "cubic-bezier(calc(.1 * 2), calc(1 + 1), .5, 0)",
                "cubic-bezier(0.2, 2, 0.5, 0)",
                "cubic-bezier(0.2, 2, 0.5, 0)",
            ),
            (
                "transition-timing-function",
                "steps(calc(1 + 2), start)",
                "steps(calc(3), start)",
                "steps(3, start)",
            ),
            (
                "color",
                "rgb(calc(10 * 40) 0 0 / calc(1 / 2))",
                "rgba(255, 0, 0, 0.5)",
                "rgba(255, 0, 0, 0.5)",
            ),
            (
                "font-variation-settings",
                "\"wght\" calc(100 * 7)",
                "\"wght\" calc(700)",
                "\"wght\" 700",
            ),
            (
                "letter-spacing",
                "min(10%, 1em)",
                "min(10%, 1em)",
                "min(10%, 20px)",
            ),
            ("stroke-miterlimit", "calc(2 * 3)", "calc(6)", "6"),
            ("column-count", "calc(1 / 3)", "calc(0.333333)", "1"),
            ("orphans", "max(2, 3)", "calc(3)", "3"),
            ("min-width", "max(1em, 30px)", "max(1em, 30px)", "30px"),
            (
                "font",
                "calc(100 * 7) calc(1px * (100vw / 80px)) / calc(1 + 1) serif",
                "calc(700) calc(1px * (100vw / 80px)) / calc(2) serif",
                "700 10px / 20px serif",
            ),
            (
                "border-width",
                "calc(-1px) calc(1em / 4)",
                "calc(-1px) calc(0.25em)",
                "0px 5px",
            ),
            (
                "clip-path",
                "inset(calc(1px * 2) calc(10% + 3px) round calc(3px * 2))",
                "inset(calc(2px) calc(10% + 3px) round calc(6px))",
                "inset(2px calc(10% + 3px) round 6px)",
            ),
            (
                "border-radius",
                "calc(1px * (100vw / 80px)) / 5px",
                "calc(1px * (100vw / 80px)) / 5px",
                "10px / 5px",
            ),
            (
                "gap",
                "calc(10px - 1em) calc(10% + 0px)",
                "calc(-1em + 10px) calc(10% + 0px)",
                "0px 10%",
            ),
            ("scale", "calc(100% / 400px)", "calc(100% / 400px)", "0.25"),
            (
                "text-indent",
                "-webkit-calc(10% - 1em)",
                "calc(10% - 1em)",
                "calc(10% - 20px)",
            ),
            ("background-size", "1.5em", "1.5em auto", "30px auto"),
            (
                "max-width",
                "min(100%, calc(100vw - 80px))",
                "min(100%, -80px + 100vw)",
                "min(100%, 720px)",
            ),
            // these are measured in the font of the page
            ("max-width", "10cap", "10cap", "160px"),
            ("min-height", "calc(2lh + 1px)", "calc(2lh + 1px)", "41px"),
        ] {
            let read = runtime
                .evaluate_script(&format!(
                    "{{ const box = document.getElementById('box'), style = getComputedStyle(box);
                    box.style.cssText = 'font-size: 20px; border: 3px solid';
                    box.style.setProperty('{property}', `{value}`);
                    [box.style.getPropertyValue('{property}'), style.getPropertyValue('{property}')].join(' | ') }}"
                ))
                .expect("script should succeed");
            assert_eq!(
                read,
                format!("{written} | {computed}"),
                "{property}: {value}"
            );
        }
        for (property, computed) in [
            ("transition-delay", "0.25s, 0.5s"),
            ("grid-template-columns", "repeat(2, 1fr)"),
            ("background-size", "30px auto, 10% 40px"),
            ("font-variation-settings", "\"wght\" 1"),
        ] {
            let read = runtime
                .evaluate_script(&format!(
                    "getComputedStyle(document.getElementById('sheet')).getPropertyValue('{property}')"
                ))
                .expect("script should succeed");
            assert_eq!(read, computed, "{property}");
        }
    }

    #[test]
    fn performance_timing_and_navigation_are_populated() {
        let document = Rc::new(RefCell::new(
            crate::dom::Document::parse(r#"<p id="out"></p>"#).expect("document should parse"),
        ));
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime
            .execute(
                r#"
                const t = performance.timing;
                const n = performance.navigation;
                document.getElementById("out").textContent = [
                    t instanceof PerformanceTiming,
                    typeof t.navigationStart,
                    t.responseStart >= t.navigationStart,
                    t.loadEventEnd >= t.domInteractive,
                    n instanceof PerformanceNavigation,
                    n.type,
                    n.redirectCount,
                ].join("|");
                "#,
            )
            .expect("performance timing script should run");
        let out = document.borrow().find_element_by_id("out").unwrap();
        assert_eq!(
            document.borrow().element_text_content(out).as_deref(),
            Some("true|number|true|true|true|0|0")
        );
    }
}
