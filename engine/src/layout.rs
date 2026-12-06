use crate::bidi::{
    BidiClass, bidi_class, first_strong_direction, mirrored, resolve_levels, resolve_levels_chars,
    visual_order,
};
use crate::border::{BorderSide, BorderStyle, CornerLengths};
use crate::css::{
    AlignContent, AlignItems, Color, Display, Edges, FontWeight, InheritedText, JustifyContent,
    Length, LengthTerms, Overflow, Position, PseudoElement, SharedText, Style, StyleContext,
    StyleState, Stylesheet, TextAlign, UnicodeBidi, inherited_text,
};
use crate::css::{
    BreakEdge, BreakInside, BulletKind, Clear, ColumnFill, ContentResult, ContentSize,
    ContentVisibility, Cursor, Float, MarkerRender, OverflowWrap, ScrollbarWidth, SpaceCollapse,
    VerticalAlign, Visibility,
};
use crate::dom::{Document, Element, Namespace, NodeId, NodeKind};
use crate::font::{FontStack, FontStyle};
use crate::grid::{Breadth, GridLine, GridPlacement, TrackList, TrackSize, Tracks};
use crate::hashing::HashMap;
use crate::image::Image;
use crate::linebreak::{WordBreak, break_opportunities};
use crate::media::ContainerSize;
use crate::range::RangeBounds;
use std::rc::Rc;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Size {
    pub width: f32,
    pub height: f32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl Rect {
    pub fn bottom(self) -> f32 {
        self.y + self.height
    }

    pub fn right(self) -> f32 {
        self.x + self.width
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TextRun {
    pub text: String,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub font_size: f32,
    pub letter_spacing: f32,
    pub font_stack: FontStack,
    pub color: Color,
    pub font: FontStyle,
    // drawn right to left, with its glyphs shaped in logical order
    pub rtl: bool,
    pub writing_mode: crate::css::WritingMode,
    pub text_orientation: crate::css::TextOrientation,
    pub(crate) decoration: crate::css::TextDecoration,
    // DOM text node that produced this run, so prose can be selected by pointer;
    // node_offset is where the word starts, past any leading space in text
    pub node: Option<NodeId>,
    pub node_offset: usize,
    // UTF-16 length of the source word, which text-transform may change in text
    pub source_len: usize,
}

impl TextRun {
    fn prefix_units(&self) -> usize {
        usize::from(self.text.starts_with(' '))
    }

    // the node offset that a UTF-16 index inside this run's text stands for
    pub(crate) fn node_offset_at(&self, index: usize) -> usize {
        self.node_offset
            + index
                .saturating_sub(self.prefix_units())
                .min(self.source_len)
    }

    // the run text indices covered by a node-local selection span; the leading
    // space joins the selection when the span starts before the word
    pub(crate) fn selected_units(
        &self,
        start: usize,
        end: usize,
        continued: bool,
    ) -> Option<(usize, usize)> {
        let prefix = self.prefix_units();
        let length = self.text.encode_utf16().count();
        // the end of the source word maps to the end of the drawn text, which
        // text-transform may have lengthened
        let index = |offset: usize| {
            if offset < self.node_offset {
                0
            } else if offset - self.node_offset >= self.source_len {
                length
            } else {
                (prefix + offset - self.node_offset).min(length)
            }
        };
        let from = if continued { 0 } else { index(start) };
        let to = index(end);
        (from < to).then_some((from, to))
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ResolvedShadow {
    pub offset_x: f32,
    pub offset_y: f32,
    pub blur: f32,
    pub spread: f32,
    pub color: Color,
    pub inset: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LayoutBox {
    // the element that produced the box; generated boxes report their owner
    pub node: NodeId,
    pub tag: String,
    pub rect: Rect,
    pub background: Color,
    // first layer on top
    pub(crate) backgrounds: Vec<crate::css::BackgroundLayer>,
    // the mask-image layers, whose alpha scales everything the box and its subtree paint
    pub(crate) masks: Vec<crate::css::BackgroundLayer>,
    // the backgrounds show only through the glyphs of the box and its subtree
    pub(crate) background_clip_text: bool,
    pub(crate) object_fit: crate::css::ObjectFit,
    pub(crate) object_position: Option<Box<(crate::css::Length, crate::css::Length)>>,
    // in the top layer, as a modal dialog and its backdrop are
    pub(crate) top_layer: bool,
    // the CSS transform about its origin, in coordinates relative to the border box corner
    pub(crate) transform: Option<Box<crate::transform::Matrix>>,
    pub(crate) backface_hidden: bool,
    pub(crate) preserve_3d: bool,
    // relative to the border box corner
    pub(crate) clip_path: Option<Box<crate::clip_path::ClipRegion>>,
    pub(crate) radii: CornerRadii,
    pub opacity: f32,
    pub(crate) mix_blend_mode: crate::css::BlendMode,
    // first on top, as declared
    pub shadows: Vec<ResolvedShadow>,
    pub(crate) filters: crate::filter::Filters,
    pub(crate) border: BoxBorder,
    pub(crate) outline: Option<BoxOutline>,
    pub text: Vec<TextRun>,
    pub(crate) control_value: Option<String>,
    pub(crate) control_selection: Option<Box<(usize, usize, bool)>>,
    pub(crate) control_focused: bool,
    pub(crate) control_text_origin: Option<(f32, f32)>,
    pub children: Vec<Rc<LayoutBox>>,
    pub(crate) position: Position,
    pub(crate) visual_offset: (f32, f32),
    pub(crate) z_index: i32,
    pub(crate) creates_stacking_context: bool,
    // a sticky box's insets, boxed as the rest have none
    pub(crate) sticky_inset: Option<Box<Edges>>,
    pub(crate) font_size: f32,
    pub(crate) overflow: Overflow,
    // the x and y axes, after a scrolling axis has settled the other
    pub(crate) overflow_axes: [Overflow; 2],
    pub(crate) visible: bool,
    // pointer-events and user-select, both inherited, so a descendant can opt back in
    pub(crate) pointer_events: bool,
    pub(crate) selectable: bool,
    pub(crate) cursor: Cursor,
    // floats paint after their in-flow siblings
    pub(crate) floated: bool,
    // one line's part of an inline element, painted under the text of the block it is in
    pub(crate) inline: bool,
    pub(crate) control: Option<ControlPaint>,
    // the ::selection background behind this box's selected text
    pub(crate) selection: Option<Color>,
    // the ::selection text color, when it differs from the box's own
    pub(crate) selection_color: Option<Color>,
    pub(crate) scroll_content: Size,
    pub(crate) scroll_offset: (f32, f32),
    // the shapes an outer svg element draws in its content box
    pub(crate) svg: Option<Rc<crate::svg::Scene>>,
    pub(crate) scrollbar: Scrollbar,
    // scrollbar-gutter: stable, which keeps the room of a vertical bar that is not showing
    pub(crate) stable_gutter: bool,
    // mutually exclusive flow metadata: flex row baseline or block margin collapse state
    pub(crate) flow_meta: BoxFlowMeta,
    pub(crate) margin: ResolvedEdges,
    // deferred translation accumulated for descendants during layout and flushed once at the end
    pub(crate) child_shift: (f32, f32),
    pub(crate) has_child_shift: bool,
    pub(crate) has_sticky: bool,
    pub(crate) has_stacking_descendant: bool,
    pub(crate) has_backdrop_filter: bool,
    pub(crate) has_blend_descendant: bool,
    pub(crate) has_blend_subtree: bool,
    pub(crate) has_auto_visibility: bool,
    pub(crate) has_anchor_data: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) enum BoxFlowMeta {
    #[default]
    None,
    RowBaseline(f32),
    BottomMarginNeg(f32),
    SelfCollapsing(f32),
}

#[derive(Clone, Debug, PartialEq)]
pub struct LayoutDocument {
    pub viewport: Size,
    pub root: LayoutBox,
    pub(crate) images: Vec<ImageLayer>,
    // prose ranges to highlight, keyed by the DOM text node that owns the run
    pub(crate) prose_selections: Vec<ProseSpan>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ImageLayer {
    pub(crate) node: NodeId,
    pub(crate) image: std::sync::Arc<Image>,
    // the CSS background url this decodes, rather than the element's own content
    pub(crate) background: Option<crate::image::ImageSource>,
}

// corner radii as horizontal and vertical extents, from the top-left corner clockwise
pub(crate) type CornerRadii = [(f32, f32); 4];

pub(crate) const SQUARE_CORNERS: CornerRadii = [(0.0, 0.0); 4];

// the parts of a form control paint draws over its box
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum ControlPaint {
    Checkbox {
        checked: bool,
        indeterminate: bool,
        accent: Color,
    },
    Radio {
        checked: bool,
        accent: Color,
    },
    // the arrow at the end of a closed select
    Select {
        color: Color,
    },
    Range {
        fraction: f32,
        accent: Color,
        disabled: bool,
        // the page draws the track and thumb as boxes, under appearance: none
        styled: bool,
        // where the thumb's left edge starts from the box's left edge, and how far it travels
        travel: (f32, f32),
        thumb: f32,
    },
    // none is indeterminate
    Progress {
        fraction: Option<f32>,
        accent: Color,
    },
    Meter {
        fraction: f32,
        color: Color,
    },
    FileButton {
        width: f32,
    },
}

// a border as painted: widths, and each side's style and color from the top clockwise
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct BoxBorder {
    pub(crate) widths: ResolvedEdges,
    pub(crate) styles: [BorderStyle; 4],
    pub(crate) colors: [Color; 4],
}

impl BoxBorder {
    pub(crate) const NONE: Self = Self {
        widths: ResolvedEdges {
            top: 0.0,
            right: 0.0,
            bottom: 0.0,
            left: 0.0,
        },
        styles: [BorderStyle::None; 4],
        colors: [Color::transparent(); 4],
    };

    pub(crate) fn of(style: &Style) -> Self {
        Self {
            widths: used_border(style),
            styles: style.border.map(|side| side.style),
            colors: style.border.map(|side| side.color.unwrap_or(style.color)),
        }
    }

    pub(crate) fn is_none(&self) -> bool {
        self.widths.top <= 0.0
            && self.widths.right <= 0.0
            && self.widths.bottom <= 0.0
            && self.widths.left <= 0.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct BoxOutline {
    pub(crate) width: f32,
    pub(crate) style: BorderStyle,
    pub(crate) color: Color,
    pub(crate) offset: f32,
}

fn box_outline(style: &Style) -> Option<BoxOutline> {
    let side = style.outline.side;
    (side.used_width() > 0.0).then(|| BoxOutline {
        width: side.used_width(),
        style: side.style,
        color: side.color.unwrap_or(style.color),
        offset: style.outline.offset,
    })
}

pub(crate) fn used_border(style: &Style) -> ResolvedEdges {
    let [top, right, bottom, left] = style.border.map(|side| side.used_width());
    ResolvedEdges {
        top,
        right,
        bottom,
        left,
    }
}

// percentages resolve against the border box, and radii that would overlap shrink together
pub(crate) fn resolve_corner_radii(
    radii: CornerLengths,
    width: f32,
    height: f32,
    font_size: f32,
) -> CornerRadii {
    if radii == crate::border::SQUARE_CORNERS {
        return [(0.0, 0.0); 4];
    }
    let mut resolved = radii.map(|(horizontal, vertical)| {
        (
            horizontal.resolve(width, font_size).unwrap_or(0.0).max(0.0),
            vertical.resolve(height, font_size).unwrap_or(0.0).max(0.0),
        )
    });
    let [top_left, top_right, bottom_right, bottom_left] = resolved;
    let scale = [
        (width, top_left.0 + top_right.0),
        (width, bottom_left.0 + bottom_right.0),
        (height, top_left.1 + bottom_left.1),
        (height, top_right.1 + bottom_right.1),
    ]
    .into_iter()
    .filter(|(_, sum)| *sum > 0.0)
    .map(|(side, sum)| side.max(0.0) / sum)
    .fold(1.0_f32, f32::min);
    if scale < 1.0 {
        for corner in &mut resolved {
            *corner = (corner.0 * scale, corner.1 * scale);
        }
    }
    resolved
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct ResolvedEdges {
    pub(crate) top: f32,
    pub(crate) right: f32,
    pub(crate) bottom: f32,
    pub(crate) left: f32,
}

#[derive(Clone, Copy)]
enum LineStrut {
    Pending(f32, FontStack, f32),
    Resolved(f32, f32),
}

struct InlineLine {
    y: f32,
    used: f32,
    height: f32,
    // how far floats reach into this line from the left and right of the content box
    left: f32,
    right: f32,
    // the block's line height, the band a fresh line checks floats against
    band: f32,
    // the block's own font above and below the baseline, resolved lazily on first flushed line
    strut: LineStrut,
    floats: Option<Rc<FloatArea>>,
    // inline elements seen in this block, and those still open at the start of the line
    decorations: Vec<InlineDecoration>,
    open_inlines: Vec<usize>,
    // whether the text appended so far ended on whitespace, which decides word joining
    trailing_space: bool,
    trailing_space_level: u8,
    // the paragraph runs right to left
    rtl: bool,
    // pre-resolved paragraph bidi levels across text/inline boundaries when bidi is active
    bidi: Option<ParagraphBidi>,
    // text-overflow: ellipsis on a block that clips its overflow
    ellipsis: bool,
    fragments: Vec<InlineFragment>,
    // inline-block and replaced boxes already placed by a flushed line
    placed: Vec<LayoutBox>,
}

struct ParagraphBidi {
    paragraphs: Vec<u8>,
    paragraph_cursor: usize,
    text_levels: Vec<Vec<u8>>,
    text_cursor: usize,
    atomic_levels: Vec<u8>,
    atomic_cursor: usize,
    edge_levels: Vec<u8>,
    edge_cursor: usize,
}

impl ParagraphBidi {
    fn current_base(&self) -> u8 {
        self.paragraphs
            .get(self.paragraph_cursor)
            .copied()
            .or_else(|| self.paragraphs.last().copied())
            .unwrap_or(0)
    }

    fn advance_paragraph(&mut self) -> u8 {
        if self.paragraph_cursor + 1 < self.paragraphs.len() {
            self.paragraph_cursor += 1;
        }
        self.current_base()
    }

    fn take_text_levels(&mut self) -> Option<Vec<u8>> {
        let slot = self.text_levels.get_mut(self.text_cursor)?;
        self.text_cursor += 1;
        Some(std::mem::take(slot))
    }

    fn take_atomic_level(&mut self) -> Option<u8> {
        let level = self.atomic_levels.get(self.atomic_cursor).copied()?;
        self.atomic_cursor += 1;
        Some(level)
    }

    fn take_edge_level(&mut self) -> Option<u8> {
        let level = self.edge_levels.get(self.edge_cursor).copied()?;
        self.edge_cursor += 1;
        Some(level)
    }
}

// an inline element, whose boxes come from the lines it lands on
struct InlineDecoration {
    node: NodeId,
    tag: String,
    style: Rc<Style>,
    font_size: f32,
    // how far its baseline sits above the line's
    raise: f32,
    padding: ResolvedEdges,
    border: ResolvedEdges,
    margin: ResolvedEdges,
    opacity: f32,
}

impl InlineLine {
    fn base_level(&self) -> u8 {
        u8::from(self.rtl)
    }

    fn has_content(&self) -> bool {
        self.fragments
            .iter()
            .any(|fragment| fragment.edge.is_none())
    }

    // the text just before any element edges, which owns a collapsed space that follows it
    fn text_before_edges(&mut self) -> Option<&mut InlineFragment> {
        self.fragments
            .iter_mut()
            .rev()
            .find(|fragment| fragment.edge.is_none())
            .filter(|fragment| fragment.atomic.is_none())
    }

    fn advance_bidi_paragraph(&mut self) {
        if let Some(bidi) = self.bidi.as_mut() {
            self.rtl = bidi.advance_paragraph() == 1;
        }
    }

    fn take_atomic_level(&mut self) -> u8 {
        self.bidi
            .as_mut()
            .and_then(ParagraphBidi::take_atomic_level)
            .unwrap_or_else(|| self.base_level())
    }

    fn take_edge_level(&mut self) -> u8 {
        self.bidi
            .as_mut()
            .and_then(ParagraphBidi::take_edge_level)
            .unwrap_or_else(|| self.base_level())
    }

    // the start or end of an inline element: a fragment as wide as its margin, border and
    // padding on that side
    fn push_edge(&mut self, decoration: usize, opening: bool, width: f32) {
        let level = self.take_edge_level();
        self.used += width;
        self.fragments.push(InlineFragment {
            text: String::new(),
            width,
            font_size: 0.0,
            letter_spacing: 0.0,
            font_stack: FontStack::default(),
            color: Color::transparent(),
            font: FontStyle::NORMAL,
            node: None,
            node_offset: 0,
            source_len: 0,
            rtl: false,
            decoration: Default::default(),
            line_height: 0.0,
            atomic: None,
            edge: Some((decoration, opening)),
            level,
            leading: 0.0,
            baseline: 0.0,
            shift: LineShift::Raise(0.0),
        });
    }

    fn available(&self, content_width: f32) -> f32 {
        (content_width - self.left - self.right).max(0.0)
    }

    // a line measured piece by piece lands a rounding error past the width the same text
    // measured whole, so overflow starts one layout unit (1/64 device px) beyond the line
    fn overflows(&self, width: f32, content_width: f32) -> bool {
        width > self.available(content_width) + 1.0 / 64.0 / crate::font::device_scale()
    }

    // a fresh line narrows to the floats beside it
    fn fit_to_floats(&mut self, content_x: f32, content_width: f32) {
        if let Some(floats) = &self.floats {
            (self.left, self.right) = floats.insets(self.y, self.band, content_x, content_width);
        }
    }

    // moves an empty line down past floats until something this wide fits beside them
    fn make_room(&mut self, width: f32, content_x: f32, content_width: f32) {
        while !self.has_content()
            && self.overflows(width, content_width)
            && (self.left > 0.0 || self.right > 0.0)
        {
            let Some(bottom) = self
                .floats
                .as_ref()
                .and_then(|floats| floats.next_bottom(self.y, self.band))
            else {
                return;
            };
            self.y = bottom;
            self.fit_to_floats(content_x, content_width);
        }
    }
}

// the floats of one block formatting context, as margin boxes in layout coordinates
#[derive(Default)]
struct FloatArea {
    placed: std::cell::RefCell<Vec<(Rect, Float)>>,
}

thread_local! {
    static FLOAT_AREA_POOL: std::cell::RefCell<Vec<Rc<FloatArea>>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

#[inline]
fn acquire_float_area() -> Rc<FloatArea> {
    FLOAT_AREA_POOL
        .with(|pool| pool.borrow_mut().pop())
        .unwrap_or_else(|| Rc::new(FloatArea::default()))
}

#[inline]
fn release_float_area(area: Rc<FloatArea>) {
    if Rc::strong_count(&area) == 1 {
        area.placed.borrow_mut().clear();
        FLOAT_AREA_POOL.with(|pool| {
            let mut pool = pool.borrow_mut();
            if pool.len() < 64 {
                pool.push(area);
            }
        });
    }
}

impl FloatArea {
    // how far floats reach into a band of a content box from its left and right
    fn insets(&self, top: f32, height: f32, content_x: f32, content_width: f32) -> (f32, f32) {
        let placed = self.placed.borrow();
        if placed.is_empty() {
            return (0.0, 0.0);
        }
        let bottom = top + height.max(1.0);
        placed
            .iter()
            .filter(|(rect, _)| rect.y < bottom && rect.bottom() > top)
            .fold((0.0_f32, 0.0_f32), |(left, right), &(rect, side)| {
                if side == Float::Left {
                    (left.max(rect.x + rect.width - content_x), right)
                } else {
                    (left, right.max(content_x + content_width - rect.x))
                }
            })
    }

    // the nearest float bottom below a band's top, where the band can widen
    fn next_bottom(&self, top: f32, height: f32) -> Option<f32> {
        let placed = self.placed.borrow();
        if placed.is_empty() {
            return None;
        }
        let bottom = top + height.max(1.0);
        placed
            .iter()
            .filter(|(rect, _)| rect.y < bottom && rect.bottom() > top)
            .map(|(rect, _)| rect.bottom())
            .filter(|bottom| *bottom > top)
            .min_by(f32::total_cmp)
    }

    // the top a box must move to so that it sits below the floats it clears
    fn clearance(&self, clear: Clear) -> Option<f32> {
        if clear == Clear::None {
            return None;
        }
        let placed = self.placed.borrow();
        if placed.is_empty() {
            return None;
        }
        placed
            .iter()
            .filter(|(_, side)| match clear {
                Clear::None => false,
                Clear::Left => *side == Float::Left,
                Clear::Right => *side == Float::Right,
                Clear::Both => true,
            })
            .map(|(rect, _)| rect.bottom())
            .max_by(f32::total_cmp)
    }

    fn bottom(&self) -> Option<f32> {
        self.clearance(Clear::Both)
    }

    // a float may not sit higher than one placed before it
    fn lowest_top(&self) -> Option<f32> {
        self.placed
            .borrow()
            .iter()
            .map(|(rect, _)| rect.y)
            .max_by(f32::total_cmp)
    }
}

// boxes that keep their floats to themselves and stay clear of outside floats
fn establishes_formatting_context(style: &Style) -> bool {
    style.float != Float::None
        || style.position.is_out_of_flow()
        || style.overflow.clips()
        || style.content_visibility != ContentVisibility::Visible
        || style.writing_mode.is_vertical()
        || style.is_multicol()
        || !matches!(
            style.display,
            Display::Block | Display::Inline | Display::ListItem
        )
}

fn effective_overflow(style: &Style) -> (Overflow, [Overflow; 2]) {
    let mut axes = style.overflow_axes();
    if style.content_visibility != ContentVisibility::Visible {
        for axis in &mut axes {
            if *axis == Overflow::Visible {
                *axis = Overflow::Clip;
            }
        }
    }
    let overflow = match axes {
        axes if axes.contains(&Overflow::Auto) => Overflow::Auto,
        axes if axes.contains(&Overflow::Hidden) => Overflow::Hidden,
        axes if axes.contains(&Overflow::Clip) => Overflow::Clip,
        _ => Overflow::Visible,
    };
    (overflow, axes)
}

#[derive(Clone, Copy, Debug)]
struct ViewportWindow {
    clip: Rect,
    scroll: (f32, f32),
}

thread_local! {
    // remembered content-box sizes for contain-intrinsic-*: auto <length>
    static REMEMBERED_SIZES: std::cell::RefCell<HashMap<(u64, NodeId), (f32, f32)>> =
        std::cell::RefCell::default();
    // viewport clip and cumulative ancestor scroll offset during a layout pass
    static VIEWPORT_WINDOW: std::cell::Cell<Option<ViewportWindow>> =
        const { std::cell::Cell::new(None) };
}

struct ViewportWindowGuard {
    previous: Option<ViewportWindow>,
}

impl ViewportWindowGuard {
    fn enter(window: ViewportWindow) -> Self {
        let previous = VIEWPORT_WINDOW.with(|cell| cell.replace(Some(window)));
        Self { previous }
    }
}

impl Drop for ViewportWindowGuard {
    fn drop(&mut self) {
        VIEWPORT_WINDOW.with(|cell| cell.set(self.previous));
    }
}

static HAS_REMEMBERED_SIZES: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn remembered_size(document: &Document, node: NodeId) -> Option<(f32, f32)> {
    if !HAS_REMEMBERED_SIZES.load(std::sync::atomic::Ordering::Relaxed) {
        return None;
    }
    REMEMBERED_SIZES.with(|sizes| sizes.borrow().get(&(document.identity(), node)).copied())
}

fn record_remembered_size(document: &Document, node: NodeId, style: &Style, size: (f32, f32)) {
    if style.contain_intrinsic.is_none()
        && !HAS_REMEMBERED_SIZES.load(std::sync::atomic::Ordering::Relaxed)
    {
        return;
    }
    let key = (document.identity(), node);
    let axes = style.contain_intrinsic_axes();
    if axes[0].auto || axes[1].auto {
        HAS_REMEMBERED_SIZES.store(true, std::sync::atomic::Ordering::Relaxed);
        REMEMBERED_SIZES.with(|sizes| {
            sizes.borrow_mut().insert(key, size);
        });
    } else if HAS_REMEMBERED_SIZES.load(std::sync::atomic::Ordering::Relaxed) {
        REMEMBERED_SIZES.with(|sizes| {
            let mut map = sizes.borrow_mut();
            if !map.is_empty() {
                map.remove(&key);
            }
        });
    }
}

fn resolve_contain_intrinsic(
    style: &Style,
    axis: usize,
    document: &Document,
    node: Option<NodeId>,
    font_size: f32,
) -> Option<f32> {
    let spec = style.contain_intrinsic_axes()[axis];
    if spec.auto
        && let Some((width, height)) = node.and_then(|id| remembered_size(document, id))
    {
        return Some(if axis == 0 { width } else { height });
    }
    if spec.length == Length::Auto {
        return None;
    }
    spec.length
        .resolve(0.0, font_size)
        .map(|value| value.max(0.0))
}

fn is_composed_inclusive_ancestor(
    document: &Document,
    ancestor: NodeId,
    descendant: NodeId,
) -> bool {
    if !document.has_shadow_roots() {
        return document.is_inclusive_ancestor(ancestor, descendant);
    }
    let mut current = Some(descendant);
    while let Some(node) = current {
        if node == ancestor {
            return true;
        }
        current = document.composed_parent(node);
    }
    false
}

fn intersects_viewport(rect: Rect, clip: Rect) -> bool {
    if clip.width <= 0.0 || clip.height <= 0.0 {
        return false;
    }
    let x_hit = if rect.width > 0.0 {
        rect.x < clip.right() && rect.right() > clip.x
    } else {
        rect.x >= clip.x && rect.x <= clip.right()
    };
    let y_hit = if rect.height > 0.0 {
        rect.y < clip.bottom() && rect.bottom() > clip.y
    } else {
        rect.y >= clip.y && rect.y <= clip.bottom()
    };
    x_hit && y_hit
}

fn estimate_visual_offset(
    style: &Style,
    containing: ContainingBlock,
    width: f32,
    height: f32,
    font_size: f32,
) -> (f32, f32) {
    let translate = (
        style.translate.0.resolve(width, font_size).unwrap_or(0.0),
        style.translate.1.resolve(height, font_size).unwrap_or(0.0),
    );
    if style.position != Position::Relative {
        return translate;
    }
    let inset = resolve_insets(style.inset, containing, font_size);
    (
        translate.0
            + inset
                .left
                .or_else(|| inset.right.map(|value| -value))
                .unwrap_or(0.0),
        translate.1
            + inset
                .top
                .or_else(|| inset.bottom.map(|value| -value))
                .unwrap_or(0.0),
    )
}

#[allow(clippy::too_many_arguments)]
fn should_skip_contents(
    node: Subject<'_>,
    style: &Style,
    style_state: &StyleState,
    mode: LayoutMode,
    viewport: Size,
    containing_block: ContainingBlock,
    border_rect: Rect,
    font_size: f32,
) -> bool {
    match style.content_visibility {
        ContentVisibility::Visible => false,
        ContentVisibility::Hidden => true,
        ContentVisibility::Auto => {
            if let Some(own) = node.own() {
                if style_state.focused.is_some_and(|focused| {
                    is_composed_inclusive_ancestor(node.document, own, focused)
                }) {
                    return false;
                }
                if style_state
                    .top_layer
                    .iter()
                    .any(|&top| is_composed_inclusive_ancestor(node.document, own, top))
                {
                    return false;
                }
            }
            let window = if mode == LayoutMode::Fixed {
                ViewportWindow {
                    clip: Rect {
                        x: 0.0,
                        y: 0.0,
                        width: viewport.width,
                        height: viewport.height,
                    },
                    scroll: (0.0, 0.0),
                }
            } else {
                VIEWPORT_WINDOW
                    .with(|cell| cell.get())
                    .unwrap_or(ViewportWindow {
                        clip: Rect {
                            x: 0.0,
                            y: 0.0,
                            width: viewport.width,
                            height: viewport.height,
                        },
                        scroll: (0.0, 0.0),
                    })
            };
            let offset = estimate_visual_offset(
                style,
                containing_block,
                border_rect.width,
                border_rect.height,
                font_size,
            );
            let screen = Rect {
                x: border_rect.x + offset.0 - window.scroll.0,
                y: border_rect.y + offset.1 - window.scroll.1,
                width: border_rect.width,
                height: border_rect.height,
            };
            !intersects_viewport(screen, window.clip)
        }
    }
}

fn child_viewport_window(
    node: Subject<'_>,
    style: &Style,
    style_state: &StyleState,
    bounds: (LayoutMode, Size, Rect),
    height_limits: (Option<f32>, f32, f32),
    scroll_override: Option<(f32, f32)>,
) -> Option<ViewportWindow> {
    let (mode, viewport, rect) = bounds;
    let (explicit_height, max_height, vertical_inner) = height_limits;
    let (overflow, _) = effective_overflow(style);
    if mode != LayoutMode::Fixed && !overflow.clips() {
        return None;
    }
    let parent = if mode == LayoutMode::Fixed {
        ViewportWindow {
            clip: Rect {
                x: 0.0,
                y: 0.0,
                width: viewport.width,
                height: viewport.height,
            },
            scroll: (0.0, 0.0),
        }
    } else {
        VIEWPORT_WINDOW.with(|cell| cell.get())?
    };
    if !overflow.clips() {
        return Some(parent);
    }
    let clip_height = explicit_height
        .map(|height| height + vertical_inner)
        .or_else(|| {
            max_height
                .is_finite()
                .then_some(max_height + vertical_inner)
        })
        .unwrap_or(1_000_000.0);
    let container_rect = Rect {
        x: rect.x - parent.scroll.0,
        y: rect.y - parent.scroll.1,
        width: rect.width,
        height: clip_height,
    };
    let clip = intersect_rect(Some(parent.clip), container_rect).unwrap_or(Rect {
        x: 0.0,
        y: 0.0,
        width: 0.0,
        height: 0.0,
    });
    let own_scroll = if matches!(overflow, Overflow::Auto | Overflow::Hidden) {
        scroll_override.unwrap_or_else(|| {
            node.own()
                .and_then(|id| style_state.scroll_offsets.get(&id).copied())
                .unwrap_or((0.0, 0.0))
        })
    } else {
        (0.0, 0.0)
    };
    Some(ViewportWindow {
        clip,
        scroll: (
            parent.scroll.0 + own_scroll.0,
            parent.scroll.1 + own_scroll.1,
        ),
    })
}

struct InlineFragment {
    text: String,
    width: f32,
    font_size: f32,
    letter_spacing: f32,
    font_stack: FontStack,
    color: Color,
    font: FontStyle,
    node: Option<NodeId>,
    node_offset: usize,
    source_len: usize,
    rtl: bool,
    decoration: crate::css::TextDecoration,
    line_height: f32,
    // an inline-block or replaced element that sits on the line like a word
    atomic: Option<Box<LayoutBox>>,
    // where an inline element opens or closes
    edge: Option<(usize, bool)>,
    // the bidi embedding level; odd levels run right to left
    level: u8,
    // half the leading, between the top of the line and the glyph box
    leading: f32,
    // how far below its top the baseline sits, and where the line puts it
    baseline: f32,
    shift: LineShift,
}

// raised above the line's baseline, or pinned to the line's top or bottom
#[derive(Clone, Copy)]
enum LineShift {
    Raise(f32),
    Top,
    Bottom,
}

#[derive(Clone)]
struct ParentStyle {
    font_size: f32,
    opacity: f32,
    color: Color,
    weight: FontWeight,
    text: SharedText,
}

impl ParentStyle {
    fn child(&self, style: &Style, font_size: f32, opacity: f32) -> Self {
        Self {
            font_size,
            opacity,
            color: style.color,
            weight: style.font_weight,
            text: self.text.child(style),
        }
    }
}

// an element to lay out, or the generated ::before or ::after box of one with its content
#[derive(Clone, Copy)]
struct Subject<'a> {
    document: &'a Document,
    node: NodeId,
    generated: Option<(PseudoElement, &'a str)>,
}

#[derive(Clone, Copy)]
enum Child<'a> {
    Text(Option<NodeId>, &'a str),
    Element(Subject<'a>),
}

impl<'a> Subject<'a> {
    fn new(document: &'a Document, node: NodeId) -> Self {
        Self {
            document,
            node,
            generated: None,
        }
    }

    fn element(self) -> Option<&'a Element> {
        if self.generated.is_some() {
            None
        } else {
            self.document.element(self.node)
        }
    }

    fn name(self) -> &'a str {
        match self.generated {
            Some((pseudo, _)) => pseudo.tag(),
            None => self.element().map_or("", |element| element.name.as_str()),
        }
    }

    // an outer svg element is replaced content, drawn from its subtree instead of laid out
    fn svg_root(self) -> Option<&'a Element> {
        self.element()
            .filter(|element| element.namespace == Namespace::Svg && element.name == "svg")
    }

    fn replaced(self) -> bool {
        matches!(self.name(), "img" | "canvas" | "video") || self.svg_root().is_some()
    }

    // the node whose own state, such as a control value or focus, belongs to the box
    fn own(self) -> Option<NodeId> {
        self.generated.is_none().then_some(self.node)
    }

    fn style_context(self, parent: &ParentStyle, state: &'a StyleState) -> StyleContext<'a> {
        StyleContext {
            document: self.document,
            node: self.node,
            pseudo: self.generated.map(|(pseudo, _)| pseudo),
            parent_font_size: parent.font_size,
            parent_color: parent.color,
            parent_weight: parent.weight,
            parent_text: parent.text.clone(),
            state,
        }
    }

    // css generated content, which exists when the cascade gives it a content string
    fn generated_content(self, stylesheet: &Stylesheet, state: &StyleState) -> [Option<String>; 2] {
        if self.generated.is_some() {
            return [None, None];
        }
        if stylesheet.has_css_counters() {
            return [PseudoElement::Before, PseudoElement::After].map(|pseudo| {
                let ctx = StyleContext {
                    document: self.document,
                    node: self.node,
                    pseudo: Some(pseudo),
                    parent_font_size: 16.0,
                    parent_color: Color::BLACK,
                    parent_weight: FontWeight::NORMAL,
                    parent_text: SharedText::default(),
                    state,
                };
                match stylesheet
                    .evaluate_content(ctx, &|name| lookup_css_counter(self.node, name, 1))
                {
                    ContentResult::Text(text) => Some(text),
                    ContentResult::Normal | ContentResult::None => None,
                }
            });
        }
        stylesheet.generated_content_pair(self.document, self.node, state)
    }

    // text and element children in order, with generated boxes first and last
    fn children(
        self,
        generated: &'a [Option<String>; 2],
        stylesheet: &Stylesheet,
        parent: &ParentStyle,
        state: &StyleState,
    ) -> Vec<Child<'a>> {
        let mut items = Vec::new();
        if let Some((_, content)) = self.generated {
            if !content.is_empty() {
                items.push(Child::Text(None, content));
            }
            return items;
        }
        // canvas and video children are fallback content for agents that cannot show them
        if self.svg_root().is_some() || matches!(self.name(), "canvas" | "video") {
            return items;
        }
        let generated_box = |pseudo: PseudoElement, content: &'a Option<String>| {
            content.as_deref().map(|content| {
                Child::Element(Subject {
                    document: self.document,
                    node: self.node,
                    generated: Some((pseudo, content)),
                })
            })
        };
        items.extend(generated_box(PseudoElement::Before, &generated[0]));
        if !self.document.has_shadow_roots() {
            let raw = self.document.children(self.node);
            items.reserve(raw.len() + usize::from(generated[1].is_some()));
            let has_top_layer = HAS_TOP_LAYER.with(std::cell::Cell::get);
            for &child in raw {
                match self.document.kind(child) {
                    Some(NodeKind::Text(text)) => items.push(Child::Text(Some(child), text)),
                    Some(NodeKind::Element(_))
                        if !has_top_layer
                            || !TOP_LAYER.with(|layer| layer.borrow().contains(&child)) =>
                    {
                        items.push(Child::Element(Subject::new(self.document, child)))
                    }
                    _ => {}
                }
            }
        } else {
            push_flat_children(
                self.document,
                self.node,
                stylesheet,
                parent,
                state,
                &mut items,
                0,
            );
        }
        items.extend(generated_box(PseudoElement::After, &generated[1]));
        items
    }

    // zero-allocation child traversal for the common light-dom path
    fn for_each_child(
        self,
        generated: &'a [Option<String>; 2],
        stylesheet: &Stylesheet,
        parent: &ParentStyle,
        state: &StyleState,
        mut visit: impl FnMut(Child<'a>),
    ) {
        if let Some((_, content)) = self.generated {
            if !content.is_empty() {
                visit(Child::Text(None, content));
            }
            return;
        }
        if self.svg_root().is_some() || matches!(self.name(), "canvas" | "video") {
            return;
        }
        if let Some(content) = generated[0].as_deref() {
            visit(Child::Element(Subject {
                document: self.document,
                node: self.node,
                generated: Some((PseudoElement::Before, content)),
            }));
        }
        if !self.document.has_shadow_roots() {
            let raw = self.document.children(self.node);
            let has_top_layer = HAS_TOP_LAYER.with(std::cell::Cell::get);
            for &child in raw {
                match self.document.kind(child) {
                    Some(NodeKind::Text(text)) => visit(Child::Text(Some(child), text)),
                    Some(NodeKind::Element(_))
                        if !has_top_layer
                            || !TOP_LAYER.with(|layer| layer.borrow().contains(&child)) =>
                    {
                        visit(Child::Element(Subject::new(self.document, child)))
                    }
                    _ => {}
                }
            }
        } else {
            for child in self.children(generated, stylesheet, parent, state) {
                visit(child);
            }
        }
        if let Some(content) = generated[1].as_deref() {
            visit(Child::Element(Subject {
                document: self.document,
                node: self.node,
                generated: Some((PseudoElement::After, content)),
            }));
        }
    }
}

fn push_flat_children<'a>(
    document: &'a Document,
    parent_node: NodeId,
    stylesheet: &Stylesheet,
    parent: &ParentStyle,
    state: &StyleState,
    items: &mut Vec<Child<'a>>,
    depth: usize,
) {
    let expand_slots = document.has_shadow_roots() && depth < 32;
    for &child in document.flat_children(parent_node).iter() {
        match document.kind(child) {
            Some(NodeKind::Text(text)) => items.push(Child::Text(Some(child), text)),
            Some(NodeKind::Element(element))
                if !TOP_LAYER.with(|layer| layer.borrow().contains(&child)) =>
            {
                // shadow slots default to display: contents semantics unless explicitly boxed
                if expand_slots
                    && element.name == "slot"
                    && document.shadow_host(document.tree_root(child)).is_some()
                {
                    let slot = Subject::new(document, child);
                    let slot_style = stylesheet.style_for_rc(slot.style_context(parent, state));
                    match slot_style.display {
                        Display::None => continue,
                        Display::Inline => {
                            let slot_font = slot_style
                                .font_size
                                .resolve(parent.font_size, parent.font_size)
                                .unwrap_or(parent.font_size)
                                .max(0.0);
                            let slot_parent = parent.child(&slot_style, slot_font, 1.0);
                            push_flat_children(
                                document,
                                child,
                                stylesheet,
                                &slot_parent,
                                state,
                                items,
                                depth + 1,
                            );
                            continue;
                        }
                        _ => {}
                    }
                }
                items.push(Child::Element(Subject::new(document, child)));
            }
            _ => {}
        }
    }
}

const NO_GENERATED_CONTENT: [Option<String>; 2] = [None, None];

fn resolve_shadows(
    shadows: Option<crate::css::ShadowList>,
    containing_width: f32,
    font_size: f32,
) -> Vec<ResolvedShadow> {
    let Some(shadows) = shadows else {
        return Vec::new();
    };
    let resolve = |length: crate::css::Length| {
        length
            .resolve(containing_width, font_size)
            .unwrap_or(0.0)
            .clamp(-2048.0, 2048.0)
    };
    shadows
        .shadows()
        .iter()
        .filter(|shadow| shadow.color.alpha > 0)
        .map(|shadow| ResolvedShadow {
            offset_x: resolve(shadow.offset_x),
            offset_y: resolve(shadow.offset_y),
            blur: resolve(shadow.blur).max(0.0),
            spread: resolve(shadow.spread),
            color: shadow.color,
            inset: shadow.inset,
        })
        .collect()
}

// a hidden box's own text paints nothing, while its visible descendants still show
fn text_color(style: &Style) -> Color {
    if style.visibility == Visibility::Visible {
        style.color
    } else {
        Color::transparent()
    }
}

#[derive(Clone, Copy)]
struct InlineContext {
    font_size: f32,
    line_height: f32,
    opacity: f32,
    color: Color,
    weight: FontWeight,
    text: InheritedText,
    content_width: f32,
    content_x: f32,
    align: TextAlign,
    // how far this text's baseline sits above the line's
    raise: f32,
}

impl InlineContext {
    fn font(&self) -> FontStyle {
        FontStyle {
            weight: self.weight.0,
            italic: self.text.italic,
            variations: self.text.font_variations,
            optical_size: optical_size(self.text.optical_sizing, self.font_size),
            features: self.text.font_features,
        }
    }

    // glyphs take -webkit-text-fill-color over color, while lines and strokes keep color
    fn glyph_paint(&self) -> (Color, crate::css::TextDecoration) {
        let color = self.color.scale_alpha(self.opacity);
        let mut decoration = self.text.decoration;
        let Some(fill) = self.text.text_fill else {
            return (color, decoration);
        };
        decoration.color = decoration.color.or(Some(color));
        decoration.stroke.color = decoration.stroke.color.or(Some(color));
        (fill.scale_alpha(self.opacity), decoration)
    }
}

// which DOM text node the next appended words belong to, for prose selection
#[derive(Clone)]
struct InlineSource {
    node: Option<NodeId>,
    offset: usize,
}

struct InlineElementInput<'a> {
    node: Subject<'a>,
    parent: ParentStyle,
    context: InlineContext,
    stylesheet: &'a Stylesheet,
    style_state: &'a StyleState,
    viewport: Size,
    containing_block: ContainingBlock,
    track_viewport: bool,
}

struct FlexLayoutInput<'a> {
    // the container's own content height when it is definite
    content_height: Option<f32>,
    // min-height and max-height of the content box, which bound an auto height
    height_bounds: (f32, f32),
    explicit_width: Option<f32>,
    width_bounds: (f32, f32),
    parent_opacity: f32,
    parent_text: SharedText,
    node: Subject<'a>,
    style: &'a Style,
    stylesheet: &'a Stylesheet,
    style_state: &'a StyleState,
    margin: ResolvedEdges,
    padding: ResolvedEdges,
    border: ResolvedEdges,
    rect: Rect,
    content_x: f32,
    content_y: f32,
    content_width: f32,
    font_size: f32,
    viewport: Size,
    containing_block: ContainingBlock,
    inherited_containing_block: ContainingBlock,
    mode: LayoutMode,
    track_viewport: bool,
}

struct GridItem<'a> {
    source: FlexSource<'a>,
    style: Rc<Style>,
    style_momentary: bool,
    margin: ResolvedEdges,
    padding: ResolvedEdges,
    border: ResolvedEdges,
    // the item's tracks as (start, span), columns then rows
    area: [(usize, usize); 2],
    // a content-box width its alignment decided
    width: Option<f32>,
    layout: Option<Rc<LayoutBox>>,
}

struct GridLayoutInput<'a> {
    content_height: Option<f32>,
    height_bounds: (f32, f32),
    explicit_width: Option<f32>,
    width_bounds: (f32, f32),
    parent_opacity: f32,
    parent_text: SharedText,
    node: Subject<'a>,
    style: &'a Style,
    stylesheet: &'a Stylesheet,
    style_state: &'a StyleState,
    margin: ResolvedEdges,
    padding: ResolvedEdges,
    border: ResolvedEdges,
    rect: Rect,
    content_x: f32,
    content_y: f32,
    content_width: f32,
    font_size: f32,
    viewport: Size,
    containing_block: ContainingBlock,
    inherited_containing_block: ContainingBlock,
    mode: LayoutMode,
    track_viewport: bool,
}

#[derive(Clone)]
struct ElementLayoutInput<'node, 'style> {
    node: Subject<'node>,
    containing_x: f32,
    containing_y: f32,
    containing_width: f32,
    // the containing block's height when it is definite, for percentage heights
    containing_height: Option<f32>,
    // a content-box width and height a flex container has already decided
    size_override: (Option<f32>, Option<f32>),
    // the floats of the formatting context a block child shares with its parent
    floats: Option<Rc<FloatArea>>,
    // the number a list item's marker shows
    list_ordinal: i32,
    parent: ParentStyle,
    context: LayoutContext<'style>,
    // style already computed for node with the same parent, paired with whether it read motion
    pre_style: Option<(Rc<Style>, bool)>,
}

pub fn layout(document: &Document, stylesheet: &Stylesheet, viewport: Size) -> LayoutDocument {
    layout_with_state(document, stylesheet, viewport, &StyleState::default())
}

#[derive(Clone, Copy)]
struct ContainingBlock {
    x: f32,
    y: f32,
    width: f32,
    height: f32,
}

// absolutely positioned descendants place and size themselves against the padding box
fn padding_block(layout: &LayoutBox) -> ContainingBlock {
    let border = layout.border.widths;
    ContainingBlock {
        x: layout.rect.x + border.left,
        y: layout.rect.y + border.top,
        width: (layout.rect.width - border.left - border.right).max(0.0),
        height: (layout.rect.height - border.top - border.bottom).max(0.0),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LayoutMode {
    Flow,
    Absolute,
    Fixed,
}

#[derive(Clone, Copy)]
struct LayoutContext<'a> {
    viewport: Size,
    containing_block: ContainingBlock,
    mode: LayoutMode,
    stylesheet: &'a Stylesheet,
    style_state: &'a StyleState,
    track_viewport: bool,
}

#[derive(Clone)]
struct PositionedLayoutContext<'a> {
    containing_block: ContainingBlock,
    viewport: ContainingBlock,
    viewport_size: Size,
    parent: ParentStyle,
    stylesheet: &'a Stylesheet,
    style_state: &'a StyleState,
    track_viewport: bool,
}

thread_local! {
    // query containers sized by the most recent layout on this thread
    static CONTAINERS: std::cell::RefCell<std::collections::BTreeMap<NodeId, ContainerSize>> =
        std::cell::RefCell::default();
    // the top layer of the layout in progress, whose elements leave their place in the tree
    static TOP_LAYER: std::cell::RefCell<Vec<NodeId>> = std::cell::RefCell::default();
    static HAS_TOP_LAYER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

// the query containers the last layout sized, for container queries in the next style pass
pub(crate) fn take_layout_containers() -> std::collections::BTreeMap<NodeId, ContainerSize> {
    CONTAINERS.with(|containers| std::mem::take(&mut *containers.borrow_mut()))
}

pub fn layout_with_state(
    document: &Document,
    stylesheet: &Stylesheet,
    viewport: Size,
    style_state: &StyleState,
) -> LayoutDocument {
    let _profile = crate::profile::scope("layout");
    CONTAINERS.with(|containers| containers.borrow_mut().clear());
    HAS_TOP_LAYER.with(|flag| flag.set(!style_state.top_layer.is_empty()));
    TOP_LAYER.with(|layer| layer.borrow_mut().clone_from(&style_state.top_layer));
    let _viewport_environment = crate::css::use_layout_environment(crate::css::LayoutEnvironment {
        viewport,
        root_font_size: 16.0,
    });
    let mut computed_state = style_state.clone();
    // a caller may hand over a state whose custom properties it resolved already
    if computed_state.root.is_none() {
        stylesheet.populate_custom_properties(document, &mut computed_state);
    }
    let style_state = &computed_state;
    let _styles = crate::css::memoize_styles();
    let root_font = root_font_size(document, stylesheet, viewport, style_state);
    let _root_environment = crate::css::use_layout_environment(crate::css::LayoutEnvironment {
        viewport,
        root_font_size: root_font,
    });
    let _counters = stylesheet
        .has_css_counters()
        .then(|| CounterSnapshotGuard::install(document, stylesheet, style_state, root_font));
    let _answers = keep_answers(document, stylesheet, style_state);
    let mut root = LayoutBox {
        node: document.root(),
        tag: "#document".to_string(),
        rect: Rect {
            x: 0.0,
            y: 0.0,
            width: viewport.width,
            height: viewport.height,
        },
        background: Color::transparent(),
        backgrounds: Vec::new(),
        masks: Vec::new(),
        background_clip_text: false,
        object_fit: crate::css::ObjectFit::Fill,
        object_position: None,
        top_layer: false,
        transform: None,
        backface_hidden: false,
        preserve_3d: false,
        clip_path: None,
        radii: SQUARE_CORNERS,
        opacity: 1.0,
        mix_blend_mode: crate::css::BlendMode::Normal,
        shadows: Vec::new(),
        filters: crate::filter::Filters::default(),
        border: BoxBorder::NONE,
        outline: None,
        text: Vec::new(),
        control_value: None,
        control_selection: None,
        control_focused: false,
        control_text_origin: None,
        children: Vec::new(),
        position: Position::Static,
        visual_offset: (0.0, 0.0),
        z_index: 0,
        creates_stacking_context: true,
        sticky_inset: None,
        font_size: 16.0,
        overflow: Overflow::Visible,
        overflow_axes: [Overflow::Visible; 2],
        visible: true,
        pointer_events: true,
        selectable: true,
        cursor: Cursor::Auto,
        floated: false,
        inline: false,
        control: None,
        selection: None,
        selection_color: None,
        scroll_content: Size {
            width: viewport.width,
            height: viewport.height,
        },
        scroll_offset: (0.0, 0.0),
        svg: None,
        scrollbar: Scrollbar::default(),
        stable_gutter: false,
        flow_meta: BoxFlowMeta::None,
        margin: ResolvedEdges::default(),
        child_shift: (0.0, 0.0),
        has_child_shift: false,
        has_sticky: false,
        has_stacking_descendant: false,
        has_backdrop_filter: false,
        has_blend_descendant: false,
        has_blend_subtree: false,
        has_auto_visibility: false,
        has_anchor_data: false,
    };
    // the root element's scrollbar styles draw the viewport's bars
    if let Some(html) = document.document_element() {
        let font_size = root_font;
        let style = stylesheet.style_for(Subject::new(document, html).style_context(
            &ParentStyle {
                font_size,
                color: Color::BLACK,
                weight: FontWeight::NORMAL,
                text: SharedText::default(),
                opacity: 1.0,
            },
            style_state,
        ));
        // the viewport scrolls whatever the root's own overflow
        let style = Style {
            overflow: Overflow::Auto,
            ..style
        };
        root.scrollbar =
            scrollbar_for(stylesheet, (document, html), &style, font_size, style_state);
    }
    let requested_root_scroll = style_state
        .scroll_offsets
        .get(&document.root())
        .copied()
        .unwrap_or((0.0, 0.0));
    root.children = layout_document_children(
        document,
        stylesheet,
        viewport,
        style_state,
        requested_root_scroll,
    );
    let flags = child_flags(&root.children);
    root.has_sticky = flags.has_sticky;
    root.has_stacking_descendant = flags.has_stacking_descendant;
    root.has_backdrop_filter = flags.has_backdrop_filter;
    root.has_blend_descendant = flags.has_blend_descendant;
    root.has_blend_subtree = flags.has_blend_subtree;
    root.has_auto_visibility = flags.has_auto_visibility;
    root.has_anchor_data = flags.has_anchor_data;
    flush_child_shifts(&mut root, (0.0, 0.0));
    finalize_scroll(&mut root, ResolvedEdges::default(), style_state);
    // a classic vertical scrollbar takes its width from the initial and fixed containing
    // blocks, while vw, resolved from the layout environment, keeps the whole viewport
    let mut effective_viewport = viewport;
    if let Some(bar) = scrollbar_metrics(&root).vertical_track {
        let scrollport = Size {
            width: (viewport.width - bar.width).max(0.0),
            ..viewport
        };
        effective_viewport = scrollport;
        CONTAINERS.with(|containers| containers.borrow_mut().clear());
        root.children = layout_document_children(
            document,
            stylesheet,
            scrollport,
            style_state,
            root.scroll_offset,
        );
        let flags = child_flags(&root.children);
        root.has_sticky = flags.has_sticky;
        root.has_stacking_descendant = flags.has_stacking_descendant;
        root.has_backdrop_filter = flags.has_backdrop_filter;
        root.has_blend_descendant = flags.has_blend_descendant;
        root.has_blend_subtree = flags.has_blend_subtree;
        root.has_auto_visibility = flags.has_auto_visibility;
        root.has_anchor_data = flags.has_anchor_data;
        flush_child_shifts(&mut root, (0.0, 0.0));
        finalize_scroll(&mut root, ResolvedEdges::default(), style_state);
    } else if root.has_auto_visibility && root.scroll_offset != requested_root_scroll {
        CONTAINERS.with(|containers| containers.borrow_mut().clear());
        root.children = layout_document_children(
            document,
            stylesheet,
            viewport,
            style_state,
            root.scroll_offset,
        );
        let flags = child_flags(&root.children);
        root.has_sticky = flags.has_sticky;
        root.has_stacking_descendant = flags.has_stacking_descendant;
        root.has_backdrop_filter = flags.has_backdrop_filter;
        root.has_blend_descendant = flags.has_blend_descendant;
        root.has_blend_subtree = flags.has_blend_subtree;
        root.has_auto_visibility = flags.has_auto_visibility;
        root.has_anchor_data = flags.has_anchor_data;
        flush_child_shifts(&mut root, (0.0, 0.0));
        finalize_scroll(&mut root, ResolvedEdges::default(), style_state);
    }
    if root.has_anchor_data {
        resolve_anchor_positioning(
            &mut root,
            document,
            stylesheet,
            effective_viewport,
            style_state,
            root_font,
        );
    }
    LayoutDocument {
        viewport,
        root,
        images: Vec::new(),
        prose_selections: Vec::new(),
    }
}

struct AnchorRecord {
    node: NodeId,
    dom_order: usize,
    names: Vec<String>,
    rect: Rect,
    visible_in_scroll: bool,
    cb_node: NodeId,
    is_out_of_flow: bool,
}

struct AnchoredTarget {
    path: Vec<usize>,
    node: NodeId,
    generated: Option<PseudoElement>,
    dom_order: usize,
    cb_node: NodeId,
    cb_rect: Rect,
    cb_wm: crate::css::WritingMode,
    cb_rtl: bool,
    parent_vis_offset: (f32, f32),
    position: Position,
    top_layer: bool,
}

#[derive(Clone, Copy)]
enum AreaAlign {
    Start,
    End,
    Center,
    AnchorCenter,
}

struct AnchorPassContext<'a> {
    document: &'a Document,
    stylesheet: &'a Stylesheet,
    style_state: &'a StyleState,
    viewport: Size,
    root_font: f32,
    dom_order: HashMap<NodeId, usize>,
    scopes: HashMap<NodeId, crate::css::AnchorScope>,
    anchors: Vec<AnchorRecord>,
    targets: Vec<AnchoredTarget>,
}

fn collect_dom_order(document: &Document, node: NodeId, out: &mut HashMap<NodeId, usize>) {
    let index = out.len();
    out.insert(node, index);
    for &child in document.children(node) {
        collect_dom_order(document, child, out);
    }
    if let Some(shadow) = document.shadow_root(node) {
        collect_dom_order(document, shadow, out);
    }
}

fn rects_intersect(a: Rect, b: Rect) -> bool {
    a.width > 0.0
        && a.height > 0.0
        && b.width > 0.0
        && b.height > 0.0
        && a.x < b.x + b.width
        && a.x + a.width > b.x
        && a.y < b.y + b.height
        && a.y + a.height > b.y
}

fn union_rect(a: Rect, b: Rect) -> Rect {
    let x0 = a.x.min(b.x);
    let y0 = a.y.min(b.y);
    let x1 = (a.x + a.width).max(b.x + b.width);
    let y1 = (a.y + a.height).max(b.y + b.height);
    Rect {
        x: x0,
        y: y0,
        width: (x1 - x0).max(0.0),
        height: (y1 - y0).max(0.0),
    }
}

fn pseudo_from_tag(tag: &str) -> Option<PseudoElement> {
    match tag {
        "::before" => Some(PseudoElement::Before),
        "::after" => Some(PseudoElement::After),
        "::backdrop" => Some(PseudoElement::Backdrop),
        _ => None,
    }
}

fn inherited_parent_style(
    document: &Document,
    stylesheet: &Stylesheet,
    style_state: &StyleState,
    node: Option<NodeId>,
    root_font: f32,
) -> ParentStyle {
    node.and_then(|n| stylesheet.computed_style(document, n, style_state))
        .map_or_else(
            || ParentStyle {
                font_size: root_font,
                color: Color::BLACK,
                weight: FontWeight::NORMAL,
                text: SharedText::default(),
                opacity: 1.0,
            },
            |(style, font_size)| ParentStyle {
                font_size,
                color: style.color,
                weight: style.font_weight,
                text: SharedText::of(&inherited_text(&style)),
                opacity: 1.0,
            },
        )
}

fn writing_mode_of(
    document: &Document,
    stylesheet: &Stylesheet,
    style_state: &StyleState,
    node: NodeId,
) -> (crate::css::WritingMode, bool) {
    let target = if node == document.root() {
        document.document_element().unwrap_or(node)
    } else {
        node
    };
    stylesheet
        .computed_style(document, target, style_state)
        .map(|(style, _)| (style.writing_mode, style.rtl))
        .unwrap_or((crate::css::WritingMode::HorizontalTb, false))
}

fn style_of_box(
    document: &Document,
    stylesheet: &Stylesheet,
    style_state: &StyleState,
    root_font: f32,
    node: NodeId,
    generated: Option<PseudoElement>,
) -> Option<(Style, ParentStyle)> {
    match generated {
        Some(pseudo) => {
            let parent =
                inherited_parent_style(document, stylesheet, style_state, Some(node), root_font);
            let subject = Subject {
                document,
                node,
                generated: Some((pseudo, "")),
            };
            let style = stylesheet.style_for(subject.style_context(&parent, style_state));
            Some((style, parent))
        }
        None => {
            let parent = inherited_parent_style(
                document,
                stylesheet,
                style_state,
                document.parent(node),
                root_font,
            );
            let subject = Subject::new(document, node);
            let style = stylesheet.style_for(subject.style_context(&parent, style_state));
            Some((style, parent))
        }
    }
}

fn scope_owner(ctx: &mut AnchorPassContext<'_>, node: NodeId, name: &str) -> Option<NodeId> {
    let mut cur = Some(node);
    while let Some(id) = cur {
        let scope = if let Some(cached) = ctx.scopes.get(&id) {
            cached.clone()
        } else {
            let computed = ctx
                .stylesheet
                .computed_style(ctx.document, id, ctx.style_state)
                .and_then(|(style, _)| style.anchor)
                .map(|handle| handle.data().anchor_scope.clone())
                .unwrap_or_default();
            ctx.scopes.insert(id, computed.clone());
            computed
        };
        if scope.matches(name) {
            return Some(id);
        }
        cur = ctx.document.parent(id);
    }
    None
}

fn is_ancestor_of(document: &Document, maybe_ancestor: NodeId, mut node: NodeId) -> bool {
    while let Some(parent) = document.parent(node) {
        if parent == maybe_ancestor {
            return true;
        }
        node = parent;
    }
    false
}

fn find_anchor_index(
    ctx: &mut AnchorPassContext<'_>,
    target: &AnchoredTarget,
    name: &str,
) -> Option<usize> {
    let query_scope = scope_owner(ctx, target.node, name);
    for idx in (0..ctx.anchors.len()).rev() {
        let anchor = &ctx.anchors[idx];
        if !anchor.names.iter().any(|n| n == name) {
            continue;
        }
        if anchor.node == target.node || is_ancestor_of(ctx.document, target.node, anchor.node) {
            continue;
        }
        if anchor.is_out_of_flow
            && anchor.cb_node == target.cb_node
            && anchor.dom_order >= target.dom_order
        {
            continue;
        }
        let anchor_node = anchor.node;
        if scope_owner(ctx, anchor_node, name) == query_scope {
            return Some(idx);
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn collect_anchors_and_targets(
    ctx: &mut AnchorPassContext<'_>,
    layout: &LayoutBox,
    path: &mut Vec<usize>,
    ancestor_offset: (f32, f32),
    scroll_clip: Option<Rect>,
    cb_node: NodeId,
    cb_rect: Rect,
) {
    let vis_offset = visual_offset_for(layout, ancestor_offset);
    let vis_rect = visual_rect_for(layout, ancestor_offset);
    let generated = pseudo_from_tag(&layout.tag);
    if !layout.is_document()
        && (generated.is_some() || ctx.document.element(layout.node).is_some())
        && let Some((style, _)) = style_of_box(
            ctx.document,
            ctx.stylesheet,
            ctx.style_state,
            ctx.root_font,
            layout.node,
            generated,
        )
        && let Some(handle) = style.anchor
    {
        let data = handle.data();
        if generated.is_none() && data.anchor_scope != crate::css::AnchorScope::None {
            ctx.scopes.insert(layout.node, data.anchor_scope.clone());
        }
        if !data.anchor_names.is_empty() {
            let visible_in_scroll = scroll_clip.is_none_or(|clip| rects_intersect(vis_rect, clip));
            if let Some(existing) = ctx
                .anchors
                .iter_mut()
                .find(|record| record.node == layout.node && generated.is_none())
            {
                existing.rect = union_rect(existing.rect, vis_rect);
                existing.visible_in_scroll |= visible_in_scroll;
            } else {
                let dom_order = ctx.dom_order.get(&layout.node).copied().unwrap_or(0);
                ctx.anchors.push(AnchorRecord {
                    node: layout.node,
                    dom_order,
                    names: data.anchor_names.clone(),
                    rect: vis_rect,
                    visible_in_scroll,
                    cb_node,
                    is_out_of_flow: layout.position.is_out_of_flow() || layout.top_layer,
                });
            }
        }
        if (layout.position.is_out_of_flow() || layout.top_layer) && data.uses_anchor_positioning()
        {
            let (eff_cb_node, eff_cb_rect) =
                if layout.position == Position::Fixed || layout.top_layer {
                    (
                        ctx.document.root(),
                        Rect {
                            x: 0.0,
                            y: 0.0,
                            width: ctx.viewport.width,
                            height: ctx.viewport.height,
                        },
                    )
                } else {
                    (cb_node, cb_rect)
                };
            let (cb_wm, cb_rtl) =
                writing_mode_of(ctx.document, ctx.stylesheet, ctx.style_state, eff_cb_node);
            let dom_order = ctx.dom_order.get(&layout.node).copied().unwrap_or(0);
            ctx.targets.push(AnchoredTarget {
                path: path.clone(),
                node: layout.node,
                generated,
                dom_order,
                cb_node: eff_cb_node,
                cb_rect: eff_cb_rect,
                cb_wm,
                cb_rtl,
                parent_vis_offset: ancestor_offset,
                position: layout.position,
                top_layer: layout.top_layer,
            });
        }
    }

    let child_clip = if layout.overflow.clips() || layout.is_document() {
        let clip_rect = translate_rect(overflow_clip_rect(layout), vis_offset);
        match scroll_clip {
            Some(existing) => anchor_intersect_rect(existing, clip_rect),
            None => Some(clip_rect),
        }
    } else {
        scroll_clip
    };

    let establishes_cb = layout.position != Position::Static
        || layout.transform.is_some()
        || !layout.filters.own.is_empty()
        || !layout.filters.backdrop.is_empty()
        || layout.preserve_3d;
    let (next_cb_node, next_cb_rect) = if layout.is_document() {
        (
            layout.node,
            Rect {
                x: 0.0,
                y: 0.0,
                width: ctx.viewport.width,
                height: ctx.viewport.height,
            },
        )
    } else if establishes_cb {
        let pb = padding_block(layout);
        (
            layout.node,
            Rect {
                x: pb.x + vis_offset.0,
                y: pb.y + vis_offset.1,
                width: pb.width,
                height: pb.height,
            },
        )
    } else {
        (cb_node, cb_rect)
    };

    for (index, child) in layout.children.iter().enumerate() {
        path.push(index);
        collect_anchors_and_targets(
            ctx,
            child,
            path,
            vis_offset,
            child_clip,
            next_cb_node,
            next_cb_rect,
        );
        path.pop();
    }
}

fn anchor_intersect_rect(a: Rect, b: Rect) -> Option<Rect> {
    let x0 = a.x.max(b.x);
    let y0 = a.y.max(b.y);
    let x1 = (a.x + a.width).min(b.x + b.width);
    let y1 = (a.y + a.height).min(b.y + b.height);
    if x1 <= x0 || y1 <= y0 {
        return Some(Rect {
            x: x0,
            y: y0,
            width: 0.0,
            height: 0.0,
        });
    }
    Some(Rect {
        x: x0,
        y: y0,
        width: x1 - x0,
        height: y1 - y0,
    })
}

fn axis_starts(wm: crate::css::WritingMode, rtl: bool) -> (bool, bool) {
    match wm {
        crate::css::WritingMode::HorizontalTb => (!rtl, true),
        crate::css::WritingMode::VerticalRl => (false, !rtl),
        crate::css::WritingMode::VerticalLr => (true, !rtl),
    }
}

fn resolve_anchor_inset_px(
    inset_side: usize,
    side: crate::css::AnchorSide,
    anchor: Rect,
    cb: Rect,
    (cb_wm, cb_rtl): (crate::css::WritingMode, bool),
    (self_wm, self_rtl): (crate::css::WritingMode, bool),
) -> Option<f32> {
    use crate::css::AnchorSide;
    let horizontal = inset_side == 1 || inset_side == 3;
    let (cb_x_low, cb_y_low) = axis_starts(cb_wm, cb_rtl);
    let (self_x_low, self_y_low) = axis_starts(self_wm, self_rtl);
    if horizontal {
        let coord = match side {
            AnchorSide::Top | AnchorSide::Bottom => return None,
            AnchorSide::Left => anchor.x,
            AnchorSide::Right => anchor.x + anchor.width,
            AnchorSide::Inside => {
                if inset_side == 3 {
                    anchor.x
                } else {
                    anchor.x + anchor.width
                }
            }
            AnchorSide::Outside => {
                if inset_side == 3 {
                    anchor.x + anchor.width
                } else {
                    anchor.x
                }
            }
            AnchorSide::Start => {
                if cb_x_low {
                    anchor.x
                } else {
                    anchor.x + anchor.width
                }
            }
            AnchorSide::End => {
                if cb_x_low {
                    anchor.x + anchor.width
                } else {
                    anchor.x
                }
            }
            AnchorSide::SelfStart => {
                if self_x_low {
                    anchor.x
                } else {
                    anchor.x + anchor.width
                }
            }
            AnchorSide::SelfEnd => {
                if self_x_low {
                    anchor.x + anchor.width
                } else {
                    anchor.x
                }
            }
            AnchorSide::Percent(p) => {
                if cb_x_low {
                    anchor.x + p * anchor.width
                } else {
                    anchor.x + anchor.width - p * anchor.width
                }
            }
        };
        Some(if inset_side == 3 {
            coord - cb.x
        } else {
            (cb.x + cb.width) - coord
        })
    } else {
        let coord = match side {
            AnchorSide::Left | AnchorSide::Right => return None,
            AnchorSide::Top => anchor.y,
            AnchorSide::Bottom => anchor.y + anchor.height,
            AnchorSide::Inside => {
                if inset_side == 0 {
                    anchor.y
                } else {
                    anchor.y + anchor.height
                }
            }
            AnchorSide::Outside => {
                if inset_side == 0 {
                    anchor.y + anchor.height
                } else {
                    anchor.y
                }
            }
            AnchorSide::Start => {
                if cb_y_low {
                    anchor.y
                } else {
                    anchor.y + anchor.height
                }
            }
            AnchorSide::End => {
                if cb_y_low {
                    anchor.y + anchor.height
                } else {
                    anchor.y
                }
            }
            AnchorSide::SelfStart => {
                if self_y_low {
                    anchor.y
                } else {
                    anchor.y + anchor.height
                }
            }
            AnchorSide::SelfEnd => {
                if self_y_low {
                    anchor.y + anchor.height
                } else {
                    anchor.y
                }
            }
            AnchorSide::Percent(p) => {
                if cb_y_low {
                    anchor.y + p * anchor.height
                } else {
                    anchor.y + anchor.height - p * anchor.height
                }
            }
        };
        Some(if inset_side == 0 {
            coord - cb.y
        } else {
            (cb.y + cb.height) - coord
        })
    }
}

fn resolve_anchor_size_px(
    default_is_width: bool,
    axis: Option<crate::css::AnchorSizeAxis>,
    anchor: Rect,
    cb_wm: crate::css::WritingMode,
    self_wm: crate::css::WritingMode,
) -> f32 {
    use crate::css::AnchorSizeAxis;
    match axis {
        None => {
            if default_is_width {
                anchor.width
            } else {
                anchor.height
            }
        }
        Some(AnchorSizeAxis::Width) => anchor.width,
        Some(AnchorSizeAxis::Height) => anchor.height,
        Some(AnchorSizeAxis::Inline) => {
            if cb_wm.is_vertical() {
                anchor.height
            } else {
                anchor.width
            }
        }
        Some(AnchorSizeAxis::Block) => {
            if cb_wm.is_vertical() {
                anchor.width
            } else {
                anchor.height
            }
        }
        Some(AnchorSizeAxis::SelfInline) => {
            if self_wm.is_vertical() {
                anchor.height
            } else {
                anchor.width
            }
        }
        Some(AnchorSizeAxis::SelfBlock) => {
            if self_wm.is_vertical() {
                anchor.width
            } else {
                anchor.height
            }
        }
    }
}

fn area_axis_imcb(lines: [f32; 4], span: (u8, u8)) -> (f32, f32) {
    let (i0, i1) = (span.0 as usize, span.1 as usize);
    let raw_start = lines[i0];
    let raw_end = lines[i1];
    if i0 == 0 && raw_start > raw_end {
        (raw_end, 0.0)
    } else if i1 == 3 && raw_end < raw_start {
        (raw_start, 0.0)
    } else {
        (raw_start, (raw_end - raw_start).max(0.0))
    }
}

fn area_default_align(span: (u8, u8)) -> AreaAlign {
    match span {
        (0, 1) | (0, 2) => AreaAlign::End,
        (2, 3) | (1, 3) => AreaAlign::Start,
        _ => AreaAlign::AnchorCenter,
    }
}

#[allow(clippy::too_many_arguments)]
fn resolve_expr_to_length(
    ctx: &mut AnchorPassContext<'_>,
    target: &AnchoredTarget,
    default_anchor: Option<Rect>,
    self_wm: (crate::css::WritingMode, bool),
    expr: &str,
    inset_side: Option<usize>,
    default_is_width: bool,
    cb: Rect,
) -> Option<Length> {
    let substituted = crate::css::substitute_anchor_functions(
        expr,
        inset_side.is_some(),
        &mut |query| match query {
            crate::css::AnchorFnQuery::Side(name, side) => {
                let anchor_rect = match name {
                    Some(explicit) => {
                        find_anchor_index(ctx, target, explicit).map(|i| ctx.anchors[i].rect)?
                    }
                    None => default_anchor?,
                };
                resolve_anchor_inset_px(
                    inset_side?,
                    side,
                    anchor_rect,
                    cb,
                    (target.cb_wm, target.cb_rtl),
                    self_wm,
                )
            }
            crate::css::AnchorFnQuery::Size(name, axis) => {
                let anchor_rect = match name {
                    Some(explicit) => {
                        find_anchor_index(ctx, target, explicit).map(|i| ctx.anchors[i].rect)?
                    }
                    None => default_anchor?,
                };
                Some(resolve_anchor_size_px(
                    default_is_width,
                    axis,
                    anchor_rect,
                    target.cb_wm,
                    self_wm.0,
                ))
            }
        },
    )?;
    crate::css::parse_length(&substituted)
}

fn evaluate_candidate_imcb(
    ctx: &mut AnchorPassContext<'_>,
    target: &AnchoredTarget,
    style: &Style,
    data: &crate::css::AnchorStyleData,
    font_size: f32,
) -> (Rect, Option<Rect>, Option<(AreaAlign, AreaAlign)>, Edges) {
    let default_anchor = match &data.position_anchor {
        crate::css::PositionAnchor::Named(name) => {
            find_anchor_index(ctx, target, name).map(|i| ctx.anchors[i].rect)
        }
        _ => None,
    };
    let resolved_area = data.resolved_area_override.or_else(|| {
        data.position_area
            .map(|area| area.resolve(target.cb_wm, target.cb_rtl, style.writing_mode, style.rtl))
    });
    if let (Some(area), Some(anchor_rect)) = (resolved_area, default_anchor) {
        let cb = target.cb_rect;
        let x_lines = [
            cb.x,
            anchor_rect.x,
            anchor_rect.x + anchor_rect.width,
            cb.x + cb.width,
        ];
        let y_lines = [
            cb.y,
            anchor_rect.y,
            anchor_rect.y + anchor_rect.height,
            cb.y + cb.height,
        ];
        let (mut ix, mut iw) = area_axis_imcb(x_lines, area.x);
        let (mut iy, mut ih) = area_axis_imcb(y_lines, area.y);
        let base_imcb = Rect {
            x: ix,
            y: iy,
            width: iw,
            height: ih,
        };
        let mut resolved_insets = style.inset;
        for (slot, dest) in [
            (0usize, &mut resolved_insets.top),
            (1, &mut resolved_insets.right),
            (2, &mut resolved_insets.bottom),
            (3, &mut resolved_insets.left),
        ] {
            if let Some(expr) = &data.inset_exprs[slot] {
                *dest = resolve_expr_to_length(
                    ctx,
                    target,
                    default_anchor,
                    (style.writing_mode, style.rtl),
                    expr,
                    Some(slot),
                    slot == 1 || slot == 3,
                    base_imcb,
                )
                .unwrap_or(Length::Auto);
            }
        }
        if let Some(l) = resolved_insets.left.resolve(iw, font_size) {
            ix += l;
            iw = (iw - l).max(0.0);
        }
        if let Some(r) = resolved_insets.right.resolve(iw, font_size) {
            iw = (iw - r).max(0.0);
        }
        if let Some(t) = resolved_insets.top.resolve(ih, font_size) {
            iy += t;
            ih = (ih - t).max(0.0);
        }
        if let Some(b) = resolved_insets.bottom.resolve(ih, font_size) {
            ih = (ih - b).max(0.0);
        }
        let imcb = Rect {
            x: ix,
            y: iy,
            width: iw,
            height: ih,
        };
        let align = (area_default_align(area.x), area_default_align(area.y));
        return (imcb, default_anchor, Some(align), Edges::auto());
    }

    let cb = target.cb_rect;
    let mut resolved_insets = style.inset;
    for (slot, dest) in [
        (0usize, &mut resolved_insets.top),
        (1, &mut resolved_insets.right),
        (2, &mut resolved_insets.bottom),
        (3, &mut resolved_insets.left),
    ] {
        if let Some(expr) = &data.inset_exprs[slot] {
            *dest = resolve_expr_to_length(
                ctx,
                target,
                default_anchor,
                (style.writing_mode, style.rtl),
                expr,
                Some(slot),
                slot == 1 || slot == 3,
                cb,
            )
            .unwrap_or(Length::Auto);
        }
    }
    let l = resolved_insets
        .left
        .resolve(cb.width, font_size)
        .unwrap_or(0.0);
    let r = resolved_insets
        .right
        .resolve(cb.width, font_size)
        .unwrap_or(0.0);
    let t = resolved_insets
        .top
        .resolve(cb.height, font_size)
        .unwrap_or(0.0);
    let b = resolved_insets
        .bottom
        .resolve(cb.height, font_size)
        .unwrap_or(0.0);
    let avail = Rect {
        x: cb.x + l,
        y: cb.y + t,
        width: (cb.width - l - r).max(0.0),
        height: (cb.height - t - b).max(0.0),
    };
    (avail, default_anchor, None, resolved_insets)
}

fn align_axis_pos(
    align: AreaAlign,
    imcb_start: f32,
    imcb_size: f32,
    border_size: f32,
    margin_start: f32,
    margin_end: f32,
    anchor_span: Option<(f32, f32)>,
) -> f32 {
    let total = border_size + margin_start + margin_end;
    match align {
        AreaAlign::Start => imcb_start + margin_start,
        AreaAlign::End => imcb_start + imcb_size - border_size - margin_end,
        AreaAlign::Center => imcb_start + (imcb_size - total) * 0.5 + margin_start,
        AreaAlign::AnchorCenter => {
            if let Some((a_start, a_size)) = anchor_span {
                let anchor_center = a_start + a_size * 0.5;
                let desired = anchor_center - total * 0.5;
                let margin_box_start = if total <= imcb_size {
                    desired.clamp(imcb_start, imcb_start + imcb_size - total)
                } else {
                    desired
                };
                margin_box_start + margin_start
            } else {
                imcb_start + (imcb_size - total) * 0.5 + margin_start
            }
        }
    }
}

fn align_from_self(
    explicit: Option<AlignItems>,
    anchor_center: bool,
    margin_start_auto: bool,
    margin_end_auto: bool,
    default: AreaAlign,
) -> AreaAlign {
    if anchor_center {
        return AreaAlign::AnchorCenter;
    }
    if let Some(value) = explicit {
        return match value {
            AlignItems::FlexStart | AlignItems::Baseline => AreaAlign::Start,
            AlignItems::FlexEnd => AreaAlign::End,
            AlignItems::Center => AreaAlign::Center,
            AlignItems::Stretch => default,
        };
    }
    match (margin_start_auto, margin_end_auto) {
        (true, true) => AreaAlign::Center,
        (true, false) => AreaAlign::End,
        (false, true) => AreaAlign::Start,
        (false, false) => default,
    }
}

fn layout_anchor_candidate(
    ctx: &mut AnchorPassContext<'_>,
    target: &AnchoredTarget,
    parent_style: &ParentStyle,
    mut cand_style: Style,
    cand_data: &crate::css::AnchorStyleData,
) -> Option<(LayoutBox, bool, Option<usize>)> {
    let font_size = cand_style
        .font_size
        .resolve(parent_style.font_size, parent_style.font_size)
        .unwrap_or(parent_style.font_size)
        .max(0.0);
    let default_anchor_idx = match &cand_data.position_anchor {
        crate::css::PositionAnchor::Named(name) => find_anchor_index(ctx, target, name),
        _ => None,
    };
    let (imcb, default_anchor, area_align, resolved_insets) =
        evaluate_candidate_imcb(ctx, target, &cand_style, cand_data, font_size);

    let self_wm = (cand_style.writing_mode, cand_style.rtl);
    for (slot, default_is_width, dest) in [
        (0usize, true, &mut cand_style.width),
        (1, false, &mut cand_style.height),
        (2, true, &mut cand_style.min_width),
        (3, true, &mut cand_style.max_width),
        (4, false, &mut cand_style.min_height),
        (5, false, &mut cand_style.max_height),
    ] {
        if let Some(expr) = &cand_data.size_exprs[slot] {
            *dest = resolve_expr_to_length(
                ctx,
                target,
                default_anchor,
                self_wm,
                expr,
                None,
                default_is_width,
                target.cb_rect,
            )
            .unwrap_or(Length::Auto);
        }
    }

    let layout_cb = if area_align.is_some() {
        cand_style.inset = Edges::auto();
        if cand_style.justify_self == Some(AlignItems::Stretch)
            && cand_style.width == Length::Auto
            && cand_style.content_size[0] == ContentSize::None
        {
            cand_style.inset.left = Length::px(0.0);
            cand_style.inset.right = Length::px(0.0);
        }
        if cand_style.align_self == Some(AlignItems::Stretch)
            && cand_style.height == Length::Auto
            && cand_style.content_size[1] == ContentSize::None
        {
            cand_style.inset.top = Length::px(0.0);
            cand_style.inset.bottom = Length::px(0.0);
        }
        ContainingBlock {
            x: imcb.x,
            y: imcb.y,
            width: imcb.width,
            height: imcb.height,
        }
    } else {
        cand_style.inset = resolved_insets;
        ContainingBlock {
            x: target.cb_rect.x,
            y: target.cb_rect.y,
            width: target.cb_rect.width,
            height: target.cb_rect.height,
        }
    };

    let subject = match target.generated {
        Some(pseudo) => Subject {
            document: ctx.document,
            node: target.node,
            generated: Some((pseudo, "")),
        },
        None => Subject::new(ctx.document, target.node),
    };
    let saved_position = cand_style.position;
    if cand_style.position == Position::Fixed {
        // lay out against explicit layout_cb so fixed candidates align in visual coords directly
        cand_style.position = Position::Absolute;
    }
    let mut laid_out = layout_element_fresh(ElementLayoutInput {
        node: subject,
        containing_x: 0.0,
        containing_y: 0.0,
        containing_width: layout_cb.width,
        containing_height: (layout_cb.height > 0.0).then_some(layout_cb.height),
        size_override: (None, None),
        floats: None,
        list_ordinal: 1,
        parent: parent_style.clone(),
        context: LayoutContext {
            viewport: ctx.viewport,
            containing_block: layout_cb,
            mode: LayoutMode::Absolute,
            stylesheet: ctx.stylesheet,
            style_state: ctx.style_state,
            track_viewport: false,
        },
        pre_style: Some((Rc::new(cand_style), true)),
    })?;
    laid_out.position = saved_position;
    flush_child_shifts(&mut laid_out, (0.0, 0.0));

    if let Some((default_x, default_y)) = area_align {
        let eff_x = align_from_self(
            cand_style.justify_self,
            cand_data.justify_self_anchor_center,
            cand_style.margin.left == Length::Auto,
            cand_style.margin.right == Length::Auto,
            default_x,
        );
        let eff_y = align_from_self(
            cand_style.align_self,
            cand_data.align_self_anchor_center,
            cand_style.margin.top == Length::Auto,
            cand_style.margin.bottom == Length::Auto,
            default_y,
        );
        let target_x = align_axis_pos(
            eff_x,
            imcb.x,
            imcb.width,
            laid_out.rect.width,
            laid_out.margin.left,
            laid_out.margin.right,
            default_anchor.map(|r| (r.x, r.width)),
        );
        let target_y = align_axis_pos(
            eff_y,
            imcb.y,
            imcb.height,
            laid_out.rect.height,
            laid_out.margin.top,
            laid_out.margin.bottom,
            default_anchor.map(|r| (r.y, r.height)),
        );
        let (dx, dy) = (target_x - laid_out.rect.x, target_y - laid_out.rect.y);
        translate_layout_box(&mut laid_out, dx, dy);
    } else if let Some(anchor_rect) = default_anchor {
        let mut dx = 0.0;
        let mut dy = 0.0;
        if cand_data.justify_self_anchor_center
            && resolved_insets.left == Length::Auto
            && resolved_insets.right == Length::Auto
        {
            let target_x = align_axis_pos(
                AreaAlign::AnchorCenter,
                target.cb_rect.x,
                target.cb_rect.width,
                laid_out.rect.width,
                laid_out.margin.left,
                laid_out.margin.right,
                Some((anchor_rect.x, anchor_rect.width)),
            );
            dx = target_x - laid_out.rect.x;
        }
        if cand_data.align_self_anchor_center
            && resolved_insets.top == Length::Auto
            && resolved_insets.bottom == Length::Auto
        {
            let target_y = align_axis_pos(
                AreaAlign::AnchorCenter,
                target.cb_rect.y,
                target.cb_rect.height,
                laid_out.rect.height,
                laid_out.margin.top,
                laid_out.margin.bottom,
                Some((anchor_rect.y, anchor_rect.height)),
            );
            dy = target_y - laid_out.rect.y;
        }
        if dx != 0.0 || dy != 0.0 {
            translate_layout_box(&mut laid_out, dx, dy);
        }
    }

    let cb = target.cb_rect;
    let m_left = laid_out.rect.x - laid_out.margin.left;
    let m_top = laid_out.rect.y - laid_out.margin.top;
    let m_right = laid_out.rect.x + laid_out.rect.width + laid_out.margin.right;
    let m_bottom = laid_out.rect.y + laid_out.rect.height + laid_out.margin.bottom;
    let fits = m_left >= cb.x - 0.5
        && m_top >= cb.y - 0.5
        && m_right <= cb.x + cb.width + 0.5
        && m_bottom <= cb.y + cb.height + 0.5;
    Some((laid_out, fits, default_anchor_idx))
}

fn hide_layout_subtree(layout: &mut LayoutBox) {
    layout.visible = false;
    for child in layout.children.iter_mut().map(Rc::make_mut) {
        hide_layout_subtree(child);
    }
}

fn replace_at_path(root: &mut LayoutBox, path: &[usize], replacement: LayoutBox) {
    let Some((&first, rest)) = path.split_first() else {
        *root = replacement;
        return;
    };
    if let Some(slot) = root.children.get_mut(first) {
        if rest.is_empty() {
            *slot = Rc::new(replacement);
        } else {
            replace_at_path(Rc::make_mut(slot), rest, replacement);
        }
        let flags = child_flags(&root.children);
        root.has_child_shift = flags.has_child_shift;
        root.has_sticky = root.position == Position::Sticky || flags.has_sticky;
        root.has_stacking_descendant = flags.has_stacking_descendant;
        root.has_backdrop_filter = !root.filters.backdrop.is_empty() || flags.has_backdrop_filter;
        root.has_blend_descendant = flags.has_blend_descendant;
        root.has_blend_subtree =
            root.mix_blend_mode != crate::css::BlendMode::Normal || flags.has_blend_subtree;
        root.has_auto_visibility = flags.has_auto_visibility;
        root.has_anchor_data |= flags.has_anchor_data;
    }
}

#[cold]
#[inline(never)]
fn resolve_anchor_positioning(
    root: &mut LayoutBox,
    document: &Document,
    stylesheet: &Stylesheet,
    viewport: Size,
    style_state: &StyleState,
    root_font: f32,
) {
    let mut dom_order = HashMap::default();
    collect_dom_order(document, document.root(), &mut dom_order);
    let mut ctx = AnchorPassContext {
        document,
        stylesheet,
        style_state,
        viewport,
        root_font,
        dom_order,
        scopes: HashMap::default(),
        anchors: Vec::new(),
        targets: Vec::new(),
    };
    let viewport_rect = Rect {
        x: 0.0,
        y: 0.0,
        width: viewport.width,
        height: viewport.height,
    };
    let mut path = Vec::new();
    collect_anchors_and_targets(
        &mut ctx,
        root,
        &mut path,
        (0.0, 0.0),
        None,
        document.root(),
        viewport_rect,
    );
    if ctx.targets.is_empty() {
        return;
    }
    ctx.targets.sort_by_key(|target| target.dom_order);

    let targets = std::mem::take(&mut ctx.targets);
    for target in targets {
        let Some((base_style, parent_style)) = style_of_box(
            ctx.document,
            ctx.stylesheet,
            ctx.style_state,
            ctx.root_font,
            target.node,
            target.generated,
        ) else {
            continue;
        };
        let Some(base_handle) = base_style.anchor else {
            continue;
        };
        let base_data = (*base_handle.data()).clone();

        let mut candidates: Vec<(Style, crate::css::AnchorStyleData)> =
            Vec::with_capacity(1 + base_data.try_fallbacks.len());
        candidates.push((base_style, base_data.clone()));

        for fallback in &base_data.try_fallbacks {
            let mut cand_style = base_style;
            let mut cand_data = base_data.clone();
            let valid = match fallback {
                crate::css::PositionTryFallback::Area(area) => {
                    cand_data.position_area = Some(*area);
                    cand_data.resolved_area_override = None;
                    cand_style.anchor = crate::css::intern_anchor_style(cand_data.clone());
                    true
                }
                crate::css::PositionTryFallback::Option { name, tactics } => {
                    let applied = match name {
                        Some(rule_name) => {
                            if ctx
                                .stylesheet
                                .apply_position_try(&mut cand_style, rule_name)
                            {
                                cand_data = cand_style
                                    .anchor
                                    .map(|h| (*h.data()).clone())
                                    .unwrap_or_default();
                                true
                            } else {
                                false
                            }
                        }
                        None => true,
                    };
                    if applied {
                        for &tactic in tactics {
                            crate::css::apply_try_tactic(
                                &mut cand_style,
                                &mut cand_data,
                                tactic,
                                target.cb_wm,
                                target.cb_rtl,
                            );
                        }
                        cand_style.anchor = crate::css::intern_anchor_style(cand_data.clone());
                    }
                    applied
                }
            };
            if valid {
                candidates.push((cand_style, cand_data));
            }
        }

        let order = base_data.try_order;
        let mut ordered_indices: Vec<usize> = (0..candidates.len()).collect();
        if order != crate::css::PositionTryOrder::Normal && candidates.len() > 1 {
            let font_size = base_style
                .font_size
                .resolve(parent_style.font_size, parent_style.font_size)
                .unwrap_or(parent_style.font_size)
                .max(0.0);
            let scores: Vec<f32> = candidates
                .iter()
                .map(|(style, data)| {
                    let (imcb, _, _, _) =
                        evaluate_candidate_imcb(&mut ctx, &target, style, data, font_size);
                    match order {
                        crate::css::PositionTryOrder::Normal => 0.0,
                        crate::css::PositionTryOrder::MostWidth => imcb.width,
                        crate::css::PositionTryOrder::MostHeight => imcb.height,
                        crate::css::PositionTryOrder::MostBlockSize => {
                            if target.cb_wm.is_vertical() {
                                imcb.width
                            } else {
                                imcb.height
                            }
                        }
                        crate::css::PositionTryOrder::MostInlineSize => {
                            if target.cb_wm.is_vertical() {
                                imcb.height
                            } else {
                                imcb.width
                            }
                        }
                    }
                })
                .collect();
            ordered_indices.sort_by(|&a, &b| {
                scores[b]
                    .partial_cmp(&scores[a])
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.cmp(&b))
            });
        }

        let mut base_result: Option<(LayoutBox, bool, Option<usize>)> = None;
        let mut chosen: Option<(LayoutBox, bool, Option<usize>)> = None;
        for idx in ordered_indices {
            let (cand_style, cand_data) = &candidates[idx];
            if let Some(res) =
                layout_anchor_candidate(&mut ctx, &target, &parent_style, *cand_style, cand_data)
            {
                if res.1 {
                    chosen = Some(res);
                    break;
                }
                if idx == 0 {
                    base_result = Some(res);
                }
            }
        }
        let Some((mut final_box, fits, anchor_idx)) = chosen.or_else(|| {
            base_result.or_else(|| {
                let (s, d) = &candidates[0];
                layout_anchor_candidate(&mut ctx, &target, &parent_style, *s, d)
            })
        }) else {
            continue;
        };

        let vis = base_data.visibility;
        let requires_default_anchor = matches!(
            base_data.position_anchor,
            crate::css::PositionAnchor::Named(_)
        ) || base_data.position_area.is_some();
        let hide = (vis.anchors_valid && requires_default_anchor && anchor_idx.is_none())
            || (vis.anchors_visible
                && anchor_idx.is_some_and(|i| !ctx.anchors[i].visible_in_scroll))
            || (vis.no_overflow && !fits);
        if hide {
            hide_layout_subtree(&mut final_box);
        }

        // update chained anchor record with final visual rect before parent offset removal
        let final_vis_rect = final_box.rect;
        if let Some(existing) = ctx
            .anchors
            .iter_mut()
            .find(|record| record.node == target.node && target.generated.is_none())
        {
            existing.rect = final_vis_rect;
        }

        if target.position != Position::Fixed
            && !target.top_layer
            && target.parent_vis_offset != (0.0, 0.0)
        {
            translate_layout_box(
                &mut final_box,
                -target.parent_vis_offset.0,
                -target.parent_vis_offset.1,
            );
        }
        final_box.position = target.position;
        if target.top_layer {
            final_box.top_layer = true;
            final_box.z_index = i32::MAX;
            final_box.creates_stacking_context = true;
        }
        replace_at_path(root, &target.path, final_box);
    }
}

fn layout_document_children(
    document: &Document,
    stylesheet: &Stylesheet,
    viewport: Size,
    style_state: &StyleState,
    root_scroll: (f32, f32),
) -> Vec<Rc<LayoutBox>> {
    let track_viewport = stylesheet.has_auto_content_visibility()
        || document.has_inline_content_visibility()
        || document.has_shadow_roots();
    let _viewport_window = track_viewport.then(|| {
        ViewportWindowGuard::enter(ViewportWindow {
            clip: Rect {
                x: 0.0,
                y: 0.0,
                width: viewport.width,
                height: viewport.height,
            },
            scroll: root_scroll,
        })
    });
    let viewport_block = viewport_block(viewport);
    let mut children = Vec::new();
    let mut cursor_y = 0.0_f32;
    let mut positioned = Vec::new();
    let root_parent = ParentStyle {
        font_size: 16.0,
        color: Color::BLACK,
        weight: FontWeight::NORMAL,
        text: SharedText::default(),
        opacity: 1.0,
    };
    // the document is one formatting context, shared by elements outside any html element
    let root_floats = Rc::new(FloatArea::default());
    for node in document.element_children(document.root()) {
        let node = Subject::new(document, node);
        let before_style = crate::css::moment_reports();
        let style = stylesheet.style_for_rc(node.style_context(&root_parent, style_state));
        let style_momentary = crate::css::moment_reports() != before_style;
        if style.position.is_out_of_flow() {
            positioned.push(node);
            continue;
        }
        if let Some(clear_to) = root_floats.clearance(style.clear) {
            cursor_y = cursor_y.max(clear_to);
        }
        if style.float != Float::None {
            let mut line = InlineLine {
                y: cursor_y,
                used: 0.0,
                height: 0.0,
                left: 0.0,
                right: 0.0,
                band: 1.0,
                strut: LineStrut::Resolved(0.0, 0.0),
                floats: Some(root_floats.clone()),
                decorations: Vec::new(),
                open_inlines: Vec::new(),
                trailing_space: false,
                trailing_space_level: 0,
                rtl: false,
                bidi: None,
                ellipsis: false,
                fragments: Vec::new(),
                placed: Vec::new(),
            };
            place_float(
                InlineElementInput {
                    node,
                    parent: root_parent.clone(),
                    context: InlineContext {
                        font_size: 16.0,
                        line_height: 20.0,
                        color: Color::BLACK,
                        weight: FontWeight::NORMAL,
                        text: InheritedText::default(),
                        opacity: 1.0,
                        content_width: viewport.width,
                        content_x: 0.0,
                        align: TextAlign::Start,
                        raise: 0.0,
                    },
                    stylesheet,
                    style_state,
                    viewport,
                    containing_block: viewport_block,
                    track_viewport,
                },
                &style,
                &mut line,
            );
            children.extend(line.placed.drain(..).map(Rc::new));
            continue;
        }
        if let Some(child_box) = layout_element_rc(ElementLayoutInput {
            node,
            containing_x: 0.0,
            containing_y: cursor_y,
            containing_width: viewport.width,
            containing_height: Some(viewport.height),
            size_override: (None, None),
            floats: Some(root_floats.clone()),
            list_ordinal: 1,
            parent: root_parent.clone(),
            context: LayoutContext {
                viewport,
                containing_block: viewport_block,
                mode: LayoutMode::Flow,
                stylesheet,
                style_state,
                track_viewport,
            },
            pre_style: Some((style, style_momentary)),
        }) {
            cursor_y = child_box.rect.bottom() + child_box.margin.bottom;
            children.push(child_box);
        }
    }
    let positioned_context = PositionedLayoutContext {
        containing_block: viewport_block,
        viewport: viewport_block,
        viewport_size: viewport,
        parent: root_parent.clone(),
        stylesheet,
        style_state,
        track_viewport,
    };
    append_positioned_nodes(&mut children, positioned, positioned_context.clone());
    // the top layer paints over everything, each element over its backdrop, inheriting from
    // where it sits in the tree but not its ancestors' opacity
    let inherited = |node: Option<NodeId>| {
        node.and_then(|node| stylesheet.computed_style(document, node, style_state))
            .map_or_else(
                || root_parent.clone(),
                |(style, font_size)| ParentStyle {
                    font_size,
                    color: style.color,
                    weight: style.font_weight,
                    text: SharedText::of(&inherited_text(&style)),
                    opacity: 1.0,
                },
            )
    };
    for &node in &style_state.top_layer {
        let backdrop = Subject {
            document,
            node,
            generated: Some((PseudoElement::Backdrop, "")),
        };
        let mut layer = Vec::new();
        for (subject, parent) in [
            (backdrop, inherited(Some(node))),
            (
                Subject::new(document, node),
                inherited(document.parent(node)),
            ),
        ] {
            let context = PositionedLayoutContext {
                parent,
                ..positioned_context.clone()
            };
            append_positioned_nodes(&mut layer, vec![subject], context);
        }
        for layout in layer.iter_mut().map(Rc::make_mut) {
            layout.z_index = i32::MAX;
            layout.top_layer = true;
            layout.creates_stacking_context = true;
        }
        children.append(&mut layer);
    }
    children
}

impl LayoutDocument {
    // the body's box, where a page's own content starts
    #[cfg(test)]
    pub(crate) fn body(&self) -> &LayoutBox {
        let mut stack = vec![&self.root];
        while let Some(layout_box) = stack.pop() {
            if layout_box.tag == "body" {
                return layout_box;
            }
            stack.extend(layout_box.children.iter().rev().map(|child| &**child));
        }
        &self.root
    }

    // maps a point inside a text control to a UTF-16 offset in its value
    pub fn control_text_offset_at(&self, x: f32, y: f32) -> Option<(NodeId, usize)> {
        let mut found = None;
        collect_control_at(&self.root, x, y, (0.0, 0.0), &mut found);
        let (node, runs, origin, (x, y)) = found?;
        let mut offset = 0;
        let mut line = None;
        for run in &runs {
            let top = run.y + origin.1;
            let bottom = top + run.font_size.max(1.0);
            if y >= top && y < bottom {
                line = Some((offset, run.clone()));
                break;
            }
            offset += run.text.encode_utf16().count();
        }
        let (base, run) = line.or_else(|| {
            let last = runs.last()?;
            let base = runs[..runs.len() - 1]
                .iter()
                .map(|run| run.text.encode_utf16().count())
                .sum();
            Some((base, last.clone()))
        })?;
        Some((node, base + offset_within_run(&run, x - origin.0)))
    }

    // maps a point over prose to the DOM text node and UTF-16 offset it lands on;
    // a snapping drag resolves points between lines or beside text to the nearest line
    pub fn prose_text_offset_at(&self, x: f32, y: f32, snap: bool) -> Option<(NodeId, usize)> {
        let runs = self
            .prose_runs()
            .into_iter()
            .filter_map(|run| run.local(x, y).map(|point| (run, point)))
            .collect::<Vec<_>>();
        let within_line = |(run, (_, y)): &&(ProseRun, (f32, f32))| {
            *y >= run.run.y && *y < run.run.y + run.line_height()
        };
        let mut line = runs
            .iter()
            .filter(|entry| {
                within_line(entry)
                    && (snap || contains_point(entry.0.box_rect, entry.1.0, entry.1.1))
            })
            .collect::<Vec<_>>();
        if line.is_empty() && snap {
            let nearest = runs
                .iter()
                .min_by(|(left, (_, left_y)), (right, (_, right_y))| {
                    left.vertical_distance(*left_y)
                        .total_cmp(&right.vertical_distance(*right_y))
                })?;
            line = runs
                .iter()
                .filter(|(run, _)| {
                    run.run.y == nearest.0.run.y && run.box_node == nearest.0.box_node
                })
                .collect();
        }
        let (hit, (x, _)) =
            line.into_iter()
                .min_by(|(left, (left_x, _)), (right, (right_x, _))| {
                    left.horizontal_distance(*left_x)
                        .total_cmp(&right.horizontal_distance(*right_x))
                })?;
        let index = offset_within_run(&hit.run, *x);
        Some((hit.node, hit.run.node_offset_at(index)))
    }

    // every painted prose run in tree order, translated to the viewport
    pub(crate) fn prose_runs(&self) -> Vec<ProseRun> {
        let mut runs = Vec::new();
        collect_prose_runs(&self.root, (0.0, 0.0), true, &mut Vec::new(), &mut runs);
        runs
    }

    // every text run in tree order, translated to the viewport, selectable or not
    pub(crate) fn text_runs(&self) -> Vec<ProseRun> {
        let mut runs = Vec::new();
        collect_prose_runs(&self.root, (0.0, 0.0), false, &mut Vec::new(), &mut runs);
        runs
    }
}

// a selected span of one text node; continued spans began in an earlier node,
// so a run's leading space belongs to the selection
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ProseSpan {
    pub(crate) node: NodeId,
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) continued: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct ProseRun {
    pub(crate) node: NodeId,
    pub(crate) box_node: NodeId,
    pub(crate) box_rect: Rect,
    pub(crate) run: TextRun,
    // full transforms of transformed ancestors, outermost first
    pub(crate) transforms: Vec<crate::transform::Matrix>,
}

impl ProseRun {
    // the viewport point in the run's own untransformed space
    fn local(&self, x: f32, y: f32) -> Option<(f32, f32)> {
        self.transforms
            .iter()
            .try_fold((x, y), |(x, y), transform| transform.unmap_point(x, y))
    }
}

impl ProseRun {
    pub(crate) fn line_height(&self) -> f32 {
        self.run.font_size.max(1.0)
    }

    fn vertical_distance(&self, y: f32) -> f32 {
        if y < self.run.y {
            self.run.y - y
        } else {
            (y - (self.run.y + self.line_height())).max(0.0)
        }
    }

    fn horizontal_distance(&self, x: f32) -> f32 {
        if x < self.run.x {
            self.run.x - x
        } else {
            (x - (self.run.x + self.run.width)).max(0.0)
        }
    }
}

fn offset_within_run(run: &TextRun, x: f32) -> usize {
    // boundaries are measured as the run draws, so kerning and ligatures move them too
    let mut offset = 0;
    let mut previous = 0.0;
    let mut prefix = String::new();
    for character in run.text.chars() {
        prefix.push(character);
        let width = measure_text(
            &prefix,
            run.font_stack,
            run.font_size,
            run.font,
            run.letter_spacing,
        );
        if x < run.x + (previous + width) / 2.0 {
            return offset;
        }
        previous = width;
        offset += character.len_utf16();
    }
    offset
}

// a text control under the point: its runs, visual offset and the point in its own space
type ControlHit = (NodeId, Vec<TextRun>, (f32, f32), (f32, f32));

fn collect_control_at(
    layout_box: &LayoutBox,
    x: f32,
    y: f32,
    ancestor_offset: (f32, f32),
    found: &mut Option<ControlHit>,
) {
    let Some((x, y)) = local_point(layout_box, ancestor_offset, x, y) else {
        return;
    };
    let offset = visual_offset_for(layout_box, ancestor_offset);
    let rect = visual_rect_for(layout_box, ancestor_offset);
    let inside = x >= rect.x && x < rect.x + rect.width && y >= rect.y && y < rect.y + rect.height;
    if inside && layout_box.control_value.is_some() && !layout_box.text.is_empty() {
        *found = Some((layout_box.node, layout_box.text.clone(), offset, (x, y)));
    }
    for child in &layout_box.children {
        collect_control_at(child, x, y, offset, found);
    }
}

fn collect_prose_runs(
    layout_box: &LayoutBox,
    ancestor_offset: (f32, f32),
    selectable_only: bool,
    transforms: &mut Vec<crate::transform::Matrix>,
    found: &mut Vec<ProseRun>,
) {
    let offset = visual_offset_for(layout_box, ancestor_offset);
    let box_rect = visual_rect_for(layout_box, ancestor_offset);
    if let Some(transform) = layout_box.transform.as_deref() {
        transforms.push(transform.about(box_rect.x, box_rect.y));
    }
    for run in layout_box
        .text
        .iter()
        .filter(|_| layout_box.selectable || !selectable_only)
    {
        let Some(node) = run.node else {
            continue;
        };
        if run.text.trim().is_empty() {
            continue;
        }
        let mut run = run.clone();
        run.x += offset.0;
        run.y += offset.1;
        found.push(ProseRun {
            node,
            box_node: layout_box.node,
            box_rect,
            run,
            transforms: transforms.clone(),
        });
    }
    for child in &layout_box.children {
        collect_prose_runs(child, offset, selectable_only, transforms, found);
    }
    if layout_box.transform.is_some() {
        transforms.pop();
    }
}

// where a node's box sits in the viewport, as script geometry reads it
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct BoxGeometry {
    // the border box
    pub(crate) rect: Rect,
    // the box around the border box once the transforms on it and above it have moved it,
    // which is what a client rect reports
    pub(crate) client: Rect,
    pub(crate) border: ResolvedEdges,
    pub(crate) position: Position,
    // the border box less any scrollbar, which client sizes start from
    pub(crate) scrollport: Rect,
    pub(crate) scroll_size: Size,
}

impl LayoutDocument {
    // every node's boxes in viewport coordinates and tree order, leaving out generated content
    // the shapes an outer svg element drew, for geometry script asks of what is inside it
    pub(crate) fn svg_scene(&self, root: NodeId) -> Option<Rc<crate::svg::Scene>> {
        let mut pending = vec![&self.root];
        while let Some(layout) = pending.pop() {
            if layout.node == root
                && let Some(scene) = &layout.svg
            {
                return Some(scene.clone());
            }
            pending.extend(layout.children.iter().map(|child| &**child));
        }
        None
    }

    pub(crate) fn find_node_boxes(&self, target: NodeId) -> Vec<BoxGeometry> {
        let mut boxes = Vec::new();
        collect_node_boxes(&self.root, (0.0, 0.0), None, target, &mut boxes);
        boxes
    }

    pub(crate) fn box_index(&self) -> HashMap<NodeId, Vec<BoxGeometry>> {
        let mut index = HashMap::default();
        index_boxes(&self.root, (0.0, 0.0), None, &mut index);
        index
    }

    pub fn paint(&self) -> crate::paint::Canvas {
        crate::paint::paint(self)
    }

    pub fn describe(&self) -> String {
        let mut output = String::with_capacity(4096);
        describe_box(&self.root, 0, &mut output);
        output
    }

    pub fn hit_test(&self, x: f32, y: f32) -> Option<NodeId> {
        hit_test_box(&self.root, x, y, Some(self.root.rect), (0.0, 0.0)).map(|hit| hit.layout.node)
    }

    // lays out and paginates a document under @media print and @page rules
    pub fn paginate(
        document: &Document,
        stylesheet: &Stylesheet,
        default_page: Size,
    ) -> Vec<LayoutDocument> {
        paginate_document(document, stylesheet, default_page)
    }

    // the pointer shape over a point; auto shows a text cursor over text and editable fields
    pub(crate) fn cursor_at(&self, x: f32, y: f32) -> Cursor {
        let Some(hit) = hit_test_box(&self.root, x, y, Some(self.root.rect), (0.0, 0.0)) else {
            return Cursor::Default;
        };
        let layout = hit.layout;
        if layout.cursor != Cursor::Auto {
            return layout.cursor;
        }
        let editable = layout.tag == "textarea"
            || (layout.tag == "input" && layout.control_text_origin.is_some());
        let over_text = layout.text.iter().any(|run| {
            contains_point(
                Rect {
                    x: run.x + hit.offset.0,
                    y: run.y + hit.offset.1,
                    width: run.width,
                    height: run.font_size * 1.25,
                },
                hit.point.0,
                hit.point.1,
            )
        });
        if editable || over_text {
            Cursor::Text
        } else {
            Cursor::Default
        }
    }

    pub(crate) fn scroll_target_at(&self, x: f32, y: f32) -> Option<ScrollTarget> {
        scroll_target_box(&self.root, x, y, Some(self.root.rect), (0.0, 0.0))
    }

    // a node's box when it scrolls, with where in the viewport its content shows
    pub(crate) fn scroll_box(&self, node: NodeId) -> Option<(ScrollTarget, Rect)> {
        find_scroll_box(&self.root, node, (0.0, 0.0))
    }

    // maps a pointer over a scrollbar thumb to the drag state that moves it
    pub(crate) fn thumb_drag_at(&self, x: f32, y: f32) -> Option<ThumbDrag> {
        thumb_drag_box(&self.root, x, y, Some(self.root.rect), (0.0, 0.0))
    }

    // an enabled range input under a pointer press, and where its thumb travels
    pub(crate) fn range_drag_at(&self, x: f32, y: f32) -> Option<RangeDrag> {
        let hit = hit_test_box(&self.root, x, y, Some(self.root.rect), (0.0, 0.0))?;
        range_drag_box(&self.root, hit.layout.node, x, (0.0, 0.0))
    }
}

// a range input being dragged, in viewport coordinates; ancestor transforms are not mapped
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RangeDrag {
    pub(crate) node: NodeId,
    // where the thumb's center sits at the minimum, and how far it travels to the maximum
    pub(crate) start: f32,
    pub(crate) length: f32,
    // the pointer's offset from the thumb's center when the press landed on the thumb, so it
    // does not jump; a press on the track centers the thumb under the pointer
    pub(crate) grab: f32,
    // the value at the press, which change compares against on release
    pub(crate) pressed: String,
}

impl RangeDrag {
    pub(crate) fn fraction(&self, x: f32) -> f64 {
        if self.length > 0.0 {
            f64::from(((x - self.grab - self.start) / self.length).clamp(0.0, 1.0))
        } else {
            0.0
        }
    }
}

fn range_drag_box(
    layout_box: &LayoutBox,
    node: NodeId,
    x: f32,
    ancestor_offset: (f32, f32),
) -> Option<RangeDrag> {
    if layout_box.node == node
        && let Some(ControlPaint::Range {
            fraction,
            disabled: false,
            travel: (start, length),
            thumb,
            ..
        }) = layout_box.control
    {
        let start = visual_rect_for(layout_box, ancestor_offset).x + start + thumb / 2.0;
        let center = start + fraction * length;
        return Some(RangeDrag {
            node,
            start,
            length,
            grab: if (x - center).abs() <= thumb / 2.0 {
                x - center
            } else {
                0.0
            },
            pressed: String::new(),
        });
    }
    let offset = visual_offset_for(layout_box, ancestor_offset);
    layout_box
        .children
        .iter()
        .find_map(|child| range_drag_box(child, node, x, offset))
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ScrollTarget {
    pub(crate) node: NodeId,
    pub(crate) max_x: f32,
    pub(crate) max_y: f32,
    pub(crate) offset: (f32, f32),
}

#[derive(Clone, Debug)]
pub struct ThumbDrag {
    pub(crate) node: NodeId,
    // the stretch the thumb slides along and the thumb's length, in viewport coordinates
    pub track: Rect,
    pub vertical: bool,
    pub thumb_extent: f32,
    // pointer position along the track minus the thumb's own start
    pub grab: f32,
    pub(crate) offset: (f32, f32),
    pub(crate) max_offset: f32,
    // a press off the thumb scrolls by this much instead of dragging: a page of 0.875 of the
    // visible length on the track, or a 40px line on an arrow button
    pub(crate) page: f32,
}

// the classic bar edge draws, and its scrollbar-width: thin version
pub(crate) const SCROLLBAR_THICKNESS: f32 = 15.0;
const THIN_SCROLLBAR_THICKNESS: f32 = 10.0;

// how a scroll container draws its bars
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) enum Scrollbar {
    #[default]
    Native,
    // the platform's bars, narrowed by scrollbar-width: thin and recolored by scrollbar-color
    // as (thumb, track)
    Standard {
        thin: bool,
        colors: Option<(Color, Color)>,
    },
    // the ::-webkit-scrollbar pieces some rule styles, with no arrow buttons
    Styled(Box<ScrollbarParts>),
    Hidden,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ScrollbarParts {
    // the vertical bar's width and the horizontal bar's height
    pub(crate) thickness: (f32, f32),
    pub(crate) bar: Style,
    pub(crate) track: Option<Style>,
    pub(crate) thumb: Option<Style>,
    pub(crate) corner: Option<Style>,
}

impl Scrollbar {
    // blink sizes the platform bars in whole device pixels, rounded half up from their dip width
    fn thickness(&self) -> (f32, f32) {
        match self {
            Self::Native | Self::Standard { thin: false, .. } => {
                let bar = crate::font::round_to_device(SCROLLBAR_THICKNESS);
                (bar, bar)
            }
            Self::Standard { thin: true, .. } => {
                let bar = crate::font::round_to_device(THIN_SCROLLBAR_THICKNESS);
                (bar, bar)
            }
            Self::Styled(parts) => parts.thickness,
            Self::Hidden => (0.0, 0.0),
        }
    }

    // the native thumb is a pill narrower than its bar, centered across it
    pub(crate) fn native_thumb(&self) -> Option<f32> {
        match self {
            Self::Native | Self::Standard { thin: false, .. } => Some(9.0),
            Self::Standard { thin: true, .. } => Some(6.0),
            Self::Styled(_) | Self::Hidden => None,
        }
    }
}

// the standard properties win over ::-webkit-scrollbar, whose parts count only when some rule
// for them matches the element
fn scrollbar_for(
    stylesheet: &Stylesheet,
    (document, node): (&Document, NodeId),
    style: &Style,
    font_size: f32,
    state: &StyleState,
) -> Scrollbar {
    if style.overflow != Overflow::Auto {
        return Scrollbar::Native;
    }
    let matched = |pseudo: PseudoElement| {
        let context = StyleContext {
            document,
            node,
            pseudo: Some(pseudo),
            parent_font_size: font_size,
            parent_color: style.color,
            parent_weight: style.font_weight,
            parent_text: SharedText::of(&inherited_text(style)),
            state,
        };
        (stylesheet.styles_pseudo(pseudo)
            && !stylesheet.declared_values(context.clone()).is_empty())
        .then(|| stylesheet.style_for(context))
    };
    let thin = match style.scrollbar_width {
        ScrollbarWidth::None => return Scrollbar::Hidden,
        ScrollbarWidth::Thin => true,
        ScrollbarWidth::Auto => false,
    };
    if thin || style.scrollbar_color.is_some() {
        return Scrollbar::Standard {
            thin,
            colors: style.scrollbar_color,
        };
    }
    let Some(bar) = matched(PseudoElement::Scrollbar) else {
        return Scrollbar::Native;
    };
    if bar.display == Display::None {
        return Scrollbar::Hidden;
    }
    let size = |length: Length| {
        length
            .resolve(0.0, font_size)
            .map_or(SCROLLBAR_THICKNESS, |size| size.max(0.0))
    };
    Scrollbar::Styled(Box::new(ScrollbarParts {
        thickness: (size(bar.width), size(bar.height)),
        bar,
        track: matched(PseudoElement::ScrollbarTrack),
        thumb: matched(PseudoElement::ScrollbarThumb),
        corner: matched(PseudoElement::ScrollbarCorner),
    }))
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ScrollbarMetrics {
    pub(crate) scrollport: Rect,
    pub(crate) vertical_track: Option<Rect>,
    pub(crate) horizontal_track: Option<Rect>,
}

// the bars sit inside the border, and the scrollport is the border box less them
pub(crate) fn scrollbar_metrics(layout: &LayoutBox) -> ScrollbarMetrics {
    let rect = layout.rect;
    let scroll_container = layout.is_document() || layout.overflow == Overflow::Auto;
    let (thickness_x, thickness_y) = layout.scrollbar.thickness();
    if !scroll_container {
        return ScrollbarMetrics {
            scrollport: rect,
            vertical_track: None,
            horizontal_track: None,
        };
    }
    let [user_x, user_y] = user_scroll_axes(layout);
    let user_x = user_x && thickness_y > 0.0;
    let user_y = user_y && thickness_x > 0.0;
    let mut vertical = user_y && layout.scroll_content.height > rect.height;
    let mut horizontal = user_x
        && layout.scroll_content.width
            > (rect.width - if vertical { thickness_x } else { 0.0 }).max(0.0);
    vertical = user_y
        && layout.scroll_content.height
            > (rect.height - if horizontal { thickness_y } else { 0.0 }).max(0.0);
    horizontal = user_x
        && layout.scroll_content.width
            > (rect.width - if vertical { thickness_x } else { 0.0 }).max(0.0);
    let border = layout.border.widths;
    let inner = Rect {
        x: rect.x + border.left,
        y: rect.y + border.top,
        width: (rect.width - border.left - border.right).max(0.0),
        height: (rect.height - border.top - border.bottom).max(0.0),
    };
    let vertical_width = if vertical || (layout.stable_gutter && user_y) {
        thickness_x.min(inner.width)
    } else {
        0.0
    };
    let horizontal_height = if horizontal {
        thickness_y.min(inner.height)
    } else {
        0.0
    };
    let scrollport = Rect {
        x: rect.x,
        y: rect.y,
        width: (rect.width - vertical_width).max(0.0),
        height: (rect.height - horizontal_height).max(0.0),
    };
    let vertical_track = vertical.then_some(Rect {
        x: inner.x + inner.width - vertical_width,
        y: inner.y,
        width: vertical_width,
        height: (inner.height - horizontal_height).max(0.0),
    });
    let horizontal_track = horizontal.then_some(Rect {
        x: inner.x,
        y: inner.y + inner.height - horizontal_height,
        width: (inner.width - vertical_width).max(0.0),
        height: horizontal_height,
    });
    ScrollbarMetrics {
        scrollport,
        vertical_track,
        horizontal_track,
    }
}

// where a bar's thumb sits: the stretch it slides along, the thumb, and the scroll range it
// maps onto
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ThumbPlacement {
    pub(crate) region: Rect,
    pub(crate) thumb: Rect,
    pub(crate) max_offset: f32,
    // the padding box's visible length along the bar, less the other bar
    pub(crate) visible: f32,
    // the length of the arrow button at each end of a native bar
    pub(crate) button: f32,
}

pub(crate) fn thumb_placement(
    layout: &LayoutBox,
    metrics: &ScrollbarMetrics,
    vertical: bool,
) -> Option<ThumbPlacement> {
    let track = if vertical {
        metrics.vertical_track
    } else {
        metrics.horizontal_track
    }?;
    let border = layout.border.widths;
    let (borders, client, content, offset) = if vertical {
        (
            border.top + border.bottom,
            metrics.scrollport.height,
            layout.scroll_content.height,
            layout.scroll_offset.1,
        )
    } else {
        (
            border.left + border.right,
            metrics.scrollport.width,
            layout.scroll_content.width,
            layout.scroll_offset.0,
        )
    };
    let max_offset = (content - client).max(0.0);
    // the native bar keeps a square arrow button at each end, and its thumb slides between them
    // inset as far as it is from the bar's sides
    let mut button = 0.0;
    let region = match layout.scrollbar.native_thumb() {
        Some(pill) => {
            let thickness = if vertical { track.width } else { track.height };
            let length = if vertical { track.height } else { track.width };
            let inset = ((thickness - pill) / 2.0).max(0.0);
            button = thickness.min(length / 2.0);
            let along = (length - 2.0 * (button + inset)).max(0.0);
            let across = (thickness - 2.0 * inset).max(0.0);
            if vertical {
                Rect {
                    x: track.x + inset,
                    y: track.y + button + inset,
                    width: across,
                    height: along,
                }
            } else {
                Rect {
                    x: track.x + button + inset,
                    y: track.y + inset,
                    width: along,
                    height: across,
                }
            }
        }
        None => track,
    };
    let length = if vertical {
        region.height
    } else {
        region.width
    };
    let visible = (client - borders).max(0.0);
    let scrolled = content - borders;
    let thumb_length = if scrolled > 0.0 {
        (length * (visible / scrolled).clamp(0.0, 1.0))
            .round()
            .max(8.0_f32.min(length))
            .min(length)
    } else {
        length
    };
    let progress = if max_offset > 0.0 {
        (offset / max_offset).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let start = ((length - thumb_length) * progress).round();
    let thumb = if vertical {
        Rect {
            y: region.y + start,
            height: thumb_length,
            ..region
        }
    } else {
        Rect {
            x: region.x + start,
            width: thumb_length,
            ..region
        }
    };
    Some(ThumbPlacement {
        region,
        thumb,
        max_offset,
        visible,
        button,
    })
}

// the axes a user can scroll with a wheel or scrollbar; hidden ones scroll only from script
fn user_scroll_axes(layout: &LayoutBox) -> [bool; 2] {
    if layout.is_document() {
        return [true, true];
    }
    layout.overflow_axes.map(|axis| axis == Overflow::Auto)
}

// how far a user can scroll a box on each axis, zero for boxes that are not scroll containers
pub(crate) fn user_scroll_range(layout: &LayoutBox) -> (f32, f32) {
    if layout.overflow != Overflow::Auto && !layout.is_document() {
        return (0.0, 0.0);
    }
    let scrollport = scrollbar_metrics(layout).scrollport;
    let [user_x, user_y] = user_scroll_axes(layout);
    let range = |user: bool, content: f32, port: f32| match user {
        true => (content - port).max(0.0),
        false => 0.0,
    };
    (
        range(user_x, layout.scroll_content.width, scrollport.width),
        range(user_y, layout.scroll_content.height, scrollport.height),
    )
}

// what an overflow container clips its content to: the padding box, less any scrollbar, on
// the axes that clip
pub(crate) fn overflow_clip_rect(layout: &LayoutBox) -> Rect {
    // the scrollport is the border box less the bars, which sit inside the border
    const UNCLIPPED: f32 = 1.0e9;
    let scrollport = scrollbar_metrics(layout).scrollport;
    let border = layout.border.widths;
    let rect = layout.rect;
    let [clip_x, clip_y] = if layout.is_document() {
        [true, true]
    } else {
        layout.overflow_axes.map(Overflow::clips)
    };
    let (left, right) = if clip_x {
        (
            rect.x + border.left,
            scrollport.x + scrollport.width - border.right,
        )
    } else {
        (-UNCLIPPED, UNCLIPPED)
    };
    let (top, bottom) = if clip_y {
        (
            rect.y + border.top,
            scrollport.y + scrollport.height - border.bottom,
        )
    } else {
        (-UNCLIPPED, UNCLIPPED)
    };
    Rect {
        x: left,
        y: top,
        width: (right - left).max(0.0),
        height: (bottom - top).max(0.0),
    }
}

fn viewport_block(viewport: Size) -> ContainingBlock {
    ContainingBlock {
        x: 0.0,
        y: 0.0,
        width: viewport.width,
        height: viewport.height,
    }
}

#[derive(Clone, Copy, Default)]
struct ResolvedInsets {
    top: Option<f32>,
    right: Option<f32>,
    bottom: Option<f32>,
    left: Option<f32>,
}

fn resolve_insets(edges: Edges, containing: ContainingBlock, font_size: f32) -> ResolvedInsets {
    if edges == Edges::auto() {
        return ResolvedInsets::default();
    }
    ResolvedInsets {
        top: edges.top.resolve(containing.height, font_size),
        right: edges.right.resolve(containing.width, font_size),
        bottom: edges.bottom.resolve(containing.height, font_size),
        left: edges.left.resolve(containing.width, font_size),
    }
}

fn position_layout_box(
    layout: &mut LayoutBox,
    style: &Style,
    mode: LayoutMode,
    containing: ContainingBlock,
    font_size: f32,
) {
    let inset = resolve_insets(style.inset, containing, font_size);
    // with both insets set, auto margins share what the box leaves between them, the start
    // margin taking none of a shortfall inline
    if mode == LayoutMode::Fixed || mode == LayoutMode::Absolute {
        let auto = |length: Length| length == Length::Auto;
        if let (Some(left), Some(right)) = (inset.left, inset.right) {
            let free = containing.width
                - left
                - right
                - layout.rect.width
                - layout.margin.left
                - layout.margin.right;
            match (auto(style.margin.left), auto(style.margin.right)) {
                (true, true) if free < 0.0 => layout.margin.right += free,
                (true, true) => {
                    layout.margin.left += free / 2.0;
                    layout.margin.right += free / 2.0;
                }
                (true, false) => layout.margin.left += free,
                (false, true) => layout.margin.right += free,
                (false, false) => {}
            }
        }
        if let (Some(top), Some(bottom)) = (inset.top, inset.bottom) {
            let free = containing.height
                - top
                - bottom
                - layout.rect.height
                - layout.margin.top
                - layout.margin.bottom;
            match (auto(style.margin.top), auto(style.margin.bottom)) {
                (true, true) => {
                    layout.margin.top += free / 2.0;
                    layout.margin.bottom += free / 2.0;
                }
                (true, false) => layout.margin.top += free,
                (false, true) => layout.margin.bottom += free,
                (false, false) => {}
            }
        }
    }
    let x = if let Some(left) = inset.left {
        containing.x + left + layout.margin.left
    } else if let Some(right) = inset.right {
        containing.x + containing.width - right - layout.rect.width - layout.margin.right
    } else {
        containing.x + layout.margin.left
    };
    let y = if let Some(top) = inset.top {
        containing.y + top + layout.margin.top
    } else if let Some(bottom) = inset.bottom {
        containing.y + containing.height - bottom - layout.rect.height - layout.margin.bottom
    } else {
        containing.y + layout.margin.top
    };
    if mode == LayoutMode::Fixed || mode == LayoutMode::Absolute {
        let offset_x = x - layout.rect.x;
        let offset_y = y - layout.rect.y;
        translate_layout_box(layout, offset_x, offset_y);
    }
}

fn append_positioned_to(
    layout: &mut LayoutBox,
    nodes: Vec<Subject<'_>>,
    context: PositionedLayoutContext<'_>,
) {
    if nodes.is_empty() {
        return;
    }
    let start = layout.children.len();
    append_positioned_nodes(&mut layout.children, nodes, context);
    let shift = layout.child_shift;
    for child in &mut layout.children[start..] {
        if shift != (0.0, 0.0) {
            translate_layout_box(Rc::make_mut(child), -shift.0, -shift.1);
        }
        if child.has_child_shift {
            layout.has_child_shift = true;
        }
        if child.has_sticky {
            layout.has_sticky = true;
        }
        if child.creates_stacking_context
            || child.paints_positioned()
            || child.has_stacking_descendant
        {
            layout.has_stacking_descendant = true;
        }
        if child.has_backdrop_filter {
            layout.has_backdrop_filter = true;
        }
        if child.mix_blend_mode != crate::css::BlendMode::Normal
            || (!child.creates_stacking_context && child.has_blend_descendant)
        {
            layout.has_blend_descendant = true;
        }
        if child.has_blend_subtree {
            layout.has_blend_subtree = true;
        }
        if child.has_auto_visibility {
            layout.has_auto_visibility = true;
        }
        if child.has_anchor_data {
            layout.has_anchor_data = true;
        }
    }
}

fn append_positioned_nodes(
    children: &mut Vec<Rc<LayoutBox>>,
    nodes: Vec<Subject<'_>>,
    context: PositionedLayoutContext<'_>,
) {
    let PositionedLayoutContext {
        containing_block,
        viewport,
        viewport_size,
        parent,
        stylesheet,
        style_state,
        track_viewport,
    } = context;
    for node in nodes {
        let before_style = crate::css::moment_reports();
        let style = stylesheet.style_for_rc(node.style_context(&parent, style_state));
        let style_momentary = crate::css::moment_reports() != before_style;
        let mode = if style.position == Position::Fixed {
            LayoutMode::Fixed
        } else {
            LayoutMode::Absolute
        };
        let block = if mode == LayoutMode::Fixed {
            viewport
        } else {
            containing_block
        };
        if let Some(layout) = layout_element_rc(ElementLayoutInput {
            node,
            containing_x: 0.0,
            containing_y: 0.0,
            containing_width: block.width,
            containing_height: (block.height > 0.0).then_some(block.height),
            size_override: (None, None),
            floats: None,
            list_ordinal: 1,
            parent: parent.clone(),
            context: LayoutContext {
                viewport: viewport_size,
                containing_block: if mode == LayoutMode::Fixed {
                    viewport
                } else {
                    containing_block
                },
                mode,
                stylesheet,
                style_state,
                track_viewport,
            },
            pre_style: Some((style, style_momentary)),
        }) {
            children.push(layout);
        }
    }
}

fn transformed_client_rect(rect: Rect, transform: Option<crate::transform::Matrix>) -> Rect {
    let Some(matrix) = transform else {
        return rect;
    };
    let (right, bottom) = (rect.x + rect.width, rect.y + rect.height);
    let corners = [
        (rect.x, rect.y),
        (right, rect.y),
        (rect.x, bottom),
        (right, bottom),
    ]
    .map(|(x, y)| matrix.map_point(x, y).unwrap_or((x, y)));
    let edge = |pick: fn(f32, f32) -> f32, axis: fn(&(f32, f32)) -> f32| {
        corners.iter().map(axis).reduce(pick).unwrap_or(0.0)
    };
    let (left, top) = (
        edge(f32::min, |point| point.0),
        edge(f32::min, |point| point.1),
    );
    Rect {
        x: left,
        y: top,
        width: edge(f32::max, |point| point.0) - left,
        height: edge(f32::max, |point| point.1) - top,
    }
}

fn collect_node_boxes(
    layout: &LayoutBox,
    ancestor_offset: (f32, f32),
    transform: Option<crate::transform::Matrix>,
    target: NodeId,
    found: &mut Vec<BoxGeometry>,
) {
    let offset = visual_offset_for(layout, ancestor_offset);
    let transform = match (transform, layout.transform.as_deref().copied()) {
        (Some(outer), Some(inner)) => {
            let own = translate_rect(layout.rect, offset);
            Some(outer.multiply(&inner.about(own.x, own.y)))
        }
        (None, Some(inner)) => {
            let own = translate_rect(layout.rect, offset);
            Some(inner.about(own.x, own.y))
        }
        (outer, None) => outer,
    };
    if layout.node == target && !layout.tag.starts_with("::") {
        let own = translate_rect(layout.rect, offset);
        found.push(BoxGeometry {
            rect: own,
            client: transformed_client_rect(own, transform),
            border: layout.border.widths,
            position: layout.position,
            scrollport: translate_rect(scrollbar_metrics(layout).scrollport, offset),
            scroll_size: layout.scroll_content,
        });
    }
    if let Some(scene) = &layout.svg {
        for (node, [left, top, right, bottom]) in &scene.extents {
            if *node != target {
                continue;
            }
            let rect = Rect {
                x: layout.rect.x + offset.0 + left,
                y: layout.rect.y + offset.1 + top,
                width: right - left,
                height: bottom - top,
            };
            found.push(BoxGeometry {
                rect,
                client: transformed_client_rect(rect, transform),
                border: ResolvedEdges::default(),
                position: Position::Static,
                scrollport: rect,
                scroll_size: Size {
                    width: rect.width,
                    height: rect.height,
                },
            });
        }
    }
    for run in &layout.text {
        if run.node != Some(target) {
            continue;
        }
        let rect = Rect {
            x: run.x + offset.0,
            y: run.y + offset.1,
            width: run.width,
            height: run.font_size * 1.25,
        };
        found.push(BoxGeometry {
            rect,
            client: transformed_client_rect(rect, transform),
            border: ResolvedEdges::default(),
            position: Position::Static,
            scrollport: rect,
            scroll_size: Size {
                width: rect.width,
                height: rect.height,
            },
        });
    }
    for child in &layout.children {
        collect_node_boxes(child, offset, transform, target, found);
    }
}

fn index_boxes(
    layout: &LayoutBox,
    ancestor_offset: (f32, f32),
    transform: Option<crate::transform::Matrix>,
    index: &mut HashMap<NodeId, Vec<BoxGeometry>>,
) {
    let offset = visual_offset_for(layout, ancestor_offset);
    let own = translate_rect(layout.rect, offset);
    let transform = match (transform, layout.transform.as_deref().copied()) {
        (Some(outer), Some(inner)) => Some(outer.multiply(&inner.about(own.x, own.y))),
        (outer, inner) => outer.or(inner.map(|inner| inner.about(own.x, own.y))),
    };
    let client = |rect: Rect| {
        let Some(matrix) = transform else {
            return rect;
        };
        let (right, bottom) = (rect.x + rect.width, rect.y + rect.height);
        let corners = [
            (rect.x, rect.y),
            (right, rect.y),
            (rect.x, bottom),
            (right, bottom),
        ]
        .map(|(x, y)| matrix.map_point(x, y).unwrap_or((x, y)));
        let edge = |pick: fn(f32, f32) -> f32, axis: fn(&(f32, f32)) -> f32| {
            corners.iter().map(axis).reduce(pick).unwrap_or(0.0)
        };
        let (left, top) = (
            edge(f32::min, |point| point.0),
            edge(f32::min, |point| point.1),
        );
        Rect {
            x: left,
            y: top,
            width: edge(f32::max, |point| point.0) - left,
            height: edge(f32::max, |point| point.1) - top,
        }
    };
    if !layout.tag.starts_with("::") {
        index.entry(layout.node).or_default().push(BoxGeometry {
            rect: own,
            client: client(own),
            border: layout.border.widths,
            position: layout.position,
            scrollport: translate_rect(scrollbar_metrics(layout).scrollport, offset),
            scroll_size: layout.scroll_content,
        });
    }
    // what an svg draws has no boxes of its own, so its elements are measured by their shapes
    for (node, [left, top, right, bottom]) in layout.svg.iter().flat_map(|scene| &scene.extents) {
        let rect = Rect {
            x: layout.rect.x + offset.0 + left,
            y: layout.rect.y + offset.1 + top,
            width: right - left,
            height: bottom - top,
        };
        index.entry(*node).or_default().push(BoxGeometry {
            rect,
            client: client(rect),
            border: ResolvedEdges::default(),
            position: Position::Static,
            scrollport: rect,
            scroll_size: Size {
                width: rect.width,
                height: rect.height,
            },
        });
    }
    // text nodes are measured by the runs they produced
    for run in &layout.text {
        let Some(node) = run.node else {
            continue;
        };
        let rect = Rect {
            x: run.x + offset.0,
            y: run.y + offset.1,
            width: run.width,
            height: run.font_size * 1.25,
        };
        index.entry(node).or_default().push(BoxGeometry {
            rect,
            client: client(rect),
            border: ResolvedEdges::default(),
            position: Position::Static,
            scrollport: rect,
            scroll_size: Size {
                width: rect.width,
                height: rect.height,
            },
        });
    }
    for child in &layout.children {
        index_boxes(child, offset, transform, index);
    }
}

// the box under a point, with its visual offset and the point in its local space
#[derive(Clone, Copy)]
struct Hit<'a> {
    layout: &'a LayoutBox,
    offset: (f32, f32),
    point: (f32, f32),
}

fn hit_test_box(
    layout: &LayoutBox,
    x: f32,
    y: f32,
    clip: Option<Rect>,
    ancestor_offset: (f32, f32),
) -> Option<Hit<'_>> {
    hit_test_context(layout, x, y, clip, ancestor_offset)
}

fn hit_test_context(
    layout: &LayoutBox,
    x: f32,
    y: f32,
    clip: Option<Rect>,
    ancestor_offset: (f32, f32),
) -> Option<Hit<'_>> {
    if let Some(clip) = clip
        && !contains_point(clip, x, y)
    {
        return None;
    }
    if layout.preserve_3d {
        let planes = collect_3d_planes(layout, ancestor_offset);
        for plane in planes.iter().rev() {
            if plane.backface_hidden && plane.matrix.shows_back() {
                continue;
            }
            let Some((lx, ly)) = plane.matrix.unmap_point(x, y) else {
                continue;
            };
            if plane.own_surface_only {
                let rect = visual_rect_for(plane.layout, plane.ancestor_offset);
                if inside_clip_path(plane.layout, rect, lx, ly)
                    && contains_point(rect, lx, ly)
                    && hit_target(plane.layout, rect, lx, ly)
                {
                    return Some(Hit {
                        layout: plane.layout,
                        offset: visual_offset_for(plane.layout, plane.ancestor_offset),
                        point: (lx, ly),
                    });
                }
            } else if let Some(hit) =
                hit_test_context_in_local(plane.layout, lx, ly, None, plane.ancestor_offset)
            {
                return Some(hit);
            }
        }
        return None;
    }
    // inside a transform the ancestor clip has been applied, and the rest works in local space
    let (x, y) = local_point(layout, ancestor_offset, x, y)?;
    let clip = if layout.transform.is_some() {
        None
    } else {
        clip
    };
    hit_test_context_in_local(layout, x, y, clip, ancestor_offset)
}

fn hit_test_context_in_local(
    layout: &LayoutBox,
    x: f32,
    y: f32,
    clip: Option<Rect>,
    ancestor_offset: (f32, f32),
) -> Option<Hit<'_>> {
    let visual_offset = visual_offset_for(layout, ancestor_offset);
    let rect = visual_rect_for(layout, ancestor_offset);
    if !inside_clip_path(layout, rect, x, y) {
        return None;
    }
    let inside_layout = contains_point(rect, x, y);
    if inside_overflow_corners(layout, rect, x, y) {
        let mut contexts = stacking_context_entries(layout, clip, ancestor_offset);
        contexts.sort_by_key(|entry| (entry.z_index, entry.order));
        for entry in contexts.iter().rev().filter(|entry| entry.z_index >= 0) {
            if !entry_inside_clippers(entry, x, y) {
                continue;
            }
            let hit = if entry.layout.creates_stacking_context {
                hit_test_context(entry.layout, x, y, entry.clip, entry.ancestor_offset)
            } else {
                hit_test_non_context(entry.layout, x, y, entry.clip, entry.ancestor_offset)
            };
            if let Some(path) = hit {
                return Some(path);
            }
        }
        if let Some(path) = hit_test_non_context_children(layout, x, y, clip, visual_offset) {
            return Some(path);
        }
        for entry in contexts.iter().rev().filter(|entry| entry.z_index < 0) {
            if !entry_inside_clippers(entry, x, y) {
                continue;
            }
            if let Some(path) =
                hit_test_context(entry.layout, x, y, entry.clip, entry.ancestor_offset)
            {
                return Some(path);
            }
        }
    }
    (inside_layout && hit_target(layout, rect, x, y)).then_some(Hit {
        layout,
        offset: visual_offset,
        point: (x, y),
    })
}

pub(crate) struct Plane3d<'a> {
    pub(crate) layout: &'a LayoutBox,
    pub(crate) ancestor_offset: (f32, f32),
    pub(crate) matrix: crate::transform::Matrix,
    pub(crate) z_key: i64,
    pub(crate) order: usize,
    pub(crate) own_surface_only: bool,
    pub(crate) backface_hidden: bool,
    pub(crate) opacity: f32,
}

fn box_world_matrix(layout: &LayoutBox, ancestor_offset: (f32, f32)) -> crate::transform::Matrix {
    match layout.transform.as_deref() {
        Some(transform) => {
            let rect = visual_rect_for(layout, ancestor_offset);
            transform.about(rect.x, rect.y)
        }
        None => crate::transform::Matrix::IDENTITY,
    }
}

fn plane_z_key(matrix: &crate::transform::Matrix, rect: Rect) -> Option<i64> {
    let cx = rect.x + rect.width * 0.5;
    let cy = rect.y + rect.height * 0.5;
    let z = if let Some((_, _, pz)) = matrix.map_point_z(cx, cy) {
        pz
    } else {
        let corners = [
            (rect.x, rect.y),
            (rect.x + rect.width, rect.y),
            (rect.x, rect.y + rect.height),
            (rect.x + rect.width, rect.y + rect.height),
        ];
        let mut sum = 0.0_f32;
        let mut count = 0_u32;
        for (x, y) in corners {
            if let Some((_, _, pz)) = matrix.map_point_z(x, y) {
                sum += pz;
                count += 1;
            }
        }
        if count == 0 {
            return None;
        }
        sum / count as f32
    };
    let scaled = (f64::from(z) * 1024.0).round();
    Some(scaled.clamp(i64::MIN as f64 / 2.0, i64::MAX as f64 / 2.0) as i64)
}

fn has_own_surface(layout: &LayoutBox) -> bool {
    layout.visible
        && (layout.background.alpha > 0
            || !layout.backgrounds.is_empty()
            || !layout.border.is_none()
            || !layout.shadows.is_empty()
            || layout.outline.is_some()
            || layout.control.is_some()
            || layout.svg.is_some()
            || !layout.text.is_empty()
            || layout.children.iter().any(|child| child.inline))
}

fn collect_3d_node<'a>(
    layout: &'a LayoutBox,
    ancestor_offset: (f32, f32),
    matrix: crate::transform::Matrix,
    order: &mut usize,
    planes: &mut Vec<Plane3d<'a>>,
) {
    let visual_offset = visual_offset_for(layout, ancestor_offset);
    let ordered = paint_order(&layout.children);
    for &index in &ordered {
        let child = &layout.children[index];
        if child.inline || child.z_index >= 0 {
            continue;
        }
        collect_3d_child(child, visual_offset, matrix, order, planes);
    }
    if has_own_surface(layout) {
        let rect = visual_rect_for(layout, ancestor_offset);
        if let Some(z_key) = plane_z_key(&matrix, rect) {
            let my_order = *order;
            *order += 1;
            planes.push(Plane3d {
                layout,
                ancestor_offset,
                matrix,
                z_key,
                order: my_order,
                own_surface_only: true,
                backface_hidden: layout.backface_hidden,
                opacity: layout.opacity,
            });
        }
    }
    for &index in &ordered {
        let child = &layout.children[index];
        if child.inline || child.z_index < 0 {
            continue;
        }
        collect_3d_child(child, visual_offset, matrix, order, planes);
    }
}

fn collect_3d_child<'a>(
    child: &'a LayoutBox,
    ancestor_offset: (f32, f32),
    parent_matrix: crate::transform::Matrix,
    order: &mut usize,
    planes: &mut Vec<Plane3d<'a>>,
) {
    if child.opacity <= 0.0 {
        return;
    }
    let local = box_world_matrix(child, ancestor_offset);
    let combined = parent_matrix.multiply(&local);
    if child.preserve_3d {
        collect_3d_node(child, ancestor_offset, combined, order, planes);
        return;
    }
    let rect = visual_rect_for(child, ancestor_offset);
    let Some(z_key) = plane_z_key(&combined, rect) else {
        return;
    };
    let my_order = *order;
    *order += 1;
    planes.push(Plane3d {
        layout: child,
        ancestor_offset,
        matrix: combined,
        z_key,
        order: my_order,
        own_surface_only: false,
        backface_hidden: child.backface_hidden,
        opacity: child.opacity,
    });
}

pub(crate) fn collect_3d_planes(
    layout: &LayoutBox,
    ancestor_offset: (f32, f32),
) -> Vec<Plane3d<'_>> {
    let mut planes = Vec::new();
    let mut order = 0;
    let root_matrix = box_world_matrix(layout, ancestor_offset);
    collect_3d_node(
        layout,
        ancestor_offset,
        root_matrix,
        &mut order,
        &mut planes,
    );
    planes.sort_by_key(|plane| (plane.z_key, plane.order));
    planes
}

// a clip-path hides its box and everything in it from the pointer outside the shape
fn inside_clip_path(layout: &LayoutBox, rect: Rect, x: f32, y: f32) -> bool {
    use crate::clip_path::{ClipRegion, polygon_contains};
    match layout.clip_path.as_deref() {
        None => true,
        Some(ClipRegion::Rounded(clip, radii)) => {
            let clip = translate_rect(*clip, (rect.x, rect.y));
            contains_point(clip, x, y) && inside_corners(clip, *radii, x, y)
        }
        Some(ClipRegion::Polygon { even_odd, points }) => {
            polygon_contains(points, *even_odd, (x - rect.x, y - rect.y))
        }
        Some(ClipRegion::Path {
            even_odd,
            offset,
            segments,
        }) => crate::svg::path_contains(
            segments,
            *even_odd,
            (x - rect.x - offset.0, y - rect.y - offset.1),
        ),
    }
}

fn hit_target(layout: &LayoutBox, rect: Rect, x: f32, y: f32) -> bool {
    !layout.is_document()
        && layout.visible
        && layout.pointer_events
        && inside_corners(rect, layout.radii, x, y)
}

// whether a point inside a box's rectangle is also inside its rounded corners
fn inside_corners(rect: Rect, radii: CornerRadii, x: f32, y: f32) -> bool {
    let right = x > rect.x + rect.width / 2.0;
    let bottom = y > rect.y + rect.height / 2.0;
    let corner = match (right, bottom) {
        (false, false) => 0,
        (true, false) => 1,
        (true, true) => 2,
        (false, true) => 3,
    };
    let (radius_x, radius_y) = radii[corner];
    if radius_x <= 0.0 || radius_y <= 0.0 {
        return true;
    }
    let along_x = if right {
        x - (rect.x + rect.width - radius_x)
    } else {
        rect.x + radius_x - x
    };
    let along_y = if bottom {
        y - (rect.y + rect.height - radius_y)
    } else {
        rect.y + radius_y - y
    };
    along_x <= 0.0
        || along_y <= 0.0
        || (along_x / radius_x).powi(2) + (along_y / radius_y).powi(2) <= 1.0
}

fn inset_corner_radii(radii: CornerRadii, border: ResolvedEdges) -> CornerRadii {
    [
        (
            (radii[0].0 - border.left).max(0.0),
            (radii[0].1 - border.top).max(0.0),
        ),
        (
            (radii[1].0 - border.right).max(0.0),
            (radii[1].1 - border.top).max(0.0),
        ),
        (
            (radii[2].0 - border.right).max(0.0),
            (radii[2].1 - border.bottom).max(0.0),
        ),
        (
            (radii[3].0 - border.left).max(0.0),
            (radii[3].1 - border.bottom).max(0.0),
        ),
    ]
}

// whether a point falls inside a clipping box's rounded padding-box curve
fn inside_overflow_corners(layout: &LayoutBox, rect: Rect, x: f32, y: f32) -> bool {
    if !layout.overflow_axes.iter().all(|axis| axis.clips())
        || !layout.radii.iter().any(|&(rx, ry)| rx > 0.0 && ry > 0.0)
    {
        return true;
    }
    let border = layout.border.widths;
    let padding_rect = Rect {
        x: rect.x + border.left,
        y: rect.y + border.top,
        width: (rect.width - border.left - border.right).max(0.0),
        height: (rect.height - border.top - border.bottom).max(0.0),
    };
    contains_point(padding_rect, x, y)
        && inside_corners(padding_rect, inset_corner_radii(layout.radii, border), x, y)
}

fn entry_inside_clippers(entry: &StackingContextEntry<'_>, x: f32, y: f32) -> bool {
    entry.clippers.iter().all(|&(clipper, offset)| {
        inside_overflow_corners(clipper, visual_rect_for(clipper, offset), x, y)
    })
}

fn hit_test_non_context_children(
    layout: &LayoutBox,
    x: f32,
    y: f32,
    clip: Option<Rect>,
    visual_offset: (f32, f32),
) -> Option<Hit<'_>> {
    let child_clip = stacking_child_clip(layout, clip, visual_offset);
    for index in paint_order(&layout.children).into_iter().rev() {
        let child = &layout.children[index];
        if child.creates_stacking_context || child.paints_positioned() {
            continue;
        }
        if let Some(path) = hit_test_non_context(child, x, y, child_clip, visual_offset) {
            return Some(path);
        }
    }
    None
}

fn hit_test_non_context(
    layout: &LayoutBox,
    x: f32,
    y: f32,
    clip: Option<Rect>,
    ancestor_offset: (f32, f32),
) -> Option<Hit<'_>> {
    if let Some(clip) = clip
        && !contains_point(clip, x, y)
    {
        return None;
    }
    let visual_offset = visual_offset_for(layout, ancestor_offset);
    let rect = visual_rect_for(layout, ancestor_offset);
    if inside_overflow_corners(layout, rect, x, y)
        && let Some(path) = hit_test_non_context_children(layout, x, y, clip, visual_offset)
    {
        return Some(path);
    }
    (contains_point(rect, x, y) && hit_target(layout, rect, x, y)).then_some(Hit {
        layout,
        offset: visual_offset,
        point: (x, y),
    })
}

pub(crate) struct StackingContextEntry<'a> {
    pub(crate) layout: &'a LayoutBox,
    pub(crate) clip: Option<Rect>,
    // clipping boxes between the context and its stacking ancestor, with their ancestor
    // offsets, so their rounded corners still cut the context
    pub(crate) clippers: Vec<(&'a LayoutBox, (f32, f32))>,
    pub(crate) ancestor_offset: (f32, f32),
    pub(crate) z_index: i32,
    pub(crate) order: usize,
}

pub(crate) fn stacking_context_entries(
    layout: &LayoutBox,
    clip: Option<Rect>,
    ancestor_offset: (f32, f32),
) -> Vec<StackingContextEntry<'_>> {
    let mut entries = Vec::new();
    let mut order = 0;
    let mut clippers = Vec::new();
    collect_stacking_contexts(
        layout,
        clip,
        ancestor_offset,
        &mut order,
        &mut clippers,
        &mut entries,
    );
    entries
}

fn collect_stacking_contexts<'a>(
    layout: &'a LayoutBox,
    clip: Option<Rect>,
    ancestor_offset: (f32, f32),
    order: &mut usize,
    clippers: &mut Vec<(&'a LayoutBox, (f32, f32))>,
    entries: &mut Vec<StackingContextEntry<'a>>,
) {
    if !layout.has_stacking_descendant {
        return;
    }
    let visual_offset = visual_offset_for(layout, ancestor_offset);
    let child_clip = stacking_child_clip(layout, clip, visual_offset);
    for_each_paint_order(&layout.children, |index| {
        let child = &layout.children[index];
        let child_order = *order;
        *order += 1;
        // a positioned box that makes no context of its own still paints with the contexts
        // at level zero, in tree order, over the content in flow; the contexts inside it
        // stay entries of this context
        if child.creates_stacking_context || child.paints_positioned() {
            entries.push(StackingContextEntry {
                layout: child,
                clip: child_clip,
                clippers: clippers.clone(),
                ancestor_offset: visual_offset,
                z_index: child.z_index,
                order: child_order,
            });
        }
        if !child.creates_stacking_context && child.has_stacking_descendant {
            let clips = child.overflow.clips();
            if clips {
                clippers.push((child, visual_offset));
            }
            collect_stacking_contexts(child, child_clip, visual_offset, order, clippers, entries);
            if clips {
                clippers.pop();
            }
        }
    });
}

fn stacking_child_clip(
    layout: &LayoutBox,
    clip: Option<Rect>,
    visual_offset: (f32, f32),
) -> Option<Rect> {
    if layout.overflow.clips() || layout.is_document() {
        // a clip that leaves nothing still clips, where none would let the children paint anywhere
        Some(
            intersect_rect(
                clip,
                translate_rect(overflow_clip_rect(layout), visual_offset),
            )
            .unwrap_or_default(),
        )
    } else {
        clip
    }
}

impl LayoutBox {
    // whether the box paints in its stacking context's positioned layer without being a
    // context itself; an inline box paints with its line
    pub(crate) fn paints_positioned(&self) -> bool {
        self.position != Position::Static && !self.creates_stacking_context && !self.inline
    }
}

#[derive(Clone, Copy, Default)]
struct ChildFlags {
    has_child_shift: bool,
    has_sticky: bool,
    has_stacking_descendant: bool,
    has_backdrop_filter: bool,
    has_blend_descendant: bool,
    has_blend_subtree: bool,
    has_auto_visibility: bool,
    has_anchor_data: bool,
}

#[inline]
fn child_flags(children: &[Rc<LayoutBox>]) -> ChildFlags {
    let mut flags = ChildFlags::default();
    for child in children {
        flags.has_child_shift |= child.has_child_shift;
        flags.has_sticky |= child.has_sticky;
        flags.has_stacking_descendant |= child.creates_stacking_context
            || child.paints_positioned()
            || child.has_stacking_descendant;
        flags.has_backdrop_filter |= child.has_backdrop_filter;
        flags.has_blend_descendant |= child.mix_blend_mode != crate::css::BlendMode::Normal
            || (!child.creates_stacking_context && child.has_blend_descendant);
        flags.has_blend_subtree |= child.has_blend_subtree;
        flags.has_auto_visibility |= child.has_auto_visibility;
        flags.has_anchor_data |= child.has_anchor_data;
    }
    flags
}

pub(crate) fn paint_order(children: &[Rc<LayoutBox>]) -> Vec<usize> {
    let mut order = (0..children.len()).collect::<Vec<_>>();
    order.sort_by_key(|index| (children[*index].z_index, children[*index].floated, *index));
    order
}

#[inline]
pub(crate) fn for_each_paint_order(children: &[Rc<LayoutBox>], mut visit: impl FnMut(usize)) {
    if children.len() <= 1
        || children
            .windows(2)
            .all(|pair| (pair[0].z_index, pair[0].floated) <= (pair[1].z_index, pair[1].floated))
    {
        for index in 0..children.len() {
            visit(index);
        }
        return;
    }
    for index in paint_order(children) {
        visit(index);
    }
}

// maps a point into a transformed box's untransformed space; None when the point misses
// the projected plane or the box shows a hidden back face
fn local_point(
    layout: &LayoutBox,
    ancestor_offset: (f32, f32),
    x: f32,
    y: f32,
) -> Option<(f32, f32)> {
    let Some(transform) = layout.transform.as_deref().copied() else {
        return Some((x, y));
    };
    let rect = visual_rect_for(layout, ancestor_offset);
    let full = transform.about(rect.x, rect.y);
    if layout.backface_hidden && full.shows_back() {
        return None;
    }
    full.unmap_point(x, y)
}

pub(crate) fn visual_offset_for(layout: &LayoutBox, ancestor_offset: (f32, f32)) -> (f32, f32) {
    if layout.position == Position::Fixed {
        layout.visual_offset
    } else {
        (
            ancestor_offset.0 + layout.visual_offset.0,
            ancestor_offset.1 + layout.visual_offset.1,
        )
    }
}

pub(crate) fn visual_rect_for(layout: &LayoutBox, ancestor_offset: (f32, f32)) -> Rect {
    let offset = visual_offset_for(layout, ancestor_offset);
    translate_rect(layout.rect, offset)
}

pub(crate) fn translate_rect(rect: Rect, offset: (f32, f32)) -> Rect {
    Rect {
        x: rect.x + offset.0,
        y: rect.y + offset.1,
        ..rect
    }
}

fn scroll_target_box(
    layout: &LayoutBox,
    x: f32,
    y: f32,
    clip: Option<Rect>,
    ancestor_offset: (f32, f32),
) -> Option<ScrollTarget> {
    if let Some(clip) = clip
        && !contains_point(clip, x, y)
    {
        return None;
    }
    let (x, y) = local_point(layout, ancestor_offset, x, y)?;
    let clip = if layout.transform.is_some() {
        None
    } else {
        clip
    };
    let visual_offset = visual_offset_for(layout, ancestor_offset);
    let rect = visual_rect_for(layout, ancestor_offset);
    if !inside_clip_path(layout, rect, x, y) {
        return None;
    }
    let inside_layout = contains_point(rect, x, y) && inside_corners(rect, layout.radii, x, y);
    if inside_overflow_corners(layout, rect, x, y) {
        let child_clip = if layout.overflow.clips() || layout.is_document() {
            intersect_rect(
                clip,
                translate_rect(overflow_clip_rect(layout), visual_offset),
            )
        } else {
            clip
        };
        for index in paint_order(&layout.children).into_iter().rev() {
            if let Some(target) =
                scroll_target_box(&layout.children[index], x, y, child_clip, visual_offset)
            {
                return Some(target);
            }
        }
    }
    if inside_layout {
        let (max_x, max_y) = user_scroll_range(layout);
        if max_x > 0.0 || max_y > 0.0 {
            return Some(ScrollTarget {
                node: layout.node,
                max_x,
                max_y,
                offset: layout.scroll_offset,
            });
        }
    }
    None
}

fn find_scroll_box(
    layout: &LayoutBox,
    node: NodeId,
    ancestor_offset: (f32, f32),
) -> Option<(ScrollTarget, Rect)> {
    let visual_offset = visual_offset_for(layout, ancestor_offset);
    if layout.node == node {
        let (max_x, max_y) = user_scroll_range(layout);
        if max_x > 0.0 || max_y > 0.0 {
            let target = ScrollTarget {
                node,
                max_x,
                max_y,
                offset: layout.scroll_offset,
            };
            return Some((
                target,
                translate_rect(overflow_clip_rect(layout), visual_offset),
            ));
        }
    }
    layout
        .children
        .iter()
        .find_map(|child| find_scroll_box(child, node, visual_offset))
}

fn contains_point(rect: Rect, x: f32, y: f32) -> bool {
    x >= rect.x && y >= rect.y && x < rect.x + rect.width && y < rect.y + rect.height
}

fn thumb_drag_box(
    layout_box: &LayoutBox,
    x: f32,
    y: f32,
    clip: Option<Rect>,
    ancestor_offset: (f32, f32),
) -> Option<ThumbDrag> {
    if let Some(clip) = clip
        && !contains_point(clip, x, y)
    {
        return None;
    }
    let (x, y) = local_point(layout_box, ancestor_offset, x, y)?;
    let clip = if layout_box.transform.is_some() {
        None
    } else {
        clip
    };
    let visual_offset = visual_offset_for(layout_box, ancestor_offset);
    let rect = visual_rect_for(layout_box, ancestor_offset);
    if inside_overflow_corners(layout_box, rect, x, y) {
        let child_clip = if layout_box.overflow.clips() || layout_box.is_document() {
            intersect_rect(
                clip,
                translate_rect(overflow_clip_rect(layout_box), visual_offset),
            )
        } else {
            clip
        };
        for child in &layout_box.children {
            if let Some(target) = thumb_drag_box(child, x, y, child_clip, visual_offset) {
                return Some(target);
            }
        }
    }
    let metrics = scrollbar_metrics(layout_box);
    for (track_rect, vertical) in [
        (metrics.vertical_track, true),
        (metrics.horizontal_track, false),
    ] {
        let Some(track) = track_rect else { continue };
        let track = translate_rect(track, visual_offset);
        if !contains_point(track, x, y) {
            continue;
        }
        let Some(placement) = thumb_placement(layout_box, &metrics, vertical) else {
            continue;
        };
        let region = translate_rect(placement.region, visual_offset);
        let thumb = translate_rect(placement.thumb, visual_offset);
        let pointer = if vertical { y } else { x };
        let (thumb_start, thumb_extent) = if vertical {
            (thumb.y, thumb.height)
        } else {
            (thumb.x, thumb.width)
        };
        let (track_start, track_end) = if vertical {
            (track.y, track.y + track.height)
        } else {
            (track.x, track.x + track.width)
        };
        let page = if pointer < track_start + placement.button {
            -40.0
        } else if pointer >= track_end - placement.button {
            40.0
        } else if pointer < thumb_start {
            -0.875 * placement.visible
        } else if pointer >= thumb_start + thumb_extent {
            0.875 * placement.visible
        } else {
            0.0
        };
        return Some(ThumbDrag {
            node: layout_box.node,
            track: region,
            vertical,
            thumb_extent,
            // where the pointer sits inside the thumb, kept through the drag
            grab: pointer - thumb_start,
            offset: layout_box.scroll_offset,
            max_offset: placement.max_offset,
            page,
        });
    }
    None
}

fn intersect_rect(parent: Option<Rect>, rect: Rect) -> Option<Rect> {
    if rect.width <= 0.0 || rect.height <= 0.0 {
        return None;
    }
    let Some(parent) = parent else {
        return Some(rect);
    };
    let left = parent.x.max(rect.x);
    let top = parent.y.max(rect.y);
    let right = (parent.x + parent.width).min(rect.x + rect.width);
    let bottom = (parent.y + parent.height).min(rect.y + rect.height);
    (right > left && bottom > top).then_some(Rect {
        x: left,
        y: top,
        width: right - left,
        height: bottom - top,
    })
}

// sentinel bit pattern for dimensions a cached box layout does not read
const ANY_DIM: u32 = u32::MAX;

// everything an element's layout is decided by besides the document, stylesheet and state,
// compared bit for bit
#[derive(Clone, PartialEq)]
struct BoxInputs {
    numbers: [u32; 11],
    heights: (Option<u32>, Option<u32>, Option<u32>),
    list_ordinal: i32,
    color: Color,
    weight: FontWeight,
    text: SharedText,
    mode: LayoutMode,
    zero_font: (crate::font::FontStack, crate::font::FontStyle),
    environment: crate::css::LayoutEnvironment,
    // laid out inside a block formatting context's float area, which it found empty
    among_floats: bool,
}

impl BoxInputs {
    fn matches_query(&self, query: &Self) -> bool {
        (self.heights.0 == query.heights.0 || self.heights.0 == Some(ANY_DIM))
            && self.heights.1 == query.heights.1
            && self.heights.2 == query.heights.2
            && (self.numbers[2] == query.numbers[2] || self.numbers[2] == ANY_DIM)
            && self.numbers[..2] == query.numbers[..2]
            && self.numbers[3..] == query.numbers[3..]
            && self.list_ordinal == query.list_ordinal
            && self.color == query.color
            && self.weight == query.weight
            && self.text == query.text
            && self.mode == query.mode
            && self.zero_font == query.zero_font
            && self.environment == query.environment
            && self.among_floats == query.among_floats
    }
}

// an answer worked out for a node under some inputs: a box or an intrinsic width
struct Kept<Inputs, Answer> {
    inputs: Inputs,
    answer: Answer,
    // the pass it was last worked out or asked for in
    pass: u64,
    // how many passes had worked something out by then
    used: u64,
    // the document's change stamp it was worked out at
    stamp: u64,
    // it sampled motion or sized a query container, so it stands in its own pass only
    momentary: bool,
    // it drew an element it looked up by id, which can lie anywhere in the document
    refers: bool,
}

type KeptMap<Key, Inputs, Answer> = HashMap<Key, Vec<Kept<Inputs, Answer>>>;

// what every kept answer was worked out under besides its own inputs and the nodes it read
#[derive(PartialEq)]
struct KeptUnder {
    stylesheet: u64,
    document: u64,
    // a change to the sheets, unlike one to an element, leaves no node written
    rules_version: u64,
    fonts: (*const crate::font::FontSet, u64),
    scale: u32,
    // without the clock, which only motion reads, the custom properties, which follow from
    // the rest, and the hovered element, which is followed apart
    state: StyleState,
}

// the boxes and intrinsic widths worked out by the layout in progress and, where they can
// stand in a later one, by the layout before it. within a layout a flex or grid container
// lays an item out to measure it and again to place it, and nesting multiplies that. from
// one layout to the next an answer stands while nothing in its node's subtree and no
// ancestor of the node has been written, so a frame that moves one thing lays out the chain
// above it and takes the rest as it was
#[derive(Clone)]
struct SharedColumns(Rc<[u32]>);

impl PartialEq for SharedColumns {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0) || *self.0 == *other.0
    }
}

// inputs that determine a single non-spanning table row's final box
#[derive(Clone, PartialEq)]
struct TableRowInputs {
    numbers: [u32; 13],
    columns: SharedColumns,
    color: Color,
    weight: FontWeight,
    text: SharedText,
    zero_font: (crate::font::FontStack, crate::font::FontStyle),
    environment: crate::css::LayoutEnvironment,
}

impl TableRowInputs {
    fn matches_meta(
        &self,
        font_size_bits: u32,
        parent: &ParentStyle,
        zero_font: (crate::font::FontStack, crate::font::FontStyle),
        environment: crate::css::LayoutEnvironment,
    ) -> bool {
        self.numbers[5] == font_size_bits
            && self.color == parent.color
            && self.weight == parent.weight
            && self.text == parent.text
            && self.zero_font == zero_font
            && self.environment == environment
    }
}

// phase 1 cell scan metadata cached alongside a table row box for fixed-layout tables
#[derive(Clone, Copy, Debug, PartialEq)]
struct TableRowMeta {
    columns: usize,
    all_border_max: [f32; 4],
    cell_border_tb: [f32; 2],
    has_rowspan: bool,
    has_hidden_border: bool,
}

#[derive(Clone)]
struct KeptTableRow {
    layout: Rc<LayoutBox>,
    meta: TableRowMeta,
}

// inputs that determine a single non-spanning table row's phase 1 metadata and cell widths
#[derive(Clone, PartialEq)]
struct TableAutoRowInputs {
    containing_width: u32,
    font_size: u32,
    color: Color,
    weight: FontWeight,
    text: SharedText,
    zero_font: (crate::font::FontStack, crate::font::FontStyle),
    environment: crate::css::LayoutEnvironment,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct TableAutoCellMeta {
    column: usize,
    columns: usize,
    min_width: f32,
    max_width: f32,
    percent_share: f32,
    has_explicit_width: bool,
}

#[derive(Clone, Debug, PartialEq)]
struct TableAutoRowMeta {
    meta: TableRowMeta,
    cells: Rc<[TableAutoCellMeta]>,
    reads_percent: bool,
}

#[derive(Default)]
struct KeptAnswers {
    // none where no answer outlives its pass; the font set is held so its address stays its
    under: Option<(KeptUnder, Rc<crate::font::FontSet>)>,
    hovered: Option<NodeId>,
    passes: u64,
    // the number of the pass in progress and the document's change stamp at its start
    pass: Option<(u64, u64)>,
    // the change stamp at the start of the last pass
    since: u64,
    // how many passes have worked an answer out, and whether the one in progress has
    works: u64,
    worked: bool,
    boxes: KeptMap<(NodeId, Option<PseudoElement>), BoxInputs, Option<Rc<LayoutBox>>>,
    // each width with whether it read the width it was measured within, through a percentage
    widths: KeptMap<IntrinsicKey, IntrinsicInputs, (f32, bool)>,
    table_rows: KeptMap<NodeId, TableRowInputs, KeptTableRow>,
    table_auto_rows: KeptMap<NodeId, TableAutoRowInputs, TableAutoRowMeta>,
}

thread_local! {
    static KEPT: std::cell::RefCell<KeptAnswers> = std::cell::RefCell::default();
}

// the answer kept for the inputs when it is from this pass or still stands, and whether it
// came from an earlier pass
fn kept_answer<Key: Eq + std::hash::Hash, Inputs: PartialEq, Answer: Clone>(
    map: &mut KeptMap<Key, Inputs, Answer>,
    (key, inputs): (&Key, &Inputs),
    (pass, works): (u64, u64),
    stands: impl FnOnce(u64) -> bool,
) -> Option<(Answer, bool)> {
    let kept = map
        .get_mut(key)?
        .iter_mut()
        .find(|kept| kept.inputs == *inputs)?;
    // an answer for one moment only is dropped when its pass ends, so none comes from earlier
    let earlier = kept.pass != pass;
    if earlier && !stands(kept.stamp) {
        crate::profile::count("kept: answer written since");
        return None;
    }
    if earlier {
        crate::profile::count("kept: answer taken");
    }
    kept.pass = pass;
    kept.used = works;
    if kept.refers {
        crate::svg::note_reference_read();
    }
    Some((kept.answer.clone(), earlier))
}

fn keep_answer<Key: Eq + std::hash::Hash, Inputs: PartialEq, Answer>(
    map: &mut KeptMap<Key, Inputs, Answer>,
    key: Key,
    answer: Kept<Inputs, Answer>,
) {
    // a node keeps one answer or a few, so its list grows one at a time instead of by four
    let answers = map.entry(key).or_insert_with(|| Vec::with_capacity(1));
    match answers.iter_mut().find(|kept| kept.inputs == answer.inputs) {
        Some(kept) => *kept = answer,
        None => {
            answers.reserve_exact(1);
            answers.push(answer);
        }
    }
}

struct KeptPass {
    // the answers of the layout this one runs inside of
    outer: Option<KeptAnswers>,
}

impl Drop for KeptPass {
    fn drop(&mut self) {
        KEPT.with(|kept| {
            let mut kept = kept.borrow_mut();
            if let Some(outer) = self.outer.take() {
                *kept = outer;
                return;
            }
            if kept.pass.take().is_none() {
                return;
            }
            if kept.under.is_none() {
                kept.boxes.clear();
                kept.widths.clear();
                kept.table_rows.clear();
                kept.table_auto_rows.clear();
                return;
            }
            // each kept box holds its whole subtree, so only what recent work used stays: the
            // boxes beside the chain that changed, and not the ones inside them. a pass that
            // works nothing out takes the root box whole and uses nothing else; a page can
            // make several of those between two changes, as a script measures and a frame
            // lays out, so they age nothing, and an answer goes once two passes that did
            // work something out have not asked for it
            if std::mem::take(&mut kept.worked) {
                kept.works += 1;
            }
            let works = kept.works;
            fn prune<Key, Inputs, Answer>(map: &mut KeptMap<Key, Inputs, Answer>, works: u64) {
                map.retain(|_, answers| {
                    answers.retain(|kept| kept.used + 2 >= works && !kept.momentary);
                    !answers.is_empty()
                });
            }
            prune(&mut kept.boxes, works);
            prune(&mut kept.widths, works);
            prune(&mut kept.table_rows, works);
            prune(&mut kept.table_auto_rows, works);
        });
    }
}

// the document, stylesheet and state must stay unchanged while the guard lives
fn keep_answers(document: &Document, stylesheet: &Stylesheet, state: &StyleState) -> KeptPass {
    KEPT.with(|kept| {
        let mut kept = kept.borrow_mut();
        // a layout inside another has its own document, so the outer answers step aside
        let outer = kept.pass.is_some().then(|| std::mem::take(&mut *kept));
        // a shadow tree is written without its host hearing of it, and a query container's
        // size is an answer the pass itself has to write down
        let lasting = outer.is_none()
            && !document.has_shadow_roots()
            && stylesheet.follows_versions()
            && !stylesheet.has_container_queries()
            && !crate::css::is_print_media()
            && !stylesheet.has_css_counters();
        let fonts = crate::font::active_fonts();
        let under = lasting.then(|| KeptUnder {
            stylesheet: stylesheet.identity(),
            document: document.identity(),
            rules_version: document.rules_version(),
            fonts: (Rc::as_ptr(&fonts), fonts.web_face_changes()),
            scale: crate::font::device_scale().to_bits(),
            state: StyleState {
                clock: 0,
                custom_properties: crate::css::Shared::default(),
                hovered: None,
                ..state.clone()
            },
        });
        if under.is_none() || kept.under.as_ref().map(|(under, _)| under) != under.as_ref() {
            crate::profile::count("kept: all answers dropped");
            kept.boxes.clear();
            kept.widths.clear();
            kept.table_rows.clear();
            kept.table_auto_rows.clear();
            kept.under = under.map(|under| (under, fonts));
        } else if kept.hovered != state.hovered {
            // a pointer move restyles a few subtrees, and with them the chain above each
            match stylesheet.hover_reach(document, kept.hovered, state.hovered) {
                Some(roots) => {
                    let mut stale = crate::hashing::HashSet::default();
                    for &root in &roots {
                        stale.extend(document.subtree(root));
                        stale.extend(document.ancestors(root));
                    }
                    kept.boxes.retain(|(node, _), _| !stale.contains(node));
                    kept.widths.retain(|(node, ..), _| !stale.contains(node));
                    kept.table_rows.retain(|node, _| !stale.contains(node));
                    kept.table_auto_rows.retain(|node, _| !stale.contains(node));
                }
                None => {
                    kept.boxes.clear();
                    kept.widths.clear();
                    kept.table_rows.clear();
                    kept.table_auto_rows.clear();
                }
            }
        }
        if kept.under.is_some() {
            drop_reached_answers(&mut kept, document, stylesheet);
        }
        kept.hovered = state.hovered;
        kept.passes += 1;
        let stamp = document.change_stamp();
        kept.since = stamp;
        kept.pass = Some((kept.passes, stamp));
        KeptPass { outer }
    })
}

// a kept answer stands while its node's subtree and its ancestors are unwritten, which covers
// what a written element restyles through descendant and child selectors. sibling selectors
// reach the written element's siblings too, :has() can reach anything, and an element drawn
// by reference, as through svg's <use>, can be written anywhere
fn drop_reached_answers(kept: &mut KeptAnswers, document: &Document, stylesheet: &Stylesheet) {
    use crate::css::SelectorReach;
    if kept.boxes.is_empty()
        && kept.widths.is_empty()
        && kept.table_rows.is_empty()
        && kept.table_auto_rows.is_empty()
    {
        return;
    }
    let written = document.written_since(kept.since);
    if written.is_empty() {
        return;
    }
    fn forget<Key, Inputs, Answer>(
        map: &mut KeptMap<Key, Inputs, Answer>,
        stale: impl Fn(&Key, &Kept<Inputs, Answer>) -> bool,
    ) {
        map.retain(|key, answers| {
            answers.retain(|kept| !stale(key, kept));
            !answers.is_empty()
        });
    }
    forget(&mut kept.boxes, |_, kept| kept.refers);
    forget(&mut kept.widths, |_, kept| kept.refers);
    forget(&mut kept.table_rows, |_, kept| kept.refers);
    forget(&mut kept.table_auto_rows, |_, kept| kept.refers);
    let elements = || {
        written
            .iter()
            .copied()
            .filter(|&node| document.element(node).is_some())
    };
    let mut reach = stylesheet.selector_reach();
    if reach == SelectorReach::Anywhere && elements().next().is_some() {
        let Some(roots) = stylesheet.has_reach(document, elements()) else {
            crate::profile::count("kept: all answers reached");
            kept.boxes.clear();
            kept.widths.clear();
            kept.table_rows.clear();
            kept.table_auto_rows.clear();
            return;
        };
        let mut stale = crate::hashing::HashSet::default();
        for &root in &roots {
            if !stale.contains(&root) {
                stale.extend(document.subtree(root));
            }
        }
        forget(&mut kept.boxes, |(node, _), _| stale.contains(node));
        forget(&mut kept.widths, |(node, ..), _| stale.contains(node));
        forget(&mut kept.table_rows, |node, _| stale.contains(node));
        forget(&mut kept.table_auto_rows, |node, _| stale.contains(node));
        reach = SelectorReach::Siblings;
    }
    match reach {
        SelectorReach::Subtree => {}
        SelectorReach::Anywhere => {}
        SelectorReach::Siblings => {
            let Some(changes) = document.selector_changes_since(kept.since) else {
                kept.boxes.clear();
                kept.widths.clear();
                kept.table_rows.clear();
                kept.table_auto_rows.clear();
                return;
            };
            // deduplicate sibling walks per parent so bulk child writes stay linear
            let mut parents: HashMap<NodeId, Option<NodeId>> = HashMap::default();
            for (node, _) in changes.filter(|(_, changed)| stylesheet.reaches_siblings(changed)) {
                let Some(parent) = document.parent(node) else {
                    continue;
                };
                parents
                    .entry(parent)
                    .and_modify(|only| {
                        if *only != Some(node) {
                            *only = None;
                        }
                    })
                    .or_insert(Some(node));
            }
            if parents.is_empty() {
                return;
            }
            let mut stale = crate::hashing::HashSet::default();
            for (parent, only) in parents {
                for &sibling in document.children(parent) {
                    if Some(sibling) != only && !stale.contains(&sibling) {
                        stale.extend(document.subtree(sibling));
                    }
                }
            }
            forget(&mut kept.boxes, |(node, _), _| stale.contains(node));
            forget(&mut kept.widths, |(node, ..), _| stale.contains(node));
            forget(&mut kept.table_rows, |node, _| stale.contains(node));
            forget(&mut kept.table_auto_rows, |node, _| stale.contains(node));
        }
    }
}

// drops the answers kept for the next layout
pub(crate) fn forget_kept_answers() {
    KEPT.with(|kept| {
        let mut kept = kept.borrow_mut();
        if kept.pass.is_none() {
            *kept = KeptAnswers::default();
        }
    });
    REMEMBERED_SIZES.with(|sizes| sizes.borrow_mut().clear());
}

// a layout that takes nothing from the one before it and leaves the kept answers as they were
#[cfg(test)]
fn layout_afresh(
    document: &Document,
    stylesheet: &Stylesheet,
    viewport: Size,
    state: &StyleState,
) -> LayoutDocument {
    let kept = KEPT.with(|kept| std::mem::take(&mut *kept.borrow_mut()));
    let layout = layout_with_state(document, stylesheet, viewport, state);
    KEPT.with(|answers| *answers.borrow_mut() = kept);
    layout
}

fn layout_element(input: ElementLayoutInput<'_, '_>) -> Option<LayoutBox> {
    layout_element_rc(input).map(Rc::unwrap_or_clone)
}

fn layout_element_rc(mut input: ElementLayoutInput<'_, '_>) -> Option<Rc<LayoutBox>> {
    // floats are shared state the layout writes to, so a box that meets one is laid out each
    // time, and one that meets none keeps its answer only while it places none either
    let floats = input.floats.clone();
    let placed = || {
        floats
            .as_ref()
            .map_or(0, |floats| floats.placed.borrow().len())
    };
    if placed() > 0 {
        return layout_element_fresh(input).map(Rc::new);
    }
    let block = input.context.containing_block;
    let bits = f32::to_bits;
    let mut inputs = BoxInputs {
        numbers: [
            input.containing_x,
            input.containing_y,
            input.containing_width,
            input.parent.font_size,
            input.parent.opacity,
            input.context.viewport.width,
            input.context.viewport.height,
            block.x,
            block.y,
            block.width,
            block.height,
        ]
        .map(bits),
        heights: (
            input.containing_height.map(bits),
            input.size_override.0.map(bits),
            input.size_override.1.map(bits),
        ),
        list_ordinal: input.list_ordinal,
        color: input.parent.color,
        weight: input.parent.weight,
        text: input.parent.text.clone(),
        mode: input.context.mode,
        zero_font: crate::css::zero_font(),
        environment: crate::css::layout_environment(),
        among_floats: floats.is_some(),
    };
    let key = (
        input.node.node,
        input.node.generated.map(|(pseudo, _)| pseudo),
    );
    let Some((pass, stamp, works)) = KEPT.with(|kept| {
        let kept = kept.borrow();
        kept.pass.map(|(pass, stamp)| (pass, stamp, kept.works))
    }) else {
        return layout_element_fresh(input).map(Rc::new);
    };
    let (document, node) = (input.node.document, input.node.node);
    // probe the cache before computing style so hits skip style_for entirely
    let known = KEPT.with(|kept| {
        let mut kept_map = kept.borrow_mut();
        let entry = kept_map
            .boxes
            .get_mut(&key)?
            .iter_mut()
            .find(|entry| entry.inputs.matches_query(&inputs))?;
        let earlier = entry.pass != pass;
        if earlier && !document.unwritten_since(node, entry.stamp) {
            crate::profile::count("kept: answer written since");
            return None;
        }
        if earlier {
            crate::profile::count("kept: answer taken");
        }
        entry.pass = pass;
        entry.used = works;
        if entry.refers {
            crate::svg::note_reference_read();
        }
        Some((entry.answer.clone(), earlier))
    });
    if let Some((layout, earlier)) = known {
        if cfg!(feature = "recheck") {
            let reported = crate::css::moment_reports();
            let fresh = layout_element_fresh(input);
            assert!(
                fresh.as_ref() == layout.as_deref(),
                "a kept box went stale: {node:?}"
            );
            // an answer for one moment stands within its own pass
            assert!(
                !earlier || reported == crate::css::moment_reports(),
                "a kept box stands for one moment only: {node:?}"
            );
        }
        return layout;
    }
    let (reported, looked_up) = (crate::css::moment_reports(), crate::svg::reference_reads());
    let (style, style_momentary) = input.pre_style.take().unwrap_or_else(|| {
        (
            input.context.stylesheet.style_for_rc(
                input
                    .node
                    .style_context(&input.parent, input.context.style_state),
            ),
            false,
        )
    });
    let reads_height = [style.height, style.min_height, style.max_height]
        .into_iter()
        .any(Length::has_percent);
    if !reads_height {
        inputs.heights.0 = Some(ANY_DIM);
    }
    let reads_width = [
        style.margin.top,
        style.margin.right,
        style.margin.bottom,
        style.margin.left,
        style.padding.top,
        style.padding.right,
        style.padding.bottom,
        style.padding.left,
        style.min_width,
        style.max_width,
    ]
    .into_iter()
    .any(Length::has_percent)
        || (input.context.mode == LayoutMode::Flow
            && (style.margin.left == Length::Auto || style.margin.right == Length::Auto))
        || style.display == Display::Table
        || (input.size_override.0.is_none()
            && (style.width == Length::Auto || style.width.has_percent()));
    if !reads_width {
        inputs.numbers[2] = ANY_DIM;
    }
    let layout = layout_element_fresh_with_style(input, &style).map(Rc::new);
    let momentary = style_momentary || crate::css::moment_reports() != reported;
    let refers = crate::svg::reference_reads() != looked_up;
    // content-visibility: auto depends on the active viewport window, which can change within one pass
    if placed() > 0
        || style.content_visibility == ContentVisibility::Auto
        || layout
            .as_ref()
            .is_some_and(|layout| layout.has_auto_visibility)
    {
        return layout;
    }
    KEPT.with(|kept| {
        let mut kept = kept.borrow_mut();
        kept.worked = true;
        keep_answer(
            &mut kept.boxes,
            key,
            Kept {
                inputs,
                answer: layout.clone(),
                pass,
                used: works,
                stamp,
                momentary,
                refers,
            },
        );
    });
    layout
}

fn layout_element_fresh(mut input: ElementLayoutInput<'_, '_>) -> Option<LayoutBox> {
    let style = input
        .pre_style
        .take()
        .map(|(style, _)| style)
        .unwrap_or_else(|| {
            input.context.stylesheet.style_for_rc(
                input
                    .node
                    .style_context(&input.parent, input.context.style_state),
            )
        });
    layout_element_fresh_with_style(input, &style)
}

fn layout_element_fresh_with_style(
    input: ElementLayoutInput<'_, '_>,
    style: &Style,
) -> Option<LayoutBox> {
    let _profile = crate::profile::scope("layout: element");
    if style.display == Display::None {
        return None;
    }
    let may_clamp_scroll = input.context.track_viewport
        && matches!(
            effective_overflow(style).0,
            Overflow::Auto | Overflow::Hidden
        )
        && input.node.own().is_some_and(|id| {
            input
                .context
                .style_state
                .scroll_offsets
                .get(&id)
                .is_some_and(|&(x, y)| x != 0.0 || y != 0.0)
        });
    if style.overflow_axes()[1] != Overflow::Auto {
        if !may_clamp_scroll {
            return layout_element_with_gutter(input, style, 0.0, None);
        }
        let layout = layout_element_with_gutter(input.clone(), style, 0.0, None)?;
        return settle_clamped_scroll(input, style, layout, 0.0);
    }
    // a vertical scrollbar sits between the border and the padding, so the content box gives
    // up its width and the content lays out again. a box lays out first with the scrollbar it
    // had last time, as chromium keeps a scroller's bars from one layout to the next, so a
    // scroller that still overflows is laid out once instead of twice
    let node = (input.node.document.identity(), input.node.node);
    let last = GUTTERS.with(|gutters| gutters.borrow().get(&node).copied());
    if let Some(last) = last {
        let layout = layout_element_with_gutter(input.clone(), style, last, None)?;
        if wanted_gutter(&layout) == Some(last) {
            return if may_clamp_scroll {
                settle_clamped_scroll(input, style, layout, last)
            } else {
                Some(layout)
            };
        }
    }
    let layout = layout_element_with_gutter(input.clone(), style, 0.0, None)?;
    let (gutter, layout) = match wanted_gutter(&layout) {
        Some(gutter) => (
            Some(gutter),
            layout_element_with_gutter(input.clone(), style, gutter, None)?,
        ),
        None => (None, layout),
    };
    GUTTERS.with(|gutters| {
        let mut gutters = gutters.borrow_mut();
        match gutter {
            Some(gutter) => {
                // a page holds a handful of scrollers, so a map grown past that is stale
                if gutters.len() >= 4096 {
                    gutters.clear();
                }
                gutters.insert(node, gutter);
            }
            None => {
                gutters.remove(&node);
            }
        }
    });
    if may_clamp_scroll {
        settle_clamped_scroll(input, style, layout, gutter.unwrap_or(0.0))
    } else {
        Some(layout)
    }
}

fn settle_clamped_scroll(
    input: ElementLayoutInput<'_, '_>,
    style: &Style,
    layout: LayoutBox,
    gutter: f32,
) -> Option<LayoutBox> {
    if !layout.has_auto_visibility || !matches!(layout.overflow, Overflow::Auto | Overflow::Hidden)
    {
        return Some(layout);
    }
    let requested = input
        .node
        .own()
        .and_then(|id| input.context.style_state.scroll_offsets.get(&id).copied())
        .unwrap_or((0.0, 0.0));
    if (layout.scroll_offset.0 - requested.0).abs() > 0.5
        || (layout.scroll_offset.1 - requested.1).abs() > 0.5
    {
        layout_element_with_gutter(input, style, gutter, Some(layout.scroll_offset))
    } else {
        Some(layout)
    }
}

thread_local! {
    // the scrollbar each scroller was last laid out with
    static GUTTERS: std::cell::RefCell<HashMap<(u64, NodeId), f32>> = std::cell::RefCell::new(HashMap::default());
}

// the scrollbar gutter a laid out box asks for, if it scrolls vertically and has room for one
fn wanted_gutter(layout: &LayoutBox) -> Option<f32> {
    let gutter = scrollbar_metrics(layout).vertical_track.map_or_else(
        || {
            (layout.stable_gutter && layout.overflow == Overflow::Auto)
                .then(|| layout.scrollbar.thickness().0)
        },
        |bar| Some(bar.width),
    )?;
    (user_scroll_axes(layout)[1] && gutter > 0.0 && layout.rect.width > gutter).then_some(gutter)
}

fn layout_element_with_gutter(
    input: ElementLayoutInput<'_, '_>,
    style: &Style,
    gutter: f32,
    scroll_override: Option<(f32, f32)>,
) -> Option<LayoutBox> {
    let ElementLayoutInput {
        node,
        containing_x,
        containing_y,
        containing_width,
        containing_height,
        size_override,
        floats,
        list_ordinal,
        parent,
        context:
            LayoutContext {
                viewport,
                containing_block,
                mode,
                stylesheet,
                style_state,
                track_viewport,
            },
        pre_style: _,
    } = input;
    if style.display == Display::None {
        return None;
    }
    let name = node.name();
    let position_block = match mode {
        LayoutMode::Flow | LayoutMode::Absolute => containing_block,
        LayoutMode::Fixed => ContainingBlock {
            x: 0.0,
            y: 0.0,
            width: viewport.width,
            height: viewport.height,
        },
    };
    let font_size = style
        .font_size
        .resolve(parent.font_size, parent.font_size)
        .unwrap_or(parent.font_size)
        .max(0.0);
    let _zero_font = crate::css::use_zero_font(style.font_family, font_style(style, font_size));
    let mut margin = resolve_margins(style.margin, containing_width, font_size);
    let padding = resolve_edges(style.padding, containing_width, font_size);
    let border = used_border(style);
    let horizontal_inner = padding.left + padding.right + border.left + border.right;
    let vertical_inner = padding.top + padding.bottom + border.top + border.bottom;
    let horizontal_extras = margin.left + margin.right + horizontal_inner;
    // border-box sizes include padding and border, so the content takes what is left
    let border_box = style.box_sizing == crate::css::BoxSizing::BorderBox;
    let inner_width = |size: f32| {
        if border_box {
            (size - horizontal_inner).max(0.0)
        } else {
            size
        }
    };
    let inner_height = |size: f32| {
        if border_box {
            (size - vertical_inner).max(0.0)
        } else {
            size
        }
    };
    let inset = if mode == LayoutMode::Flow {
        ResolvedInsets::default()
    } else {
        resolve_insets(style.inset, position_block, font_size)
    };
    let control_size = control_content_size(node, style, font_size, style_state);
    // an out-of-flow box with both block insets set stretches between them
    let explicit_height = resolve_height(style.height, containing_height, font_size)
        .map(inner_height)
        .or_else(|| {
            let stretch = mode != LayoutMode::Flow && style.content_size[1] == ContentSize::None;
            (stretch && inset.top.is_some() && inset.bottom.is_some()).then(|| {
                (position_block.height
                    - inset.top.unwrap_or(0.0)
                    - inset.bottom.unwrap_or(0.0)
                    - margin.top
                    - margin.bottom
                    - vertical_inner)
                    .max(0.0)
            })
        })
        .or(control_size.1);
    let min_width = style
        .min_width
        .resolve(containing_width, font_size)
        .map(inner_width)
        .unwrap_or(0.0);
    let max_width = style
        .max_width
        .resolve(containing_width, font_size)
        .map(inner_width)
        .unwrap_or(f32::INFINITY);
    let min_height = resolve_height(style.min_height, containing_height, font_size)
        .map(inner_height)
        .unwrap_or(0.0);
    let max_height = resolve_height(style.max_height, containing_height, font_size)
        .map(inner_height)
        .unwrap_or(f32::INFINITY);
    let has_auto_visibility = style.content_visibility == ContentVisibility::Auto;
    let intrinsic_axes = style.contain_intrinsic_axes();
    if has_auto_visibility || intrinsic_axes[0].auto || intrinsic_axes[1].auto {
        crate::css::report_moment();
    }
    let skip_contents = match style.content_visibility {
        ContentVisibility::Visible => false,
        ContentVisibility::Hidden => true,
        ContentVisibility::Auto => {
            let est_w = size_override
                .0
                .or_else(|| {
                    style
                        .width
                        .resolve(containing_width, font_size)
                        .map(inner_width)
                })
                .or_else(|| {
                    let stretch =
                        mode != LayoutMode::Flow && style.content_size[0] == ContentSize::None;
                    (stretch && inset.left.is_some() && inset.right.is_some()).then(|| {
                        (position_block.width
                            - inset.left.unwrap_or(0.0)
                            - inset.right.unwrap_or(0.0)
                            - horizontal_extras)
                            .max(0.0)
                    })
                })
                .or_else(|| {
                    (mode != LayoutMode::Flow || style.content_size[0] != ContentSize::None).then(
                        || {
                            resolve_contain_intrinsic(
                                style,
                                0,
                                node.document,
                                node.own(),
                                font_size,
                            )
                            .unwrap_or(0.0)
                        },
                    )
                })
                .unwrap_or((containing_width - horizontal_extras).max(0.0))
                .min(max_width)
                .max(min_width)
                .max(0.0)
                + horizontal_inner;
            let est_h = size_override
                .1
                .or_else(|| {
                    explicit_height
                        .or_else(|| {
                            resolve_contain_intrinsic(
                                style,
                                1,
                                node.document,
                                node.own(),
                                font_size,
                            )
                        })
                        .map(|height| height.min(max_height).max(min_height))
                })
                .unwrap_or(0.0)
                .max(0.0)
                + vertical_inner;
            let (est_x, est_y) = if mode == LayoutMode::Flow {
                (containing_x + margin.left, containing_y + margin.top)
            } else {
                let x = if let Some(left) = inset.left {
                    position_block.x + left + margin.left
                } else if let Some(right) = inset.right {
                    position_block.x + position_block.width - right - margin.right - est_w
                } else {
                    position_block.x + margin.left
                };
                let y = if let Some(top) = inset.top {
                    position_block.y + top + margin.top
                } else if let Some(bottom) = inset.bottom {
                    position_block.y + position_block.height - bottom - margin.bottom - est_h
                } else {
                    position_block.y + margin.top
                };
                (x, y)
            };
            should_skip_contents(
                node,
                style,
                style_state,
                mode,
                viewport,
                containing_block,
                Rect {
                    x: est_x,
                    y: est_y,
                    width: est_w,
                    height: est_h,
                },
                font_size,
            )
        }
    };
    let specified_width = style
        .width
        .resolve(containing_width, font_size)
        .map(inner_width)
        .or_else(|| {
            let stretch = mode != LayoutMode::Flow && style.content_size[0] == ContentSize::None;
            (stretch && inset.left.is_some() && inset.right.is_some()).then(|| {
                (position_block.width
                    - inset.left.unwrap_or(0.0)
                    - inset.right.unwrap_or(0.0)
                    - horizontal_extras)
                    .max(0.0)
            })
        })
        .or_else(|| {
            style
                .aspect_ratio
                .zip(explicit_height)
                .map(|(ratio, height)| height * ratio)
        })
        .or_else(|| (!skip_contents).then_some(control_size.0).flatten());
    let explicit_width = size_override
        .0
        .or(specified_width)
        .map(|width| width.min(max_width).max(min_width).max(0.0));
    let content_width = specified_width
        .or_else(|| {
            // an out-of-flow box with an auto width shrinks to fit the room its insets leave,
            // as fit-content does in flow
            (!style.writing_mode.is_vertical()
                && (mode != LayoutMode::Flow || style.content_size[0] != ContentSize::None))
                .then(|| {
                    if skip_contents {
                        return resolve_contain_intrinsic(
                            style,
                            0,
                            node.document,
                            node.own(),
                            font_size,
                        )
                        .unwrap_or(0.0);
                    }
                    let measure = |minimum: bool| {
                        intrinsic_width(
                            MaxContentInput {
                                node,
                                stylesheet,
                                style_state,
                                parent: parent.clone(),
                                containing_width,
                                own_width: true,
                                definite: true,
                                pre_style: None,
                            },
                            minimum,
                        )
                    };
                    let room = if mode == LayoutMode::Flow {
                        containing_width
                    } else {
                        position_block.width
                            - inset.left.unwrap_or(0.0)
                            - inset.right.unwrap_or(0.0)
                    };
                    let width = match style.content_size[0] {
                        ContentSize::Max => measure(false),
                        ContentSize::Min => measure(true),
                        _ => measure(false).min(room.max(measure(true))),
                    };
                    width - horizontal_extras
                })
        })
        .unwrap_or((containing_width - horizontal_extras).max(0.0))
        .max(0.0);
    // a width handed down by a flex or grid container still answers to the box's own limits,
    // where a cell is as wide as its column whatever it asks for
    let content_width = match size_override.0 {
        Some(width) if style.display == Display::TableCell => width,
        width => width.unwrap_or(content_width).min(max_width).max(min_width),
    };
    // auto margins share the width a block leaves over, which centers it
    if mode == LayoutMode::Flow {
        let free = containing_width - content_width - horizontal_inner - margin.left - margin.right;
        match (
            style.margin.left == Length::Auto,
            style.margin.right == Length::Auto,
        ) {
            (true, true) => {
                margin.left = (free / 2.0).max(0.0);
                margin.right = margin.left;
            }
            (true, false) => margin.left = free.max(0.0),
            (false, true) => margin.right = free.max(0.0),
            (false, false) => {}
        }
    }
    let unclamped_height = explicit_height;
    let explicit_height = size_override.1.or_else(|| {
        explicit_height
            .or_else(|| style.aspect_ratio.map(|ratio| content_width / ratio))
            .map(|height| height.min(max_height).max(min_height))
    });
    let content_width = (content_width - gutter).max(0.0);
    let explicit_width = explicit_width.map(|width| (width - gutter).max(0.0));
    let border_box_width = content_width + horizontal_inner + gutter;
    // a block child of a block lets the margins of its first and last children through an
    // edge with no border or padding, where they collapse with its own
    let in_block_flow = floats.is_some();
    let generated = if skip_contents
        || matches!(
            style.display,
            Display::Flex
                | Display::InlineFlex
                | Display::Table
                | Display::InlineTable
                | Display::Grid
                | Display::InlineGrid
        )
        || style.writing_mode.is_vertical()
        || style.is_multicol()
    {
        [None, None]
    } else {
        node.generated_content(stylesheet, style_state)
    };
    let can_pass_top = in_block_flow
        && margins_pass_through(node, style)
        && border.top == 0.0
        && padding.top == 0.0
        && generated[0].is_none();
    let mut top_collapse = MarginCollapse::of(margin.top);
    if can_pass_top {
        let scan = scan_leading_children(
            node,
            style,
            font_size,
            content_width,
            explicit_height,
            (stylesheet, style_state),
        );
        if scan.any {
            top_collapse = top_collapse.join(scan.margin);
            margin.top = top_collapse.total();
        }
    }
    let rect = Rect {
        x: if mode == LayoutMode::Flow {
            containing_x + margin.left
        } else {
            position_block.x
        },
        y: if mode == LayoutMode::Flow {
            containing_y + margin.top
        } else {
            position_block.y
        },
        width: border_box_width,
        height: 0.0,
    };
    if skip_contents {
        let intrinsic_height =
            resolve_contain_intrinsic(style, 1, node.document, node.own(), font_size)
                .unwrap_or(0.0);
        let content_height = explicit_height
            .unwrap_or_else(|| intrinsic_height.min(max_height).max(min_height))
            .max(0.0);
        let rect = Rect {
            height: content_height + vertical_inner,
            ..rect
        };
        let (overflow, overflow_axes) = effective_overflow(style);
        let filters = crate::filter::Filters::of(style, font_size);
        let has_backdrop_filter = !filters.backdrop.is_empty();
        let mut layout = LayoutBox {
            node: node.node,
            tag: name.to_string(),
            rect,
            background: style.background,
            backgrounds: style.layers(),
            masks: style.mask_layers(),
            background_clip_text: style.background_clip_text,
            object_fit: style.object_fit,
            object_position: style.object_position.map(Box::new),
            top_layer: false,
            transform: None,
            backface_hidden: style.backface_hidden,
            preserve_3d: false,
            clip_path: None,
            radii: resolve_corner_radii(style.border_radius, rect.width, rect.height, font_size),
            opacity: style.opacity * parent.opacity,
            mix_blend_mode: style.mix_blend_mode,
            shadows: resolve_shadows(style.shadows, content_width, font_size),
            filters,
            border: BoxBorder::of(style),
            outline: box_outline(style),
            text: Vec::new(),
            control: None,
            selection: None,
            selection_color: None,
            control_selection: None,
            control_focused: false,
            control_text_origin: None,
            control_value: None,
            children: Vec::new(),
            position: style.position,
            visual_offset: (0.0, 0.0),
            z_index: positioned_z_index(style),
            creates_stacking_context: true,
            sticky_inset: (style.position == Position::Sticky).then(|| Box::new(style.inset)),
            font_size,
            overflow,
            overflow_axes,
            visible: style.visibility == Visibility::Visible,
            pointer_events: style.pointer_events,
            selectable: style.selectable,
            cursor: style.cursor,
            floated: false,
            inline: false,
            scroll_content: Size::default(),
            scroll_offset: (0.0, 0.0),
            svg: None,
            stable_gutter: style.scrollbar_gutter,
            flow_meta: BoxFlowMeta::None,
            scrollbar: scrollbar_for(
                stylesheet,
                (node.document, node.node),
                style,
                font_size,
                style_state,
            ),
            margin,
            child_shift: (0.0, 0.0),
            has_child_shift: false,
            has_sticky: style.position == Position::Sticky,
            has_stacking_descendant: false,
            has_backdrop_filter,
            has_blend_descendant: false,
            has_blend_subtree: style.mix_blend_mode != crate::css::BlendMode::Normal,
            has_auto_visibility,
            has_anchor_data: style.anchor.is_some(),
        };
        if mode != LayoutMode::Flow {
            position_layout_box(&mut layout, style, mode, position_block, font_size);
        }
        apply_relative_offset(&mut layout, style, containing_block, font_size);
        apply_transform(&mut layout, style, font_size);
        finalize_scroll(&mut layout, padding, style_state);
        return Some(layout);
    }
    let local_containing_block = ContainingBlock {
        x: rect.x,
        y: rect.y,
        width: border_box_width,
        height: explicit_height
            .map(|height| height.max(0.0) + vertical_inner)
            .unwrap_or(0.0),
    };
    let descendant_block = if style.position == Position::Static
        && style.content_visibility == ContentVisibility::Visible
        && !style.transform_style_3d
        && style.perspective.is_none()
    {
        containing_block
    } else {
        local_containing_block
    };
    let _child_window = if track_viewport {
        child_viewport_window(
            node,
            style,
            style_state,
            (mode, viewport, rect),
            (explicit_height, max_height, vertical_inner),
            scroll_override,
        )
        .map(ViewportWindowGuard::enter)
    } else {
        None
    };
    let content_x = rect.x + border.left + padding.left;
    let content_y = rect.y + border.top + padding.top;
    // size containment keeps a container's size from depending on its content, so its
    // width, and a size container's explicit height, are known here
    if let Some(both_axes) = style.container_type
        && node.own().is_some()
    {
        let size = ContainerSize {
            width: content_width,
            height: explicit_height.unwrap_or(0.0),
            both_axes,
            name: style.container_name,
        };
        CONTAINERS.with(|containers| containers.borrow_mut().insert(node.node, size));
        crate::css::report_moment();
    }
    let finish_rendered = |mut layout: LayoutBox| {
        if style.content_visibility != ContentVisibility::Visible {
            let (overflow, overflow_axes) = effective_overflow(style);
            layout.overflow = overflow;
            layout.overflow_axes = overflow_axes;
            layout.has_auto_visibility |= has_auto_visibility;
        }
        if let Some(own) = node.own() {
            record_remembered_size(
                node.document,
                own,
                style,
                (
                    (layout.rect.width - horizontal_inner - gutter).max(0.0),
                    (layout.rect.height - vertical_inner).max(0.0),
                ),
            );
        }
        Some(layout)
    };
    if matches!(style.display, Display::Flex | Display::InlineFlex) {
        return finish_rendered(layout_flex_element(FlexLayoutInput {
            content_height: explicit_height,
            height_bounds: (min_height, max_height),
            explicit_width,
            width_bounds: (min_width, max_width),
            parent_opacity: parent.opacity,
            parent_text: parent.text.clone(),
            node,
            style,
            stylesheet,
            style_state,
            margin,
            padding,
            border,
            rect,
            content_x,
            content_y,
            content_width,
            font_size,
            viewport,
            containing_block: descendant_block,
            inherited_containing_block: containing_block,
            mode,
            track_viewport,
        }));
    }
    if matches!(style.display, Display::Table | Display::InlineTable) {
        return finish_rendered(layout_table_element(GridLayoutInput {
            content_height: explicit_height,
            height_bounds: (min_height, max_height),
            explicit_width,
            width_bounds: (min_width, max_width),
            parent_opacity: parent.opacity,
            parent_text: parent.text.clone(),
            node,
            style,
            stylesheet,
            style_state,
            margin,
            padding,
            border,
            rect,
            content_x,
            content_y,
            content_width,
            font_size,
            viewport,
            containing_block: descendant_block,
            inherited_containing_block: containing_block,
            mode,
            track_viewport,
        }));
    }
    if matches!(style.display, Display::Grid | Display::InlineGrid) {
        return finish_rendered(layout_grid_element(GridLayoutInput {
            content_height: explicit_height,
            height_bounds: (min_height, max_height),
            explicit_width,
            width_bounds: (min_width, max_width),
            parent_opacity: parent.opacity,
            parent_text: parent.text.clone(),
            node,
            style,
            stylesheet,
            style_state,
            margin,
            padding,
            border,
            rect,
            content_x,
            content_y,
            content_width,
            font_size,
            viewport,
            containing_block: descendant_block,
            inherited_containing_block: containing_block,
            mode,
            track_viewport,
        }));
    }
    if style.writing_mode.is_vertical() {
        return finish_rendered(layout_vertical_block_element(
            GridLayoutInput {
                content_height: explicit_height,
                height_bounds: (min_height, max_height),
                explicit_width,
                width_bounds: (min_width, max_width),
                parent_opacity: parent.opacity,
                parent_text: parent.text.clone(),
                node,
                style,
                stylesheet,
                style_state,
                margin,
                padding,
                border,
                rect,
                content_x,
                content_y,
                content_width,
                font_size,
                viewport,
                containing_block: descendant_block,
                inherited_containing_block: containing_block,
                mode,
                track_viewport,
            },
            containing_height,
        ));
    }
    if style.is_multicol() {
        return finish_rendered(layout_multicol_element(
            GridLayoutInput {
                content_height: explicit_height,
                height_bounds: (min_height, max_height),
                explicit_width,
                width_bounds: (min_width, max_width),
                parent_opacity: parent.opacity,
                parent_text: parent.text.clone(),
                node,
                style,
                stylesheet,
                style_state,
                margin,
                padding,
                border,
                rect,
                content_x,
                content_y,
                content_width,
                font_size,
                viewport,
                containing_block: descendant_block,
                inherited_containing_block: containing_block,
                mode,
                track_viewport,
            },
            containing_height,
        ));
    }
    let line_height = used_line_height(style, font_size);
    // a box that starts a formatting context keeps a float area of its own
    let (float_area, owns_floats) = match floats {
        Some(area) if !establishes_formatting_context(style) => (area, false),
        _ => (acquire_float_area(), true),
    };
    let mut line = InlineLine {
        trailing_space: false,
        trailing_space_level: u8::from(style.rtl),
        rtl: style.rtl,
        bidi: None,
        ellipsis: style.text_overflow_ellipsis && style.overflow_axes()[0].clips(),
        y: content_y,
        used: 0.0,
        height: line_height,
        left: 0.0,
        right: 0.0,
        band: line_height,
        strut: LineStrut::Pending(line_height, style.font_family, font_size),
        floats: Some(float_area.clone()),
        decorations: Vec::new(),
        open_inlines: Vec::new(),
        fragments: Vec::new(),
        placed: Vec::new(),
    };
    line.fit_to_floats(content_x, content_width);
    let mut text = Vec::new();
    let child_text = parent.text.child(style);
    // ::marker, ::placeholder and ::selection style parts of this box; they are cascaded only
    // when some rule names them
    let part_style = |pseudo: PseudoElement| {
        stylesheet.style_for(StyleContext {
            document: node.document,
            node: node.node,
            pseudo: Some(pseudo),
            parent_font_size: font_size,
            parent_color: style.color,
            parent_weight: style.font_weight,
            parent_text: child_text.clone(),
            state: style_state,
        })
    };
    let pseudo_style = |pseudo: PseudoElement| {
        (stylesheet.styles_pseudo(pseudo) || node.document.has_shadow_roots())
            .then(|| part_style(pseudo))
    };
    let control_value = text_control_value(node, style_state);
    let control_placeholder = control_value
        .as_deref()
        .filter(|value| value.is_empty())
        .and_then(|_| node.element().and_then(text_control_placeholder));
    let control_display_value = control_value.as_ref().map(|value| {
        node.element().map_or_else(
            || value.clone(),
            |element| text_control_display_value(element, value),
        )
    });
    let mut control_text_origin = control_value.as_ref().map(|_| (content_x, content_y));
    let letter_spacing = style
        .letter_spacing
        .resolve(font_size, font_size)
        .unwrap_or(0.0);
    let line_height = if name == "input" && control_value.is_some() {
        editor_line_height(style, font_size, line_height)
    } else {
        line_height
    };
    if let Some(value) = control_placeholder
        .as_ref()
        .or(control_display_value.as_ref())
    {
        let value_lines = control_text_lines(name, node.element(), value, content_width, font_size);
        let color = if control_placeholder.is_some() {
            pseudo_style(PseudoElement::Placeholder)
                .map_or(Color::opaque(117, 117, 117), |placeholder| {
                    placeholder.color
                })
        } else {
            style.color
        };
        for (line_index, value_line) in value_lines.iter().enumerate() {
            text.push(TextRun {
                text: value_line.clone(),
                x: content_x,
                y: content_y
                    + line_index as f32 * line_height
                    + half_leading(line_height, style.font_family, font_size),
                width: measure_text(
                    value_line,
                    style.font_family,
                    font_size,
                    font_style(style, font_size),
                    letter_spacing,
                ),
                font_size,
                letter_spacing,
                font_stack: style.font_family,
                color,
                font: font_style(style, font_size),
                node: None,
                node_offset: 0,
                source_len: 0,
                rtl: false,
                writing_mode: crate::css::WritingMode::HorizontalTb,
                text_orientation: crate::css::TextOrientation::Mixed,
                decoration: Default::default(),
            });
        }
        line.y = content_y + value_lines.len() as f32 * line_height;
    }
    let mut children: Vec<Rc<LayoutBox>> = Vec::new();
    let mut positioned = Vec::new();
    // the bottom margin of the last block child, which collapses with the next block's top
    let mut pending_margin: Option<MarginCollapse> = None;
    let mut at_top_edge = can_pass_top;
    let mut has_in_flow_content = control_placeholder.is_some() || control_display_value.is_some();
    let mut has_in_flow_block = false;
    let inline_context = InlineContext {
        font_size,
        line_height,
        color: text_color(style),
        weight: style.font_weight,
        text: *child_text,
        opacity: 1.0,
        content_width,
        content_x,
        align: style.text_align,
        raise: 0.0,
    };
    let child_parent = ParentStyle {
        font_size,
        color: style.color,
        weight: style.font_weight,
        text: child_text.clone(),
        opacity: 1.0,
    };
    // an ordered list counts its items from start, or down from the item count when reversed
    let reversed_list = name == "ol"
        && node
            .element()
            .is_some_and(|element| element.attr("reversed").is_some());
    let mut list_counter = if name == "ol" {
        node.element()
            .and_then(|element| element.attr("start"))
            .and_then(|value| value.trim().parse::<i32>().ok())
            .unwrap_or_else(|| {
                if reversed_list {
                    node.document
                        .element_children(node.node)
                        .filter(|child| {
                            node.document
                                .element(*child)
                                .is_some_and(|element| element.name == "li")
                        })
                        .count() as i32
                } else {
                    1
                }
            })
    } else {
        1
    };
    let mut marker_style = std::borrow::Cow::Borrowed(style);
    let mut marker_font_size = font_size;
    let mut marker_render: Option<MarkerRender> = None;
    if style.display == Display::ListItem {
        let marker_pseudo = pseudo_style(PseudoElement::Marker);
        let explicit_content = if marker_pseudo.is_some() {
            stylesheet.evaluate_content(
                StyleContext {
                    document: node.document,
                    node: node.node,
                    pseudo: Some(PseudoElement::Marker),
                    parent_font_size: font_size,
                    parent_color: style.color,
                    parent_weight: style.font_weight,
                    parent_text: child_text.clone(),
                    state: style_state,
                },
                &|counter_name| lookup_css_counter(node.node, counter_name, list_ordinal),
            )
        } else {
            ContentResult::Normal
        };
        if let Some(marker) = marker_pseudo {
            let m = marker_style.to_mut();
            m.color = marker.color;
            m.text_fill = marker.text_fill;
            m.font_size = marker.font_size;
            m.font_weight = marker.font_weight;
            m.italic = marker.italic;
            m.font_family = marker.font_family;
            m.font_variations = marker.font_variations;
            m.font_features = marker.font_features;
            m.optical_sizing = marker.optical_sizing;
            m.letter_spacing = marker.letter_spacing;
            m.text_transform = marker.text_transform;
            m.space_collapse = marker.space_collapse;
            m.wrap = marker.wrap;
            m.rtl = marker.rtl;
            m.text_decoration = marker.text_decoration;
            m.line_height = marker.line_height;
            marker_font_size = marker
                .font_size
                .resolve(font_size, font_size)
                .unwrap_or(font_size)
                .max(0.0);
        }
        marker_render = match explicit_content {
            ContentResult::None => None,
            ContentResult::Text(label) => Some(MarkerRender::Text(label)),
            ContentResult::Normal => stylesheet.format_list_marker(
                style.list_style_type,
                list_ordinal,
                style.list_inside,
            ),
        };
    }
    if style.display == Display::ListItem && style.list_inside {
        match &marker_render {
            Some(MarkerRender::Text(label)) => {
                let marker_text = SharedText::of(&inherited_text(&marker_style));
                append_inline_text(
                    label,
                    InlineContext {
                        font_size: marker_font_size,
                        line_height: used_line_height(&marker_style, marker_font_size)
                            .max(line_height),
                        color: text_color(&marker_style),
                        weight: marker_style.font_weight,
                        text: *marker_text,
                        ..inline_context
                    },
                    InlineSource {
                        node: None,
                        offset: 0,
                    },
                    &mut text,
                    &mut line,
                );
            }
            Some(MarkerRender::Bullet(kind)) => {
                let size = bullet_size(marker_font_size);
                let rect = Rect {
                    x: 0.0,
                    y: (line_height - size) / 2.0,
                    width: size,
                    height: size,
                };
                let mut bullet =
                    bullet_marker(&marker_style, *kind, node.node, rect, marker_font_size);
                // the bullet sits on the line like a word, with a space after it
                bullet.margin.top = rect.y;
                bullet.margin.right = marker_font_size * 0.5;
                line.used += size + bullet.margin.right;
                line.height = line.height.max(line_height);
                line.fragments.push(InlineFragment {
                    text: String::new(),
                    width: size + bullet.margin.right,
                    font_size: marker_font_size,
                    letter_spacing: 0.0,
                    font_stack: marker_style.font_family,
                    color: Color::transparent(),
                    font: FontStyle::NORMAL,
                    node: None,
                    node_offset: 0,
                    source_len: 0,
                    rtl: false,
                    decoration: Default::default(),
                    line_height,
                    atomic: Some(Box::new(bullet)),
                    edge: None,
                    level: line.base_level(),
                    leading: 0.0,
                    baseline: 0.0,
                    shift: LineShift::Top,
                });
            }
            None => {}
        }
    }
    if style.display == Display::ListItem && style.list_inside && marker_render.is_some() {
        at_top_edge = false;
        has_in_flow_content = true;
    }
    // a push button, select or file field shows a label of its own instead of its children
    let control = control_type(node, style_state);
    if let Some(label) = control.as_ref().and_then(control_label) {
        at_top_edge = false;
        has_in_flow_content = true;
        append_inline_text(
            &label,
            inline_context,
            InlineSource {
                node: None,
                offset: 0,
            },
            &mut text,
            &mut line,
        );
    }
    let own_children = !matches!(name, "textarea" | "select");
    let block_bidi_active =
        style.rtl || style.unicode_bidi != UnicodeBidi::Normal || element_dir_auto(node);
    let doc_may_bidi = own_children
        && (block_bidi_active
            || stylesheet.has_bidi_properties()
            || node.document.has_bidi_content()
            || generated[0]
                .as_deref()
                .is_some_and(crate::dom::text_has_bidi_trigger)
            || generated[1]
                .as_deref()
                .is_some_and(crate::dom::text_has_bidi_trigger));
    let mut visit_child = |child, bidi_tail: Option<&[Child<'_>]>| {
        match child {
            Child::Text(text_node, value) if own_children => {
                if let Some(tail) = bidi_tail
                    && line.bidi.is_none()
                {
                    attach_paragraph_bidi(
                        &mut line,
                        tail,
                        node,
                        style,
                        &child_parent,
                        stylesheet,
                        style_state,
                    );
                }
                let visible_text = !value.is_empty()
                    && (style.space_collapse != SpaceCollapse::Collapse
                        || !value.trim().is_empty());
                if visible_text {
                    at_top_edge = false;
                    has_in_flow_content = true;
                    if let Some(pending) = pending_margin.take() {
                        line.y += pending.total();
                    }
                }
                let source = InlineSource {
                    node: text_node,
                    offset: 0,
                };
                append_inline_text(value, inline_context, source, &mut text, &mut line)
            }
            Child::Text(..) => {}
            Child::Element(_) if !own_children => {}
            Child::Element(child) => {
                let before_style = crate::css::moment_reports();
                let child_style =
                    stylesheet.style_for_rc(child.style_context(&child_parent, style_state));
                let child_momentary = crate::css::moment_reports() != before_style;
                if child_style.display == Display::None {
                    return;
                }
                if child_style.position.is_out_of_flow() {
                    positioned.push(child);
                    return;
                }
                if child_style.float != Float::None {
                    if let Some(pending) = pending_margin.take() {
                        line.y += pending.total();
                        line.fit_to_floats(content_x, content_width);
                    }
                    place_float(
                        InlineElementInput {
                            node: child,
                            parent: child_parent.clone(),
                            context: inline_context,
                            stylesheet,
                            style_state,
                            viewport,
                            containing_block: descendant_block,
                            track_viewport,
                        },
                        &child_style,
                        &mut line,
                    );
                    return;
                }
                if !child_style.display.is_inline_level() {
                    let list_ordinal = if child_style.display == Display::ListItem {
                        if let Some(value) = child
                            .element()
                            .and_then(|element| element.attr("value"))
                            .and_then(|value| value.trim().parse::<i32>().ok())
                        {
                            list_counter = value;
                        }
                        let ordinal = list_counter;
                        list_counter += if reversed_list { -1 } else { 1 };
                        ordinal
                    } else {
                        1
                    };
                    flush_line(
                        &mut line,
                        &mut text,
                        content_x,
                        content_width,
                        style.text_align,
                    );
                    line.bidi = None;
                    line.rtl = style.rtl;
                    children.extend(line.placed.drain(..).map(Rc::new));
                    has_in_flow_block = true;
                    // adjacent vertical margins collapse into the larger one
                    let child_font_size = child_style
                        .font_size
                        .resolve(font_size, font_size)
                        .unwrap_or(font_size)
                        .max(0.0);
                    let child_top = flow_top_info(
                        child,
                        &child_style,
                        child_font_size,
                        content_width,
                        explicit_height,
                        (stylesheet, style_state),
                    )
                    .top;
                    let child_top_total = child_top.total();
                    let collapsed_with_top = at_top_edge && child_style.clear == Clear::None;
                    let prev_pending = pending_margin.take();
                    let mut child_y = if let Some(pending) = prev_pending {
                        line.y + pending.join(child_top).total() - child_top_total
                    } else if collapsed_with_top {
                        // the margin that went through this box's top edge is its own now
                        line.y - child_top_total
                    } else {
                        line.y
                    };
                    // clearance drops the border box below the floats it clears
                    let mut had_clearance = false;
                    if let Some(clear_to) = float_area.clearance(child_style.clear)
                        && clear_to > child_y + child_top_total
                    {
                        child_y = clear_to - child_top_total;
                        had_clearance = true;
                    }
                    // a box with its own formatting context sits beside floats, not under them
                    let (child_x, child_width) = if establishes_formatting_context(&child_style) {
                        let (left, right) = float_area.insets(
                            child_y + child_top_total,
                            1.0,
                            content_x,
                            content_width,
                        );
                        (content_x + left, (content_width - left - right).max(0.0))
                    } else {
                        (content_x, content_width)
                    };
                    if let Some(child_box) = layout_element_rc(ElementLayoutInput {
                        node: child,
                        containing_x: child_x,
                        containing_y: child_y,
                        containing_width: child_width,
                        containing_height: explicit_height,
                        size_override: (None, None),
                        floats: Some(float_area.clone()),
                        list_ordinal,
                        parent: child_parent.clone(),
                        context: LayoutContext {
                            viewport,
                            containing_block: descendant_block,
                            mode: LayoutMode::Flow,
                            stylesheet,
                            style_state,
                            track_viewport,
                        },
                        pre_style: Some((child_style.clone(), child_momentary)),
                    }) {
                        if child_style.clear != Clear::None {
                            has_in_flow_content = true;
                        }
                        if child_box.is_self_collapsing() && !had_clearance {
                            if !collapsed_with_top {
                                let child_collapse = child_box.bottom_collapse();
                                pending_margin = Some(match prev_pending {
                                    Some(pending) => pending.join(child_collapse),
                                    None => child_collapse,
                                });
                                at_top_edge = false;
                            }
                        } else {
                            at_top_edge = false;
                            has_in_flow_content = true;
                            line.y = child_box.rect.bottom();
                            pending_margin = Some(child_box.bottom_collapse());
                        }
                        line.used = 0.0;
                        line.height = line_height;
                        line.fragments.clear();
                        line.fit_to_floats(content_x, content_width);
                        children.push(child_box);
                    }
                } else {
                    if let Some(tail) = bidi_tail
                        && line.bidi.is_none()
                    {
                        attach_paragraph_bidi(
                            &mut line,
                            tail,
                            node,
                            style,
                            &child_parent,
                            stylesheet,
                            style_state,
                        );
                    }
                    at_top_edge = false;
                    has_in_flow_content = true;
                    if let Some(pending) = pending_margin.take() {
                        line.y += pending.total();
                    }
                    append_inline_element(
                        InlineElementInput {
                            node: child,
                            parent: child_parent.clone(),
                            context: inline_context,
                            stylesheet,
                            style_state,
                            viewport,
                            containing_block: descendant_block,
                            track_viewport,
                        },
                        &mut text,
                        &mut line,
                    );
                }
            }
        }
    };
    if own_children {
        if doc_may_bidi {
            let raw_children = node.children(&generated, stylesheet, &child_parent, style_state);
            let block_may_bidi = slice_may_need_bidi(&raw_children, block_bidi_active, stylesheet);
            for (child_idx, child) in raw_children.iter().copied().enumerate() {
                visit_child(child, block_may_bidi.then_some(&raw_children[child_idx..]));
            }
        } else {
            node.for_each_child(
                &generated,
                stylesheet,
                &child_parent,
                style_state,
                |child| {
                    visit_child(child, None);
                },
            );
        }
    }
    flush_line(
        &mut line,
        &mut text,
        content_x,
        content_width,
        style.text_align,
    );
    children.extend(line.placed.drain(..).map(Rc::new));
    let self_collapsing = in_block_flow
        && !has_in_flow_content
        && margins_pass_through(node, style)
        && border.top == 0.0
        && border.bottom == 0.0
        && padding.top == 0.0
        && padding.bottom == 0.0
        && style.aspect_ratio.is_none()
        && min_height == 0.0
        && generated[0].is_none()
        && generated[1].is_none()
        && if has_in_flow_block {
            unclamped_height.is_none()
        } else {
            unclamped_height.is_none_or(|h| h == 0.0)
        };
    let mut bottom_collapse = MarginCollapse::of(margin.bottom);
    if let Some(pending) = pending_margin.take() {
        // the last child's margin goes through a bottom edge that nothing holds in place
        if in_block_flow
            && margins_pass_through(node, style)
            && border.bottom == 0.0
            && padding.bottom == 0.0
            && unclamped_height.is_none()
            && min_height == 0.0
            && generated[1].is_none()
        {
            bottom_collapse = bottom_collapse.join(pending);
            margin.bottom = bottom_collapse.total();
        } else {
            line.y += pending.total();
        }
    }
    if self_collapsing {
        bottom_collapse = bottom_collapse.join(top_collapse);
        margin.bottom = bottom_collapse.total();
    }
    // a formatting context grows to hold its floats
    if owns_floats {
        if let Some(bottom) = float_area.bottom() {
            line.y = line.y.max(bottom);
        }
        line.floats = None;
        release_float_area(float_area);
    }
    let content_height = explicit_height
        .unwrap_or_else(|| {
            (line.y - content_y)
                .max(0.0)
                .min(max_height)
                .max(min_height)
        })
        .max(0.0);
    // blink's align-content-block centres a control's content in its content box, halving the
    // layout-unit difference toward zero: buttons and a select's label never rise above the top,
    // a single-line field's editor overflows both ways
    let centring = match name {
        "button" | "select" => Some(true),
        "input" if control_value.is_some() || control.is_some() => Some(false),
        _ => None,
    };
    if let Some(safe) = centring
        && !matches!(
            control,
            Some(ControlType::Checkbox | ControlType::Radio | ControlType::File)
        )
    {
        let scale = crate::font::device_scale();
        let free = content_height - (line.y - content_y);
        let free = if safe { free.max(0.0) } else { free };
        let offset = (free * scale * 32.0).trunc() / 64.0 / scale;
        if offset != 0.0 {
            for run in &mut text {
                run.y += offset;
            }
            for child in &mut children {
                translate_layout_box(Rc::make_mut(child), 0.0, offset);
            }
            if let Some(origin) = &mut control_text_origin {
                origin.1 += offset;
            }
        }
    }
    let border_box_height = content_height + vertical_inner;
    let rect = Rect {
        height: border_box_height,
        ..rect
    };
    let selection_style = pseudo_style(PseudoElement::Selection);
    if style.display == Display::ListItem
        && !style.list_inside
        && let Some(render) = marker_render
    {
        children.push(Rc::new(outside_marker(
            &marker_style,
            render,
            node.node,
            (content_x, content_y, content_width),
            (marker_font_size, line_height),
            style.rtl,
        )));
    }
    let svg = node.svg_root().map(|_| {
        let viewport = (
            border.left + padding.left,
            border.top + padding.top,
            content_width,
            content_height,
        );
        build_svg_scene_cached(
            node.document,
            node.node,
            (style, &child_text, font_size),
            viewport,
            stylesheet,
            style_state,
        )
    });
    let mut control = control_paint(node, style, style_state, font_size);
    if let Some(ControlPaint::Range {
        fraction,
        accent,
        styled,
        travel,
        thumb,
        ..
    }) = &mut control
    {
        if *styled {
            let (track, start, (length, width)) = slider_parts(
                node.node,
                [PseudoElement::SliderTrack, PseudoElement::SliderThumb].map(part_style),
                Rect {
                    x: content_x,
                    y: content_y,
                    width: content_width,
                    height: content_height,
                },
                (*fraction, *accent),
                (font_size, style.cursor),
            );
            children.push(Rc::new(track));
            *travel = (start - rect.x, length);
            *thumb = width;
        } else {
            *travel = (content_x - rect.x, (content_width - 16.0).max(0.0));
            *thumb = 16.0;
        }
    }
    let flags = child_flags(&children);
    let has_child_shift = flags.has_child_shift;
    let has_sticky = style.position == Position::Sticky || flags.has_sticky;
    let has_stacking_descendant = flags.has_stacking_descendant;
    let filters = crate::filter::Filters::of(style, font_size);
    let has_backdrop_filter = !filters.backdrop.is_empty() || flags.has_backdrop_filter;
    let has_blend_descendant = flags.has_blend_descendant;
    let has_blend_subtree =
        style.mix_blend_mode != crate::css::BlendMode::Normal || flags.has_blend_subtree;
    let child_has_auto_visibility = has_auto_visibility || flags.has_auto_visibility;
    let mut layout = LayoutBox {
        node: node.node,
        tag: name.to_string(),
        rect,
        background: style.background,
        backgrounds: style.layers(),
        masks: style.mask_layers(),
        background_clip_text: style.background_clip_text,
        object_fit: style.object_fit,
        object_position: style.object_position.map(Box::new),
        top_layer: false,
        transform: None,
        backface_hidden: style.backface_hidden,
        preserve_3d: preserves_3d(style, style.opacity * parent.opacity),
        clip_path: None,
        radii: resolve_corner_radii(style.border_radius, rect.width, rect.height, font_size),
        opacity: style.opacity * parent.opacity,
        mix_blend_mode: style.mix_blend_mode,
        shadows: resolve_shadows(style.shadows, content_width, font_size),
        filters,
        border: BoxBorder::of(style),
        outline: box_outline(style),
        text,
        control,
        selection: selection_style
            .map(|selection| selection.background)
            .filter(|background| background.alpha > 0),
        selection_color: selection_style
            .map(|selection| selection.color)
            .filter(|color| *color != style.color),
        control_selection: node
            .own()
            .and_then(|own| style_state.text_selections.get(&own).copied())
            .map(Box::new),
        control_focused: node.own().is_some() && style_state.focused == node.own(),
        control_text_origin,
        control_value,
        children,
        position: style.position,
        visual_offset: (0.0, 0.0),
        z_index: positioned_z_index(style),
        creates_stacking_context: creates_stacking_context(style)
            || style.opacity * parent.opacity < 1.0,
        sticky_inset: (style.position == Position::Sticky).then(|| Box::new(style.inset)),
        font_size,
        overflow: style.overflow,
        overflow_axes: style.overflow_axes(),
        visible: style.visibility == Visibility::Visible,
        pointer_events: style.pointer_events,
        selectable: style.selectable,
        cursor: style.cursor,
        floated: false,
        inline: false,
        scroll_content: Size::default(),
        scroll_offset: (0.0, 0.0),
        svg,
        stable_gutter: style.scrollbar_gutter,
        flow_meta: if self_collapsing {
            BoxFlowMeta::SelfCollapsing(bottom_collapse.neg)
        } else if bottom_collapse.neg < 0.0 {
            BoxFlowMeta::BottomMarginNeg(bottom_collapse.neg)
        } else {
            BoxFlowMeta::None
        },
        scrollbar: scrollbar_for(
            stylesheet,
            (node.document, node.node),
            style,
            font_size,
            style_state,
        ),
        margin,
        child_shift: (0.0, 0.0),
        has_child_shift,
        has_sticky,
        has_stacking_descendant,
        has_backdrop_filter,
        has_blend_descendant,
        has_blend_subtree,
        has_auto_visibility: child_has_auto_visibility,
        has_anchor_data: style.anchor.is_some() || flags.has_anchor_data,
    };
    // a checked box fills with the accent color, and a checked radio rings with it, unless
    // the page painted the box itself
    let unstyled = layout.background == Color::WHITE;
    match layout.control {
        Some(ControlPaint::Checkbox {
            checked,
            indeterminate,
            accent,
        }) if unstyled && (checked || indeterminate) => {
            layout.background = accent;
            layout.border.colors = [accent; 4];
        }
        Some(ControlPaint::Radio {
            checked: true,
            accent,
        }) if unstyled => layout.border.colors = [accent; 4],
        _ => {}
    }
    if mode != LayoutMode::Flow {
        position_layout_box(&mut layout, style, mode, position_block, font_size);
    }
    apply_relative_offset(&mut layout, style, containing_block, font_size);
    apply_transform(&mut layout, style, font_size);
    let positioned_block = padding_block(&layout);
    append_positioned_to(
        &mut layout,
        positioned,
        PositionedLayoutContext {
            containing_block: if style.position == Position::Static
                && style.content_visibility == ContentVisibility::Visible
                && !style.transform_style_3d
                && style.perspective.is_none()
            {
                containing_block
            } else {
                positioned_block
            },
            viewport: viewport_block(viewport),
            viewport_size: viewport,
            parent: child_parent,
            stylesheet,
            style_state,
            track_viewport,
        },
    );
    apply_perspective(&mut layout, style, font_size);
    finalize_scroll(&mut layout, padding, style_state);
    finish_rendered(layout)
}

// a flex or grid item: an element child, generated pseudo-element, or a run of text
enum FlexSource<'a> {
    Element(Subject<'a>),
    Generated(&'a Document, NodeId, PseudoElement, String),
    Text(Vec<(Option<NodeId>, &'a str)>),
}

impl FlexSource<'_> {
    fn subject(&self) -> Option<Subject<'_>> {
        match self {
            Self::Element(subject) => Some(*subject),
            Self::Generated(document, node, pseudo, content) => Some(Subject {
                document,
                node: *node,
                generated: Some((*pseudo, content.as_str())),
            }),
            Self::Text(_) => None,
        }
    }
}

struct FlexItem<'a> {
    source: FlexSource<'a>,
    style: Rc<Style>,
    style_momentary: bool,
    font_size: f32,
    margin: ResolvedEdges,
    padding: ResolvedEdges,
    border: ResolvedEdges,
    // auto margins in main-start, main-end, cross-start and cross-end order
    auto_margins: [bool; 4],
    // sizes along the main axis, all content-box
    base: f32,
    hypothetical: f32,
    min_main: f32,
    max_main: f32,
    target: f32,
    frozen: bool,
    layout: Option<Rc<LayoutBox>>,
}

impl FlexItem<'_> {
    fn main_inner(&self, row: bool) -> f32 {
        if row {
            self.padding.left + self.padding.right + self.border.left + self.border.right
        } else {
            self.padding.top + self.padding.bottom + self.border.top + self.border.bottom
        }
    }

    fn cross_inner(&self, row: bool) -> f32 {
        self.main_inner(!row)
    }

    fn main_margins(&self, row: bool) -> f32 {
        if row {
            self.margin.left + self.margin.right
        } else {
            self.margin.top + self.margin.bottom
        }
    }

    fn cross_margins(&self, row: bool) -> f32 {
        self.main_margins(!row)
    }

    fn outer_hypothetical(&self, row: bool) -> f32 {
        self.hypothetical + self.main_inner(row) + self.main_margins(row)
    }

    fn outer_target(&self, row: bool) -> f32 {
        self.target + self.main_inner(row) + self.main_margins(row)
    }

    // the border-box cross size of its current layout
    fn laid_cross(&self, row: bool) -> f32 {
        self.layout.as_ref().map_or(0.0, |layout| {
            if row {
                layout.rect.height
            } else {
                layout.rect.width
            }
        })
    }

    fn align(&self, container: AlignItems) -> AlignItems {
        self.style.align_self.unwrap_or(container)
    }
}

// a box with no style of its own, carrying text an anonymous item or line holds
fn anonymous_box(
    node: NodeId,
    rect: Rect,
    text: Vec<TextRun>,
    (font_size, cursor): (f32, Cursor),
    opacity: f32,
) -> LayoutBox {
    LayoutBox {
        node,
        tag: "::text".to_string(),
        rect,
        background: Color::transparent(),
        backgrounds: Vec::new(),
        masks: Vec::new(),
        background_clip_text: false,
        object_fit: crate::css::ObjectFit::Fill,
        object_position: None,
        top_layer: false,
        transform: None,
        backface_hidden: false,
        preserve_3d: false,
        clip_path: None,
        radii: SQUARE_CORNERS,
        opacity,
        mix_blend_mode: crate::css::BlendMode::Normal,
        shadows: Vec::new(),
        filters: crate::filter::Filters::default(),
        border: BoxBorder::NONE,
        outline: None,
        text,
        control_value: None,
        control_selection: None,
        control_focused: false,
        control_text_origin: None,
        children: Vec::new(),
        position: Position::Static,
        visual_offset: (0.0, 0.0),
        z_index: 0,
        creates_stacking_context: false,
        sticky_inset: None,
        font_size,
        overflow: Overflow::Visible,
        overflow_axes: [Overflow::Visible; 2],
        visible: true,
        pointer_events: true,
        selectable: true,
        cursor,
        floated: false,
        inline: false,
        control: None,
        selection: None,
        selection_color: None,
        scroll_content: Size::default(),
        scroll_offset: (0.0, 0.0),
        svg: None,
        scrollbar: Scrollbar::default(),
        stable_gutter: false,
        flow_meta: BoxFlowMeta::None,
        margin: ResolvedEdges::default(),
        child_shift: (0.0, 0.0),
        has_child_shift: false,
        has_sticky: false,
        has_stacking_descendant: false,
        has_backdrop_filter: false,
        has_blend_descendant: false,
        has_blend_subtree: false,
        has_auto_visibility: false,
        has_anchor_data: false,
    }
}

// a slider or scrollbar part, drawn as a box of its own style that belongs to the element
pub(crate) fn part_box(
    node: NodeId,
    pseudo: PseudoElement,
    style: &Style,
    rect: Rect,
    (font_size, cursor): (f32, Cursor),
) -> LayoutBox {
    let filters = crate::filter::Filters::of(style, font_size);
    let has_backdrop_filter = !filters.backdrop.is_empty();
    let has_blend_subtree = style.mix_blend_mode != crate::css::BlendMode::Normal;
    LayoutBox {
        tag: pseudo.tag().to_string(),
        background: style.background,
        backgrounds: style.layers(),
        radii: resolve_corner_radii(style.border_radius, rect.width, rect.height, font_size),
        mix_blend_mode: style.mix_blend_mode,
        shadows: resolve_shadows(style.shadows, rect.width, font_size),
        filters,
        border: BoxBorder::of(style),
        // a filtered or blended part paints through a layer of its own
        creates_stacking_context: style.filter.is_some() || has_blend_subtree || style.isolate,
        visible: style.visibility == Visibility::Visible,
        has_backdrop_filter,
        has_blend_subtree,
        ..anonymous_box(node, rect, Vec::new(), (font_size, cursor), style.opacity)
    }
}

// the track and thumb of a range input under appearance: none, placed as chromium does: the
// track centered in the content box, the thumb a child of it that travels its content width;
// returns the track, where the thumb's travel starts, and the travel and thumb widths
fn slider_parts(
    node: NodeId,
    [track_style, thumb_style]: [Style; 2],
    content: Rect,
    (fraction, accent): (f32, Color),
    (font_size, cursor): (f32, Cursor),
) -> (LayoutBox, f32, (f32, f32)) {
    let inset = |style: &Style| {
        let padding = resolve_edges(style.padding, content.width, font_size);
        let border = used_border(style);
        ResolvedEdges {
            top: padding.top + border.top,
            right: padding.right + border.right,
            bottom: padding.bottom + border.bottom,
            left: padding.left + border.left,
        }
    };
    let border_box = |style: &Style, length: Length, containing: f32, inner: f32| {
        length
            .resolve(containing, font_size)
            .map(|size| match style.box_sizing {
                crate::css::BoxSizing::BorderBox => size.max(inner),
                crate::css::BoxSizing::ContentBox => size.max(0.0) + inner,
            })
    };
    let track_inset = inset(&track_style);
    let track_inner = (content.width - track_inset.left - track_inset.right).max(0.0);
    let thumb_inset = inset(&thumb_style);
    // a thumb left at appearance: auto keeps the platform's circle
    let native_thumb = !thumb_style.appearance_none;
    let thumb_size = |length: Length, containing: f32, inner: f32| {
        if native_thumb {
            16.0
        } else {
            border_box(&thumb_style, length, containing, inner).unwrap_or(inner)
        }
    };
    let thumb_width = thumb_size(
        thumb_style.width,
        track_inner,
        thumb_inset.left + thumb_inset.right,
    );
    let thumb_height = thumb_size(
        thumb_style.height,
        0.0,
        thumb_inset.top + thumb_inset.bottom,
    );
    let track_vertical = track_inset.top + track_inset.bottom;
    let track_height = border_box(
        &track_style,
        track_style.height,
        content.height,
        track_vertical,
    )
    .unwrap_or(thumb_height + track_vertical);
    let track = Rect {
        y: content.y + (content.height - track_height) / 2.0,
        height: track_height,
        ..content
    };
    let margin = resolve_margins(thumb_style.margin, track_inner, font_size);
    let start = track.x + track_inset.left + margin.left;
    let travel = (track_inner - margin.left - margin.right - thumb_width).max(0.0);
    let mut thumb = part_box(
        node,
        PseudoElement::SliderThumb,
        &thumb_style,
        Rect {
            x: start + fraction * travel,
            y: track.y + track_inset.top + margin.top,
            width: thumb_width,
            height: thumb_height,
        },
        (font_size, cursor),
    );
    if native_thumb {
        thumb.background = accent;
        thumb.radii = [(8.0, 8.0); 4];
    }
    let mut track = part_box(
        node,
        PseudoElement::SliderTrack,
        &track_style,
        track,
        (font_size, cursor),
    );
    track.children.push(Rc::new(thumb));
    let flags = child_flags(&track.children);
    track.has_stacking_descendant = flags.has_stacking_descendant;
    track.has_backdrop_filter |= flags.has_backdrop_filter;
    track.has_blend_descendant = flags.has_blend_descendant;
    track.has_blend_subtree |= flags.has_blend_subtree;
    (track, start, (travel, thumb_width))
}

// lays out a run of text at a width, as an anonymous block
fn layout_text_item(
    pieces: &[(Option<NodeId>, &str)],
    node: NodeId,
    width: f32,
    context: InlineContext,
    opacity: f32,
) -> LayoutBox {
    let context = InlineContext {
        content_x: 0.0,
        content_width: width,
        ..context
    };
    let mut line = InlineLine {
        y: 0.0,
        used: 0.0,
        height: context.line_height,
        left: 0.0,
        right: 0.0,
        band: context.line_height,
        strut: LineStrut::Pending(context.line_height, context.text.family, context.font_size),
        floats: None,
        decorations: Vec::new(),
        open_inlines: Vec::new(),
        trailing_space: false,
        trailing_space_level: u8::from(context.text.rtl),
        rtl: context.text.rtl,
        bidi: None,
        ellipsis: false,
        fragments: Vec::new(),
        placed: Vec::new(),
    };
    if pieces.len() > 1
        && (context.text.rtl
            || pieces
                .iter()
                .any(|(_, value)| value.bytes().any(|b| b >= 0xD6)))
    {
        attach_text_pieces_bidi(
            &mut line,
            pieces,
            context.text.space_collapse,
            context.text.rtl,
        );
    }
    let mut text = Vec::new();
    for &(text_node, value) in pieces {
        append_inline_text(
            value,
            context,
            InlineSource {
                node: text_node,
                offset: 0,
            },
            &mut text,
            &mut line,
        );
    }
    flush_line(&mut line, &mut text, 0.0, width, context.align);
    let rect = Rect {
        x: 0.0,
        y: 0.0,
        width,
        height: line.y.max(0.0),
    };
    anonymous_box(
        node,
        rect,
        text,
        (context.font_size, context.text.cursor),
        opacity,
    )
}

// the widest and narrowest a run of text can be laid out
fn text_intrinsic_widths(pieces: &[(Option<NodeId>, &str)], context: InlineContext) -> (f32, f32) {
    let letter_spacing = context
        .text
        .letter_spacing
        .resolve(context.font_size, context.font_size)
        .unwrap_or(0.0);
    let font = context.font();
    let joined = pieces
        .iter()
        .map(|(_, value)| *value)
        .collect::<Vec<_>>()
        .join("");
    let joined = context.text.transform.apply(&joined);
    let measure = |value: &str| {
        measure_text(
            value,
            context.text.family,
            context.font_size,
            font,
            letter_spacing,
        )
    };
    text_extents(&joined, &context.text, &measure)
}

// a text's min-content width, its widest unbreakable piece, and its max-content width, its
// widest line, as its white-space and word breaking settings shape them
fn text_extents(value: &str, text: &InheritedText, measure: &dyn Fn(&str) -> f32) -> (f32, f32) {
    let preserve = matches!(
        text.space_collapse,
        SpaceCollapse::Preserve | SpaceCollapse::BreakSpaces
    );
    let lines = if preserve || text.space_collapse == SpaceCollapse::PreserveBreaks {
        value.split('\n').collect::<Vec<_>>()
    } else {
        vec![value]
    };
    let shown = |line: &str| {
        if preserve {
            return measure(line);
        }
        let bytes = line.as_bytes();
        let needs_collapse = bytes.first().is_some_and(u8::is_ascii_whitespace)
            || bytes.last().is_some_and(u8::is_ascii_whitespace)
            || bytes.iter().any(|&b| b.is_ascii_whitespace() && b != b' ')
            || bytes.windows(2).any(|pair| pair == b"  ");
        if needs_collapse {
            measure(&line.split_ascii_whitespace().collect::<Vec<_>>().join(" "))
        } else {
            measure(line)
        }
    };
    let widest = lines.iter().map(|line| shown(line)).fold(0.0, f32::max);
    if !text.wrap {
        return (widest, widest);
    }
    if text.overflow_wrap == OverflowWrap::Anywhere {
        let widest_character = value
            .chars()
            .filter(|character| !character.is_whitespace())
            .map(|character| measure(character.encode_utf8(&mut [0; 4])))
            .fold(0.0, f32::max);
        return (widest_character, widest);
    }
    let mut narrowest = 0.0_f32;
    for word in value.split_ascii_whitespace() {
        let simple = !may_break_inside(word) && text.word_break != WordBreak::BreakAll;
        if simple {
            narrowest = narrowest.max(measure(word));
            continue;
        }
        let mut start = 0;
        for (offset, _) in break_opportunities(word, text.word_break) {
            narrowest = narrowest.max(measure(&word[start..offset]));
            start = offset;
        }
        narrowest = narrowest.max(measure(&word[start..]));
    }
    (narrowest, widest)
}

// the free space a line leaves, shared out as justify-content asks: an offset before the
// first item and extra space between each pair
fn justify_offsets(justify: JustifyContent, free: f32, count: usize) -> (f32, f32) {
    if count == 0 {
        return (0.0, 0.0);
    }
    let count_f = count as f32;
    match justify {
        JustifyContent::Center => (free / 2.0, 0.0),
        JustifyContent::FlexEnd => (free, 0.0),
        JustifyContent::SpaceBetween if count > 1 && free > 0.0 => (0.0, free / (count_f - 1.0)),
        JustifyContent::SpaceAround if free > 0.0 => (free / count_f / 2.0, free / count_f),
        JustifyContent::SpaceEvenly if free > 0.0 => {
            (free / (count_f + 1.0), free / (count_f + 1.0))
        }
        // with no room to share, the distributed values fall back to start or center
        JustifyContent::SpaceAround | JustifyContent::SpaceEvenly => (free / 2.0, 0.0),
        _ => (0.0, 0.0),
    }
}

fn align_offset(align: AlignItems, available: f32, item: f32) -> f32 {
    match align {
        AlignItems::Center => (available - item) / 2.0,
        AlignItems::FlexEnd => available - item,
        AlignItems::FlexStart | AlignItems::Stretch | AlignItems::Baseline => 0.0,
    }
}

// how far below its border-box top a box's first baseline sits; a box with no line of text
// takes its bottom edge
fn baseline_offset(layout: &LayoutBox) -> f32 {
    first_baseline(layout).map_or(layout.rect.height, |baseline| baseline - layout.rect.y)
}

fn first_baseline(layout: &LayoutBox) -> Option<f32> {
    first_baseline_at(layout, 0.0)
}

fn last_baseline(layout: &LayoutBox) -> Option<f32> {
    last_baseline_at(layout, 0.0)
}

fn first_baseline_at(layout: &LayoutBox, shift_y: f32) -> Option<f32> {
    if let Some(offset) = layout.row_baseline() {
        return Some(layout.rect.y + shift_y + offset);
    }
    let fonts = crate::font::active_fonts();
    let mut best: Option<f32> = None;
    for run in &layout.text {
        let y = run.y + shift_y + fonts.ascent(run.font_stack, run.font_size);
        best = Some(best.map_or(y, |current| current.min(y)));
    }
    let child_shift = shift_y + layout.child_shift.1;
    for child in &layout.children {
        if child.position.is_out_of_flow() {
            continue;
        }
        if let Some(y) = first_baseline_at(child, child_shift) {
            best = Some(best.map_or(y, |current| current.min(y)));
        }
    }
    best
}

fn last_baseline_at(layout: &LayoutBox, shift_y: f32) -> Option<f32> {
    if let Some(offset) = layout.row_baseline() {
        return Some(layout.rect.y + shift_y + offset);
    }
    let fonts = crate::font::active_fonts();
    let mut best: Option<f32> = None;
    for run in &layout.text {
        let y = run.y + shift_y + fonts.ascent(run.font_stack, run.font_size);
        best = Some(best.map_or(y, |current| current.max(y)));
    }
    let child_shift = shift_y + layout.child_shift.1;
    for child in &layout.children {
        if child.position.is_out_of_flow() {
            continue;
        }
        if let Some(y) = last_baseline_at(child, child_shift) {
            best = Some(best.map_or(y, |current| current.max(y)));
        }
    }
    best
}

// the part of a line box a font takes above and below its baseline
fn line_extent(line_height: f32, stack: FontStack, font_size: f32) -> (f32, f32) {
    let above = half_leading(line_height, stack, font_size)
        + crate::font::active_fonts().ascent(stack, font_size);
    (above, line_height - above)
}

// where vertical-align puts a box of this height and baseline against its parent's text,
// with percentages of the box's own line height
fn vertical_shift(
    align: VerticalAlign,
    parent: &InlineContext,
    (height, baseline): (f32, f32),
    (font_size, line_height): (f32, f32),
) -> LineShift {
    let fonts = crate::font::active_fonts();
    let (family, size) = (parent.text.family, parent.font_size);
    let ascent = fonts.ascent(family, size);
    let raise = match align {
        VerticalAlign::Top => return LineShift::Top,
        VerticalAlign::Bottom => return LineShift::Bottom,
        VerticalAlign::Baseline => 0.0,
        VerticalAlign::Sub => -(size / 5.0 + 1.0),
        VerticalAlign::Super => size / 3.0 + 1.0,
        VerticalAlign::TextTop => ascent - baseline,
        VerticalAlign::TextBottom => {
            height - baseline - (fonts.content_height(family, size) - ascent)
        }
        VerticalAlign::Middle => height / 2.0 - baseline + fonts.x_height(family, size) / 2.0,
        VerticalAlign::Raise(length) => length.resolve(line_height, font_size).unwrap_or(0.0),
    };
    LineShift::Raise(parent.raise + raise)
}

// resolves flexible lengths for one line, as CSS Flexbox section 9.7 describes
fn resolve_flexible_lengths(items: &mut [FlexItem<'_>], available: f32, gaps: f32, row: bool) {
    let used: f32 = items
        .iter()
        .map(|item| item.outer_hypothetical(row))
        .sum::<f32>()
        + gaps;
    let growing = used < available;
    let mut all_frozen = true;
    for item in items.iter_mut() {
        let factor = if growing {
            item.style.flex_grow
        } else {
            item.style.flex_shrink
        };
        item.target = item.hypothetical;
        item.frozen = factor == 0.0
            || (growing && item.base > item.hypothetical)
            || (!growing && item.base < item.hypothetical);
        all_frozen &= item.frozen;
    }
    if all_frozen {
        return;
    }
    let initial_free = available
        - gaps
        - items
            .iter()
            .map(|item| {
                let size = if item.frozen { item.target } else { item.base };
                size + item.main_inner(row) + item.main_margins(row)
            })
            .sum::<f32>();
    let mut stack_violations = [0.0_f32; 16];
    let mut heap_violations = Vec::new();
    loop {
        if items.iter().all(|item| item.frozen) {
            break;
        }
        let mut free = available
            - gaps
            - items
                .iter()
                .map(|item| {
                    let size = if item.frozen { item.target } else { item.base };
                    size + item.main_inner(row) + item.main_margins(row)
                })
                .sum::<f32>();
        let factor_sum: f32 = items
            .iter()
            .filter(|item| !item.frozen)
            .map(|item| {
                if growing {
                    item.style.flex_grow
                } else {
                    item.style.flex_shrink
                }
            })
            .sum();
        // factors under one only take that share of the space
        if factor_sum < 1.0 {
            let scaled = initial_free * factor_sum;
            if scaled.abs() < free.abs() {
                free = scaled;
            }
        }
        if growing {
            for item in items.iter_mut().filter(|item| !item.frozen) {
                item.target =
                    item.base + free * item.style.flex_grow / factor_sum.max(f32::EPSILON);
            }
        } else {
            let scaled_sum: f32 = items
                .iter()
                .filter(|item| !item.frozen)
                .map(|item| item.style.flex_shrink * item.base)
                .sum();
            for item in items.iter_mut().filter(|item| !item.frozen) {
                let share = if scaled_sum > 0.0 {
                    item.style.flex_shrink * item.base / scaled_sum
                } else {
                    0.0
                };
                item.target = item.base + free * share;
            }
        }
        // clamp to min and max, then freeze the side that violated most
        let violations: &mut [f32] = if items.len() <= stack_violations.len() {
            &mut stack_violations[..items.len()]
        } else {
            heap_violations.resize(items.len(), 0.0);
            &mut heap_violations
        };
        let mut total_violation = 0.0;
        for (item, slot) in items.iter_mut().zip(violations.iter_mut()) {
            if item.frozen {
                *slot = 0.0;
                continue;
            }
            let clamped = item
                .target
                .min(item.max_main)
                .max(item.min_main.min(item.max_main))
                .max(0.0);
            let delta = clamped - item.target;
            *slot = delta;
            total_violation += delta;
            item.target = clamped;
        }
        for (item, &violation) in items.iter_mut().zip(violations.iter()) {
            if item.frozen {
                continue;
            }
            let freeze = if total_violation == 0.0 {
                true
            } else if total_violation > 0.0 {
                violation > 0.0
            } else {
                violation < 0.0
            };
            if freeze {
                item.frozen = true;
            }
        }
    }
}

fn layout_flex_element(input: FlexLayoutInput<'_>) -> LayoutBox {
    let _profile = crate::profile::scope("layout: flex");
    let FlexLayoutInput {
        content_height,
        height_bounds,
        explicit_width,
        width_bounds,
        parent_opacity,
        parent_text,
        node,
        style,
        stylesheet,
        style_state,
        margin,
        padding,
        border,
        rect,
        content_x,
        content_y,
        content_width,
        font_size,
        viewport,
        containing_block,
        inherited_containing_block,
        mode,
        track_viewport,
    } = input;
    let logical_row = style.flex_direction.is_row();
    let vertical = style.writing_mode.is_vertical();
    // physical main axis: row follows inline axis (X in horizontal-tb, Y in vertical-*)
    let row = if vertical { !logical_row } else { logical_row };
    let wrap_reverse = style.flex_wrap == crate::css::FlexWrap::WrapReverse;
    let main_reverse = match (style.writing_mode, logical_row) {
        (crate::css::WritingMode::HorizontalTb, true) => {
            style.flex_direction.is_reverse() ^ style.rtl
        }
        (crate::css::WritingMode::HorizontalTb, false) => style.flex_direction.is_reverse(),
        (crate::css::WritingMode::VerticalRl | crate::css::WritingMode::VerticalLr, true) => {
            style.flex_direction.is_reverse() ^ style.rtl
        }
        (crate::css::WritingMode::VerticalRl, false) => !style.flex_direction.is_reverse(),
        (crate::css::WritingMode::VerticalLr, false) => style.flex_direction.is_reverse(),
    };
    let cross_reverse = match (style.writing_mode, logical_row) {
        (crate::css::WritingMode::HorizontalTb, true) => wrap_reverse,
        (crate::css::WritingMode::HorizontalTb, false) => wrap_reverse ^ style.rtl,
        (crate::css::WritingMode::VerticalRl, true) => !wrap_reverse,
        (crate::css::WritingMode::VerticalLr, true) => wrap_reverse,
        (crate::css::WritingMode::VerticalRl | crate::css::WritingMode::VerticalLr, false) => {
            wrap_reverse ^ style.rtl
        }
    };
    let child_text = parent_text.child(style);
    let child_parent = ParentStyle {
        font_size,
        color: style.color,
        weight: style.font_weight,
        text: child_text.clone(),
        opacity: 1.0,
    };
    let box_opacity = style.opacity * parent_opacity;
    let item_block = if style.position == Position::Static {
        inherited_containing_block
    } else {
        containing_block
    };
    let available_width = if vertical {
        explicit_width
    } else {
        Some(content_width)
    };
    let gap_ref_main = if !vertical {
        content_width
    } else if row {
        explicit_width.unwrap_or(content_width)
    } else {
        content_height.unwrap_or(0.0)
    };
    let gap_ref_cross = if !vertical {
        content_width
    } else if row {
        content_height.unwrap_or(0.0)
    } else {
        explicit_width.unwrap_or(content_width)
    };
    let main_gap = if logical_row {
        style.gap
    } else {
        style.row_gap
    }
    .resolve(gap_ref_main, font_size)
    .unwrap_or(0.0)
    .max(0.0);
    let cross_gap = if logical_row {
        style.row_gap
    } else {
        style.gap
    }
    .resolve(gap_ref_cross, font_size)
    .unwrap_or(0.0)
    .max(0.0);
    let available_main = if row { available_width } else { content_height };
    let available_cross = if row { content_height } else { available_width };

    // the items, element children and runs of text, in order-modified document order
    let generated = node.generated_content(stylesheet, style_state);
    let mut items = Vec::new();
    let mut positioned = Vec::new();
    let mut pending_text: Option<(Option<NodeId>, &str)> = None;
    let mut run: Vec<(Option<NodeId>, &str)> = Vec::new();
    let mut has_text_item = false;
    // an anonymous item inherits text styles and none of the container's box
    let mut anonymous_style: Option<Rc<Style>> = None;
    let build_flex_item = |source, child_style: Rc<Style>, style_momentary: bool| -> FlexItem<'_> {
        let child_font_size = child_style
            .font_size
            .resolve(font_size, font_size)
            .unwrap_or(font_size)
            .max(0.0);
        let child_margin = resolve_margins(child_style.margin, content_width, child_font_size);
        let child_padding = resolve_edges(child_style.padding, content_width, child_font_size);
        let child_border = used_border(&child_style);
        let auto = |length: Length| length == Length::Auto;
        let edges = child_style.margin;
        let (ms, me, cs, ce) = if row {
            (
                auto(edges.left),
                auto(edges.right),
                auto(edges.top),
                auto(edges.bottom),
            )
        } else {
            (
                auto(edges.top),
                auto(edges.bottom),
                auto(edges.left),
                auto(edges.right),
            )
        };
        let auto_margins = [
            if main_reverse { me } else { ms },
            if main_reverse { ms } else { me },
            if cross_reverse { ce } else { cs },
            if cross_reverse { cs } else { ce },
        ];
        FlexItem {
            source,
            style: child_style,
            style_momentary,
            font_size: child_font_size,
            margin: child_margin,
            padding: child_padding,
            border: child_border,
            auto_margins,
            base: 0.0,
            hypothetical: 0.0,
            min_main: 0.0,
            max_main: f32::INFINITY,
            target: 0.0,
            frozen: false,
            layout: None,
        }
    };
    fn flush_text_pieces<'t>(
        pending: &mut Option<(Option<NodeId>, &'t str)>,
        run: &mut Vec<(Option<NodeId>, &'t str)>,
    ) -> Option<Vec<(Option<NodeId>, &'t str)>> {
        if run.is_empty() {
            match pending.take() {
                Some((n, v)) if !v.trim().is_empty() => Some(vec![(n, v)]),
                _ => None,
            }
        } else if run.iter().any(|(_, value)| !value.trim().is_empty()) {
            Some(std::mem::take(run))
        } else {
            run.clear();
            None
        }
    }
    let anon_flex_style = |slot: &mut Option<Rc<Style>>| -> Rc<Style> {
        slot.get_or_insert_with(|| {
            let mut anon = *style;
            anon.margin = Edges::zero();
            anon.padding = Edges::zero();
            anon.width = Length::Auto;
            anon.height = Length::Auto;
            anon.min_width = Length::Auto;
            anon.max_width = Length::Auto;
            anon.min_height = Length::Auto;
            anon.max_height = Length::Auto;
            anon.box_sizing = crate::css::BoxSizing::ContentBox;
            anon.border = [BorderSide::INITIAL; 4];
            anon.overflow = Overflow::Visible;
            anon.flex_grow = 0.0;
            anon.flex_shrink = 1.0;
            anon.flex_basis = Length::Auto;
            anon.order = 0;
            anon.align_self = None;
            Rc::new(anon)
        })
        .clone()
    };
    node.for_each_child(
        &generated,
        stylesheet,
        &child_parent,
        style_state,
        |child| match child {
            Child::Text(text_node, value) => {
                if run.is_empty() {
                    if let Some(first) = pending_text.take() {
                        run.push(first);
                        run.push((text_node, value));
                    } else {
                        pending_text = Some((text_node, value));
                    }
                } else {
                    run.push((text_node, value));
                }
            }
            Child::Element(child) => {
                let before_style = crate::css::moment_reports();
                let child_style =
                    stylesheet.style_for_rc(child.style_context(&child_parent, style_state));
                let child_momentary = crate::css::moment_reports() != before_style;
                if child_style.display == Display::None {
                    return;
                }
                if let Some(pieces) = flush_text_pieces(&mut pending_text, &mut run) {
                    has_text_item = true;
                    items.push(build_flex_item(
                        FlexSource::Text(pieces),
                        anon_flex_style(&mut anonymous_style),
                        false,
                    ));
                }
                if child_style.position.is_out_of_flow() {
                    positioned.push(child);
                    return;
                }
                items.push(build_flex_item(
                    FlexSource::Element(child),
                    child_style,
                    child_momentary,
                ));
            }
        },
    );
    if let Some(pieces) = flush_text_pieces(&mut pending_text, &mut run) {
        has_text_item = true;
        items.push(build_flex_item(
            FlexSource::Text(pieces),
            anon_flex_style(&mut anonymous_style),
            false,
        ));
    }
    let line_height = if has_text_item {
        used_line_height(style, font_size)
    } else {
        0.0
    };
    let text_context = InlineContext {
        font_size,
        line_height,
        color: text_color(style),
        weight: style.font_weight,
        text: *child_text,
        opacity: 1.0,
        content_width,
        content_x: 0.0,
        align: style.text_align,
        raise: 0.0,
    };
    if items.iter().any(|item| item.style.order != 0) {
        items.sort_by_key(|item| item.style.order);
    }

    // lays an item out with a content-box main size and, when known, a cross size
    let lay_out =
        |item: &FlexItem<'_>, main: Option<f32>, cross: Option<f32>| -> Option<Rc<LayoutBox>> {
            let (width, height) = if row { (main, cross) } else { (cross, main) };
            match &item.source {
                FlexSource::Text(pieces) => {
                    let width =
                        width.unwrap_or_else(|| text_intrinsic_widths(pieces, text_context).1);
                    let mut layout =
                        layout_text_item(pieces, node.node, width, text_context, box_opacity);
                    if let Some(height) = height {
                        layout.rect.height = height;
                    }
                    Some(Rc::new(layout))
                }
                _ => layout_element_rc(ElementLayoutInput {
                    node: item.source.subject().expect("element source"),
                    containing_x: 0.0,
                    containing_y: 0.0,
                    containing_width: width.map_or(content_width, |width| {
                        width
                            + item.padding.left
                            + item.padding.right
                            + item.border.left
                            + item.border.right
                            + item.margin.left
                            + item.margin.right
                    }),
                    containing_height: if row { available_cross } else { available_main },
                    size_override: (width, height),
                    floats: None,
                    list_ordinal: 1,
                    parent: child_parent.clone(),
                    context: LayoutContext {
                        viewport,
                        containing_block: item_block,
                        mode: LayoutMode::Flow,
                        stylesheet,
                        style_state,
                        track_viewport,
                    },
                    pre_style: Some((item.style.clone(), item.style_momentary)),
                }),
            }
        };
    // the content width an item takes at its narrowest or widest, measured only when asked
    let intrinsic_width_of = |item: &FlexItem<'_>, minimum: bool| -> f32 {
        match &item.source {
            FlexSource::Text(pieces) => {
                let (min, max) = text_intrinsic_widths(pieces, text_context);
                if minimum { min } else { max }
            }
            _ => {
                let child = item.source.subject().expect("element source");
                let extras = item.padding.left
                    + item.padding.right
                    + item.border.left
                    + item.border.right
                    + item.margin.left
                    + item.margin.right;
                (intrinsic_width(
                    MaxContentInput {
                        node: child,
                        stylesheet,
                        style_state,
                        parent: child_parent.clone(),
                        containing_width: content_width,
                        own_width: false,
                        definite: true,
                        pre_style: Some((item.style.clone(), item.style_momentary)),
                    },
                    minimum,
                ) - extras)
                    .max(0.0)
            }
        }
    };

    // flex base and hypothetical main sizes
    for item in &mut items {
        let inner = item.main_inner(row);
        let border_box = item.style.box_sizing == crate::css::BoxSizing::BorderBox;
        let to_content = |size: f32| {
            if border_box {
                (size - inner).max(0.0)
            } else {
                size
            }
        };
        let resolve_main = |length: Length| {
            if length.has_percent() {
                available_main.and_then(|basis| length.resolve(basis, item.font_size))
            } else {
                length.resolve(0.0, item.font_size)
            }
        };
        let main_property = if row {
            item.style.width
        } else {
            item.style.height
        };
        let mut min_content = None;
        let mut get_min = |item: &FlexItem<'_>| -> f32 {
            *min_content.get_or_insert_with(|| intrinsic_width_of(item, true))
        };
        item.base =
            match resolve_main(item.style.flex_basis).or_else(|| resolve_main(main_property)) {
                Some(size) => to_content(size),
                None if row && item.style.content_size[0] == ContentSize::Min => get_min(item),
                None if row => intrinsic_width_of(item, false),
                None => {
                    let cross =
                        (content_width - item.cross_margins(row) - item.cross_inner(row)).max(0.0);
                    let measured = lay_out(item, None, Some(cross));
                    let base = measured
                        .as_ref()
                        .map_or(0.0, |layout| (layout.rect.height - inner).max(0.0));
                    item.layout = measured;
                    base
                }
            };
        let min_property = if row {
            item.style.min_width
        } else {
            item.style.min_height
        };
        let max_property = if row {
            item.style.max_width
        } else {
            item.style.max_height
        };
        item.max_main = resolve_main(max_property).map_or(f32::INFINITY, to_content);
        // an auto minimum keeps an item from shrinking below its longest word
        let specified = resolve_main(main_property).map(to_content);
        item.min_main = match resolve_main(min_property) {
            Some(size) => to_content(size),
            None if row && item.style.overflow == Overflow::Visible => {
                // a non-flexing item with a definite main size inside max stays frozen at base
                if resolve_main(item.style.flex_basis).is_none()
                    && specified.is_some()
                    && item.base <= item.max_main
                    && item.style.flex_shrink == 0.0
                    && item.style.flex_grow == 0.0
                {
                    0.0
                } else {
                    let min_width = get_min(item);
                    specified.map_or(min_width, |specified| specified.min(min_width))
                }
            }
            None => 0.0,
        };
        item.hypothetical = item.base.min(item.max_main).max(item.min_main);
        item.target = item.hypothetical;
    }

    // collect items into contiguous line ranges
    let wrap = style.flex_wrap != crate::css::FlexWrap::NoWrap;
    let mut lines: Vec<std::ops::Range<usize>> = Vec::with_capacity(1);
    match available_main.filter(|_| wrap) {
        Some(limit) => {
            let mut start = 0_usize;
            let mut used = 0.0;
            for (index, item) in items.iter().enumerate() {
                let outer = item.outer_hypothetical(row);
                let gap = if index == start { 0.0 } else { main_gap };
                if index > start && used + gap + outer > limit {
                    lines.push(start..index);
                    start = index;
                    used = outer;
                } else {
                    used += gap + outer;
                }
            }
            if start < items.len() {
                lines.push(start..items.len());
            }
        }
        None => lines.push(0..items.len()),
    }

    // resolve flexible lengths line by line
    let line_main_size = |items: &[FlexItem<'_>], line: &std::ops::Range<usize>| {
        items[line.clone()]
            .iter()
            .map(|item| item.outer_hypothetical(row))
            .sum::<f32>()
            + main_gap * line.len().saturating_sub(1) as f32
    };
    let content_main = lines
        .iter()
        .map(|line| line_main_size(&items, line))
        .fold(0.0, f32::max);
    let container_main = available_main.unwrap_or(if row {
        content_main.min(width_bounds.1).max(width_bounds.0)
    } else {
        content_main.min(height_bounds.1).max(height_bounds.0)
    });
    // a column whose min-height or max-height moved its height flexes its items into it
    let main_definite = available_main.is_some() || container_main != content_main;
    if main_definite {
        for line in &lines {
            let gaps = main_gap * line.len().saturating_sub(1) as f32;
            resolve_flexible_lengths(&mut items[line.clone()], container_main, gaps, row);
        }
    }

    // hypothetical cross sizes: lay out at the resolved main size
    let single_line = lines.len() == 1 && !wrap;
    for item in &mut items {
        let explicit_cross = if row {
            resolve_height(item.style.height, available_cross, item.font_size)
        } else {
            item.style
                .width
                .resolve(available_width.unwrap_or(content_width), item.font_size)
        };
        let cross = match explicit_cross {
            Some(_) => None,
            None if !row && available_cross.is_some() => {
                // a column item without a width is stretched or shrinks to its content
                let stretch = item.align(style.align_items) == AlignItems::Stretch
                    && !item.auto_margins[2]
                    && !item.auto_margins[3];
                let available = (available_cross.unwrap_or(content_width)
                    - item.cross_margins(row)
                    - item.cross_inner(row))
                .max(0.0);
                Some(if stretch {
                    available
                } else {
                    intrinsic_width_of(item, false).min(available)
                })
            }
            None => None,
        };
        let reuse = !row
            && available_cross.is_some()
            && item.layout.is_some()
            && explicit_cross.is_none()
            && cross
                == Some(
                    (available_cross.unwrap_or(content_width)
                        - item.cross_margins(row)
                        - item.cross_inner(row))
                    .max(0.0),
                )
            && (item.target - item.base).abs() <= 0.01;
        if !reuse {
            item.layout = lay_out(item, Some(item.target), cross);
        }
    }

    // line cross sizes
    let mut line_cross = lines
        .iter()
        .map(|line| {
            items[line.clone()]
                .iter()
                .map(|item| item.laid_cross(row) + item.cross_margins(row))
                .fold(0.0, f32::max)
        })
        .collect::<Vec<_>>();
    let bound_cross = |cross: f32| {
        if row {
            cross.min(height_bounds.1).max(height_bounds.0)
        } else if vertical {
            cross.min(width_bounds.1).max(width_bounds.0)
        } else {
            cross
        }
    };
    if single_line {
        line_cross[0] = available_cross.unwrap_or_else(|| bound_cross(line_cross[0]));
    }
    let cross_used =
        line_cross.iter().sum::<f32>() + cross_gap * lines.len().saturating_sub(1) as f32;
    let container_cross = available_cross.unwrap_or_else(|| bound_cross(cross_used));
    // align-content shares leftover cross space among lines
    let free_cross = container_cross - cross_used;
    let (mut cross_cursor, line_extra) = if lines.len() > 1 || wrap {
        match style.align_content {
            crate::css::AlignContent::Stretch if free_cross > 0.0 => {
                let extra = free_cross / lines.len() as f32;
                for size in &mut line_cross {
                    *size += extra;
                }
                (0.0, 0.0)
            }
            crate::css::AlignContent::Stretch | crate::css::AlignContent::FlexStart => (0.0, 0.0),
            crate::css::AlignContent::FlexEnd => (free_cross, 0.0),
            crate::css::AlignContent::Center => (free_cross / 2.0, 0.0),
            crate::css::AlignContent::SpaceBetween => {
                justify_offsets(JustifyContent::SpaceBetween, free_cross, lines.len())
            }
            crate::css::AlignContent::SpaceAround => {
                justify_offsets(JustifyContent::SpaceAround, free_cross, lines.len())
            }
            crate::css::AlignContent::SpaceEvenly => {
                justify_offsets(JustifyContent::SpaceEvenly, free_cross, lines.len())
            }
        }
    } else {
        (0.0, 0.0)
    };

    let mut children = Vec::with_capacity(items.len());
    for (line_index, line) in lines.iter().enumerate() {
        let cross_size = line_cross[line_index];
        // stretched items take the line's cross size
        for item in &mut items[line.clone()] {
            let explicit_cross = if row {
                item.style.height != Length::Auto
            } else {
                item.style.width != Length::Auto
            };
            let stretch = item.align(style.align_items) == AlignItems::Stretch
                && !explicit_cross
                && !item.auto_margins[2]
                && !item.auto_margins[3];
            if stretch && (row || (vertical && available_cross.is_none())) {
                let inner = item.cross_inner(row);
                let cross = (cross_size - item.cross_margins(row) - inner).max(0.0);
                let already = item.layout.as_ref().is_some_and(|layout| {
                    let current = if row {
                        layout.rect.height
                    } else {
                        layout.rect.width
                    };
                    (current - inner - cross).abs() <= 0.01
                });
                if !already {
                    item.layout = lay_out(item, Some(item.target), Some(cross));
                }
            }
        }
        let used = items[line.clone()]
            .iter()
            .map(|item| item.outer_target(row))
            .sum::<f32>()
            + main_gap * line.len().saturating_sub(1) as f32;
        let mut free = container_main - used;
        let auto_count = items[line.clone()]
            .iter()
            .map(|item| {
                let margins = item.auto_margins;
                usize::from(margins[0]) + usize::from(margins[1])
            })
            .sum::<usize>();
        // auto margins take positive free space before justify-content sees it
        let auto_share = if auto_count > 0 && free > 0.0 {
            let share = free / auto_count as f32;
            free = 0.0;
            share
        } else {
            0.0
        };
        let (start, between) = justify_offsets(style.justify_content, free, line.len());
        // in a row, baseline-aligned items share the lowest of their baselines
        let line_baseline = items[line.clone()]
            .iter()
            .filter(|item| {
                row && !vertical && item.align(style.align_items) == AlignItems::Baseline
            })
            .filter_map(|item| Some(item.margin.top + baseline_offset(item.layout.as_ref()?)))
            .fold(0.0_f32, f32::max);
        let mut cursor = start;
        for item in &mut items[line.clone()] {
            let Some(mut child) = item.layout.take() else {
                continue;
            };
            let (phys_ms, phys_me) = if row {
                (item.margin.left, item.margin.right)
            } else {
                (item.margin.top, item.margin.bottom)
            };
            let (main_start_margin, main_end_margin) = if main_reverse {
                (phys_me, phys_ms)
            } else {
                (phys_ms, phys_me)
            };
            let (phys_cs, phys_ce) = if row {
                (item.margin.top, item.margin.bottom)
            } else {
                (item.margin.left, item.margin.right)
            };
            let (cross_start_margin, cross_end_margin) = if cross_reverse {
                (phys_ce, phys_cs)
            } else {
                (phys_cs, phys_ce)
            };
            let start_auto = if item.auto_margins[0] {
                auto_share
            } else {
                0.0
            };
            let end_auto = if item.auto_margins[1] {
                auto_share
            } else {
                0.0
            };
            let main_size = if row {
                child.rect.width
            } else {
                child.rect.height
            };
            let cross_box = if row {
                child.rect.height
            } else {
                child.rect.width
            };
            let outer_cross = cross_box + cross_start_margin + cross_end_margin;
            let cross_offset = match (item.auto_margins[2], item.auto_margins[3]) {
                (true, true) => ((cross_size - outer_cross) / 2.0).max(0.0),
                (true, false) => (cross_size - outer_cross).max(0.0),
                (false, true) => 0.0,
                (false, false)
                    if row
                        && !vertical
                        && item.align(style.align_items) == AlignItems::Baseline =>
                {
                    line_baseline - cross_start_margin - baseline_offset(&child)
                }
                (false, false) => {
                    align_offset(item.align(style.align_items), cross_size, outer_cross)
                }
            };
            let main_position = cursor + start_auto + main_start_margin;
            // a reversed axis runs from the main end
            let main_position = if main_reverse {
                container_main - main_position - main_size
            } else {
                main_position
            };
            let cross_position = cross_cursor + cross_offset + cross_start_margin;
            let cross_position = if cross_reverse {
                container_cross - cross_position - cross_box
            } else {
                cross_position
            };
            let (desired_x, desired_y) = if row {
                (content_x + main_position, content_y + cross_position)
            } else {
                (content_x + cross_position, content_y + main_position)
            };
            let (offset_x, offset_y) = (desired_x - child.rect.x, desired_y - child.rect.y);
            if offset_x != 0.0 || offset_y != 0.0 {
                translate_layout_box(Rc::make_mut(&mut child), offset_x, offset_y);
            }
            cursor += main_start_margin
                + main_size
                + main_end_margin
                + start_auto
                + end_auto
                + main_gap
                + between;
            children.push(child);
        }
        cross_cursor += cross_size + cross_gap + line_extra;
    }
    let content_height = if row { container_cross } else { container_main };
    let rect = Rect {
        width: if vertical {
            let horizontal_inner = padding.left + padding.right + border.left + border.right;
            let gutter = (rect.width - (content_width + horizontal_inner)).max(0.0);
            let final_width = if row { container_main } else { container_cross };
            final_width + horizontal_inner + gutter
        } else {
            rect.width
        },
        height: content_height + padding.top + padding.bottom + border.top + border.bottom,
        ..rect
    };
    let flags = child_flags(&children);
    let has_child_shift = flags.has_child_shift;
    let has_sticky = style.position == Position::Sticky || flags.has_sticky;
    let has_stacking_descendant = flags.has_stacking_descendant;
    let filters = crate::filter::Filters::of(style, font_size);
    let has_backdrop_filter = !filters.backdrop.is_empty() || flags.has_backdrop_filter;
    let has_blend_descendant = flags.has_blend_descendant;
    let has_blend_subtree =
        style.mix_blend_mode != crate::css::BlendMode::Normal || flags.has_blend_subtree;
    let has_auto_visibility =
        style.content_visibility == ContentVisibility::Auto || flags.has_auto_visibility;
    let has_anchor_data = style.anchor.is_some() || flags.has_anchor_data;
    let mut layout = LayoutBox {
        node: node.node,
        tag: node.name().to_string(),
        rect,
        background: style.background,
        backgrounds: style.layers(),
        masks: style.mask_layers(),
        background_clip_text: style.background_clip_text,
        object_fit: style.object_fit,
        object_position: style.object_position.map(Box::new),
        top_layer: false,
        transform: None,
        backface_hidden: style.backface_hidden,
        preserve_3d: preserves_3d(style, box_opacity),
        clip_path: None,
        radii: resolve_corner_radii(style.border_radius, rect.width, rect.height, font_size),
        opacity: box_opacity,
        mix_blend_mode: style.mix_blend_mode,
        shadows: resolve_shadows(style.shadows, content_width, font_size),
        filters,
        border: BoxBorder::of(style),
        outline: box_outline(style),
        text: Vec::new(),
        control_value: None,
        control_selection: None,
        control_focused: false,
        control_text_origin: None,
        children,
        position: style.position,
        visual_offset: (0.0, 0.0),
        z_index: positioned_z_index(style),
        creates_stacking_context: creates_stacking_context(style) || box_opacity < 1.0,
        sticky_inset: (style.position == Position::Sticky).then(|| Box::new(style.inset)),
        font_size,
        overflow: style.overflow,
        overflow_axes: style.overflow_axes(),
        visible: style.visibility == Visibility::Visible,
        pointer_events: style.pointer_events,
        selectable: style.selectable,
        cursor: style.cursor,
        floated: false,
        inline: false,
        control: None,
        selection: None,
        selection_color: None,
        scroll_content: Size::default(),
        scroll_offset: (0.0, 0.0),
        svg: None,
        stable_gutter: style.scrollbar_gutter,
        flow_meta: BoxFlowMeta::None,
        scrollbar: scrollbar_for(
            stylesheet,
            (node.document, node.node),
            style,
            font_size,
            style_state,
        ),
        margin,
        child_shift: (0.0, 0.0),
        has_child_shift,
        has_sticky,
        has_stacking_descendant,
        has_backdrop_filter,
        has_blend_descendant,
        has_blend_subtree,
        has_auto_visibility,
        has_anchor_data,
    };
    if row {
        layout.flow_meta = layout
            .children
            .iter()
            .find(|item| !item.position.is_out_of_flow())
            .map_or(BoxFlowMeta::None, |item| {
                BoxFlowMeta::RowBaseline(
                    first_baseline(item).unwrap_or(item.rect.y + item.rect.height) - layout.rect.y,
                )
            });
    }
    if mode != LayoutMode::Flow {
        position_layout_box(
            &mut layout,
            style,
            mode,
            if mode == LayoutMode::Fixed {
                viewport_block(viewport)
            } else {
                inherited_containing_block
            },
            font_size,
        );
    }
    apply_relative_offset(&mut layout, style, inherited_containing_block, font_size);
    apply_transform(&mut layout, style, font_size);
    let positioned_block = padding_block(&layout);
    append_positioned_to(
        &mut layout,
        positioned,
        PositionedLayoutContext {
            containing_block: if style.position == Position::Static
                && style.content_visibility == ContentVisibility::Visible
                && !style.transform_style_3d
                && style.perspective.is_none()
            {
                inherited_containing_block
            } else {
                positioned_block
            },
            viewport: viewport_block(viewport),
            viewport_size: viewport,
            parent: child_parent,
            stylesheet,
            style_state,
            track_viewport,
        },
    );
    apply_perspective(&mut layout, style, font_size);
    finalize_scroll(&mut layout, padding, style_state);
    layout
}

fn layout_grid_element(input: GridLayoutInput<'_>) -> LayoutBox {
    if input.style.writing_mode.is_vertical() {
        return layout_vertical_grid_element(input);
    }
    let _profile = crate::profile::scope("layout: grid");
    let GridLayoutInput {
        content_height,
        height_bounds,
        explicit_width: _,
        width_bounds: _,
        parent_opacity,
        parent_text,
        node,
        style,
        stylesheet,
        style_state,
        margin,
        padding,
        border,
        rect,
        content_x,
        content_y,
        content_width,
        font_size,
        viewport,
        containing_block,
        inherited_containing_block,
        mode,
        track_viewport,
    } = input;
    let child_text = parent_text.child(style);
    let child_parent = ParentStyle {
        font_size,
        color: style.color,
        weight: style.font_weight,
        text: child_text.clone(),
        opacity: 1.0,
    };
    let box_opacity = style.opacity * parent_opacity;
    let item_block = if style.position == Position::Static {
        inherited_containing_block
    } else {
        containing_block
    };
    let column_gap = style
        .gap
        .resolve(content_width, font_size)
        .unwrap_or(0.0)
        .max(0.0);
    let row_gap = style
        .row_gap
        .resolve(content_height.unwrap_or(0.0), font_size)
        .unwrap_or(0.0)
        .max(0.0);

    // the items, element children and runs of text, in order-modified document order
    let generated = node.generated_content(stylesheet, style_state);
    let mut items = Vec::new();
    let mut positioned = Vec::new();
    let mut pending_text: Option<(Option<NodeId>, &str)> = None;
    let mut run: Vec<(Option<NodeId>, &str)> = Vec::new();
    let mut has_text_item = false;
    // an anonymous item inherits text styles and none of the container's box or placement
    let mut anonymous_style: Option<Rc<Style>> = None;
    let build_grid_item = |source, child_style: Rc<Style>, style_momentary: bool| -> GridItem<'_> {
        let child_font_size = child_style
            .font_size
            .resolve(font_size, font_size)
            .unwrap_or(font_size)
            .max(0.0);
        let margin = resolve_margins(child_style.margin, content_width, child_font_size);
        let padding = resolve_edges(child_style.padding, content_width, child_font_size);
        let border = used_border(&child_style);
        GridItem {
            source,
            style: child_style,
            style_momentary,
            margin,
            padding,
            border,
            area: [(0, 1); 2],
            width: None,
            layout: None,
        }
    };
    fn flush_text_pieces<'t>(
        pending: &mut Option<(Option<NodeId>, &'t str)>,
        run: &mut Vec<(Option<NodeId>, &'t str)>,
    ) -> Option<Vec<(Option<NodeId>, &'t str)>> {
        if run.is_empty() {
            match pending.take() {
                Some((n, v)) if !v.trim().is_empty() => Some(vec![(n, v)]),
                _ => None,
            }
        } else if run.iter().any(|(_, value)| !value.trim().is_empty()) {
            Some(std::mem::take(run))
        } else {
            run.clear();
            None
        }
    }
    let anon_grid_style = |slot: &mut Option<Rc<Style>>| -> Rc<Style> {
        slot.get_or_insert_with(|| {
            let mut anon = *style;
            anon.margin = Edges::zero();
            anon.padding = Edges::zero();
            anon.width = Length::Auto;
            anon.height = Length::Auto;
            anon.border = [BorderSide::INITIAL; 4];
            anon.order = 0;
            anon.align_self = None;
            anon.justify_self = None;
            anon.grid_column = GridPlacement::AUTO;
            anon.grid_row = GridPlacement::AUTO;
            Rc::new(anon)
        })
        .clone()
    };
    node.for_each_child(
        &generated,
        stylesheet,
        &child_parent,
        style_state,
        |child| match child {
            Child::Text(text_node, value) => {
                if run.is_empty() {
                    if let Some(first) = pending_text.take() {
                        run.push(first);
                        run.push((text_node, value));
                    } else {
                        pending_text = Some((text_node, value));
                    }
                } else {
                    run.push((text_node, value));
                }
            }
            Child::Element(child) => {
                let before_style = crate::css::moment_reports();
                let child_style =
                    stylesheet.style_for_rc(child.style_context(&child_parent, style_state));
                let child_momentary = crate::css::moment_reports() != before_style;
                if child_style.display == Display::None {
                    return;
                }
                if let Some(pieces) = flush_text_pieces(&mut pending_text, &mut run) {
                    has_text_item = true;
                    items.push(build_grid_item(
                        FlexSource::Text(pieces),
                        anon_grid_style(&mut anonymous_style),
                        false,
                    ));
                }
                if child_style.position.is_out_of_flow() {
                    positioned.push(child);
                    return;
                }
                items.push(build_grid_item(
                    FlexSource::Element(child),
                    child_style,
                    child_momentary,
                ));
            }
        },
    );
    if let Some(pieces) = flush_text_pieces(&mut pending_text, &mut run) {
        has_text_item = true;
        items.push(build_grid_item(
            FlexSource::Text(pieces),
            anon_grid_style(&mut anonymous_style),
            false,
        ));
    }
    let line_height = if has_text_item {
        used_line_height(style, font_size)
    } else {
        0.0
    };
    let text_context = InlineContext {
        font_size,
        line_height,
        color: text_color(style),
        weight: style.font_weight,
        text: *child_text,
        opacity: 1.0,
        content_width,
        content_x: 0.0,
        align: style.text_align,
        raise: 0.0,
    };
    if items.iter().any(|item| item.style.order != 0) {
        items.sort_by_key(|item| item.style.order);
    }

    // the explicit grid, then every item's area in it
    let areas = style.grid_template_areas.map();
    let mut columns = explicit_grid_tracks(
        &style.grid_template_columns.list(),
        Some(content_width),
        column_gap,
        font_size,
    );
    let mut rows = explicit_grid_tracks(
        &style.grid_template_rows.list(),
        content_height,
        row_gap,
        font_size,
    );
    let auto_columns = implicit_track_sizes(style.grid_auto_columns);
    let auto_rows = implicit_track_sizes(style.grid_auto_rows);
    columns.pad_to(areas.columns, &auto_columns);
    rows.pad_to(areas.rows, &auto_rows);
    for area in &areas.areas {
        rows.names
            .push((area.rows.0, format!("{}-start", area.name)));
        rows.names.push((area.rows.1, format!("{}-end", area.name)));
        columns
            .names
            .push((area.columns.0, format!("{}-start", area.name)));
        columns
            .names
            .push((area.columns.1, format!("{}-end", area.name)));
    }
    let placements = items
        .iter()
        .map(|item| {
            [
                resolve_grid_placement(item.style.grid_column, &columns),
                resolve_grid_placement(item.style.grid_row, &rows),
            ]
        })
        .collect::<Vec<_>>();
    let (placed, counts, shift) = place_grid_items(
        &placements,
        [columns.tracks.len(), rows.tracks.len()],
        style.grid_auto_flow_column,
        style.grid_auto_flow_dense,
        [false, false],
    );
    for (item, area) in items.iter_mut().zip(placed) {
        item.area = area;
    }
    let column_tracks = columns.all_tracks(counts[0], shift[0], &auto_columns);
    let row_tracks = rows.all_tracks(counts[1], shift[1], &auto_rows);
    let column_collapsed = collapsed_tracks(&columns, counts[0], shift[0], &items, 0);
    let row_collapsed = collapsed_tracks(&rows, counts[1], shift[1], &items, 1);

    let subgrid_env = SubgridEnv {
        stylesheet,
        style_state,
        viewport,
        containing_block: item_block,
        track_viewport,
    };
    let has_subgrid = items
        .iter()
        .any(|item| is_subgrid_item(item, 0) || is_subgrid_item(item, 1));
    let mut subgrids: Vec<Option<Box<PreparedSubgrid<'_>>>> = if has_subgrid {
        items
            .iter()
            .map(|item| {
                let sub_col = is_subgrid_item(item, 0);
                let sub_row = is_subgrid_item(item, 1);
                if !sub_col && !sub_row {
                    return None;
                }
                let FlexSource::Element(child_node) = item.source else {
                    return None;
                };
                let col_names = if sub_col {
                    slice_line_names(&columns.names, shift[0], item.area[0])
                } else {
                    Vec::new()
                };
                let row_names = if sub_row {
                    slice_line_names(&rows.names, shift[1], item.area[1])
                } else {
                    Vec::new()
                };
                Some(Box::new(prepare_subgrid_item(
                    child_node,
                    item,
                    &child_parent,
                    [sub_col, sub_row],
                    [item.area[0].1, item.area[1].1],
                    [column_gap, row_gap],
                    (col_names, row_names),
                    content_width,
                    content_height,
                    &subgrid_env,
                )))
            })
            .collect()
    } else {
        Vec::new()
    };
    let has_col_subgrid = subgrids
        .iter()
        .any(|sub| sub.as_ref().is_some_and(|sub| sub.subgridded[0]));
    let has_row_subgrid = subgrids
        .iter()
        .any(|sub| sub.as_ref().is_some_and(|sub| sub.subgridded[1]));

    let justify = |item: &GridItem<'_>| {
        let (start_m, end_m) = if style.rtl {
            (item.style.margin.right, item.style.margin.left)
        } else {
            (item.style.margin.left, item.style.margin.right)
        };
        auto_margin_alignment(start_m, end_m)
            .unwrap_or(item.style.justify_self.unwrap_or(style.justify_items))
    };
    let align = |item: &GridItem<'_>| {
        auto_margin_alignment(item.style.margin.top, item.style.margin.bottom)
            .unwrap_or(item.style.align_self.unwrap_or(style.align_items))
    };
    // an item's outer min-content or max-content width, measured lazily per axis demand; its
    // grid area is what the tracks being sized make, so a percentage width counts as auto
    let mut cached_intrinsic: Vec<(Option<f32>, Option<f32>)> = vec![(None, None); items.len()];
    let measure_grid_intrinsic = |item: &GridItem<'_>, minimum: bool| -> f32 {
        match &item.source {
            FlexSource::Text(pieces) => {
                let (min, max) = text_intrinsic_widths(pieces, text_context);
                if minimum { min } else { max }
            }
            _ => intrinsic_width(
                MaxContentInput {
                    node: item.source.subject().expect("element source"),
                    stylesheet,
                    style_state,
                    parent: child_parent.clone(),
                    containing_width: content_width,
                    own_width: true,
                    definite: false,
                    pre_style: Some((item.style.clone(), item.style_momentary)),
                },
                minimum,
            ),
        }
    };

    let column_sizes = if !has_col_subgrid {
        let column_items = items
            .iter()
            .map(|item| (item.area[0].0, item.area[0].1))
            .collect::<Vec<_>>();
        size_grid_tracks(
            GridAxis {
                tracks: &column_tracks,
                collapsed: &column_collapsed,
                available: Some(content_width),
                gap: column_gap,
                font_size,
                stretch: style.justify_content == JustifyContent::FlexStart,
            },
            &column_items,
            &mut |index, need| {
                grid_item_width_contribution(
                    &items[index],
                    text_context,
                    &child_parent,
                    content_width,
                    font_size,
                    (stylesheet, style_state),
                    need,
                    &mut cached_intrinsic[index],
                )
            },
        )
    } else {
        let mut contributors = Vec::new();
        for (index, item) in items.iter().enumerate() {
            if let Some(sub) = subgrids[index].as_deref()
                && sub.subgridded[0]
            {
                let start_mbp = sub.margin.left + sub.border.left + sub.padding.left;
                let end_mbp = sub.margin.right + sub.border.right + sub.padding.right;
                let mut path = vec![index];
                collect_subgrid_contributors(
                    sub,
                    0,
                    item.area[0].0,
                    (start_mbp, end_mbp),
                    &mut path,
                    &mut contributors,
                );
            } else {
                contributors.push(TrackContributor::Direct(index, item.area[0]));
            }
        }
        let spans = contributors
            .iter()
            .map(TrackContributor::span)
            .collect::<Vec<_>>();
        let mut sub_caches: Vec<(Option<f32>, Option<f32>)> =
            vec![(None, None); contributors.len()];
        size_grid_tracks(
            GridAxis {
                tracks: &column_tracks,
                collapsed: &column_collapsed,
                available: Some(content_width),
                gap: column_gap,
                font_size,
                stretch: style.justify_content == JustifyContent::FlexStart,
            },
            &spans,
            &mut |contrib_index, need| match &contributors[contrib_index] {
                TrackContributor::Direct(index, _) => grid_item_width_contribution(
                    &items[*index],
                    text_context,
                    &child_parent,
                    content_width,
                    font_size,
                    (stylesheet, style_state),
                    need,
                    &mut cached_intrinsic[*index],
                ),
                TrackContributor::SubgridEdge(_, size) => [*size, *size, *size],
                TrackContributor::SubgridLeaf { path, extra, .. } => {
                    let (owner, leaf) = lookup_subgrid_leaf(&subgrids, path);
                    let raw = grid_item_width_contribution(
                        leaf,
                        owner.text_context,
                        &owner.child_parent,
                        content_width,
                        owner.font_size,
                        (stylesheet, style_state),
                        need,
                        &mut sub_caches[contrib_index],
                    );
                    raw.map(|value| (value + *extra).max(0.0))
                }
            },
        )
    };
    let column_offsets = grid_track_offsets(
        &column_sizes,
        &column_collapsed,
        column_gap,
        content_width,
        style.justify_content,
    );

    // leading fixed-length rows settle at known offsets before content-sized tracks run, so
    // items placed there lay out at their final coordinates without a deferred shift
    let mut fixed_row_y = vec![None; row_tracks.len()];
    if matches!(
        style.align_content,
        AlignContent::Stretch | AlignContent::FlexStart
    ) {
        let mut cursor = 0.0_f32;
        let mut first_open = true;
        for (index, track) in row_tracks.iter().enumerate() {
            if row_collapsed.get(index).copied().unwrap_or(false) {
                fixed_row_y[index] = Some(cursor);
                continue;
            }
            if !first_open {
                cursor += row_gap;
            }
            fixed_row_y[index] = Some(cursor);
            first_open = false;
            let definite = |breadth: Breadth| match breadth {
                Breadth::Length(length) if !length.has_percent() => {
                    length.resolve(0.0, font_size).map(|size| size.max(0.0))
                }
                Breadth::Length(length) => content_height
                    .and_then(|basis| length.resolve(basis, font_size).map(|size| size.max(0.0))),
                _ => None,
            };
            let (Some(min), Some(max)) = (definite(track.min), definite(track.max)) else {
                break;
            };
            if (max - min).abs() > 0.001 {
                break;
            }
            cursor += min;
        }
    }

    // lays an item out in its column span, at a content-box width and height when decided
    let lay_out = |item: &GridItem<'_>,
                   origin: (f32, f32),
                   cell_width: f32,
                   cell_height: Option<f32>,
                   height: Option<f32>|
     -> Option<Rc<LayoutBox>> {
        match &item.source {
            FlexSource::Text(pieces) => {
                let mut layout = layout_text_item(
                    pieces,
                    node.node,
                    item.width.unwrap_or(cell_width),
                    text_context,
                    box_opacity,
                );
                if let Some(height) = height {
                    layout.rect.height = height;
                }
                Some(Rc::new(layout))
            }
            _ => layout_element_rc(ElementLayoutInput {
                node: item.source.subject().expect("element source"),
                containing_x: origin.0,
                containing_y: origin.1,
                containing_width: cell_width,
                containing_height: cell_height,
                size_override: (item.width, height),
                floats: None,
                list_ordinal: 1,
                parent: child_parent.clone(),
                context: LayoutContext {
                    viewport,
                    containing_block: item_block,
                    mode: LayoutMode::Flow,
                    stylesheet,
                    style_state,
                    track_viewport,
                },
                pre_style: Some((item.style.clone(), item.style_momentary)),
            }),
        }
    };
    let span_size = |offsets: &[f32], sizes: &[f32], (start, span): (usize, usize)| {
        let end = start + span - 1;
        offsets[end] + sizes[end] - offsets[start]
    };
    let make_col_slice = |area: (usize, usize)| -> SubgridAxisSlice {
        let (start, span) = area;
        SubgridAxisSlice {
            tracks: (start..start + span)
                .map(|track| {
                    (
                        content_x + column_offsets[track],
                        content_x + column_offsets[track] + column_sizes[track],
                    )
                })
                .collect(),
            collapsed: column_collapsed[start..start + span].to_vec(),
            parent_gap: column_gap,
        }
    };
    for (index, item) in items.iter_mut().enumerate() {
        let cell_width = span_size(&column_offsets, &column_sizes, item.area[0]);
        if has_subgrid && let Some(sub) = subgrids[index].as_deref_mut() {
            let col_slice = sub.subgridded[0].then(|| make_col_slice(item.area[0]));
            if sub.subgridded[1] {
                let x_origin = content_x + column_offsets[item.area[0].0];
                prepare_subgrid_for_rows(
                    sub,
                    col_slice.as_ref(),
                    (x_origin, cell_width),
                    box_opacity,
                    &subgrid_env,
                );
            } else {
                let y_origin = content_y
                    + fixed_row_y
                        .get(item.area[1].0)
                        .copied()
                        .flatten()
                        .unwrap_or(0.0);
                let sub_box = finalize_subgrid(
                    sub,
                    col_slice.as_ref(),
                    None,
                    (
                        content_x + column_offsets[item.area[0].0],
                        y_origin,
                        cell_width,
                    ),
                    None,
                    box_opacity,
                    &subgrid_env,
                );
                item.layout = Some(Rc::new(sub_box));
            }
            continue;
        }
        // a stretched element fills its area as a block fills its container
        let width = match (&item.source, justify(item)) {
            (FlexSource::Element(_) | FlexSource::Generated(..), AlignItems::Stretch) => None,
            _ if item.style.width != Length::Auto => None,
            (FlexSource::Text(_), AlignItems::Stretch) => Some(cell_width),
            (_, _) => {
                let extras = item.margin.left
                    + item.margin.right
                    + item.padding.left
                    + item.padding.right
                    + item.border.left
                    + item.border.right;
                let cache = cached_intrinsic[index];
                let minimum = cache
                    .0
                    .unwrap_or_else(|| measure_grid_intrinsic(item, true));
                let maximum = cache
                    .1
                    .unwrap_or_else(|| measure_grid_intrinsic(item, false));
                let extras = if matches!(item.source, FlexSource::Text(_)) {
                    0.0
                } else {
                    extras
                };
                Some((maximum.min(cell_width).max(minimum) - extras).max(0.0))
            }
        };
        item.width = width;
        let origin = (
            content_x + column_offsets[item.area[0].0],
            content_y
                + fixed_row_y
                    .get(item.area[1].0)
                    .copied()
                    .flatten()
                    .unwrap_or(0.0),
        );
        item.layout = lay_out(item, origin, cell_width, None, None);
    }

    let row_contributors = if has_row_subgrid {
        let mut contributors = Vec::new();
        for (index, item) in items.iter().enumerate() {
            if let Some(sub) = subgrids[index].as_deref()
                && sub.subgridded[1]
            {
                let start_mbp = sub.margin.top + sub.border.top + sub.padding.top;
                let end_mbp = sub.margin.bottom + sub.border.bottom + sub.padding.bottom;
                let mut path = vec![index];
                collect_subgrid_contributors(
                    sub,
                    1,
                    item.area[1].0,
                    (start_mbp, end_mbp),
                    &mut path,
                    &mut contributors,
                );
            } else {
                contributors.push(TrackContributor::Direct(index, item.area[1]));
            }
        }
        Some(contributors)
    } else {
        None
    };
    let row_items = match &row_contributors {
        Some(contributors) => contributors
            .iter()
            .map(TrackContributor::span)
            .collect::<Vec<_>>(),
        None => items
            .iter()
            .map(|item| (item.area[1].0, item.area[1].1))
            .collect::<Vec<_>>(),
    };
    let size_rows = |available: Option<f32>| {
        size_grid_tracks(
            GridAxis {
                tracks: &row_tracks,
                collapsed: &row_collapsed,
                available,
                gap: row_gap,
                font_size,
                stretch: style.align_content == AlignContent::Stretch,
            },
            &row_items,
            &mut |index, _| match &row_contributors {
                None => grid_item_row_contribution(&items[index], font_size),
                Some(contributors) => match &contributors[index] {
                    TrackContributor::Direct(item_index, _) => {
                        grid_item_row_contribution(&items[*item_index], font_size)
                    }
                    TrackContributor::SubgridEdge(_, size) => [*size, *size, *size],
                    TrackContributor::SubgridLeaf { path, extra, .. } => {
                        let (owner, leaf) = lookup_subgrid_leaf(&subgrids, path);
                        grid_item_row_contribution(leaf, owner.font_size)
                            .map(|value| (value + *extra).max(0.0))
                    }
                },
            },
        )
    };
    let mut row_sizes = size_rows(content_height);
    let rows_total = grid_tracks_total(&row_sizes, &row_collapsed, row_gap);
    let content_height = content_height.unwrap_or_else(|| {
        // an auto height kept within min-height and max-height sizes the rows again in it
        let bounded = rows_total.min(height_bounds.1).max(height_bounds.0);
        if bounded != rows_total {
            row_sizes = size_rows(Some(bounded));
        }
        bounded
    });
    let row_offsets = grid_track_offsets(
        &row_sizes,
        &row_collapsed,
        row_gap,
        content_height,
        justify_for_content(style.align_content),
    );
    let make_row_slice = |area: (usize, usize)| -> SubgridAxisSlice {
        let (start, span) = area;
        SubgridAxisSlice {
            tracks: (start..start + span)
                .map(|track| {
                    (
                        content_y + row_offsets[track],
                        content_y + row_offsets[track] + row_sizes[track],
                    )
                })
                .collect(),
            collapsed: row_collapsed[start..start + span].to_vec(),
            parent_gap: row_gap,
        }
    };

    // baseline-aligned items in a row share the lowest of their baselines
    let has_baseline = items
        .iter()
        .any(|item| item.layout.is_some() && align(item) == AlignItems::Baseline);
    let mut row_baselines = if has_baseline {
        vec![0.0_f32; row_sizes.len()]
    } else {
        Vec::new()
    };
    if has_baseline {
        for item in &items {
            if let Some(child) = &item.layout
                && align(item) == AlignItems::Baseline
            {
                let row = &mut row_baselines[item.area[1].0];
                *row = row.max(item.margin.top + baseline_offset(child));
            }
        }
    }
    let mut children = Vec::with_capacity(items.len());
    for (index, item) in items.iter_mut().enumerate() {
        let cell_width = span_size(&column_offsets, &column_sizes, item.area[0]);
        let cell_x = if style.rtl {
            content_width - (column_offsets[item.area[0].0] + cell_width)
        } else {
            column_offsets[item.area[0].0]
        };
        let cell_y = row_offsets[item.area[1].0];
        let cell_height = span_size(&row_offsets, &row_sizes, item.area[1]);
        if has_subgrid && let Some(sub) = subgrids[index].as_deref_mut() {
            let col_slice = sub.subgridded[0].then(|| make_col_slice(item.area[0]));
            let row_slice = sub.subgridded[1].then(|| make_row_slice(item.area[1]));
            if sub.subgridded[1] {
                let sub_box = finalize_subgrid(
                    sub,
                    col_slice.as_ref(),
                    row_slice.as_ref(),
                    (content_x + cell_x, content_y + cell_y, cell_width),
                    None,
                    box_opacity,
                    &subgrid_env,
                );
                children.push(Rc::new(sub_box));
                continue;
            }
            let Some(mut child) = item.layout.take() else {
                continue;
            };
            let item_align = align(item);
            if item_align == AlignItems::Stretch && item.style.height == Length::Auto {
                let inner =
                    item.padding.top + item.padding.bottom + item.border.top + item.border.bottom;
                let target = (cell_height - item.margin.top - item.margin.bottom - inner).max(0.0);
                if (child.rect.height - inner - target).abs() > 0.01 {
                    child = Rc::new(finalize_subgrid(
                        sub,
                        col_slice.as_ref(),
                        None,
                        (content_x + cell_x, content_y + cell_y, cell_width),
                        Some(target),
                        box_opacity,
                        &subgrid_env,
                    ));
                }
            }
            let free_y = cell_height - child.rect.height - item.margin.top - item.margin.bottom;
            let desired_x = content_x + cell_x + item.margin.left;
            let desired_y = if item_align == AlignItems::Baseline {
                content_y + cell_y + row_baselines[item.area[1].0] - baseline_offset(&child)
            } else {
                content_y + cell_y + item.margin.top + align_offset(item_align, free_y, 0.0)
            };
            let offset = (desired_x - child.rect.x, desired_y - child.rect.y);
            if offset != (0.0, 0.0) {
                translate_layout_box(Rc::make_mut(&mut child), offset.0, offset.1);
            }
            children.push(child);
            continue;
        }
        let Some(mut child) = item.layout.take() else {
            continue;
        };
        let item_align = align(item);
        let origin = (content_x + cell_x, content_y + cell_y);
        if item_align == AlignItems::Stretch && item.style.height == Length::Auto {
            let inner =
                item.padding.top + item.padding.bottom + item.border.top + item.border.bottom;
            let target = (cell_height - item.margin.top - item.margin.bottom - inner).max(0.0);
            if (child.rect.height - inner - target).abs() > 0.01 {
                child = lay_out(item, origin, cell_width, Some(cell_height), Some(target))
                    .unwrap_or(child);
            }
        } else if [
            item.style.height,
            item.style.min_height,
            item.style.max_height,
        ]
        .iter()
        .any(|length| length.has_percent())
        {
            // rows were sized with percentage heights as auto; now they resolve against the area
            child = lay_out(item, origin, cell_width, Some(cell_height), None).unwrap_or(child);
        }
        let free_x = cell_width - child.rect.width - item.margin.left - item.margin.right;
        let free_y = cell_height - child.rect.height - item.margin.top - item.margin.bottom;
        let justify_offset = align_offset(justify(item), free_x, 0.0);
        let desired_x = if style.rtl {
            content_x + cell_x + cell_width - item.margin.right - child.rect.width - justify_offset
        } else {
            content_x + cell_x + item.margin.left + justify_offset
        };
        let desired_y = if item_align == AlignItems::Baseline {
            content_y + cell_y + row_baselines[item.area[1].0] - baseline_offset(&child)
        } else {
            content_y + cell_y + item.margin.top + align_offset(item_align, free_y, 0.0)
        };
        let offset = (desired_x - child.rect.x, desired_y - child.rect.y);
        if offset != (0.0, 0.0) {
            translate_layout_box(Rc::make_mut(&mut child), offset.0, offset.1);
        }
        children.push(child);
    }
    let rect = Rect {
        height: content_height + padding.top + padding.bottom + border.top + border.bottom,
        ..rect
    };
    let flags = child_flags(&children);
    let has_child_shift = flags.has_child_shift;
    let has_sticky = style.position == Position::Sticky || flags.has_sticky;
    let has_stacking_descendant = flags.has_stacking_descendant;
    let filters = crate::filter::Filters::of(style, font_size);
    let has_backdrop_filter = !filters.backdrop.is_empty() || flags.has_backdrop_filter;
    let has_blend_descendant = flags.has_blend_descendant;
    let has_blend_subtree =
        style.mix_blend_mode != crate::css::BlendMode::Normal || flags.has_blend_subtree;
    let has_auto_visibility =
        style.content_visibility == ContentVisibility::Auto || flags.has_auto_visibility;
    let has_anchor_data = style.anchor.is_some() || flags.has_anchor_data;
    let mut layout = LayoutBox {
        node: node.node,
        tag: node.name().to_string(),
        rect,
        background: style.background,
        backgrounds: style.layers(),
        masks: style.mask_layers(),
        background_clip_text: style.background_clip_text,
        object_fit: style.object_fit,
        object_position: style.object_position.map(Box::new),
        top_layer: false,
        transform: None,
        backface_hidden: style.backface_hidden,
        preserve_3d: preserves_3d(style, box_opacity),
        clip_path: None,
        radii: resolve_corner_radii(style.border_radius, rect.width, rect.height, font_size),
        opacity: box_opacity,
        mix_blend_mode: style.mix_blend_mode,
        shadows: resolve_shadows(style.shadows, content_width, font_size),
        filters,
        border: BoxBorder::of(style),
        outline: box_outline(style),
        text: Vec::new(),
        control_value: None,
        control_selection: None,
        control_focused: false,
        control_text_origin: None,
        children,
        position: style.position,
        visual_offset: (0.0, 0.0),
        z_index: positioned_z_index(style),
        creates_stacking_context: creates_stacking_context(style) || box_opacity < 1.0,
        sticky_inset: (style.position == Position::Sticky).then(|| Box::new(style.inset)),
        font_size,
        overflow: style.overflow,
        overflow_axes: style.overflow_axes(),
        visible: style.visibility == Visibility::Visible,
        pointer_events: style.pointer_events,
        selectable: style.selectable,
        cursor: style.cursor,
        floated: false,
        inline: false,
        control: None,
        selection: None,
        selection_color: None,
        scroll_content: Size::default(),
        scroll_offset: (0.0, 0.0),
        svg: None,
        stable_gutter: style.scrollbar_gutter,
        flow_meta: BoxFlowMeta::None,
        scrollbar: scrollbar_for(
            stylesheet,
            (node.document, node.node),
            style,
            font_size,
            style_state,
        ),
        margin,
        child_shift: (0.0, 0.0),
        has_child_shift,
        has_sticky,
        has_stacking_descendant,
        has_backdrop_filter,
        has_blend_descendant,
        has_blend_subtree,
        has_auto_visibility,
        has_anchor_data,
    };
    if mode != LayoutMode::Flow {
        position_layout_box(
            &mut layout,
            style,
            mode,
            if mode == LayoutMode::Fixed {
                viewport_block(viewport)
            } else {
                inherited_containing_block
            },
            font_size,
        );
    }
    apply_relative_offset(&mut layout, style, inherited_containing_block, font_size);
    apply_transform(&mut layout, style, font_size);
    let positioned_block = padding_block(&layout);
    append_positioned_to(
        &mut layout,
        positioned,
        PositionedLayoutContext {
            containing_block: if style.position == Position::Static
                && style.content_visibility == ContentVisibility::Visible
                && !style.transform_style_3d
                && style.perspective.is_none()
            {
                inherited_containing_block
            } else {
                positioned_block
            },
            viewport: viewport_block(viewport),
            viewport_size: viewport,
            parent: child_parent,
            stylesheet,
            style_state,
            track_viewport,
        },
    );
    apply_perspective(&mut layout, style, font_size);
    finalize_scroll(&mut layout, padding, style_state);
    layout
}

pub(crate) fn vertical_char_upright(
    character: char,
    orientation: crate::css::TextOrientation,
) -> bool {
    match orientation {
        crate::css::TextOrientation::Upright => !character.is_ascii_whitespace(),
        crate::css::TextOrientation::Sideways => false,
        crate::css::TextOrientation::Mixed => matches!(
            character as u32,
            0x3000..=0x30FF
                | 0x3400..=0x4DBF
                | 0x4E00..=0x9FFF
                | 0xAC00..=0xD7AF
                | 0xF900..=0xFAFF
                | 0xFF00..=0xFFEF
        ),
    }
}

fn measure_vertical_segment(
    text: &str,
    upright: bool,
    font_stack: FontStack,
    font_size: f32,
    font: FontStyle,
    letter_spacing: f32,
) -> f32 {
    if upright {
        let count = text.chars().count();
        if count == 0 {
            0.0
        } else {
            count as f32 * font_size + count.saturating_sub(1) as f32 * letter_spacing
        }
    } else {
        measure_text(text, font_stack, font_size, font, letter_spacing)
    }
}

struct VerticalFloat {
    block_start: f32,
    block_end: f32,
    side: Float,
    inline_extent: f32,
}

enum VerticalItem {
    Space(f32),
    Text {
        run: TextRun,
        inline_advance: f32,
        block_thickness: f32,
    },
    Atomic {
        layout: Rc<LayoutBox>,
        inline_advance: f32,
        block_thickness: f32,
    },
}

struct VerticalLineState {
    block_cursor: f32,
    used_inline: f32,
    max_inline_seen: f32,
    line_thickness: f32,
    trailing_space: bool,
    pending_block_margin: Option<f32>,
    items: Vec<VerticalItem>,
    floats: Vec<VerticalFloat>,
    // (logical_block_pos, logical_block_size, text_run)
    placed_text: Vec<(f32, f32, TextRun)>,
    // (logical_block_pos, logical_block_size, layout_box)
    placed_children: Vec<(f32, f32, Rc<LayoutBox>)>,
}

impl VerticalLineState {
    fn float_insets(&self, block_pos: f32, thickness: f32) -> (f32, f32) {
        let (mut start_inset, mut end_inset) = (0.0_f32, 0.0_f32);
        let band_end = block_pos + thickness.max(1.0);
        for float in &self.floats {
            if float.block_end > block_pos && float.block_start < band_end {
                if float.side == Float::Left {
                    start_inset = start_inset.max(float.inline_extent);
                } else {
                    end_inset = end_inset.max(float.inline_extent);
                }
            }
        }
        (start_inset, end_inset)
    }

    fn clearance(&self, clear: Clear) -> Option<f32> {
        self.floats
            .iter()
            .filter(|float| match clear {
                Clear::None => false,
                Clear::Left => float.side == Float::Left,
                Clear::Right => float.side == Float::Right,
                Clear::Both => true,
            })
            .map(|float| float.block_end)
            .reduce(f32::max)
    }

    fn float_block_end(&self) -> f32 {
        self.floats
            .iter()
            .map(|float| float.block_end)
            .fold(0.0_f32, f32::max)
    }

    fn flush(
        &mut self,
        content_y: f32,
        inline_limit: f32,
        align: TextAlign,
        rtl: bool,
        default_line_thickness: f32,
    ) {
        if self.items.is_empty() {
            return;
        }
        let thickness = self.line_thickness.max(default_line_thickness);
        let (start_inset, end_inset) = self.float_insets(self.block_cursor, thickness);
        let available = (inline_limit - start_inset - end_inset).max(0.0);
        let used = self.used_inline;
        self.max_inline_seen = self.max_inline_seen.max(start_inset + used + end_inset);
        let extra = (available - used).max(0.0);
        let align_shift = match (align, rtl) {
            (TextAlign::Left, _) | (TextAlign::Start, false) | (TextAlign::End, true) => 0.0,
            (TextAlign::Center, _) => extra / 2.0,
            (TextAlign::Right, _) | (TextAlign::End, false) | (TextAlign::Start, true) => extra,
        };
        let line_start = content_y + start_inset + align_shift;
        let mut offset = 0.0_f32;
        let block_pos = self.block_cursor;
        for item in self.items.drain(..) {
            match item {
                VerticalItem::Space(space) => offset += space,
                VerticalItem::Text {
                    mut run,
                    inline_advance,
                    block_thickness,
                } => {
                    run.y = if rtl {
                        line_start + used - offset - inline_advance
                    } else {
                        line_start + offset
                    };
                    let pad = ((thickness - block_thickness) / 2.0).max(0.0);
                    self.placed_text
                        .push((block_pos + pad, block_thickness, run));
                    offset += inline_advance;
                }
                VerticalItem::Atomic {
                    mut layout,
                    inline_advance,
                    block_thickness,
                } => {
                    let y = if rtl {
                        line_start + used - offset - inline_advance + layout.margin.top
                    } else {
                        line_start + offset + layout.margin.top
                    };
                    let dy = y - layout.rect.y;
                    if dy != 0.0 {
                        translate_layout_box(Rc::make_mut(&mut layout), 0.0, dy);
                    }
                    let pad = ((thickness - block_thickness) / 2.0).max(0.0);
                    let width = layout.rect.width;
                    self.placed_children.push((block_pos + pad, width, layout));
                    offset += inline_advance;
                }
            }
        }
        self.block_cursor += thickness;
        self.used_inline = 0.0;
        self.line_thickness = 0.0;
        self.trailing_space = false;
    }
}

#[cold]
#[inline(never)]
fn layout_vertical_block_element(
    input: GridLayoutInput<'_>,
    containing_height: Option<f32>,
) -> LayoutBox {
    let GridLayoutInput {
        content_height: explicit_height,
        height_bounds,
        explicit_width,
        width_bounds,
        parent_opacity,
        parent_text,
        node,
        style,
        stylesheet,
        style_state,
        margin,
        padding,
        border,
        rect,
        content_x,
        content_y,
        content_width,
        font_size,
        viewport,
        containing_block,
        inherited_containing_block,
        mode,
        track_viewport,
    } = input;
    let vertical_inner = padding.top + padding.bottom + border.top + border.bottom;
    let vertical_extras = margin.top + margin.bottom + vertical_inner;
    let horizontal_inner = padding.left + padding.right + border.left + border.right;
    let definite_inline = explicit_height.or_else(|| {
        containing_height.map(|height| {
            (height - vertical_extras)
                .max(0.0)
                .min(height_bounds.1)
                .max(height_bounds.0)
        })
    });
    // orthogonal flow with auto inline-size wraps against viewport height per css writing modes 3
    let inline_limit = definite_inline.unwrap_or_else(|| {
        (viewport.height - vertical_extras)
            .max(0.0)
            .min(height_bounds.1)
            .max(height_bounds.0)
    });
    let line_height = used_line_height(style, font_size);
    let child_text = parent_text.child(style);
    let child_parent = ParentStyle {
        font_size,
        color: style.color,
        weight: style.font_weight,
        text: child_text.clone(),
        opacity: 1.0,
    };
    let box_opacity = style.opacity * parent_opacity;
    let descendant_block = if style.position == Position::Static
        && style.content_visibility == ContentVisibility::Visible
        && !style.transform_style_3d
        && style.perspective.is_none()
    {
        inherited_containing_block
    } else {
        containing_block
    };
    let mut state = VerticalLineState {
        block_cursor: 0.0,
        used_inline: 0.0,
        max_inline_seen: 0.0,
        line_thickness: 0.0,
        trailing_space: false,
        pending_block_margin: None,
        items: Vec::new(),
        floats: Vec::new(),
        placed_text: Vec::new(),
        placed_children: Vec::new(),
    };
    let mut positioned = Vec::new();
    let generated = node.generated_content(stylesheet, style_state);
    let is_rl = style.writing_mode.is_vertical_rl();

    #[allow(clippy::too_many_arguments)]
    fn push_vertical_text(
        raw: &str,
        text_node: Option<NodeId>,
        run_style: &Style,
        run_font_size: f32,
        run_line_height: f32,
        container_style: &Style,
        content_y: f32,
        inline_limit: f32,
        default_line_height: f32,
        state: &mut VerticalLineState,
    ) {
        let transformed = run_style.text_transform.apply(raw);
        let collapse = matches!(
            run_style.space_collapse,
            SpaceCollapse::Collapse | SpaceCollapse::PreserveBreaks
        );
        let letter_spacing = run_style
            .letter_spacing
            .resolve(run_font_size, run_font_size)
            .unwrap_or(0.0);
        let font = font_style(run_style, run_font_size);
        let orientation = run_style.text_orientation;
        let color = text_color(run_style);
        let mut cursor = 0_usize;
        let bytes = transformed.as_bytes();
        while cursor < bytes.len() {
            if raw.as_bytes().get(cursor) == Some(&b'\n')
                && run_style.space_collapse == SpaceCollapse::PreserveBreaks
            {
                state.flush(
                    content_y,
                    inline_limit,
                    container_style.text_align,
                    container_style.rtl,
                    default_line_height,
                );
                cursor += 1;
                continue;
            }
            if transformed[cursor..]
                .chars()
                .next()
                .is_some_and(char::is_whitespace)
            {
                let start = cursor;
                while let Some(ch) = transformed[cursor..].chars().next() {
                    if !ch.is_whitespace() {
                        break;
                    }
                    cursor += ch.len_utf8();
                }
                if collapse {
                    if !state.items.is_empty() {
                        state.trailing_space = true;
                    }
                } else {
                    let spaces = &transformed[start..cursor];
                    let adv = measure_text(
                        spaces,
                        run_style.font_family,
                        run_font_size,
                        font,
                        letter_spacing,
                    );
                    state.items.push(VerticalItem::Text {
                        run: TextRun {
                            text: spaces.to_string(),
                            x: 0.0,
                            y: 0.0,
                            width: adv,
                            font_size: run_font_size,
                            letter_spacing,
                            font_stack: run_style.font_family,
                            color,
                            font,
                            rtl: run_style.rtl,
                            writing_mode: container_style.writing_mode,
                            text_orientation: crate::css::TextOrientation::Sideways,
                            decoration: run_style.text_decoration,
                            node: text_node,
                            node_offset: start,
                            source_len: spaces.encode_utf16().count(),
                        },
                        inline_advance: adv,
                        block_thickness: run_line_height,
                    });
                    state.used_inline += adv;
                    state.line_thickness = state.line_thickness.max(run_line_height);
                }
                continue;
            }
            let word_start = cursor;
            while let Some(ch) = transformed[cursor..].chars().next() {
                if ch.is_whitespace() {
                    break;
                }
                cursor += ch.len_utf8();
            }
            let word = &transformed[word_start..cursor];
            // split word into contiguous sideways vs upright segments so mixed cjk+latin renders cleanly
            let mut seg_start = 0_usize;
            while seg_start < word.len() {
                let first_ch = word[seg_start..].chars().next().unwrap();
                let upright = vertical_char_upright(first_ch, orientation);
                let mut seg_end = seg_start + first_ch.len_utf8();
                while let Some(ch) = word[seg_end..].chars().next() {
                    if vertical_char_upright(ch, orientation) != upright {
                        break;
                    }
                    seg_end += ch.len_utf8();
                }
                let segment = &word[seg_start..seg_end];
                let spaced = state.trailing_space && !state.items.is_empty();
                let space_adv = if spaced {
                    measure_text(
                        " ",
                        run_style.font_family,
                        run_font_size,
                        font,
                        letter_spacing,
                    )
                } else {
                    0.0
                };
                let seg_adv = measure_vertical_segment(
                    segment,
                    upright,
                    run_style.font_family,
                    run_font_size,
                    font,
                    letter_spacing,
                );
                let (si, ei) = state.float_insets(
                    state.block_cursor,
                    state.line_thickness.max(run_line_height),
                );
                let avail = (inline_limit - si - ei).max(0.0);
                if run_style.wrap
                    && !state.items.is_empty()
                    && state.used_inline + space_adv + seg_adv > avail + 0.01
                {
                    state.flush(
                        content_y,
                        inline_limit,
                        container_style.text_align,
                        container_style.rtl,
                        default_line_height,
                    );
                }
                let shown = if state.trailing_space && !state.items.is_empty() && !upright {
                    format!(" {segment}")
                } else {
                    if state.trailing_space && !state.items.is_empty() && upright {
                        state.items.push(VerticalItem::Space(space_adv));
                        state.used_inline += space_adv;
                    }
                    segment.to_string()
                };
                state.trailing_space = false;
                let adv = if shown.len() != segment.len() {
                    measure_vertical_segment(
                        &shown,
                        false,
                        run_style.font_family,
                        run_font_size,
                        font,
                        letter_spacing,
                    )
                } else {
                    seg_adv
                };
                let run_orient = if upright {
                    crate::css::TextOrientation::Upright
                } else {
                    crate::css::TextOrientation::Sideways
                };
                state.items.push(VerticalItem::Text {
                    run: TextRun {
                        text: shown,
                        x: 0.0,
                        y: 0.0,
                        width: adv,
                        font_size: run_font_size,
                        letter_spacing,
                        font_stack: run_style.font_family,
                        color,
                        font,
                        rtl: run_style.rtl,
                        writing_mode: container_style.writing_mode,
                        text_orientation: run_orient,
                        decoration: run_style.text_decoration,
                        node: text_node,
                        node_offset: word_start + seg_start,
                        source_len: segment.encode_utf16().count(),
                    },
                    inline_advance: adv,
                    block_thickness: run_line_height,
                });
                state.used_inline += adv;
                state.line_thickness = state.line_thickness.max(run_line_height);
                seg_start = seg_end;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_vertical_inline<'a>(
        inline_node: Subject<'a>,
        inline_style: &Style,
        inline_font_size: f32,
        container_style: &Style,
        content_y: f32,
        inline_limit: f32,
        default_line_height: f32,
        viewport: Size,
        descendant_block: ContainingBlock,
        stylesheet: &Stylesheet,
        style_state: &StyleState,
        track_viewport: bool,
        state: &mut VerticalLineState,
    ) {
        let inline_line_height = used_line_height(inline_style, inline_font_size);
        let child_text = SharedText::of(&inherited_text(inline_style));
        let inline_parent = ParentStyle {
            font_size: inline_font_size,
            color: inline_style.color,
            weight: inline_style.font_weight,
            text: child_text,
            opacity: 1.0,
        };
        let generated = inline_node.generated_content(stylesheet, style_state);
        for child in inline_node.children(&generated, stylesheet, &inline_parent, style_state) {
            match child {
                Child::Text(text_node, value) => {
                    push_vertical_text(
                        value,
                        text_node,
                        inline_style,
                        inline_font_size,
                        inline_line_height,
                        container_style,
                        content_y,
                        inline_limit,
                        default_line_height,
                        state,
                    );
                }
                Child::Element(sub) => {
                    let sub_style =
                        stylesheet.style_for_rc(sub.style_context(&inline_parent, style_state));
                    if sub_style.display == Display::None || sub_style.position.is_out_of_flow() {
                        continue;
                    }
                    let sub_font = sub_style
                        .font_size
                        .resolve(inline_font_size, inline_font_size)
                        .unwrap_or(inline_font_size)
                        .max(0.0);
                    if sub_style.display == Display::Inline && sub.svg_root().is_none() {
                        walk_vertical_inline(
                            sub,
                            &sub_style,
                            sub_font,
                            container_style,
                            content_y,
                            inline_limit,
                            default_line_height,
                            viewport,
                            descendant_block,
                            stylesheet,
                            style_state,
                            track_viewport,
                            state,
                        );
                    } else if let Some(atomic) = layout_element_rc(ElementLayoutInput {
                        node: sub,
                        containing_x: 0.0,
                        containing_y: content_y,
                        containing_width: viewport.width,
                        containing_height: Some(inline_limit),
                        size_override: (None, None),
                        floats: None,
                        list_ordinal: 1,
                        parent: inline_parent.clone(),
                        context: LayoutContext {
                            viewport,
                            containing_block: descendant_block,
                            mode: LayoutMode::Flow,
                            stylesheet,
                            style_state,
                            track_viewport,
                        },
                        pre_style: Some((sub_style, false)),
                    }) {
                        let inline_adv =
                            atomic.rect.height + atomic.margin.top + atomic.margin.bottom;
                        let block_thick =
                            atomic.rect.width + atomic.margin.left + atomic.margin.right;
                        let (si, ei) = state.float_insets(
                            state.block_cursor,
                            state.line_thickness.max(block_thick),
                        );
                        if container_style.wrap
                            && !state.items.is_empty()
                            && state.used_inline + inline_adv
                                > (inline_limit - si - ei).max(0.0) + 0.01
                        {
                            state.flush(
                                content_y,
                                inline_limit,
                                container_style.text_align,
                                container_style.rtl,
                                default_line_height,
                            );
                        }
                        state.items.push(VerticalItem::Atomic {
                            layout: atomic,
                            inline_advance: inline_adv,
                            block_thickness: block_thick,
                        });
                        state.used_inline += inline_adv;
                        state.line_thickness = state.line_thickness.max(block_thick);
                    }
                }
            }
        }
    }

    for child in node.children(&generated, stylesheet, &child_parent, style_state) {
        match child {
            Child::Text(text_node, value) => {
                if !value.trim().is_empty()
                    && let Some(pending) = state.pending_block_margin.take()
                {
                    state.block_cursor += pending;
                }
                push_vertical_text(
                    value,
                    text_node,
                    style,
                    font_size,
                    line_height,
                    style,
                    content_y,
                    inline_limit,
                    line_height,
                    &mut state,
                );
            }
            Child::Element(child) => {
                let before_style = crate::css::moment_reports();
                let child_style =
                    stylesheet.style_for_rc(child.style_context(&child_parent, style_state));
                let child_momentary = crate::css::moment_reports() != before_style;
                if child_style.display == Display::None {
                    continue;
                }
                if child_style.position.is_out_of_flow() {
                    positioned.push(child);
                    continue;
                }
                if child_style.float != Float::None {
                    if let Some(pending) = state.pending_block_margin.take() {
                        state.block_cursor += pending;
                    }
                    let mut float_block = state.block_cursor;
                    if let Some(clear_to) = state.clearance(child_style.clear) {
                        float_block = float_block.max(clear_to);
                    }
                    if let Some(mut float_box) = layout_element_rc(ElementLayoutInput {
                        node: child,
                        containing_x: 0.0,
                        containing_y: content_y,
                        containing_width: explicit_width.unwrap_or(content_width),
                        containing_height: Some(inline_limit),
                        size_override: (None, None),
                        floats: None,
                        list_ordinal: 1,
                        parent: child_parent.clone(),
                        context: LayoutContext {
                            viewport,
                            containing_block: descendant_block,
                            mode: LayoutMode::Flow,
                            stylesheet,
                            style_state,
                            track_viewport,
                        },
                        pre_style: Some((child_style.clone(), child_momentary)),
                    }) {
                        let (bs_margin, be_margin) = if is_rl {
                            (float_box.margin.right, float_box.margin.left)
                        } else {
                            (float_box.margin.left, float_box.margin.right)
                        };
                        let float_inline =
                            float_box.rect.height + float_box.margin.top + float_box.margin.bottom;
                        let (si, ei) = state.float_insets(float_block, float_box.rect.width);
                        let y = if child_style.float == Float::Left {
                            content_y + si + float_box.margin.top
                        } else {
                            content_y + inline_limit
                                - ei
                                - float_box.margin.bottom
                                - float_box.rect.height
                        };
                        let dy = y - float_box.rect.y;
                        if dy != 0.0 {
                            translate_layout_box(Rc::make_mut(&mut float_box), 0.0, dy);
                        }
                        Rc::make_mut(&mut float_box).floated = true;
                        let start = float_block + bs_margin;
                        let end = start + float_box.rect.width + be_margin;
                        state.floats.push(VerticalFloat {
                            block_start: float_block,
                            block_end: end,
                            side: child_style.float,
                            inline_extent: float_inline
                                + if child_style.float == Float::Left {
                                    si
                                } else {
                                    ei
                                },
                        });
                        state.max_inline_seen = state.max_inline_seen.max(float_inline);
                        state
                            .placed_children
                            .push((start, float_box.rect.width, float_box));
                    }
                    continue;
                }
                if !child_style.display.is_inline_level() {
                    state.flush(
                        content_y,
                        inline_limit,
                        style.text_align,
                        style.rtl,
                        line_height,
                    );
                    let child_font = child_style
                        .font_size
                        .resolve(font_size, font_size)
                        .unwrap_or(font_size)
                        .max(0.0);
                    let child_margin = resolve_margins(
                        child_style.margin,
                        explicit_width.unwrap_or(content_width),
                        child_font,
                    );
                    let (bs_margin, be_margin) = if is_rl {
                        (child_margin.right, child_margin.left)
                    } else {
                        (child_margin.left, child_margin.right)
                    };
                    let collapsed = match state.pending_block_margin.take() {
                        Some(pending) => collapse_margins(pending, bs_margin),
                        None => bs_margin,
                    };
                    let mut block_pos = state.block_cursor + collapsed;
                    if let Some(clear_to) = state.clearance(child_style.clear) {
                        block_pos = block_pos.max(clear_to);
                    }
                    let child_box = layout_element_rc(ElementLayoutInput {
                        node: child,
                        containing_x: 0.0,
                        containing_y: content_y,
                        containing_width: explicit_width.unwrap_or(content_width),
                        containing_height: Some(inline_limit),
                        size_override: (None, None),
                        floats: None,
                        list_ordinal: 1,
                        parent: child_parent.clone(),
                        context: LayoutContext {
                            viewport,
                            containing_block: descendant_block,
                            mode: LayoutMode::Flow,
                            stylesheet,
                            style_state,
                            track_viewport,
                        },
                        pre_style: Some((child_style.clone(), child_momentary)),
                    });
                    if let Some(mut child_box) = child_box {
                        // honor auto inline-axis (top/bottom) margins inside a vertical block
                        let free_inline = inline_limit
                            - child_box.rect.height
                            - child_box.margin.top
                            - child_box.margin.bottom;
                        let extra_y = match (
                            child_style.margin.top == Length::Auto,
                            child_style.margin.bottom == Length::Auto,
                        ) {
                            (true, true) => (free_inline / 2.0).max(0.0),
                            (true, false) => free_inline.max(0.0),
                            _ => 0.0,
                        };
                        let desired_y = content_y + child_box.margin.top + extra_y;
                        let dy = desired_y - child_box.rect.y;
                        if dy != 0.0 {
                            translate_layout_box(Rc::make_mut(&mut child_box), 0.0, dy);
                        }
                        state.max_inline_seen = state.max_inline_seen.max(
                            child_box.rect.height + child_box.margin.top + child_box.margin.bottom,
                        );
                        state.block_cursor = block_pos + child_box.rect.width;
                        state.pending_block_margin = Some(be_margin);
                        state
                            .placed_children
                            .push((block_pos, child_box.rect.width, child_box));
                    }
                } else {
                    if let Some(pending) = state.pending_block_margin.take() {
                        state.block_cursor += pending;
                    }
                    let child_font = child_style
                        .font_size
                        .resolve(font_size, font_size)
                        .unwrap_or(font_size)
                        .max(0.0);
                    if child_style.display == Display::Inline && child.svg_root().is_none() {
                        walk_vertical_inline(
                            child,
                            &child_style,
                            child_font,
                            style,
                            content_y,
                            inline_limit,
                            line_height,
                            viewport,
                            descendant_block,
                            stylesheet,
                            style_state,
                            track_viewport,
                            &mut state,
                        );
                    } else if let Some(atomic) = layout_element_rc(ElementLayoutInput {
                        node: child,
                        containing_x: 0.0,
                        containing_y: content_y,
                        containing_width: explicit_width.unwrap_or(content_width),
                        containing_height: Some(inline_limit),
                        size_override: (None, None),
                        floats: None,
                        list_ordinal: 1,
                        parent: child_parent.clone(),
                        context: LayoutContext {
                            viewport,
                            containing_block: descendant_block,
                            mode: LayoutMode::Flow,
                            stylesheet,
                            style_state,
                            track_viewport,
                        },
                        pre_style: Some((child_style, child_momentary)),
                    }) {
                        let inline_adv =
                            atomic.rect.height + atomic.margin.top + atomic.margin.bottom;
                        let block_thick =
                            atomic.rect.width + atomic.margin.left + atomic.margin.right;
                        let (si, ei) = state.float_insets(
                            state.block_cursor,
                            state.line_thickness.max(block_thick),
                        );
                        if style.wrap
                            && !state.items.is_empty()
                            && state.used_inline + inline_adv
                                > (inline_limit - si - ei).max(0.0) + 0.01
                        {
                            state.flush(
                                content_y,
                                inline_limit,
                                style.text_align,
                                style.rtl,
                                line_height,
                            );
                        }
                        state.items.push(VerticalItem::Atomic {
                            layout: atomic,
                            inline_advance: inline_adv,
                            block_thickness: block_thick,
                        });
                        state.used_inline += inline_adv;
                        state.line_thickness = state.line_thickness.max(block_thick);
                    }
                }
            }
        }
    }
    state.flush(
        content_y,
        inline_limit,
        style.text_align,
        style.rtl,
        line_height,
    );
    if let Some(pending) = state.pending_block_margin.take() {
        state.block_cursor += pending;
    }
    let used_block = state.block_cursor.max(state.float_block_end());
    let final_content_width = explicit_width
        .unwrap_or_else(|| used_block.min(width_bounds.1).max(width_bounds.0))
        .max(0.0);
    let final_content_height = definite_inline
        .unwrap_or_else(|| {
            state
                .max_inline_seen
                .min(height_bounds.1)
                .max(height_bounds.0)
        })
        .max(0.0);
    let mut text = Vec::with_capacity(state.placed_text.len());
    for (block_pos, block_size, mut run) in state.placed_text {
        run.x = if is_rl {
            content_x + final_content_width - block_pos - block_size
        } else {
            content_x + block_pos
        };
        text.push(run);
    }
    let mut children = Vec::with_capacity(state.placed_children.len());
    for (block_pos, block_size, mut child) in state.placed_children {
        let phys_x = if is_rl {
            content_x + final_content_width - block_pos - block_size
        } else {
            content_x + block_pos
        };
        let dx = phys_x - child.rect.x;
        if dx != 0.0 {
            translate_layout_box(Rc::make_mut(&mut child), dx, 0.0);
        }
        children.push(child);
    }
    let gutter = (rect.width - (content_width + horizontal_inner)).max(0.0);
    let rect = Rect {
        width: final_content_width + horizontal_inner + gutter,
        height: final_content_height + vertical_inner,
        ..rect
    };
    let flags = child_flags(&children);
    let has_child_shift = flags.has_child_shift;
    let has_sticky = style.position == Position::Sticky || flags.has_sticky;
    let has_stacking_descendant = flags.has_stacking_descendant;
    let filters = crate::filter::Filters::of(style, font_size);
    let has_backdrop_filter = !filters.backdrop.is_empty() || flags.has_backdrop_filter;
    let has_blend_descendant = flags.has_blend_descendant;
    let has_blend_subtree =
        style.mix_blend_mode != crate::css::BlendMode::Normal || flags.has_blend_subtree;
    let has_auto_visibility =
        style.content_visibility == ContentVisibility::Auto || flags.has_auto_visibility;
    let has_anchor_data = style.anchor.is_some() || flags.has_anchor_data;
    let mut layout = LayoutBox {
        node: node.node,
        tag: node.name().to_string(),
        rect,
        background: style.background,
        backgrounds: style.layers(),
        masks: style.mask_layers(),
        background_clip_text: style.background_clip_text,
        object_fit: style.object_fit,
        object_position: style.object_position.map(Box::new),
        top_layer: false,
        transform: None,
        backface_hidden: style.backface_hidden,
        preserve_3d: preserves_3d(style, box_opacity),
        clip_path: None,
        radii: resolve_corner_radii(style.border_radius, rect.width, rect.height, font_size),
        opacity: box_opacity,
        mix_blend_mode: style.mix_blend_mode,
        shadows: resolve_shadows(style.shadows, final_content_width, font_size),
        filters,
        border: BoxBorder::of(style),
        outline: box_outline(style),
        text,
        control: None,
        selection: None,
        selection_color: None,
        control_selection: None,
        control_focused: false,
        control_text_origin: None,
        control_value: None,
        children,
        position: style.position,
        visual_offset: (0.0, 0.0),
        z_index: positioned_z_index(style),
        creates_stacking_context: creates_stacking_context(style) || box_opacity < 1.0,
        sticky_inset: (style.position == Position::Sticky).then(|| Box::new(style.inset)),
        font_size,
        overflow: style.overflow,
        overflow_axes: style.overflow_axes(),
        visible: style.visibility == Visibility::Visible,
        pointer_events: style.pointer_events,
        selectable: style.selectable,
        cursor: style.cursor,
        floated: false,
        inline: false,
        scroll_content: Size::default(),
        scroll_offset: (0.0, 0.0),
        svg: None,
        stable_gutter: style.scrollbar_gutter,
        flow_meta: BoxFlowMeta::None,
        scrollbar: scrollbar_for(
            stylesheet,
            (node.document, node.node),
            style,
            font_size,
            style_state,
        ),
        margin,
        child_shift: (0.0, 0.0),
        has_child_shift,
        has_sticky,
        has_stacking_descendant,
        has_backdrop_filter,
        has_blend_descendant,
        has_blend_subtree,
        has_auto_visibility,
        has_anchor_data,
    };
    if mode != LayoutMode::Flow {
        position_layout_box(
            &mut layout,
            style,
            mode,
            if mode == LayoutMode::Fixed {
                viewport_block(viewport)
            } else {
                inherited_containing_block
            },
            font_size,
        );
    }
    apply_relative_offset(&mut layout, style, inherited_containing_block, font_size);
    apply_transform(&mut layout, style, font_size);
    let positioned_block = padding_block(&layout);
    append_positioned_to(
        &mut layout,
        positioned,
        PositionedLayoutContext {
            containing_block: if style.position == Position::Static
                && style.content_visibility == ContentVisibility::Visible
                && !style.transform_style_3d
                && style.perspective.is_none()
            {
                inherited_containing_block
            } else {
                positioned_block
            },
            viewport: viewport_block(viewport),
            viewport_size: viewport,
            parent: child_parent,
            stylesheet,
            style_state,
            track_viewport,
        },
    );
    apply_perspective(&mut layout, style, font_size);
    finalize_scroll(&mut layout, padding, style_state);
    layout
}

type CounterSnapshotMap = HashMap<NodeId, std::collections::BTreeMap<String, Vec<i32>>>;

thread_local! {
    static COUNTER_SNAPSHOT: std::cell::RefCell<Option<CounterSnapshotMap>> =
        const { std::cell::RefCell::new(None) };
}

struct CounterSnapshotGuard {
    previous: Option<CounterSnapshotMap>,
}

impl Drop for CounterSnapshotGuard {
    fn drop(&mut self) {
        COUNTER_SNAPSHOT.with(|slot| *slot.borrow_mut() = self.previous.take());
    }
}

impl CounterSnapshotGuard {
    #[cold]
    #[inline(never)]
    fn install(
        document: &Document,
        stylesheet: &Stylesheet,
        style_state: &StyleState,
        root_font: f32,
    ) -> Self {
        let mut map = HashMap::default();
        let mut scopes: Vec<(usize, String, i32)> = Vec::new();
        let root_parent = ParentStyle {
            font_size: root_font,
            color: Color::BLACK,
            weight: FontWeight::NORMAL,
            text: SharedText::default(),
            opacity: 1.0,
        };
        for child in document.element_children(document.root()) {
            walk_css_counters(
                document,
                stylesheet,
                style_state,
                child,
                0,
                &root_parent,
                &mut scopes,
                &mut map,
            );
        }
        let previous = COUNTER_SNAPSHOT.with(|slot| slot.borrow_mut().replace(map));
        Self { previous }
    }
}

#[allow(clippy::too_many_arguments)]
fn walk_css_counters(
    document: &Document,
    stylesheet: &Stylesheet,
    style_state: &StyleState,
    node: NodeId,
    parent_depth: usize,
    parent: &ParentStyle,
    scopes: &mut Vec<(usize, String, i32)>,
    out: &mut CounterSnapshotMap,
) {
    let style =
        stylesheet.style_for_rc(Subject::new(document, node).style_context(parent, style_state));
    if style.display == Display::None {
        return;
    }
    if let Some(ops_handle) = style.counter_ops {
        let ops = ops_handle.data();
        for op in &ops.reset {
            if let Some(existing) = scopes
                .iter_mut()
                .rev()
                .find(|(d, n, _)| *d == parent_depth && *n == op.name)
            {
                existing.2 = op.value;
            } else {
                scopes.push((parent_depth, op.name.clone(), op.value));
            }
        }
        for op in &ops.set {
            if let Some(existing) = scopes.iter_mut().rev().find(|(_, n, _)| *n == op.name) {
                existing.2 = op.value;
            } else {
                scopes.push((parent_depth, op.name.clone(), op.value));
            }
        }
        for op in &ops.increment {
            if let Some(existing) = scopes.iter_mut().rev().find(|(_, n, _)| *n == op.name) {
                existing.2 = existing.2.saturating_add(op.value);
            } else {
                scopes.push((parent_depth, op.name.clone(), op.value));
            }
        }
    }
    if !scopes.is_empty() {
        let mut entry: std::collections::BTreeMap<String, Vec<i32>> =
            std::collections::BTreeMap::new();
        for (_, name, value) in scopes.iter() {
            entry.entry(name.clone()).or_default().push(*value);
        }
        out.insert(node, entry);
    }
    let font_size = style
        .font_size
        .resolve(parent.font_size, parent.font_size)
        .unwrap_or(parent.font_size)
        .max(0.0);
    let child_parent = ParentStyle {
        font_size,
        color: style.color,
        weight: style.font_weight,
        text: parent.text.child(&style),
        opacity: 1.0,
    };
    let before_children = scopes.len();
    for child in document.element_children(node) {
        walk_css_counters(
            document,
            stylesheet,
            style_state,
            child,
            parent_depth + 1,
            &child_parent,
            scopes,
            out,
        );
    }
    scopes.truncate(before_children);
}

fn lookup_css_counter(node: NodeId, name: &str, list_ordinal: i32) -> Vec<i32> {
    let found = COUNTER_SNAPSHOT.with(|slot| {
        slot.borrow()
            .as_ref()
            .and_then(|map| map.get(&node))
            .and_then(|counters| counters.get(name))
            .cloned()
    });
    if let Some(vals) = found
        && !vals.is_empty()
    {
        return vals;
    }
    if name == "list-item" {
        return vec![list_ordinal];
    }
    Vec::new()
}

#[derive(Clone)]
struct LineBand {
    top: f32,
    height: f32,
    runs: Vec<TextRun>,
    inline_boxes: Vec<Rc<LayoutBox>>,
}

// groups a block's direct text runs and inline child boxes into vertical line bands
fn collect_line_bands(
    text: &[TextRun],
    children: &[Rc<LayoutBox>],
    content_top: f32,
    content_bottom: f32,
    fallback_line_h: f32,
) -> Vec<LineBand> {
    let mut bands: Vec<LineBand> = Vec::new();
    let bucket = |bands: &mut Vec<LineBand>, y: f32, h: f32| -> usize {
        if let Some(idx) = bands.iter().position(|b| (b.top - y).abs() <= 2.5) {
            bands[idx].top = bands[idx].top.min(y);
            bands[idx].height = bands[idx].height.max(h);
            idx
        } else {
            bands.push(LineBand {
                top: y,
                height: h.max(1.0),
                runs: Vec::new(),
                inline_boxes: Vec::new(),
            });
            bands.len() - 1
        }
    };
    for run in text {
        let idx = bucket(&mut bands, run.y, fallback_line_h.max(run.font_size * 1.2));
        bands[idx].runs.push(run.clone());
    }
    for child in children {
        if child.inline {
            let idx = bucket(&mut bands, child.rect.y, child.rect.height);
            bands[idx].inline_boxes.push(child.clone());
        }
    }
    bands.sort_by(|a, b| a.top.total_cmp(&b.top));
    for i in 0..bands.len() {
        let next_top = if i + 1 < bands.len() {
            bands[i + 1].top
        } else {
            content_bottom.max(bands[i].top + bands[i].height)
        };
        let span = (next_top - bands[i].top).max(bands[i].height);
        bands[i].height = span;
    }
    if let Some(first) = bands.first_mut() {
        let lead = (first.top - content_top).max(0.0);
        if lead > 0.0 && lead < fallback_line_h * 2.0 {
            first.top = content_top;
            first.height += lead;
        }
    }
    bands
}

enum FragmentAtomKind {
    DirectLine(LineBand),
    WholeBlock(Rc<LayoutBox>),
    BlockLineSlice {
        group_id: usize,
        template: Rc<LayoutBox>,
        band: LineBand,
        is_first: bool,
        is_last: bool,
        pad_top: f32,
        pad_bottom: f32,
    },
}

struct FragmentAtom {
    kind: FragmentAtomKind,
    height: f32,
    margin_top: f32,
    margin_bottom: f32,
    break_before: BreakEdge,
    break_after: BreakEdge,
    page_name: Option<String>,
}

fn can_split_block_lines(layout_box: &LayoutBox) -> bool {
    !layout_box.text.is_empty()
        && layout_box.children.iter().all(|c| c.inline)
        && layout_box.transform.is_none()
        && layout_box.svg.is_none()
        && layout_box.control.is_none()
        && !layout_box.overflow.clips()
}

fn push_block_atoms(
    layout_box: Rc<LayoutBox>,
    (break_before, break_after, break_inside): (BreakEdge, BreakEdge, BreakInside),
    page_name: Option<String>,
    for_page: bool,
    next_group: &mut usize,
    atoms: &mut Vec<FragmentAtom>,
) {
    let avoids_inside = if for_page {
        break_inside.avoids_page_break()
    } else {
        break_inside.avoids_column_break()
    };
    if !avoids_inside && can_split_block_lines(&layout_box) {
        let pad_top = (layout_box
            .text
            .iter()
            .map(|r| r.y)
            .fold(f32::INFINITY, f32::min)
            - layout_box.rect.y)
            .max(layout_box.border.widths.top);
        let pad_top = if pad_top.is_finite() { pad_top } else { 0.0 };
        let content_top = layout_box.rect.y + pad_top;
        let content_bottom = layout_box.rect.bottom() - layout_box.border.widths.bottom;
        let bands = collect_line_bands(
            &layout_box.text,
            &layout_box.children,
            content_top,
            content_bottom,
            layout_box.font_size * 1.2,
        );
        if bands.len() > 1 {
            let group_id = *next_group;
            *next_group += 1;
            let last_idx = bands.len() - 1;
            let bands_bottom = bands.last().map_or(content_bottom, |b| b.top + b.height);
            let pad_bottom =
                (layout_box.rect.bottom() - bands_bottom).max(layout_box.border.widths.bottom);
            for (idx, band) in bands.into_iter().enumerate() {
                let is_first = idx == 0;
                let is_last = idx == last_idx;
                let h = band.height
                    + if is_first { pad_top } else { 0.0 }
                    + if is_last { pad_bottom } else { 0.0 };
                atoms.push(FragmentAtom {
                    kind: FragmentAtomKind::BlockLineSlice {
                        group_id,
                        template: layout_box.clone(),
                        band,
                        is_first,
                        is_last,
                        pad_top: if is_first { pad_top } else { 0.0 },
                        pad_bottom: if is_last { pad_bottom } else { 0.0 },
                    },
                    height: h.max(1.0),
                    margin_top: if is_first { layout_box.margin.top } else { 0.0 },
                    margin_bottom: if is_last {
                        layout_box.margin.bottom
                    } else {
                        0.0
                    },
                    break_before: if is_first {
                        break_before
                    } else {
                        BreakEdge::Auto
                    },
                    break_after: if is_last {
                        break_after
                    } else {
                        BreakEdge::Auto
                    },
                    page_name: page_name.clone(),
                });
            }
            return;
        }
    }
    let height = layout_box.rect.height;
    let margin_top = layout_box.margin.top;
    let margin_bottom = layout_box.margin.bottom;
    atoms.push(FragmentAtom {
        kind: FragmentAtomKind::WholeBlock(layout_box),
        height,
        margin_top,
        margin_bottom,
        break_before,
        break_after,
        page_name,
    });
}

fn assign_atoms_to_columns(atoms: &[FragmentAtom], col_limit: f32) -> Vec<Vec<usize>> {
    if atoms.is_empty() {
        return Vec::new();
    }
    let mut columns: Vec<Vec<usize>> = vec![Vec::new()];
    let mut col_y = 0.0_f32;
    let mut pending_margin: Option<f32> = None;
    let mut i = 0;
    while i < atoms.len() {
        let atom = &atoms[i];
        let cur = columns.last_mut().expect("at least one column");
        if atom.break_before.forces_column_break() && !cur.is_empty() {
            columns.push(Vec::new());
            col_y = 0.0;
            pending_margin = None;
        }
        let cur_empty = columns.last().is_some_and(Vec::is_empty);
        let top_margin = if cur_empty {
            if atom.break_before.forces_column_break() {
                atom.margin_top.max(0.0)
            } else {
                0.0
            }
        } else {
            collapse_margins(pending_margin.unwrap_or(0.0), atom.margin_top)
        };
        // keep a heading/block attached to the next atom when avoid-break links them
        let mut group_extra = 0.0_f32;
        if !cur_empty
            && i + 1 < atoms.len()
            && (atom.break_after.avoids_column_break()
                || atoms[i + 1].break_before.avoids_column_break())
        {
            group_extra =
                collapse_margins(atom.margin_bottom, atoms[i + 1].margin_top) + atoms[i + 1].height;
        }
        if !cur_empty && col_y + top_margin + atom.height + group_extra > col_limit + 0.05 {
            columns.push(Vec::new());
            col_y = 0.0;
            pending_margin = None;
        }
        let cur_empty_now = columns.last().is_some_and(Vec::is_empty);
        let eff_top = if cur_empty_now {
            if atom.break_before.forces_column_break() {
                atom.margin_top.max(0.0)
            } else {
                0.0
            }
        } else {
            collapse_margins(pending_margin.unwrap_or(0.0), atom.margin_top)
        };
        columns.last_mut().expect("column").push(i);
        col_y += eff_top + atom.height;
        pending_margin = Some(atom.margin_bottom);
        if atom.break_after.forces_column_break() && i + 1 < atoms.len() {
            columns.push(Vec::new());
            col_y = 0.0;
            pending_margin = None;
        }
        i += 1;
    }
    while columns.last().is_some_and(Vec::is_empty) && columns.len() > 1 {
        columns.pop();
    }
    columns
}

fn materialize_fragment_slice(
    atoms: &[FragmentAtom],
    indices: &[usize],
    origin_x: f32,
    origin_y: f32,
    for_page: bool,
    out_text: &mut Vec<TextRun>,
    out_children: &mut Vec<Rc<LayoutBox>>,
) -> f32 {
    let mut cur_y = 0.0_f32;
    let mut pending_margin: Option<f32> = None;
    let mut k = 0;
    while k < indices.len() {
        let idx = indices[k];
        let atom = &atoms[idx];
        let forced = if for_page {
            atom.break_before.forces_page_break()
        } else {
            atom.break_before.forces_column_break()
        };
        let eff_top = if k == 0 {
            if forced {
                atom.margin_top.max(0.0)
            } else {
                0.0
            }
        } else {
            collapse_margins(pending_margin.unwrap_or(0.0), atom.margin_top)
        };
        cur_y += eff_top;
        match &atom.kind {
            FragmentAtomKind::DirectLine(band) => {
                let dy = origin_y + cur_y - band.top;
                for run in &band.runs {
                    let mut placed = run.clone();
                    placed.x += origin_x;
                    placed.y += dy;
                    out_text.push(placed);
                }
                for child in &band.inline_boxes {
                    let mut placed = (**child).clone();
                    translate_layout_box(&mut placed, origin_x, dy);
                    out_children.push(Rc::new(placed));
                }
                cur_y += atom.height;
                pending_margin = Some(atom.margin_bottom);
                k += 1;
            }
            FragmentAtomKind::WholeBlock(block) => {
                let mut placed = (**block).clone();
                let dx = origin_x + block.margin.left - placed.rect.x;
                let dy = origin_y + cur_y - placed.rect.y;
                if dx != 0.0 || dy != 0.0 {
                    translate_layout_box(&mut placed, dx, dy);
                }
                cur_y += atom.height;
                pending_margin = Some(atom.margin_bottom);
                out_children.push(Rc::new(placed));
                k += 1;
            }
            FragmentAtomKind::BlockLineSlice {
                group_id,
                template,
                is_first,
                pad_top,
                ..
            } => {
                // recombine consecutive line slices from the same split block inside this column/page
                let start_k = k;
                let mut end_k = k + 1;
                while end_k < indices.len() {
                    if let FragmentAtomKind::BlockLineSlice {
                        group_id: next_group,
                        ..
                    } = &atoms[indices[end_k]].kind
                        && *next_group == *group_id
                    {
                        end_k += 1;
                    } else {
                        break;
                    }
                }
                let last_slice = &atoms[indices[end_k - 1]];
                let (is_last, pad_bottom) = match &last_slice.kind {
                    FragmentAtomKind::BlockLineSlice {
                        is_last,
                        pad_bottom,
                        ..
                    } => (*is_last, *pad_bottom),
                    _ => (true, 0.0),
                };
                let first_band_top = match &atoms[indices[start_k]].kind {
                    FragmentAtomKind::BlockLineSlice { band, .. } => band.top,
                    _ => 0.0,
                };
                let mut total_h = 0.0_f32;
                let mut merged_runs = Vec::new();
                let mut merged_inline = Vec::new();
                let dest_x = origin_x + template.margin.left;
                let dx = dest_x - template.rect.x;
                let base_y = origin_y + cur_y + *pad_top;
                let dy = base_y - first_band_top;
                for &slice_idx in &indices[start_k..end_k] {
                    total_h += atoms[slice_idx].height;
                    if let FragmentAtomKind::BlockLineSlice { band, .. } = &atoms[slice_idx].kind {
                        for run in &band.runs {
                            let mut r = run.clone();
                            r.x += dx;
                            r.y += dy;
                            merged_runs.push(r);
                        }
                        for child in &band.inline_boxes {
                            let mut c = (**child).clone();
                            translate_layout_box(&mut c, dx, dy);
                            merged_inline.push(Rc::new(c));
                        }
                    }
                }
                let mut frag = (**template).clone();
                frag.rect.x = dest_x;
                frag.rect.y = origin_y + cur_y;
                frag.rect.height = total_h.max(pad_top + pad_bottom);
                if !*is_first {
                    frag.border.widths.top = 0.0;
                    frag.border.styles[0] = BorderStyle::None;
                    frag.radii[0] = (0.0, 0.0);
                    frag.radii[1] = (0.0, 0.0);
                }
                if !is_last {
                    frag.border.widths.bottom = 0.0;
                    frag.border.styles[2] = BorderStyle::None;
                    frag.radii[2] = (0.0, 0.0);
                    frag.radii[3] = (0.0, 0.0);
                }
                frag.text = merged_runs;
                frag.children = merged_inline;
                cur_y += total_h;
                pending_margin = Some(last_slice.margin_bottom);
                out_children.push(Rc::new(frag));
                k = end_k;
            }
        }
    }
    cur_y
}

#[cold]
#[inline(never)]
fn layout_multicol_element(
    input: GridLayoutInput<'_>,
    _containing_height: Option<f32>,
) -> LayoutBox {
    let GridLayoutInput {
        content_height: explicit_height,
        height_bounds,
        parent_opacity,
        parent_text,
        node,
        style,
        stylesheet,
        style_state,
        margin,
        padding,
        border,
        rect,
        content_x,
        content_y,
        content_width,
        font_size,
        viewport,
        containing_block,
        inherited_containing_block,
        mode,
        track_viewport,
        ..
    } = input;
    let mc = style.multicol_data().unwrap_or_default();
    let gap = style
        .gap
        .resolve(content_width, font_size)
        .unwrap_or(font_size)
        .max(0.0);
    let opt_w = mc
        .width
        .resolve(content_width, font_size)
        .filter(|w| *w > 0.0);
    let n_cols = match (mc.count, opt_w) {
        (Some(c), None) => c.max(1),
        (None, Some(w)) => (((content_width + gap) / (w + gap)).floor() as u32).max(1),
        (Some(c), Some(w)) => c
            .min((((content_width + gap) / (w + gap)).floor() as u32).max(1))
            .max(1),
        (None, None) => 1,
    };
    let col_width = ((content_width + gap) / (n_cols as f32) - gap).max(0.0);
    let line_height = used_line_height(style, font_size);
    let child_text = parent_text.child(style);
    let child_parent = ParentStyle {
        font_size,
        color: style.color,
        weight: style.font_weight,
        text: child_text.clone(),
        opacity: 1.0,
    };
    let box_opacity = style.opacity * parent_opacity;
    let descendant_block = if style.position == Position::Static
        && style.content_visibility == ContentVisibility::Visible
        && !style.transform_style_3d
        && style.perspective.is_none()
    {
        inherited_containing_block
    } else {
        containing_block
    };
    let inline_context = InlineContext {
        font_size,
        line_height,
        color: text_color(style),
        weight: style.font_weight,
        text: *child_text,
        opacity: 1.0,
        content_width: col_width,
        content_x: 0.0,
        align: style.text_align,
        raise: 0.0,
    };
    let generated = node.generated_content(stylesheet, style_state);
    let mut children: Vec<Rc<LayoutBox>> = Vec::new();
    let mut text: Vec<TextRun> = Vec::new();
    let mut positioned = Vec::new();
    let mut cur_y = content_y;
    let mut next_group = 0usize;
    let mut seg_atoms: Vec<FragmentAtom> = Vec::new();
    let mut inline_text: Vec<TextRun> = Vec::new();
    let mut inline_line = InlineLine {
        trailing_space: false,
        trailing_space_level: u8::from(style.rtl),
        rtl: style.rtl,
        bidi: None,
        ellipsis: style.text_overflow_ellipsis && style.overflow_axes()[0].clips(),
        y: 0.0,
        used: 0.0,
        height: line_height,
        left: 0.0,
        right: 0.0,
        band: line_height,
        strut: LineStrut::Pending(line_height, style.font_family, font_size),
        floats: None,
        decorations: Vec::new(),
        open_inlines: Vec::new(),
        fragments: Vec::new(),
        placed: Vec::new(),
    };

    let flush_inline_into_atoms =
        |line: &mut InlineLine, runs: &mut Vec<TextRun>, atoms: &mut Vec<FragmentAtom>| {
            flush_line(line, runs, 0.0, col_width, style.text_align);
            let placed: Vec<Rc<LayoutBox>> = line.placed.drain(..).map(Rc::new).collect();
            if !runs.is_empty() || !placed.is_empty() {
                let bands = collect_line_bands(runs, &placed, 0.0, line.y, line_height);
                for band in bands {
                    let h = band.height;
                    atoms.push(FragmentAtom {
                        kind: FragmentAtomKind::DirectLine(band),
                        height: h,
                        margin_top: 0.0,
                        margin_bottom: 0.0,
                        break_before: BreakEdge::Auto,
                        break_after: BreakEdge::Auto,
                        page_name: None,
                    });
                }
                runs.clear();
            }
            line.y = 0.0;
            line.used = 0.0;
            line.height = line_height;
            line.fragments.clear();
        };

    let flush_segment = |atoms: &mut Vec<FragmentAtom>,
                         has_following_spanner: bool,
                         cur_y: &mut f32,
                         out_text: &mut Vec<TextRun>,
                         out_children: &mut Vec<Rc<LayoutBox>>| {
        if atoms.is_empty() {
            return;
        }
        let mut total_h = 0.0_f32;
        let mut max_atom_h = 0.0_f32;
        let mut prev_mb = 0.0_f32;
        for (idx, atom) in atoms.iter().enumerate() {
            let mt = if idx == 0 {
                0.0
            } else {
                collapse_margins(prev_mb, atom.margin_top)
            };
            total_h += mt + atom.height;
            max_atom_h = max_atom_h.max(atom.height);
            prev_mb = atom.margin_bottom;
        }
        let rem_h = explicit_height.map(|h| (h - (*cur_y - content_y)).max(0.0));
        let col_limit = if mc.fill == ColumnFill::Auto
            && !has_following_spanner
            && let Some(rem) = rem_h
        {
            rem.max(1.0)
        } else {
            let mut lo = max_atom_h.max(total_h / n_cols as f32).max(1.0);
            let mut hi = total_h.max(lo);
            for _ in 0..18 {
                let mid = (lo + hi) * 0.5;
                if assign_atoms_to_columns(atoms, mid).len() <= n_cols as usize {
                    hi = mid;
                } else {
                    lo = mid;
                }
            }
            let balanced = hi;
            if !has_following_spanner && let Some(rem) = rem_h {
                balanced.min(rem.max(1.0))
            } else {
                balanced
            }
        };
        let columns = assign_atoms_to_columns(atoms, col_limit);
        let seg_top = *cur_y;
        let mut seg_height = 0.0_f32;
        let col_x_for = |c: usize| -> f32 {
            if !style.rtl {
                content_x + c as f32 * (col_width + gap)
            } else if c < n_cols as usize {
                content_x + (n_cols as f32 - 1.0 - c as f32) * (col_width + gap)
            } else {
                content_x - (c as f32 - (n_cols as f32 - 1.0)) * (col_width + gap)
            }
        };
        let mut col_children = Vec::new();
        let mut col_text = Vec::new();
        for (c, col_indices) in columns.iter().enumerate() {
            if col_indices.is_empty() {
                continue;
            }
            let h = materialize_fragment_slice(
                atoms,
                col_indices,
                col_x_for(c),
                seg_top,
                false,
                &mut col_text,
                &mut col_children,
            );
            seg_height = seg_height.max(h);
        }
        // draw column rules centered in each gap between adjacent populated columns, beneath content
        let used_cols = columns.len();
        if mc.rule_style != BorderStyle::None
            && mc.rule_style != BorderStyle::Hidden
            && used_cols > 1
            && seg_height > 0.0
        {
            let rule_w = mc
                .rule_width
                .resolve(content_width, font_size)
                .unwrap_or(3.0)
                .max(0.0);
            let rule_color = mc.rule_color.unwrap_or(style.color);
            if rule_w > 0.0 {
                for c in 0..used_cols - 1 {
                    if columns[c].is_empty() || columns[c + 1].is_empty() {
                        continue;
                    }
                    let x0 = col_x_for(c);
                    let x1 = col_x_for(c + 1);
                    let gap_center = if x0 <= x1 {
                        x0 + col_width + gap * 0.5
                    } else {
                        x1 + col_width + gap * 0.5
                    };
                    let rule_rect = Rect {
                        x: gap_center - rule_w * 0.5,
                        y: seg_top,
                        width: rule_w,
                        height: seg_height,
                    };
                    let mut rule_box = anonymous_box(
                        node.node,
                        rule_rect,
                        Vec::new(),
                        (font_size, style.cursor),
                        1.0,
                    );
                    rule_box.tag = "::column-rule".to_string();
                    rule_box.pointer_events = false;
                    rule_box.selectable = false;
                    rule_box.border = BoxBorder {
                        widths: ResolvedEdges {
                            top: 0.0,
                            right: 0.0,
                            bottom: 0.0,
                            left: rule_w,
                        },
                        styles: [
                            BorderStyle::None,
                            BorderStyle::None,
                            BorderStyle::None,
                            mc.rule_style,
                        ],
                        colors: [
                            Color::transparent(),
                            Color::transparent(),
                            Color::transparent(),
                            rule_color,
                        ],
                    };
                    out_children.push(Rc::new(rule_box));
                }
            }
        }
        out_text.extend(col_text);
        out_children.extend(col_children);
        *cur_y = seg_top + seg_height;
        atoms.clear();
    };

    let raw_children = node.children(&generated, stylesheet, &child_parent, style_state);
    let block_bidi_active =
        style.rtl || style.unicode_bidi != UnicodeBidi::Normal || element_dir_auto(node);
    let block_may_bidi = slice_may_need_bidi(&raw_children, block_bidi_active, stylesheet);
    for (child_idx, child) in raw_children.iter().copied().enumerate() {
        match child {
            Child::Text(text_node, value) => {
                if block_may_bidi && inline_line.bidi.is_none() {
                    attach_paragraph_bidi(
                        &mut inline_line,
                        &raw_children[child_idx..],
                        node,
                        style,
                        &child_parent,
                        stylesheet,
                        style_state,
                    );
                }
                append_inline_text(
                    value,
                    inline_context,
                    InlineSource {
                        node: text_node,
                        offset: 0,
                    },
                    &mut inline_text,
                    &mut inline_line,
                );
            }
            Child::Element(child) => {
                let before_style = crate::css::moment_reports();
                let child_style =
                    stylesheet.style_for_rc(child.style_context(&child_parent, style_state));
                let child_momentary = crate::css::moment_reports() != before_style;
                if child_style.display == Display::None {
                    continue;
                }
                if child_style.position.is_out_of_flow() {
                    positioned.push(child);
                    continue;
                }
                if !child_style.display.is_inline_level() && child_style.is_column_span_all() {
                    flush_inline_into_atoms(&mut inline_line, &mut inline_text, &mut seg_atoms);
                    inline_line.bidi = None;
                    inline_line.rtl = style.rtl;
                    flush_segment(&mut seg_atoms, true, &mut cur_y, &mut text, &mut children);
                    if let Some(spanner) = layout_element_rc(ElementLayoutInput {
                        node: child,
                        containing_x: content_x,
                        containing_y: cur_y,
                        containing_width: content_width,
                        containing_height: explicit_height,
                        size_override: (None, None),
                        floats: None,
                        list_ordinal: 1,
                        parent: child_parent.clone(),
                        context: LayoutContext {
                            viewport,
                            containing_block: descendant_block,
                            mode: LayoutMode::Flow,
                            stylesheet,
                            style_state,
                            track_viewport,
                        },
                        pre_style: Some((child_style, child_momentary)),
                    }) {
                        cur_y = spanner.rect.bottom() + spanner.margin.bottom.max(0.0);
                        children.push(spanner);
                    }
                } else if !child_style.display.is_inline_level() {
                    flush_inline_into_atoms(&mut inline_line, &mut inline_text, &mut seg_atoms);
                    inline_line.bidi = None;
                    inline_line.rtl = style.rtl;
                    let bb = child_style.break_before;
                    let ba = child_style.break_after;
                    let bi = child_style.break_inside;
                    if let Some(child_box) = layout_element_rc(ElementLayoutInput {
                        node: child,
                        containing_x: 0.0,
                        containing_y: 0.0,
                        containing_width: col_width,
                        containing_height: explicit_height,
                        size_override: (None, None),
                        floats: None,
                        list_ordinal: 1,
                        parent: child_parent.clone(),
                        context: LayoutContext {
                            viewport,
                            containing_block: descendant_block,
                            mode: LayoutMode::Flow,
                            stylesheet,
                            style_state,
                            track_viewport,
                        },
                        pre_style: Some((child_style, child_momentary)),
                    }) {
                        push_block_atoms(
                            child_box,
                            (bb, ba, bi),
                            None,
                            false,
                            &mut next_group,
                            &mut seg_atoms,
                        );
                    }
                } else {
                    if block_may_bidi && inline_line.bidi.is_none() {
                        attach_paragraph_bidi(
                            &mut inline_line,
                            &raw_children[child_idx..],
                            node,
                            style,
                            &child_parent,
                            stylesheet,
                            style_state,
                        );
                    }
                    append_inline_element(
                        InlineElementInput {
                            node: child,
                            parent: child_parent.clone(),
                            context: inline_context,
                            stylesheet,
                            style_state,
                            viewport,
                            containing_block: descendant_block,
                            track_viewport,
                        },
                        &mut inline_text,
                        &mut inline_line,
                    );
                }
            }
        }
    }
    flush_inline_into_atoms(&mut inline_line, &mut inline_text, &mut seg_atoms);
    flush_segment(&mut seg_atoms, false, &mut cur_y, &mut text, &mut children);

    let vertical_inner = padding.top + padding.bottom + border.top + border.bottom;
    let final_content_height = explicit_height
        .unwrap_or_else(|| {
            (cur_y - content_y)
                .max(0.0)
                .min(height_bounds.1)
                .max(height_bounds.0)
        })
        .max(0.0);
    let rect = Rect {
        height: final_content_height + vertical_inner,
        ..rect
    };
    let flags = child_flags(&children);
    let has_child_shift = flags.has_child_shift;
    let has_sticky = style.position == Position::Sticky || flags.has_sticky;
    let has_stacking_descendant = flags.has_stacking_descendant;
    let filters = crate::filter::Filters::of(style, font_size);
    let has_backdrop_filter = !filters.backdrop.is_empty() || flags.has_backdrop_filter;
    let has_blend_descendant = flags.has_blend_descendant;
    let has_blend_subtree =
        style.mix_blend_mode != crate::css::BlendMode::Normal || flags.has_blend_subtree;
    let has_auto_visibility =
        style.content_visibility == ContentVisibility::Auto || flags.has_auto_visibility;
    let has_anchor_data = style.anchor.is_some() || flags.has_anchor_data;
    let mut layout = LayoutBox {
        node: node.node,
        tag: node.name().to_string(),
        rect,
        background: style.background,
        backgrounds: style.layers(),
        masks: style.mask_layers(),
        background_clip_text: style.background_clip_text,
        object_fit: style.object_fit,
        object_position: style.object_position.map(Box::new),
        top_layer: false,
        transform: None,
        backface_hidden: style.backface_hidden,
        preserve_3d: preserves_3d(style, box_opacity),
        clip_path: None,
        radii: resolve_corner_radii(style.border_radius, rect.width, rect.height, font_size),
        opacity: box_opacity,
        mix_blend_mode: style.mix_blend_mode,
        shadows: resolve_shadows(style.shadows, content_width, font_size),
        filters,
        border: BoxBorder::of(style),
        outline: box_outline(style),
        text,
        control: None,
        selection: None,
        selection_color: None,
        control_selection: None,
        control_focused: false,
        control_text_origin: None,
        control_value: None,
        children,
        position: style.position,
        visual_offset: (0.0, 0.0),
        z_index: positioned_z_index(style),
        creates_stacking_context: creates_stacking_context(style) || box_opacity < 1.0,
        sticky_inset: (style.position == Position::Sticky).then(|| Box::new(style.inset)),
        font_size,
        overflow: style.overflow,
        overflow_axes: style.overflow_axes(),
        visible: style.visibility == Visibility::Visible,
        pointer_events: style.pointer_events,
        selectable: style.selectable,
        cursor: style.cursor,
        floated: false,
        inline: false,
        scroll_content: Size::default(),
        scroll_offset: (0.0, 0.0),
        svg: None,
        stable_gutter: style.scrollbar_gutter,
        flow_meta: BoxFlowMeta::None,
        scrollbar: scrollbar_for(
            stylesheet,
            (node.document, node.node),
            style,
            font_size,
            style_state,
        ),
        margin,
        child_shift: (0.0, 0.0),
        has_child_shift,
        has_sticky,
        has_stacking_descendant,
        has_backdrop_filter,
        has_blend_descendant,
        has_blend_subtree,
        has_auto_visibility,
        has_anchor_data,
    };
    if mode != LayoutMode::Flow {
        position_layout_box(
            &mut layout,
            style,
            mode,
            if mode == LayoutMode::Fixed {
                viewport_block(viewport)
            } else {
                inherited_containing_block
            },
            font_size,
        );
    }
    apply_relative_offset(&mut layout, style, inherited_containing_block, font_size);
    apply_transform(&mut layout, style, font_size);
    let positioned_block = padding_block(&layout);
    append_positioned_to(
        &mut layout,
        positioned,
        PositionedLayoutContext {
            containing_block: if style.position == Position::Static
                && style.content_visibility == ContentVisibility::Visible
                && !style.transform_style_3d
                && style.perspective.is_none()
            {
                inherited_containing_block
            } else {
                positioned_block
            },
            viewport: viewport_block(viewport),
            viewport_size: viewport,
            parent: child_parent,
            stylesheet,
            style_state,
            track_viewport,
        },
    );
    apply_perspective(&mut layout, style, font_size);
    finalize_scroll(&mut layout, padding, style_state);
    layout
}

struct NodeBreakMeta {
    break_before: BreakEdge,
    break_after: BreakEdge,
    break_inside: BreakInside,
    page_name: Option<String>,
}

fn collect_break_meta(
    document: &Document,
    stylesheet: &Stylesheet,
    state: &StyleState,
    node: NodeId,
    parent: &ParentStyle,
    out: &mut HashMap<NodeId, NodeBreakMeta>,
) {
    let style = stylesheet.style_for_rc(Subject::new(document, node).style_context(parent, state));
    if style.display == Display::None {
        return;
    }
    if style.break_before != BreakEdge::Auto
        || style.break_after != BreakEdge::Auto
        || style.break_inside != BreakInside::Auto
        || style.page_name != 0
    {
        out.insert(
            node,
            NodeBreakMeta {
                break_before: style.break_before,
                break_after: style.break_after,
                break_inside: style.break_inside,
                page_name: crate::css::css_string(style.page_name),
            },
        );
    }
    let font_size = style
        .font_size
        .resolve(parent.font_size, parent.font_size)
        .unwrap_or(parent.font_size)
        .max(0.0);
    let child_parent = ParentStyle {
        font_size,
        color: style.color,
        weight: style.font_weight,
        text: parent.text.child(&style),
        opacity: 1.0,
    };
    for child in document.element_children(node) {
        collect_break_meta(document, stylesheet, state, child, &child_parent, out);
    }
}

fn flatten_box_for_pagination(
    layout_box: &Rc<LayoutBox>,
    meta_map: &HashMap<NodeId, NodeBreakMeta>,
    inherited_page: Option<&str>,
    next_group: &mut usize,
    atoms: &mut Vec<FragmentAtom>,
) {
    let meta = meta_map.get(&layout_box.node);
    let bb = meta.map_or(BreakEdge::Auto, |m| m.break_before);
    let ba = meta.map_or(BreakEdge::Auto, |m| m.break_after);
    let bi = meta.map_or(BreakInside::Auto, |m| m.break_inside);
    let page_name = meta
        .and_then(|m| m.page_name.clone())
        .or_else(|| inherited_page.map(str::to_string));

    let is_doc_wrapper = matches!(layout_box.tag.as_str(), "#document" | "html" | "body");
    let is_transparent_block = !is_doc_wrapper
        && !bi.avoids_page_break()
        && layout_box.text.is_empty()
        && !layout_box.children.is_empty()
        && layout_box.children.iter().all(|c| !c.inline)
        && layout_box.background.alpha == 0
        && layout_box.backgrounds.is_empty()
        && layout_box.border.is_none()
        && layout_box.shadows.is_empty()
        && layout_box.transform.is_none()
        && layout_box.svg.is_none()
        && !layout_box.overflow.clips();

    if is_doc_wrapper || is_transparent_block {
        let start = atoms.len();
        for child in &layout_box.children {
            flatten_box_for_pagination(child, meta_map, page_name.as_deref(), next_group, atoms);
        }
        if atoms.len() > start {
            if bb != BreakEdge::Auto {
                atoms[start].break_before = bb;
            }
            if ba != BreakEdge::Auto {
                atoms.last_mut().expect("non-empty").break_after = ba;
            }
        }
        return;
    }

    push_block_atoms(
        layout_box.clone(),
        (bb, ba, bi),
        page_name,
        true,
        next_group,
        atoms,
    );
}

#[cold]
#[inline(never)]
fn paginate_document(
    document: &Document,
    stylesheet: &Stylesheet,
    default_page: Size,
) -> Vec<LayoutDocument> {
    let _print = crate::css::use_print_media(true);
    let probe_state = StyleState {
        viewport_width: default_page.width,
        viewport_height: default_page.height,
        ..StyleState::default()
    };
    let page0 = stylesheet.resolve_page_box(0, None, false, default_page, &probe_state);
    let content_w0 = (page0.size.width - page0.margin[1] - page0.margin[3]).max(1.0);
    let content_h0 = (page0.size.height - page0.margin[0] - page0.margin[2]).max(1.0);
    let content_viewport = Size {
        width: content_w0,
        height: content_h0,
    };
    let state = StyleState {
        viewport_width: content_viewport.width,
        viewport_height: content_viewport.height,
        ..StyleState::default()
    };
    let full = layout_with_state(document, stylesheet, content_viewport, &state);
    let _styles = crate::css::memoize_styles();
    let root_font = root_font_size(document, stylesheet, content_viewport, &state);
    let root_parent = ParentStyle {
        font_size: root_font,
        color: Color::BLACK,
        weight: FontWeight::NORMAL,
        text: SharedText::default(),
        opacity: 1.0,
    };
    let mut meta_map = HashMap::default();
    for child in document.element_children(document.root()) {
        collect_break_meta(
            document,
            stylesheet,
            &state,
            child,
            &root_parent,
            &mut meta_map,
        );
    }

    let mut atoms = Vec::new();
    let mut next_group = 0usize;
    flatten_box_for_pagination(
        &Rc::new(full.root.clone()),
        &meta_map,
        None,
        &mut next_group,
        &mut atoms,
    );

    let make_page = |page_idx: usize,
                     page_name: Option<&str>,
                     blank: bool,
                     indices: &[usize]|
     -> LayoutDocument {
        let page_box =
            stylesheet.resolve_page_box(page_idx, page_name, blank, default_page, &state);
        let [mt, mr, mb, ml] = page_box.margin;
        let area_w = (page_box.size.width - ml - mr).max(0.0);
        let area_h = (page_box.size.height - mt - mb).max(0.0);
        let mut page_text = Vec::new();
        let mut page_children = Vec::new();
        if !blank && !indices.is_empty() {
            materialize_fragment_slice(
                &atoms,
                indices,
                ml,
                mt,
                true,
                &mut page_text,
                &mut page_children,
            );
        }
        let area_rect = Rect {
            x: ml,
            y: mt,
            width: area_w,
            height: area_h,
        };
        let mut area_box = anonymous_box(
            document.root(),
            area_rect,
            page_text,
            (16.0, Cursor::Auto),
            1.0,
        );
        area_box.tag = "::page-area".to_string();
        area_box.overflow = Overflow::Hidden;
        area_box.overflow_axes = [Overflow::Hidden; 2];
        area_box.children = page_children;
        let area_flags = child_flags(&area_box.children);
        area_box.has_sticky = area_flags.has_sticky;
        area_box.has_stacking_descendant = area_flags.has_stacking_descendant;
        area_box.has_backdrop_filter = area_flags.has_backdrop_filter;
        area_box.has_blend_descendant = area_flags.has_blend_descendant;
        area_box.has_blend_subtree = area_flags.has_blend_subtree;
        area_box.has_auto_visibility = area_flags.has_auto_visibility;
        area_box.has_anchor_data = area_flags.has_anchor_data;

        let mut root = full.root.clone();
        root.rect = Rect {
            x: 0.0,
            y: 0.0,
            width: page_box.size.width,
            height: page_box.size.height,
        };
        root.background = page_box.background;
        root.scroll_content = page_box.size;
        root.scroll_offset = (0.0, 0.0);
        root.children = vec![Rc::new(area_box)];
        let root_flags = child_flags(&root.children);
        root.has_sticky = root_flags.has_sticky;
        root.has_stacking_descendant = root_flags.has_stacking_descendant;
        root.has_backdrop_filter = root_flags.has_backdrop_filter;
        root.has_blend_descendant = root_flags.has_blend_descendant;
        root.has_blend_subtree = root_flags.has_blend_subtree;
        root.has_auto_visibility = root_flags.has_auto_visibility;
        root.has_anchor_data = root_flags.has_anchor_data;
        LayoutDocument {
            viewport: page_box.size,
            root,
            images: full.images.clone(),
            prose_selections: Vec::new(),
        }
    };

    if atoms.is_empty() {
        return vec![make_page(0, None, false, &[])];
    }

    let mut pages: Vec<LayoutDocument> = Vec::new();
    let mut cur_indices: Vec<usize> = Vec::new();
    let mut cur_page_name: Option<String> = atoms[0].page_name.clone();
    let mut page_idx = 0usize;
    let mut cur_y = 0.0_f32;
    let mut pending_margin: Option<f32> = None;

    let page_avail_h = |idx: usize, name: Option<&str>| -> f32 {
        let pb = stylesheet.resolve_page_box(idx, name, false, default_page, &state);
        (pb.size.height - pb.margin[0] - pb.margin[2]).max(1.0)
    };

    let mut i = 0;
    while i < atoms.len() {
        let atom = &atoms[i];
        let name_changed = !cur_indices.is_empty() && atom.page_name != cur_page_name;
        let want_left = matches!(atom.break_before, BreakEdge::Left | BreakEdge::Verso);
        let want_right = matches!(atom.break_before, BreakEdge::Right | BreakEdge::Recto);
        if (atom.break_before.forces_page_break() || name_changed) && !cur_indices.is_empty() {
            pages.push(make_page(
                page_idx,
                cur_page_name.as_deref(),
                false,
                &cur_indices,
            ));
            cur_indices.clear();
            page_idx += 1;
            cur_y = 0.0;
            pending_margin = None;
            cur_page_name = atom.page_name.clone();
        }
        // insert a blank page when break-before: left or right requires parity matching
        if cur_indices.is_empty()
            && ((want_left && page_idx.is_multiple_of(2))
                || (want_right && !page_idx.is_multiple_of(2)))
        {
            pages.push(make_page(page_idx, cur_page_name.as_deref(), true, &[]));
            page_idx += 1;
        }
        if cur_indices.is_empty() {
            cur_page_name = atom.page_name.clone();
        }
        let avail_h = page_avail_h(page_idx, cur_page_name.as_deref());
        let top_margin = if cur_indices.is_empty() {
            if atom.break_before.forces_page_break() {
                atom.margin_top.max(0.0)
            } else {
                0.0
            }
        } else {
            collapse_margins(pending_margin.unwrap_or(0.0), atom.margin_top)
        };
        let mut group_extra = 0.0_f32;
        if !cur_indices.is_empty()
            && i + 1 < atoms.len()
            && (atom.break_after.avoids_page_break()
                || atoms[i + 1].break_before.avoids_page_break())
        {
            group_extra =
                collapse_margins(atom.margin_bottom, atoms[i + 1].margin_top) + atoms[i + 1].height;
        }
        if !cur_indices.is_empty()
            && cur_y + top_margin + atom.height + group_extra > avail_h + 0.05
        {
            pages.push(make_page(
                page_idx,
                cur_page_name.as_deref(),
                false,
                &cur_indices,
            ));
            cur_indices.clear();
            page_idx += 1;
            cur_y = 0.0;
            pending_margin = None;
            cur_page_name = atom.page_name.clone();
        }
        let eff_top = if cur_indices.is_empty() {
            if atom.break_before.forces_page_break() {
                atom.margin_top.max(0.0)
            } else {
                0.0
            }
        } else {
            collapse_margins(pending_margin.unwrap_or(0.0), atom.margin_top)
        };
        cur_indices.push(i);
        cur_y += eff_top + atom.height;
        pending_margin = Some(atom.margin_bottom);
        if atom.break_after.forces_page_break() && i + 1 < atoms.len() {
            let after_left = matches!(atom.break_after, BreakEdge::Left | BreakEdge::Verso);
            let after_right = matches!(atom.break_after, BreakEdge::Right | BreakEdge::Recto);
            pages.push(make_page(
                page_idx,
                cur_page_name.as_deref(),
                false,
                &cur_indices,
            ));
            cur_indices.clear();
            page_idx += 1;
            cur_y = 0.0;
            pending_margin = None;
            if (after_left && page_idx.is_multiple_of(2))
                || (after_right && !page_idx.is_multiple_of(2))
            {
                pages.push(make_page(page_idx, cur_page_name.as_deref(), true, &[]));
                page_idx += 1;
            }
        }
        i += 1;
    }
    if !cur_indices.is_empty() || pages.is_empty() {
        pages.push(make_page(
            page_idx,
            cur_page_name.as_deref(),
            false,
            &cur_indices,
        ));
    }
    pages
}

// vertical grid: columns run along the inline (vertical Y) axis, rows along the block (horizontal X) axis
#[cold]
#[inline(never)]
fn layout_vertical_grid_element(input: GridLayoutInput<'_>) -> LayoutBox {
    let _profile = crate::profile::scope("layout: grid");
    let GridLayoutInput {
        content_height,
        height_bounds,
        explicit_width,
        width_bounds,
        parent_opacity,
        parent_text,
        node,
        style,
        stylesheet,
        style_state,
        margin,
        padding,
        border,
        rect,
        content_x,
        content_y,
        content_width,
        font_size,
        viewport,
        containing_block,
        inherited_containing_block,
        mode,
        track_viewport,
    } = input;
    let is_rl = style.writing_mode.is_vertical_rl();
    let child_text = parent_text.child(style);
    let child_parent = ParentStyle {
        font_size,
        color: style.color,
        weight: style.font_weight,
        text: child_text.clone(),
        opacity: 1.0,
    };
    let box_opacity = style.opacity * parent_opacity;
    let item_block = if style.position == Position::Static {
        inherited_containing_block
    } else {
        containing_block
    };
    let column_gap = style
        .gap
        .resolve(content_height.unwrap_or(0.0), font_size)
        .unwrap_or(0.0)
        .max(0.0);
    let row_gap = style
        .row_gap
        .resolve(explicit_width.unwrap_or(content_width), font_size)
        .unwrap_or(0.0)
        .max(0.0);
    let generated = node.generated_content(stylesheet, style_state);
    let mut sources = Vec::new();
    let mut positioned = Vec::new();
    let mut run: Vec<(Option<NodeId>, &str)> = Vec::new();
    node.for_each_child(
        &generated,
        stylesheet,
        &child_parent,
        style_state,
        |child| match child {
            Child::Text(text_node, value) => run.push((text_node, value)),
            Child::Element(child) => {
                let before_style = crate::css::moment_reports();
                let child_style =
                    stylesheet.style_for_rc(child.style_context(&child_parent, style_state));
                let child_momentary = crate::css::moment_reports() != before_style;
                if child_style.display == Display::None {
                    return;
                }
                if run.iter().any(|(_, value)| !value.trim().is_empty()) {
                    sources.push((FlexSource::Text(std::mem::take(&mut run)), None));
                }
                run.clear();
                if child_style.position.is_out_of_flow() {
                    positioned.push(child);
                    return;
                }
                sources.push((
                    FlexSource::Element(child),
                    Some((child_style, child_momentary)),
                ));
            }
        },
    );
    if run.iter().any(|(_, value)| !value.trim().is_empty()) {
        sources.push((FlexSource::Text(run), None));
    }
    let mut anonymous_style: Option<Rc<Style>> = None;
    let mut items = sources
        .into_iter()
        .map(|(source, child_style)| {
            let (child_style, style_momentary) = child_style.unwrap_or_else(|| {
                let anon = anonymous_style.get_or_insert_with(|| {
                    let mut anon = *style;
                    anon.margin = Edges::zero();
                    anon.padding = Edges::zero();
                    anon.width = Length::Auto;
                    anon.height = Length::Auto;
                    anon.border = [BorderSide::INITIAL; 4];
                    anon.order = 0;
                    anon.align_self = None;
                    anon.justify_self = None;
                    anon.grid_column = GridPlacement::AUTO;
                    anon.grid_row = GridPlacement::AUTO;
                    Rc::new(anon)
                });
                (anon.clone(), false)
            });
            let child_font = child_style
                .font_size
                .resolve(font_size, font_size)
                .unwrap_or(font_size)
                .max(0.0);
            let m = resolve_margins(
                child_style.margin,
                explicit_width.unwrap_or(content_width),
                child_font,
            );
            let p = resolve_edges(
                child_style.padding,
                explicit_width.unwrap_or(content_width),
                child_font,
            );
            let b = used_border(&child_style);
            GridItem {
                source,
                style: child_style,
                style_momentary,
                margin: m,
                padding: p,
                border: b,
                area: [(0, 1); 2],
                width: None,
                layout: None,
            }
        })
        .collect::<Vec<_>>();
    if items.iter().any(|item| item.style.order != 0) {
        items.sort_by_key(|item| item.style.order);
    }

    let areas = style.grid_template_areas.map();
    let mut columns = explicit_grid_tracks(
        &style.grid_template_columns.list(),
        content_height,
        column_gap,
        font_size,
    );
    let mut rows = explicit_grid_tracks(
        &style.grid_template_rows.list(),
        explicit_width,
        row_gap,
        font_size,
    );
    let auto_columns = implicit_track_sizes(style.grid_auto_columns);
    let auto_rows = implicit_track_sizes(style.grid_auto_rows);
    columns.pad_to(areas.columns, &auto_columns);
    rows.pad_to(areas.rows, &auto_rows);
    for area in &areas.areas {
        rows.names
            .push((area.rows.0, format!("{}-start", area.name)));
        rows.names.push((area.rows.1, format!("{}-end", area.name)));
        columns
            .names
            .push((area.columns.0, format!("{}-start", area.name)));
        columns
            .names
            .push((area.columns.1, format!("{}-end", area.name)));
    }
    let placements = items
        .iter()
        .map(|item| {
            [
                resolve_grid_placement(item.style.grid_column, &columns),
                resolve_grid_placement(item.style.grid_row, &rows),
            ]
        })
        .collect::<Vec<_>>();
    let (placed, counts, shift) = place_grid_items(
        &placements,
        [columns.tracks.len(), rows.tracks.len()],
        style.grid_auto_flow_column,
        style.grid_auto_flow_dense,
        [false, false],
    );
    for (item, area) in items.iter_mut().zip(placed) {
        item.area = area;
    }
    let column_tracks = columns.all_tracks(counts[0], shift[0], &auto_columns);
    let row_tracks = rows.all_tracks(counts[1], shift[1], &auto_rows);
    let column_collapsed = collapsed_tracks(&columns, counts[0], shift[0], &items, 0);
    let row_collapsed = collapsed_tracks(&rows, counts[1], shift[1], &items, 1);

    let lay_out = |item: &GridItem<'_>,
                   cell_width: Option<f32>,
                   cell_height: Option<f32>,
                   override_size: (Option<f32>, Option<f32>)|
     -> Option<Rc<LayoutBox>> {
        match &item.source {
            FlexSource::Text(pieces) => {
                let joined: String = pieces.iter().map(|(_, t)| *t).collect();
                let run_font = font_style(&item.style, font_size);
                let adv = measure_text(&joined, item.style.font_family, font_size, run_font, 0.0);
                let lh = used_line_height(&item.style, font_size);
                let w = override_size.0.unwrap_or(lh);
                let h = override_size.1.unwrap_or(adv);
                let run = TextRun {
                    text: joined,
                    x: 0.0,
                    y: 0.0,
                    width: adv,
                    font_size,
                    letter_spacing: 0.0,
                    font_stack: item.style.font_family,
                    color: text_color(&item.style),
                    font: run_font,
                    rtl: item.style.rtl,
                    writing_mode: style.writing_mode,
                    text_orientation: item.style.text_orientation,
                    decoration: item.style.text_decoration,
                    node: pieces.first().and_then(|(n, _)| *n),
                    node_offset: 0,
                    source_len: 0,
                };
                Some(Rc::new(anonymous_box(
                    node.node,
                    Rect {
                        x: 0.0,
                        y: 0.0,
                        width: w,
                        height: h,
                    },
                    vec![run],
                    (font_size, style.cursor),
                    box_opacity,
                )))
            }
            _ => layout_element_rc(ElementLayoutInput {
                node: item.source.subject().expect("element source"),
                containing_x: 0.0,
                containing_y: 0.0,
                containing_width: cell_width.unwrap_or(explicit_width.unwrap_or(content_width)),
                containing_height: cell_height.or(content_height),
                size_override: override_size,
                floats: None,
                list_ordinal: 1,
                parent: child_parent.clone(),
                context: LayoutContext {
                    viewport,
                    containing_block: item_block,
                    mode: LayoutMode::Flow,
                    stylesheet,
                    style_state,
                    track_viewport,
                },
                pre_style: Some((item.style.clone(), item.style_momentary)),
            }),
        }
    };

    // measure items once to size inline (column) tracks along Y
    for item in &mut items {
        item.layout = lay_out(item, None, None, (None, None));
    }
    let col_items: Vec<(usize, usize)> = items.iter().map(|item| item.area[0]).collect();
    let mut column_sizes = size_grid_tracks(
        GridAxis {
            tracks: &column_tracks,
            collapsed: &column_collapsed,
            available: content_height,
            gap: column_gap,
            font_size,
            stretch: style.justify_content == JustifyContent::FlexStart,
        },
        &col_items,
        &mut |index, _| {
            let item = &items[index];
            let h = item.layout.as_ref().map_or(0.0, |b| {
                b.rect.height + item.margin.top + item.margin.bottom
            });
            [h, h, h]
        },
    );
    let cols_total = grid_tracks_total(&column_sizes, &column_collapsed, column_gap);
    let final_content_height = content_height.unwrap_or_else(|| {
        let bounded = cols_total.min(height_bounds.1).max(height_bounds.0);
        if bounded != cols_total {
            column_sizes = size_grid_tracks(
                GridAxis {
                    tracks: &column_tracks,
                    collapsed: &column_collapsed,
                    available: Some(bounded),
                    gap: column_gap,
                    font_size,
                    stretch: style.justify_content == JustifyContent::FlexStart,
                },
                &col_items,
                &mut |index, _| {
                    let item = &items[index];
                    let h = item.layout.as_ref().map_or(0.0, |b| {
                        b.rect.height + item.margin.top + item.margin.bottom
                    });
                    [h, h, h]
                },
            );
        }
        bounded
    });
    let column_offsets = grid_track_offsets(
        &column_sizes,
        &column_collapsed,
        column_gap,
        final_content_height,
        style.justify_content,
    );
    let span_size = |offsets: &[f32], sizes: &[f32], (start, span): (usize, usize)| {
        let end = start + span - 1;
        offsets[end] + sizes[end] - offsets[start]
    };
    let justify = |item: &GridItem<'_>| {
        let (start_m, end_m) = if style.rtl {
            (item.style.margin.bottom, item.style.margin.top)
        } else {
            (item.style.margin.top, item.style.margin.bottom)
        };
        auto_margin_alignment(start_m, end_m)
            .unwrap_or(item.style.justify_self.unwrap_or(style.justify_items))
    };
    let align = |item: &GridItem<'_>| {
        let (start_m, end_m) = if is_rl {
            (item.style.margin.right, item.style.margin.left)
        } else {
            (item.style.margin.left, item.style.margin.right)
        };
        auto_margin_alignment(start_m, end_m)
            .unwrap_or(item.style.align_self.unwrap_or(style.align_items))
    };
    // lay out each item at its resolved column (inline Y) size so its block (X) size is exact
    for item in &mut items {
        let cell_height = span_size(&column_offsets, &column_sizes, item.area[0]);
        let item_justify = justify(item);
        let override_h = if item_justify == AlignItems::Stretch && item.style.height == Length::Auto
        {
            let inner =
                item.padding.top + item.padding.bottom + item.border.top + item.border.bottom;
            Some((cell_height - item.margin.top - item.margin.bottom - inner).max(0.0))
        } else {
            None
        };
        item.layout = lay_out(item, None, Some(cell_height), (None, override_h));
    }
    let row_items: Vec<(usize, usize)> = items.iter().map(|item| item.area[1]).collect();
    let mut row_sizes = size_grid_tracks(
        GridAxis {
            tracks: &row_tracks,
            collapsed: &row_collapsed,
            available: explicit_width,
            gap: row_gap,
            font_size,
            stretch: style.align_content == AlignContent::Stretch,
        },
        &row_items,
        &mut |index, _| {
            let item = &items[index];
            let w = item
                .layout
                .as_ref()
                .map_or(0.0, |b| b.rect.width + item.margin.left + item.margin.right);
            [w, w, w]
        },
    );
    let rows_total = grid_tracks_total(&row_sizes, &row_collapsed, row_gap);
    let final_content_width = explicit_width.unwrap_or_else(|| {
        let bounded = rows_total.min(width_bounds.1).max(width_bounds.0);
        if bounded != rows_total {
            row_sizes = size_grid_tracks(
                GridAxis {
                    tracks: &row_tracks,
                    collapsed: &row_collapsed,
                    available: Some(bounded),
                    gap: row_gap,
                    font_size,
                    stretch: style.align_content == AlignContent::Stretch,
                },
                &row_items,
                &mut |index, _| {
                    let item = &items[index];
                    let w = item
                        .layout
                        .as_ref()
                        .map_or(0.0, |b| b.rect.width + item.margin.left + item.margin.right);
                    [w, w, w]
                },
            );
        }
        bounded
    });
    let row_offsets = grid_track_offsets(
        &row_sizes,
        &row_collapsed,
        row_gap,
        final_content_width,
        justify_for_content(style.align_content),
    );
    let mut children = Vec::with_capacity(items.len());
    for item in &mut items {
        let Some(mut child) = item.layout.take() else {
            continue;
        };
        let cell_height = span_size(&column_offsets, &column_sizes, item.area[0]);
        let cell_width = span_size(&row_offsets, &row_sizes, item.area[1]);
        let cell_y = if style.rtl {
            final_content_height - (column_offsets[item.area[0].0] + cell_height)
        } else {
            column_offsets[item.area[0].0]
        };
        let cell_x = if is_rl {
            final_content_width - (row_offsets[item.area[1].0] + cell_width)
        } else {
            row_offsets[item.area[1].0]
        };
        let item_align = align(item);
        let item_justify = justify(item);
        if item_align == AlignItems::Stretch && item.style.width == Length::Auto {
            let inner =
                item.padding.left + item.padding.right + item.border.left + item.border.right;
            let target_w = (cell_width - item.margin.left - item.margin.right - inner).max(0.0);
            let target_h = if item_justify == AlignItems::Stretch
                && item.style.height == Length::Auto
            {
                let inner_h =
                    item.padding.top + item.padding.bottom + item.border.top + item.border.bottom;
                Some((cell_height - item.margin.top - item.margin.bottom - inner_h).max(0.0))
            } else {
                None
            };
            if (child.rect.width - inner - target_w).abs() > 0.01 {
                child = lay_out(
                    item,
                    Some(cell_width),
                    Some(cell_height),
                    (Some(target_w), target_h),
                )
                .unwrap_or(child);
            }
        }
        let free_x = cell_width - child.rect.width - item.margin.left - item.margin.right;
        let free_y = cell_height - child.rect.height - item.margin.top - item.margin.bottom;
        let ax = align_offset(item_align, free_x, 0.0);
        let jy = align_offset(item_justify, free_y, 0.0);
        let desired_x = if is_rl {
            content_x + cell_x + cell_width - item.margin.right - child.rect.width - ax
        } else {
            content_x + cell_x + item.margin.left + ax
        };
        let desired_y = if style.rtl {
            content_y + cell_y + cell_height - item.margin.bottom - child.rect.height - jy
        } else {
            content_y + cell_y + item.margin.top + jy
        };
        let offset = (desired_x - child.rect.x, desired_y - child.rect.y);
        if offset != (0.0, 0.0) {
            translate_layout_box(Rc::make_mut(&mut child), offset.0, offset.1);
        }
        children.push(child);
    }
    let horizontal_inner = padding.left + padding.right + border.left + border.right;
    let gutter = (rect.width - (content_width + horizontal_inner)).max(0.0);
    let rect = Rect {
        width: final_content_width + horizontal_inner + gutter,
        height: final_content_height + padding.top + padding.bottom + border.top + border.bottom,
        ..rect
    };
    let flags = child_flags(&children);
    let has_child_shift = flags.has_child_shift;
    let has_sticky = style.position == Position::Sticky || flags.has_sticky;
    let has_stacking_descendant = flags.has_stacking_descendant;
    let filters = crate::filter::Filters::of(style, font_size);
    let has_backdrop_filter = !filters.backdrop.is_empty() || flags.has_backdrop_filter;
    let has_blend_descendant = flags.has_blend_descendant;
    let has_blend_subtree =
        style.mix_blend_mode != crate::css::BlendMode::Normal || flags.has_blend_subtree;
    let has_auto_visibility =
        style.content_visibility == ContentVisibility::Auto || flags.has_auto_visibility;
    let has_anchor_data = style.anchor.is_some() || flags.has_anchor_data;
    let mut layout = LayoutBox {
        node: node.node,
        tag: node.name().to_string(),
        rect,
        background: style.background,
        backgrounds: style.layers(),
        masks: style.mask_layers(),
        background_clip_text: style.background_clip_text,
        object_fit: style.object_fit,
        object_position: style.object_position.map(Box::new),
        top_layer: false,
        transform: None,
        backface_hidden: style.backface_hidden,
        preserve_3d: preserves_3d(style, box_opacity),
        clip_path: None,
        radii: resolve_corner_radii(style.border_radius, rect.width, rect.height, font_size),
        opacity: box_opacity,
        mix_blend_mode: style.mix_blend_mode,
        shadows: resolve_shadows(style.shadows, final_content_width, font_size),
        filters,
        border: BoxBorder::of(style),
        outline: box_outline(style),
        text: Vec::new(),
        control_value: None,
        control_selection: None,
        control_focused: false,
        control_text_origin: None,
        children,
        position: style.position,
        visual_offset: (0.0, 0.0),
        z_index: positioned_z_index(style),
        creates_stacking_context: creates_stacking_context(style) || box_opacity < 1.0,
        sticky_inset: (style.position == Position::Sticky).then(|| Box::new(style.inset)),
        font_size,
        overflow: style.overflow,
        overflow_axes: style.overflow_axes(),
        visible: style.visibility == Visibility::Visible,
        pointer_events: style.pointer_events,
        selectable: style.selectable,
        cursor: style.cursor,
        floated: false,
        inline: false,
        control: None,
        selection: None,
        selection_color: None,
        scroll_content: Size::default(),
        scroll_offset: (0.0, 0.0),
        svg: None,
        stable_gutter: style.scrollbar_gutter,
        flow_meta: BoxFlowMeta::None,
        scrollbar: scrollbar_for(
            stylesheet,
            (node.document, node.node),
            style,
            font_size,
            style_state,
        ),
        margin,
        child_shift: (0.0, 0.0),
        has_child_shift,
        has_sticky,
        has_stacking_descendant,
        has_backdrop_filter,
        has_blend_descendant,
        has_blend_subtree,
        has_auto_visibility,
        has_anchor_data,
    };
    if mode != LayoutMode::Flow {
        position_layout_box(
            &mut layout,
            style,
            mode,
            if mode == LayoutMode::Fixed {
                viewport_block(viewport)
            } else {
                inherited_containing_block
            },
            font_size,
        );
    }
    apply_relative_offset(&mut layout, style, inherited_containing_block, font_size);
    apply_transform(&mut layout, style, font_size);
    let positioned_block = padding_block(&layout);
    append_positioned_to(
        &mut layout,
        positioned,
        PositionedLayoutContext {
            containing_block: if style.position == Position::Static
                && style.content_visibility == ContentVisibility::Visible
                && !style.transform_style_3d
                && style.perspective.is_none()
            {
                inherited_containing_block
            } else {
                positioned_block
            },
            viewport: viewport_block(viewport),
            viewport_size: viewport,
            parent: child_parent,
            stylesheet,
            style_state,
            track_viewport,
        },
    );
    apply_perspective(&mut layout, style, font_size);
    finalize_scroll(&mut layout, padding, style_state);
    layout
}

#[derive(Clone, Copy)]
struct SubgridEnv<'a> {
    stylesheet: &'a Stylesheet,
    style_state: &'a StyleState,
    viewport: Size,
    containing_block: ContainingBlock,
    track_viewport: bool,
}

#[derive(Clone)]
struct SubgridAxisSlice {
    // absolute (start, end) coordinates of each spanned track
    tracks: Vec<(f32, f32)>,
    collapsed: Vec<bool>,
    parent_gap: f32,
}

enum TrackContributor {
    Direct(usize, (usize, usize)),
    SubgridLeaf {
        path: Vec<usize>,
        span: (usize, usize),
        extra: f32,
    },
    SubgridEdge((usize, usize), f32),
}

impl TrackContributor {
    fn span(&self) -> (usize, usize) {
        match self {
            Self::Direct(_, span) | Self::SubgridEdge(span, _) => *span,
            Self::SubgridLeaf { span, .. } => *span,
        }
    }
}

struct PreparedSubgrid<'a> {
    node: Subject<'a>,
    style: Rc<Style>,
    child_parent: ParentStyle,
    font_size: f32,
    text_context: InlineContext,
    margin: ResolvedEdges,
    padding: ResolvedEdges,
    border: ResolvedEdges,
    gaps: [f32; 2],
    parent_gaps: [f32; 2],
    subgridded: [bool; 2],
    counts: [usize; 2],
    explicit_cols: ExplicitTracks,
    explicit_rows: ExplicitTracks,
    auto_cols: Vec<TrackSize>,
    auto_rows: Vec<TrackSize>,
    shift: [usize; 2],
    items: Vec<GridItem<'a>>,
    nested: Vec<Option<Box<PreparedSubgrid<'a>>>>,
    positioned: Vec<Subject<'a>>,
    positioned_generated: Vec<(PseudoElement, String)>,
    // resolved local column edges and collapsed flags for a row-only subgrid
    own_col_edges: Vec<(f32, f32)>,
    own_col_collapsed: Vec<bool>,
}

fn is_subgrid_item(item: &GridItem<'_>, axis: usize) -> bool {
    matches!(item.source, FlexSource::Element(_))
        && matches!(item.style.display, Display::Grid | Display::InlineGrid)
        && item.style.content_visibility != ContentVisibility::Hidden
        && if axis == 0 {
            item.style.grid_template_columns.is_subgrid()
        } else {
            item.style.grid_template_rows.is_subgrid()
        }
}

fn slice_line_names(
    names: &[(usize, String)],
    shift: usize,
    (start, span): (usize, usize),
) -> Vec<(usize, String)> {
    names
        .iter()
        .filter_map(|(line, name)| {
            let abs = line + shift;
            (abs >= start && abs <= start + span).then(|| (abs - start, name.clone()))
        })
        .collect()
}

fn clamp_subgrid_placement(
    placement: GridPlacement,
    lines: &ExplicitTracks,
) -> (Option<i32>, usize) {
    let span_limit = lines.tracks.len().max(1);
    let resolve_line = |side: GridLine, suffix: &str| match side {
        GridLine::Line(number) if number > 0 => Some(number - 1),
        GridLine::Line(number) => Some(span_limit as i32 + 1 + number),
        GridLine::Named(name, nth) => Some(find_named_line(
            lines,
            &crate::grid::name(name),
            suffix,
            nth,
        )),
        _ => None,
    };
    let span_of = |side: GridLine| match side {
        GridLine::Span(n) => (n as usize).clamp(1, span_limit),
        _ => 1,
    };
    let limit_i = span_limit as i32;
    match (
        resolve_line(placement.start, "start"),
        resolve_line(placement.end, "end"),
    ) {
        (Some(start), Some(end)) => {
            let (lo, hi) = (start.min(end), start.max(end));
            if lo >= limit_i {
                (Some(limit_i - 1), 1)
            } else if hi <= 0 {
                (Some(0), 1)
            } else {
                let clamped_lo = lo.max(0);
                let clamped_hi = hi.min(limit_i);
                (Some(clamped_lo), (clamped_hi - clamped_lo).max(1) as usize)
            }
        }
        (Some(start), None) => {
            let clamped = start.clamp(0, limit_i - 1);
            let max_span = (limit_i - clamped) as usize;
            (Some(clamped), span_of(placement.end).min(max_span).max(1))
        }
        (None, Some(end)) => {
            let clamped_end = end.clamp(1, limit_i);
            let span = span_of(placement.start).min(clamped_end as usize).max(1);
            (Some(clamped_end - span as i32), span)
        }
        (None, None) => match placement.start {
            GridLine::Span(_) => (None, span_of(placement.start)),
            _ => (None, span_of(placement.end)),
        },
    }
}

#[allow(clippy::too_many_arguments)]
fn grid_item_width_contribution(
    item: &GridItem<'_>,
    text_context: InlineContext,
    child_parent: &ParentStyle,
    content_width: f32,
    font_size: f32,
    style_ctx: (&Stylesheet, &StyleState),
    [need_floor, need_min, need_max]: [bool; 3],
    cache: &mut (Option<f32>, Option<f32>),
) -> [f32; 3] {
    let (stylesheet, style_state) = style_ctx;
    let measure = |minimum: bool| match &item.source {
        FlexSource::Text(pieces) => {
            let (min, max) = text_intrinsic_widths(pieces, text_context);
            if minimum { min } else { max }
        }
        _ => intrinsic_width(
            MaxContentInput {
                node: item.source.subject().expect("element source"),
                stylesheet,
                style_state,
                parent: child_parent.clone(),
                containing_width: content_width,
                own_width: true,
                definite: false,
                pre_style: Some((item.style.clone(), item.style_momentary)),
            },
            minimum,
        ),
    };
    let get_min = |cache: &mut (Option<f32>, Option<f32>)| -> f32 {
        if let Some(value) = cache.0 {
            return value;
        }
        match &item.source {
            FlexSource::Text(pieces) => {
                let (min, max) = text_intrinsic_widths(pieces, text_context);
                cache.0 = Some(min);
                cache.1 = Some(max);
                min
            }
            _ => {
                let value = measure(true);
                cache.0 = Some(value);
                value
            }
        }
    };
    let get_max = |cache: &mut (Option<f32>, Option<f32>)| -> f32 {
        if let Some(value) = cache.1 {
            return value;
        }
        match &item.source {
            FlexSource::Text(pieces) => {
                let (min, max) = text_intrinsic_widths(pieces, text_context);
                cache.0 = Some(min);
                cache.1 = Some(max);
                max
            }
            _ => {
                let value = measure(false);
                cache.1 = Some(value);
                value
            }
        }
    };
    let floor = if need_floor {
        let scrolls = item.style.overflow_axes()[0] != Overflow::Visible;
        let own = item.style.min_width.resolve(content_width, font_size);
        match own {
            None if !scrolls => get_min(cache),
            own => {
                let inner =
                    item.padding.left + item.padding.right + item.border.left + item.border.right;
                let own = own.unwrap_or(0.0);
                item.margin.left
                    + item.margin.right
                    + match item.style.box_sizing {
                        crate::css::BoxSizing::BorderBox => own.max(inner),
                        crate::css::BoxSizing::ContentBox => own + inner,
                    }
            }
        }
    } else {
        0.0
    };
    let minimum = if need_min { get_min(cache) } else { 0.0 };
    let maximum = if need_max { get_max(cache) } else { 0.0 };
    [floor, minimum, maximum]
}

fn grid_item_row_contribution(item: &GridItem<'_>, font_size: f32) -> [f32; 3] {
    let margins = item.margin.top + item.margin.bottom;
    let height = item
        .layout
        .as_ref()
        .map_or(0.0, |layout| layout.rect.height)
        + margins;
    let own = item.style.height;
    let scrolls = item.style.overflow_axes()[1] != Overflow::Visible;
    let minimum = if (item.style.min_height != Length::Auto || scrolls)
        && (own == Length::Auto || own.has_percent())
    {
        let frame = item.padding.top + item.padding.bottom + item.border.top + item.border.bottom;
        let least = resolve_height(item.style.min_height, None, font_size).unwrap_or(0.0);
        let least = match item.style.box_sizing {
            crate::css::BoxSizing::BorderBox => least.max(frame),
            crate::css::BoxSizing::ContentBox => least + frame,
        };
        (least + margins).min(height)
    } else {
        height
    };
    [minimum, height, height]
}

fn lookup_subgrid_leaf<'a, 'b>(
    roots: &'b [Option<Box<PreparedSubgrid<'a>>>],
    path: &[usize],
) -> (&'b PreparedSubgrid<'a>, &'b GridItem<'a>) {
    let mut current = roots[path[0]]
        .as_deref()
        .expect("subgrid root should exist");
    for &step in &path[1..path.len() - 1] {
        current = current.nested[step]
            .as_deref()
            .expect("nested subgrid should exist");
    }
    let leaf = &current.items[*path.last().expect("leaf path non-empty")];
    (current, leaf)
}

fn collect_subgrid_contributors(
    sub: &PreparedSubgrid<'_>,
    axis: usize,
    parent_start: usize,
    outer_edges: (f32, f32),
    path: &mut Vec<usize>,
    out: &mut Vec<TrackContributor>,
) {
    let span = sub.counts[axis].max(1);
    let half_diff = (sub.gaps[axis] - sub.parent_gaps[axis]) * 0.5;
    if span == 1 {
        let edge_total = (outer_edges.0 + outer_edges.1).max(0.0);
        if edge_total > 0.0 {
            out.push(TrackContributor::SubgridEdge((parent_start, 1), edge_total));
        }
    } else {
        if outer_edges.0 > 0.0 {
            out.push(TrackContributor::SubgridEdge(
                (parent_start, 1),
                outer_edges.0,
            ));
        }
        if outer_edges.1 > 0.0 {
            out.push(TrackContributor::SubgridEdge(
                (parent_start + span - 1, 1),
                outer_edges.1,
            ));
        }
    }
    for (index, item) in sub.items.iter().enumerate() {
        let (local_start, local_span) = item.area[axis];
        let local_end = local_start + local_span;
        let add_start = if local_start == 0 {
            outer_edges.0
        } else {
            half_diff
        };
        let add_end = if local_end == span {
            outer_edges.1
        } else {
            half_diff
        };
        path.push(index);
        if let Some(child_sub) = sub.nested[index].as_deref()
            && child_sub.subgridded[axis]
        {
            let (own_start, own_end) = if axis == 0 {
                (
                    child_sub.margin.left + child_sub.border.left + child_sub.padding.left,
                    child_sub.margin.right + child_sub.border.right + child_sub.padding.right,
                )
            } else {
                (
                    child_sub.margin.top + child_sub.border.top + child_sub.padding.top,
                    child_sub.margin.bottom + child_sub.border.bottom + child_sub.padding.bottom,
                )
            };
            collect_subgrid_contributors(
                child_sub,
                axis,
                parent_start + local_start,
                (add_start + own_start, add_end + own_end),
                path,
                out,
            );
        } else {
            out.push(TrackContributor::SubgridLeaf {
                path: path.clone(),
                span: (parent_start + local_start, local_span),
                extra: add_start + add_end,
            });
        }
        path.pop();
    }
}

type LineNames = Vec<(usize, String)>;
type StyledSource<'a> = (FlexSource<'a>, Option<(Rc<Style>, bool)>);

#[allow(clippy::too_many_arguments)]
fn prepare_subgrid_item<'a>(
    node: Subject<'a>,
    item: &GridItem<'a>,
    parent_style: &ParentStyle,
    subgridded: [bool; 2],
    parent_spans: [usize; 2],
    parent_gaps: [f32; 2],
    inherited_names: (LineNames, LineNames),
    containing_width: f32,
    containing_height: Option<f32>,
    env: &SubgridEnv<'a>,
) -> PreparedSubgrid<'a> {
    let style = item.style.clone();
    let font_size = style
        .font_size
        .resolve(parent_style.font_size, parent_style.font_size)
        .unwrap_or(parent_style.font_size)
        .max(0.0);
    let child_text = parent_style.text.child(&style);
    let child_parent = ParentStyle {
        font_size,
        color: style.color,
        weight: style.font_weight,
        text: child_text.clone(),
        opacity: 1.0,
    };
    let line_height = used_line_height(&style, font_size);
    let text_context = InlineContext {
        font_size,
        line_height,
        color: text_color(&style),
        weight: style.font_weight,
        text: *child_text,
        opacity: 1.0,
        content_width: containing_width,
        content_x: 0.0,
        align: style.text_align,
        raise: 0.0,
    };
    let col_gap = if subgridded[0] && style.gap == Length::Auto {
        parent_gaps[0]
    } else {
        style
            .gap
            .resolve(containing_width, font_size)
            .unwrap_or(0.0)
            .max(0.0)
    };
    let row_gap = if subgridded[1] && style.row_gap == Length::Auto {
        parent_gaps[1]
    } else {
        style
            .row_gap
            .resolve(containing_height.unwrap_or(0.0), font_size)
            .unwrap_or(0.0)
            .max(0.0)
    };
    let gaps = [col_gap, row_gap];

    static EMPTY_GENERATED: [Option<String>; 2] = [None, None];
    let [before_gen, after_gen] = node.generated_content(env.stylesheet, env.style_state);
    let mut sources = Vec::new();
    let mut positioned = Vec::new();
    let mut positioned_generated = Vec::new();
    let push_generated =
        |pseudo: PseudoElement,
         content: Option<String>,
         sources: &mut Vec<StyledSource<'a>>,
         positioned_generated: &mut Vec<(PseudoElement, String)>| {
            let Some(content) = content else {
                return;
            };
            let subject = Subject {
                document: node.document,
                node: node.node,
                generated: Some((pseudo, content.as_str())),
            };
            let before_style = crate::css::moment_reports();
            let child_style = env
                .stylesheet
                .style_for_rc(subject.style_context(&child_parent, env.style_state));
            let child_momentary = crate::css::moment_reports() != before_style;
            if child_style.display == Display::None {
                return;
            }
            if child_style.position.is_out_of_flow() {
                positioned_generated.push((pseudo, content));
                return;
            }
            sources.push((
                FlexSource::Generated(node.document, node.node, pseudo, content),
                Some((child_style, child_momentary)),
            ));
        };
    push_generated(
        PseudoElement::Before,
        before_gen,
        &mut sources,
        &mut positioned_generated,
    );
    let mut run: Vec<(Option<NodeId>, &str)> = Vec::new();
    for child in node.children(
        &EMPTY_GENERATED,
        env.stylesheet,
        &child_parent,
        env.style_state,
    ) {
        match child {
            Child::Text(text_node, value) => run.push((text_node, value)),
            Child::Element(child) => {
                let before_style = crate::css::moment_reports();
                let child_style = env
                    .stylesheet
                    .style_for_rc(child.style_context(&child_parent, env.style_state));
                let child_momentary = crate::css::moment_reports() != before_style;
                if child_style.display == Display::None {
                    continue;
                }
                if run.iter().any(|(_, value)| !value.trim().is_empty()) {
                    sources.push((FlexSource::Text(std::mem::take(&mut run)), None));
                }
                run.clear();
                if child_style.position.is_out_of_flow() {
                    positioned.push(child);
                    continue;
                }
                sources.push((
                    FlexSource::Element(child),
                    Some((child_style, child_momentary)),
                ));
            }
        }
    }
    if run.iter().any(|(_, value)| !value.trim().is_empty()) {
        sources.push((FlexSource::Text(run), None));
    }
    push_generated(
        PseudoElement::After,
        after_gen,
        &mut sources,
        &mut positioned_generated,
    );
    let mut anonymous_style: Option<Rc<Style>> = None;
    let mut items = sources
        .into_iter()
        .map(|(source, child_style)| {
            let (child_style, style_momentary) = child_style.unwrap_or_else(|| {
                let anon = anonymous_style.get_or_insert_with(|| {
                    let mut anon = *style;
                    anon.margin = Edges::zero();
                    anon.padding = Edges::zero();
                    anon.width = Length::Auto;
                    anon.height = Length::Auto;
                    anon.border = [BorderSide::INITIAL; 4];
                    anon.order = 0;
                    anon.align_self = None;
                    anon.justify_self = None;
                    anon.grid_column = GridPlacement::AUTO;
                    anon.grid_row = GridPlacement::AUTO;
                    Rc::new(anon)
                });
                (anon.clone(), false)
            });
            let child_font_size = child_style
                .font_size
                .resolve(font_size, font_size)
                .unwrap_or(font_size)
                .max(0.0);
            let margin = resolve_margins(child_style.margin, containing_width, child_font_size);
            let padding = resolve_edges(child_style.padding, containing_width, child_font_size);
            let border = used_border(&child_style);
            GridItem {
                source,
                style: child_style,
                style_momentary,
                margin,
                padding,
                border,
                area: [(0, 1); 2],
                width: None,
                layout: None,
            }
        })
        .collect::<Vec<_>>();
    if items.iter().any(|item| item.style.order != 0) {
        items.sort_by_key(|item| item.style.order);
    }

    let areas = style.grid_template_areas.map();
    let auto_cols = implicit_track_sizes(style.grid_auto_columns);
    let auto_rows = implicit_track_sizes(style.grid_auto_rows);
    let mut explicit_cols = if subgridded[0] {
        let span = parent_spans[0].max(1);
        let mut names = inherited_names.0;
        names.extend(style.grid_template_columns.list().subgrid_line_names(span));
        names.sort_by_key(|(line, _)| *line);
        ExplicitTracks {
            tracks: vec![TrackSize::AUTO; span],
            fit: vec![false; span],
            names,
        }
    } else {
        let mut cols = explicit_grid_tracks(
            &style.grid_template_columns.list(),
            Some(containing_width),
            col_gap,
            font_size,
        );
        cols.pad_to(areas.columns, &auto_cols);
        cols
    };
    let mut explicit_rows = if subgridded[1] {
        let span = parent_spans[1].max(1);
        let mut names = inherited_names.1;
        names.extend(style.grid_template_rows.list().subgrid_line_names(span));
        names.sort_by_key(|(line, _)| *line);
        ExplicitTracks {
            tracks: vec![TrackSize::AUTO; span],
            fit: vec![false; span],
            names,
        }
    } else {
        let mut rows = explicit_grid_tracks(
            &style.grid_template_rows.list(),
            containing_height,
            row_gap,
            font_size,
        );
        rows.pad_to(areas.rows, &auto_rows);
        rows
    };
    for area in &areas.areas {
        let r0 = if subgridded[1] {
            area.rows.0.min(explicit_rows.tracks.len())
        } else {
            area.rows.0
        };
        let r1 = if subgridded[1] {
            area.rows.1.min(explicit_rows.tracks.len())
        } else {
            area.rows.1
        };
        let c0 = if subgridded[0] {
            area.columns.0.min(explicit_cols.tracks.len())
        } else {
            area.columns.0
        };
        let c1 = if subgridded[0] {
            area.columns.1.min(explicit_cols.tracks.len())
        } else {
            area.columns.1
        };
        explicit_rows
            .names
            .push((r0, format!("{}-start", area.name)));
        explicit_rows.names.push((r1, format!("{}-end", area.name)));
        explicit_cols
            .names
            .push((c0, format!("{}-start", area.name)));
        explicit_cols.names.push((c1, format!("{}-end", area.name)));
    }
    let placements = items
        .iter()
        .map(|child| {
            [
                if subgridded[0] {
                    clamp_subgrid_placement(child.style.grid_column, &explicit_cols)
                } else {
                    resolve_grid_placement(child.style.grid_column, &explicit_cols)
                },
                if subgridded[1] {
                    clamp_subgrid_placement(child.style.grid_row, &explicit_rows)
                } else {
                    resolve_grid_placement(child.style.grid_row, &explicit_rows)
                },
            ]
        })
        .collect::<Vec<_>>();
    let (placed, counts, shift) = place_grid_items(
        &placements,
        [explicit_cols.tracks.len(), explicit_rows.tracks.len()],
        style.grid_auto_flow_column,
        style.grid_auto_flow_dense,
        subgridded,
    );
    for (child, area) in items.iter_mut().zip(placed) {
        child.area = area;
    }
    let nested = items
        .iter()
        .map(|child| {
            let child_sub_col = is_subgrid_item(child, 0);
            let child_sub_row = is_subgrid_item(child, 1);
            if !child_sub_col && !child_sub_row {
                return None;
            }
            let FlexSource::Element(child_node) = child.source else {
                return None;
            };
            let c_names = if child_sub_col {
                slice_line_names(&explicit_cols.names, shift[0], child.area[0])
            } else {
                Vec::new()
            };
            let r_names = if child_sub_row {
                slice_line_names(&explicit_rows.names, shift[1], child.area[1])
            } else {
                Vec::new()
            };
            Some(Box::new(prepare_subgrid_item(
                child_node,
                child,
                &child_parent,
                [child_sub_col, child_sub_row],
                [child.area[0].1, child.area[1].1],
                gaps,
                (c_names, r_names),
                containing_width,
                containing_height,
                env,
            )))
        })
        .collect();
    PreparedSubgrid {
        node,
        style,
        child_parent,
        font_size,
        text_context,
        margin: item.margin,
        padding: item.padding,
        border: item.border,
        gaps,
        parent_gaps,
        subgridded,
        counts,
        explicit_cols,
        explicit_rows,
        auto_cols,
        auto_rows,
        shift,
        items,
        nested,
        positioned,
        positioned_generated,
        own_col_edges: Vec::new(),
        own_col_collapsed: Vec::new(),
    }
}

fn subgrid_local_edges(
    slice: &SubgridAxisSlice,
    own_mbp: (f32, f32),
    own_gap: f32,
) -> Vec<(f32, f32)> {
    let m = slice.tracks.len();
    let half_diff = (own_gap - slice.parent_gap) * 0.5;
    (0..m)
        .map(|i| {
            let start = if i == 0 {
                slice.tracks[0].0 + own_mbp.0
            } else {
                slice.tracks[i].0 + half_diff
            };
            let end = if i + 1 == m {
                slice.tracks[m - 1].1 - own_mbp.1
            } else {
                slice.tracks[i].1 - half_diff
            };
            (start, end.max(start))
        })
        .collect()
}

fn slice_edges(
    edges: &[(f32, f32)],
    collapsed: &[bool],
    parent_gap: f32,
    (start, span): (usize, usize),
) -> SubgridAxisSlice {
    SubgridAxisSlice {
        tracks: edges[start..start + span].to_vec(),
        collapsed: collapsed[start..start + span].to_vec(),
        parent_gap,
    }
}

fn resolve_subgrid_own_columns(
    sub: &mut PreparedSubgrid<'_>,
    content_x: f32,
    content_width: f32,
    env: &SubgridEnv<'_>,
) {
    let col_tracks = sub
        .explicit_cols
        .all_tracks(sub.counts[0], sub.shift[0], &sub.auto_cols);
    let col_collapsed = collapsed_tracks(
        &sub.explicit_cols,
        sub.counts[0],
        sub.shift[0],
        &sub.items,
        0,
    );
    let mut contributors = Vec::new();
    for (index, item) in sub.items.iter().enumerate() {
        if let Some(child_sub) = sub.nested[index].as_deref()
            && child_sub.subgridded[0]
        {
            let start_mbp = child_sub.margin.left + child_sub.border.left + child_sub.padding.left;
            let end_mbp = child_sub.margin.right + child_sub.border.right + child_sub.padding.right;
            let mut path = vec![index];
            collect_subgrid_contributors(
                child_sub,
                0,
                item.area[0].0,
                (start_mbp, end_mbp),
                &mut path,
                &mut contributors,
            );
        } else {
            contributors.push(TrackContributor::Direct(index, item.area[0]));
        }
    }
    let spans = contributors
        .iter()
        .map(TrackContributor::span)
        .collect::<Vec<_>>();
    let mut caches: Vec<(Option<f32>, Option<f32>)> = vec![(None, None); contributors.len()];
    let sizes = size_grid_tracks(
        GridAxis {
            tracks: &col_tracks,
            collapsed: &col_collapsed,
            available: Some(content_width),
            gap: sub.gaps[0],
            font_size: sub.font_size,
            stretch: sub.style.justify_content == JustifyContent::FlexStart,
        },
        &spans,
        &mut |contrib_index, need| match &contributors[contrib_index] {
            TrackContributor::Direct(index, _) => grid_item_width_contribution(
                &sub.items[*index],
                sub.text_context,
                &sub.child_parent,
                content_width,
                sub.font_size,
                (env.stylesheet, env.style_state),
                need,
                &mut caches[contrib_index],
            ),
            TrackContributor::SubgridEdge(_, size) => [*size, *size, *size],
            TrackContributor::SubgridLeaf { path, extra, .. } => {
                let (owner, leaf) = lookup_subgrid_leaf(&sub.nested, path);
                let raw = grid_item_width_contribution(
                    leaf,
                    owner.text_context,
                    &owner.child_parent,
                    content_width,
                    owner.font_size,
                    (env.stylesheet, env.style_state),
                    need,
                    &mut caches[contrib_index],
                );
                raw.map(|value| (value + *extra).max(0.0))
            }
        },
    );
    let offsets = grid_track_offsets(
        &sizes,
        &col_collapsed,
        sub.gaps[0],
        content_width,
        sub.style.justify_content,
    );
    sub.own_col_edges = offsets
        .iter()
        .zip(&sizes)
        .map(|(&offset, &size)| (content_x + offset, content_x + offset + size))
        .collect();
    sub.own_col_collapsed = col_collapsed;
}

fn prepare_subgrid_for_rows(
    sub: &mut PreparedSubgrid<'_>,
    col_slice: Option<&SubgridAxisSlice>,
    cell_x_width: (f32, f32),
    parent_opacity: f32,
    env: &SubgridEnv<'_>,
) {
    let box_opacity = sub.style.opacity * parent_opacity;
    let col_edges = if let Some(slice) = col_slice {
        let start_mbp = sub.margin.left + sub.border.left + sub.padding.left;
        let end_mbp = sub.margin.right + sub.border.right + sub.padding.right;
        subgrid_local_edges(slice, (start_mbp, end_mbp), sub.gaps[0])
    } else {
        let content_x = cell_x_width.0 + sub.margin.left + sub.border.left + sub.padding.left;
        let content_width = (cell_x_width.1
            - sub.margin.left
            - sub.margin.right
            - sub.border.left
            - sub.border.right
            - sub.padding.left
            - sub.padding.right)
            .max(0.0);
        sub.text_context.content_width = content_width;
        resolve_subgrid_own_columns(sub, content_x, content_width, env);
        sub.own_col_edges.clone()
    };
    let col_collapsed = col_slice
        .map(|slice| slice.collapsed.as_slice())
        .unwrap_or(&sub.own_col_collapsed);
    let col_gap = sub.gaps[0];
    let item_block = env.containing_block;
    for index in 0..sub.items.len() {
        let area_col = sub.items[index].area[0];
        let cell_start_x = col_edges[area_col.0].0;
        let cell_end_x = col_edges[area_col.0 + area_col.1 - 1].1;
        let cell_width = (cell_end_x - cell_start_x).max(0.0);
        if let Some(child_sub) = sub.nested[index].as_deref_mut() {
            let child_col_slice = child_sub.subgridded[0]
                .then(|| slice_edges(&col_edges, col_collapsed, col_gap, area_col));
            if child_sub.subgridded[1] {
                prepare_subgrid_for_rows(
                    child_sub,
                    child_col_slice.as_ref(),
                    (cell_start_x, cell_width),
                    box_opacity,
                    env,
                );
            } else {
                let child_box = finalize_subgrid(
                    child_sub,
                    child_col_slice.as_ref(),
                    None,
                    (cell_start_x, 0.0, cell_width),
                    None,
                    box_opacity,
                    env,
                );
                sub.items[index].layout = Some(Rc::new(child_box));
            }
            continue;
        }
        let item = &mut sub.items[index];
        let justify = auto_margin_alignment(item.style.margin.left, item.style.margin.right)
            .unwrap_or(item.style.justify_self.unwrap_or(sub.style.justify_items));
        let width = match (&item.source, justify) {
            (FlexSource::Element(_) | FlexSource::Generated(..), AlignItems::Stretch) => None,
            _ if item.style.width != Length::Auto => None,
            (FlexSource::Text(_), AlignItems::Stretch) => Some(cell_width),
            _ => {
                let mut cache = (None, None);
                let [_, min_w, max_w] = grid_item_width_contribution(
                    item,
                    sub.text_context,
                    &sub.child_parent,
                    cell_width,
                    sub.font_size,
                    (env.stylesheet, env.style_state),
                    [false, true, true],
                    &mut cache,
                );
                let extras = if matches!(item.source, FlexSource::Text(_)) {
                    0.0
                } else {
                    item.margin.left
                        + item.margin.right
                        + item.padding.left
                        + item.padding.right
                        + item.border.left
                        + item.border.right
                };
                Some((max_w.min(cell_width).max(min_w) - extras).max(0.0))
            }
        };
        item.width = width;
        item.layout = match &item.source {
            FlexSource::Text(pieces) => Some(Rc::new(layout_text_item(
                pieces,
                sub.node.node,
                item.width.unwrap_or(cell_width),
                sub.text_context,
                box_opacity,
            ))),
            _ => layout_element_rc(ElementLayoutInput {
                node: item.source.subject().expect("element source"),
                containing_x: cell_start_x,
                containing_y: 0.0,
                containing_width: cell_width,
                containing_height: None,
                size_override: (item.width, None),
                floats: None,
                list_ordinal: 1,
                parent: sub.child_parent.clone(),
                context: LayoutContext {
                    viewport: env.viewport,
                    containing_block: item_block,
                    mode: LayoutMode::Flow,
                    stylesheet: env.stylesheet,
                    style_state: env.style_state,
                    track_viewport: env.track_viewport,
                },
                pre_style: Some((item.style.clone(), item.style_momentary)),
            }),
        };
    }
}

fn finalize_subgrid(
    sub: &mut PreparedSubgrid<'_>,
    col_slice: Option<&SubgridAxisSlice>,
    row_slice: Option<&SubgridAxisSlice>,
    fallback_cell: (f32, f32, f32),
    explicit_height_override: Option<f32>,
    parent_opacity: f32,
    env: &SubgridEnv<'_>,
) -> LayoutBox {
    let box_opacity = sub.style.opacity * parent_opacity;
    let (border_x, border_width, col_edges, col_collapsed) = if let Some(slice) = col_slice {
        let bx = slice.tracks[0].0 + sub.margin.left;
        let bw = (slice.tracks[slice.tracks.len() - 1].1
            - slice.tracks[0].0
            - sub.margin.left
            - sub.margin.right)
            .max(0.0);
        let start_mbp = sub.margin.left + sub.border.left + sub.padding.left;
        let end_mbp = sub.margin.right + sub.border.right + sub.padding.right;
        let edges = subgrid_local_edges(slice, (start_mbp, end_mbp), sub.gaps[0]);
        (bx, bw, edges, slice.collapsed.clone())
    } else {
        let bx = fallback_cell.0 + sub.margin.left;
        let bw = (fallback_cell.2 - sub.margin.left - sub.margin.right).max(0.0);
        let cx = bx + sub.border.left + sub.padding.left;
        let cw = (bw - sub.border.left - sub.border.right - sub.padding.left - sub.padding.right)
            .max(0.0);
        if sub.own_col_edges.is_empty() {
            sub.text_context.content_width = cw;
            resolve_subgrid_own_columns(sub, cx, cw, env);
        }
        (
            bx,
            bw,
            sub.own_col_edges.clone(),
            sub.own_col_collapsed.clone(),
        )
    };
    let content_width =
        (border_width - sub.border.left - sub.border.right - sub.padding.left - sub.padding.right)
            .max(0.0);

    let item_block = if sub.style.position == Position::Static {
        env.containing_block
    } else {
        ContainingBlock {
            x: border_x,
            y: fallback_cell.1 + sub.margin.top,
            width: border_width,
            height: 0.0,
        }
    };
    let (border_y, border_height, row_edges, row_collapsed) = if let Some(slice) = row_slice {
        let by = slice.tracks[0].0 + sub.margin.top;
        let bh = (slice.tracks[slice.tracks.len() - 1].1
            - slice.tracks[0].0
            - sub.margin.top
            - sub.margin.bottom)
            .max(0.0);
        let start_mbp = sub.margin.top + sub.border.top + sub.padding.top;
        let end_mbp = sub.margin.bottom + sub.border.bottom + sub.padding.bottom;
        let edges = subgrid_local_edges(slice, (start_mbp, end_mbp), sub.gaps[1]);
        (by, bh, edges, slice.collapsed.clone())
    } else {
        // column-only subgrid: lay out children along inherited columns, then size own rows
        let by = fallback_cell.1 + sub.margin.top;
        let cy = by + sub.border.top + sub.padding.top;
        for index in 0..sub.items.len() {
            let area_col = sub.items[index].area[0];
            let cell_start_x = col_edges[area_col.0].0;
            let cell_end_x = col_edges[area_col.0 + area_col.1 - 1].1;
            let cell_width = (cell_end_x - cell_start_x).max(0.0);
            if let Some(child_sub) = sub.nested[index].as_deref_mut() {
                let child_col_slice = child_sub.subgridded[0]
                    .then(|| slice_edges(&col_edges, &col_collapsed, sub.gaps[0], area_col));
                if child_sub.subgridded[1] {
                    prepare_subgrid_for_rows(
                        child_sub,
                        child_col_slice.as_ref(),
                        (cell_start_x, cell_width),
                        box_opacity,
                        env,
                    );
                } else {
                    let child_box = finalize_subgrid(
                        child_sub,
                        child_col_slice.as_ref(),
                        None,
                        (cell_start_x, cy, cell_width),
                        None,
                        box_opacity,
                        env,
                    );
                    sub.items[index].layout = Some(Rc::new(child_box));
                }
                continue;
            }
            let item = &mut sub.items[index];
            let justify = auto_margin_alignment(item.style.margin.left, item.style.margin.right)
                .unwrap_or(item.style.justify_self.unwrap_or(sub.style.justify_items));
            let width = match (&item.source, justify) {
                (FlexSource::Element(_) | FlexSource::Generated(..), AlignItems::Stretch) => None,
                _ if item.style.width != Length::Auto => None,
                (FlexSource::Text(_), AlignItems::Stretch) => Some(cell_width),
                _ => {
                    let mut cache = (None, None);
                    let [_, min_w, max_w] = grid_item_width_contribution(
                        item,
                        sub.text_context,
                        &sub.child_parent,
                        cell_width,
                        sub.font_size,
                        (env.stylesheet, env.style_state),
                        [false, true, true],
                        &mut cache,
                    );
                    let extras = if matches!(item.source, FlexSource::Text(_)) {
                        0.0
                    } else {
                        item.margin.left
                            + item.margin.right
                            + item.padding.left
                            + item.padding.right
                            + item.border.left
                            + item.border.right
                    };
                    Some((max_w.min(cell_width).max(min_w) - extras).max(0.0))
                }
            };
            item.width = width;
            item.layout = match &item.source {
                FlexSource::Text(pieces) => Some(Rc::new(layout_text_item(
                    pieces,
                    sub.node.node,
                    item.width.unwrap_or(cell_width),
                    sub.text_context,
                    box_opacity,
                ))),
                _ => layout_element_rc(ElementLayoutInput {
                    node: item.source.subject().expect("element source"),
                    containing_x: cell_start_x,
                    containing_y: cy,
                    containing_width: cell_width,
                    containing_height: None,
                    size_override: (item.width, None),
                    floats: None,
                    list_ordinal: 1,
                    parent: sub.child_parent.clone(),
                    context: LayoutContext {
                        viewport: env.viewport,
                        containing_block: item_block,
                        mode: LayoutMode::Flow,
                        stylesheet: env.stylesheet,
                        style_state: env.style_state,
                        track_viewport: env.track_viewport,
                    },
                    pre_style: Some((item.style.clone(), item.style_momentary)),
                }),
            };
        }
        let row_tracks = sub
            .explicit_rows
            .all_tracks(sub.counts[1], sub.shift[1], &sub.auto_rows);
        let row_collapsed = collapsed_tracks(
            &sub.explicit_rows,
            sub.counts[1],
            sub.shift[1],
            &sub.items,
            1,
        );
        let mut contributors = Vec::new();
        for (index, item) in sub.items.iter().enumerate() {
            if let Some(child_sub) = sub.nested[index].as_deref()
                && child_sub.subgridded[1]
            {
                let start_mbp = child_sub.margin.top + child_sub.border.top + child_sub.padding.top;
                let end_mbp =
                    child_sub.margin.bottom + child_sub.border.bottom + child_sub.padding.bottom;
                let mut path = vec![index];
                collect_subgrid_contributors(
                    child_sub,
                    1,
                    item.area[1].0,
                    (start_mbp, end_mbp),
                    &mut path,
                    &mut contributors,
                );
            } else {
                contributors.push(TrackContributor::Direct(index, item.area[1]));
            }
        }
        let spans = contributors
            .iter()
            .map(TrackContributor::span)
            .collect::<Vec<_>>();
        let vertical_inner =
            sub.padding.top + sub.padding.bottom + sub.border.top + sub.border.bottom;
        let own_height = explicit_height_override.or_else(|| {
            resolve_height(sub.style.height, None, sub.font_size).map(|height| {
                match sub.style.box_sizing {
                    crate::css::BoxSizing::BorderBox => (height - vertical_inner).max(0.0),
                    crate::css::BoxSizing::ContentBox => height.max(0.0),
                }
            })
        });
        let row_sizes = size_grid_tracks(
            GridAxis {
                tracks: &row_tracks,
                collapsed: &row_collapsed,
                available: own_height,
                gap: sub.gaps[1],
                font_size: sub.font_size,
                stretch: sub.style.align_content == AlignContent::Stretch,
            },
            &spans,
            &mut |contrib_index, _| match &contributors[contrib_index] {
                TrackContributor::Direct(index, _) => {
                    grid_item_row_contribution(&sub.items[*index], sub.font_size)
                }
                TrackContributor::SubgridEdge(_, size) => [*size, *size, *size],
                TrackContributor::SubgridLeaf { path, extra, .. } => {
                    let (owner, leaf) = lookup_subgrid_leaf(&sub.nested, path);
                    grid_item_row_contribution(leaf, owner.font_size)
                        .map(|value| (value + *extra).max(0.0))
                }
            },
        );
        let rows_total = grid_tracks_total(&row_sizes, &row_collapsed, sub.gaps[1]);
        let content_height = own_height.unwrap_or(rows_total);
        let row_offsets = grid_track_offsets(
            &row_sizes,
            &row_collapsed,
            sub.gaps[1],
            content_height,
            justify_for_content(sub.style.align_content),
        );
        let edges = row_offsets
            .iter()
            .zip(&row_sizes)
            .map(|(&offset, &size)| (cy + offset, cy + offset + size))
            .collect();
        (by, content_height + vertical_inner, edges, row_collapsed)
    };

    let mut row_baselines = vec![0.0_f32; row_edges.len()];
    for item in &sub.items {
        let item_align = auto_margin_alignment(item.style.margin.top, item.style.margin.bottom)
            .unwrap_or(item.style.align_self.unwrap_or(sub.style.align_items));
        if let Some(child) = &item.layout
            && item_align == AlignItems::Baseline
        {
            let row = &mut row_baselines[item.area[1].0];
            *row = row.max(item.margin.top + baseline_offset(child));
        }
    }

    let mut children = Vec::with_capacity(sub.items.len());
    for index in 0..sub.items.len() {
        let area_col = sub.items[index].area[0];
        let area_row = sub.items[index].area[1];
        let cell_x = col_edges[area_col.0].0;
        let cell_width = (col_edges[area_col.0 + area_col.1 - 1].1 - cell_x).max(0.0);
        let cell_y = row_edges[area_row.0].0;
        let cell_height = (row_edges[area_row.0 + area_row.1 - 1].1 - cell_y).max(0.0);
        if let Some(child_sub) = sub.nested[index].as_deref_mut() {
            let child_col_slice = child_sub.subgridded[0]
                .then(|| slice_edges(&col_edges, &col_collapsed, sub.gaps[0], area_col));
            let child_row_slice = child_sub.subgridded[1]
                .then(|| slice_edges(&row_edges, &row_collapsed, sub.gaps[1], area_row));
            if child_sub.subgridded[1] {
                let child_box = finalize_subgrid(
                    child_sub,
                    child_col_slice.as_ref(),
                    child_row_slice.as_ref(),
                    (cell_x, cell_y, cell_width),
                    None,
                    box_opacity,
                    env,
                );
                children.push(Rc::new(child_box));
                continue;
            }
            let Some(mut child) = sub.items[index].layout.take() else {
                continue;
            };
            let item = &sub.items[index];
            let item_align = auto_margin_alignment(item.style.margin.top, item.style.margin.bottom)
                .unwrap_or(item.style.align_self.unwrap_or(sub.style.align_items));
            if item_align == AlignItems::Stretch && item.style.height == Length::Auto {
                let inner =
                    item.padding.top + item.padding.bottom + item.border.top + item.border.bottom;
                let target = (cell_height - item.margin.top - item.margin.bottom - inner).max(0.0);
                if (child.rect.height - inner - target).abs() > 0.01 {
                    child = Rc::new(finalize_subgrid(
                        child_sub,
                        child_col_slice.as_ref(),
                        None,
                        (cell_x, cell_y, cell_width),
                        Some(target),
                        box_opacity,
                        env,
                    ));
                }
            }
            let free_y = cell_height - child.rect.height - item.margin.top - item.margin.bottom;
            let desired_x = cell_x + item.margin.left;
            let desired_y = if item_align == AlignItems::Baseline {
                cell_y + row_baselines[area_row.0] - baseline_offset(&child)
            } else {
                cell_y + item.margin.top + align_offset(item_align, free_y, 0.0)
            };
            let offset = (desired_x - child.rect.x, desired_y - child.rect.y);
            if offset != (0.0, 0.0) {
                translate_layout_box(Rc::make_mut(&mut child), offset.0, offset.1);
            }
            children.push(child);
            continue;
        }
        let item = &mut sub.items[index];
        let Some(mut child) = item.layout.take() else {
            continue;
        };
        let item_justify = auto_margin_alignment(item.style.margin.left, item.style.margin.right)
            .unwrap_or(item.style.justify_self.unwrap_or(sub.style.justify_items));
        let item_align = auto_margin_alignment(item.style.margin.top, item.style.margin.bottom)
            .unwrap_or(item.style.align_self.unwrap_or(sub.style.align_items));
        let re_lay_out = |item: &GridItem<'_>, height: Option<f32>| -> Option<Rc<LayoutBox>> {
            match &item.source {
                FlexSource::Text(pieces) => {
                    let mut layout = layout_text_item(
                        pieces,
                        sub.node.node,
                        item.width.unwrap_or(cell_width),
                        sub.text_context,
                        box_opacity,
                    );
                    if let Some(height) = height {
                        layout.rect.height = height;
                    }
                    Some(Rc::new(layout))
                }
                _ => layout_element_rc(ElementLayoutInput {
                    node: item.source.subject().expect("element source"),
                    containing_x: cell_x,
                    containing_y: cell_y,
                    containing_width: cell_width,
                    containing_height: Some(cell_height),
                    size_override: (item.width, height),
                    floats: None,
                    list_ordinal: 1,
                    parent: sub.child_parent.clone(),
                    context: LayoutContext {
                        viewport: env.viewport,
                        containing_block: item_block,
                        mode: LayoutMode::Flow,
                        stylesheet: env.stylesheet,
                        style_state: env.style_state,
                        track_viewport: env.track_viewport,
                    },
                    pre_style: Some((item.style.clone(), item.style_momentary)),
                }),
            }
        };
        if item_align == AlignItems::Stretch && item.style.height == Length::Auto {
            let inner =
                item.padding.top + item.padding.bottom + item.border.top + item.border.bottom;
            let target = (cell_height - item.margin.top - item.margin.bottom - inner).max(0.0);
            if (child.rect.height - inner - target).abs() > 0.01 {
                child = re_lay_out(item, Some(target)).unwrap_or(child);
            }
        } else if [
            item.style.height,
            item.style.min_height,
            item.style.max_height,
        ]
        .iter()
        .any(|length| length.has_percent())
        {
            child = re_lay_out(item, None).unwrap_or(child);
        }
        let free_x = cell_width - child.rect.width - item.margin.left - item.margin.right;
        let free_y = cell_height - child.rect.height - item.margin.top - item.margin.bottom;
        let desired_x = cell_x + item.margin.left + align_offset(item_justify, free_x, 0.0);
        let desired_y = if item_align == AlignItems::Baseline {
            cell_y + row_baselines[area_row.0] - baseline_offset(&child)
        } else {
            cell_y + item.margin.top + align_offset(item_align, free_y, 0.0)
        };
        let offset = (desired_x - child.rect.x, desired_y - child.rect.y);
        if offset != (0.0, 0.0) {
            translate_layout_box(Rc::make_mut(&mut child), offset.0, offset.1);
        }
        children.push(child);
    }

    let rect = Rect {
        x: border_x,
        y: border_y,
        width: border_width,
        height: border_height,
    };
    let flags = child_flags(&children);
    let has_child_shift = flags.has_child_shift;
    let has_sticky = sub.style.position == Position::Sticky || flags.has_sticky;
    let has_stacking_descendant = flags.has_stacking_descendant;
    let filters = crate::filter::Filters::of(&sub.style, sub.font_size);
    let has_backdrop_filter = !filters.backdrop.is_empty() || flags.has_backdrop_filter;
    let has_blend_descendant = flags.has_blend_descendant;
    let has_blend_subtree =
        sub.style.mix_blend_mode != crate::css::BlendMode::Normal || flags.has_blend_subtree;
    let has_auto_visibility =
        sub.style.content_visibility == ContentVisibility::Auto || flags.has_auto_visibility;
    let has_anchor_data = sub.style.anchor.is_some() || flags.has_anchor_data;
    let (overflow, overflow_axes) = effective_overflow(&sub.style);
    let mut layout = LayoutBox {
        node: sub.node.node,
        tag: sub.node.name().to_string(),
        rect,
        background: sub.style.background,
        backgrounds: sub.style.layers(),
        masks: sub.style.mask_layers(),
        background_clip_text: sub.style.background_clip_text,
        object_fit: sub.style.object_fit,
        object_position: sub.style.object_position.map(Box::new),
        top_layer: false,
        transform: None,
        backface_hidden: sub.style.backface_hidden,
        preserve_3d: preserves_3d(&sub.style, box_opacity),
        clip_path: None,
        radii: resolve_corner_radii(
            sub.style.border_radius,
            rect.width,
            rect.height,
            sub.font_size,
        ),
        opacity: box_opacity,
        mix_blend_mode: sub.style.mix_blend_mode,
        shadows: resolve_shadows(sub.style.shadows, content_width, sub.font_size),
        filters,
        border: BoxBorder::of(&sub.style),
        outline: box_outline(&sub.style),
        text: Vec::new(),
        control_value: None,
        control_selection: None,
        control_focused: false,
        control_text_origin: None,
        children,
        position: sub.style.position,
        visual_offset: (0.0, 0.0),
        z_index: positioned_z_index(&sub.style),
        creates_stacking_context: creates_stacking_context(&sub.style) || box_opacity < 1.0,
        sticky_inset: (sub.style.position == Position::Sticky).then(|| Box::new(sub.style.inset)),
        font_size: sub.font_size,
        overflow,
        overflow_axes,
        visible: sub.style.visibility == Visibility::Visible,
        pointer_events: sub.style.pointer_events,
        selectable: sub.style.selectable,
        cursor: sub.style.cursor,
        floated: false,
        inline: false,
        control: None,
        selection: None,
        selection_color: None,
        scroll_content: Size::default(),
        scroll_offset: (0.0, 0.0),
        svg: None,
        stable_gutter: sub.style.scrollbar_gutter,
        flow_meta: BoxFlowMeta::None,
        scrollbar: scrollbar_for(
            env.stylesheet,
            (sub.node.document, sub.node.node),
            &sub.style,
            sub.font_size,
            env.style_state,
        ),
        margin: sub.margin,
        child_shift: (0.0, 0.0),
        has_child_shift,
        has_sticky,
        has_stacking_descendant,
        has_backdrop_filter,
        has_blend_descendant,
        has_blend_subtree,
        has_auto_visibility,
        has_anchor_data,
    };
    apply_relative_offset(&mut layout, &sub.style, env.containing_block, sub.font_size);
    apply_transform(&mut layout, &sub.style, sub.font_size);
    let positioned_block = padding_block(&layout);
    let mut positioned = std::mem::take(&mut sub.positioned);
    let positioned_generated = std::mem::take(&mut sub.positioned_generated);
    for (pseudo, content) in &positioned_generated {
        positioned.push(Subject {
            document: sub.node.document,
            node: sub.node.node,
            generated: Some((*pseudo, content.as_str())),
        });
    }
    append_positioned_to(
        &mut layout,
        positioned,
        PositionedLayoutContext {
            containing_block: if sub.style.position == Position::Static
                && sub.style.content_visibility == ContentVisibility::Visible
                && !sub.style.transform_style_3d
                && sub.style.perspective.is_none()
            {
                env.containing_block
            } else {
                positioned_block
            },
            viewport: viewport_block(env.viewport),
            viewport_size: env.viewport,
            parent: sub.child_parent.clone(),
            stylesheet: env.stylesheet,
            style_state: env.style_state,
            track_viewport: env.track_viewport,
        },
    );
    apply_perspective(&mut layout, &sub.style, sub.font_size);
    finalize_scroll(&mut layout, sub.padding, env.style_state);
    layout
}

// a row of a table: its element, or none for cells placed straight into a group or table
struct TableRow<'a> {
    node: Option<(Subject<'a>, Rc<Style>)>,
    group: usize,
    cells: Vec<(Subject<'a>, Rc<Style>)>,
    momentary: bool,
}

struct TableCellSlot<'a> {
    node: Subject<'a>,
    style: Rc<Style>,
    row: usize,
    column: usize,
    rows: usize,
    columns: usize,
    layout: Option<Rc<LayoutBox>>,
}

fn table_span(cell: Subject<'_>, attribute: &str, limit: usize) -> usize {
    cell.element()
        .and_then(|element| element.attr(attribute))
        .and_then(|value| value.trim().parse::<usize>().ok())
        .map_or(1, |span| {
            if span == 0 {
                limit
            } else {
                span.clamp(1, limit)
            }
        })
}

fn table_col_span(node: Subject<'_>) -> usize {
    node.element()
        .and_then(|element| element.attr("span"))
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|&span| span >= 1)
        .map_or(1, |span| span.min(1000))
}

struct TableColumnSlot {
    col_style: Option<Rc<Style>>,
    group_style: Option<Rc<Style>>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct CollapsedEdge {
    width: f32,
    style: BorderStyle,
    color: Color,
    // css 2.1 17.6.2.1 element priority: cell(6) > row(5) > rowgroup(4) > col(3) > colgroup(2) > table(1)
    element_rank: u8,
}

impl CollapsedEdge {
    const NONE: Self = Self {
        width: 0.0,
        style: BorderStyle::None,
        color: Color::transparent(),
        element_rank: 0,
    };

    const HIDDEN: Self = Self {
        width: 0.0,
        style: BorderStyle::Hidden,
        color: Color::transparent(),
        element_rank: 7,
    };

    fn from_side(side: crate::border::BorderSide, fallback_color: Color, element_rank: u8) -> Self {
        if side.style == BorderStyle::Hidden {
            return Self::HIDDEN;
        }
        let width = side.used_width();
        if width <= 0.0 || side.style == BorderStyle::None {
            return Self::NONE;
        }
        Self {
            width,
            style: side.style,
            color: side.color.unwrap_or(fallback_color),
            element_rank,
        }
    }

    fn style_rank(style: BorderStyle) -> u8 {
        match style {
            BorderStyle::Double => 8,
            BorderStyle::Solid => 7,
            BorderStyle::Dashed => 6,
            BorderStyle::Dotted => 5,
            BorderStyle::Ridge => 4,
            BorderStyle::Outset => 3,
            BorderStyle::Groove => 2,
            BorderStyle::Inset => 1,
            BorderStyle::None | BorderStyle::Hidden => 0,
        }
    }

    // css 2.1 17.6.2.1 conflict resolution; ties go to self (top or inline-start)
    fn resolve(self, other: Self) -> Self {
        if self.style == BorderStyle::Hidden || other.style == BorderStyle::Hidden {
            return Self::HIDDEN;
        }
        if other.style == BorderStyle::None {
            return self;
        }
        if self.style == BorderStyle::None {
            return other;
        }
        if other.width > self.width {
            return other;
        }
        if self.width > other.width {
            return self;
        }
        let self_style = Self::style_rank(self.style);
        let other_style = Self::style_rank(other.style);
        if other_style > self_style {
            return other;
        }
        if self_style > other_style {
            return self;
        }
        if other.element_rank > self.element_rank {
            return other;
        }
        self
    }

    fn paint_style(self) -> BorderStyle {
        match self.style {
            BorderStyle::Inset => BorderStyle::Groove,
            BorderStyle::Outset => BorderStyle::Ridge,
            BorderStyle::Hidden => BorderStyle::None,
            other => other,
        }
    }

    fn visible_width(self) -> f32 {
        if matches!(self.style, BorderStyle::None | BorderStyle::Hidden) {
            0.0
        } else {
            self.width
        }
    }
}

struct CollapsedBorderGrid {
    rows: usize,
    columns: usize,
    h_edges: Vec<CollapsedEdge>,
    v_edges: Vec<CollapsedEdge>,
    h_widths: Vec<f32>,
    v_widths: Vec<f32>,
}

type TableGroupEntry<'a> = (Option<(Subject<'a>, Rc<Style>)>, u8);

#[allow(clippy::too_many_arguments)]
fn resolve_collapsed_borders(
    table_style: &Style,
    groups: &[TableGroupEntry<'_>],
    rows: &[TableRow<'_>],
    table_columns: &[TableColumnSlot],
    col_groups: &[(Rc<Style>, std::ops::Range<usize>)],
    cells: &[TableCellSlot<'_>],
    row_count: usize,
    column_count: usize,
) -> CollapsedBorderGrid {
    let mut h_edges = vec![CollapsedEdge::NONE; (row_count + 1) * column_count];
    let mut v_edges = vec![CollapsedEdge::NONE; row_count * (column_count + 1)];
    let mut interior_h = vec![false; (row_count + 1) * column_count];
    let mut interior_v = vec![false; row_count * (column_count + 1)];
    let rtl = table_style.rtl;

    let apply_h = |h: &mut [CollapsedEdge], r: usize, c: usize, edge: CollapsedEdge| {
        if r <= row_count && c < column_count {
            let slot = &mut h[r * column_count + c];
            *slot = slot.resolve(edge);
        }
    };
    let apply_v = |v: &mut [CollapsedEdge], r: usize, c: usize, edge: CollapsedEdge| {
        if r < row_count && c <= column_count {
            let slot = &mut v[r * (column_count + 1) + c];
            *slot = slot.resolve(edge);
        }
    };

    // feed cells in tie-break order: top-to-bottom for horizontal, inline-start first for vertical
    for cell in cells {
        let r_end = (cell.row + cell.rows).min(row_count);
        let c_end = (cell.column + cell.columns).min(column_count);
        for r in cell.row + 1..r_end {
            for c in cell.column..c_end {
                interior_h[r * column_count + c] = true;
            }
        }
        for r in cell.row..r_end {
            for c in cell.column + 1..c_end {
                interior_v[r * (column_count + 1) + c] = true;
            }
        }
    }
    // horizontal cell edges: bottom of above cell before top of below cell so above wins ties
    for cell in cells {
        let bottom = CollapsedEdge::from_side(cell.style.border[2], cell.style.color, 6);
        let r_end = (cell.row + cell.rows).min(row_count);
        let c_end = (cell.column + cell.columns).min(column_count);
        for c in cell.column..c_end {
            apply_h(&mut h_edges, r_end, c, bottom);
        }
    }
    for cell in cells {
        let top = CollapsedEdge::from_side(cell.style.border[0], cell.style.color, 6);
        let c_end = (cell.column + cell.columns).min(column_count);
        for c in cell.column..c_end {
            apply_h(&mut h_edges, cell.row, c, top);
        }
    }
    // vertical cell edges: inline-start neighbor before inline-end neighbor
    if !rtl {
        for cell in cells {
            let right = CollapsedEdge::from_side(cell.style.border[1], cell.style.color, 6);
            let r_end = (cell.row + cell.rows).min(row_count);
            let c_end = (cell.column + cell.columns).min(column_count);
            for r in cell.row..r_end {
                apply_v(&mut v_edges, r, c_end, right);
            }
        }
        for cell in cells {
            let left = CollapsedEdge::from_side(cell.style.border[3], cell.style.color, 6);
            let r_end = (cell.row + cell.rows).min(row_count);
            for r in cell.row..r_end {
                apply_v(&mut v_edges, r, cell.column, left);
            }
        }
    } else {
        for cell in cells {
            let left = CollapsedEdge::from_side(cell.style.border[3], cell.style.color, 6);
            let r_end = (cell.row + cell.rows).min(row_count);
            for r in cell.row..r_end {
                apply_v(&mut v_edges, r, cell.column, left);
            }
        }
        for cell in cells {
            let right = CollapsedEdge::from_side(cell.style.border[1], cell.style.color, 6);
            let r_end = (cell.row + cell.rows).min(row_count);
            let c_end = (cell.column + cell.columns).min(column_count);
            for r in cell.row..r_end {
                apply_v(&mut v_edges, r, c_end, right);
            }
        }
    }

    // row borders (rank 5): bottom of row above before top of row below
    for (r, row) in rows.iter().enumerate() {
        let Some((_, ref row_style)) = row.node else {
            continue;
        };
        let bottom = CollapsedEdge::from_side(row_style.border[2], row_style.color, 5);
        for c in 0..column_count {
            apply_h(&mut h_edges, r + 1, c, bottom);
        }
        let left = CollapsedEdge::from_side(row_style.border[3], row_style.color, 5);
        let right = CollapsedEdge::from_side(row_style.border[1], row_style.color, 5);
        apply_v(&mut v_edges, r, 0, left);
        apply_v(&mut v_edges, r, column_count, right);
    }
    for (r, row) in rows.iter().enumerate() {
        let Some((_, ref row_style)) = row.node else {
            continue;
        };
        let top = CollapsedEdge::from_side(row_style.border[0], row_style.color, 5);
        for c in 0..column_count {
            apply_h(&mut h_edges, r, c, top);
        }
    }

    // row group borders (rank 4) over contiguous visual spans
    let mut group_spans = Vec::new();
    let mut r = 0;
    while r < row_count {
        let g = rows[r].group;
        let start = r;
        while r < row_count && rows[r].group == g {
            r += 1;
        }
        if let Some((_, ref group_style)) = groups[g].0 {
            group_spans.push((group_style.as_ref(), start..r));
        }
    }
    for (group_style, span) in &group_spans {
        let bottom = CollapsedEdge::from_side(group_style.border[2], group_style.color, 4);
        for c in 0..column_count {
            apply_h(&mut h_edges, span.end, c, bottom);
        }
        let left = CollapsedEdge::from_side(group_style.border[3], group_style.color, 4);
        let right = CollapsedEdge::from_side(group_style.border[1], group_style.color, 4);
        for row_idx in span.clone() {
            apply_v(&mut v_edges, row_idx, 0, left);
            apply_v(&mut v_edges, row_idx, column_count, right);
        }
    }
    for (group_style, span) in &group_spans {
        let top = CollapsedEdge::from_side(group_style.border[0], group_style.color, 4);
        for c in 0..column_count {
            apply_h(&mut h_edges, span.start, c, top);
        }
    }

    // column borders (rank 3)
    let col_limit = table_columns.len().min(column_count);
    for (c, slot) in table_columns[..col_limit].iter().enumerate() {
        let Some(ref col_style) = slot.col_style else {
            continue;
        };
        let top = CollapsedEdge::from_side(col_style.border[0], col_style.color, 3);
        let bottom = CollapsedEdge::from_side(col_style.border[2], col_style.color, 3);
        apply_h(&mut h_edges, 0, c, top);
        apply_h(&mut h_edges, row_count, c, bottom);
    }
    if !rtl {
        for (c, slot) in table_columns[..col_limit].iter().enumerate() {
            let Some(ref col_style) = slot.col_style else {
                continue;
            };
            let right = CollapsedEdge::from_side(col_style.border[1], col_style.color, 3);
            for row_idx in 0..row_count {
                apply_v(&mut v_edges, row_idx, c + 1, right);
            }
        }
        for (c, slot) in table_columns[..col_limit].iter().enumerate() {
            let Some(ref col_style) = slot.col_style else {
                continue;
            };
            let left = CollapsedEdge::from_side(col_style.border[3], col_style.color, 3);
            for row_idx in 0..row_count {
                apply_v(&mut v_edges, row_idx, c, left);
            }
        }
    } else {
        for (c, slot) in table_columns[..col_limit].iter().enumerate() {
            let Some(ref col_style) = slot.col_style else {
                continue;
            };
            let left = CollapsedEdge::from_side(col_style.border[3], col_style.color, 3);
            for row_idx in 0..row_count {
                apply_v(&mut v_edges, row_idx, c, left);
            }
        }
        for (c, slot) in table_columns[..col_limit].iter().enumerate() {
            let Some(ref col_style) = slot.col_style else {
                continue;
            };
            let right = CollapsedEdge::from_side(col_style.border[1], col_style.color, 3);
            for row_idx in 0..row_count {
                apply_v(&mut v_edges, row_idx, c + 1, right);
            }
        }
    }

    // column group borders (rank 2)
    for (cg_style, span) in col_groups {
        let start = span.start.min(column_count);
        let end = span.end.min(column_count);
        if start >= end {
            continue;
        }
        let top = CollapsedEdge::from_side(cg_style.border[0], cg_style.color, 2);
        let bottom = CollapsedEdge::from_side(cg_style.border[2], cg_style.color, 2);
        for c in start..end {
            apply_h(&mut h_edges, 0, c, top);
            apply_h(&mut h_edges, row_count, c, bottom);
        }
    }
    if !rtl {
        for (cg_style, span) in col_groups {
            let start = span.start.min(column_count);
            let end = span.end.min(column_count);
            if start >= end {
                continue;
            }
            let right = CollapsedEdge::from_side(cg_style.border[1], cg_style.color, 2);
            for row_idx in 0..row_count {
                apply_v(&mut v_edges, row_idx, end, right);
            }
        }
        for (cg_style, span) in col_groups {
            let start = span.start.min(column_count);
            let end = span.end.min(column_count);
            if start >= end {
                continue;
            }
            let left = CollapsedEdge::from_side(cg_style.border[3], cg_style.color, 2);
            for row_idx in 0..row_count {
                apply_v(&mut v_edges, row_idx, start, left);
            }
        }
    } else {
        for (cg_style, span) in col_groups {
            let start = span.start.min(column_count);
            let end = span.end.min(column_count);
            if start >= end {
                continue;
            }
            let left = CollapsedEdge::from_side(cg_style.border[3], cg_style.color, 2);
            for row_idx in 0..row_count {
                apply_v(&mut v_edges, row_idx, start, left);
            }
        }
        for (cg_style, span) in col_groups {
            let start = span.start.min(column_count);
            let end = span.end.min(column_count);
            if start >= end {
                continue;
            }
            let right = CollapsedEdge::from_side(cg_style.border[1], cg_style.color, 2);
            for row_idx in 0..row_count {
                apply_v(&mut v_edges, row_idx, end, right);
            }
        }
    }

    // table outer borders (rank 1)
    let t_top = CollapsedEdge::from_side(table_style.border[0], table_style.color, 1);
    let t_right = CollapsedEdge::from_side(table_style.border[1], table_style.color, 1);
    let t_bottom = CollapsedEdge::from_side(table_style.border[2], table_style.color, 1);
    let t_left = CollapsedEdge::from_side(table_style.border[3], table_style.color, 1);
    for c in 0..column_count {
        apply_h(&mut h_edges, 0, c, t_top);
        apply_h(&mut h_edges, row_count, c, t_bottom);
    }
    for row_idx in 0..row_count {
        apply_v(&mut v_edges, row_idx, 0, t_left);
        apply_v(&mut v_edges, row_idx, column_count, t_right);
    }

    // clear interior edges crossed by spanning cells
    for (edge, &inside) in h_edges.iter_mut().zip(&interior_h) {
        if inside {
            *edge = CollapsedEdge::NONE;
        }
    }
    for (edge, &inside) in v_edges.iter_mut().zip(&interior_v) {
        if inside {
            *edge = CollapsedEdge::NONE;
        }
    }

    let mut h_widths = vec![0.0_f32; row_count + 1];
    for (r, slot) in h_widths.iter_mut().enumerate() {
        let mut max_w = 0.0_f32;
        for c in 0..column_count {
            max_w = max_w.max(h_edges[r * column_count + c].visible_width());
        }
        *slot = max_w;
    }
    let mut v_widths = vec![0.0_f32; column_count + 1];
    for (c, slot) in v_widths.iter_mut().enumerate() {
        let mut max_w = 0.0_f32;
        for row_idx in 0..row_count {
            max_w = max_w.max(v_edges[row_idx * (column_count + 1) + c].visible_width());
        }
        *slot = max_w;
    }

    CollapsedBorderGrid {
        rows: row_count,
        columns: column_count,
        h_edges,
        v_edges,
        h_widths,
        v_widths,
    }
}

fn collapsed_border_strips(
    node: NodeId,
    grid: &CollapsedBorderGrid,
    table_x: f32,
    vx: &[f32],
    hy: &[f32],
    box_style: (f32, Cursor),
    opacity: f32,
) -> Vec<Rc<LayoutBox>> {
    let (font_size, cursor) = box_style;
    struct Strip {
        rect: Rect,
        horizontal: bool,
        edge: CollapsedEdge,
    }
    let mut strips = Vec::new();
    for (r, &row_y) in hy.iter().enumerate().take(grid.rows + 1) {
        let mut c = 0;
        while c < grid.columns {
            let edge = grid.h_edges[r * grid.columns + c];
            let w = edge.visible_width();
            if w <= 0.0 {
                c += 1;
                continue;
            }
            let start = c;
            c += 1;
            while c < grid.columns {
                let next = grid.h_edges[r * grid.columns + c];
                if next.visible_width() == w
                    && next.paint_style() == edge.paint_style()
                    && next.color == edge.color
                    && next.element_rank == edge.element_rank
                {
                    c += 1;
                } else {
                    break;
                }
            }
            let x = table_x + vx[start];
            let right = table_x + vx[c] + grid.v_widths[c];
            let y = row_y + (grid.h_widths[r] - w) * 0.5;
            strips.push(Strip {
                rect: Rect {
                    x,
                    y,
                    width: (right - x).max(0.0),
                    height: w,
                },
                horizontal: true,
                edge,
            });
        }
    }
    for (c, &col_x) in vx.iter().enumerate().take(grid.columns + 1) {
        let mut r = 0;
        while r < grid.rows {
            let edge = grid.v_edges[r * (grid.columns + 1) + c];
            let w = edge.visible_width();
            if w <= 0.0 {
                r += 1;
                continue;
            }
            let start = r;
            r += 1;
            while r < grid.rows {
                let next = grid.v_edges[r * (grid.columns + 1) + c];
                if next.visible_width() == w
                    && next.paint_style() == edge.paint_style()
                    && next.color == edge.color
                    && next.element_rank == edge.element_rank
                {
                    r += 1;
                } else {
                    break;
                }
            }
            let x = table_x + col_x + (grid.v_widths[c] - w) * 0.5;
            let y = hy[start];
            let bottom = hy[r] + grid.h_widths[r];
            strips.push(Strip {
                rect: Rect {
                    x,
                    y,
                    width: w,
                    height: (bottom - y).max(0.0),
                },
                horizontal: false,
                edge,
            });
        }
    }
    // draw lower-priority borders first so higher-priority borders paint on top at junctions
    strips.sort_by_key(|strip| {
        (
            strip.edge.width.to_bits(),
            CollapsedEdge::style_rank(strip.edge.style),
            strip.edge.element_rank,
        )
    });
    strips
        .into_iter()
        .map(|strip| {
            let mut bx = anonymous_box(node, strip.rect, Vec::new(), (font_size, cursor), opacity);
            bx.tag = "::border".to_string();
            bx.pointer_events = false;
            bx.selectable = false;
            let w = strip.edge.visible_width();
            let paint_style = strip.edge.paint_style();
            let color = strip.edge.color;
            bx.border = if strip.horizontal {
                BoxBorder {
                    widths: ResolvedEdges {
                        top: w,
                        right: 0.0,
                        bottom: 0.0,
                        left: 0.0,
                    },
                    styles: [
                        paint_style,
                        BorderStyle::None,
                        BorderStyle::None,
                        BorderStyle::None,
                    ],
                    colors: [
                        color,
                        Color::transparent(),
                        Color::transparent(),
                        Color::transparent(),
                    ],
                }
            } else {
                BoxBorder {
                    widths: ResolvedEdges {
                        top: 0.0,
                        right: 0.0,
                        bottom: 0.0,
                        left: w,
                    },
                    styles: [
                        BorderStyle::None,
                        BorderStyle::None,
                        BorderStyle::None,
                        paint_style,
                    ],
                    colors: [
                        Color::transparent(),
                        Color::transparent(),
                        Color::transparent(),
                        color,
                    ],
                }
            };
            Rc::new(bx)
        })
        .collect()
}

// a table, laid out by the automatic table layout algorithm (or the fixed one) of CSS 2.1
// with separated borders, or collapsed borders with per-edge conflict resolution
fn layout_table_element(input: GridLayoutInput<'_>) -> LayoutBox {
    let GridLayoutInput {
        content_height,
        height_bounds: _,
        explicit_width: _,
        width_bounds: _,
        parent_opacity,
        parent_text,
        node,
        style,
        stylesheet,
        style_state,
        margin,
        padding,
        border,
        rect,
        content_x,
        content_y,
        content_width,
        font_size,
        viewport,
        containing_block,
        inherited_containing_block,
        mode,
        track_viewport,
    } = input;
    let child_parent = ParentStyle {
        font_size,
        color: style.color,
        weight: style.font_weight,
        text: parent_text.child(style),
        opacity: 1.0,
    };
    let box_opacity = style.opacity * parent_opacity;
    let item_block = if style.position == Position::Static {
        inherited_containing_block
    } else {
        containing_block
    };
    let style_of = |child: Subject<'_>, parent: &ParentStyle| {
        stylesheet.style_for_rc(child.style_context(parent, style_state))
    };
    let parent_of = |child_style: &Style, base: &ParentStyle| ParentStyle {
        font_size: child_style
            .font_size
            .resolve(font_size, font_size)
            .unwrap_or(font_size)
            .max(0.0),
        color: child_style.color,
        weight: child_style.font_weight,
        text: base.text.child(child_style),
        opacity: 1.0,
    };

    // captions, columns, then row groups in header, body, footer order, each with its rows and cells
    let mut captions = Vec::new();
    let mut positioned = Vec::new();
    let mut table_columns: Vec<TableColumnSlot> = Vec::new();
    let mut col_groups: Vec<(Rc<Style>, std::ops::Range<usize>)> = Vec::new();
    let mut groups: Vec<TableGroupEntry<'_>> = Vec::new();
    let mut rows: Vec<TableRow<'_>> = Vec::new();
    let anonymous_group = |groups: &mut Vec<TableGroupEntry<'_>>| {
        if !matches!(groups.last(), Some((None, _))) {
            groups.push((None, 1));
        }
        groups.len() - 1
    };
    node.for_each_child(
        &NO_GENERATED_CONTENT,
        stylesheet,
        &child_parent,
        style_state,
        |child| {
            let Child::Element(child) = child else {
                return;
            };
            let before_child = crate::css::moment_reports();
            let child_style = style_of(child, &child_parent);
            let child_momentary = crate::css::moment_reports() != before_child;
            if child_style.display == Display::None {
                return;
            }
            if child_style.position.is_out_of_flow() {
                positioned.push(child);
                return;
            }
            match child_style.display {
                Display::TableCaption => captions.push((child, child_style)),
                Display::TableColumn => {
                    let span = table_col_span(child);
                    for _ in 0..span {
                        table_columns.push(TableColumnSlot {
                            col_style: Some(child_style.clone()),
                            group_style: None,
                        });
                    }
                }
                Display::TableColumnGroup => {
                    let cg_start = table_columns.len();
                    let cg_parent = parent_of(&child_style, &child_parent);
                    let mut had_cols = false;
                    child.for_each_child(
                        &NO_GENERATED_CONTENT,
                        stylesheet,
                        &cg_parent,
                        style_state,
                        |grandchild| {
                            let Child::Element(grandchild) = grandchild else {
                                return;
                            };
                            let col_style = style_of(grandchild, &cg_parent);
                            if col_style.display == Display::None {
                                return;
                            }
                            if col_style.display == Display::TableColumn {
                                had_cols = true;
                                let span = table_col_span(grandchild);
                                for _ in 0..span {
                                    table_columns.push(TableColumnSlot {
                                        col_style: Some(col_style.clone()),
                                        group_style: Some(child_style.clone()),
                                    });
                                }
                            }
                        },
                    );
                    if !had_cols {
                        let span = table_col_span(child);
                        for _ in 0..span {
                            table_columns.push(TableColumnSlot {
                                col_style: None,
                                group_style: Some(child_style.clone()),
                            });
                        }
                    }
                    col_groups.push((child_style, cg_start..table_columns.len()));
                }
                Display::TableHeaderGroup | Display::TableRowGroup | Display::TableFooterGroup => {
                    let kind = match child_style.display {
                        Display::TableHeaderGroup => 0,
                        Display::TableFooterGroup => 2,
                        _ => 1,
                    };
                    let group_parent = parent_of(&child_style, &child_parent);
                    groups.push((Some((child, child_style)), kind));
                    let group = groups.len() - 1;
                    let mut loose: Option<usize> = None;
                    child.for_each_child(
                        &NO_GENERATED_CONTENT,
                        stylesheet,
                        &group_parent,
                        style_state,
                        |grandchild| {
                            let Child::Element(grandchild) = grandchild else {
                                return;
                            };
                            let before_grandchild = crate::css::moment_reports();
                            let grandchild_style = style_of(grandchild, &group_parent);
                            let row_momentary = child_momentary
                                || crate::css::moment_reports() != before_grandchild;
                            if grandchild_style.display == Display::None {
                                return;
                            }
                            if grandchild_style.display == Display::TableRow {
                                loose = None;
                                rows.push(TableRow {
                                    node: Some((grandchild, grandchild_style)),
                                    group,
                                    cells: Vec::new(),
                                    momentary: row_momentary,
                                });
                            } else {
                                let row = *loose.get_or_insert_with(|| {
                                    rows.push(TableRow {
                                        node: None,
                                        group,
                                        cells: Vec::new(),
                                        momentary: false,
                                    });
                                    rows.len() - 1
                                });
                                rows[row].cells.push((grandchild, grandchild_style));
                            }
                        },
                    );
                }
                Display::TableRow => {
                    let group = anonymous_group(&mut groups);
                    rows.push(TableRow {
                        node: Some((child, child_style)),
                        group,
                        cells: Vec::new(),
                        momentary: child_momentary,
                    });
                }
                _ => {
                    // anything else becomes a cell of an anonymous row
                    let group = anonymous_group(&mut groups);
                    let reuse = rows
                        .last()
                        .is_some_and(|row| row.node.is_none() && row.group == group);
                    if !reuse {
                        rows.push(TableRow {
                            node: None,
                            group,
                            cells: Vec::new(),
                            momentary: false,
                        });
                    }
                    if let Some(row) = rows.last_mut() {
                        row.cells.push((child, child_style));
                    }
                }
            }
        },
    );
    // headers first and footers last, keeping document order otherwise
    let mut group_order = (0..groups.len()).collect::<Vec<_>>();
    group_order.sort_by_key(|group| groups[*group].1);
    rows.sort_by_key(|row| {
        group_order
            .iter()
            .position(|group| *group == row.group)
            .unwrap_or(0)
    });

    let kept_pass = content_height
        .is_none()
        .then(|| {
            KEPT.with(|kept| {
                let kept = kept.borrow();
                kept.pass.map(|(pass, stamp)| (pass, stamp, kept.works))
            })
        })
        .flatten();
    let zero_font = crate::css::zero_font();
    let environment = crate::css::layout_environment();
    let font_size_bits = font_size.to_bits();
    let has_side_border = |s: &Style| s.border.iter().any(|side| side.style != BorderStyle::None);
    let non_cell_border = style.border_collapse
        && (has_side_border(style)
            || groups
                .iter()
                .any(|(g, _)| g.as_ref().is_some_and(|(_, s)| has_side_border(s)))
            || rows
                .iter()
                .any(|r| r.node.as_ref().is_some_and(|(_, s)| has_side_border(s)))
            || table_columns.iter().any(|c| {
                c.col_style.as_deref().is_some_and(has_side_border)
                    || c.group_style.as_deref().is_some_and(has_side_border)
            }));
    // fixed-layout tables only inspect row 0 for column widths, so unwritten rows after row 0
    // reuse their cached column count and border widths without styling their cells; auto-layout
    // tables reuse cached per-row metadata and cell intrinsic widths for unwritten rows
    let fixed_meta_eligible =
        !non_cell_border && style.table_fixed && style.width != Length::Auto && kept_pass.is_some();
    let auto_meta_eligible = !non_cell_border
        && !(style.table_fixed && style.width != Length::Auto)
        && kept_pass.is_some();
    let auto_inputs = auto_meta_eligible.then(|| TableAutoRowInputs {
        containing_width: content_width.to_bits(),
        font_size: font_size_bits,
        color: child_parent.color,
        weight: child_parent.weight,
        text: child_parent.text.clone(),
        zero_font,
        environment,
    });
    let auto_anywhere = auto_inputs.as_ref().map(|inputs| TableAutoRowInputs {
        containing_width: u32::MAX,
        ..inputs.clone()
    });

    let row_count = rows.len();
    let mut occupied: Vec<Vec<bool>> = vec![Vec::new(); row_count];
    let mut row_has_rowspan = vec![false; row_count];
    let mut row_metas: Vec<Option<TableRowMeta>> = vec![None; row_count];
    let mut row_auto_cached: Vec<Option<(TableAutoRowMeta, bool)>> = vec![None; row_count];
    let mut row_cell_ranges: Vec<std::ops::Range<usize>> = vec![0..0; row_count];
    let mut row_refers = vec![false; row_count];
    let mut skipped_cells = vec![false; row_count];
    let mut cells: Vec<TableCellSlot<'_>> = Vec::new();
    let mut column_count: usize = 0;
    let mut max_borders = [0.0_f32; 4];
    let mut any_cell_hidden = false;
    let mut ends_at = if style.border_collapse {
        vec![0.0_f32; row_count]
    } else {
        Vec::new()
    };
    let mut starts_at = if style.border_collapse {
        vec![0.0_f32; row_count]
    } else {
        Vec::new()
    };
    let row_groups: Vec<usize> = rows.iter().map(|row| row.group).collect();

    for (row_index, row) in rows.iter_mut().enumerate() {
        let cached_meta = if fixed_meta_eligible
            && row_index > 0
            && !row_has_rowspan[row_index]
            && !row.momentary
            && row.cells.is_empty()
            && let Some((row_node, _)) = row.node.as_ref()
            && let Some((pass, _, _)) = kept_pass
        {
            KEPT.with(|kept| {
                let kept = kept.borrow();
                kept.table_rows.get(&row_node.node).and_then(|answers| {
                    answers.iter().find_map(|entry| {
                        (!entry.answer.meta.has_rowspan
                            && entry.inputs.matches_meta(
                                font_size_bits,
                                &child_parent,
                                zero_font,
                                environment,
                            )
                            && (entry.pass == pass
                                || row_node
                                    .document
                                    .unwritten_since(row_node.node, entry.stamp)))
                        .then_some(entry.answer.meta)
                    })
                })
            })
        } else {
            None
        };
        if let Some(meta) = cached_meta
            && !cfg!(feature = "recheck")
        {
            column_count = column_count.max(meta.columns);
            any_cell_hidden |= meta.has_hidden_border;
            for (max_border, side_width) in max_borders.iter_mut().zip(meta.all_border_max) {
                *max_border = max_border.max(side_width);
            }
            if style.border_collapse {
                if row_index + 1 < row_count {
                    ends_at[row_index + 1] = ends_at[row_index + 1].max(meta.cell_border_tb[1]);
                }
                if row_index > 0 {
                    starts_at[row_index] = starts_at[row_index].max(meta.cell_border_tb[0]);
                }
            }
            row_metas[row_index] = Some(meta);
            skipped_cells[row_index] = true;
            continue;
        }
        if auto_meta_eligible
            && !row_has_rowspan[row_index]
            && !row.momentary
            && row.cells.is_empty()
            && let Some((row_node, _)) = row.node.as_ref()
            && let Some((pass, _, works)) = kept_pass
            && let (Some(inputs), Some(anywhere)) = (&auto_inputs, &auto_anywhere)
        {
            let cached_auto = KEPT.with(|kept| {
                let map = &mut kept.borrow_mut().table_auto_rows;
                let stands = |since| row_node.document.unwritten_since(row_node.node, since);
                kept_answer(map, (&row_node.node, inputs), (pass, works), stands)
                    .or_else(|| kept_answer(map, (&row_node.node, anywhere), (pass, works), stands))
            });
            if let Some((auto_meta, earlier)) = cached_auto {
                let meta = auto_meta.meta;
                let reads_percent = auto_meta.reads_percent;
                row_auto_cached[row_index] = Some((auto_meta, earlier));
                if !cfg!(feature = "recheck") {
                    column_count = column_count.max(meta.columns);
                    any_cell_hidden |= meta.has_hidden_border;
                    for (max_border, side_width) in max_borders.iter_mut().zip(meta.all_border_max)
                    {
                        *max_border = max_border.max(side_width);
                    }
                    if style.border_collapse {
                        if row_index + 1 < row_count {
                            ends_at[row_index + 1] =
                                ends_at[row_index + 1].max(meta.cell_border_tb[1]);
                        }
                        if row_index > 0 {
                            starts_at[row_index] = starts_at[row_index].max(meta.cell_border_tb[0]);
                        }
                    }
                    if reads_percent {
                        PERCENT_READS.with(|reads| reads.set(reads.get() + 1));
                    }
                    row_metas[row_index] = Some(meta);
                    skipped_cells[row_index] = true;
                    continue;
                }
            }
        }
        if let Some((row_node, ref row_style)) = row.node {
            let before_cells = crate::css::moment_reports();
            let before_refers = crate::svg::reference_reads();
            let row_parent = parent_of(row_style, &child_parent);
            row_node.for_each_child(
                &NO_GENERATED_CONTENT,
                stylesheet,
                &row_parent,
                style_state,
                |cell| {
                    let Child::Element(cell) = cell else {
                        return;
                    };
                    let cell_style = style_of(cell, &row_parent);
                    if cell_style.display != Display::None && !cell_style.position.is_out_of_flow()
                    {
                        row.cells.push((cell, cell_style));
                    }
                },
            );
            if crate::css::moment_reports() != before_cells {
                row.momentary = true;
            }
            if crate::svg::reference_reads() != before_refers {
                row_refers[row_index] = true;
            }
        }
        let group_end = row_groups[row_index..]
            .iter()
            .take_while(|&&group| group == row.group)
            .count();
        let row_cells_start = cells.len();
        let mut column = 0;
        let mut row_all_border_max = [0.0_f32; 4];
        let mut row_cell_border_tb = [0.0_f32; 2];
        let mut row_has_unclamped_rowspan = row_has_rowspan[row_index];
        let mut row_has_hidden_border = false;
        for &(cell, ref cell_style) in &row.cells {
            while occupied[row_index].get(column).copied().unwrap_or(false) {
                column += 1;
            }
            // a td shown as anything but a cell sits inside a cell made for it, which spans
            // nothing
            let spans = cell_style.display == Display::TableCell;
            let columns = if spans {
                table_span(cell, "colspan", 1000)
            } else {
                1
            };
            let spanned_rows = if spans {
                if !row_has_unclamped_rowspan && table_span(cell, "rowspan", 2) > 1 {
                    row_has_unclamped_rowspan = true;
                }
                table_span(cell, "rowspan", group_end).min(group_end)
            } else {
                1
            };
            if spanned_rows > 1 {
                row_has_rowspan[row_index..row_index + spanned_rows].fill(true);
                for slots in &mut occupied[row_index + 1..row_index + spanned_rows] {
                    if slots.len() < column + columns {
                        slots.resize(column + columns, false);
                    }
                    slots[column..column + columns].fill(true);
                }
            }
            if cell_style
                .border
                .iter()
                .any(|side| side.style == BorderStyle::Hidden)
            {
                row_has_hidden_border = true;
                any_cell_hidden = true;
            }
            let cell_border = used_border(cell_style);
            let sides = [
                cell_border.top,
                cell_border.right,
                cell_border.bottom,
                cell_border.left,
            ];
            for side in 0..4 {
                row_all_border_max[side] = row_all_border_max[side].max(sides[side]);
                max_borders[side] = max_borders[side].max(sides[side]);
            }
            if spans {
                row_cell_border_tb[0] = row_cell_border_tb[0].max(cell_border.top);
                row_cell_border_tb[1] = row_cell_border_tb[1].max(cell_border.bottom);
                if style.border_collapse {
                    let end = row_index + spanned_rows;
                    if end > 0 && end < row_count {
                        ends_at[end] = ends_at[end].max(cell_border.bottom);
                    }
                    if row_index > 0 && row_index < row_count {
                        starts_at[row_index] = starts_at[row_index].max(cell_border.top);
                    }
                }
            }
            cells.push(TableCellSlot {
                node: cell,
                style: cell_style.clone(),
                row: row_index,
                column,
                rows: spanned_rows,
                columns,
                layout: None,
            });
            column += columns;
        }
        row_cell_ranges[row_index] = row_cells_start..cells.len();
        let row_columns = column.max(occupied[row_index].len());
        column_count = column_count.max(row_columns);
        let fresh_meta = TableRowMeta {
            columns: row_columns,
            all_border_max: row_all_border_max,
            cell_border_tb: row_cell_border_tb,
            has_rowspan: row_has_unclamped_rowspan,
            has_hidden_border: row_has_hidden_border,
        };
        if let Some(meta) = cached_meta {
            assert_eq!(
                fresh_meta, meta,
                "kept table row metadata went stale for row {row_index}"
            );
        }
        row_metas[row_index] = Some(fresh_meta);
    }
    column_count = column_count.max(table_columns.len());

    let has_cell_conflict = style.border_collapse
        && (any_cell_hidden
            || (max_borders[1] > 0.0 && max_borders[3] > 0.0)
            || (1..row_count).any(|r| ends_at[r] > 0.0 && starts_at[r] > 0.0));
    let use_collapsed_grid = style.border_collapse
        && row_count > 0
        && column_count > 0
        && (non_cell_border || has_cell_conflict);
    // materialize any skipped rows before resolving collapsed border conflicts across the grid
    if use_collapsed_grid && skipped_cells.iter().any(|&skipped| skipped) {
        let mut rebuilt_cells = Vec::with_capacity(cells.len());
        let mut rebuilt_ranges = vec![0..0; row_count];
        for row_index in 0..row_count {
            let start = rebuilt_cells.len();
            if skipped_cells[row_index] {
                if let Some((row_node, ref row_style)) = rows[row_index].node {
                    let row_parent = parent_of(row_style, &child_parent);
                    let mut column = 0;
                    for cell in row_node.children(
                        &NO_GENERATED_CONTENT,
                        stylesheet,
                        &row_parent,
                        style_state,
                    ) {
                        let Child::Element(cell) = cell else {
                            continue;
                        };
                        let cell_style = style_of(cell, &row_parent);
                        if cell_style.display == Display::None
                            || cell_style.position.is_out_of_flow()
                        {
                            continue;
                        }
                        let spans = cell_style.display == Display::TableCell;
                        let columns = if spans {
                            table_span(cell, "colspan", 1000)
                        } else {
                            1
                        };
                        rebuilt_cells.push(TableCellSlot {
                            node: cell,
                            style: cell_style,
                            row: row_index,
                            column,
                            rows: 1,
                            columns,
                            layout: None,
                        });
                        column += columns;
                    }
                }
                skipped_cells[row_index] = false;
            } else {
                let range = row_cell_ranges[row_index].clone();
                for cell in &cells[range] {
                    rebuilt_cells.push(TableCellSlot {
                        node: cell.node,
                        style: cell.style.clone(),
                        row: cell.row,
                        column: cell.column,
                        rows: cell.rows,
                        columns: cell.columns,
                        layout: None,
                    });
                }
            }
            rebuilt_ranges[row_index] = start..rebuilt_cells.len();
        }
        cells = rebuilt_cells;
        row_cell_ranges = rebuilt_ranges;
    }
    let collapsed_grid = use_collapsed_grid.then(|| {
        resolve_collapsed_borders(
            style,
            &groups,
            &rows,
            &table_columns,
            &col_groups,
            &cells,
            row_count,
            column_count,
        )
    });
    let col_width_of = |column: usize| -> Option<Length> {
        let slot = table_columns.get(column)?;
        slot.col_style
            .as_ref()
            .filter(|s| s.width != Length::Auto)
            .map(|s| s.width)
            .or_else(|| {
                slot.group_style
                    .as_ref()
                    .filter(|s| s.width != Length::Auto)
                    .map(|s| s.width)
            })
    };

    // collapsed borders share their width between neighbours, so two that meet overlap by
    // the narrower and a border that meets none keeps its room; separated ones keep spacing
    let (spacing_x, spacing_y) = if style.border_collapse {
        (
            -max_borders[3].min(max_borders[1]),
            -max_borders[0].min(max_borders[2]),
        )
    } else {
        style.border_spacing
    };
    let edge_x = spacing_x.max(0.0);
    let edge_y = spacing_y.max(0.0);
    // the room between each row and the next: collapsed rows overlap by the narrower of the
    // borders that meet there, the widest under the one and the widest over the other
    let row_gaps = if let Some(ref grid) = collapsed_grid {
        (1..row_count).map(|below| grid.h_widths[below]).collect()
    } else if !style.border_collapse {
        vec![spacing_y; row_count.saturating_sub(1)]
    } else {
        (1..row_count)
            .map(|below| -ends_at[below].min(starts_at[below]))
            .collect()
    };
    let top_edge_y = collapsed_grid
        .as_ref()
        .map_or(edge_y, |grid| grid.h_widths[0]);
    let bottom_edge_y = collapsed_grid
        .as_ref()
        .map_or(edge_y, |grid| grid.h_widths[row_count]);
    let gaps = |rows: std::ops::Range<usize>| {
        row_gaps[rows.start.min(row_gaps.len())..(rows.end.max(1) - 1).min(row_gaps.len())]
            .iter()
            .sum::<f32>()
    };

    let effective_content_width = if use_collapsed_grid {
        content_width + border.left + border.right
    } else {
        content_width
    };
    let effective_content_height = if use_collapsed_grid {
        content_height.map(|height| height + border.top + border.bottom)
    } else {
        content_height
    };
    let spacing_total = if let Some(ref grid) = collapsed_grid {
        grid.v_widths.iter().sum::<f32>()
    } else {
        edge_x * 2.0 + spacing_x * column_count.saturating_sub(1) as f32
    };
    let (table_width, mut column_widths) = if style.table_fixed && style.width != Length::Auto {
        // a fixed table is as wide as it is told to be, whatever its cells hold, and reads
        // column widths from <col>/<colgroup> first and then the first row without measuring cells
        let table_width = effective_content_width;
        let available = (table_width - spacing_total).max(0.0);
        let mut widths = vec![None; column_count];
        let mut col_shared = vec![false; column_count];
        for column in 0..column_count {
            if let Some(len) = col_width_of(column)
                && let Some(width) = len.resolve(available, font_size)
            {
                widths[column] = Some(width.max(0.0));
                col_shared[column] = len.has_percent();
            }
        }
        for cell in cells
            .iter()
            .filter(|cell| cell.row == 0 && cell.columns == 1)
        {
            if widths[cell.column].is_some() {
                continue;
            }
            widths[cell.column] = cell.style.width.resolve(available, font_size).map(|width| {
                if cell.style.box_sizing == crate::css::BoxSizing::BorderBox {
                    if use_collapsed_grid {
                        let edges = used_border(&cell.style);
                        (width - edges.left - edges.right).max(0.0)
                    } else {
                        width
                    }
                } else {
                    let inner = resolve_edges(cell.style.padding, available, font_size);
                    if use_collapsed_grid {
                        width + inner.left + inner.right
                    } else {
                        let edges = used_border(&cell.style);
                        width + inner.left + inner.right + edges.left + edges.right
                    }
                }
            });
        }
        let fixed = widths.iter().flatten().sum::<f32>();
        let open = widths.iter().filter(|width| width.is_none()).count();
        let share = if open > 0 {
            ((available - fixed) / open as f32).max(0.0)
        } else {
            0.0
        };
        // with every column given a width and room left over, the columns sized in lengths
        // grow in proportion, and those sized as a share of the table keep it
        let shared = |column: usize| {
            col_shared[column]
                || cells.iter().any(|cell| {
                    cell.row == 0
                        && cell.columns == 1
                        && cell.column == column
                        && cell.style.width.has_percent()
                })
        };
        let lengths = (0..column_count)
            .filter(|&column| !shared(column))
            .filter_map(|column| widths[column])
            .sum::<f32>();
        let grow = if open == 0 && lengths > 0.0 && available > fixed {
            1.0 + (available - fixed) / lengths
        } else {
            1.0
        };
        let column_widths = widths
            .into_iter()
            .enumerate()
            .map(|(column, width)| match width {
                Some(width) if !shared(column) => width * grow,
                Some(width) => width,
                None => share,
            })
            .collect();
        (table_width, column_widths)
    } else {
        // column widths from the cells' minimum and maximum content widths
        let intrinsic = |cell: &TableCellSlot<'_>, minimum: bool| {
            let width = intrinsic_width(
                MaxContentInput {
                    node: cell.node,
                    stylesheet,
                    style_state,
                    parent: child_parent.clone(),
                    containing_width: effective_content_width,
                    // a width in percent is a share of the table, set once the table is as wide
                    // as it will be, so the cell counts by its content alone
                    own_width: !cell.style.width.has_percent(),
                    definite: true,
                    pre_style: None,
                },
                minimum,
            );
            if use_collapsed_grid {
                let edges = used_border(&cell.style);
                (width - edges.left - edges.right).max(0.0)
            } else {
                width
            }
        };
        let mut auto_cells: Vec<TableAutoCellMeta> = Vec::with_capacity(cells.len());
        for row_index in 0..row_count {
            if skipped_cells[row_index]
                && let Some((ref auto_meta, _)) = row_auto_cached[row_index]
            {
                auto_cells.extend_from_slice(&auto_meta.cells);
                continue;
            }
            let range = row_cell_ranges[row_index].clone();
            let can_cache = auto_meta_eligible
                && !use_collapsed_grid
                && !row_has_rowspan[row_index]
                && rows[row_index].node.is_some()
                && row_metas[row_index].is_some_and(|meta| !meta.has_rowspan);
            let (reported, looked_up, percents) = if can_cache {
                (
                    crate::css::moment_reports(),
                    crate::svg::reference_reads(),
                    PERCENT_READS.with(std::cell::Cell::get),
                )
            } else {
                (0, 0, 0)
            };
            let mut row_auto = Vec::with_capacity(range.len());
            for cell in &cells[range] {
                let minimum = intrinsic(cell, true);
                let maximum = intrinsic(cell, false);
                let percent_share = if cell.columns == 1 && cell.style.width.has_percent() {
                    let at = |basis: f32| cell.style.width.resolve(basis, font_size).unwrap_or(0.0);
                    at(1.0) - at(0.0)
                } else {
                    0.0
                };
                let meta = TableAutoCellMeta {
                    column: cell.column,
                    columns: cell.columns,
                    min_width: minimum,
                    max_width: maximum,
                    percent_share,
                    has_explicit_width: cell.columns == 1 && cell.style.width != Length::Auto,
                };
                row_auto.push(meta);
                auto_cells.push(meta);
            }
            if can_cache
                && let Some((row_node, _)) = rows[row_index].node
                && let Some((pass, stamp, works)) = kept_pass
                && let Some(fresh_meta) = row_metas[row_index]
                && let (Some(inputs), Some(anywhere)) = (&auto_inputs, &auto_anywhere)
            {
                let momentary =
                    rows[row_index].momentary || crate::css::moment_reports() != reported;
                let refers = row_refers[row_index] || crate::svg::reference_reads() != looked_up;
                let reads_percent = PERCENT_READS.with(std::cell::Cell::get) != percents;
                let fresh_auto = TableAutoRowMeta {
                    meta: fresh_meta,
                    cells: Rc::from(row_auto),
                    reads_percent,
                };
                if let Some((ref cached, earlier)) = row_auto_cached[row_index] {
                    assert_eq!(
                        fresh_auto, *cached,
                        "kept auto table row metadata went stale for row {row_index}"
                    );
                    assert!(
                        !earlier || !momentary,
                        "kept auto table row stands for one moment only: {:?}",
                        row_node.node
                    );
                }
                KEPT.with(|kept| {
                    let mut kept = kept.borrow_mut();
                    kept.worked = true;
                    keep_answer(
                        &mut kept.table_auto_rows,
                        row_node.node,
                        Kept {
                            inputs: if reads_percent {
                                inputs.clone()
                            } else {
                                anywhere.clone()
                            },
                            answer: fresh_auto,
                            pass,
                            used: works,
                            stamp,
                            momentary,
                            refers,
                        },
                    );
                });
            }
        }
        let mut column_min = vec![0.0_f32; column_count];
        let mut column_max = vec![0.0_f32; column_count];
        // the share of the table a column was given by a cell or <col>/<colgroup>
        let mut column_share = vec![0.0_f32; column_count];
        let mut column_sized = vec![false; column_count];
        for column in 0..column_count {
            if let Some(len) = col_width_of(column) {
                column_sized[column] = true;
                if len.has_percent() {
                    let at = |basis: f32| len.resolve(basis, font_size).unwrap_or(0.0);
                    let pct = at(1.0) - at(0.0);
                    if pct > 0.0 {
                        column_share[column] = column_share[column].max(pct);
                    }
                } else if let Some(width) = len.resolve(effective_content_width, font_size) {
                    column_max[column] = column_max[column].max(width.max(0.0));
                }
            }
        }
        for cell in &auto_cells {
            if cell.columns == 1 {
                if cell.percent_share > 0.0 {
                    column_share[cell.column] = column_share[cell.column].max(cell.percent_share);
                }
                if cell.has_explicit_width {
                    column_sized[cell.column] = true;
                }
            }
        }
        let mut by_span = (0..auto_cells.len()).collect::<Vec<_>>();
        by_span.sort_by_key(|index| auto_cells[*index].columns);
        for index in by_span {
            let cell = &auto_cells[index];
            let (minimum, maximum) = (cell.min_width, cell.max_width.max(cell.min_width));
            let range = cell.column..cell.column + cell.columns;
            let gaps = if let Some(ref grid) = collapsed_grid {
                grid.v_widths[cell.column + 1..cell.column + cell.columns]
                    .iter()
                    .sum::<f32>()
            } else {
                spacing_x * (cell.columns - 1) as f32
            };
            let have_min = column_min[range.clone()].iter().sum::<f32>() + gaps;
            let have_max = column_max[range.clone()].iter().sum::<f32>() + gaps;
            let share = |extra: f32| (extra / cell.columns as f32).max(0.0);
            let (min_share, max_share) = (share(minimum - have_min), share(maximum - have_max));
            for column in range {
                column_min[column] += min_share;
                column_max[column] += max_share;
                column_max[column] = column_max[column].max(column_min[column]);
            }
        }
        let sum_min = column_min.iter().sum::<f32>();
        let sum_max = column_max.iter().sum::<f32>();
        let table_width = if style.width == Length::Auto {
            (sum_max + spacing_total)
                .min(effective_content_width)
                .max(sum_min + spacing_total)
        } else {
            effective_content_width.max(sum_min + spacing_total)
        };
        let available = (table_width - spacing_total).max(0.0);
        // a column given a share of the table takes it, down to its narrowest content, and
        // the others divide what is left by their widest and narrowest content
        let mut widths = column_share
            .iter()
            .zip(&column_min)
            .map(|(share, minimum)| (*share > 0.0).then(|| (available * share).max(*minimum)))
            .collect::<Vec<_>>();
        let left = available - widths.iter().flatten().sum::<f32>();
        let open = |column: &usize| widths[*column].is_none();
        let sum = |sizes: &[f32]| {
            (0..column_count)
                .filter(open)
                .map(|at| sizes[at])
                .sum::<f32>()
        };
        let (least, most) = (sum(&column_min), sum(&column_max));
        let count = (0..column_count).filter(open).count().max(1) as f32;
        // room past what every column asks for goes to the columns no cell gave a width,
        // while there are any
        let sized = |column: usize| column_sized[column];
        let unsized_columns = (0..column_count)
            .filter(open)
            .filter(|column| !sized(*column))
            .collect::<Vec<_>>();
        let unsized_most = unsized_columns
            .iter()
            .map(|column| column_max[*column])
            .sum::<f32>();
        let ratio = if most > least {
            ((left - least) / (most - least)).clamp(0.0, 1.0)
        } else {
            0.0
        };
        for column in 0..column_count {
            if widths[column].is_some() {
                continue;
            }
            let (minimum, maximum) = (column_min[column], column_max[column]);
            widths[column] = Some(if left >= most && !unsized_columns.is_empty() {
                if sized(column) {
                    maximum
                } else if unsized_most > 0.0 {
                    maximum + (left - most) * maximum / unsized_most
                } else {
                    (left - most) / unsized_columns.len() as f32
                }
            } else if left >= most && most > 0.0 {
                maximum + (left - most) * maximum / most
            } else if left >= most {
                (left - most) / count
            } else {
                minimum + (maximum - minimum) * ratio
            });
        }
        (
            table_width,
            widths.into_iter().flatten().collect::<Vec<_>>(),
        )
    };
    if column_widths.is_empty() {
        column_widths.push(0.0);
    }
    let mut column_x = Vec::with_capacity(column_count.max(1));
    let mut vx = Vec::new();
    if let Some(ref grid) = collapsed_grid {
        vx.reserve(column_count + 1);
        let mut x = 0.0;
        for (column, width) in column_widths.iter().take(column_count).enumerate() {
            vx.push(x);
            let left = x + grid.v_widths[column];
            column_x.push(left);
            x = left + width;
        }
        vx.push(x);
    } else {
        let mut x = edge_x;
        for width in &column_widths {
            column_x.push(x);
            x += width + spacing_x;
        }
    }
    let span_width = |cell: &TableCellSlot<'_>| {
        if collapsed_grid.is_some() {
            (vx[cell.column + cell.columns] - column_x[cell.column]).max(0.0)
        } else {
            column_widths[cell.column..cell.column + cell.columns]
                .iter()
                .sum::<f32>()
                + spacing_x * (cell.columns - 1) as f32
        }
    };

    let free = effective_content_width - table_width;
    let margin_shift = if mode == LayoutMode::Flow && free > 0.0 {
        match (
            style.margin.left == Length::Auto,
            style.margin.right == Length::Auto,
        ) {
            (true, true) => free / 2.0,
            (true, false) => free,
            _ => 0.0,
        }
    } else {
        0.0
    };
    let table_x = if use_collapsed_grid {
        rect.x + padding.left + margin_shift
    } else {
        content_x + margin_shift
    };
    let table_y_origin = if use_collapsed_grid {
        rect.y + padding.top
    } else {
        content_y
    };
    let mut cursor_y = table_y_origin;
    let mut children: Vec<Rc<LayoutBox>> = Vec::new();
    let caption_box = |caption: &(Subject<'_>, Rc<Style>), y: f32| {
        layout_element_rc(ElementLayoutInput {
            node: caption.0,
            containing_x: table_x,
            containing_y: y,
            containing_width: table_width,
            containing_height: None,
            size_override: (None, None),
            floats: None,
            list_ordinal: 1,
            parent: child_parent.clone(),
            context: LayoutContext {
                viewport,
                containing_block: item_block,
                mode: LayoutMode::Flow,
                stylesheet,
                style_state,
                track_viewport,
            },
            pre_style: None,
        })
    };
    if !style.caption_bottom {
        for caption in &captions {
            if let Some(laid_out) = caption_box(caption, cursor_y) {
                cursor_y = laid_out.rect.bottom() + laid_out.margin.bottom;
                children.push(laid_out);
            }
        }
    }
    let grid_top = cursor_y;

    let inner_left = table_x + edge_x;
    let inner_width = (table_width - edge_x * 2.0).max(0.0);
    let section_box = |subject: Subject<'_>, section_style: &Style, top: f32, height: f32| {
        let rect = Rect {
            x: inner_left,
            y: top,
            width: inner_width,
            height,
        };
        let mut section = anonymous_box(
            subject.node,
            rect,
            Vec::new(),
            (font_size, section_style.cursor),
            box_opacity * section_style.opacity,
        );
        section.tag = subject.name().to_string();
        section.background = section_style.background;
        section.backgrounds = section_style.layers();
        section.masks = section_style.mask_layers();
        section.background_clip_text = section_style.background_clip_text;
        section.visible = section_style.visibility == Visibility::Visible;
        section.pointer_events = section_style.pointer_events;
        section.selectable = section_style.selectable;
        section.mix_blend_mode = section_style.mix_blend_mode;
        section.creates_stacking_context =
            creates_stacking_context(section_style) || section.opacity < 1.0;
        section.has_anchor_data = section_style.anchor.is_some();
        section
    };

    // cells laid out at their final row positions reuse kept Rc boxes without shifting
    let lay_out_cell = |cell: &TableCellSlot<'_>, cell_x: f32, cell_y: f32| {
        let width = span_width(cell);
        let inner_padding = resolve_edges(cell.style.padding, width, font_size);
        let edges = if use_collapsed_grid {
            ResolvedEdges::default()
        } else {
            used_border(&cell.style)
        };
        let mut laid_out = layout_element_rc(ElementLayoutInput {
            node: cell.node,
            containing_x: cell_x,
            containing_y: cell_y,
            containing_width: width,
            containing_height: None,
            size_override: (
                Some(
                    (width - inner_padding.left - inner_padding.right - edges.left - edges.right)
                        .max(0.0),
                ),
                None,
            ),
            floats: None,
            list_ordinal: 1,
            parent: child_parent.clone(),
            context: LayoutContext {
                viewport,
                containing_block: item_block,
                mode: LayoutMode::Flow,
                stylesheet,
                style_state,
                track_viewport,
            },
            pre_style: None,
        });
        // in the collapsed border grid, resolved edge strips paint borders instead of each cell
        if use_collapsed_grid && let Some(ref mut cell_box) = laid_out {
            let orig_b = cell_box.border.widths;
            if !cell_box.border.is_none()
                || orig_b.left != 0.0
                || orig_b.top != 0.0
                || orig_b.right != 0.0
                || orig_b.bottom != 0.0
            {
                let laid = Rc::make_mut(cell_box);
                laid.border = BoxBorder::NONE;
                laid.rect.width = (laid.rect.width - orig_b.left - orig_b.right).max(0.0);
                laid.rect.height = (laid.rect.height - orig_b.top - orig_b.bottom).max(0.0);
                if orig_b.left != 0.0 || orig_b.top != 0.0 {
                    for run in &mut laid.text {
                        run.x -= orig_b.left;
                        run.y -= orig_b.top;
                    }
                    if let Some((ox, oy)) = &mut laid.control_text_origin {
                        *ox -= orig_b.left;
                        *oy -= orig_b.top;
                    }
                    if !laid.children.is_empty() {
                        laid.child_shift.0 -= orig_b.left;
                        laid.child_shift.1 -= orig_b.top;
                        laid.has_child_shift = true;
                    }
                }
            }
        }
        laid_out
    };
    let mut row_heights = rows
        .iter()
        .map(|row| {
            row.node
                .as_ref()
                .and_then(|(_, row_style)| resolve_height(row_style.height, None, font_size))
                .unwrap_or(0.0)
        })
        .collect::<Vec<_>>();
    let mut row_y = Vec::with_capacity(row_count);
    let mut spans_ending: Vec<Vec<usize>> = Vec::new();
    let mut built_rows: Vec<Option<Rc<LayoutBox>>> = vec![None; row_count];
    let columns_bits = SharedColumns(column_widths.iter().map(|w| w.to_bits()).collect());
    let mut cell_cursor = 0;
    let mut y = grid_top + top_edge_y;
    for row_index in 0..row_count {
        row_y.push(y);
        let row_start = cell_cursor;
        while cell_cursor < cells.len() && cells[cell_cursor].row == row_index {
            cell_cursor += 1;
        }
        let row_end = cell_cursor;
        if !use_collapsed_grid
            && content_height.is_none()
            && !row_has_rowspan[row_index]
            && let Some((row_node, ref row_style)) = rows[row_index].node
        {
            let row_cells_slice = &cells[row_start..row_end];
            let base_height = row_heights[row_index];
            let row_skipped = skipped_cells[row_index];
            let build_row = |row_top: f32| -> Rc<LayoutBox> {
                let lazy_cells: Vec<TableCellSlot<'_>>;
                let active_cells = if row_skipped {
                    let row_parent = parent_of(row_style, &child_parent);
                    let mut column = 0;
                    let mut built_cells = Vec::new();
                    row_node.for_each_child(
                        &NO_GENERATED_CONTENT,
                        stylesheet,
                        &row_parent,
                        style_state,
                        |cell| {
                            let Child::Element(cell) = cell else {
                                return;
                            };
                            let cell_style = style_of(cell, &row_parent);
                            if cell_style.display == Display::None
                                || cell_style.position.is_out_of_flow()
                            {
                                return;
                            }
                            let spans = cell_style.display == Display::TableCell;
                            let columns = if spans {
                                table_span(cell, "colspan", 1000)
                            } else {
                                1
                            };
                            built_cells.push(TableCellSlot {
                                node: cell,
                                style: cell_style,
                                row: row_index,
                                column,
                                rows: 1,
                                columns,
                                layout: None,
                            });
                            column += columns;
                        },
                    );
                    lazy_cells = built_cells;
                    &lazy_cells[..]
                } else {
                    row_cells_slice
                };
                let mut height = base_height;
                let mut laid = Vec::with_capacity(active_cells.len());
                for cell in active_cells {
                    let cell_x = table_x + column_x[cell.column];
                    let cell_box = lay_out_cell(cell, cell_x, row_top);
                    if let Some(ref layout) = cell_box {
                        height = height.max(layout.rect.height);
                    }
                    laid.push(cell_box);
                }
                let mut finished = Vec::with_capacity(laid.len());
                for (cell, cell_box) in active_cells.iter().zip(laid) {
                    let Some(mut laid_out) = cell_box else {
                        continue;
                    };
                    let cell_padding =
                        resolve_edges(cell.style.padding, span_width(cell), font_size);
                    let content_top =
                        laid_out.rect.y + laid_out.border.widths.top + cell_padding.top;
                    let child_shift_y = laid_out.child_shift.1;
                    let content_bottom = laid_out
                        .children
                        .iter()
                        .map(|child| child.rect.bottom() + child_shift_y + child.margin.bottom)
                        .chain(laid_out.text.iter().map(|run| run.y + run.font_size * 1.25))
                        .fold(content_top, f32::max);
                    let inner_bottom = laid_out.rect.y + height.max(laid_out.rect.height)
                        - laid_out.border.widths.bottom
                        - cell_padding.bottom;
                    let free = inner_bottom - content_bottom;
                    let own_cell = cell.style.display == Display::TableCell;
                    let grow_height = own_cell && height > laid_out.rect.height;
                    let vertical_shift = if own_cell && free > 0.01 {
                        match cell.style.vertical_align {
                            VerticalAlign::Middle => free / 2.0,
                            VerticalAlign::Bottom => free,
                            _ => 0.0,
                        }
                    } else {
                        0.0
                    };
                    if grow_height || vertical_shift != 0.0 {
                        let laid = Rc::make_mut(&mut laid_out);
                        if grow_height {
                            laid.rect.height = height;
                        }
                        if vertical_shift != 0.0 {
                            if !laid.children.is_empty() {
                                laid.child_shift.1 += vertical_shift;
                                laid.has_child_shift = true;
                            }
                            for run in &mut laid.text {
                                run.y += vertical_shift;
                            }
                        }
                    }
                    // flush cell shifts once so cached rows carry no deferred shifts into finalize_scroll
                    if laid_out.has_child_shift {
                        flush_child_shifts(Rc::make_mut(&mut laid_out), (0.0, 0.0));
                    }
                    finished.push(laid_out);
                }
                let mut row_box = section_box(row_node, row_style, row_top, height);
                row_box.children = finished;
                let flags = child_flags(&row_box.children);
                row_box.has_child_shift = false;
                row_box.has_sticky = row_box.position == Position::Sticky || flags.has_sticky;
                row_box.has_stacking_descendant = flags.has_stacking_descendant;
                row_box.has_backdrop_filter = flags.has_backdrop_filter;
                row_box.has_blend_descendant = flags.has_blend_descendant;
                row_box.has_blend_subtree = row_box.mix_blend_mode != crate::css::BlendMode::Normal
                    || flags.has_blend_subtree;
                row_box.has_auto_visibility = flags.has_auto_visibility;
                row_box.has_anchor_data |= flags.has_anchor_data;
                Rc::new(row_box)
            };
            let row_box = if let Some((pass, stamp, works)) = kept_pass {
                let row_inputs = TableRowInputs {
                    numbers: [
                        table_x,
                        edge_x,
                        table_width,
                        y,
                        spacing_x,
                        font_size,
                        box_opacity,
                        viewport.width,
                        viewport.height,
                        item_block.x,
                        item_block.y,
                        item_block.width,
                        item_block.height,
                    ]
                    .map(f32::to_bits),
                    columns: columns_bits.clone(),
                    color: child_parent.color,
                    weight: child_parent.weight,
                    text: child_parent.text.clone(),
                    zero_font,
                    environment,
                };
                let known = if rows[row_index].momentary {
                    None
                } else {
                    KEPT.with(|kept| {
                        kept_answer(
                            &mut kept.borrow_mut().table_rows,
                            (&row_node.node, &row_inputs),
                            (pass, works),
                            |since| row_node.document.unwritten_since(row_node.node, since),
                        )
                    })
                };
                if let Some((cached, earlier)) = known {
                    if cfg!(feature = "recheck") {
                        let reported = crate::css::moment_reports();
                        let fresh = build_row(y);
                        assert!(
                            *fresh == *cached.layout,
                            "a kept table row went stale: {:?}",
                            row_node.node
                        );
                        assert!(
                            !earlier || reported == crate::css::moment_reports(),
                            "a kept table row stands for one moment only: {:?}",
                            row_node.node
                        );
                    }
                    cached.layout
                } else {
                    let (reported, looked_up) =
                        (crate::css::moment_reports(), crate::svg::reference_reads());
                    let built = build_row(y);
                    let momentary =
                        rows[row_index].momentary || crate::css::moment_reports() != reported;
                    let refers = crate::svg::reference_reads() != looked_up;
                    let meta = row_metas[row_index].unwrap_or(TableRowMeta {
                        columns: 0,
                        all_border_max: [0.0; 4],
                        cell_border_tb: [0.0; 2],
                        has_rowspan: true,
                        has_hidden_border: false,
                    });
                    KEPT.with(|kept| {
                        let mut kept = kept.borrow_mut();
                        kept.worked = true;
                        keep_answer(
                            &mut kept.table_rows,
                            row_node.node,
                            Kept {
                                inputs: row_inputs,
                                answer: KeptTableRow {
                                    layout: built.clone(),
                                    meta,
                                },
                                pass,
                                used: works,
                                stamp,
                                momentary,
                                refers,
                            },
                        );
                    });
                    built
                }
            } else {
                build_row(y)
            };
            row_heights[row_index] = row_box.rect.height;
            built_rows[row_index] = Some(row_box);
            y += row_heights[row_index] + row_gaps.get(row_index).copied().unwrap_or(0.0);
            continue;
        }
        for index in row_start..row_end {
            let cell_x = table_x + column_x[cells[index].column];
            let laid = lay_out_cell(&cells[index], cell_x, y);
            let height = laid.as_ref().map_or(0.0, |layout| layout.rect.height);
            cells[index].layout = laid;
            if cells[index].rows == 1 {
                row_heights[row_index] = row_heights[row_index].max(height);
            } else {
                if spans_ending.is_empty() {
                    spans_ending = vec![Vec::new(); row_count];
                }
                let end_row = cells[index].row + cells[index].rows - 1;
                spans_ending[end_row].push(index);
            }
        }
        if !spans_ending.is_empty() && !spans_ending[row_index].is_empty() {
            spans_ending[row_index].sort_by_key(|index| cells[*index].rows);
            for &index in &spans_ending[row_index] {
                let cell = &cells[index];
                let height = cell
                    .layout
                    .as_ref()
                    .map_or(0.0, |layout| layout.rect.height);
                let range = cell.row..cell.row + cell.rows;
                let have = row_heights[range.clone()].iter().sum::<f32>() + gaps(range.clone());
                if height > have {
                    row_heights[row_index] += height - have;
                }
            }
        }
        y += row_heights[row_index] + row_gaps.get(row_index).copied().unwrap_or(0.0);
    }
    let rows_total =
        row_heights.iter().sum::<f32>() + top_edge_y + bottom_edge_y + gaps(0..row_count);
    // a taller specified table height grows its rows evenly
    if let Some(height) = effective_content_height
        && height > rows_total
        && row_count > 0
    {
        let extra = (height - rows_total) / row_count as f32;
        for row_height in &mut row_heights {
            *row_height += extra;
        }
        row_y.clear();
        y = grid_top + top_edge_y;
        for (row, height) in row_heights.iter().enumerate() {
            row_y.push(y);
            y += height + row_gaps.get(row).copied().unwrap_or(0.0);
        }
    }
    let grid_height = if row_count > 0 {
        y + bottom_edge_y - grid_top
    } else {
        0.0
    };
    let hy = if collapsed_grid.is_some() {
        let mut lines = Vec::with_capacity(row_count + 1);
        lines.push(grid_top);
        for row in 0..row_count {
            lines.push(row_y[row] + row_heights[row]);
        }
        lines
    } else {
        Vec::new()
    };

    // cells take their row span's height and place their content by vertical-align
    let mut cell_boxes: Vec<Vec<Rc<LayoutBox>>> = vec![Vec::new(); row_count];
    for cell in &mut cells {
        let Some(mut laid_out) = cell.layout.take() else {
            continue;
        };
        let height = row_heights[cell.row..cell.row + cell.rows]
            .iter()
            .sum::<f32>()
            + gaps(cell.row..cell.row + cell.rows);
        // the free space is measured from the content, which an explicit cell height leaves
        // at the top of a taller box
        let cell_padding = resolve_edges(cell.style.padding, span_width(cell), font_size);
        let content_top = laid_out.rect.y + laid_out.border.widths.top + cell_padding.top;
        let child_shift_y = laid_out.child_shift.1;
        let content_bottom = laid_out
            .children
            .iter()
            .map(|child| child.rect.bottom() + child_shift_y + child.margin.bottom)
            .chain(laid_out.text.iter().map(|run| run.y + run.font_size * 1.25))
            .fold(content_top, f32::max);
        let inner_bottom = laid_out.rect.y + height.max(laid_out.rect.height)
            - laid_out.border.widths.bottom
            - cell_padding.bottom;
        let free = inner_bottom - content_bottom;
        // a cell element displayed as a flex, grid or block box sits in an anonymous cell, so it
        // keeps its own height and lays out its own content, as in blink
        let own_cell = cell.style.display == Display::TableCell;
        let grow_height = own_cell && height > laid_out.rect.height;
        let vertical_shift = if own_cell && free > 0.01 {
            match cell.style.vertical_align {
                VerticalAlign::Middle => free / 2.0,
                VerticalAlign::Bottom => free,
                _ => 0.0,
            }
        } else {
            0.0
        };
        let target = (table_x + column_x[cell.column], row_y[cell.row]);
        let offset = (target.0 - laid_out.rect.x, target.1 - laid_out.rect.y);
        if grow_height || vertical_shift != 0.0 || offset != (0.0, 0.0) {
            let laid = Rc::make_mut(&mut laid_out);
            if grow_height {
                laid.rect.height = height;
            }
            if vertical_shift != 0.0 {
                if !laid.children.is_empty() {
                    laid.child_shift.1 += vertical_shift;
                    laid.has_child_shift = true;
                }
                for run in &mut laid.text {
                    run.y += vertical_shift;
                }
            }
            translate_layout_box(laid, offset.0, offset.1);
        }
        cell_boxes[cell.row].push(laid_out);
    }

    // rows and groups are boxes of their own, so their backgrounds paint under the cells
    let mut grouped_rows: Vec<Vec<Rc<LayoutBox>>> = (0..groups.len()).map(|_| Vec::new()).collect();
    for (index, (row, cells_here)) in rows.iter().zip(cell_boxes).enumerate() {
        if let Some(row_box) = built_rows[index].take() {
            grouped_rows[row.group].push(row_box);
            continue;
        }
        match row.node {
            Some((row_node, ref row_style)) => {
                let (box_top, box_height) = if let Some(ref grid) = collapsed_grid {
                    let top = if starts_at[index] > 0.0 || (index == 0 && grid.h_widths[0] > 0.0) {
                        hy[index]
                    } else {
                        row_y[index]
                    };
                    let bottom = if index + 1 < row_count && ends_at[index + 1] > 0.0 {
                        hy[index + 1] + grid.h_widths[index + 1]
                    } else if index + 1 == row_count {
                        hy[row_count] + grid.h_widths[row_count]
                    } else {
                        hy[index + 1]
                    };
                    (top, (bottom - top).max(0.0))
                } else {
                    (row_y[index], row_heights[index])
                };
                let mut row_box = section_box(row_node, row_style, box_top, box_height);
                row_box.children = cells_here;
                let flags = child_flags(&row_box.children);
                row_box.has_child_shift = flags.has_child_shift;
                row_box.has_sticky = row_box.position == Position::Sticky || flags.has_sticky;
                row_box.has_stacking_descendant = flags.has_stacking_descendant;
                row_box.has_backdrop_filter = flags.has_backdrop_filter;
                row_box.has_blend_descendant = flags.has_blend_descendant;
                row_box.has_blend_subtree = row_box.mix_blend_mode != crate::css::BlendMode::Normal
                    || flags.has_blend_subtree;
                row_box.has_auto_visibility = flags.has_auto_visibility;
                row_box.has_anchor_data |= flags.has_anchor_data;
                grouped_rows[row.group].push(Rc::new(row_box));
            }
            None => {
                grouped_rows[row.group].extend(cells_here);
            }
        }
    }
    for group in group_order {
        let contents = std::mem::take(&mut grouped_rows[group]);
        if contents.is_empty() {
            continue;
        }
        match groups[group].0 {
            Some((group_node, ref group_style)) => {
                let top = contents
                    .iter()
                    .map(|row| row.rect.y)
                    .fold(f32::INFINITY, f32::min);
                let bottom = contents
                    .iter()
                    .map(|row| row.rect.bottom())
                    .fold(f32::NEG_INFINITY, f32::max);
                let mut group_box = section_box(group_node, group_style, top, bottom - top);
                group_box.children = contents;
                let flags = child_flags(&group_box.children);
                group_box.has_child_shift = flags.has_child_shift;
                group_box.has_sticky = group_box.position == Position::Sticky || flags.has_sticky;
                group_box.has_stacking_descendant = flags.has_stacking_descendant;
                group_box.has_backdrop_filter = flags.has_backdrop_filter;
                group_box.has_blend_descendant = flags.has_blend_descendant;
                group_box.has_blend_subtree = group_box.mix_blend_mode
                    != crate::css::BlendMode::Normal
                    || flags.has_blend_subtree;
                group_box.has_auto_visibility = flags.has_auto_visibility;
                group_box.has_anchor_data |= flags.has_anchor_data;
                children.push(Rc::new(group_box));
            }
            None => children.extend(contents),
        }
    }
    if let Some(ref grid) = collapsed_grid {
        children.extend(collapsed_border_strips(
            node.node,
            grid,
            table_x,
            &vx,
            &hy,
            (font_size, style.cursor),
            box_opacity,
        ));
    }
    cursor_y = grid_top + grid_height;
    if style.caption_bottom {
        for caption in &captions {
            if let Some(laid_out) = caption_box(caption, cursor_y) {
                cursor_y = laid_out.rect.bottom() + laid_out.margin.bottom;
                children.push(laid_out);
            }
        }
    }

    // an auto-width table shrinks to its columns, and auto margins center what is left
    let final_content_height = effective_content_height
        .unwrap_or(0.0)
        .max(cursor_y - table_y_origin);
    let table_border = if use_collapsed_grid {
        ResolvedEdges::default()
    } else {
        border
    };
    let rect = Rect {
        x: rect.x + margin_shift,
        width: table_width + padding.left + padding.right + table_border.left + table_border.right,
        height: final_content_height
            + padding.top
            + padding.bottom
            + table_border.top
            + table_border.bottom,
        ..rect
    };
    let flags = child_flags(&children);
    let has_child_shift = flags.has_child_shift;
    let has_sticky = style.position == Position::Sticky || flags.has_sticky;
    let has_stacking_descendant = flags.has_stacking_descendant;
    let filters = crate::filter::Filters::of(style, font_size);
    let has_backdrop_filter = !filters.backdrop.is_empty() || flags.has_backdrop_filter;
    let has_blend_descendant = flags.has_blend_descendant;
    let has_blend_subtree =
        style.mix_blend_mode != crate::css::BlendMode::Normal || flags.has_blend_subtree;
    let has_auto_visibility =
        style.content_visibility == ContentVisibility::Auto || flags.has_auto_visibility;
    let has_anchor_data = style.anchor.is_some() || flags.has_anchor_data;
    let mut layout = LayoutBox {
        node: node.node,
        tag: node.name().to_string(),
        rect,
        background: style.background,
        backgrounds: style.layers(),
        masks: style.mask_layers(),
        background_clip_text: style.background_clip_text,
        object_fit: style.object_fit,
        object_position: style.object_position.map(Box::new),
        top_layer: false,
        transform: None,
        backface_hidden: style.backface_hidden,
        preserve_3d: preserves_3d(style, box_opacity),
        clip_path: None,
        radii: resolve_corner_radii(style.border_radius, rect.width, rect.height, font_size),
        opacity: box_opacity,
        mix_blend_mode: style.mix_blend_mode,
        shadows: resolve_shadows(style.shadows, content_width, font_size),
        filters,
        border: if use_collapsed_grid {
            BoxBorder::NONE
        } else {
            BoxBorder::of(style)
        },
        outline: box_outline(style),
        text: Vec::new(),
        control_value: None,
        control_selection: None,
        control_focused: false,
        control_text_origin: None,
        children,
        position: style.position,
        visual_offset: (0.0, 0.0),
        z_index: positioned_z_index(style),
        creates_stacking_context: creates_stacking_context(style) || box_opacity < 1.0,
        sticky_inset: (style.position == Position::Sticky).then(|| Box::new(style.inset)),
        font_size,
        overflow: style.overflow,
        overflow_axes: style.overflow_axes(),
        visible: style.visibility == Visibility::Visible,
        pointer_events: style.pointer_events,
        selectable: style.selectable,
        cursor: style.cursor,
        floated: false,
        inline: false,
        control: None,
        selection: None,
        selection_color: None,
        scroll_content: Size::default(),
        scroll_offset: (0.0, 0.0),
        svg: None,
        stable_gutter: style.scrollbar_gutter,
        flow_meta: BoxFlowMeta::None,
        scrollbar: scrollbar_for(
            stylesheet,
            (node.document, node.node),
            style,
            font_size,
            style_state,
        ),
        margin,
        child_shift: (0.0, 0.0),
        has_child_shift,
        has_sticky,
        has_stacking_descendant,
        has_backdrop_filter,
        has_blend_descendant,
        has_blend_subtree,
        has_auto_visibility,
        has_anchor_data,
    };
    if mode != LayoutMode::Flow {
        position_layout_box(
            &mut layout,
            style,
            mode,
            if mode == LayoutMode::Fixed {
                viewport_block(viewport)
            } else {
                inherited_containing_block
            },
            font_size,
        );
    }
    apply_relative_offset(&mut layout, style, inherited_containing_block, font_size);
    apply_transform(&mut layout, style, font_size);
    let positioned_block = padding_block(&layout);
    append_positioned_to(
        &mut layout,
        positioned,
        PositionedLayoutContext {
            containing_block: if style.position == Position::Static
                && style.content_visibility == ContentVisibility::Visible
                && !style.transform_style_3d
                && style.perspective.is_none()
            {
                inherited_containing_block
            } else {
                positioned_block
            },
            viewport: viewport_block(viewport),
            viewport_size: viewport,
            parent: child_parent,
            stylesheet,
            style_state,
            track_viewport,
        },
    );
    apply_perspective(&mut layout, style, font_size);
    finalize_scroll(&mut layout, padding, style_state);
    layout
}

// what an element draws as a form control
#[derive(Clone, Debug, PartialEq)]
enum ControlType {
    Text,
    Textarea,
    // a push button input, with its label
    Button(String),
    Checkbox,
    Radio,
    Range,
    File,
    Select(String),
    Progress,
    Meter,
}

fn input_type(element: &Element) -> String {
    element.attr("type").map_or_else(
        || "text".to_string(),
        |kind| kind.trim().to_ascii_lowercase(),
    )
}

fn control_type(node: Subject<'_>, style_state: &StyleState) -> Option<ControlType> {
    let element = node.element()?;
    Some(match element.name.as_str() {
        "textarea" => ControlType::Textarea,
        "progress" => ControlType::Progress,
        "meter" => ControlType::Meter,
        "select" => ControlType::Select(select_label(node, style_state)),
        "input" => match input_type(element).as_str() {
            "checkbox" => ControlType::Checkbox,
            "radio" => ControlType::Radio,
            "range" => ControlType::Range,
            "file" => ControlType::File,
            "color" | "image" | "hidden" => return None,
            kind @ ("button" | "submit" | "reset") => {
                ControlType::Button(element.attr("value").map_or_else(
                    || match kind {
                        "submit" => "Submit".to_string(),
                        "reset" => "Reset".to_string(),
                        _ => String::new(),
                    },
                    str::to_string,
                ))
            }
            _ => ControlType::Text,
        },
        _ => return None,
    })
}

// a closed select shows its selected option, or its first when none is
fn select_label(node: Subject<'_>, style_state: &StyleState) -> String {
    let document = node.document;
    let options = document
        .descendants(node.node)
        .filter(|descendant| {
            document
                .element(*descendant)
                .is_some_and(|element| element.name == "option")
        })
        .collect::<Vec<_>>();
    let chosen = options
        .iter()
        .find(|option| {
            document
                .element(**option)
                .is_some_and(|element| style_state.is_checked(element, **option))
        })
        .or(options.first());
    chosen.map_or_else(String::new, |option| {
        let element = document.element(*option);
        element
            .and_then(|element| element.attr("label"))
            .map_or_else(
                || {
                    document
                        .text_content(*option)
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                },
                str::to_string,
            )
    })
}

const FILE_BUTTON_LABEL: &str = "Choose File";
const FILE_EMPTY_LABEL: &str = "No file chosen";

// the content size a control takes when its width or height is auto: text fields from their
// size, cols and rows attributes, buttons and selects from their labels
fn control_content_size(
    node: Subject<'_>,
    style: &Style,
    font_size: f32,
    style_state: &StyleState,
) -> (Option<f32>, Option<f32>) {
    let Some(control) = control_type(node, style_state) else {
        return (None, None);
    };
    let line_height = used_line_height(style, font_size);
    let element = node.element();
    let measure = |text: &str| {
        measure_text(
            text,
            style.font_family,
            font_size,
            font_style(style, font_size),
            0.0,
        )
    };
    let attribute = |name: &str, default: f32| {
        element
            .and_then(|element| element.attr(name))
            .and_then(|value| value.trim().parse::<f32>().ok())
            .filter(|value| *value > 0.0)
            .unwrap_or(default)
    };
    let character = measure("0").max(1.0);
    match control {
        ControlType::Text => (Some(attribute("size", 20.0) * character), Some(line_height)),
        ControlType::Textarea => (
            Some(attribute("cols", 20.0) * character),
            Some(attribute("rows", 2.0) * line_height),
        ),
        ControlType::Button(label) => (Some(measure(&label)), Some(line_height)),
        ControlType::Select(_) => {
            let document = node.document;
            let widest = document
                .descendants(node.node)
                .filter(|descendant| {
                    document
                        .element(*descendant)
                        .is_some_and(|element| element.name == "option")
                })
                .map(|option| measure(document.text_content(option).trim()))
                .fold(0.0, f32::max);
            // chromium rounds the widest option up to a whole device pixel
            let scale = crate::font::device_scale();
            (Some((widest * scale).ceil() / scale), Some(line_height))
        }
        ControlType::File => (
            Some(file_button_width(&measure) + font_size * 0.4 + measure(FILE_EMPTY_LABEL)),
            Some(line_height + 4.0),
        ),
        _ => (None, None),
    }
}

fn file_button_width(measure: &dyn Fn(&str) -> f32) -> f32 {
    measure(FILE_BUTTON_LABEL) + 14.0
}

// the text a button-like control shows inside its box
fn control_label(control: &ControlType) -> Option<String> {
    match control {
        ControlType::Button(label) | ControlType::Select(label) if !label.is_empty() => {
            Some(label.clone())
        }
        ControlType::File => Some(format!("{FILE_BUTTON_LABEL}  {FILE_EMPTY_LABEL}")),
        _ => None,
    }
}

fn number_attribute(element: &Element, name: &str) -> Option<f32> {
    element
        .attr(name)
        .and_then(|value| value.trim().parse::<f32>().ok())
        .filter(|value| value.is_finite())
}

// what paint draws on top of a control's box
fn control_paint(
    node: Subject<'_>,
    style: &Style,
    style_state: &StyleState,
    font_size: f32,
) -> Option<ControlPaint> {
    let control = control_type(node, style_state)?;
    if style.appearance_none && !matches!(control, ControlType::Range) {
        return None;
    }
    let element = node.element()?;
    let accent = style.accent_color.unwrap_or(Color::opaque(0, 117, 255));
    let mark = text_color(style);
    Some(match control {
        ControlType::Checkbox => ControlPaint::Checkbox {
            checked: style_state.is_checked(element, node.node),
            indeterminate: style_state.indeterminate.contains(&node.node),
            accent,
        },
        ControlType::Radio => ControlPaint::Radio {
            checked: style_state.is_checked(element, node.node),
            accent,
        },
        ControlType::Select(_) => ControlPaint::Select { color: mark },
        ControlType::Range => {
            let bounds = RangeBounds::of(element);
            let value = bounds.sanitize(
                style_state
                    .control_values
                    .get(&node.node)
                    .map(String::as_str)
                    .or_else(|| element.attr("value")),
            );
            ControlPaint::Range {
                fraction: bounds.fraction(value) as f32,
                accent,
                disabled: style_state.is_disabled(element, node.node),
                styled: style.appearance_none,
                travel: (0.0, 0.0),
                thumb: 0.0,
            }
        }
        ControlType::Progress => {
            let maximum = number_attribute(element, "max")
                .filter(|max| *max > 0.0)
                .unwrap_or(1.0);
            let fraction =
                number_attribute(element, "value").map(|value| (value / maximum).clamp(0.0, 1.0));
            ControlPaint::Progress { fraction, accent }
        }
        ControlType::Meter => {
            let minimum = number_attribute(element, "min").unwrap_or(0.0);
            let maximum = number_attribute(element, "max").unwrap_or(1.0).max(minimum);
            let value = number_attribute(element, "value")
                .unwrap_or(minimum)
                .clamp(minimum, maximum);
            let low = number_attribute(element, "low").unwrap_or(minimum);
            let high = number_attribute(element, "high").unwrap_or(maximum);
            // values past the low or high marks read as a warning
            let color = if value < low || value > high {
                Color::opaque(255, 185, 0)
            } else {
                Color::opaque(16, 124, 16)
            };
            let fraction = if maximum > minimum {
                (value - minimum) / (maximum - minimum)
            } else {
                0.0
            };
            ControlPaint::Meter { fraction, color }
        }
        ControlType::File => {
            let width = file_button_width(&|text: &str| {
                measure_text(text, style.font_family, font_size, FontStyle::NORMAL, 0.0)
            });
            ControlPaint::FileButton { width }
        }
        _ => return None,
    })
}

struct MaxContentInput<'a> {
    node: Subject<'a>,
    stylesheet: &'a Stylesheet,
    style_state: &'a StyleState,
    parent: ParentStyle,
    containing_width: f32,
    // false measures what the content needs, ignoring the element's own width
    own_width: bool,
    // whether containing_width is the box's own containing block; inside another box's
    // measurement it is not, and a percentage width there is cyclic and counts as auto
    definite: bool,
    pre_style: Option<(Rc<Style>, bool)>,
}

// the widest the element can be before wrapping, used for auto grid tracks
fn max_content_width(input: MaxContentInput<'_>) -> f32 {
    intrinsic_width(input, false)
}

// what an intrinsic width was measured under, beyond the element and which width it was
#[derive(Clone, PartialEq)]
struct IntrinsicInputs {
    containing_width: u32,
    definite: bool,
    font_size: u32,
    weight: FontWeight,
    text: SharedText,
    zero_font: (crate::font::FontStack, crate::font::FontStyle),
    environment: crate::css::LayoutEnvironment,
}

type IntrinsicKey = (NodeId, Option<PseudoElement>, bool, bool);

// an element's outer width at its widest (max-content) or its narrowest (min-content); nested
// flex and grid containers ask for the same widths many times over
fn intrinsic_width(input: MaxContentInput<'_>, minimum: bool) -> f32 {
    let key = (
        input.node.node,
        input.node.generated.map(|(pseudo, _)| pseudo),
        minimum,
        input.own_width,
    );
    let inputs = IntrinsicInputs {
        containing_width: input.containing_width.to_bits(),
        definite: input.definite,
        font_size: input.parent.font_size.to_bits(),
        weight: input.parent.weight,
        text: input.parent.text.clone(),
        zero_font: crate::css::zero_font(),
        environment: crate::css::layout_environment(),
    };
    let Some((pass, stamp, works)) = KEPT.with(|kept| {
        let kept = kept.borrow();
        kept.pass.map(|(pass, stamp)| (pass, stamp, kept.works))
    }) else {
        return measure_intrinsic_width(input, minimum);
    };
    let (document, node) = (input.node.document, input.node.node);
    // a subtree with no percentage in it measures the same within any width, so its answer
    // is kept for every width at once
    let anywhere = IntrinsicInputs {
        containing_width: u32::MAX,
        definite: false,
        ..inputs.clone()
    };
    let known = KEPT.with(|kept| {
        let widths = &mut kept.borrow_mut().widths;
        let stands = |since| document.unwritten_since(node, since);
        kept_answer(widths, (&key, &inputs), (pass, works), stands)
            .or_else(|| kept_answer(widths, (&key, &anywhere), (pass, works), stands))
    });
    if let Some(((width, reads), earlier)) = known {
        if reads {
            PERCENT_READS.with(|reads| reads.set(reads.get() + 1));
        }
        if cfg!(feature = "recheck") {
            let reported = crate::css::moment_reports();
            let mut fresh_input = input;
            fresh_input.pre_style = None;
            let fresh = measure_intrinsic_width(fresh_input, minimum);
            assert!(fresh == width, "a kept width went stale: {node:?}");
            assert!(
                !earlier || reported == crate::css::moment_reports(),
                "a kept width stands for one moment only: {node:?}"
            );
        }
        return width;
    }
    let (reported, looked_up) = (crate::css::moment_reports(), crate::svg::reference_reads());
    let style_momentary = input.pre_style.as_ref().is_some_and(|(_, m)| *m);
    let percents = PERCENT_READS.with(std::cell::Cell::get);
    let width = measure_intrinsic_width(input, minimum);
    let momentary = style_momentary || crate::css::moment_reports() != reported;
    let refers = crate::svg::reference_reads() != looked_up;
    let reads = PERCENT_READS.with(std::cell::Cell::get) != percents;
    KEPT.with(|kept| {
        let mut kept = kept.borrow_mut();
        kept.worked = true;
        keep_answer(
            &mut kept.widths,
            key,
            Kept {
                inputs: if reads { inputs } else { anywhere },
                answer: (width, reads),
                pass,
                used: works,
                stamp,
                momentary,
                refers,
            },
        );
    });
    width
}

thread_local! {
    // how many measurements so far read the width they were measured within, through a
    // percentage margin, padding or width
    static PERCENT_READS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

fn measure_intrinsic_width(input: MaxContentInput<'_>, minimum: bool) -> f32 {
    let _profile = crate::profile::scope("layout: intrinsic width");
    let MaxContentInput {
        node,
        stylesheet,
        style_state,
        parent,
        containing_width,
        own_width,
        definite,
        pre_style,
    } = input;
    let style = pre_style
        .map(|(style, _)| style)
        .unwrap_or_else(|| stylesheet.style_for_rc(node.style_context(&parent, style_state)));
    if style.display == Display::None {
        return 0.0;
    }
    // a box sized to its widest or its narrowest content is that wide whichever is asked for
    let minimum = match style.content_size[0] {
        ContentSize::Max if own_width => false,
        ContentSize::Min if own_width => true,
        _ => minimum,
    };
    let font_size = style
        .font_size
        .resolve(parent.font_size, parent.font_size)
        .unwrap_or(parent.font_size)
        .max(0.0);
    let _zero_font = crate::css::use_zero_font(style.font_family, font_style(&style, font_size));
    let edges = [style.margin, style.padding];
    if edges
        .iter()
        .flat_map(|edges| [edges.top, edges.right, edges.bottom, edges.left])
        .chain([style.width, style.min_width, style.max_width])
        .any(Length::has_percent)
    {
        PERCENT_READS.with(|reads| reads.set(reads.get() + 1));
    }
    let margin = resolve_edges(style.margin, containing_width, font_size);
    let padding = resolve_edges(style.padding, containing_width, font_size);
    let extras = margin.left
        + margin.right
        + padding.left
        + padding.right
        + style.border[1].used_width()
        + style.border[3].used_width();
    // a border-box width already holds the padding and border
    let inner =
        padding.left + padding.right + style.border[1].used_width() + style.border[3].used_width();
    let content_box = |width: f32| {
        if style.box_sizing == crate::css::BoxSizing::BorderBox {
            (width - inner).max(0.0)
        } else {
            width
        }
    };
    let sized = |length: Length| {
        (definite || !length.has_percent())
            .then(|| length.resolve(containing_width, font_size))
            .flatten()
    };
    let bounds = (
        sized(style.min_width).map_or(0.0, content_box),
        sized(style.max_width).map_or(f32::INFINITY, content_box),
    );
    let bounded = |width: f32| {
        if own_width {
            width.min(bounds.1).max(bounds.0)
        } else {
            width
        }
    };
    if own_width && let Some(width) = sized(style.width) {
        return extras + bounded(content_box(width).max(0.0));
    }
    if style.content_visibility == ContentVisibility::Hidden {
        let intrinsic = resolve_contain_intrinsic(&style, 0, node.document, node.own(), font_size)
            .unwrap_or(0.0);
        return extras + bounded(intrinsic);
    }
    if let (Some(width), _) = control_content_size(node, &style, font_size, style_state) {
        return extras + width;
    }
    if style.writing_mode.is_vertical() {
        let block = ContainingBlock {
            x: 0.0,
            y: 0.0,
            width: containing_width,
            height: 600.0,
        };
        if let Some(measured) = layout_element_rc(ElementLayoutInput {
            node,
            containing_x: 0.0,
            containing_y: 0.0,
            containing_width,
            containing_height: None,
            size_override: (None, None),
            floats: None,
            list_ordinal: 1,
            parent: parent.clone(),
            context: LayoutContext {
                viewport: Size {
                    width: containing_width.max(1.0),
                    height: 600.0,
                },
                containing_block: block,
                mode: LayoutMode::Flow,
                stylesheet,
                style_state,
                track_viewport: false,
            },
            pre_style: None,
        }) {
            return margin.left + margin.right + measured.rect.width;
        }
    }
    if node.generated.is_none()
        && !node.document.has_shadow_roots()
        && node.document.children(node.node).is_empty()
        && !matches!(style.display, Display::Grid | Display::InlineGrid)
    {
        return extras + bounded(0.0);
    }
    // a row of flex items, or of table cells, sits side by side as inline content does
    let row_flex = (matches!(style.display, Display::Flex | Display::InlineFlex)
        && style.flex_direction.is_row())
        || style.display == Display::TableRow;
    let nowrap_row = (row_flex && style.flex_wrap == crate::css::FlexWrap::NoWrap)
        || style.display == Display::TableRow;
    let letter_spacing = style
        .letter_spacing
        .resolve(font_size, font_size)
        .unwrap_or(0.0);
    let font = font_style(&style, font_size);
    let child_parent = parent.child(&style, font_size, 1.0);
    let mut inline = 0.0_f32;
    let mut widest_block = 0.0_f32;
    let text = *child_parent.text;
    // flex and grid containers drop the spaces around their items
    let keeps_spaces = !matches!(
        style.display,
        Display::Flex | Display::InlineFlex | Display::Grid | Display::InlineGrid
    ) && !row_flex
        && !matches!(
            text.space_collapse,
            SpaceCollapse::Preserve | SpaceCollapse::BreakSpaces
        );
    let children = node.children(
        &NO_GENERATED_CONTENT,
        stylesheet,
        &child_parent,
        style_state,
    );
    // a grid with columns of its own is as wide as they are: each the length it names, or
    // the widest of the items that land in it, taken in turn
    let columns = style.grid_template_columns.list();
    if matches!(style.display, Display::Grid | Display::InlineGrid)
        && columns.repeat.is_none()
        && !columns.tracks.is_empty()
    {
        let breadth = |track: &crate::grid::TrackSize| if minimum { track.min } else { track.max };
        let mut widths = vec![0.0_f32; columns.tracks.len()];
        let mut placed = 0;
        for child in &children {
            let Child::Element(child) = *child else {
                continue;
            };
            let before_style = crate::css::moment_reports();
            let child_style =
                stylesheet.style_for_rc(child.style_context(&child_parent, style_state));
            let child_momentary = crate::css::moment_reports() != before_style;
            if child_style.display == Display::None || child_style.position.is_out_of_flow() {
                continue;
            }
            let column = placed % widths.len();
            placed += 1;
            if matches!(
                breadth(&columns.tracks[column]),
                crate::grid::Breadth::Length(_)
            ) {
                continue;
            }
            let width = intrinsic_width(
                MaxContentInput {
                    node: child,
                    stylesheet,
                    style_state,
                    parent: child_parent.clone(),
                    containing_width,
                    own_width: true,
                    definite: false,
                    pre_style: Some((child_style, child_momentary)),
                },
                minimum,
            );
            widths[column] = widths[column].max(width);
        }
        let gap = style.gap.resolve(0.0, font_size).unwrap_or(0.0).max(0.0);
        let total = columns
            .tracks
            .iter()
            .zip(&widths)
            .map(|(track, width)| match breadth(track) {
                crate::grid::Breadth::Length(length) => {
                    length.resolve(0.0, font_size).unwrap_or(0.0).max(0.0)
                }
                _ => *width,
            })
            .sum::<f32>()
            + gap * (widths.len() - 1) as f32;
        return extras + bounded(total);
    }
    let mut joined = String::new();
    let mut after_element = false;
    let mut flex_items = 0_usize;
    for (index, child) in children.iter().enumerate() {
        match *child {
            Child::Text(_, value) => {
                // adjacent text nodes read as one, so spaces at their seams survive collapsing
                let next_is_text = matches!(children.get(index + 1), Some(Child::Text(..)));
                let raw_text = if next_is_text || !joined.is_empty() {
                    joined.push_str(value);
                    if next_is_text {
                        continue;
                    }
                    std::borrow::Cow::Owned(std::mem::take(&mut joined))
                } else {
                    std::borrow::Cow::Borrowed(value)
                };
                let value = style.text_transform.apply(&raw_text);
                let measure = |text: &str| {
                    measure_text(text, style.font_family, font_size, font, letter_spacing)
                };
                let (narrowest, widest) = text_extents(&value, &text, &measure);
                // a run of text in a flex row is an item of its own, with gaps beside it
                let item =
                    row_flex && style.display != Display::TableRow && !value.trim().is_empty();
                if item && (nowrap_row || !minimum) {
                    flex_items += 1;
                }
                if minimum && item && nowrap_row {
                    inline += narrowest;
                } else if minimum {
                    widest_block = widest_block.max(narrowest);
                } else {
                    // a collapsed space beside an element still takes its width on the line
                    let edges = [
                        after_element && value.starts_with(|c: char| c.is_ascii_whitespace()),
                        index + 1 < children.len()
                            && value.ends_with(|c: char| c.is_ascii_whitespace()),
                    ];
                    let spaces = match edges.iter().filter(|edge| **edge).count() {
                        _ if !keeps_spaces => 0,
                        2 if value.trim_ascii().is_empty() => 1,
                        count => count,
                    };
                    inline += widest;
                    if spaces > 0 {
                        inline += spaces as f32 * measure(" ");
                    }
                }
            }
            Child::Element(child) => {
                // a box taken out of the flow adds nothing to the width of what holds it
                let before_style = crate::css::moment_reports();
                let child_style =
                    stylesheet.style_for_rc(child.style_context(&child_parent, style_state));
                let child_momentary = crate::css::moment_reports() != before_style;
                if child_style.position.is_out_of_flow() {
                    continue;
                }
                let child_display = child_style.display;
                after_element = true;
                let width = intrinsic_width(
                    MaxContentInput {
                        node: child,
                        stylesheet,
                        style_state,
                        parent: child_parent.clone(),
                        containing_width,
                        own_width: true,
                        definite: false,
                        pre_style: Some((child_style, child_momentary)),
                    },
                    minimum,
                );
                let side_by_side = if minimum {
                    nowrap_row
                } else {
                    // a flex column or a grid makes blocks of its inline children, which stack
                    row_flex
                        || (!matches!(
                            style.display,
                            Display::Flex
                                | Display::InlineFlex
                                | Display::Grid
                                | Display::InlineGrid
                        ) && matches!(
                            child_display,
                            Display::Inline
                                | Display::InlineBlock
                                | Display::InlineFlex
                                | Display::InlineGrid
                        ))
                };
                if side_by_side {
                    inline += width;
                } else {
                    widest_block = widest_block.max(width);
                }
                // a space that ends an inline child's text, or starts it after a sibling that
                // did not end in one, keeps its width between the two
                if !minimum && keeps_spaces && child_display == Display::Inline {
                    let words = |at: usize| match children.get(at) {
                        Some(Child::Element(other)) if other.generated.is_none() => {
                            Some(other.document.text_content(other.node))
                        }
                        _ => None,
                    };
                    let spaced = |text: &Option<String>, end: bool| {
                        text.as_deref().is_some_and(|text| {
                            let edge = if end {
                                text.chars().next_back()
                            } else {
                                text.chars().next()
                            };
                            !text.trim_ascii().is_empty()
                                && edge.is_some_and(|c| c.is_ascii_whitespace())
                        })
                    };
                    let own = words(index);
                    let has_next_elem = matches!(
                        children.get(index + 1),
                        Some(Child::Element(other)) if other.generated.is_none()
                    );
                    let after = has_next_elem && spaced(&own, true);
                    let ahead = if spaced(&own, false) {
                        let before = index.checked_sub(1).and_then(words);
                        before.is_some() && !spaced(&before, true)
                    } else {
                        false
                    };
                    let count = usize::from(after) + usize::from(ahead);
                    if count > 0 {
                        let space =
                            measure_text(" ", style.font_family, font_size, font, letter_spacing);
                        inline += count as f32 * space;
                    }
                }
                if side_by_side && row_flex && child_display != Display::None {
                    flex_items += 1;
                }
            }
        }
    }
    if style.display != Display::TableRow && flex_items > 1 {
        let gap = style.gap.resolve(0.0, font_size).unwrap_or(0.0).max(0.0);
        inline += gap * (flex_items - 1) as f32;
    }
    extras + bounded(inline.max(widest_block))
}

// one axis of the explicit grid, with auto repeats expanded
struct ExplicitTracks {
    tracks: Vec<TrackSize>,
    // tracks an auto-fit repeat made, which collapse when no item lands in them
    fit: Vec<bool>,
    names: Vec<(usize, String)>,
}

impl ExplicitTracks {
    // grid-template-areas can make the explicit grid larger than its track list
    fn pad_to(&mut self, count: usize, implicit: &[TrackSize]) {
        while self.tracks.len() < count {
            let index = self.tracks.len();
            self.tracks.push(implicit[index % implicit.len()]);
            self.fit.push(false);
        }
    }

    // every track of the grid, with implicit ones before and after the explicit grid
    fn all_tracks(&self, count: usize, shift: usize, implicit: &[TrackSize]) -> Vec<TrackSize> {
        let cycle = implicit.len();
        (0..count)
            .map(|track| {
                if track < shift {
                    implicit[(cycle - (shift - track) % cycle) % cycle]
                } else if let Some(size) = self.tracks.get(track - shift) {
                    *size
                } else {
                    implicit[(track - shift - self.tracks.len()) % cycle]
                }
            })
            .collect()
    }
}

fn fixed_breadth(length: Length, basis: Option<f32>, font_size: f32) -> Option<f32> {
    if length.has_percent() && basis.is_none() {
        return None;
    }
    length
        .resolve(basis.unwrap_or(0.0), font_size)
        .map(|size| size.max(0.0))
}

fn explicit_grid_tracks(
    list: &TrackList,
    available: Option<f32>,
    gap: f32,
    font_size: f32,
) -> ExplicitTracks {
    let Some(repeat) = &list.repeat else {
        return ExplicitTracks {
            tracks: list.tracks.clone(),
            fit: vec![false; list.tracks.len()],
            names: list.names.clone(),
        };
    };
    // a repeated track counts at its fixed maximum, or else its fixed minimum
    let fixed = |size: &TrackSize| {
        let pick = |breadth: Breadth| match breadth {
            Breadth::Length(length) => fixed_breadth(length, available, font_size),
            _ => None,
        };
        pick(size.max).or_else(|| pick(size.min))
    };
    let repeated = repeat.tracks.iter().map(fixed).collect::<Option<Vec<_>>>();
    let count = match (available, repeated) {
        (Some(available), Some(repeated)) => {
            let others = list
                .tracks
                .iter()
                .map(|size| fixed(size).unwrap_or(0.0))
                .sum::<f32>()
                + gap * list.tracks.len() as f32
                - gap;
            let per = repeated.iter().sum::<f32>() + gap * repeated.len() as f32;
            if per > 0.0 {
                ((available - others) / per).floor().clamp(1.0, 10_000.0) as usize
            } else {
                1
            }
        }
        _ => 1,
    };
    let added = repeat.tracks.len() * count;
    let mut tracks = Vec::with_capacity(list.tracks.len() + added);
    tracks.extend_from_slice(&list.tracks[..repeat.at]);
    for _ in 0..count {
        tracks.extend_from_slice(&repeat.tracks);
    }
    tracks.extend_from_slice(&list.tracks[repeat.at..]);
    let mut fit = vec![false; tracks.len()];
    fit[repeat.at..repeat.at + added].fill(repeat.fit);
    let names = list
        .names
        .iter()
        .map(|(line, name)| {
            let line = if *line > repeat.at {
                line + added - repeat.tracks.len()
            } else {
                *line
            };
            (line, name.clone())
        })
        .collect();
    ExplicitTracks { tracks, fit, names }
}

fn implicit_track_sizes(tracks: Tracks) -> Vec<TrackSize> {
    let list = tracks.list();
    if list.tracks.is_empty() {
        vec![TrackSize::AUTO]
    } else {
        list.tracks.clone()
    }
}

// the line an item names: the nth line called name, or name-start or name-end from an area,
// counting into the implicit grid past the named lines that exist
fn find_named_line(lines: &ExplicitTracks, name: &str, suffix: &str, nth: i32) -> i32 {
    let matching = |candidate: &str| {
        let mut found = lines
            .names
            .iter()
            .filter(|(_, line_name)| line_name == candidate)
            .map(|(line, _)| *line as i32)
            .collect::<Vec<_>>();
        found.sort_unstable();
        found.dedup();
        found
    };
    let mut found = matching(name);
    if found.is_empty() {
        found = matching(&format!("{name}-{suffix}"));
    }
    let count = found.len() as i32;
    if nth > 0 {
        if nth <= count {
            found[nth as usize - 1]
        } else {
            lines.tracks.len() as i32 + nth - count
        }
    } else if -nth <= count {
        found[(count + nth) as usize]
    } else {
        nth + count
    }
}

// one axis of an item's placement as a start line, or none for auto placement, and a span
fn resolve_grid_placement(
    placement: GridPlacement,
    lines: &ExplicitTracks,
) -> (Option<i32>, usize) {
    const LIMIT: i32 = 1_000;
    let line = |side: GridLine, suffix: &str| {
        match side {
            GridLine::Line(number) if number > 0 => Some(number - 1),
            GridLine::Line(number) => Some(lines.tracks.len() as i32 + 1 + number),
            GridLine::Named(name, nth) => Some(find_named_line(
                lines,
                &crate::grid::name(name),
                suffix,
                nth,
            )),
            _ => None,
        }
        .map(|line| line.clamp(-LIMIT, LIMIT))
    };
    let span = |side: GridLine| match side {
        GridLine::Span(span) => span.min(LIMIT as u32) as usize,
        _ => 1,
    };
    match (line(placement.start, "start"), line(placement.end, "end")) {
        (Some(start), Some(end)) => {
            let (start, end) = (start.min(end), start.max(end));
            (Some(start), (end - start).max(1) as usize)
        }
        (Some(start), None) => (Some(start), span(placement.end)),
        (None, Some(end)) => {
            let span = span(placement.start);
            (Some(end - span as i32), span)
        }
        (None, None) => match placement.start {
            GridLine::Span(_) => (None, span(placement.start)),
            _ => (None, span(placement.end)),
        },
    }
}

fn grid_cells_free(
    occupied: &[Vec<bool>],
    (major, major_span): (usize, usize),
    (minor, minor_span): (usize, usize),
) -> bool {
    occupied.iter().skip(major).take(major_span).all(|cells| {
        cells
            .iter()
            .skip(minor)
            .take(minor_span)
            .all(|taken| !taken)
    })
}

fn occupy_grid_cells(
    occupied: &mut Vec<Vec<bool>>,
    (major, major_span): (usize, usize),
    (minor, minor_span): (usize, usize),
) {
    if occupied.len() < major + major_span {
        occupied.resize(major + major_span, Vec::new());
    }
    for cells in &mut occupied[major..major + major_span] {
        if cells.len() < minor + minor_span {
            cells.resize(minor + minor_span, false);
        }
        cells[minor..minor + minor_span].fill(true);
    }
}

// places items in grid order: definite areas, then items locked to a row (or column), then the
// rest by the auto-placement cursor; returns each area as (start, span) for columns then rows,
// the track count on each axis, and how many implicit tracks come before the explicit grid
type GridArea = [(usize, usize); 2];

fn place_grid_items(
    placements: &[[(Option<i32>, usize); 2]],
    explicit: [usize; 2],
    column_flow: bool,
    dense: bool,
    clamped: [bool; 2],
) -> (Vec<GridArea>, [usize; 2], [usize; 2]) {
    let shift = [0, 1].map(|axis| {
        if clamped[axis] {
            0
        } else {
            placements
                .iter()
                .filter_map(|placement| placement[axis].0)
                .min()
                .unwrap_or(0)
                .min(0)
                .unsigned_abs() as usize
        }
    });
    let at = |placement: &[(Option<i32>, usize); 2], axis: usize| {
        placement[axis]
            .0
            .map(|start| (start + shift[axis] as i32).max(0) as usize)
    };
    let (major, minor) = if column_flow { (0, 1) } else { (1, 0) };
    let mut minor_count = explicit[minor] + shift[minor];
    if !clamped[minor] {
        for placement in placements {
            let span = placement[minor].1;
            minor_count = minor_count.max(at(placement, minor).map_or(span, |start| start + span));
        }
    } else {
        minor_count = minor_count.max(1);
    }
    let major_limit = if clamped[major] {
        Some(explicit[major].max(1))
    } else {
        None
    };
    let mut areas = vec![[(0, 1); 2]; placements.len()];
    let mut occupied: Vec<Vec<bool>> = Vec::new();
    let mut place =
        |index: usize, major_start: usize, minor_start: usize, occupied: &mut Vec<Vec<bool>>| {
            let placement = &placements[index];
            areas[index][major] = (major_start, placement[major].1);
            areas[index][minor] = (minor_start, placement[minor].1);
            occupy_grid_cells(
                occupied,
                (major_start, placement[major].1),
                (minor_start, placement[minor].1),
            );
        };
    for (index, placement) in placements.iter().enumerate() {
        if let (Some(major_start), Some(minor_start)) = (at(placement, major), at(placement, minor))
        {
            place(index, major_start, minor_start, &mut occupied);
        }
    }
    let mut line_cursors: HashMap<usize, usize> = HashMap::default();
    for (index, placement) in placements.iter().enumerate() {
        let (Some(major_start), None) = (at(placement, major), at(placement, minor)) else {
            continue;
        };
        let minor_span = placement[minor].1;
        let mut minor_start = if dense {
            0
        } else {
            line_cursors.get(&major_start).copied().unwrap_or(0)
        };
        while !grid_cells_free(
            &occupied,
            (major_start, placement[major].1),
            (minor_start, minor_span),
        ) {
            minor_start += 1;
            if clamped[minor] && minor_start + minor_span > minor_count {
                minor_start = minor_count.saturating_sub(minor_span);
                break;
            }
        }
        if clamped[minor] && minor_start + minor_span > minor_count {
            minor_start = minor_count.saturating_sub(minor_span);
        } else {
            minor_count = minor_count.max(minor_start + minor_span);
        }
        line_cursors.insert(major_start, minor_start + minor_span);
        place(index, major_start, minor_start, &mut occupied);
    }
    let mut cursor = (0, 0);
    for (index, placement) in placements.iter().enumerate() {
        if at(placement, major).is_some() {
            continue;
        }
        if dense {
            cursor = (0, 0);
        }
        let (major_span, minor_span) = (placement[major].1, placement[minor].1);
        match at(placement, minor) {
            Some(minor_start) => {
                if !dense && minor_start < cursor.1 {
                    cursor.0 += 1;
                }
                cursor.1 = minor_start;
                while !grid_cells_free(&occupied, (cursor.0, major_span), (minor_start, minor_span))
                {
                    cursor.0 += 1;
                    if let Some(limit) = major_limit
                        && cursor.0 + major_span > limit
                    {
                        cursor.0 = limit.saturating_sub(major_span);
                        break;
                    }
                }
                if let Some(limit) = major_limit
                    && cursor.0 + major_span > limit
                {
                    cursor.0 = limit.saturating_sub(major_span);
                }
            }
            None => loop {
                if let Some(limit) = major_limit
                    && cursor.0 + major_span > limit
                {
                    cursor = (
                        limit.saturating_sub(major_span),
                        minor_count.saturating_sub(minor_span),
                    );
                    break;
                }
                if cursor.1 + minor_span > minor_count {
                    cursor = (cursor.0 + 1, 0);
                } else if grid_cells_free(&occupied, (cursor.0, major_span), (cursor.1, minor_span))
                {
                    break;
                } else {
                    cursor.1 += 1;
                }
            },
        }
        place(index, cursor.0, cursor.1, &mut occupied);
        cursor.1 += minor_span;
    }
    let major_count = if let Some(limit) = major_limit {
        limit
    } else {
        areas
            .iter()
            .map(|area| area[major].0 + area[major].1)
            .fold(explicit[major] + shift[major], usize::max)
    };
    let mut counts = [0; 2];
    counts[major] = major_count;
    counts[minor] = minor_count;
    (areas, counts, shift)
}

// empty tracks an auto-fit repeat made, which take no space and no gaps
fn collapsed_tracks(
    explicit: &ExplicitTracks,
    count: usize,
    shift: usize,
    items: &[GridItem<'_>],
    axis: usize,
) -> Vec<bool> {
    let mut used = vec![false; count];
    for item in items {
        let (start, span) = item.area[axis];
        used[start..start + span].fill(true);
    }
    (0..count)
        .map(|track| {
            !used[track]
                && track >= shift
                && explicit.fit.get(track - shift).copied().unwrap_or(false)
        })
        .collect()
}

struct GridAxis<'a> {
    tracks: &'a [TrackSize],
    collapsed: &'a [bool],
    available: Option<f32>,
    gap: f32,
    font_size: f32,
    // whether free space goes to auto tracks, as normal content distribution does
    stretch: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Sizing {
    Fixed(f32),
    Fr(f32),
    Auto,
    MinContent,
    MaxContent,
    FitContent(f32),
}

fn grid_tracks_total(sizes: &[f32], collapsed: &[bool], gap: f32) -> f32 {
    let visible = collapsed.iter().filter(|collapsed| !**collapsed).count();
    sizes.iter().sum::<f32>() + gap * visible.saturating_sub(1) as f32
}

fn grow_tracks(sizes: &mut [f32], targets: &[usize], extra: f32) {
    if extra > 0.0 && !targets.is_empty() {
        let share = extra / targets.len() as f32;
        for &track in targets {
            sizes[track] += share;
        }
    }
}

// the grid track sizing algorithm (css grid 1, section 11), given each item's span and a way
// to measure its minimum, min-content and max-content contributions; the minimum is what an
// auto track must leave the item, which a min size of the item's own can set below its
// content
fn size_grid_tracks(
    axis: GridAxis<'_>,
    items: &[(usize, usize)],
    contribution: &mut dyn FnMut(usize, [bool; 3]) -> [f32; 3],
) -> Vec<f32> {
    let GridAxis {
        tracks,
        collapsed,
        available,
        gap,
        font_size,
        stretch,
    } = axis;
    let sizing = |breadth: Breadth| match breadth {
        Breadth::Length(length) => {
            fixed_breadth(length, available, font_size).map_or(Sizing::Auto, Sizing::Fixed)
        }
        Breadth::Fr(factor) => Sizing::Fr(factor),
        Breadth::Auto => Sizing::Auto,
        Breadth::MinContent => Sizing::MinContent,
        Breadth::MaxContent => Sizing::MaxContent,
        Breadth::FitContent(limit) => {
            Sizing::FitContent(fixed_breadth(limit, available, font_size).unwrap_or(f32::INFINITY))
        }
    };
    let mins = tracks
        .iter()
        .map(|size| sizing(size.min))
        .collect::<Vec<_>>();
    let maxs = tracks
        .iter()
        .map(|size| sizing(size.max))
        .collect::<Vec<_>>();
    let flexible = |track: usize| matches!(maxs[track], Sizing::Fr(_)) && !collapsed[track];
    let factor = |track: usize| match maxs[track] {
        Sizing::Fr(factor) => factor,
        _ => 0.0,
    };
    let intrinsic_min = |track: usize| {
        matches!(
            mins[track],
            Sizing::Auto | Sizing::MinContent | Sizing::MaxContent
        ) && !collapsed[track]
    };
    let intrinsic_max = |track: usize| {
        matches!(
            maxs[track],
            Sizing::Auto | Sizing::MinContent | Sizing::MaxContent | Sizing::FitContent(_)
        ) && !collapsed[track]
    };
    let mut base = (0..tracks.len())
        .map(|track| match mins[track] {
            Sizing::Fixed(size) if !collapsed[track] => size,
            _ => 0.0,
        })
        .collect::<Vec<_>>();
    // what content asks of each intrinsic maximum
    let mut grown = vec![0.0_f32; tracks.len()];
    let fixed_limit = |track: usize| match maxs[track] {
        Sizing::Fixed(size) => Some(size),
        _ => None,
    };
    // a lone auto track in a definite stretched axis always stretches to fill the remaining
    // space past its base size, so max-content never affects its final size
    let lone_stretched_auto = if stretch && available.is_some() {
        let mut auto_count = 0usize;
        let mut eligible = true;
        for track in 0..tracks.len() {
            if collapsed[track] {
                continue;
            }
            if mins[track] == Sizing::Auto && maxs[track] == Sizing::Auto {
                auto_count += 1;
                if auto_count > 1 {
                    eligible = false;
                    break;
                }
            } else if !matches!(
                (mins[track], maxs[track]),
                (Sizing::Fixed(a), Sizing::Fixed(b)) if (a - b).abs() <= 0.001
            ) {
                eligible = false;
                break;
            }
        }
        eligible && auto_count == 1
    } else {
        false
    };
    let mut flex_items = Vec::new();
    let mut order = (0..items.len()).collect::<Vec<_>>();
    order.sort_by_key(|index| items[*index].1);
    for index in order {
        let (start, span) = items[index];
        let range = start..start + span;
        let crosses_flex = range.clone().any(flexible);
        let needs_min = range.clone().any(intrinsic_min);
        let (need_floor, need_min, need_max) = if crosses_flex {
            let any_flex_min = range
                .clone()
                .any(|track| flexible(track) && intrinsic_min(track));
            let all_auto = range
                .clone()
                .filter(|track| flexible(*track) && intrinsic_min(*track))
                .all(|track| mins[track] == Sizing::Auto);
            (
                any_flex_min && all_auto,
                any_flex_min && !all_auto,
                available.is_none(),
            )
        } else {
            let min_uses_max = range
                .clone()
                .any(|track| intrinsic_min(track) && mins[track] == Sizing::MaxContent);
            let min_all_auto = needs_min
                && !min_uses_max
                && range
                    .clone()
                    .filter(|track| intrinsic_min(*track))
                    .all(|track| mins[track] == Sizing::Auto);
            let has_max_target = range.clone().any(intrinsic_max);
            let max_all_min = has_max_target
                && range
                    .clone()
                    .filter(|track| intrinsic_max(*track))
                    .all(|track| maxs[track] == Sizing::MinContent);
            (
                needs_min && !min_uses_max && min_all_auto,
                (needs_min && !min_uses_max && !min_all_auto) || max_all_min,
                !lone_stretched_auto && (min_uses_max || (has_max_target && !max_all_min)),
            )
        };
        if !need_floor && !need_min && !need_max {
            continue;
        }
        let [minimum, min_content, max_content] =
            contribution(index, [need_floor, need_min, need_max]);
        let floor = |targets: &[usize]| {
            if targets.iter().all(|track| mins[*track] == Sizing::Auto) {
                minimum
            } else {
                min_content
            }
        };
        let gaps = gap * (span - 1) as f32;
        let spanned_base = range.clone().map(|track| base[track]).sum::<f32>();
        if crosses_flex {
            let targets = range
                .clone()
                .filter(|track| flexible(*track) && intrinsic_min(*track))
                .collect::<Vec<_>>();
            grow_tracks(&mut base, &targets, floor(&targets) - gaps - spanned_base);
            if available.is_none() {
                flex_items.push((range, max_content));
            }
            continue;
        }
        let targets = range
            .clone()
            .filter(|track| intrinsic_min(*track))
            .collect::<Vec<_>>();
        let needed = if targets
            .iter()
            .any(|track| mins[*track] == Sizing::MaxContent)
        {
            max_content
        } else {
            floor(&targets)
        };
        grow_tracks(&mut base, &targets, needed - gaps - spanned_base);
        let targets = range
            .clone()
            .filter(|track| intrinsic_max(*track))
            .collect::<Vec<_>>();
        let needed = if targets
            .iter()
            .all(|track| maxs[*track] == Sizing::MinContent)
        {
            min_content
        } else {
            max_content
        };
        let spanned_limit = range
            .map(|track| fixed_limit(track).unwrap_or(grown[track].max(base[track])))
            .sum::<f32>();
        let extra = needed - gaps - spanned_limit;
        if extra > 0.0 && !targets.is_empty() {
            let share = extra / targets.len() as f32;
            for &track in &targets {
                grown[track] = grown[track].max(base[track]) + share;
            }
        }
    }
    let limit = (0..tracks.len())
        .map(|track| match maxs[track] {
            _ if collapsed[track] => 0.0,
            Sizing::Fixed(size) => size.max(base[track]),
            Sizing::Fr(_) => f32::INFINITY,
            Sizing::FitContent(cap) => grown[track].min(cap).max(base[track]),
            _ => grown[track].max(base[track]),
        })
        .collect::<Vec<_>>();

    // give free space to tracks below their limits
    if let Some(available) = available {
        let mut free = available - grid_tracks_total(&base, collapsed, gap);
        for _ in 0..tracks.len() {
            let growable = (0..tracks.len())
                .filter(|track| !flexible(*track) && limit[*track] > base[*track] + 0.01)
                .collect::<Vec<_>>();
            if free <= 0.01 || growable.is_empty() {
                break;
            }
            let share = free / growable.len() as f32;
            for track in growable {
                let added = share.min(limit[track] - base[track]);
                base[track] += added;
                free -= added;
            }
        }
    } else {
        for track in 0..tracks.len() {
            if !flexible(track) {
                base[track] = limit[track];
            }
        }
    }

    let flex_tracks = (0..tracks.len())
        .filter(|track| flexible(*track))
        .collect::<Vec<_>>();
    if !flex_tracks.is_empty() {
        let fr_size = match available {
            Some(available) => {
                let mut inflexible = vec![false; tracks.len()];
                loop {
                    let fixed_space = (0..tracks.len())
                        .filter(|track| !flexible(*track) || inflexible[*track])
                        .map(|track| base[track])
                        .sum::<f32>();
                    let gaps = grid_tracks_total(&vec![0.0; tracks.len()], collapsed, gap);
                    let factors = flex_tracks
                        .iter()
                        .filter(|track| !inflexible[**track])
                        .map(|track| factor(*track))
                        .sum::<f32>()
                        .max(1.0);
                    let size = (available - fixed_space - gaps).max(0.0) / factors;
                    let newly = flex_tracks
                        .iter()
                        .filter(|track| {
                            !inflexible[**track] && size * factor(**track) < base[**track]
                        })
                        .copied()
                        .collect::<Vec<_>>();
                    if newly.is_empty() {
                        break size;
                    }
                    for track in newly {
                        inflexible[track] = true;
                    }
                }
            }
            None => {
                let mut size = flex_tracks
                    .iter()
                    .map(|track| {
                        let factor = factor(*track);
                        if factor > 1.0 {
                            base[*track] / factor
                        } else {
                            base[*track]
                        }
                    })
                    .fold(0.0, f32::max);
                for (range, max_content) in flex_items {
                    let span = range.len();
                    let rest = max_content
                        - gap * (span - 1) as f32
                        - range
                            .clone()
                            .filter(|track| !flexible(*track))
                            .map(|track| base[track])
                            .sum::<f32>();
                    let factors = range.map(factor).sum::<f32>().max(1.0);
                    size = size.max(rest / factors);
                }
                size
            }
        };
        for track in flex_tracks {
            base[track] = base[track].max(fr_size * factor(track));
        }
    }

    if stretch && let Some(available) = available {
        let free = available - grid_tracks_total(&base, collapsed, gap);
        let targets = (0..tracks.len())
            .filter(|track| maxs[*track] == Sizing::Auto && !collapsed[*track])
            .collect::<Vec<_>>();
        grow_tracks(&mut base, &targets, free);
    }
    base
}

// where each track starts, after content distribution places the tracks in the space
fn grid_track_offsets(
    sizes: &[f32],
    collapsed: &[bool],
    gap: f32,
    available: f32,
    distribution: JustifyContent,
) -> Vec<f32> {
    let visible = collapsed.iter().filter(|collapsed| !**collapsed).count();
    let free = available - grid_tracks_total(sizes, collapsed, gap);
    let (mut position, between) = justify_offsets(distribution, free, visible);
    let mut offsets = Vec::with_capacity(sizes.len());
    let mut first = true;
    for (size, collapsed) in sizes.iter().zip(collapsed) {
        if !collapsed && !first {
            position += gap + between;
        }
        offsets.push(position);
        if !collapsed {
            position += size;
            first = false;
        }
    }
    offsets
}

fn justify_for_content(align: AlignContent) -> JustifyContent {
    match align {
        AlignContent::Stretch | AlignContent::FlexStart => JustifyContent::FlexStart,
        AlignContent::FlexEnd => JustifyContent::FlexEnd,
        AlignContent::Center => JustifyContent::Center,
        AlignContent::SpaceBetween => JustifyContent::SpaceBetween,
        AlignContent::SpaceAround => JustifyContent::SpaceAround,
        AlignContent::SpaceEvenly => JustifyContent::SpaceEvenly,
    }
}

// auto margins on an axis take the free space, which aligns the item
fn auto_margin_alignment(start: Length, end: Length) -> Option<AlignItems> {
    match (start == Length::Auto, end == Length::Auto) {
        (true, true) => Some(AlignItems::Center),
        (true, false) => Some(AlignItems::FlexEnd),
        (false, true) => Some(AlignItems::FlexStart),
        (false, false) => None,
    }
}

fn positioned_z_index(style: &Style) -> i32 {
    if style.position.is_out_of_flow()
        || matches!(style.position, Position::Relative | Position::Sticky)
    {
        style.z_index.unwrap_or(0)
    } else {
        0
    }
}

fn creates_stacking_context(style: &Style) -> bool {
    style.has_transform()
        || style.transform_style_3d
        || style.perspective.is_some()
        || style.clip_path.is_some()
        || style.masks.is_some_and(|masks| !masks.layers().is_empty())
        || style.filter.is_some()
        || style.backdrop_filter.is_some()
        || style.mix_blend_mode != crate::css::BlendMode::Normal
        || style.isolate
        || style.content_visibility != ContentVisibility::Visible
        || matches!(style.position, Position::Fixed | Position::Sticky)
        || (style.position != Position::Static && style.z_index.is_some())
}

// grouping properties force used transform-style back to flat
fn preserves_3d(style: &Style, box_opacity: f32) -> bool {
    style.transform_style_3d
        && box_opacity >= 1.0
        && style.filter.is_none()
        && style.backdrop_filter.is_none()
        && style.mix_blend_mode == crate::css::BlendMode::Normal
        && !style.isolate
        && style.clip_path.is_none()
        && style.masks.is_none_or(|masks| masks.layers().is_empty())
        && style.content_visibility == ContentVisibility::Visible
        && style
            .overflow_axes()
            .into_iter()
            .all(|axis| axis == Overflow::Visible)
}

// resolves the transform properties and clip-path against the box geometry
fn apply_transform(layout: &mut LayoutBox, style: &Style, font_size: f32) {
    use crate::transform::Matrix;
    let (width, height) = (layout.rect.width, layout.rect.height);
    layout.clip_path = style
        .clip_path
        .and_then(|path| {
            let pad = resolve_edges(style.padding, width, font_size);
            let b = layout.border.widths;
            let m = layout.margin;
            path.resolve_in_boxes(
                crate::clip_path::ClipBoxes {
                    width,
                    height,
                    border: [b.top, b.right, b.bottom, b.left],
                    padding: [pad.top, pad.right, pad.bottom, pad.left],
                    margin: [m.top, m.right, m.bottom, m.left],
                    radii: layout.radii,
                },
                font_size,
            )
        })
        .map(Box::new);
    if style.has_transform() {
        let matrix = [
            style.translate_property,
            style.rotate_property,
            style.scale_property,
            style.transform,
        ]
        .into_iter()
        .flatten()
        .fold(Matrix::IDENTITY, |matrix, list| {
            matrix.multiply(&list.matrix(width, height, font_size))
        });
        if !matrix.is_identity() {
            let origin_x = style
                .transform_origin
                .0
                .resolve(width, font_size)
                .unwrap_or(width / 2.0);
            let origin_y = style
                .transform_origin
                .1
                .resolve(height, font_size)
                .unwrap_or(height / 2.0);
            layout.transform = Some(Box::new(matrix.about(origin_x, origin_y)));
        }
    }
}

// lets a box's perspective act on both in-flow and positioned direct children
fn apply_perspective(layout: &mut LayoutBox, style: &Style, font_size: f32) {
    use crate::transform::Matrix;
    let Some(distance) = style.perspective else {
        return;
    };
    let (width, height) = (layout.rect.width, layout.rect.height);
    let origin_x = style
        .perspective_origin
        .0
        .resolve(width, font_size)
        .unwrap_or(width / 2.0);
    let origin_y = style
        .perspective_origin
        .1
        .resolve(height, font_size)
        .unwrap_or(height / 2.0);
    let (corner_x, corner_y) = (layout.rect.x, layout.rect.y);
    let shift = layout.child_shift;
    for child in layout.children.iter_mut().map(Rc::make_mut) {
        let transform = match child.transform.as_deref().copied() {
            Some(transform) => transform,
            None if child.preserve_3d => Matrix::IDENTITY,
            None => continue,
        };
        let relative_x = corner_x + origin_x - (child.rect.x + shift.0 + child.visual_offset.0);
        let relative_y = corner_y + origin_y - (child.rect.y + shift.1 + child.visual_offset.1);
        child.transform = Some(Box::new(
            Matrix::perspective(distance)
                .about(relative_x, relative_y)
                .multiply(&transform),
        ));
    }
}

fn apply_relative_offset(
    layout: &mut LayoutBox,
    style: &Style,
    containing: ContainingBlock,
    font_size: f32,
) {
    // a translation moves the visual subtree the same way a relative inset does
    let translate = (
        style
            .translate
            .0
            .resolve(layout.rect.width, font_size)
            .unwrap_or(0.0),
        style
            .translate
            .1
            .resolve(layout.rect.height, font_size)
            .unwrap_or(0.0),
    );
    if style.position != Position::Relative {
        layout.visual_offset = translate;
        return;
    }
    let inset = resolve_insets(style.inset, containing, font_size);
    layout.visual_offset = (
        translate.0
            + inset
                .left
                .or_else(|| inset.right.map(|value| -value))
                .unwrap_or(0.0),
        translate.1
            + inset
                .top
                .or_else(|| inset.bottom.map(|value| -value))
                .unwrap_or(0.0),
    );
}

fn finalize_scroll(layout: &mut LayoutBox, padding: ResolvedEdges, style_state: &StyleState) {
    let size = Size {
        width: layout.rect.width,
        height: layout.rect.height,
    };
    let (raw_right, raw_bottom) = raw_scroll_extent(layout, padding);
    layout.scroll_content = scroll_content_from_raw(layout.rect, raw_right, raw_bottom, size);
    let is_document = layout.is_document();
    // clip never scrolls; hidden scrolls only when script asks
    if !matches!(layout.overflow, Overflow::Auto | Overflow::Hidden) && !is_document {
        return;
    }
    // measured from the scrollport, the gutter one scrollbar takes cannot read as overflow
    // on the other axis
    let gutter = scrollbar_metrics(layout).scrollport;
    let floor = Size {
        width: gutter.width,
        height: gutter.height,
    };
    layout.scroll_content = scroll_content_from_raw(layout.rect, raw_right, raw_bottom, floor);
    let scrollport = scrollbar_metrics(layout).scrollport;
    layout.scroll_content.width = layout.scroll_content.width.max(scrollport.width);
    layout.scroll_content.height = layout.scroll_content.height.max(scrollport.height);
    let max_x = (layout.scroll_content.width - scrollport.width).max(0.0);
    let max_y = (layout.scroll_content.height - scrollport.height).max(0.0);
    let requested = style_state
        .scroll_offsets
        .get(&layout.node)
        .copied()
        .unwrap_or_default();
    let offset = (requested.0.clamp(0.0, max_x), requested.1.clamp(0.0, max_y));
    layout.scroll_offset = offset;
    let scrollport = scrollbar_metrics(layout).scrollport;
    if offset == (0.0, 0.0) {
        if layout.children.iter().any(|child| holds_sticky(child)) {
            if layout.child_shift != (0.0, 0.0) {
                flush_child_shifts(layout, (0.0, 0.0));
            } else {
                for child in &mut layout.children {
                    if holds_sticky(child) && child.has_child_shift {
                        flush_sticky_child_shifts(Rc::make_mut(child));
                    }
                }
            }
            apply_sticky_descendants(
                &mut layout.children,
                scrollport,
                layout.rect,
                layout.visual_offset,
            );
        }
        return;
    }
    flush_child_shifts(layout, (0.0, 0.0));
    for child in layout.children.iter_mut().map(Rc::make_mut) {
        translate_scroll_box(child, -offset.0, -offset.1);
    }
    apply_sticky_descendants(
        &mut layout.children,
        scrollport,
        layout.rect,
        layout.visual_offset,
    );
}

// a subtree with no sticky box moves nothing, and is left shared as it is
fn holds_sticky(layout: &LayoutBox) -> bool {
    layout.has_sticky
}

// what laying out again with only the scroll offsets changed would give, by moving each
// scroller's content as finalize_scroll does; none when a sticky box would have to settle again
pub(crate) fn rescroll(
    document: &LayoutDocument,
    offsets: &std::collections::BTreeMap<NodeId, (f32, f32)>,
) -> Option<LayoutDocument> {
    if document.root.has_anchor_data {
        return None;
    }
    fn scroll_offset_changes(
        layout: &LayoutBox,
        offsets: &std::collections::BTreeMap<NodeId, (f32, f32)>,
    ) -> bool {
        if matches!(layout.overflow, Overflow::Auto | Overflow::Hidden) || layout.is_document() {
            let scrollport = scrollbar_metrics(layout).scrollport;
            let max_x = (layout.scroll_content.width - scrollport.width).max(0.0);
            let max_y = (layout.scroll_content.height - scrollport.height).max(0.0);
            let requested = offsets.get(&layout.node).copied().unwrap_or_default();
            let offset = (requested.0.clamp(0.0, max_x), requested.1.clamp(0.0, max_y));
            if offset != layout.scroll_offset {
                return true;
            }
        }
        layout
            .children
            .iter()
            .any(|child| scroll_offset_changes(child, offsets))
    }
    fn scroll(
        layout: &mut LayoutBox,
        offsets: &std::collections::BTreeMap<NodeId, (f32, f32)>,
    ) -> bool {
        if matches!(layout.overflow, Overflow::Auto | Overflow::Hidden) || layout.is_document() {
            let scrollport = scrollbar_metrics(layout).scrollport;
            let max_x = (layout.scroll_content.width - scrollport.width).max(0.0);
            let max_y = (layout.scroll_content.height - scrollport.height).max(0.0);
            let requested = offsets.get(&layout.node).copied().unwrap_or_default();
            let offset = (requested.0.clamp(0.0, max_x), requested.1.clamp(0.0, max_y));
            if offset != layout.scroll_offset {
                if layout
                    .children
                    .iter()
                    .any(|child| holds_sticky(child) || child.has_auto_visibility)
                {
                    return false;
                }
                let shift = (
                    layout.scroll_offset.0 - offset.0,
                    layout.scroll_offset.1 - offset.1,
                );
                for child in layout.children.iter_mut().map(Rc::make_mut) {
                    translate_scroll_box(child, shift.0, shift.1);
                }
                layout.scroll_offset = offset;
            }
        }
        for child in &mut layout.children {
            if !scroll_offset_changes(child, offsets) {
                continue;
            }
            if !scroll(Rc::make_mut(child), offsets) {
                return false;
            }
        }
        true
    }
    let mut moved = document.clone();
    scroll(&mut moved.root, offsets).then_some(moved)
}

fn apply_sticky_descendants(
    children: &mut [Rc<LayoutBox>],
    scrollport: Rect,
    containing_block: Rect,
    ancestor_offset: (f32, f32),
) {
    for child in children.iter_mut().filter(|child| holds_sticky(child)) {
        let child = Rc::make_mut(child);
        let child_rect = visual_rect_for(child, ancestor_offset);
        if let Some(inset) = child.sticky_inset.as_deref()
            && child.position == Position::Sticky
        {
            let top = inset
                .top
                .resolve(scrollport.height, child.font_size)
                .map(|value| value.max(0.0));
            let bottom = inset
                .bottom
                .resolve(scrollport.height, child.font_size)
                .map(|value| value.max(0.0));
            let mut shift: f32 = 0.0;
            if let Some(top) = top {
                shift = shift.max(scrollport.y + top - child_rect.y);
            }
            if let Some(bottom) = bottom {
                shift = shift.min(scrollport.bottom() - bottom - child_rect.bottom());
            }
            let max_down = (containing_block.bottom() - child_rect.bottom()).max(0.0);
            let max_up = (containing_block.y - child_rect.y).min(0.0);
            child.visual_offset.1 += shift.clamp(max_up, max_down);
        }
        let child_offset = visual_offset_for(child, ancestor_offset);
        let child_rect = visual_rect_for(child, ancestor_offset);
        if child.overflow == Overflow::Auto {
            continue;
        }
        apply_sticky_descendants(&mut child.children, scrollport, child_rect, child_offset);
    }
}

// in border box coordinates, so the extent counts both borders as the scrollport does
fn raw_scroll_extent(layout: &LayoutBox, padding: ResolvedEdges) -> (f32, f32) {
    let mut right = layout.rect.x;
    let mut bottom = layout.rect.y;
    let border = layout.border.widths;
    for child in &layout.children {
        if child.position == Position::Fixed {
            continue;
        }
        // as in chromium, in-flow margin boxes carry the end padding and border with them,
        // while an absolutely positioned box reaches only as far as its border box
        let (end_x, end_y) = if child.position == Position::Absolute {
            (border.right, border.bottom)
        } else {
            (
                child.margin.right + padding.right + border.right,
                child.margin.bottom + padding.bottom + border.bottom,
            )
        };
        right = right.max(
            child.rect.x + layout.child_shift.0 + child.visual_offset.0 + child.rect.width + end_x,
        );
        bottom = bottom.max(
            child.rect.y + layout.child_shift.1 + child.visual_offset.1 + child.rect.height + end_y,
        );
    }
    (right, bottom)
}

fn scroll_content_from_raw(rect: Rect, raw_right: f32, raw_bottom: f32, floor: Size) -> Size {
    // rounding in the sums below must not read as overflow
    const SLACK: f32 = 0.01;
    let extent = |far: f32, start: f32, size: f32| {
        let measured = far.max(start + size) - start;
        if measured > size + SLACK {
            measured
        } else {
            size
        }
    };
    Size {
        width: extent(raw_right, rect.x, floor.width),
        height: extent(raw_bottom, rect.y, floor.height),
    }
}

fn translate_scroll_box(layout: &mut LayoutBox, offset_x: f32, offset_y: f32) {
    if (offset_x == 0.0 && offset_y == 0.0) || layout.position == Position::Fixed {
        return;
    }
    layout.rect.x += offset_x;
    layout.rect.y += offset_y;
    for text in &mut layout.text {
        text.x += offset_x;
        text.y += offset_y;
    }
    if let Some(origin) = &mut layout.control_text_origin {
        origin.0 += offset_x;
        origin.1 += offset_y;
    }
    for child in layout.children.iter_mut().map(Rc::make_mut) {
        translate_scroll_box(child, offset_x, offset_y);
    }
}

fn translate_layout_box(layout: &mut LayoutBox, offset_x: f32, offset_y: f32) {
    if offset_x == 0.0 && offset_y == 0.0 {
        return;
    }
    layout.rect.x += offset_x;
    layout.rect.y += offset_y;
    for text in &mut layout.text {
        text.x += offset_x;
        text.y += offset_y;
    }
    if let Some(origin) = &mut layout.control_text_origin {
        origin.0 += offset_x;
        origin.1 += offset_y;
    }
    if !layout.children.is_empty() {
        layout.child_shift.0 += offset_x;
        layout.child_shift.1 += offset_y;
        layout.has_child_shift = true;
    }
}

// applies deferred flex/grid/table translations in one top-down pass so nested containers do
// not deep-clone shared children at every level
fn flush_child_shifts(layout: &mut LayoutBox, shift: (f32, f32)) {
    if shift != (0.0, 0.0) {
        layout.rect.x += shift.0;
        layout.rect.y += shift.1;
        for text in &mut layout.text {
            text.x += shift.0;
            text.y += shift.1;
        }
        if let Some(origin) = &mut layout.control_text_origin {
            origin.0 += shift.0;
            origin.1 += shift.1;
        }
    }
    let child_shift = (
        shift.0 + layout.child_shift.0,
        shift.1 + layout.child_shift.1,
    );
    layout.child_shift = (0.0, 0.0);
    layout.has_child_shift = false;
    if child_shift != (0.0, 0.0) {
        for child in &mut layout.children {
            flush_child_shifts(Rc::make_mut(child), child_shift);
        }
    } else {
        for child in &mut layout.children {
            if child.has_child_shift {
                flush_child_shifts(Rc::make_mut(child), (0.0, 0.0));
            }
        }
    }
}

// flushes deferred shifts only along branches holding sticky boxes, pushing any own shift
// one level down so non-sticky subtrees stay shared until the outer layout pass needs them
fn flush_sticky_child_shifts(layout: &mut LayoutBox) {
    if !layout.has_child_shift || !layout.has_sticky {
        return;
    }
    let own_shift = layout.child_shift;
    if own_shift != (0.0, 0.0) {
        layout.child_shift = (0.0, 0.0);
        for child in &mut layout.children {
            translate_layout_box(Rc::make_mut(child), own_shift.0, own_shift.1);
        }
    }
    let mut still_has_shift = false;
    for child in &mut layout.children {
        if child.has_child_shift {
            if child.has_sticky {
                flush_sticky_child_shifts(Rc::make_mut(child));
            }
            if child.has_child_shift {
                still_has_shift = true;
            }
        }
    }
    layout.has_child_shift = still_has_shift;
}

fn element_dir_auto(node: Subject<'_>) -> bool {
    node.element()
        .and_then(|element| element.attr("dir"))
        .is_some_and(|dir| dir.trim().eq_ignore_ascii_case("auto"))
}

fn inline_dir_auto(node: Subject<'_>, style_rtl: bool, parent_rtl: bool) -> bool {
    let Some(element) = node.element() else {
        return false;
    };
    match element.attr("dir") {
        Some(dir) => dir.trim().eq_ignore_ascii_case("auto"),
        None => element.name == "bdi" && style_rtl == parent_rtl,
    }
}

fn contains_ascii_ci(haystack: &str, needle: &[u8]) -> bool {
    haystack
        .as_bytes()
        .windows(needle.len())
        .any(|window| window.eq_ignore_ascii_case(needle))
}

fn text_may_need_bidi(text: &str) -> bool {
    crate::dom::text_has_bidi_trigger(text)
}

fn dom_subtree_may_need_bidi(subject: Subject<'_>, depth: usize) -> bool {
    if depth > 64 {
        return true;
    }
    if let Some((_, content)) = subject.generated {
        return text_may_need_bidi(content);
    }
    if let Some(element) = subject.element() {
        if matches!(element.name.as_str(), "bdo" | "bdi") || element.attr("dir").is_some() {
            return true;
        }
        if let Some(inline_style) = element.attr("style")
            && (contains_ascii_ci(inline_style, b"direction")
                || contains_ascii_ci(inline_style, b"unicode-bidi"))
        {
            return true;
        }
    }
    for &child in subject.document.children(subject.node) {
        match subject.document.kind(child) {
            Some(NodeKind::Text(text)) if text_may_need_bidi(text) => return true,
            Some(NodeKind::Element(_))
                if dom_subtree_may_need_bidi(Subject::new(subject.document, child), depth + 1) =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

fn slice_may_need_bidi(
    slice: &[Child<'_>],
    block_bidi_active: bool,
    stylesheet: &Stylesheet,
) -> bool {
    if block_bidi_active || stylesheet.has_bidi_properties() {
        return true;
    }
    slice.iter().any(|child| match child {
        Child::Text(_, value) => text_may_need_bidi(value),
        Child::Element(el) => dom_subtree_may_need_bidi(*el, 0),
    })
}

fn block_auto_direction(node: Subject<'_>) -> u8 {
    fn walk(doc: &Document, id: NodeId, root: bool, depth: usize) -> Option<u8> {
        if depth > 64 {
            return None;
        }
        for &child in doc.children(id) {
            match doc.kind(child) {
                Some(NodeKind::Text(text)) => {
                    if let Some(level) = first_strong_direction(text) {
                        return Some(level);
                    }
                }
                Some(NodeKind::Element(el)) => {
                    if matches!(el.name.as_str(), "bdi" | "script" | "style" | "textarea") {
                        continue;
                    }
                    if !root && el.attr("dir").is_some() {
                        continue;
                    }
                    if let Some(level) = walk(doc, child, false, depth + 1) {
                        return Some(level);
                    }
                }
                _ => {}
            }
        }
        None
    }
    walk(node.document, node.node, true, 0).unwrap_or(0)
}

#[derive(Clone, Copy)]
struct BidiScope {
    open: [Option<char>; 2],
    close: [Option<char>; 2],
    isolate_like: bool,
}

impl BidiScope {
    fn for_inline(bidi: UnicodeBidi, rtl: bool, auto_dir: bool) -> Self {
        match bidi {
            UnicodeBidi::Normal => Self {
                open: [None, None],
                close: [None, None],
                isolate_like: false,
            },
            UnicodeBidi::Embed => Self {
                open: [Some(if rtl { '\u{202B}' } else { '\u{202A}' }), None],
                close: [Some('\u{202C}'), None],
                isolate_like: false,
            },
            UnicodeBidi::Isolate => Self {
                open: [
                    Some(if auto_dir {
                        '\u{2068}'
                    } else if rtl {
                        '\u{2067}'
                    } else {
                        '\u{2066}'
                    }),
                    None,
                ],
                close: [Some('\u{2069}'), None],
                isolate_like: true,
            },
            UnicodeBidi::BidiOverride => Self {
                open: [Some(if rtl { '\u{202E}' } else { '\u{202D}' }), None],
                close: [Some('\u{202C}'), None],
                isolate_like: false,
            },
            UnicodeBidi::IsolateOverride => Self {
                open: [
                    Some('\u{2068}'),
                    Some(if rtl { '\u{202E}' } else { '\u{202D}' }),
                ],
                close: [Some('\u{202C}'), Some('\u{2069}')],
                isolate_like: true,
            },
            UnicodeBidi::Plaintext => Self {
                open: [Some('\u{2068}'), None],
                close: [Some('\u{2069}'), None],
                isolate_like: true,
            },
        }
    }
}

enum EdgeLevelRef {
    Char(usize),
    FirstContent(usize, usize),
    LastContent(usize, usize),
}

struct BidiBuilder {
    para_base: Option<u8>,
    block_override: Option<char>,
    chars: Vec<char>,
    is_content: Vec<bool>,
    text_entries: Vec<(usize, usize, usize, usize)>,
    atomic_entries: Vec<(usize, usize)>,
    edge_entries: Vec<(usize, EdgeLevelRef)>,
    control_stack: Vec<BidiScope>,
    paragraphs: Vec<u8>,
    text_levels: Vec<Vec<u8>>,
    atomic_levels: Vec<u8>,
    edge_levels: Vec<u8>,
}

impl BidiBuilder {
    fn new(para_base: Option<u8>, block_override: Option<char>) -> Self {
        let mut builder = Self {
            para_base,
            block_override,
            chars: Vec::new(),
            is_content: Vec::new(),
            text_entries: Vec::new(),
            atomic_entries: Vec::new(),
            edge_entries: Vec::new(),
            control_stack: Vec::new(),
            paragraphs: Vec::new(),
            text_levels: Vec::new(),
            atomic_levels: Vec::new(),
            edge_levels: Vec::new(),
        };
        builder.begin_paragraph();
        builder
    }

    fn push_control(&mut self, ch: char) -> usize {
        let pos = self.chars.len();
        self.chars.push(ch);
        self.is_content.push(false);
        pos
    }

    fn push_content(&mut self, ch: char) -> usize {
        let pos = self.chars.len();
        self.chars.push(ch);
        self.is_content.push(true);
        pos
    }

    fn begin_paragraph(&mut self) {
        if let Some(ch) = self.block_override {
            self.push_control(ch);
        }
        let active: Vec<BidiScope> = self.control_stack.clone();
        for scope in active {
            for ch in scope.open.into_iter().flatten() {
                self.push_control(ch);
            }
        }
    }

    fn finish_paragraph(&mut self) {
        let active: Vec<BidiScope> = self.control_stack.clone();
        for scope in active.into_iter().rev() {
            for ch in scope.close.into_iter().flatten() {
                self.push_control(ch);
            }
        }
        if self.block_override.is_some() {
            self.push_control('\u{202C}');
        }
        let (base, levels) = resolve_levels_chars(&self.chars, self.para_base);
        self.paragraphs.push(base);
        for &(slot, utf16_start, char_pos, utf16_len) in &self.text_entries {
            let level = levels.get(char_pos).copied().unwrap_or(base);
            let target = &mut self.text_levels[slot];
            let end = (utf16_start + utf16_len).min(target.len());
            target[utf16_start..end].fill(level);
        }
        for &(slot, char_pos) in &self.atomic_entries {
            self.atomic_levels[slot] = levels.get(char_pos).copied().unwrap_or(base);
        }
        for (slot, edge_ref) in self.edge_entries.drain(..) {
            let level = match edge_ref {
                EdgeLevelRef::Char(pos) => levels.get(pos).copied().unwrap_or(base),
                EdgeLevelRef::FirstContent(start, end) => {
                    let end = end.min(levels.len());
                    (start..end)
                        .find(|&idx| self.is_content[idx])
                        .or_else(|| (start < end).then_some(start))
                        .map_or(base, |idx| levels[idx])
                }
                EdgeLevelRef::LastContent(start, end) => {
                    let end = end.min(levels.len());
                    (start..end)
                        .rev()
                        .find(|&idx| self.is_content[idx])
                        .or_else(|| (end > start).then_some(end - 1))
                        .map_or(base, |idx| levels[idx])
                }
            };
            self.edge_levels[slot] = level;
        }
        self.chars.clear();
        self.is_content.clear();
        self.text_entries.clear();
        self.atomic_entries.clear();
    }

    fn paragraph_break(&mut self) {
        self.finish_paragraph();
        self.begin_paragraph();
    }

    fn push_text(&mut self, value: &str, space_collapse: SpaceCollapse) {
        let slot = self.text_levels.len();
        let utf16_total = value.encode_utf16().count();
        self.text_levels.push(vec![0; utf16_total]);
        let keep_breaks = space_collapse != SpaceCollapse::Collapse;
        let mut utf16_offset = 0;
        for ch in value.chars() {
            let ulen = ch.len_utf16();
            if keep_breaks && ch == '\n' {
                let pos = self.push_control('\n');
                self.text_entries.push((slot, utf16_offset, pos, ulen));
                self.paragraph_break();
            } else {
                // collapsed newlines and tabs act as spaces rather than bidi paragraph breaks
                let mapped = if !keep_breaks && matches!(ch, '\n' | '\r' | '\t' | '\x0C') {
                    ' '
                } else {
                    ch
                };
                let pos = self.push_content(mapped);
                self.text_entries.push((slot, utf16_offset, pos, ulen));
            }
            utf16_offset += ulen;
        }
    }

    fn push_atomic(&mut self) {
        let slot = self.atomic_levels.len();
        self.atomic_levels.push(0);
        let pos = self.push_content('\u{FFFC}');
        self.atomic_entries.push((slot, pos));
    }

    fn visit_inline(
        &mut self,
        node: Subject<'_>,
        parent: &ParentStyle,
        stylesheet: &Stylesheet,
        style_state: &StyleState,
        depth: usize,
    ) {
        if node.name() == "br" {
            self.paragraph_break();
            return;
        }
        let style = stylesheet.style_for_rc(node.style_context(parent, style_state));
        if style.display == Display::None {
            return;
        }
        if style.float != Float::None && !style.position.is_out_of_flow() {
            return;
        }
        if matches!(
            style.display,
            Display::InlineBlock | Display::InlineFlex | Display::InlineGrid | Display::InlineTable
        ) || node.replaced()
        {
            self.push_atomic();
            return;
        }
        let font_size = style
            .font_size
            .resolve(parent.font_size, parent.font_size)
            .unwrap_or(parent.font_size)
            .max(0.0);
        let child_parent = parent.child(&style, font_size, style.opacity * parent.opacity);
        let auto_dir = inline_dir_auto(node, style.rtl, parent.text.rtl);
        let scope = BidiScope::for_inline(style.unicode_bidi, style.rtl, auto_dir);

        let open_slot = self.edge_levels.len();
        self.edge_levels.push(0);
        let open_para = self.paragraphs.len();
        let mut first_open_pos = None;
        for ch in scope.open.into_iter().flatten() {
            let pos = self.push_control(ch);
            if first_open_pos.is_none() {
                first_open_pos = Some(pos);
            }
        }
        let content_start = self.chars.len();
        let open_entry_idx = if scope.isolate_like
            && let Some(pos) = first_open_pos
        {
            self.edge_entries.push((open_slot, EdgeLevelRef::Char(pos)));
            None
        } else {
            let idx = self.edge_entries.len();
            self.edge_entries.push((
                open_slot,
                EdgeLevelRef::FirstContent(content_start, content_start),
            ));
            Some(idx)
        };
        if scope.open[0].is_some() {
            self.control_stack.push(scope);
        }

        if depth < 64 {
            let generated = node.generated_content(stylesheet, style_state);
            for child in node.children(&generated, stylesheet, &child_parent, style_state) {
                match child {
                    Child::Text(_, value) => self.push_text(value, style.space_collapse),
                    Child::Element(child) => {
                        self.visit_inline(child, &child_parent, stylesheet, style_state, depth + 1);
                    }
                }
            }
        }

        let content_end = self.chars.len();
        if let Some(idx) = open_entry_idx
            && self.paragraphs.len() == open_para
            && idx < self.edge_entries.len()
        {
            self.edge_entries[idx].1 = EdgeLevelRef::FirstContent(content_start, content_end);
        }
        if scope.open[0].is_some() {
            self.control_stack.pop();
        }
        let mut last_close_pos = None;
        for ch in scope.close.into_iter().flatten() {
            last_close_pos = Some(self.push_control(ch));
        }
        let close_slot = self.edge_levels.len();
        self.edge_levels.push(0);
        if scope.isolate_like
            && let Some(pos) = last_close_pos
        {
            self.edge_entries
                .push((close_slot, EdgeLevelRef::Char(pos)));
        } else {
            let start = if self.paragraphs.len() == open_para {
                content_start
            } else {
                0
            };
            self.edge_entries
                .push((close_slot, EdgeLevelRef::LastContent(start, content_end)));
        }
    }

    fn finish(mut self) -> ParagraphBidi {
        self.finish_paragraph();
        ParagraphBidi {
            paragraphs: self.paragraphs,
            paragraph_cursor: 0,
            text_levels: self.text_levels,
            text_cursor: 0,
            atomic_levels: self.atomic_levels,
            atomic_cursor: 0,
            edge_levels: self.edge_levels,
            edge_cursor: 0,
        }
    }
}

fn attach_paragraph_bidi(
    line: &mut InlineLine,
    slice: &[Child<'_>],
    block_node: Subject<'_>,
    block_style: &Style,
    parent: &ParentStyle,
    stylesheet: &Stylesheet,
    style_state: &StyleState,
) {
    let para_base = match block_style.unicode_bidi {
        UnicodeBidi::Plaintext => None,
        _ if element_dir_auto(block_node) && !block_style.rtl => {
            Some(block_auto_direction(block_node))
        }
        _ => Some(u8::from(block_style.rtl)),
    };
    let block_override = match block_style.unicode_bidi {
        UnicodeBidi::BidiOverride | UnicodeBidi::IsolateOverride => Some(if block_style.rtl {
            '\u{202E}'
        } else {
            '\u{202D}'
        }),
        _ => None,
    };
    let mut builder = BidiBuilder::new(para_base, block_override);
    for &child in slice {
        match child {
            Child::Text(_, value) => builder.push_text(value, block_style.space_collapse),
            Child::Element(el) => {
                let child_style = stylesheet.style_for_rc(el.style_context(parent, style_state));
                if child_style.display == Display::None
                    || child_style.position.is_out_of_flow()
                    || child_style.float != Float::None
                {
                    continue;
                }
                if !child_style.display.is_inline_level() {
                    break;
                }
                builder.visit_inline(el, parent, stylesheet, style_state, 0);
            }
        }
    }
    let bidi = builder.finish();
    line.rtl = bidi.current_base() == 1;
    line.trailing_space_level = bidi.current_base();
    line.bidi = Some(bidi);
}

fn attach_text_pieces_bidi(
    line: &mut InlineLine,
    pieces: &[(Option<NodeId>, &str)],
    space_collapse: SpaceCollapse,
    rtl: bool,
) {
    let mut builder = BidiBuilder::new(Some(u8::from(rtl)), None);
    for &(_, value) in pieces {
        builder.push_text(value, space_collapse);
    }
    let bidi = builder.finish();
    line.rtl = bidi.current_base() == 1;
    line.trailing_space_level = bidi.current_base();
    line.bidi = Some(bidi);
}

fn append_inline_element(
    input: InlineElementInput<'_>,
    text: &mut Vec<TextRun>,
    line: &mut InlineLine,
) {
    if input.node.name() == "br" {
        if !line.has_content() {
            line.y += input.context.line_height;
            line.height = 0.0;
            line.fit_to_floats(input.context.content_x, input.context.content_width);
        } else {
            flush_line(
                line,
                text,
                input.context.content_x,
                input.context.content_width,
                input.context.align,
            );
        }
        line.advance_bidi_paragraph();
        return;
    }
    let style = input
        .stylesheet
        .style_for_rc(input.node.style_context(&input.parent, input.style_state));
    if style.display == Display::None {
        return;
    }
    if style.float != Float::None && !style.position.is_out_of_flow() {
        place_float(input, &style, line);
        return;
    }
    if matches!(
        style.display,
        Display::InlineBlock | Display::InlineFlex | Display::InlineGrid | Display::InlineTable
    ) || input.node.replaced()
    {
        append_atomic(input, &style, text, line);
        return;
    }
    let InlineElementInput {
        node,
        parent,
        context,
        stylesheet,
        style_state,
        viewport,
        containing_block,
        track_viewport,
    } = input;
    let font_size = style
        .font_size
        .resolve(parent.font_size, parent.font_size)
        .unwrap_or(parent.font_size)
        .max(0.0);
    let line_height = used_line_height(&style, font_size);
    let (above, _) = line_extent(line_height, style.font_family, font_size);
    let raise = match vertical_shift(
        style.vertical_align,
        &context,
        (line_height, above),
        (font_size, line_height),
    ) {
        LineShift::Raise(raise) => raise,
        LineShift::Top | LineShift::Bottom => context.raise,
    };
    let child_parent = parent.child(&style, font_size, style.opacity * parent.opacity);
    let child_context = InlineContext {
        font_size,
        line_height,
        color: text_color(&style),
        weight: style.font_weight,
        text: *child_parent.text,
        opacity: style.opacity * parent.opacity,
        content_width: context.content_width,
        content_x: context.content_x,
        align: context.align,
        raise,
    };
    let margin = resolve_margins(style.margin, context.content_width, font_size);
    let padding = resolve_edges(style.padding, context.content_width, font_size);
    let border = used_border(&style);
    let decoration = line.decorations.len();
    let inline_opacity = style.opacity * parent.opacity;
    line.decorations.push(InlineDecoration {
        node: node.node,
        tag: node.name().to_string(),
        style,
        font_size,
        raise,
        padding,
        border,
        margin,
        opacity: inline_opacity,
    });
    line.push_edge(decoration, true, margin.left + border.left + padding.left);
    let generated = node.generated_content(stylesheet, style_state);
    node.for_each_child(
        &generated,
        stylesheet,
        &child_parent,
        style_state,
        |child| match child {
            Child::Text(text_node, value) => {
                let source = InlineSource {
                    node: text_node,
                    offset: 0,
                };
                append_inline_text(value, child_context, source, text, line)
            }
            Child::Element(child) => append_inline_element(
                InlineElementInput {
                    node: child,
                    parent: child_parent.clone(),
                    context: child_context,
                    stylesheet,
                    style_state,
                    viewport,
                    containing_block,
                    track_viewport,
                },
                text,
                line,
            ),
        },
    );
    line.push_edge(
        decoration,
        false,
        padding.right + border.right + margin.right,
    );
}

fn append_inline_text(
    value: &str,
    context: InlineContext,
    source: InlineSource,
    text: &mut Vec<TextRun>,
    line: &mut InlineLine,
) {
    let mut placer = TextPlacer {
        context,
        source,
        letter_spacing: context
            .text
            .letter_spacing
            .resolve(context.font_size, context.font_size)
            .unwrap_or(0.0),
        font: context.font(),
        levels: None,
        space: 0.0,
        leading: half_leading(context.line_height, context.text.family, context.font_size),
    };
    placer.space = placer.measure(" ");
    if let Some(levels) = line.bidi.as_mut().and_then(ParagraphBidi::take_text_levels) {
        if line.rtl || levels.iter().any(|level| *level > 0) {
            placer.levels = Some(levels);
        }
    } else if line.rtl || value.chars().any(|character| u32::from(character) >= 0x590) {
        let (_, levels) = resolve_levels(value, Some(u8::from(line.rtl)));
        if levels.iter().any(|level| *level > 0) {
            placer.levels = Some(levels_by_utf16(value, &levels));
        }
    }
    match context.text.space_collapse {
        SpaceCollapse::Collapse | SpaceCollapse::PreserveBreaks => {
            placer.collapsed(value, text, line);
        }
        SpaceCollapse::Preserve | SpaceCollapse::BreakSpaces => placer.preserved(value, text, line),
    }
}

// puts the words and spaces of one text node on lines
struct TextPlacer {
    context: InlineContext,
    source: InlineSource,
    letter_spacing: f32,
    font: FontStyle,
    // each UTF-16 unit's bidi level, when some text is right to left
    levels: Option<Vec<u8>>,
    // measured once for the node: a space, and half the leading
    space: f32,
    leading: f32,
}

// whether the line breaking algorithm could find a break inside a word: ASCII letters, digits
// and most punctuation hold together, and the rest is left to the full algorithm
fn may_break_inside(word: &str) -> bool {
    !word.is_ascii()
        || word
            .bytes()
            .any(|byte| matches!(byte, b'-' | b'/' | b'!' | b'?' | b']' | b'}' | b'|'))
}

// spreads per-character levels over the UTF-16 units each character takes
fn levels_by_utf16(value: &str, levels: &[u8]) -> Vec<u8> {
    value
        .chars()
        .zip(levels)
        .flat_map(|(character, level)| std::iter::repeat_n(*level, character.len_utf16()))
        .collect()
}

// a piece of text that sits on a line whole
struct TextUnit<'a> {
    text: &'a str,
    // where it starts in the text node, in UTF-16 units
    offset: usize,
    // a collapsed space drawn before it, when it is not the first thing on its line
    space_before: bool,
    // whether the line may end just before it
    breakable: bool,
}

impl TextPlacer {
    fn measure(&self, text: &str) -> f32 {
        measure_text(
            text,
            self.context.text.family,
            self.context.font_size,
            self.font,
            self.letter_spacing,
        )
    }

    // where a word may break inside, for scripts without spaces, hyphens and the like
    fn pieces<'a>(&self, word: &'a str) -> Vec<&'a str> {
        if !self.context.text.wrap
            || (!may_break_inside(word) && self.context.text.word_break != WordBreak::BreakAll)
        {
            return vec![word];
        }
        let mut pieces = Vec::new();
        let mut start = 0;
        for (offset, _) in break_opportunities(word, self.context.text.word_break) {
            pieces.push(&word[start..offset]);
            start = offset;
        }
        pieces.push(&word[start..]);
        pieces
    }

    // a line feed kept by white-space ends the line, or makes an empty one
    fn forced_break(&self, text: &mut Vec<TextRun>, line: &mut InlineLine) {
        if line.has_content() {
            flush_line(
                line,
                text,
                self.context.content_x,
                self.context.content_width,
                self.context.align,
            );
        } else {
            line.y += self.context.line_height;
            line.height = 0.0;
            line.fit_to_floats(self.context.content_x, self.context.content_width);
        }
        line.advance_bidi_paragraph();
    }

    // white space collapses to single spaces between words; under pre-line, line feeds stay
    fn collapsed(&mut self, value: &str, text: &mut Vec<TextRun>, line: &mut InlineLine) {
        let keep_breaks = self.context.text.space_collapse == SpaceCollapse::PreserveBreaks;
        let mut pending_space = line.trailing_space;
        let mut units = self.source.offset;
        let mut rest = value;
        while !rest.is_empty() {
            let space_end = rest
                .find(|character: char| !character.is_ascii_whitespace())
                .unwrap_or(rest.len());
            if space_end > 0 {
                let spaces = &rest[..space_end];
                if keep_breaks && spaces.contains('\n') {
                    for _ in 0..spaces.matches('\n').count() {
                        self.forced_break(text, line);
                    }
                    pending_space = false;
                } else {
                    pending_space = true;
                    if let Some(levels) = &self.levels {
                        let rel = units.saturating_sub(self.source.offset);
                        line.trailing_space_level = levels
                            .get(rel + spaces.len().saturating_sub(1))
                            .copied()
                            .unwrap_or(line.base_level());
                    }
                }
                units += spaces.len();
                rest = &rest[space_end..];
                continue;
            }
            let word_end = rest
                .find(|character: char| character.is_ascii_whitespace())
                .unwrap_or(rest.len());
            let word = &rest[..word_end];
            for (index, piece) in self.pieces(word).into_iter().enumerate() {
                let first = index == 0;
                self.place(
                    TextUnit {
                        text: piece,
                        offset: units,
                        space_before: first && pending_space,
                        breakable: !first || pending_space,
                    },
                    text,
                    line,
                );
                units += piece.encode_utf16().count();
            }
            pending_space = false;
            rest = &rest[word_end..];
        }
        if !value.is_empty() {
            line.trailing_space = pending_space;
        }
    }

    // spaces and line feeds stay as written; lines still wrap at spaces under pre-wrap
    fn preserved(&mut self, value: &str, text: &mut Vec<TextRun>, line: &mut InlineLine) {
        let spaces_break = self.context.text.space_collapse == SpaceCollapse::BreakSpaces;
        let wrap = self.context.text.wrap;
        let mut units = self.source.offset;
        for (index, raw_segment) in value.split('\n').enumerate() {
            if index > 0 {
                self.forced_break(text, line);
                units += 1;
            }
            let had_cr = raw_segment.ends_with('\r');
            let segment = raw_segment.strip_suffix('\r').unwrap_or(raw_segment);
            let mut rest = segment;
            let mut after_space = false;
            while !rest.is_empty() {
                let space_end = rest
                    .find(|character: char| character != ' ' && character != '\t')
                    .unwrap_or(rest.len());
                if space_end > 0 {
                    // a tab advances to the next stop eight spaces apart
                    let space = self.space.max(0.1);
                    let mut shown = String::new();
                    let mut used = line.used;
                    for character in rest[..space_end].chars() {
                        let count = if character == '\t' {
                            let stop = space * 8.0;
                            (((used / stop).floor() + 1.0) * stop - used) / space
                        } else {
                            1.0
                        };
                        let count = count.round().max(1.0) as usize;
                        shown.push_str(&" ".repeat(count));
                        used += space * count as f32;
                    }
                    self.place_preserved(&shown, units, spaces_break && wrap, text, line);
                    units += rest[..space_end].encode_utf16().count();
                    rest = &rest[space_end..];
                    after_space = true;
                    continue;
                }
                let word_end = rest.find([' ', '\t']).unwrap_or(rest.len());
                for (piece_index, piece) in self.pieces(&rest[..word_end]).into_iter().enumerate() {
                    self.place(
                        TextUnit {
                            text: piece,
                            offset: units,
                            space_before: false,
                            breakable: wrap && (piece_index > 0 || after_space),
                        },
                        text,
                        line,
                    );
                    units += piece.encode_utf16().count();
                }
                after_space = false;
                rest = &rest[word_end..];
            }
            if had_cr {
                units += 1;
            }
        }
        line.trailing_space = false;
    }

    // kept spaces hang at the end of a line rather than wrapping it, unless break-spaces
    fn place_preserved(
        &mut self,
        spaces: &str,
        offset: usize,
        breakable: bool,
        text: &mut Vec<TextRun>,
        line: &mut InlineLine,
    ) {
        let width = self.measure(spaces);
        if breakable
            && line.has_content()
            && line.overflows(line.used + width, self.context.content_width)
        {
            flush_line(
                line,
                text,
                self.context.content_x,
                self.context.content_width,
                self.context.align,
            );
        }
        self.push(
            spaces.to_string(),
            width,
            offset,
            spaces.encode_utf16().count(),
            line,
        );
    }

    fn place(&mut self, unit: TextUnit<'_>, text: &mut Vec<TextRun>, line: &mut InlineLine) {
        let TextUnit {
            text: source_text,
            offset,
            space_before,
            breakable,
        } = unit;
        let transformed = match self.context.text.transform {
            crate::css::TextTransform::None => std::borrow::Cow::Borrowed(source_text),
            transform => std::borrow::Cow::Owned(transform.apply(source_text)),
        };
        let word = transformed.as_ref();
        let word_width = self.measure(word);
        let (content_x, content_width) = (self.context.content_x, self.context.content_width);
        if !line.has_content() {
            line.fit_to_floats(content_x, content_width);
            line.make_room(word_width, content_x, content_width);
        }
        let after_opening = line
            .fragments
            .last()
            .is_some_and(|fragment| matches!(fragment.edge, Some((_, true))));
        // a space before an element's first word belongs to the text before the element, in
        // that text's font
        let spaced = space_before && line.has_content();
        let mut space_width = match line.text_before_edges() {
            _ if !spaced => 0.0,
            Some(previous) if after_opening => measure_text(
                " ",
                previous.font_stack,
                previous.font_size,
                previous.font,
                previous.letter_spacing,
            ),
            _ => self.space,
        };
        if self.context.text.wrap
            && breakable
            && line.has_content()
            && line.overflows(line.used + space_width + word_width, content_width)
        {
            flush_line(line, text, content_x, content_width, self.context.align);
            // the space that broke the line is not drawn at the start of the next
            space_width = 0.0;
        }
        if space_width > 0.0 && after_opening {
            let space_level = self.space_level_at(offset, line);
            let same_level = line.text_before_edges().map(|previous| {
                if self.levels.is_none() || previous.level == space_level {
                    previous.text.push(' ');
                    previous.width += space_width;
                    (true, None)
                } else {
                    (
                        false,
                        Some((
                            previous.font,
                            previous.font_stack,
                            previous.font_size,
                            previous.letter_spacing,
                            previous.line_height,
                            previous.leading,
                            previous.baseline,
                            previous.shift,
                        )),
                    )
                }
            });
            if let Some((merged, split_props)) = same_level {
                if merged {
                    line.used += space_width;
                } else if let Some((
                    prev_font,
                    prev_stack,
                    prev_size,
                    prev_spacing,
                    prev_lh,
                    prev_leading,
                    prev_baseline,
                    prev_shift,
                )) = split_props
                {
                    let insert_at = line
                        .fragments
                        .iter()
                        .rposition(|f| f.edge.is_none())
                        .map_or(line.fragments.len(), |i| i + 1);
                    line.used += space_width;
                    line.fragments.insert(
                        insert_at,
                        InlineFragment {
                            text: " ".to_string(),
                            width: space_width,
                            font_size: prev_size,
                            letter_spacing: prev_spacing,
                            font_stack: prev_stack,
                            color: Color::transparent(),
                            font: prev_font,
                            node: None,
                            node_offset: 0,
                            source_len: 0,
                            rtl: false,
                            decoration: Default::default(),
                            line_height: prev_lh,
                            atomic: None,
                            edge: None,
                            level: space_level,
                            leading: prev_leading,
                            baseline: prev_baseline,
                            shift: prev_shift,
                        },
                    );
                }
                space_width = 0.0;
            }
        }
        let source_len = source_text.encode_utf16().count();
        // a word too wide for any line breaks between its characters when overflow-wrap allows
        if self.context.text.wrap
            && self.context.text.overflow_wrap != OverflowWrap::Normal
            && line.overflows(word_width, content_width)
            && word.chars().nth(1).is_some()
        {
            if space_width > 0.0 {
                let space_level = self.space_level_at(offset, line);
                self.push_at_level(" ".to_string(), space_width, offset, 0, space_level, line);
            }
            let mut piece = String::new();
            let mut piece_offset = offset;
            for character in word.chars() {
                let mut candidate = piece.clone();
                candidate.push(character);
                if !piece.is_empty()
                    && line.overflows(line.used + self.measure(&candidate), content_width)
                {
                    let width = self.measure(&piece);
                    let length = piece.encode_utf16().count();
                    self.push_segmented(
                        &std::mem::take(&mut piece),
                        width,
                        piece_offset,
                        length,
                        line,
                    );
                    piece_offset += length;
                    flush_line(line, text, content_x, content_width, self.context.align);
                }
                piece.push(character);
            }
            if !piece.is_empty() {
                let width = self.measure(&piece);
                let length = piece.encode_utf16().count();
                self.push_segmented(&piece, width, piece_offset, length, line);
            }
            return;
        }
        if self.levels.is_some() {
            if space_width > 0.0 {
                let space_level = self.space_level_at(offset, line);
                self.push_at_level(" ".to_string(), space_width, offset, 0, space_level, line);
            }
            self.push_segmented(word, word_width, offset, source_len, line);
            return;
        }
        let shown = if space_width > 0.0 {
            format!(" {word}")
        } else {
            word.to_string()
        };
        let width = if space_width > 0.0 {
            self.measure(&shown)
        } else {
            word_width
        };
        self.push(shown, width, offset, source_len, line);
    }

    fn space_level_at(&self, offset: usize, line: &InlineLine) -> u8 {
        self.levels.as_ref().map_or(line.base_level(), |levels| {
            let rel = offset.saturating_sub(self.source.offset);
            if rel > 0 {
                levels.get(rel - 1).copied().unwrap_or(line.base_level())
            } else {
                line.trailing_space_level
            }
        })
    }

    // splits a word across bidi level changes so mixed runs reorder inside a single word
    fn push_segmented(
        &self,
        word: &str,
        word_width: f32,
        offset: usize,
        source_len: usize,
        line: &mut InlineLine,
    ) {
        let Some(levels) = &self.levels else {
            self.push(word.to_string(), word_width, offset, source_len, line);
            return;
        };
        let rel = offset.saturating_sub(self.source.offset);
        let fallback = line.base_level();
        let mut chars = word.char_indices();
        let Some((first_byte, first_ch)) = chars.next() else {
            return;
        };
        let mut run_byte_start = first_byte;
        let mut run_utf16_start = 0usize;
        let mut run_utf16_len = first_ch.len_utf16();
        let mut run_level = levels.get(rel).copied().unwrap_or(fallback);
        let mut utf16_pos = run_utf16_len;
        let mut split = false;
        for (byte_idx, ch) in chars {
            let lvl = levels.get(rel + utf16_pos).copied().unwrap_or(fallback);
            let ulen = ch.len_utf16();
            if lvl != run_level {
                split = true;
                let sub = &word[run_byte_start..byte_idx];
                let width = self.measure(sub);
                self.push_at_level(
                    sub.to_string(),
                    width,
                    offset + run_utf16_start,
                    run_utf16_len,
                    run_level,
                    line,
                );
                run_byte_start = byte_idx;
                run_utf16_start = utf16_pos;
                run_utf16_len = ulen;
                run_level = lvl;
            } else {
                run_utf16_len += ulen;
            }
            utf16_pos += ulen;
        }
        if !split {
            self.push_at_level(
                word.to_string(),
                word_width,
                offset,
                source_len,
                run_level,
                line,
            );
        } else {
            let sub = &word[run_byte_start..];
            let width = self.measure(sub);
            self.push_at_level(
                sub.to_string(),
                width,
                offset + run_utf16_start,
                run_utf16_len,
                run_level,
                line,
            );
        }
    }

    fn push(
        &self,
        shown: String,
        width: f32,
        offset: usize,
        source_len: usize,
        line: &mut InlineLine,
    ) {
        let level = self.levels.as_ref().map_or(line.base_level(), |levels| {
            levels
                .get(offset.saturating_sub(self.source.offset))
                .copied()
                .unwrap_or(line.base_level())
        });
        self.push_at_level(shown, width, offset, source_len, level, line);
    }

    fn push_at_level(
        &self,
        shown: String,
        width: f32,
        offset: usize,
        source_len: usize,
        level: u8,
        line: &mut InlineLine,
    ) {
        line.used += width;
        line.height = line.height.max(self.context.line_height);
        let (color, decoration) = self.context.glyph_paint();
        line.fragments.push(InlineFragment {
            text: shown,
            width,
            font_size: self.context.font_size,
            letter_spacing: self.letter_spacing,
            font_stack: self.context.text.family,
            color,
            font: self.font,
            node: self.source.node,
            node_offset: offset,
            source_len,
            rtl: false,
            decoration,
            line_height: self.context.line_height,
            atomic: None,
            edge: None,
            level,
            leading: self.leading,
            baseline: line_extent(
                self.context.line_height,
                self.context.text.family,
                self.context.font_size,
            )
            .0,
            shift: LineShift::Raise(self.context.raise),
        });
    }
}

fn has_out_of_flow_descendant(layout_box: &LayoutBox) -> bool {
    layout_box
        .children
        .iter()
        .any(|child| child.position.is_out_of_flow() || has_out_of_flow_descendant(child))
}

// lays out an inline-block or replaced element as a block, then places it on the line
fn append_atomic(
    input: InlineElementInput<'_>,
    style: &Style,
    text: &mut Vec<TextRun>,
    line: &mut InlineLine,
) {
    let InlineElementInput {
        node,
        parent,
        context,
        stylesheet,
        style_state,
        viewport,
        containing_block,
        track_viewport,
    } = input;
    let font_size = style
        .font_size
        .resolve(parent.font_size, parent.font_size)
        .unwrap_or(parent.font_size)
        .max(0.0);
    // an auto width shrinks to the content, as inline-block sizing requires
    let containing_width =
        if style.width == crate::css::Length::Auto && style.aspect_ratio.is_none() {
            max_content_width(MaxContentInput {
                node,
                stylesheet,
                style_state,
                parent: parent.clone(),
                containing_width: context.content_width,
                own_width: true,
                definite: true,
                pre_style: None,
            })
            .min(context.content_width)
        } else {
            context.content_width
        };
    let use_flow_origin = style.content_visibility == ContentVisibility::Auto;
    let atomic_input = ElementLayoutInput {
        node,
        containing_x: if use_flow_origin {
            context.content_x + line.left + line.used
        } else {
            0.0
        },
        containing_y: if use_flow_origin { line.y } else { 0.0 },
        containing_width,
        containing_height: None,
        size_override: (None, None),
        floats: None,
        list_ordinal: 1,
        parent,
        context: LayoutContext {
            viewport,
            containing_block,
            mode: LayoutMode::Flow,
            stylesheet,
            style_state,
            track_viewport,
        },
        pre_style: None,
    };
    let Some(mut laid_out) = layout_element(atomic_input.clone()) else {
        return;
    };
    // fall back to flow origin when an out-of-flow descendant or auto visibility depends on it
    if !use_flow_origin && (has_out_of_flow_descendant(&laid_out) || laid_out.has_auto_visibility) {
        let Some(exact) = layout_element(ElementLayoutInput {
            containing_x: context.content_x + line.left + line.used,
            containing_y: line.y,
            ..atomic_input
        }) else {
            return;
        };
        laid_out = exact;
    }
    let outer_width = laid_out.rect.width + laid_out.margin.left + laid_out.margin.right;
    let outer_height = laid_out.rect.height + laid_out.margin.top + laid_out.margin.bottom;
    if !line.has_content() {
        line.fit_to_floats(context.content_x, context.content_width);
        line.make_room(outer_width, context.content_x, context.content_width);
    }
    // a collapsed space before the box is drawn unless the line breaks there
    if line.trailing_space && line.has_content() {
        let font = context.font();
        let space = match line.text_before_edges() {
            Some(previous) => measure_text(
                " ",
                previous.font_stack,
                previous.font_size,
                previous.font,
                previous.letter_spacing,
            ),
            None => measure_text(" ", context.text.family, context.font_size, font, 0.0),
        };
        if !line.overflows(line.used + space + outer_width, context.content_width) {
            if line.bidi.is_none()
                && let Some(previous) = line.text_before_edges()
            {
                previous.text.push(' ');
                previous.width += space;
            } else {
                let space_level = if line.bidi.is_some() {
                    line.trailing_space_level
                } else {
                    line.base_level()
                };
                line.fragments.push(InlineFragment {
                    text: " ".to_string(),
                    width: space,
                    font_size: context.font_size,
                    letter_spacing: 0.0,
                    font_stack: context.text.family,
                    color: Color::transparent(),
                    font,
                    node: None,
                    node_offset: 0,
                    source_len: 0,
                    rtl: false,
                    decoration: Default::default(),
                    line_height: context.line_height,
                    atomic: None,
                    edge: None,
                    level: space_level,
                    leading: half_leading(
                        context.line_height,
                        context.text.family,
                        context.font_size,
                    ),
                    baseline: line_extent(
                        context.line_height,
                        context.text.family,
                        context.font_size,
                    )
                    .0,
                    shift: LineShift::Raise(context.raise),
                });
            }
            line.used += space;
        }
    }
    if line.has_content() && line.overflows(line.used + outer_width, context.content_width) {
        flush_line(
            line,
            text,
            context.content_x,
            context.content_width,
            context.align,
        );
    }
    // a replaced box, an inline-block that clips or a box with no line of text sits on its
    // bottom margin edge; inline-block takes its last line, the other inline boxes their first
    // a text control keeps the baseline of its text however it clips, and a flex container
    // takes the baseline of its first item, which without a line of text is its bottom edge
    let control = matches!(node.name(), "input" | "textarea" | "select" | "button");
    let clipped = style.display == Display::InlineBlock && style.overflow.clips() && !control;
    let baseline = (!clipped && !node.replaced())
        .then(|| match style.display {
            Display::InlineBlock => last_baseline(&laid_out),
            Display::InlineFlex => laid_out
                .children
                .iter()
                .find(|child| !child.position.is_out_of_flow())
                .map(|item| first_baseline(item).unwrap_or(item.rect.y + item.rect.height))
                .or_else(|| first_baseline(&laid_out)),
            _ => first_baseline(&laid_out),
        })
        .flatten()
        .map_or(outer_height, |baseline| {
            laid_out.margin.top + baseline - laid_out.rect.y
        });
    // chrome's themed checkbox, radio and slider sit on their border edge, their bottom
    // margin hanging below the baseline
    let themed = !style.appearance_none
        && node.name() == "input"
        && node.element().is_some_and(|element| {
            element.attr("type").is_some_and(|kind| {
                ["checkbox", "radio", "range"]
                    .iter()
                    .any(|themed| kind.eq_ignore_ascii_case(themed))
            })
        });
    let baseline = if themed {
        outer_height - laid_out.margin.bottom
    } else {
        baseline
    };
    let line_height = used_line_height(style, font_size);
    let shift = vertical_shift(
        style.vertical_align,
        &context,
        (outer_height, baseline),
        (font_size, line_height),
    );
    let atomic_level = line.take_atomic_level();
    line.used += outer_width;
    line.height = line.height.max(outer_height);
    line.trailing_space = false;
    line.fragments.push(InlineFragment {
        text: String::new(),
        width: outer_width,
        font_size,
        letter_spacing: 0.0,
        font_stack: context.text.family,
        color: Color::transparent(),
        font: FontStyle::NORMAL,
        node: None,
        node_offset: 0,
        source_len: 0,
        rtl: false,
        decoration: Default::default(),
        line_height: outer_height,
        atomic: Some(Box::new(laid_out)),
        edge: None,
        level: atomic_level,
        leading: 0.0,
        baseline,
        shift,
    });
}

fn flush_line(
    line: &mut InlineLine,
    text: &mut Vec<TextRun>,
    content_x: f32,
    content_width: f32,
    align: TextAlign,
) {
    if !line.has_content() {
        return;
    }
    let available = line.available(content_width);
    let truncated = line.ellipsis && line.used > available + 0.5;
    if truncated {
        truncate_with_ellipsis(line, available);
    }
    let end = (available - line.used).max(0.0);
    // overflowing lines start-align even after text-overflow: ellipsis shortens them
    let offset = if truncated {
        if line.rtl { end } else { 0.0 }
    } else {
        match (align, line.rtl) {
            (TextAlign::Left, _) | (TextAlign::Start, false) | (TextAlign::End, true) => 0.0,
            (TextAlign::Center, _) => end / 2.0,
            _ => end,
        }
    };
    let mut x = content_x + line.left + offset;
    let line_start = x;
    let (mut above, mut below) = match line.strut {
        LineStrut::Resolved(a, b) => (a, b),
        LineStrut::Pending(lh, family, fs) => {
            let (a, b) = line_extent(lh, family, fs);
            line.strut = LineStrut::Resolved(a, b);
            (a, b)
        }
    };
    let mut pinned = 0.0_f32;
    for fragment in line
        .fragments
        .iter()
        .filter(|fragment| fragment.edge.is_none())
    {
        match fragment.shift {
            LineShift::Raise(raise) => {
                above = above.max(fragment.baseline + raise);
                below = below.max(fragment.line_height - fragment.baseline - raise);
            }
            LineShift::Top | LineShift::Bottom => pinned = pinned.max(fragment.line_height),
        }
    }
    let height = (above + below).max(pinned);
    let baseline_y = line.y + above;
    let mut active = line.open_inlines.clone();
    let mut open_edges: HashMap<usize, (f32, f32)> = HashMap::default();
    let mut close_edges: HashMap<usize, (f32, f32)> = HashMap::default();
    let mut fragments = std::mem::take(&mut line.fragments);
    if line.rtl || fragments.iter().any(|fragment| fragment.level > 0) {
        fragments = visual_fragments(fragments, line.base_level());
    }
    for fragment in fragments {
        if let Some((decoration, opening)) = fragment.edge {
            if opening {
                open_edges.insert(decoration, (x, x + fragment.width));
            } else {
                close_edges.insert(decoration, (x, x + fragment.width));
            }
            if !active.contains(&decoration) {
                active.push(decoration);
            }
            x += fragment.width;
            continue;
        }
        let top = match fragment.shift {
            LineShift::Raise(raise) => baseline_y - raise - fragment.baseline,
            LineShift::Top => line.y,
            LineShift::Bottom => line.y + height - fragment.line_height,
        };
        if let Some(mut atomic) = fragment.atomic {
            let outer_x = atomic.rect.x - atomic.margin.left;
            let outer_y = atomic.rect.y - atomic.margin.top;
            translate_layout_box(&mut atomic, x - outer_x, top - outer_y);
            line.placed.push(*atomic);
            x += fragment.width;
            continue;
        }
        text.push(TextRun {
            y: top + fragment.leading,
            text: fragment.text,
            x,
            width: fragment.width,
            font_size: fragment.font_size,
            letter_spacing: fragment.letter_spacing,
            font_stack: fragment.font_stack,
            color: fragment.color,
            font: fragment.font,
            node: fragment.node,
            node_offset: fragment.node_offset,
            source_len: fragment.source_len,
            rtl: fragment.rtl,
            writing_mode: crate::css::WritingMode::HorizontalTb,
            text_orientation: crate::css::TextOrientation::Mixed,
            decoration: fragment.decoration,
        });
        x += fragment.width;
    }
    for &decoration in &active {
        let margin = line.decorations[decoration].margin;
        let (start, end, first, last) =
            match (open_edges.get(&decoration), close_edges.get(&decoration)) {
                (Some(&(open_x, open_end)), Some(&(close_x, close_end))) => {
                    if open_x <= close_x {
                        (open_x + margin.left, close_end - margin.right, true, true)
                    } else {
                        (close_x + margin.left, open_end - margin.right, true, true)
                    }
                }
                (Some(&(open_x, open_end)), None) => {
                    if line.rtl {
                        (line_start, open_end - margin.right, false, true)
                    } else {
                        (open_x + margin.left, x, true, false)
                    }
                }
                (None, Some(&(close_x, close_end))) => {
                    if line.rtl {
                        (close_x + margin.left, x, true, false)
                    } else {
                        (line_start, close_end - margin.right, false, true)
                    }
                }
                (None, None) => (line_start, x, false, false),
            };
        let fragment = inline_fragment_box(
            &line.decorations[decoration],
            (start, end),
            (first, last),
            {
                let decoration = &line.decorations[decoration];
                baseline_y
                    - decoration.raise
                    - crate::font::active_fonts()
                        .ascent(decoration.style.font_family, decoration.font_size)
            },
        );
        line.placed.push(fragment);
    }
    line.open_inlines = active
        .into_iter()
        .filter(|decoration| !close_edges.contains_key(decoration))
        .collect();
    line.y += height.max(0.0);
    line.used = 0.0;
    line.height = 0.0;
    line.fit_to_floats(content_x, content_width);
}

// one line's part of an inline element: its content area with padding and border around it,
// and the left and right edges only where the element starts and ends
fn inline_fragment_box(
    decoration: &InlineDecoration,
    (start, end): (f32, f32),
    (first, last): (bool, bool),
    text_top: f32,
) -> LayoutBox {
    let InlineDecoration {
        node,
        tag,
        style,
        font_size,
        padding,
        border,
        ..
    } = decoration;
    let border = ResolvedEdges {
        left: if first { border.left } else { 0.0 },
        right: if last { border.right } else { 0.0 },
        ..*border
    };
    let content_height = crate::font::active_fonts().content_height(style.font_family, *font_size);
    let rect = Rect {
        x: start,
        y: text_top - padding.top - border.top,
        width: (end - start).max(0.0),
        height: content_height + padding.top + padding.bottom + border.top + border.bottom,
    };
    let mut fragment = anonymous_box(
        *node,
        rect,
        Vec::new(),
        (*font_size, style.cursor),
        decoration.opacity,
    );
    fragment.tag = tag.clone();
    fragment.inline = true;
    fragment.visible = style.visibility == Visibility::Visible;
    fragment.pointer_events = style.pointer_events;
    fragment.selectable = style.selectable;
    fragment.background = style.background;
    fragment.backgrounds = style.layers();
    fragment.border = BoxBorder {
        widths: border,
        ..BoxBorder::of(style)
    };
    let radii = resolve_corner_radii(style.border_radius, rect.width, rect.height, *font_size);
    fragment.radii = [
        if first { radii[0] } else { (0.0, 0.0) },
        if last { radii[1] } else { (0.0, 0.0) },
        if last { radii[2] } else { (0.0, 0.0) },
        if first { radii[3] } else { (0.0, 0.0) },
    ];
    fragment.outline = box_outline(style);
    fragment
}

// a marker outside the content box, level with the first line: a drawn bullet, or the item's
// number or custom counter-style text
fn outside_marker(
    style: &Style,
    render: MarkerRender,
    node: NodeId,
    (content_x, content_y, content_width): (f32, f32, f32),
    (font_size, line_height): (f32, f32),
    rtl: bool,
) -> LayoutBox {
    let color = text_color(style);
    let gap = font_size * 0.5;
    match render {
        MarkerRender::Text(raw_label) => {
            let label = style.text_transform.apply(&raw_label);
            let font = font_style(style, font_size);
            let letter_spacing = style
                .letter_spacing
                .resolve(font_size, font_size)
                .unwrap_or(0.0);
            let width = measure_text(&label, style.font_family, font_size, font, letter_spacing);
            let marker_line_height = used_line_height(style, font_size).max(line_height);
            let x = if rtl {
                content_x + content_width + gap
            } else {
                content_x - gap - width
            };
            let rect = Rect {
                x,
                y: content_y + half_leading(marker_line_height, style.font_family, font_size),
                width,
                height: marker_line_height,
            };
            let run = TextRun {
                text: label,
                x: rect.x,
                y: rect.y,
                width,
                font_size,
                letter_spacing,
                font_stack: style.font_family,
                color,
                font,
                node: None,
                node_offset: 0,
                source_len: 0,
                rtl: style.rtl,
                writing_mode: crate::css::WritingMode::HorizontalTb,
                text_orientation: crate::css::TextOrientation::Mixed,
                decoration: style.text_decoration,
            };
            let mut marker = anonymous_box(node, rect, vec![run], (font_size, style.cursor), 1.0);
            marker.tag = "::marker".to_string();
            marker
        }
        MarkerRender::Bullet(kind) => {
            let size = bullet_size(font_size);
            let x = if rtl {
                content_x + content_width + gap
            } else {
                content_x - gap - size
            };
            bullet_marker(
                style,
                kind,
                node,
                Rect {
                    x,
                    y: content_y + (line_height - size) / 2.0,
                    width: size,
                    height: size,
                },
                font_size,
            )
        }
    }
}

fn bullet_size(font_size: f32) -> f32 {
    (font_size * 0.35).max(3.0)
}

// a disc, circle or square drawn as a box, so it needs no glyph from the font
fn bullet_marker(
    style: &Style,
    kind: BulletKind,
    node: NodeId,
    rect: Rect,
    font_size: f32,
) -> LayoutBox {
    let color = text_color(style);
    let size = rect.width;
    let mut marker = anonymous_box(node, rect, Vec::new(), (font_size, style.cursor), 1.0);
    marker.tag = "::marker".to_string();
    let round = [(size / 2.0, size / 2.0); 4];
    match kind {
        BulletKind::Disc => {
            marker.background = color;
            marker.radii = round;
        }
        BulletKind::Circle => {
            let width = (size / 5.0).max(1.0);
            marker.radii = round;
            marker.border = BoxBorder {
                widths: ResolvedEdges {
                    top: width,
                    right: width,
                    bottom: width,
                    left: width,
                },
                styles: [BorderStyle::Solid; 4],
                colors: [color; 4],
            };
        }
        BulletKind::Square => marker.background = color,
    }
    marker
}

// L2 of the bidi algorithm over a line's fragments: runs reverse by level, and right-to-left
// text reads backwards, with mirrored brackets
fn visual_fragments(fragments: Vec<InlineFragment>, base: u8) -> Vec<InlineFragment> {
    // trailing spaces and flanking edges go back to the paragraph level, as l1 asks
    let mut levels = fragments
        .iter()
        .map(|fragment| fragment.level)
        .collect::<Vec<_>>();
    for (index, fragment) in fragments.iter().enumerate().rev() {
        if fragment.edge.is_some() || (fragment.atomic.is_none() && fragment.text.trim().is_empty())
        {
            levels[index] = base;
        } else {
            break;
        }
    }
    let order = visual_order(&levels);
    let mut slots = fragments.into_iter().map(Some).collect::<Vec<_>>();
    order
        .into_iter()
        .filter_map(|index| {
            let mut fragment = slots[index].take()?;
            if levels[index] % 2 == 1 && fragment.atomic.is_none() && fragment.edge.is_none() {
                if crate::font::active_fonts().is_builtin() {
                    fragment.text = reversed_for_display(&fragment.text);
                } else {
                    // shaping needs logical order, so the run is drawn backwards instead; in a
                    // left-to-right paragraph a leading space glued onto a word stays on the left
                    if base.is_multiple_of(2)
                        && fragment.text.len() > 1
                        && let Some(rest) = fragment.text.strip_prefix(' ')
                    {
                        fragment.text = format!("{rest} ");
                    }
                    fragment.rtl = true;
                }
            }
            Some(fragment)
        })
        .collect()
}

// characters in reverse with each base kept before its marks, brackets mirrored; a space
// that joins the piece to what comes before stays in front
fn reversed_for_display(text: &str) -> String {
    let (lead, text) = match text.strip_prefix(' ') {
        Some(rest) => (" ", rest),
        None => ("", text),
    };
    let mut clusters: Vec<String> = Vec::new();
    for character in text.chars() {
        match clusters.last_mut() {
            Some(cluster) if bidi_class(character) == BidiClass::Nsm => cluster.push(character),
            _ => clusters.push(mirrored(character).to_string()),
        }
    }
    lead.to_string() + &clusters.into_iter().rev().collect::<String>()
}

// cuts a line that overflows its clipping block where an ellipsis still fits, and ends it
// with one in the style of the last text kept
fn truncate_with_ellipsis(line: &mut InlineLine, available: f32) {
    let measure = |text: &str, fragment: &InlineFragment| {
        measure_text(
            text,
            fragment.font_stack,
            fragment.font_size,
            fragment.font,
            fragment.letter_spacing,
        )
    };
    let Some(template) = line
        .fragments
        .iter()
        .rev()
        .find(|fragment| fragment.edge.is_none() && fragment.atomic.is_none())
        .map(clone_text_fragment)
    else {
        return;
    };
    let ellipsis = "\u{2026}";
    let ellipsis_width = measure(ellipsis, &template);
    let limit = (available - ellipsis_width).max(0.0);
    let mut used = 0.0;
    let mut kept = Vec::new();
    for mut fragment in std::mem::take(&mut line.fragments) {
        if used + fragment.width <= limit {
            used += fragment.width;
            kept.push(fragment);
            continue;
        }
        if fragment.edge.is_none() && fragment.atomic.is_none() {
            // as many whole characters of the crossing piece as fit
            let mut cut = String::new();
            for character in fragment.text.chars() {
                cut.push(character);
                if used + measure(&cut, &fragment) > limit {
                    cut.pop();
                    break;
                }
            }
            if !cut.is_empty() {
                fragment.width = measure(&cut, &fragment);
                fragment.source_len = cut.encode_utf16().count().min(fragment.source_len);
                fragment.text = cut;
                used += fragment.width;
                kept.push(fragment);
            }
        }
        break;
    }
    kept.push(InlineFragment {
        text: ellipsis.to_string(),
        width: ellipsis_width,
        node: None,
        source_len: 0,
        ..template
    });
    line.fragments = kept;
    line.used = used + ellipsis_width;
}

fn clone_text_fragment(fragment: &InlineFragment) -> InlineFragment {
    InlineFragment {
        text: fragment.text.clone(),
        width: fragment.width,
        font_size: fragment.font_size,
        letter_spacing: fragment.letter_spacing,
        font_stack: fragment.font_stack,
        color: fragment.color,
        font: fragment.font,
        node: fragment.node,
        node_offset: fragment.node_offset,
        source_len: fragment.source_len,
        rtl: fragment.rtl,
        decoration: fragment.decoration,
        line_height: fragment.line_height,
        atomic: None,
        edge: None,
        level: fragment.level,
        leading: fragment.leading,
        baseline: fragment.baseline,
        shift: fragment.shift,
    }
}

// takes a float out of the line and puts it as high and as far to its side as the floats
// already there allow, beside the current line when it fits
fn place_float(input: InlineElementInput<'_>, style: &Style, line: &mut InlineLine) {
    let InlineElementInput {
        node,
        parent,
        context,
        stylesheet,
        style_state,
        viewport,
        containing_block,
        track_viewport,
    } = input;
    let Some(floats) = line.floats.clone() else {
        return;
    };
    let (content_x, content_width) = (context.content_x, context.content_width);
    // an auto width shrinks to fit, as for inline-blocks
    let containing_width = if style.width == Length::Auto && style.aspect_ratio.is_none() {
        let measure = |minimum: bool| {
            intrinsic_width(
                MaxContentInput {
                    node,
                    stylesheet,
                    style_state,
                    parent: parent.clone(),
                    containing_width: content_width,
                    own_width: true,
                    definite: true,
                    pre_style: None,
                },
                minimum,
            )
        };
        measure(false).min(content_width.max(measure(true)))
    } else {
        content_width
    };
    let Some(mut laid_out) = layout_element(ElementLayoutInput {
        node,
        containing_x: 0.0,
        containing_y: 0.0,
        containing_width,
        containing_height: None,
        size_override: (None, None),
        floats: None,
        list_ordinal: 1,
        parent,
        context: LayoutContext {
            viewport,
            containing_block,
            mode: LayoutMode::Flow,
            stylesheet,
            style_state,
            track_viewport,
        },
        pre_style: None,
    }) else {
        return;
    };
    let margin = laid_out.margin;
    let outer = (
        laid_out.rect.width + margin.left + margin.right,
        laid_out.rect.height + margin.top + margin.bottom,
    );
    let mut y = line.y;
    if let Some(top) = floats.lowest_top() {
        y = y.max(top);
    }
    if let Some(clear_to) = floats.clearance(style.clear) {
        y = y.max(clear_to);
    }
    loop {
        let (left, right) = floats.insets(y, outer.1, content_x, content_width);
        let beside_line = y < line.y + line.band && line.has_content();
        let used = if beside_line { line.used } else { 0.0 };
        if outer.0 <= content_width - left - right - used + 0.01 {
            break;
        }
        if let Some(bottom) = floats.next_bottom(y, outer.1) {
            y = bottom;
        } else if beside_line {
            y = line.y + line.height.max(line.band);
        } else {
            break;
        }
    }
    let (left, right) = floats.insets(y, outer.1, content_x, content_width);
    let x = if style.float == Float::Left {
        content_x + left
    } else {
        content_x + content_width - right - outer.0
    };
    let shift = (
        x + margin.left - laid_out.rect.x,
        y + margin.top - laid_out.rect.y,
    );
    translate_layout_box(&mut laid_out, shift.0, shift.1);
    laid_out.floated = true;
    floats.placed.borrow_mut().push((
        Rect {
            x,
            y,
            width: outer.0,
            height: outer.1,
        },
        style.float,
    ));
    line.placed.push(laid_out);
    let (left, right) = floats.insets(line.y, line.band, content_x, content_width);
    if !line.has_content() {
        (line.left, line.right) = (left, right);
    } else {
        // content already on the line keeps its place, and the rest of the line narrows
        line.left = line.left.max(left);
        line.right = line.right.max(right);
    }
}

// a height, where a percentage resolves only against a definite containing height
fn resolve_height(length: Length, containing_height: Option<f32>, font_size: f32) -> Option<f32> {
    if length.has_percent() {
        length.resolve(containing_height?, font_size)
    } else {
        length.resolve(0.0, font_size)
    }
}

// margins may be negative, and auto reads as zero until a layout mode gives it a size
#[inline]
fn resolve_margins(edges: Edges, containing_width: f32, font_size: f32) -> ResolvedEdges {
    let side = |length: Length| length.resolve(containing_width, font_size).unwrap_or(0.0);
    ResolvedEdges {
        top: side(edges.top),
        right: side(edges.right),
        bottom: side(edges.bottom),
        left: side(edges.left),
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct MarginCollapse {
    pos: f32,
    neg: f32,
}

impl MarginCollapse {
    #[inline]
    fn of(margin: f32) -> Self {
        Self {
            pos: margin.max(0.0),
            neg: margin.min(0.0),
        }
    }

    #[inline]
    fn from_total_and_neg(total: f32, neg: f32) -> Self {
        let neg = neg.min(total).min(0.0);
        Self {
            pos: (total - neg).max(0.0),
            neg,
        }
    }

    #[inline]
    fn join(self, other: Self) -> Self {
        Self {
            pos: self.pos.max(other.pos),
            neg: self.neg.min(other.neg),
        }
    }

    #[inline]
    fn total(self) -> f32 {
        self.pos + self.neg
    }
}

impl LayoutBox {
    #[inline]
    fn row_baseline(&self) -> Option<f32> {
        match self.flow_meta {
            BoxFlowMeta::RowBaseline(offset) => Some(offset),
            _ => None,
        }
    }

    #[inline]
    fn is_self_collapsing(&self) -> bool {
        matches!(self.flow_meta, BoxFlowMeta::SelfCollapsing(_))
    }

    #[inline]
    fn bottom_collapse(&self) -> MarginCollapse {
        let neg = match self.flow_meta {
            BoxFlowMeta::BottomMarginNeg(neg) | BoxFlowMeta::SelfCollapsing(neg) => neg,
            _ => 0.0,
        };
        MarginCollapse::from_total_and_neg(self.margin.bottom, neg)
    }
}

struct LeadingScan {
    margin: MarginCollapse,
    any: bool,
    all_self_collapsing: bool,
    had_in_flow_block: bool,
}

struct FlowTopInfo {
    top: MarginCollapse,
    through: MarginCollapse,
    self_collapsing: bool,
}

// whether a block is of a kind that lets its children's margins through its edges; its
// border, padding and height decide the rest
fn margins_pass_through(node: Subject<'_>, style: &Style) -> bool {
    node.own().is_some()
        && !establishes_formatting_context(style)
        && !(style.display == Display::ListItem && style.list_inside)
        && node.document.document_element() != Some(node.node)
        && node.document.shadow_root(node.node).is_none()
        && node.svg_root().is_none()
        && !matches!(
            node.name(),
            "textarea"
                | "select"
                | "canvas"
                | "video"
                | "input"
                | "button"
                | "img"
                | "iframe"
                | "progress"
                | "meter"
                | "audio"
                | "embed"
                | "object"
        )
}

// walks leading in-flow block children whose top margins reach this block's top edge,
// continuing past self-collapsing empty blocks
fn scan_leading_children(
    node: Subject<'_>,
    style: &Style,
    font_size: f32,
    width: f32,
    containing_height: Option<f32>,
    styles: (&Stylesheet, &StyleState),
) -> LeadingScan {
    let (stylesheet, style_state) = styles;
    let raw = node.document.children(node.node);
    let mut margin = MarginCollapse::default();
    let mut any = false;
    let mut all_self_collapsing = true;
    let mut had_in_flow_block = false;
    let mut parent: Option<ParentStyle> = None;
    for &child_id in raw {
        match node.document.kind(child_id) {
            Some(crate::dom::NodeKind::Text(text))
                if text.is_empty()
                    || (style.space_collapse == SpaceCollapse::Collapse
                        && text.trim().is_empty()) =>
            {
                continue;
            }
            Some(crate::dom::NodeKind::Element(_)) => {}
            Some(crate::dom::NodeKind::Text(_)) => {
                all_self_collapsing = false;
                break;
            }
            _ => continue,
        }
        let parent = parent.get_or_insert_with(|| ParentStyle {
            font_size,
            color: style.color,
            weight: style.font_weight,
            text: SharedText::of(&inherited_text(style)),
            opacity: 1.0,
        });
        let child = Subject::new(node.document, child_id);
        let child_style = stylesheet.style_for_rc(child.style_context(parent, style_state));
        if child_style.display == Display::None
            || child_style.position.is_out_of_flow()
            || child_style.float != Float::None
        {
            continue;
        }
        // text on a line of its own, or a child moved clear of floats, keeps the margins apart
        if child_style.display.is_inline_level() || child_style.clear != Clear::None {
            all_self_collapsing = false;
            break;
        }
        had_in_flow_block = true;
        let child_font_size = child_style
            .font_size
            .resolve(font_size, font_size)
            .unwrap_or(font_size)
            .max(0.0);
        let info = flow_top_info(
            child,
            &child_style,
            child_font_size,
            width,
            containing_height,
            styles,
        );
        if info.self_collapsing {
            margin = if any {
                margin.join(info.through)
            } else {
                info.through
            };
            any = true;
        } else {
            margin = if any { margin.join(info.top) } else { info.top };
            any = true;
            all_self_collapsing = false;
            break;
        }
    }
    LeadingScan {
        margin,
        any,
        all_self_collapsing,
        had_in_flow_block,
    }
}

// the top margin a block child shows above it and whether margins collapse through it
fn flow_top_info(
    node: Subject<'_>,
    style: &Style,
    font_size: f32,
    width: f32,
    containing_height: Option<f32>,
    styles: (&Stylesheet, &StyleState),
) -> FlowTopInfo {
    let (stylesheet, style_state) = styles;
    let own_top = style.margin.top.resolve(width, font_size).unwrap_or(0.0);
    let own_top_collapse = MarginCollapse::of(own_top);
    let border = used_border(style);
    let padding_top = style
        .padding
        .top
        .resolve(width, font_size)
        .unwrap_or(0.0)
        .max(0.0);
    if !margins_pass_through(node, style) || border.top != 0.0 || padding_top != 0.0 {
        return FlowTopInfo {
            top: own_top_collapse,
            through: own_top_collapse,
            self_collapsing: false,
        };
    }
    let generated = node.generated_content(stylesheet, style_state);
    if generated[0].is_some() {
        return FlowTopInfo {
            top: own_top_collapse,
            through: own_top_collapse,
            self_collapsing: false,
        };
    }
    let padding_bottom = style
        .padding
        .bottom
        .resolve(width, font_size)
        .unwrap_or(0.0)
        .max(0.0);
    let vertical_inner = border.top + border.bottom + padding_top + padding_bottom;
    let inner_height = |size: f32| {
        if style.box_sizing == crate::css::BoxSizing::BorderBox {
            (size - vertical_inner).max(0.0)
        } else {
            size
        }
    };
    let min_height = resolve_height(style.min_height, containing_height, font_size)
        .map(inner_height)
        .unwrap_or(0.0);
    let unclamped_height =
        resolve_height(style.height, containing_height, font_size).map(inner_height);
    let max_height = resolve_height(style.max_height, containing_height, font_size)
        .map(inner_height)
        .unwrap_or(f32::INFINITY);
    let child_containing_height =
        unclamped_height.map(|height| height.min(max_height).max(min_height));
    let scan = scan_leading_children(
        node,
        style,
        font_size,
        width,
        child_containing_height,
        styles,
    );
    let top = if scan.any {
        own_top_collapse.join(scan.margin)
    } else {
        own_top_collapse
    };
    let self_collapsing = scan.all_self_collapsing
        && border.bottom == 0.0
        && padding_bottom == 0.0
        && style.aspect_ratio.is_none()
        && min_height == 0.0
        && generated[1].is_none()
        && if scan.had_in_flow_block {
            unclamped_height.is_none()
        } else {
            unclamped_height.is_none_or(|h| h == 0.0)
        };
    let through = if self_collapsing {
        let own_bottom = style.margin.bottom.resolve(width, font_size).unwrap_or(0.0);
        top.join(MarginCollapse::of(own_bottom))
    } else {
        top
    };
    FlowTopInfo {
        top,
        through,
        self_collapsing,
    }
}

fn collapse_margins(first: f32, second: f32) -> f32 {
    first.max(second).max(0.0) + first.min(second).min(0.0)
}

#[inline]
pub(crate) fn resolve_edges(edges: Edges, containing_width: f32, font_size: f32) -> ResolvedEdges {
    ResolvedEdges {
        top: edges
            .top
            .resolve(containing_width, font_size)
            .unwrap_or(0.0)
            .max(0.0),
        right: edges
            .right
            .resolve(containing_width, font_size)
            .unwrap_or(0.0)
            .max(0.0),
        bottom: edges
            .bottom
            .resolve(containing_width, font_size)
            .unwrap_or(0.0)
            .max(0.0),
        left: edges
            .left
            .resolve(containing_width, font_size)
            .unwrap_or(0.0)
            .max(0.0),
    }
}

// a frame that only moves the clock keeps the boxes of the last layout when every element in
// motion animates paint-only properties; it gives up when a box did not take those values from
// its own style, which leaves a full layout to get it right
pub(crate) fn repaint_motion(
    document: &Document,
    stylesheet: &Stylesheet,
    viewport: Size,
    [last_state, next_state]: [&StyleState; 2],
    (nodes, last): (&std::collections::BTreeSet<NodeId>, &LayoutDocument),
) -> Option<LayoutDocument> {
    let _viewport_environment = crate::css::use_layout_environment(crate::css::LayoutEnvironment {
        viewport,
        root_font_size: 16.0,
    });
    let root_font = {
        let _styles = crate::css::memoize_styles();
        root_font_size(document, stylesheet, viewport, next_state)
    };
    let _root_environment = crate::css::use_layout_environment(crate::css::LayoutEnvironment {
        viewport,
        root_font_size: root_font,
    });
    let mut styles = HashMap::default();
    {
        let _styles = crate::css::memoize_styles();
        for &node in nodes {
            // their backgrounds reach the canvas, which a box patch does not
            if document
                .element(node)
                .is_none_or(|element| matches!(element.name.as_str(), "html" | "body"))
            {
                return None;
            }
            let (last_style, _) = stylesheet.computed_style(document, node, last_state)?;
            styles.insert(node, last_style);
        }
    }
    // the wake belongs to the frame drawn now, not the last one
    crate::css::take_animation_wake();
    let mut moved = HashMap::default();
    {
        let _styles = crate::css::memoize_styles();
        for (node, last_style) in styles {
            let (next_style, font_size) = stylesheet.computed_style(document, node, next_state)?;
            moved.insert(node, (last_style, next_style, font_size));
        }
    }
    let mut ancestors = crate::hashing::HashSet::default();
    for &node in moved.keys() {
        ancestors.extend(document.ancestors(node));
    }
    let mut next = last.clone();
    patch_motion(&mut next.root, document, &moved, &ancestors).then_some(next)
}

fn patch_motion(
    layout: &mut LayoutBox,
    document: &Document,
    moved: &HashMap<NodeId, (Style, Style, f32)>,
    ancestors: &crate::hashing::HashSet<NodeId>,
) -> bool {
    // a field moves only when it holds what the last style gives it
    fn swap<T: PartialEq>(field: &mut T, [last, next]: [T; 2]) -> bool {
        if *field == last {
            *field = next;
            true
        } else {
            last == next
        }
    }
    if let Some((last, next, font_size)) = moved.get(&layout.node)
        && document
            .element(layout.node)
            .is_some_and(|element| element.name == layout.tag)
    {
        let styles = [last, next];
        let width = layout.rect.width;
        let widths = layout.border.widths;
        let shadows = styles.map(|style| resolve_shadows(style.shadows, width, *font_size));
        // inline fragments draw no shadows
        let shadows_moved = if layout.inline {
            shadows[0] == shadows[1]
        } else {
            swap(&mut layout.shadows, shadows)
        };
        // block, flex and grid children inherit opacity 1.0 unless wrapped as ::text or table parts
        let opacity_moved = if last.opacity == next.opacity {
            true
        } else if !layout.inline
            && layout.opacity == last.opacity
            && !matches!(
                layout.tag.as_str(),
                "table" | "thead" | "tbody" | "tfoot" | "tr"
            )
            && !layout.children.iter().any(|child| child.tag == "::text")
        {
            layout.opacity = next.opacity;
            layout.creates_stacking_context = creates_stacking_context(next) || next.opacity < 1.0;
            layout.preserve_3d = preserves_3d(next, next.opacity);
            true
        } else {
            false
        };
        let moved = layout.control.is_none()
            && last.mix_blend_mode == next.mix_blend_mode
            && last.isolate == next.isolate
            && last.anchor == next.anchor
            && shadows_moved
            && opacity_moved
            && swap(&mut layout.background, styles.map(|style| style.background))
            && swap(&mut layout.backgrounds, styles.map(Style::layers))
            && swap(
                &mut layout.border,
                styles.map(|style| BoxBorder {
                    widths,
                    ..BoxBorder::of(style)
                }),
            )
            && swap(&mut layout.outline, styles.map(box_outline));
        if !moved {
            return false;
        }
    }
    // leave subtrees with no moving node shared so damage skips them by pointer identity
    let mut visited_child = false;
    for child in &mut layout.children {
        if child.tag.starts_with("::")
            || (!moved.contains_key(&child.node) && !ancestors.contains(&child.node))
        {
            continue;
        }
        visited_child = true;
        if !patch_motion(Rc::make_mut(child), document, moved, ancestors) {
            return false;
        }
    }
    if visited_child {
        let flags = child_flags(&layout.children);
        layout.has_stacking_descendant = flags.has_stacking_descendant;
        layout.has_blend_descendant = flags.has_blend_descendant;
        layout.has_blend_subtree =
            layout.mix_blend_mode != crate::css::BlendMode::Normal || flags.has_blend_subtree;
    }
    true
}

// rem resolves against the root element font size, which itself may only use absolute units
fn root_font_size(
    document: &Document,
    stylesheet: &Stylesheet,
    viewport: Size,
    style_state: &StyleState,
) -> f32 {
    const INITIAL_FONT_SIZE: f32 = 16.0;
    let Some(root) = document.document_element() else {
        return INITIAL_FONT_SIZE;
    };
    stylesheet
        .style_for(Subject::new(document, root).style_context(
            &ParentStyle {
                font_size: INITIAL_FONT_SIZE,
                color: Color::BLACK,
                weight: FontWeight::NORMAL,
                text: SharedText::default(),
                opacity: 1.0,
            },
            style_state,
        ))
        .font_size
        .resolve(viewport.width, INITIAL_FONT_SIZE)
        .filter(|size| size.is_finite() && *size > 0.0)
        .unwrap_or(INITIAL_FONT_SIZE)
}

// chromium keeps line heights in 1/64 px units: a number scales the snapped font
// size and truncates, a length or normal rounds
fn used_line_height(style: &Style, font_size: f32) -> f32 {
    let scale = crate::font::device_scale();
    let units = match style.line_height {
        Length::Terms(terms)
            if terms
                == (LengthTerms {
                    em: terms.em,
                    ..LengthTerms::default()
                }) =>
        {
            let font_size = (font_size * scale * 64.0).round() / 64.0;
            (font_size * (terms.em * 100.0) / 100.0 * 64.0).trunc()
        }
        length => (length
            .resolve(font_size, font_size)
            .unwrap_or_else(|| normal_line_height(style.font_family, font_size))
            * scale
            * 64.0)
            .round(),
    };
    (units / 64.0 / scale).max(0.0)
}

// chromium's inner editor drops a single-line field's line-height for normal when the font is
// at least the whole-pixel line height, or the field's height is a percentage or a fixed length
// taller than it
fn editor_line_height(style: &Style, font_size: f32, line_height: f32) -> f32 {
    let scale = crate::font::device_scale();
    let line_pixels = (line_height * scale).floor();
    let resets = font_size * scale >= line_pixels
        || matches!(style.height, Length::Terms(terms) if terms.percent != 0.0
            || style.height.resolve(0.0, font_size).is_some_and(|height| height * scale > line_pixels));
    if resets {
        normal_line_height(style.font_family, font_size)
    } else {
        line_height
    }
}

// line-height normal takes the primary face's ascent, descent and line gap
pub(crate) fn normal_line_height(stack: FontStack, font_size: f32) -> f32 {
    crate::font::active_fonts().line_height(stack, font_size)
}

// the space above a glyph box that centres it in its line: half the leading floored to a
// whole pixel, the rest going below, as blink's CalculateLeadingSpace splits it
fn half_leading(line_height: f32, stack: FontStack, font_size: f32) -> f32 {
    let scale = crate::font::device_scale();
    let content_height = crate::font::active_fonts().content_height(stack, font_size);
    let leading_units = ((line_height - content_height) * scale * 64.0).round();
    ((leading_units / 2.0).trunc() / 64.0).floor() / scale
}

// the weight, slant, axis settings, optical size and features a style asks its font for
pub(crate) fn font_style(style: &Style, font_size: f32) -> FontStyle {
    FontStyle {
        weight: style.font_weight.0,
        italic: style.italic,
        variations: style.font_variations,
        optical_size: optical_size(style.optical_sizing, font_size),
        features: style.font_features,
    }
}

// font-optical-sizing auto sets opsz to the used font size in pixels
fn optical_size(auto: bool, font_size: f32) -> u32 {
    if auto { font_size.to_bits() } else { 0 }
}

#[derive(Default)]
struct TextWidthSlot {
    hash: u64,
    stack: FontStack,
    size_bits: u32,
    spacing_bits: u32,
    font: FontStyle,
    width: f32,
    text: String,
    filled: bool,
}

struct TextWidthCache {
    // weak handle pins the FontSet allocation so pointer equality cannot suffer ABA reuse
    font: std::rc::Weak<crate::font::FontSet>,
    changes: u64,
    slots: Box<[TextWidthSlot]>,
}

const TEXT_WIDTH_SLOTS: usize = 4096;

thread_local! {
    static TEXT_WIDTH_CACHE: std::cell::RefCell<TextWidthCache> =
        std::cell::RefCell::new(TextWidthCache {
            font: std::rc::Weak::new(),
            changes: 0,
            slots: (0..TEXT_WIDTH_SLOTS)
                .map(|_| TextWidthSlot::default())
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        });
}

fn measure_text(
    text: &str,
    stack: FontStack,
    font_size: f32,
    font: FontStyle,
    letter_spacing: f32,
) -> f32 {
    if text.is_empty() {
        return 0.0;
    }
    let _profile = crate::profile::scope("layout: measure text");
    let fonts = crate::font::active_fonts();
    if fonts.is_builtin() {
        return fonts.measure(text, stack, font_size, font)
            + letter_spacing * text.chars().count() as f32;
    }
    use std::hash::{Hash, Hasher};
    let size_bits = font_size.to_bits();
    let spacing_bits = letter_spacing.to_bits();
    let mut hasher = crate::hashing::Fast::default();
    text.hash(&mut hasher);
    stack.hash(&mut hasher);
    size_bits.hash(&mut hasher);
    spacing_bits.hash(&mut hasher);
    font.hash(&mut hasher);
    let hash = hasher.finish();
    let slot_index = (hash as usize) & (TEXT_WIDTH_SLOTS - 1);
    let fonts_ptr = Rc::as_ptr(&fonts);
    let changes = fonts.web_face_changes();
    let cached = TEXT_WIDTH_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.font.strong_count() == 0
            || !std::ptr::eq(cache.font.as_ptr(), fonts_ptr)
            || cache.changes != changes
        {
            cache.font = Rc::downgrade(&fonts);
            cache.changes = changes;
            for slot in &mut cache.slots {
                slot.filled = false;
            }
            return None;
        }
        let slot = &cache.slots[slot_index];
        (slot.filled
            && slot.hash == hash
            && slot.stack == stack
            && slot.size_bits == size_bits
            && slot.spacing_bits == spacing_bits
            && slot.font == font
            && slot.text == text)
            .then_some(slot.width)
    });
    if let Some(width) = cached {
        return width;
    }
    // spaced letters draw without ligatures, one glyph each
    let shaped = fonts.shape(text, stack, font_size, font, letter_spacing == 0.0);
    let width = shaped.width + letter_spacing * shaped.glyphs.len() as f32;
    TEXT_WIDTH_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        let slot = &mut cache.slots[slot_index];
        slot.hash = hash;
        slot.stack = stack;
        slot.size_bits = size_bits;
        slot.spacing_bits = spacing_bits;
        slot.font = font;
        slot.width = width;
        slot.text.clear();
        slot.text.push_str(text);
        slot.filled = true;
    });
    width
}

fn text_control_value(node: Subject<'_>, style_state: &StyleState) -> Option<String> {
    let element = node.element()?;
    if element.name == "textarea" {
        return Some(
            style_state
                .control_values
                .get(&node.node)
                .cloned()
                .unwrap_or_else(|| node.document.text_content(node.node)),
        );
    }
    if element.name != "input"
        || element.attr("type").is_some_and(|kind| {
            matches!(
                kind.to_ascii_lowercase().as_str(),
                "button"
                    | "checkbox"
                    | "color"
                    | "date"
                    | "datetime-local"
                    | "file"
                    | "hidden"
                    | "image"
                    | "month"
                    | "radio"
                    | "range"
                    | "reset"
                    | "submit"
                    | "time"
                    | "week"
            )
        })
    {
        return None;
    }
    Some(
        style_state
            .control_values
            .get(&node.node)
            .cloned()
            .or_else(|| element.attr("value").map(str::to_string))
            .unwrap_or_default(),
    )
}

fn text_control_placeholder(element: &Element) -> Option<String> {
    if !matches!(element.name.as_str(), "input" | "textarea") {
        return None;
    }
    element
        .attr("placeholder")
        .filter(|value| !value.is_empty())
        .map(|value| value.replace("\r\n", "\n").replace('\r', "\n"))
}

fn text_control_display_value(element: &Element, value: &str) -> String {
    if element.name == "input"
        && element
            .attr("type")
            .is_some_and(|kind| kind.eq_ignore_ascii_case("password"))
    {
        return "*".repeat(value.encode_utf16().count());
    }
    value.to_string()
}

fn control_text_lines(
    name: &str,
    element: Option<&Element>,
    value: &str,
    content_width: f32,
    font_size: f32,
) -> Vec<String> {
    let max_characters = (content_width
        / measure_text("X", FontStack::default(), font_size, FontStyle::NORMAL, 0.0).max(1.0))
    .floor()
    .max(1.0) as usize;
    let mut lines = Vec::new();
    for value_line in value.split('\n') {
        if name != "textarea"
            || element
                .and_then(|element| element.attr("wrap"))
                .is_some_and(|wrap| wrap.eq_ignore_ascii_case("off"))
        {
            lines.push(value_line.to_string());
            continue;
        }
        let characters = value_line.chars().collect::<Vec<_>>();
        if characters.is_empty() {
            lines.push(String::new());
            continue;
        }
        for chunk in characters.chunks(max_characters) {
            lines.push(chunk.iter().collect());
        }
    }
    lines
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PaintDiff {
    Same,
    ScrollContentOnly,
    RectOrTextOnly,
    Visual,
}

impl LayoutBox {
    // classifies own-box visual changes while exhaustively naming every field so new fields
    // cannot be missed by damage tracking
    pub(crate) fn paint_diff(&self, other: &Self) -> PaintDiff {
        let Self {
            children: _,
            node,
            tag,
            rect,
            background,
            backgrounds,
            masks,
            background_clip_text,
            object_fit,
            object_position,
            top_layer,
            transform,
            backface_hidden,
            preserve_3d,
            clip_path,
            radii,
            opacity,
            mix_blend_mode,
            shadows,
            filters,
            border,
            outline,
            text,
            control_value,
            control_selection,
            control_focused,
            control_text_origin,
            position,
            visual_offset,
            z_index,
            creates_stacking_context,
            sticky_inset: _,
            font_size,
            overflow,
            overflow_axes,
            visible,
            pointer_events: _,
            selectable: _,
            cursor: _,
            floated,
            inline,
            control,
            selection,
            selection_color,
            scroll_content,
            scroll_offset,
            svg,
            scrollbar,
            stable_gutter,
            flow_meta: _,
            margin: _,
            child_shift: _,
            has_child_shift: _,
            has_sticky: _,
            has_stacking_descendant: _,
            has_backdrop_filter: _,
            has_blend_descendant: _,
            has_blend_subtree: _,
            has_auto_visibility: _,
            has_anchor_data: _,
        } = self;
        let style_same = *node == other.node
            && *tag == other.tag
            && *background == other.background
            && *backgrounds == other.backgrounds
            && *masks == other.masks
            && *background_clip_text == other.background_clip_text
            && *object_fit == other.object_fit
            && *object_position == other.object_position
            && *top_layer == other.top_layer
            && *transform == other.transform
            && *backface_hidden == other.backface_hidden
            && *preserve_3d == other.preserve_3d
            && *clip_path == other.clip_path
            && *radii == other.radii
            && *opacity == other.opacity
            && *mix_blend_mode == other.mix_blend_mode
            && *shadows == other.shadows
            && *filters == other.filters
            && *border == other.border
            && *outline == other.outline
            && *control_value == other.control_value
            && *control_selection == other.control_selection
            && *control_focused == other.control_focused
            && *control_text_origin == other.control_text_origin
            && *position == other.position
            && *visual_offset == other.visual_offset
            && *z_index == other.z_index
            && *creates_stacking_context == other.creates_stacking_context
            && *font_size == other.font_size
            && *overflow == other.overflow
            && *overflow_axes == other.overflow_axes
            && *visible == other.visible
            && *floated == other.floated
            && *inline == other.inline
            && *control == other.control
            && *selection == other.selection
            && *selection_color == other.selection_color
            && *scroll_offset == other.scroll_offset
            && *svg == other.svg
            && *scrollbar == other.scrollbar
            && *stable_gutter == other.stable_gutter;
        if !style_same {
            return PaintDiff::Visual;
        }
        let scroll_same = *scroll_content == other.scroll_content
            || (!self.is_document() && *overflow != Overflow::Auto);
        match (*rect == other.rect, *text == other.text, scroll_same) {
            (true, true, true) => PaintDiff::Same,
            (true, true, false) => PaintDiff::ScrollContentOnly,
            (_, _, true) => PaintDiff::RectOrTextOnly,
            (_, _, false) => PaintDiff::Visual,
        }
    }

    pub(crate) fn is_document(&self) -> bool {
        self.tag == "#document"
    }
}

struct CachedSvgScene {
    text: SharedText,
    scene: Rc<crate::svg::Scene>,
    had_ref_reads: bool,
}

type SvgSceneEpoch = (u64, u64, u64, usize, usize);
type SvgSceneKey = (NodeId, [u32; 4], [u8; 4], u16, u32);

struct SvgSceneCache {
    epoch: SvgSceneEpoch,
    entries: HashMap<SvgSceneKey, CachedSvgScene>,
}

fn build_svg_scene_cached(
    document: &Document,
    node: NodeId,
    root_style: (&Style, &SharedText, f32),
    viewport: (f32, f32, f32, f32),
    stylesheet: &Stylesheet,
    style_state: &StyleState,
) -> Rc<crate::svg::Scene> {
    let style_of = |child, parent: &Style, parent_text: &SharedText, parent_font_size| {
        stylesheet.child_style_rc(
            document,
            child,
            parent,
            parent_text,
            parent_font_size,
            style_state,
        )
    };
    if !Stylesheet::in_style_pass() {
        return Rc::new(crate::svg::build_with_shared(
            document, node, root_style, viewport, &style_of,
        ));
    }
    const MAX_SVG_CACHE: usize = 512;
    let epoch: SvgSceneEpoch = (
        Stylesheet::style_pass(),
        document.identity(),
        document.change_stamp(),
        stylesheet as *const Stylesheet as usize,
        style_state as *const StyleState as usize,
    );
    let color = root_style.0.color;
    let key: SvgSceneKey = (
        node,
        [
            viewport.0.to_bits(),
            viewport.1.to_bits(),
            viewport.2.to_bits(),
            viewport.3.to_bits(),
        ],
        [color.red, color.green, color.blue, color.alpha],
        root_style.0.font_weight.0,
        root_style.2.to_bits(),
    );
    thread_local! {
        static SVG_SCENE_CACHE: std::cell::RefCell<SvgSceneCache> =
            std::cell::RefCell::new(SvgSceneCache {
                epoch: (0, 0, 0, 0, 0),
                entries: HashMap::default(),
            });
    }
    if let Some((scene, had_ref_reads)) = SVG_SCENE_CACHE.with(|cell| {
        let cache = cell.borrow();
        if cache.epoch != epoch {
            return None;
        }
        let entry = cache.entries.get(&key)?;
        if entry.text != *root_style.1 {
            return None;
        }
        Some((Rc::clone(&entry.scene), entry.had_ref_reads))
    }) {
        if had_ref_reads {
            crate::svg::note_reference_read();
        }
        return scene;
    }
    let moment_before = crate::css::moment_reports();
    let reads_before = crate::svg::reference_reads();
    let scene = Rc::new(crate::svg::build_with_shared(
        document, node, root_style, viewport, &style_of,
    ));
    let had_ref_reads = crate::svg::reference_reads() != reads_before;
    if crate::css::moment_reports() == moment_before {
        SVG_SCENE_CACHE.with(|cell| {
            let mut cache = cell.borrow_mut();
            if cache.epoch != epoch || cache.entries.len() >= MAX_SVG_CACHE {
                cache.entries.clear();
                cache.epoch = epoch;
            }
            cache.entries.insert(
                key,
                CachedSvgScene {
                    text: root_style.1.clone(),
                    scene: Rc::clone(&scene),
                    had_ref_reads,
                },
            );
        });
    }
    scene
}

#[inline]
fn buf_push_bytes(buf: &mut [u8], pos: &mut usize, bytes: &[u8]) {
    let end = *pos + bytes.len();
    buf[*pos..end].copy_from_slice(bytes);
    *pos = end;
}

#[inline]
fn buf_push_u64(buf: &mut [u8], pos: &mut usize, mut n: u64) {
    let mut digits = [0u8; 20];
    let mut i = digits.len();
    loop {
        i -= 1;
        digits[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    buf_push_bytes(buf, pos, &digits[i..]);
}

#[inline]
fn buf_push_f32_1dp(buf: &mut [u8], pos: &mut usize, v: f32) {
    if v.is_sign_negative() {
        buf[*pos] = b'-';
        *pos += 1;
    }
    // f32 promoted to f64 has 24 significand bits so multiplying by 10 is exact in f64
    let tenths = (f64::from(v).abs() * 10.0).round_ties_even() as u64;
    buf_push_u64(buf, pos, tenths / 10);
    buf[*pos] = b'.';
    buf[*pos + 1] = b'0' + (tenths % 10) as u8;
    *pos += 2;
}

fn describe_box(layout_box: &LayoutBox, depth: usize, output: &mut String) {
    const SPACES: &str = "                                                                ";
    if !output.is_empty() {
        output.push('\n');
    }
    let mut remaining = depth * 2;
    while remaining > 0 {
        let chunk = remaining.min(SPACES.len());
        output.push_str(&SPACES[..chunk]);
        remaining -= chunk;
    }
    let rect = layout_box.rect;
    if rect.x.abs() < 1e8 && rect.y.abs() < 1e8 && rect.width.abs() < 1e8 && rect.height.abs() < 1e8
    {
        output.push_str(&layout_box.tag);
        let mut buf = [0u8; 128];
        let mut pos = 0;
        buf_push_bytes(&mut buf, &mut pos, b" x=");
        buf_push_f32_1dp(&mut buf, &mut pos, rect.x);
        buf_push_bytes(&mut buf, &mut pos, b" y=");
        buf_push_f32_1dp(&mut buf, &mut pos, rect.y);
        buf_push_bytes(&mut buf, &mut pos, b" w=");
        buf_push_f32_1dp(&mut buf, &mut pos, rect.width);
        buf_push_bytes(&mut buf, &mut pos, b" h=");
        buf_push_f32_1dp(&mut buf, &mut pos, rect.height);
        buf_push_bytes(&mut buf, &mut pos, b" text=");
        buf_push_u64(&mut buf, &mut pos, layout_box.text.len() as u64);
        if let Ok(suffix) = std::str::from_utf8(&buf[..pos]) {
            output.push_str(suffix);
        }
    } else {
        use std::fmt::Write;
        let _ = write!(
            output,
            "{} x={:.1} y={:.1} w={:.1} h={:.1} text={}",
            layout_box.tag,
            rect.x,
            rect.y,
            rect.width,
            rect.height,
            layout_box.text.len()
        );
    }
    for child in &layout_box.children {
        describe_box(child, depth + 1, output);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_layout_box_stays_small_enough_to_keep_many_copies() {
        assert!(std::mem::size_of::<LayoutBox>() <= 536);
    }

    #[test]
    fn fast_f32_1dp_matches_std_fmt_across_rounding_boundaries() {
        let mut samples = vec![
            0.0_f32,
            -0.0,
            0.04,
            0.05,
            0.06,
            -0.01,
            -0.05,
            0.15,
            0.25,
            0.35,
            0.45,
            0.55,
            0.65,
            0.75,
            0.85,
            0.95,
            1.25,
            1.75,
            2.25,
            -0.25,
            -0.75,
            -1.25,
            99.95,
            99.96,
            99999.95,
            1e-30,
            -1e-30,
            123456.75,
            -123456.75,
            99_999_992.0,
        ];
        // sweep 10,000 fractional steps including ties and neighbors around 0.05..25.0
        for i in -5000..=5000 {
            let v = i as f32 * 0.005;
            samples.push(v);
            samples.push(f32::from_bits(v.to_bits().wrapping_add(1)));
            samples.push(f32::from_bits(v.to_bits().wrapping_sub(1)));
        }
        for v in samples {
            if v.abs() < 1e8 {
                let mut buf = [0u8; 32];
                let mut pos = 0;
                buf_push_f32_1dp(&mut buf, &mut pos, v);
                let fast = std::str::from_utf8(&buf[..pos]).expect("ascii");
                let std = format!("{v:.1}");
                assert_eq!(fast, std, "mismatch for {v:?} (bits={:#010x})", v.to_bits());
            }
        }
    }

    // a few hundred seeded writes of every kind, each followed by a layout that takes what it
    // can from the one before and by one that takes nothing; the two must not differ
    #[test]
    fn a_layout_that_keeps_answers_matches_one_from_nothing_after_any_write() {
        let mut document = Document::parse_markup(
            r#"<style>
            #root { width: 300px; --gap: 4px; font-size: 14px; position: relative }
            .row { display: flex; gap: var(--gap) }
            .grid { display: grid; grid-template-columns: 1fr 2fr; gap: var(--gap) }
            .wide { width: 80% } .tall { height: 40px } .hot { color: red; font-size: 18px }
            .wide > .tall { margin-left: 10px }
            p + div { padding: 3px }
            .hot + div { padding-left: 5px } .wide ~ p { margin-top: 3px }
            li:nth-child(odd of .hot) { font-size: 20px }
            .side { float: left; width: 40px; height: 20px } .clear { clear: both }
            div:hover { border: 2px solid black }
            .row:hover > span { margin-left: 6px }
            p:hover + div { height: 9px }
            .abs { position: absolute; left: 10px; top: 5px; width: 30px; height: 10px }
            .spin { animation: grow 1s infinite }
            @keyframes grow { from { width: 10px } to { width: 90px } }
            li::before { content: "-" }
            b, span { padding: inherit; cursor: inherit }
            </style>
            <div id="root"><div class="row"><span>one</span><div class="tall"><p>two words</p></div><div class="abs"></div></div><div class="grid"><p>three</p><div class="spin"></div><div><span>four five six</span></div></div><ol><li>a</li><li>b</li></ol><p>tail <b>bold</b> text</p></div>"#,
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let root = document.find_element_by_id("root").expect("root");
        let viewport = Size {
            width: 400.0,
            height: 300.0,
        };
        let mut state = StyleState::default();
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut pick = |below: usize| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) as usize % below
        };
        const PROPERTIES: [(&str, [&str; 4]); 13] = [
            ("visibility", ["visible", "hidden", "visible", "hidden"]),
            ("cursor", ["pointer", "default", "text", "pointer"]),
            ("pointer-events", ["none", "auto", "none", "auto"]),
            ("width", ["10px", "50%", "auto", "120px"]),
            ("height", ["12px", "30px", "auto", "50%"]),
            ("margin-left", ["0", "7px", "auto", "20px"]),
            ("padding", ["0", "2px", "9px", "1em"]),
            ("display", ["block", "flex", "none", "grid"]),
            ("font-size", ["10px", "20px", "1.5em", "80%"]),
            ("--gap", ["0px", "2px", "12px", "1em"]),
            ("position", ["static", "absolute", "relative", "static"]),
            ("left", ["auto", "5px", "30px", "10%"]),
            ("flex-grow", ["0", "1", "2", "0"]),
        ];
        const CLASSES: [&str; 10] = [
            "row", "grid", "wide", "tall", "hot", "abs", "spin", "side", "clear", "",
        ];
        const TEXTS: [&str; 4] = [
            "a",
            "longer words here to wrap around the line",
            "",
            "x y z",
        ];
        let mut last = root;
        for step in 0..600 {
            let nodes = document.subtree(root);
            let elements = nodes
                .iter()
                .copied()
                .filter(|&node| document.is_element(node))
                .collect::<Vec<_>>();
            let texts = nodes
                .iter()
                .copied()
                .filter(|&node| matches!(document.kind(node), Some(crate::dom::NodeKind::Text(_))))
                .collect::<Vec<_>>();
            // half the writes land beside or above the one before, as a page's own do
            let near = document
                .parent(last)
                .filter(|&parent| elements.contains(&parent));
            let element = match near {
                Some(parent) if pick(2) == 0 => {
                    let siblings = document.element_children(parent).collect::<Vec<_>>();
                    [parent, siblings[pick(siblings.len())]][pick(2)]
                }
                _ => elements[pick(elements.len())],
            };
            last = element;
            let write = pick(8);
            match write {
                0 | 1 => {
                    let (property, values) = PROPERTIES[pick(PROPERTIES.len())];
                    document.set_style_property(element, property, values[pick(4)].to_string());
                }
                2 => {
                    document.set_attribute(element, "class", CLASSES[pick(10)].to_string());
                }
                3 if !texts.is_empty() => {
                    let text = texts[pick(texts.len())];
                    document.set_character_data(text, TEXTS[pick(4)].to_string());
                }
                4 => {
                    let added = document.create_element(["div", "span", "p"][pick(3)]);
                    let words = document.create_text(TEXTS[pick(4)]);
                    document
                        .append_child(added, words)
                        .expect("text should append");
                    let before = document.children(element).first().copied();
                    document
                        .insert_before(element, added, before.filter(|_| pick(2) == 0))
                        .expect("element should insert");
                }
                5 if element != root && elements.len() > 6 => {
                    document.remove(element);
                }
                6 => {
                    state.hovered = (pick(3) > 0).then_some(element);
                }
                7 if pick(2) == 0 => {
                    document.set_attribute(element, "hidden", String::new());
                }
                _ => {
                    document.remove_attribute(element, "hidden");
                }
            }
            state.clock += 130;
            let kept = layout_with_state(&document, &stylesheet, viewport, &state);
            let fresh = layout_afresh(&document, &stylesheet, viewport, &state);
            assert!(
                kept.root == fresh.root,
                "after write {write} of step {step}"
            );
            // more layouts of the same document, as a script measures and a frame lays out
            for _ in 0..step % 4 {
                let again = layout_with_state(&document, &stylesheet, viewport, &state);
                assert!(again.root == fresh.root, "again after step {step}");
            }
        }
    }

    // a live table rewrites one row's class each tick; the rows beside it stand, a sibling
    // selector that reads another class notwithstanding
    #[test]
    fn a_class_written_on_one_row_keeps_the_boxes_of_the_rows_beside_it() {
        let mut document = Document::parse_markup(
            r#"<style>.row { display: flex } .hot { color: red } .set + .set { margin-top: 4px }</style>
            <div id="list"><div class="row" id="a"><span>one</span></div><div class="row" id="b"><span>two</span></div></div>"#,
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let (a, b) = (
            document.find_element_by_id("a").expect("a"),
            document.find_element_by_id("b").expect("b"),
        );
        let viewport = Size {
            width: 400.0,
            height: 300.0,
        };
        let state = StyleState::default();
        layout_with_state(&document, &stylesheet, viewport, &state);
        let before = KEPT.with(|kept| kept.borrow().boxes.get(&(b, None)).map(|kept| kept[0].pass));
        document.set_attribute(a, "class", "row hot".to_string());
        let kept = layout_with_state(&document, &stylesheet, viewport, &state);
        assert!(kept.root == layout_afresh(&document, &stylesheet, viewport, &state).root);
        let taken = KEPT.with(|kept| kept.borrow().boxes.get(&(b, None)).map(|kept| kept[0].pass));
        assert!(
            before.is_some() && taken > before,
            "the row beside was asked for again"
        );
        assert!(
            KEPT.with(|kept| kept.borrow().boxes[&(b, None)][0].stamp) < document.change_stamp()
        );
    }

    // a box that places a float lays out each time, so the text after it still wraps around it
    #[test]
    fn a_box_placing_a_float_is_laid_out_again_for_the_boxes_after_it() {
        let mut document = Document::parse_markup(
            r#"<div style="width: 200px"><div><div style="float: left; width: 80px; height: 40px"></div></div><p>words that wrap beside the float</p><p id="w">x</p></div>"#,
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse("").expect("css should parse");
        let text = document.children(document.find_element_by_id("w").expect("w"))[0];
        let viewport = Size {
            width: 400.0,
            height: 300.0,
        };
        let state = StyleState::default();
        layout_with_state(&document, &stylesheet, viewport, &state);
        document.set_character_data(text, "y".to_string());
        let kept = layout_with_state(&document, &stylesheet, viewport, &state);
        assert!(kept.root == layout_afresh(&document, &stylesheet, viewport, &state).root);
    }

    // writes that restyle or redraw past the written element's own chain
    #[test]
    fn a_write_reaching_past_its_own_chain_lays_out_what_it_reaches() {
        let cases = [
            (
                r#"<style>.list:has(.hot) + .after { padding: 9px }</style>
                <div class="list"><p><span id="w">x</span></p></div><div class="after">tail</div>"#,
                "class",
                "hot",
            ),
            (
                r#"<style>.pane:has(.hot) .item { padding: 9px }</style>
                <div class="pane"><p><span id="w">x</span></p><div class="item">i</div></div><div class="item">o</div>"#,
                "class",
                "hot",
            ),
            (
                r#"<style>section:has(> .hot) { padding: 7px } section:has(> .hot) + p { margin: 6px }</style>
                <section><b id="w">x</b></section><p>y</p>"#,
                "class",
                "hot",
            ),
            (
                r#"<style>.pane:has(.hot) { padding: 5px }</style>
                <div class="pane"><p>x</p></div><div><span id="w">y</span></div>"#,
                "class",
                "hot",
            ),
            (
                r#"<style>p:has(+ .hot) { padding: 4px }</style><p>a</p><b id="w">b</b>"#,
                "class",
                "hot",
            ),
            (
                r#"<style>.pane:has(.hot) { padding: 3px }</style>
                <div id="w"><p class="hot">x</p></div>"#,
                "class",
                "pane",
            ),
            (
                r#"<style>.hot ~ div span { margin-left: 12px }</style>
                <p id="w">x</p><b>y</b><div><span>tail</span></div>"#,
                "class",
                "hot",
            ),
            (
                r##"<div><svg width="40" height="40"><defs><rect id="w" width="10" height="10"/></defs></svg></div>
                <div><svg width="40" height="40"><use href="#w"/></svg></div>"##,
                "width",
                "30",
            ),
            // the item lays out twice and takes the drawing whole the second time
            (
                r##"<div style="display: flex; flex-direction: column; height: 200px"><div style="flex: 1"><svg width="40" height="40"><use href="#w"/></svg></div><p>x</p></div>
                <svg width="40" height="40"><defs><rect id="w" width="10" height="10"/></defs></svg>"##,
                "width",
                "30",
            ),
        ];
        for (markup, name, value) in cases {
            let mut document = Document::parse_markup(markup).expect("document should parse");
            let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
            let written = document.find_element_by_id("w").expect("written element");
            let viewport = Size {
                width: 400.0,
                height: 300.0,
            };
            let state = StyleState::default();
            layout_with_state(&document, &stylesheet, viewport, &state);
            document.set_attribute(written, name, value.to_string());
            let kept = layout_with_state(&document, &stylesheet, viewport, &state);
            let fresh = layout_afresh(&document, &stylesheet, viewport, &state);
            assert!(kept.root == fresh.root, "{markup}");
        }
    }

    // a page makes several layouts between two changes, as a script measures and a frame
    // lays out; the second change must still find what the first left beside it
    #[test]
    fn layouts_that_work_nothing_out_do_not_age_what_is_kept() {
        let mut document = Document::parse_markup(
            r#"<style>#wrap, #row { display: flex } #label { width: 50px; flex: none }</style>
            <div id="wrap"><div id="row"><span id="label">a</span><div id="side"><p>one</p><p>two</p></div></div><div id="other">x</div></div>"#,
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let label = document.find_element_by_id("label").expect("label");
        let side = document.find_element_by_id("side").expect("side");
        let text = document.children(label)[0];
        let viewport = Size {
            width: 400.0,
            height: 300.0,
        };
        let state = StyleState::default();
        let lay_out =
            |document: &Document| layout_with_state(document, &stylesheet, viewport, &state);
        let kept = || KEPT.with(|kept| kept.borrow().boxes.contains_key(&(side, None)));
        lay_out(&document);
        document.set_character_data(text, "b".to_string());
        lay_out(&document);
        assert!(kept());
        // these take the row whole and never ask for the box beside the label
        for _ in 0..5 {
            lay_out(&document);
        }
        assert!(kept());
        // two layouts that work something else out take the row whole again, and with that
        // the box inside it has gone unasked for long enough
        let other = document.find_element_by_id("other").expect("other");
        let other = document.children(other)[0];
        for words in ["y", "z"] {
            document.set_character_data(other, words.to_string());
            lay_out(&document);
        }
        // unless every answer taken is worked out again, which asks for the box too
        assert!(cfg!(feature = "recheck") || !kept());
    }

    #[test]
    fn an_auto_grid_row_shrinks_to_an_items_own_min_height_and_fills_the_grid() {
        let height_of = |item: &str| {
            let document = Document::parse_markup(&format!(
                r#"<div id="grid" style="display: grid; height: 100px; width: 200px"><div id="item" style="{item}"><div style="height: 300px"></div></div></div>"#
            ))
            .expect("document should parse");
            let stylesheet = Stylesheet::parse("").expect("stylesheet should parse");
            let result = layout(
                &document,
                &stylesheet,
                Size {
                    width: 400.0,
                    height: 400.0,
                },
            );
            let item = document.find_element_by_id("item").expect("item");
            fn find(layout: &LayoutBox, node: NodeId) -> Option<&LayoutBox> {
                if layout.node == node {
                    return Some(layout);
                }
                layout.children.iter().find_map(|child| find(child, node))
            }
            find(&result.root, item).expect("item box").rect.height
        };
        // the row may leave the item nothing, then grows to the grid, and the item fills it
        assert_eq!(height_of("height: 100%; min-height: 0"), 100.0);
        assert_eq!(height_of("min-height: 20px; overflow: hidden"), 100.0);
        // with no min-height of its own the item keeps its content's height
        assert_eq!(height_of("height: 100%"), 300.0);
        assert_eq!(height_of(""), 300.0);
    }

    #[test]
    fn margins_collapse_through_the_edges_of_a_block_that_nothing_holds_apart() {
        let tops = |wrapper: &str| {
            let document = Document::parse_markup(&format!(
                r#"<body style="margin: 0"><div id="above" style="height: 10px; margin-bottom: 4px"></div><div id="wrapper" style="{wrapper}"><div id="inner"><h3 id="head" style="margin: 14px 0 6px; height: 10px"></h3></div></div><div id="below" style="height: 5px"></div></body>"#
            ))
            .expect("document should parse");
            let stylesheet = Stylesheet::parse("").expect("stylesheet should parse");
            let result = layout(
                &document,
                &stylesheet,
                Size {
                    width: 200.0,
                    height: 200.0,
                },
            );
            fn find(layout: &LayoutBox, node: NodeId) -> Option<&LayoutBox> {
                if layout.node == node {
                    return Some(layout);
                }
                layout.children.iter().find_map(|child| find(child, node))
            }
            ["wrapper", "inner", "head", "below"].map(|id| {
                let node = document.find_element_by_id(id).expect(id);
                let found = find(&result.root, node).expect(id);
                (found.rect.y, found.rect.height)
            })
        };
        // the heading's margins go through both boxes around it and meet the ones outside
        assert_eq!(
            tops(""),
            [(24.0, 10.0), (24.0, 10.0), (24.0, 10.0), (40.0, 5.0)]
        );
        // padding holds the top edge in place, and the bottom still lets the margin through
        assert_eq!(
            tops("padding-top: 1px"),
            [(14.0, 25.0), (29.0, 10.0), (29.0, 10.0), (45.0, 5.0)]
        );
        // a box that starts its own formatting context keeps the margins inside
        assert_eq!(
            tops("overflow: hidden"),
            [(14.0, 30.0), (28.0, 10.0), (28.0, 10.0), (44.0, 5.0)]
        );
        // a height of its own keeps the bottom margin inside
        assert_eq!(
            tops("height: 40px"),
            [(24.0, 40.0), (24.0, 10.0), (24.0, 10.0), (64.0, 5.0)]
        );
    }

    #[test]
    fn inherited_text_transform_and_tracking_reach_layout_runs() {
        let document = Document::parse_markup(
            "<main style=\"text-transform: uppercase; letter-spacing: 2px\"><p>ab cd</p></main>",
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse("").expect("stylesheet should parse");
        let layout = layout(
            &document,
            &stylesheet,
            Size {
                width: 400.0,
                height: 200.0,
            },
        );
        let runs = collect_text_runs(&layout.root);
        assert_eq!(
            runs.iter().map(|run| run.text.as_str()).collect::<String>(),
            "AB CD"
        );
        assert!(runs.iter().all(|run| run.letter_spacing == 2.0));
        // the builtin cell is 12px at a 16px font, and tracking adds 2px per character
        assert_eq!(runs[0].width, 2.0 * 12.0 + 2.0 * 2.0);
        assert_eq!(runs[1].width, 3.0 * 12.0 + 3.0 * 2.0);
    }

    #[test]
    fn a_cell_displayed_as_flex_keeps_its_height_and_places_its_own_content() {
        let document = Document::parse_markup(concat!(
            "<table><tbody><tr><td class='f' id='sized'><i></i></td></tr></tbody></table>",
            "<table><tbody><tr><td class='f'><b></b></td><td class='tall'></td></tr></tbody></table>",
        ))
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(concat!(
            "* { box-sizing: border-box } table { border-collapse: collapse; width: 400px }",
            ".f { display: flex; align-items: center; padding: 7px 12px; border-top: 1px solid #444 }",
            "#sized { height: 49px } i, b { display: block; width: 10px; height: 12px }",
            ".tall { height: 54px; padding: 0 }",
        ))
        .expect("stylesheet should parse");
        let layout = layout(
            &document,
            &stylesheet,
            Size {
                width: 600.0,
                height: 300.0,
            },
        );
        let item = find_box(&layout.root, "i").expect("an i box");
        let sized = find_box(&layout.root, "td").expect("a td box");
        assert_eq!(sized.rect.height, 49.0);
        assert_eq!(
            item.rect.y - sized.rect.y,
            19.0,
            "centred in the content box alone"
        );
        let lone = find_box(&layout.root, "b").expect("a b box");
        let second = &layout.root.children[1];
        assert_eq!(
            lone.rect.y - second.rect.y,
            8.0,
            "a flex cell beside a taller one stays at the top, its own height"
        );
    }

    #[test]
    fn a_percentage_width_inside_a_measured_box_counts_as_auto() {
        let document = Document::parse_markup(concat!(
            "<div class='card'><footer><button>Block</button><button>Allow</button></footer></div>",
            "<div class='card'><nav><button>Block</button></nav></div>",
        ))
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(concat!(
            ".card { width: 420px; display: grid }",
            "footer { display: grid; grid-template-columns: 1fr 1fr; gap: 8px; padding: 0 16px }",
            "nav { display: flex } button { width: 100% }",
        ))
        .expect("stylesheet should parse");
        let layout = layout(
            &document,
            &stylesheet,
            Size {
                width: 800.0,
                height: 200.0,
            },
        );
        let footer = find_box(&layout.root, "footer").expect("a footer box");
        assert_eq!(
            footer.rect.width, 420.0,
            "the footer fills the card's one column"
        );
        let nav = find_box(&layout.root, "nav").expect("a nav box");
        assert_eq!(nav.rect.width, 420.0);
        let buttons: Vec<(f32, f32)> = footer
            .children
            .iter()
            .map(|button| (button.rect.x, button.rect.width))
            .collect();
        assert_eq!(
            buttons,
            [(16.0, 190.0), (214.0, 190.0)],
            "each button fills its half"
        );
    }

    #[test]
    fn grid_auto_tracks_take_content_width_before_fr_tracks_expand() {
        let document = Document::parse_markup(
            "<div style=\"display: grid; grid-template-columns: auto 1fr auto\"><p>ab</p><p>middle</p><p>cd</p></div>",
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse("p { margin: 0 }").expect("stylesheet should parse");
        let layout = layout(
            &document,
            &stylesheet,
            Size {
                width: 300.0,
                height: 200.0,
            },
        );
        let grid = &layout.root.children[0];
        let columns: Vec<f32> = grid.children.iter().map(|child| child.rect.width).collect();
        assert_eq!(columns.len(), 3);
        assert_eq!(columns[0], 24.0);
        assert_eq!(columns[2], 24.0);
        assert!(
            columns[1] > 200.0,
            "the fr track should absorb the remaining width, got {}",
            columns[1]
        );
        assert_eq!(columns.iter().sum::<f32>(), 300.0);
    }

    #[test]
    fn a_translate_transform_moves_the_visual_subtree_without_moving_layout() {
        let document =
            Document::parse_markup("<html><body><div id='card'><p>inside</p></div></body></html>")
                .expect("document should parse");
        let stylesheet = Stylesheet::parse(
            "html, body, p { margin: 0 } #card { width: 100px; height: 40px; transform: translate(12px, -6px) }",
        )
        .expect("stylesheet should parse");
        let layout = layout(
            &document,
            &stylesheet,
            Size {
                width: 200.0,
                height: 120.0,
            },
        );
        let card = find_box(&layout.root, "div").expect("the card should lay out");
        assert_eq!(
            (card.rect.x, card.rect.y),
            (0.0, 0.0),
            "flow geometry stays where layout put it"
        );
        assert_eq!(card.visual_offset, (12.0, -6.0));
        // the hit lands inside the translated card, on its paragraph
        assert_eq!(
            layout.hit_test(20.0, 10.0),
            Some(document.node_at(&[0, 0, 0, 0]))
        );
        assert_eq!(
            layout.hit_test(5.0, 30.0),
            Some(document.node_at(&[0, 0])),
            "the vacated area falls through to the parent box"
        );

        let percentage = Stylesheet::parse(
            "html, body, p { margin: 0 } #card { width: 100px; height: 40px; transform: translateX(50%) }",
        )
        .expect("stylesheet should parse");
        let shifted = crate::layout::layout(
            &document,
            &percentage,
            Size {
                width: 200.0,
                height: 120.0,
            },
        );
        let card = find_box(&shifted.root, "div").expect("the card should lay out");
        assert_eq!(card.visual_offset, (50.0, 0.0));
    }

    #[test]
    fn generated_content_becomes_boxes_and_joins_inline_text_without_extra_spaces() {
        let document = Document::parse_markup(
            "<html><body><p class=\"tag\">bracketed</p><div class=\"rule\">bar</div><p>no<span>space</span>here</p></body></html>",
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(
            "html, body, p, div { margin: 0 } .tag::before { content: \"[\" } .tag::after { content: \"]\" } .rule { position: relative; height: 40px } .rule::before { content: \"\"; position: absolute; inset: 0 auto 0 0; width: 4px; background: #00ff00 }",
        )
        .expect("stylesheet should parse");
        let layout = layout(
            &document,
            &stylesheet,
            Size {
                width: 400.0,
                height: 200.0,
            },
        );
        let runs = collect_text_runs(&layout.root);
        let text = runs
            .iter()
            .map(|run| run.text.as_str())
            .collect::<Vec<_>>()
            .join("");
        assert_eq!(text, "[bracketed]barnospacehere");

        fn positioned_before(layout: &LayoutBox) -> Option<&LayoutBox> {
            if layout.tag == "::before" && !layout.inline {
                return Some(layout);
            }
            layout
                .children
                .iter()
                .find_map(|child| positioned_before(child))
        }
        let generated = positioned_before(&layout.root).expect("a generated box should exist");
        assert_eq!(
            (generated.rect.width, generated.rect.height),
            (4.0, 40.0),
            "an absolute generated box stretches between its insets"
        );
        assert_eq!(generated.background, Color::opaque(0, 255, 0));
    }

    #[test]
    fn a_styled_slider_lays_out_its_track_and_thumb_from_their_rules() {
        let document = Document::parse_markup(
            r#"<html><body><input type="range" value="25"><input type="range" style="appearance: auto" value="0"></body></html>"#,
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(
            "body { margin: 0 } input { margin: 0; vertical-align: top }
             input[type=range] { appearance: none; width: 180px; height: 16px }
             input::-webkit-slider-runnable-track { height: 4px; border-radius: 2px }
             input::-webkit-slider-thumb { appearance: none; width: 14px; height: 14px;
                 margin-top: -5px; border: 1px solid #111; background: #404040;
                 box-shadow: 0 1px 2px #20202080; filter: brightness(2) }",
        )
        .expect("stylesheet should parse");
        let layout = layout(
            &document,
            &stylesheet,
            Size {
                width: 400.0,
                height: 100.0,
            },
        );
        let mut inputs = Vec::new();
        fn collect<'a>(layout_box: &'a LayoutBox, found: &mut Vec<&'a LayoutBox>) {
            if layout_box.tag == "input" {
                found.push(layout_box);
            }
            for child in &layout_box.children {
                collect(child, found);
            }
        }
        collect(&layout.root, &mut inputs);
        let [styled, native] = inputs[..] else {
            panic!("two sliders should lay out, found {}", inputs.len());
        };
        assert_eq!(
            styled.control,
            Some(ControlPaint::Range {
                fraction: 0.25,
                accent: Color::opaque(0, 117, 255),
                disabled: false,
                styled: true,
                travel: (0.0, 166.0),
                thumb: 14.0,
            })
        );
        let [track] = &styled.children[..] else {
            panic!("the slider should hold its track");
        };
        assert_eq!(track.tag, "::-webkit-slider-runnable-track");
        assert_eq!(
            track.rect,
            Rect {
                x: 0.0,
                y: 6.0,
                width: 180.0,
                height: 4.0
            }
        );
        let [thumb] = &track.children[..] else {
            panic!("the track should hold its thumb");
        };
        // the thumb travels the track less its own width, and its margin lifts it over the track
        assert_eq!(
            thumb.rect,
            Rect {
                x: 41.5,
                y: 1.0,
                width: 14.0,
                height: 14.0
            }
        );
        // the thumb keeps its own colors and paints through its filter as a layer of its own
        assert_eq!(thumb.background, Color::opaque(64, 64, 64));
        assert!(matches!(
            thumb.filters.own[..],
            [crate::filter::Filter::Matrix(_)]
        ));
        assert!(thumb.creates_stacking_context && !track.creates_stacking_context);

        // appearance: auto keeps the platform slider, whose thumb starts at the content edge
        assert!(native.children.is_empty());
        assert!(matches!(
            native.control,
            Some(ControlPaint::Range {
                styled: false,
                travel: (0.0, 164.0),
                thumb: 16.0,
                ..
            })
        ));
    }

    #[test]
    fn form_controls_take_their_default_sizes_labels_and_drawn_parts() {
        let document = Document::parse_markup(
            r#"<html><body><input id="text"><input id="short" size="5"><input type="submit"><select><option>First</option><option selected>Second</option></select><input type="checkbox" checked><input type="range" min="0" max="10" value="5"><input type="checkbox" style="appearance: none"><textarea rows="3"></textarea></body></html>"#,
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse("").expect("stylesheet should parse");
        let layout = layout(
            &document,
            &stylesheet,
            Size {
                width: 900.0,
                height: 400.0,
            },
        );
        let mut boxes = Vec::new();
        fn collect<'a>(layout_box: &'a LayoutBox, found: &mut Vec<&'a LayoutBox>) {
            if matches!(layout_box.tag.as_str(), "input" | "select" | "textarea") {
                found.push(layout_box);
            }
            for child in &layout_box.children {
                collect(child, found);
            }
        }
        collect(&layout.root, &mut boxes);
        let [
            text,
            short,
            submit,
            select,
            checkbox,
            range,
            plain,
            textarea,
        ] = boxes[..]
        else {
            panic!("eight controls should lay out, found {}", boxes.len());
        };
        assert!(
            text.rect.width > 100.0,
            "a text field is twenty characters wide"
        );
        assert!(short.rect.width < text.rect.width / 2.0);
        assert!(
            text.rect.height > 15.0,
            "an empty text field is still a line tall"
        );
        assert_eq!(submit.text[0].text, "Submit");
        assert_eq!(select.text[0].text, "Second");
        assert!(matches!(select.control, Some(ControlPaint::Select { .. })));
        assert_eq!(
            checkbox.control,
            Some(ControlPaint::Checkbox {
                checked: true,
                indeterminate: false,
                accent: Color::opaque(0, 117, 255)
            })
        );
        assert_eq!(checkbox.background, Color::opaque(0, 117, 255));
        assert_eq!(checkbox.rect.width, 13.0, "13px with its 1px border inside");
        assert!(matches!(
            range.control,
            Some(ControlPaint::Range { fraction, .. }) if (fraction - 0.5).abs() < 1e-6
        ));
        assert_eq!(plain.control, None);
        assert!(textarea.rect.height > text.rect.height * 2.0, "three rows");

        let canvas = crate::paint::paint(&layout);
        let pixel = |x: f32, y: f32| {
            let index = (y as usize * canvas.width() as usize + x as usize) * 4;
            canvas.rgba_pixels()[index..index + 3].to_vec()
        };
        let corner = (checkbox.rect.x + 2.5, checkbox.rect.y + 2.5);
        assert_eq!(
            pixel(corner.0, corner.1),
            vec![0, 117, 255],
            "a checked box fills"
        );
        let mark = (
            checkbox.rect.x + 1.0 + 11.0 * 0.42,
            checkbox.rect.y + 1.0 + 11.0 * 0.72,
        );
        assert_eq!(
            pixel(mark.0, mark.1),
            vec![255, 255, 255],
            "with a white check"
        );
    }

    #[test]
    fn placeholder_marker_and_selection_pseudo_elements_style_their_parts() {
        let document = Document::parse_markup(
            r#"<html><body><input placeholder="hint"><ul><li>item</li></ul><p>text</p></body></html>"#,
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(
            "input::placeholder { color: #ff0000 } li::marker { color: #00ff00 } p::selection { background: #0000ff }",
        )
        .expect("stylesheet should parse");
        let layout = layout(
            &document,
            &stylesheet,
            Size {
                width: 400.0,
                height: 300.0,
            },
        );
        let input = find_box(&layout.root, "input").expect("input");
        assert_eq!(input.text[0].color, Color::opaque(255, 0, 0));
        let marker = find_box(&layout.root, "::marker").expect("marker");
        assert_eq!(marker.background, Color::opaque(0, 255, 0));
        let paragraph = find_box(&layout.root, "p").expect("paragraph");
        assert_eq!(paragraph.selection, Some(Color::opaque(0, 0, 255)));
        assert_eq!(
            find_box(&layout.root, "li").and_then(|li| li.selection),
            None
        );
    }

    #[test]
    fn text_align_and_line_height_inherit_and_lines_centre_their_glyphs() {
        let document = Document::parse_markup(
            r#"<html><body><main style="text-align: right; line-height: 2"><p>a</p></main><section style="line-height: 30px; font-size: 10px"><p style="font-size: 20px">b</p></section></body></html>"#,
        )
        .expect("document should parse");
        let stylesheet =
            Stylesheet::parse("body, p { margin: 0 }").expect("stylesheet should parse");
        let layout = layout(
            &document,
            &stylesheet,
            Size {
                width: 200.0,
                height: 200.0,
            },
        );
        let paragraphs = {
            fn collect<'a>(layout_box: &'a LayoutBox, found: &mut Vec<&'a LayoutBox>) {
                if layout_box.tag == "p" {
                    found.push(layout_box);
                }
                for child in &layout_box.children {
                    collect(child, found);
                }
            }
            let mut found = Vec::new();
            collect(&layout.root, &mut found);
            found
        };
        let factor = paragraphs[0];
        assert!(factor.text[0].x > 150.0, "text-align inherits from main");
        assert_eq!(factor.rect.height, 32.0, "line-height 2 of a 16px font");
        // a 32px line around a 16px glyph box leaves 8px above it
        assert_eq!(factor.text[0].y - factor.rect.y, 8.0);
        let pixels = paragraphs[1];
        assert_eq!(
            pixels.rect.height, 30.0,
            "a pixel line-height inherits as pixels"
        );
    }

    #[test]
    fn line_heights_snap_to_sixty_fourths_as_chromium_stores_them() {
        let document = Document::parse_markup(
            r#"<html><body><p style="font-size: 11px; line-height: 1.4">a</p><p style="font-size: 11px; line-height: 15.4px">b</p></body></html>"#,
        )
        .expect("document should parse");
        let stylesheet =
            Stylesheet::parse("body, p { margin: 0 }").expect("stylesheet should parse");
        let layout = layout(
            &document,
            &stylesheet,
            Size {
                width: 200.0,
                height: 200.0,
            },
        );
        fn collect(layout_box: &LayoutBox, found: &mut Vec<f32>) {
            if layout_box.tag == "p" {
                found.push(layout_box.rect.height);
            }
            for child in &layout_box.children {
                collect(child, found);
            }
        }
        let mut heights = Vec::new();
        collect(&layout.root, &mut heights);
        assert_eq!(
            heights,
            [985.0 / 64.0, 986.0 / 64.0],
            "a number truncates and a length rounds"
        );
    }

    #[test]
    fn white_space_modes_cjk_breaks_and_overflow_wrap_shape_lines() {
        let html = concat!(
            "<html><body>",
            "<p id='pre' style='white-space: pre'>a  b\nc</p>",
            "<p id='nowrap' style='white-space: nowrap'>one two three four five six</p>",
            "<p id='prewrap' style='white-space: pre-wrap'>one  two  three  four  five</p>",
            "<p id='preline' style='white-space: pre-line'>a     b\nc</p>",
            "<p id='cjk'>\u{4E00}\u{4E8C}\u{4E09}\u{56DB}\u{4E94}\u{516D}\u{4E03}\u{516B}\u{4E5D}\u{5341}\u{4E00}\u{4E8C}\u{4E09}\u{56DB}</p>",
            "<p id='long'>aaaaaaaaaaaaaaaaaaaaaaaa</p>",
            "<p id='anywhere' style='overflow-wrap: anywhere'>aaaaaaaaaaaaaaaaaaaaaaaa</p>",
            "</body></html>"
        );
        let document = Document::parse_markup(html).expect("document should parse");
        let stylesheet = Stylesheet::parse(
            "body, p { margin: 0; width: 60px; font-size: 10px; line-height: 10px }",
        )
        .expect("stylesheet should parse");
        let layout = layout(
            &document,
            &stylesheet,
            Size {
                width: 400.0,
                height: 400.0,
            },
        );
        let paragraphs = {
            fn collect<'a>(layout_box: &'a LayoutBox, found: &mut Vec<&'a LayoutBox>) {
                if layout_box.tag == "p" {
                    found.push(layout_box);
                }
                for child in &layout_box.children {
                    collect(child, found);
                }
            }
            let mut found = Vec::new();
            collect(&layout.root, &mut found);
            found
        };
        let lines = |paragraph: &LayoutBox| {
            let mut tops = paragraph.text.iter().map(|run| run.y).collect::<Vec<_>>();
            tops.dedup();
            tops.len()
        };
        let joined = |paragraph: &LayoutBox| {
            paragraph
                .text
                .iter()
                .map(|run| run.text.as_str())
                .collect::<String>()
        };
        let [pre, nowrap, prewrap, preline, cjk, long, anywhere] = paragraphs[..] else {
            panic!("seven paragraphs should lay out");
        };
        assert_eq!(lines(pre), 2);
        assert_eq!(joined(pre), "a  bc", "pre keeps both spaces");
        assert_eq!(lines(nowrap), 1);
        assert!(lines(prewrap) > 1);
        assert!(
            joined(prewrap).contains("one  two"),
            "pre-wrap keeps spaces"
        );
        assert_eq!(lines(preline), 2);
        assert_eq!(
            joined(preline),
            "a bc",
            "pre-line collapses spaces but keeps the line feed"
        );
        assert!(lines(cjk) > 1, "ideographs break between each other");
        assert_eq!(lines(long), 1, "a long word overflows by default");
        assert!(
            lines(anywhere) > 1,
            "overflow-wrap anywhere breaks inside it"
        );
    }

    #[test]
    fn right_to_left_text_aligns_to_its_start_and_reorders_by_level() {
        let document = Document::parse_markup(
            "<html><body><p dir='rtl'>abc</p><p>x \u{5D0}\u{5D1} \u{5D2}\u{5D3} y</p></body></html>",
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse("body, p { margin: 0; width: 200px }")
            .expect("stylesheet should parse");
        let layout = layout(
            &document,
            &stylesheet,
            Size {
                width: 400.0,
                height: 200.0,
            },
        );
        let runs = collect_text_runs(&layout.root);
        let abc = runs.iter().find(|run| run.text == "abc").expect("abc");
        assert!(abc.x > 150.0, "an rtl paragraph starts at its right edge");
        let x_of = |needle: char| {
            runs.iter()
                .find(|run| run.text.contains(needle))
                .map(|run| run.x)
                .expect("run")
        };
        // the hebrew words read right to left, so the second word sits to the left of the first
        assert!(x_of('\u{5D2}') < x_of('\u{5D0}'));
        assert!(x_of('x') < x_of('\u{5D2}') && x_of('\u{5D0}') < x_of('y'));
        let first = runs
            .iter()
            .find(|run| run.text.contains('\u{5D0}'))
            .expect("first word");
        assert!(
            first.text.trim_end().ends_with('\u{5D0}'),
            "its letters are drawn in reverse"
        );
    }

    fn find_box<'a>(layout_box: &'a LayoutBox, tag: &str) -> Option<&'a LayoutBox> {
        if layout_box.tag == tag {
            return Some(layout_box);
        }
        layout_box
            .children
            .iter()
            .find_map(|child| find_box(child, tag))
    }

    fn collect_text_runs(box_: &LayoutBox) -> Vec<TextRun> {
        let mut runs = box_.text.clone();
        for child in &box_.children {
            runs.extend(collect_text_runs(child));
        }
        runs
    }

    #[test]
    fn block_flow_respects_margin_padding_and_border() {
        let document = Document::parse_markup(
            "<style>main { margin: 10px; padding: 4px; border: 2px solid #000; } p { height: 20px; }</style><main><p>hello</p><p>world</p></main>",
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let result = layout(
            &document,
            &stylesheet,
            Size {
                width: 200.0,
                height: 200.0,
            },
        );
        let main = &result.root.children[0];
        assert_eq!(main.tag, "main");
        assert_eq!(main.rect.x, 10.0);
        assert_eq!(main.rect.width, 180.0);
        assert_eq!(main.children.len(), 2);
        assert!(main.children[1].rect.y > main.children[0].rect.bottom());
    }

    #[test]
    fn inline_boxes_share_the_line_baseline_and_keep_the_space_before_them() {
        let document = Document::parse_markup(concat!(
            "<style>* { margin: 0 } p { font-size: 16px } kbd { display: inline-block; ",
            "font-size: 12px; padding: 0 4px } i { display: inline-block; vertical-align: 10px }",
            "</style><p>press <kbd>Alt</kbd> x<sup>2</sup> <i>up</i></p>",
        ))
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let result = layout(
            &document,
            &stylesheet,
            Size {
                width: 400.0,
                height: 200.0,
            },
        );
        let fonts = crate::font::active_fonts();
        let baseline = |run: &TextRun| run.y + fonts.ascent(run.font_stack, run.font_size);
        let runs = collect_text_runs(&result.root);
        let run = |text: &str| {
            runs.iter()
                .find(|run| run.text.trim() == text)
                .unwrap_or_else(|| panic!("a run for {text}"))
        };
        let press = run("press");
        assert!(
            press.text.ends_with(' '),
            "the space before the box is drawn"
        );
        let kbd = find_box(&result.root, "kbd").expect("kbd box");
        assert!(kbd.rect.x >= press.x + press.width - 0.01);
        assert!((baseline(run("Alt")) - baseline(press)).abs() < 0.01);
        assert!((baseline(press) - baseline(run("2")) - (16.0 / 3.0 + 1.0)).abs() < 0.01);
        assert!((baseline(press) - baseline(run("up")) - 10.0).abs() < 0.01);
    }

    #[test]
    fn a_shrunk_box_fits_text_split_across_nodes_on_one_line() {
        let mut document = Document::parse_markup(concat!(
            "<style>* { margin: 0 } main { display: flex } span { margin-left: auto } ",
            "i { display: inline-block }</style>",
            "<main><b>A</b><span id='split'>9 clips in 3 sessions, </span></main>",
            "<main><b>A</b><span id='inline'>9 clips in <i>3</i> sessions</span></main>",
            "<main><b>A</b><span>9 clips, <em style='font-size: 32px'>684</em></span></main>",
        ))
        .expect("document should parse");
        let split = document.find_element_by_id("split").expect("split span");
        let tail = document.create_text("684.0 MB");
        document.append_child(split, tail).expect("text appends");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let result = layout(
            &document,
            &stylesheet,
            Size {
                width: 400.0,
                height: 200.0,
            },
        );
        fn rows<'a>(layout: &'a LayoutBox, found: &mut Vec<&'a LayoutBox>) {
            if layout.tag == "main" {
                found.push(layout);
            }
            for child in &layout.children {
                rows(child, found);
            }
        }
        let mut found = Vec::new();
        rows(&result.root, &mut found);
        let rows = found;
        assert_eq!(rows.len(), 3);
        for row in rows {
            let runs = collect_text_runs(find_box(row, "span").expect("span box"));
            assert!(runs.len() > 1, "{runs:?}");
            let fonts = crate::font::active_fonts();
            let baseline = |run: &TextRun| run.y + fonts.ascent(run.font_stack, run.font_size);
            assert!(
                runs.iter()
                    .all(|run| (baseline(run) - baseline(&runs[0])).abs() < 0.01),
                "one line: {runs:?}"
            );
        }
    }

    #[test]
    fn wraps_text_when_the_line_is_full() {
        let document = Document::parse_markup("<main>one two three four five six</main>")
            .expect("document should parse");
        let stylesheet = Stylesheet::parse("").expect("empty css should parse");
        let result = layout(
            &document,
            &stylesheet,
            Size {
                width: 100.0,
                height: 100.0,
            },
        );
        let main = &result.root.children[0];
        assert!(main.text.len() > 1);
        assert!(main.rect.height > 20.0);
        let rendered = main
            .text
            .iter()
            .map(|run| run.text.as_str())
            .collect::<String>();
        assert!(rendered.contains("one"));
        assert!(rendered.contains("six"));
    }

    #[test]
    fn focused_input_layout_carries_live_value_and_selection_metadata() {
        let document = Document::parse_markup(
            r#"<input id="name" value="initial" style="display: block; width: 120px; height: 28px">"#,
        )
        .expect("input document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let mut state = StyleState {
            focused: Some(document.node_at(&[0])),
            ..Default::default()
        };
        state
            .control_values
            .make_mut()
            .insert(document.node_at(&[0]), "live".to_string());
        state
            .text_selections
            .make_mut()
            .insert(document.node_at(&[0]), (1, 3, true));
        let result = layout_with_state(
            &document,
            &stylesheet,
            Size {
                width: 200.0,
                height: 80.0,
            },
            &state,
        );
        let input = &result.root.children[0];
        assert_eq!(input.control_value.as_deref(), Some("live"));
        assert_eq!(
            input.control_selection.as_deref().copied(),
            Some((1, 3, true))
        );
        assert!(input.control_focused);
        assert_eq!(input.text[0].text, "live");
    }

    #[test]
    fn empty_text_controls_paint_placeholder_without_changing_live_value() {
        let document = Document::parse_markup(
            r#"<input id="name" placeholder="your name"><textarea id="note" placeholder="line one&#13;&#10;line two"></textarea>"#,
        )
        .expect("placeholder document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let result = layout_with_state(
            &document,
            &stylesheet,
            Size {
                width: 240.0,
                height: 120.0,
            },
            &StyleState::default(),
        );
        let input = &result.root.children[0];
        let textarea = &result.root.children[1];
        assert_eq!(input.control_value.as_deref(), Some(""));
        assert_eq!(input.text[0].text, "your name");
        assert_eq!(input.text[0].color, Color::opaque(117, 117, 117));
        assert_eq!(textarea.control_value.as_deref(), Some(""));
        assert_eq!(
            textarea
                .text
                .iter()
                .map(|run| run.text.as_str())
                .collect::<Vec<_>>(),
            ["line one", "line two"]
        );
        let mut state = StyleState::default();
        state
            .control_values
            .make_mut()
            .insert(document.node_at(&[0]), "live".to_string());
        let live = layout_with_state(
            &document,
            &stylesheet,
            Size {
                width: 240.0,
                height: 120.0,
            },
            &state,
        );
        assert_eq!(live.root.children[0].text[0].text, "live");
    }

    #[test]
    fn controls_centre_their_text_as_blink_aligns_block_content() {
        let document = Document::parse_markup(
            r#"<style>* { margin: 0; padding: 0; border: 0; font-size: 10px; line-height: 12px } input, select, button { display: block; height: 30px } .short { height: 4px }</style><input placeholder="p"><select><option>s</option></select><button>b</button><button class="short">t</button>"#,
        )
        .expect("control document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let result = layout_with_state(
            &document,
            &stylesheet,
            Size {
                width: 240.0,
                height: 200.0,
            },
            &StyleState::default(),
        );
        let text_offsets = result
            .root
            .children
            .iter()
            .map(|control| control.text[0].y - control.rect.y)
            .collect::<Vec<_>>();
        // the field's editor drops its 12px line for normal, 12.5px, under a taller fixed height,
        // and a short button keeps its text at the top instead of overflowing upward
        assert_eq!(text_offsets, [9.75, 10.0, 10.0, 1.0]);
    }

    #[test]
    fn password_controls_mask_display_text_without_changing_live_value() {
        let document = Document::parse_markup(
            r#"<input id="secret" type="password" value="s😀cret" style="display: block; width: 120px; height: 28px">"#,
        )
        .expect("password document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let mut state = StyleState {
            focused: Some(document.node_at(&[0])),
            ..Default::default()
        };
        state
            .text_selections
            .make_mut()
            .insert(document.node_at(&[0]), (1, 3, false));
        let result = layout_with_state(
            &document,
            &stylesheet,
            Size {
                width: 200.0,
                height: 80.0,
            },
            &state,
        );
        let input = &result.root.children[0];
        assert_eq!(input.control_value.as_deref(), Some("s😀cret"));
        assert_eq!(input.text[0].text, "*******");
        assert_eq!(
            input.control_selection.as_deref().copied(),
            Some((1, 3, false))
        );
        assert!(input.control_focused);
    }

    #[test]
    fn textarea_layout_carries_multiline_live_value_without_child_text_duplication() {
        let document = Document::parse_markup(
            "<textarea id='note' style='display: block; width: 120px; height: 54px'>initial\ntext</textarea>",
        )
        .expect("textarea document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let mut state = StyleState {
            focused: Some(document.node_at(&[0])),
            ..Default::default()
        };
        state
            .control_values
            .make_mut()
            .insert(document.node_at(&[0]), "live\nvalue".to_string());
        state
            .text_selections
            .make_mut()
            .insert(document.node_at(&[0]), (1, 7, false));
        let result = layout_with_state(
            &document,
            &stylesheet,
            Size {
                width: 200.0,
                height: 100.0,
            },
            &state,
        );
        let textarea = &result.root.children[0];
        assert_eq!(textarea.control_value.as_deref(), Some("live\nvalue"));
        assert_eq!(
            textarea.control_selection.as_deref().copied(),
            Some((1, 7, false))
        );
        assert!(textarea.control_focused);
        assert_eq!(textarea.text.len(), 2);
        assert_eq!(textarea.text[0].text, "live");
        assert_eq!(textarea.text[1].text, "value");
        assert!(textarea.text[1].y > textarea.text[0].y);
    }

    #[test]
    fn textarea_layout_wraps_to_content_width_and_honors_wrap_off() {
        let document = Document::parse_markup(
            "<textarea id='wrapped' style='display: block; width: 24px; height: 80px; padding: 0; border: 0; font-size: 16px'>old</textarea><textarea id='off' wrap='off' style='display: block; width: 24px; height: 80px; padding: 0; border: 0; font-size: 16px'>old</textarea>",
        )
        .expect("textarea document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let mut state = StyleState::default();
        state
            .control_values
            .make_mut()
            .insert(document.node_at(&[0]), "abcdef".to_string());
        state
            .control_values
            .make_mut()
            .insert(document.node_at(&[1]), "abcdef".to_string());
        let result = layout_with_state(
            &document,
            &stylesheet,
            Size {
                width: 120.0,
                height: 200.0,
            },
            &state,
        );
        let wrapped = &result.root.children[0];
        let no_wrap = &result.root.children[1];
        assert_eq!(
            wrapped
                .text
                .iter()
                .map(|run| run.text.as_str())
                .collect::<Vec<_>>(),
            ["ab", "cd", "ef"]
        );
        assert_eq!(no_wrap.text.len(), 1);
        assert_eq!(no_wrap.text[0].text, "abcdef");
    }

    #[test]
    fn inherited_text_color_reaches_nested_blocks() {
        let document = Document::parse_markup(
            "<style>body { color: #42d3b4; }</style><body><main>hello</main></body>",
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let result = layout(
            &document,
            &stylesheet,
            Size {
                width: 120.0,
                height: 80.0,
            },
        );
        let body = &result.root.children[0];
        assert_eq!(body.children[0].text[0].color, Color::opaque(66, 211, 180));
    }

    #[test]
    fn flex_row_distributes_growing_items_and_gap() {
        let document = Document::parse_markup(
            "<style>#row { display: flex; width: 180px; gap: 10px; } #left { flex-grow: 1; } #right { flex-grow: 2; }</style><div id='row'><p id='left'>left</p><p id='right'>right</p></div>",
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let result = layout(
            &document,
            &stylesheet,
            Size {
                width: 240.0,
                height: 160.0,
            },
        );
        let row = &result.root.children[0];
        assert_eq!(row.rect.width, 180.0);
        assert_eq!(row.children.len(), 2);
        assert!(row.children[1].rect.x > row.children[0].rect.x);
        assert!(row.children[1].rect.width > row.children[0].rect.width);
        assert!(
            row.children[1].rect.x - (row.children[0].rect.x + row.children[0].rect.width) >= 9.9
        );
    }

    #[test]
    fn flex_column_centers_items_in_an_explicit_height() {
        let document = Document::parse_markup(
            "<style>#column { display: flex; flex-direction: column; width: 100px; height: 100px; gap: 10px; align-items: center; } p { width: 20px; height: 20px; margin: 0; }</style><div id='column'><p>one</p><p>two</p></div>",
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let result = layout(
            &document,
            &stylesheet,
            Size {
                width: 160.0,
                height: 160.0,
            },
        );
        let column = &result.root.children[0];
        assert_eq!(column.rect.width, 100.0);
        assert_eq!(column.rect.height, 100.0);
        assert_eq!(column.children[0].rect.x, 40.0);
        assert_eq!(
            column.children[1].rect.y,
            column.children[0].rect.bottom() + 10.0
        );
    }

    #[test]
    fn flex_containers_remain_in_block_parent_flow() {
        let document = Document::parse_markup(
            "<body><main style='display: flex;'><p>inside</p></main><p>after</p></body>",
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse("").expect("empty css should parse");
        let result = layout(
            &document,
            &stylesheet,
            Size {
                width: 240.0,
                height: 160.0,
            },
        );
        let body = &result.root.children[0];
        assert_eq!(body.children.len(), 2);
        assert_eq!(body.children[0].tag, "main");
        assert_eq!(body.children[0].children[0].tag, "p");
        assert!(body.children[1].rect.y >= body.children[0].rect.bottom());
    }

    #[test]
    fn grid_places_children_in_tracks_with_gap() {
        let document = Document::parse_markup(
            "<style>#grid { display: grid; width: 200px; grid-template-columns: 1fr 2fr; grid-template-rows: 30px 40px; gap: 10px; } #grid > p { height: 20px; margin: 0; }</style><div id='grid'><p>one</p><p>two</p><p>three</p><p>four</p></div>",
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let result = layout(
            &document,
            &stylesheet,
            Size {
                width: 240.0,
                height: 160.0,
            },
        );
        let grid = &result.root.children[0];
        assert_eq!(grid.rect.width, 200.0);
        assert_eq!(grid.rect.height, 80.0);
        assert_eq!(grid.children.len(), 4);
        assert!((grid.children[0].rect.width - 63.333).abs() < 0.01);
        assert!((grid.children[1].rect.x - 73.333).abs() < 0.01);
        assert_eq!(grid.children[2].rect.y, 40.0);
        assert_eq!(grid.children[3].rect.y, 40.0);
    }

    #[test]
    fn grid_item_percentage_heights_resolve_against_the_area() {
        // clip's editor: a fixed height grid whose flexible row holds a 100% tall child, which
        // must take the row's height rather than its own content's
        let document = Document::parse_markup(
            "<style>#grid { display: grid; width: 200px; height: 120px; grid-template-rows: minmax(0, 1fr) 20px; } #grid > div { margin: 0; } #fill { height: 100%; } #fill > i { display: block; height: 500px; } #half { min-height: 50%; }</style><div id='grid'><div id='fill'><i></i></div><div id='half'></div></div>",
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let result = layout(
            &document,
            &stylesheet,
            Size {
                width: 240.0,
                height: 160.0,
            },
        );
        let grid = &result.root.children[0];
        assert_eq!(grid.rect.height, 120.0);
        assert_eq!(grid.children[0].rect.height, 100.0);
        assert_eq!(grid.children[1].rect.y, 100.0);
        assert_eq!(grid.children[1].rect.height, 20.0);
    }

    #[test]
    fn flex_and_grid_children_include_generated_content_boxes() {
        let document = Document::parse_markup(
            "<style>#row { display: flex; margin: 0; } #row::before { content: 'badge'; } #grid { display: grid; grid-template-columns: 60px; margin: 0; } #grid::after { content: 'tail'; }</style><div id='row'><p>one</p></div><div id='grid'><p>cell</p></div>",
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let result = layout(
            &document,
            &stylesheet,
            Size {
                width: 200.0,
                height: 120.0,
            },
        );
        let row = &result.root.children[0];
        let badge = find_box(row, "::before").expect("flex before box should exist");
        assert!(!badge.text.is_empty(), "the generated text joins the item");
        let grid = &result.root.children[1];
        let tail = find_box(grid, "::after").expect("grid after box should exist");
        assert_eq!(
            tail.rect.x, 0.0,
            "the generated item takes the first free track"
        );

        // the generated text runs join paint through the normal box path
        let runs = collect_text_runs(&result.root);
        let text = runs
            .iter()
            .map(|run| run.text.as_str())
            .collect::<Vec<_>>()
            .join("");
        assert!(
            text.contains("badge") && text.contains("tail"),
            "generated flex and grid content paints, got {text}"
        );
    }

    #[test]
    fn positioned_children_leave_flow_and_use_relative_containing_blocks() {
        let document = Document::parse_markup(
            "<style>#stage { position: relative; width: 200px; height: 100px; margin: 0; } #overlay { position: absolute; left: 30px; top: 20px; width: 40px; height: 20px; margin: 0; } #flow { width: 20px; height: 10px; margin: 0; }</style><div id='stage'><div id='overlay'></div><div id='flow'></div></div>",
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let result = layout(
            &document,
            &stylesheet,
            Size {
                width: 240.0,
                height: 160.0,
            },
        );
        let stage = &result.root.children[0];
        assert_eq!(stage.children.len(), 2);
        let flow = &stage.children[0];
        let overlay = &stage.children[1];
        assert_eq!(flow.node, document.node_at(&[1, 1]));
        assert_eq!(flow.rect.y, 0.0);
        assert_eq!(overlay.node, document.node_at(&[1, 0]));
        assert_eq!(overlay.rect.x, 30.0);
        assert_eq!(overlay.rect.y, 20.0);
        assert_eq!(overlay.rect.width, 40.0);
        assert_eq!(overlay.rect.height, 20.0);
    }

    #[test]
    fn fixed_children_anchor_to_the_viewport() {
        let document = Document::parse_markup(
            "<style>#fixed { position: fixed; right: 10px; bottom: 5px; width: 20px; height: 10px; margin: 0; }</style><div id='fixed'></div>",
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let result = layout(
            &document,
            &stylesheet,
            Size {
                width: 120.0,
                height: 80.0,
            },
        );
        let fixed = &result.root.children[0];
        assert_eq!(fixed.rect.x, 90.0);
        assert_eq!(fixed.rect.y, 65.0);
    }

    #[test]
    fn nested_absolute_children_use_the_nearest_positioned_ancestor() {
        let document = Document::parse_markup(
            "<style>#stage { position: relative; width: 200px; height: 100px; margin: 0; } #wrapper { margin: 0; } #overlay { position: absolute; bottom: 10px; width: 40px; height: 10px; margin: 0; }</style><div id='stage'><div id='wrapper'><div id='overlay'></div></div></div>",
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let result = layout(
            &document,
            &stylesheet,
            Size {
                width: 240.0,
                height: 160.0,
            },
        );
        let stage = &result.root.children[0];
        let wrapper = &stage.children[0];
        let overlay = &wrapper.children[0];
        assert_eq!(overlay.node, document.node_at(&[1, 0, 0]));
        assert_eq!(overlay.rect.y, 80.0);
    }

    #[test]
    fn absolute_children_place_against_the_padding_box_of_a_bordered_ancestor() {
        let document = Document::parse_markup(
            "<style>body { margin: 0 } .stage { position: relative; width: 100px; height: 50px; border-style: solid; border-width: 3px 7px 2px 5px; padding: 4px } .fill { position: absolute; left: 0; top: 0; width: 100%; height: 100% } .corner { position: absolute; right: 0; bottom: 0; width: 10px; height: 10px }</style><div class='stage'><div class='fill'></div><div class='corner'></div></div><div class='stage' style='display: flex'><div class='fill'></div><div class='corner'></div></div>",
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let result = layout(
            &document,
            &stylesheet,
            Size {
                width: 240.0,
                height: 200.0,
            },
        );
        for stage in &result.root.children[..2] {
            let top = stage.rect.y;
            let fill = stage.children[0].rect;
            let corner = stage.children[1].rect;
            assert_eq!((fill.x, fill.y - top), (5.0, 3.0));
            assert_eq!((fill.width, fill.height), (108.0, 58.0));
            assert_eq!((corner.x, corner.y - top), (103.0, 51.0));
        }
    }

    #[test]
    fn hidden_overflow_clips_paint_and_hit_testing() {
        let document = Document::parse_markup(
            "<style>#clip { width: 20px; height: 20px; overflow: hidden; margin: 0; } #child { width: 40px; height: 40px; margin: 0; background: #ff0000; }</style><div id='clip'><div id='child'></div></div>",
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let result = layout(
            &document,
            &stylesheet,
            Size {
                width: 80.0,
                height: 80.0,
            },
        );
        assert_eq!(result.hit_test(10.0, 10.0), Some(document.node_at(&[1, 0])));
        assert_eq!(result.hit_test(30.0, 10.0), None);
        let canvas = result.paint();
        let inside = ((10 * canvas.width() + 10) * 4) as usize;
        let outside = ((10 * canvas.width() + 30) * 4) as usize;
        assert_eq!(&canvas.rgba_pixels()[inside..inside + 4], [255, 0, 0, 255]);
        assert_ne!(
            &canvas.rgba_pixels()[outside..outside + 4],
            [255, 0, 0, 255]
        );
    }

    #[test]
    fn clip_paths_cut_paint_and_hit_testing_for_the_whole_subtree() {
        let document = Document::parse_markup(
            "<style>#cut { width: 40px; height: 40px; margin: 0; background: #ff0000; clip-path: polygon(0 0, calc(100% - 14px) 0, 100% 14px, 100% 100%, 0 100%); } #child { width: 40px; height: 10px; margin: 0; background: #0000ff; } #hidden { position: absolute; left: 50px; top: 0; width: 20px; height: 20px; background: #00ff00; clip-path: inset(50%); }</style><div id='cut'><div id='child'></div></div><div id='hidden'></div>",
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let result = layout(
            &document,
            &stylesheet,
            Size {
                width: 80.0,
                height: 80.0,
            },
        );
        assert_eq!(result.hit_test(5.0, 2.0), Some(document.node_at(&[1, 0])));
        assert_eq!(result.hit_test(5.0, 20.0), Some(document.node_at(&[1])));
        assert_eq!(result.hit_test(38.0, 2.0), None);
        assert_eq!(result.hit_test(60.0, 10.0), None);
        let canvas = result.paint();
        let pixel = |x: u32, y: u32| {
            let index = ((y * canvas.width() + x) * 4) as usize;
            canvas.rgba_pixels()[index..index + 4].to_vec()
        };
        assert_eq!(pixel(5, 2), [0, 0, 255, 255]);
        assert_eq!(pixel(5, 20), [255, 0, 0, 255]);
        assert_eq!(pixel(38, 2), pixel(78, 78));
        assert_eq!(pixel(60, 10), pixel(78, 78));
    }

    #[test]
    fn shadow_lists_stack_outside_the_border_box_and_inset_inside_the_padding_box() {
        let document = Document::parse_markup(
            "<style>div { position: absolute; top: 20px; width: 40px; height: 40px; } #card { left: 20px; background: rgba(0, 0, 255, 0.5); box-shadow: inset 0 0 0 4px #00ff00, 10px 0 0 #ff0000, 20px 0 0 #000000; } #soft { left: 110px; box-shadow: 0 0 10px #000000; }</style><div id='card'></div><div id='soft'></div>",
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let canvas = layout(
            &document,
            &stylesheet,
            Size {
                width: 180.0,
                height: 80.0,
            },
        )
        .paint();
        let pixel = |x: u32, y: u32| {
            let index = ((y * canvas.width() + x) * 4) as usize;
            canvas.rgba_pixels()[index..index + 4].to_vec()
        };
        assert_eq!(pixel(22, 40), [0, 255, 0, 255]);
        let page = pixel(178, 78);
        let middle = pixel(40, 40);
        assert!(
            (0..2).all(|channel| middle[channel].abs_diff(page[channel] / 2) <= 1),
            "no outer shadow under a translucent box: {middle:?}"
        );
        assert_eq!(
            pixel(65, 40),
            [255, 0, 0, 255],
            "the first shadow is on top"
        );
        assert_eq!(pixel(75, 40), [0, 0, 0, 255]);
        assert_eq!(pixel(85, 40), page);
        let edge = pixel(109, 40)[0];
        assert!(
            (120..150).contains(&edge),
            "a blurred edge is half covered: {edge}"
        );
        assert!(
            page[0] - pixel(100, 40)[0] <= 10,
            "the blur fades out by its radius"
        );
        assert_eq!(pixel(130, 40), page, "nothing paints under the box");
    }

    #[test]
    fn pointer_events_and_user_select_none_pass_through_until_a_descendant_opts_back_in() {
        let document = Document::parse_markup(
            "<style>#app { user-select: none; } #base { width: 60px; height: 40px; margin: 0; } #veil { position: absolute; left: 0; top: 0; width: 60px; height: 40px; pointer-events: none; } #back { position: absolute; left: 40px; top: 20px; width: 10px; height: 10px; pointer-events: auto; } p { margin: 0; } .field { user-select: text; }</style><div id='base'></div><div id='veil'><div id='back'></div></div><div id='app'><p>locked</p><p class='field'>free</p></div>",
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let result = layout(
            &document,
            &stylesheet,
            Size {
                width: 200.0,
                height: 200.0,
            },
        );
        assert_eq!(result.hit_test(10.0, 10.0), Some(document.node_at(&[1])));
        assert_eq!(result.hit_test(45.0, 25.0), Some(document.node_at(&[2, 0])));
        let selectable = result
            .prose_runs()
            .into_iter()
            .map(|prose| prose.run.text.trim().to_string())
            .collect::<Vec<_>>();
        assert_eq!(selectable, ["free"]);
    }

    #[test]
    fn scroll_extent_ends_with_the_padding_after_the_children_margin_boxes() {
        let document = Document::parse_markup(
            "<style>body { margin: 0 } #scroller { width: 100px; height: 100px; padding: 10px; border: 4px solid red; overflow: auto } #content { width: 300px; height: 300px; margin: 0 7px 5px 0 }</style><div id='scroller'><div id='content'></div></div>",
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let mut state = StyleState::default();
        state
            .scroll_offsets
            .make_mut()
            .insert(document.node_at(&[1]), (1000.0, 1000.0));
        let result = layout_with_state(
            &document,
            &stylesheet,
            Size {
                width: 400.0,
                height: 400.0,
            },
            &state,
        );
        let scroller = &result.root.children[0];
        // chromium: scrollWidth 327 and scrollHeight 325 inside the 4px borders, 105px client
        assert_eq!(
            scroller.scroll_content,
            Size {
                width: 335.0,
                height: 333.0
            }
        );
        assert_eq!(scroller.scroll_offset, (222.0, 220.0));
    }

    #[test]
    fn auto_overflow_scrolls_paint_and_hit_testing_with_bounded_offsets() {
        let document = Document::parse_markup(
            "<style>#viewport { width: 40px; height: 20px; overflow: auto; margin: 0; } #content { width: 80px; height: 60px; margin: 0; background: #ff0000; }</style><div id='viewport'><div id='content'></div></div>",
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let mut state = StyleState::default();
        state
            .scroll_offsets
            .make_mut()
            .insert(document.node_at(&[1]), (20.0, 30.0));
        let result = layout_with_state(
            &document,
            &stylesheet,
            Size {
                width: 80.0,
                height: 80.0,
            },
            &state,
        );
        let viewport = &result.root.children[0];
        let content = &viewport.children[0];
        assert_eq!(
            viewport.scroll_content,
            Size {
                width: 80.0,
                height: 60.0
            }
        );
        assert_eq!(viewport.scroll_offset, (20.0, 30.0));
        assert_eq!(content.rect.x, -20.0);
        assert_eq!(content.rect.y, -30.0);
        assert_eq!(result.hit_test(10.0, 4.0), Some(document.node_at(&[1, 0])));
        assert_eq!(result.hit_test(50.0, 4.0), None);
        assert_eq!(result.hit_test(10.0, 15.0), Some(document.node_at(&[1])));
        let target = result
            .scroll_target_at(10.0, 10.0)
            .expect("point should resolve to the scroll container");
        assert_eq!(target.node, document.node_at(&[1]));
        assert_eq!(target.max_x, 55.0);
        assert_eq!(target.max_y, 55.0);
        let canvas = result.paint();
        let inside = ((4 * canvas.width() + 10) * 4) as usize;
        let outside = ((4 * canvas.width() + 50) * 4) as usize;
        assert_eq!(&canvas.rgba_pixels()[inside..inside + 4], [255, 0, 0, 255]);
        assert_ne!(
            &canvas.rgba_pixels()[outside..outside + 4],
            [255, 0, 0, 255]
        );
    }

    #[test]
    fn scrollbars_sit_inside_the_border_in_the_look_their_styles_pick() {
        let markup = "<style>body { margin: 0; } .box { width: 80px; height: 80px; overflow: auto; border: 2px solid #000; } .box div { width: 160px; height: 120px; background: #f00; } #thin { scrollbar-width: thin; } #color { scrollbar-color: #0f0 #00f; } .wk::-webkit-scrollbar { width: 12px; height: 8px; } .wk::-webkit-scrollbar-thumb { background: #ff0; } .wk::-webkit-scrollbar-thumb:hover { background: #f0f; } .wk::-webkit-scrollbar-track { background: #0ff; } #both { scrollbar-width: thin; } #hidden::-webkit-scrollbar { display: none; } #none { scrollbar-width: none; } #zero::-webkit-scrollbar { width: 0; height: 0; }</style><div class='box' id='native'><div></div></div><div class='box' id='thin'><div></div></div><div class='box' id='color'><div></div></div><div class='box wk' id='wk'><div></div></div><div class='box wk' id='both'><div></div></div><div class='box' id='hidden'><div></div></div><div class='box' id='none'><div></div></div><div class='box' id='zero'><div></div></div>";
        let document = Document::parse_markup(markup).expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let viewport = Size {
            width: 200.0,
            height: 700.0,
        };
        let paint = |state: &StyleState| {
            let result = layout_with_state(&document, &stylesheet, viewport, state);
            let canvas = result.paint();
            (result, canvas)
        };
        let (result, canvas) = paint(&StyleState::default());
        let pixel = |canvas: &crate::paint::Canvas, x: u32, y: u32| {
            let at = ((y * canvas.width() + x) * 4) as usize;
            <[u8; 4]>::try_from(&canvas.rgba_pixels()[at..at + 4]).unwrap()
        };
        let metrics = |index: usize| scrollbar_metrics(&result.body().children[index]);
        let tracks = |index: usize| {
            let metrics = metrics(index);
            (metrics.vertical_track, metrics.horizontal_track)
        };
        assert_eq!(
            tracks(0),
            (
                Some(Rect {
                    x: 67.0,
                    y: 2.0,
                    width: 15.0,
                    height: 65.0
                }),
                Some(Rect {
                    x: 2.0,
                    y: 67.0,
                    width: 65.0,
                    height: 15.0
                })
            )
        );
        assert_eq!(metrics(0).scrollport.width, 69.0);
        // the native thumb is a 9px pill between the arrow buttons, 3px in from each side
        let placement = thumb_placement(&result.body().children[0], &metrics(0), true).unwrap();
        assert_eq!(
            placement.thumb,
            Rect {
                x: 70.0,
                y: 20.0,
                width: 9.0,
                height: 16.0
            }
        );
        assert_eq!(pixel(&canvas, 10, 10), [255, 0, 0, 255]);
        assert_eq!(pixel(&canvas, 74, 28), [139, 139, 139, 255]);
        assert_eq!(pixel(&canvas, 68, 40), [252, 252, 252, 255]);
        assert_eq!(pixel(&canvas, 74, 74), [252, 252, 252, 255]);
        assert_eq!(pixel(&canvas, 83, 40), [0, 0, 0, 255]);
        assert_eq!(tracks(1).0.map(|track| track.width), Some(10.0));
        assert_eq!(pixel(&canvas, 74, 2 * 84 + 28), [0, 255, 0, 255]);
        assert_eq!(pixel(&canvas, 68, 2 * 84 + 40), [0, 0, 255, 255]);
        // webkit parts fill the bar with no buttons, and a corner no rule styles is white
        let wk = 3 * 84;
        assert_eq!(
            tracks(3).0.map(|track| (track.width, track.height)),
            Some((12.0, 72.0))
        );
        assert_eq!(pixel(&canvas, 76, wk + 20), [255, 255, 0, 255]);
        assert_eq!(pixel(&canvas, 76, wk + 60), [0, 255, 255, 255]);
        assert_eq!(pixel(&canvas, 76, wk + 78), [255, 255, 255, 255]);
        assert_eq!(tracks(4).0.map(|track| track.width), Some(10.0));
        for index in 5..8 {
            assert_eq!(tracks(index), (None, None));
        }
        let hovered = StyleState {
            hovered_part: Some((
                document.find_element_by_id("wk").unwrap(),
                PseudoElement::ScrollbarThumb,
            )),
            ..StyleState::default()
        };
        assert_eq!(pixel(&paint(&hovered).1, 76, wk + 20), [255, 0, 255, 255]);
    }

    #[test]
    fn min_and_max_sizes_bound_auto_heights_and_shrink_to_fit_widths() {
        for display in ["flex; flex-direction: column", "grid"] {
            let markup = format!(
                "<style>* {{ margin: 0; }} #tall {{ display: {display}; max-height: 30px; }} #short {{ display: {display}; min-height: 50px; }} #tall div {{ height: 100px; flex-shrink: 0; }} span {{ display: inline-block; max-width: 40px; min-width: 0; }} em {{ display: inline-block; min-width: 90px; }}</style><div id='tall'><div></div></div><div id='short'></div><p><span>a b c d e f g h i j k</span><em>x</em></p>"
            );
            let document = Document::parse_markup(&markup).expect("document should parse");
            let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
            let result = layout(
                &document,
                &stylesheet,
                Size {
                    width: 400.0,
                    height: 400.0,
                },
            );
            let children = &result.root.children;
            assert_eq!(children[0].rect.height, 30.0, "{display}");
            assert_eq!(children[1].rect.height, 50.0, "{display}");
            assert_eq!(
                find_box(&result.root, "span").expect("span").rect.width,
                40.0
            );
            assert_eq!(find_box(&result.root, "em").expect("em").rect.width, 90.0);
        }
    }

    #[test]
    fn a_flex_row_counts_its_gaps_in_its_max_content_width() {
        let markup = "<style>* { margin: 0; } section { display: flex; } nav { display: flex; gap: 8px; } i { width: 30px; } b { width: 20px; } u { width: 10px; }</style><section><nav><i></i><b></b><u></u></nav></section>";
        let document = Document::parse_markup(markup).expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let result = layout(
            &document,
            &stylesheet,
            Size {
                width: 400.0,
                height: 100.0,
            },
        );
        assert_eq!(find_box(&result.root, "nav").expect("nav").rect.width, 76.0);
        assert_eq!(find_box(&result.root, "u").expect("u").rect.width, 10.0);
    }

    #[test]
    fn an_empty_text_field_sits_on_the_line_as_a_filled_one_does() {
        let line = |field: &str| {
            let markup = format!(
                "<style>* {{ margin: 0; }} section {{ font-size: 13px; line-height: 19px; }} input {{ height: 23px; font-size: 12px; padding: 0 4px; border: 1px solid; }}</style><section>{field}</section>"
            );
            let document = Document::parse_markup(&markup).expect("document should parse");
            let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
            let result = layout(
                &document,
                &stylesheet,
                Size {
                    width: 300.0,
                    height: 200.0,
                },
            );
            let section = find_box(&result.root, "section").expect("section");
            let input = find_box(section, "input").expect("input");
            (section.rect.height, input.rect.y - section.rect.y)
        };
        let filled = line("<input value='abc'>");
        assert_eq!(line("<input>"), filled);
        assert_eq!(line("<input placeholder='hint'>"), filled);
        assert_eq!(line("<input type='password'>"), filled);
        // a number field is a text field with its value in it
        assert_eq!(line("<input type='number' value='5'>"), filled);
        assert_eq!(line("<input value='abc' style='overflow: hidden'>"), filled);
        // a checkbox has no text, so the label that leads with one sits with the box's bottom
        // on the baseline and the line grows past the 19px its text alone would take
        let boxed = line(
            "<label style='display: inline-flex'><input type='checkbox' style='width: 30px; height: 17px; padding: 0; border: 0'><span>text</span></label>",
        );
        assert!(boxed.0 > 19.0, "{boxed:?}");
        let worded = line(
            "<label style='display: inline-flex'><span>text</span><input type='checkbox' style='width: 30px; height: 17px; padding: 0; border: 0'></label>",
        );
        assert!(worded.0 < boxed.0, "{worded:?} {boxed:?}");
    }

    #[test]
    fn a_table_column_takes_its_share_and_a_grid_cell_shrinks_to_its_fixed_tracks() {
        let markup = "<style>* { margin: 0; padding: 0; } table { width: 400px; border-collapse: collapse; } #share { width: 25%; } #fixed { width: 60px; } .cell { display: grid; grid-template-columns: 10px minmax(0, 1fr) 20px; } u { display: block; white-space: nowrap; }</style><table><tr><th id='share'></th><th id='fixed'></th><th id='rest'></th></tr><tr><td><div class='cell'><i></i><u>a long line of text that would be far wider than a quarter</u><b></b></div></td><td></td><td></td></tr></table>";
        let document = Document::parse_markup(markup).expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let result = layout(
            &document,
            &stylesheet,
            Size {
                width: 800.0,
                height: 300.0,
            },
        );
        let table = find_box(&result.root, "table").expect("table");
        let widths = ["th", "td"].map(|tag| find_box(table, tag).expect("cell").rect.width);
        // the first column is a quarter of the table whatever its cell could spread to
        assert_eq!(table.rect.width, 400.0);
        assert_eq!(widths, [100.0, 100.0]);
        let cell = find_box(table, "div").expect("grid");
        assert_eq!(cell.rect.width, 100.0);
    }

    #[test]
    fn a_fixed_table_keeps_its_width_and_shares_what_is_over_among_its_length_columns() {
        let markup = "<style>* { margin: 0; padding: 0; } table { width: 400px; table-layout: fixed; border-collapse: collapse; } td { white-space: nowrap; } #a { width: 25%; } #b { width: 100px; } #c { width: 150px; }</style><table><tr><th id='a'></th><th id='b'></th><th id='c'></th></tr><tr><td>a line of text far wider than the quarter of the table it sits in</td><td></td><td></td></tr></table>";
        let document = Document::parse_markup(markup).expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let result = layout(
            &document,
            &stylesheet,
            Size {
                width: 800.0,
                height: 300.0,
            },
        );
        let table = find_box(&result.root, "table").expect("table");
        let row = &find_box(table, "tr").expect("row").children;
        let widths = row
            .iter()
            .map(|cell| cell.rect.width.round())
            .collect::<Vec<_>>();
        // the quarter stays a quarter, and the 50px left over goes to the other two as 2 to 3
        assert_eq!(table.rect.width, 400.0);
        assert_eq!(widths, [100.0, 120.0, 180.0]);
    }

    #[test]
    fn a_flex_column_is_as_wide_as_its_widest_inline_child() {
        let markup = "<style>* { margin: 0; padding: 0; } #grid { display: grid; grid-template-columns: 1fr auto; width: 400px; } #side { display: flex; flex-direction: column; } b { display: inline-block; width: 50px; height: 10px; } i { display: inline-block; width: 70px; height: 10px; }</style><div id='grid'><div id='body'></div><div id='side'><b></b><i></i><b></b></div></div>";
        let document = Document::parse_markup(markup).expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let result = layout(
            &document,
            &stylesheet,
            Size {
                width: 800.0,
                height: 300.0,
            },
        );
        let grid = find_box(&result.root, "div").expect("grid");
        let widths = grid
            .children
            .iter()
            .map(|item| item.rect.width)
            .collect::<Vec<_>>();
        assert_eq!(widths, [330.0, 70.0]);
    }

    #[test]
    fn a_space_that_ends_an_inline_child_counts_toward_the_width_of_its_line() {
        let markup = "<style>* { margin: 0; padding: 0; } @font-face { font-family: 'Ceri Web'; src: url('ceri-web.woff2'); } body { font: 16px 'Ceri Web'; } div { display: flex; } </style><div><span id='a'><b>ab </b><i>cd</i></span></div><div><u>ab cd</u></div>";
        let document = Document::parse_markup(markup).expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let result = layout(
            &document,
            &stylesheet,
            Size {
                width: 800.0,
                height: 300.0,
            },
        );
        let widths = ["span", "u"].map(|tag| find_box(&result.root, tag).expect("item").rect.width);
        assert!(widths[0] > 0.0);
        assert_eq!(widths[0], widths[1]);
    }

    #[test]
    fn a_clipping_inline_flex_box_keeps_the_baseline_of_its_first_item() {
        let line = |display: &str| {
            let markup = format!(
                "<style>* {{ margin: 0; padding: 0; }} body {{ font-size: 16px; line-height: 20px; }} span {{ display: {display}; overflow: hidden; margin-bottom: 30px; }}</style><div><span>text</span></div>"
            );
            let document = Document::parse_markup(&markup).expect("document should parse");
            let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
            let result = layout(
                &document,
                &stylesheet,
                Size {
                    width: 800.0,
                    height: 300.0,
                },
            );
            find_box(&result.root, "div").expect("line").rect.height
        };
        // the margin hangs below the baseline of the text, where a clipping inline-block
        // stands wholly above the baseline and the line adds its own descent beneath
        assert_eq!(line("inline-flex"), 50.0);
        assert_eq!(line("inline-grid"), 50.0);
        assert!(line("inline-block") > 50.0);
    }

    #[test]
    fn the_elements_inside_an_svg_are_measured_by_the_shapes_they_draw() {
        let markup = "<style>* { margin: 0; padding: 0; } svg { display: block; margin: 7px; }</style><svg width='100' height='100' viewBox='0 0 50 50'><g id='g' transform='translate(5 5)'><rect id='r' x='10' y='10' width='20' height='5'/><path id='p' d='M0 0 C 0 20 20 20 20 0'/></g></svg>";
        let document = Document::parse_markup(markup).expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let result = layout(
            &document,
            &stylesheet,
            Size {
                width: 800.0,
                height: 300.0,
            },
        );
        let index = result.box_index();
        let measured = |id: &str| {
            let rect = index[&document.find_element_by_id(id).expect("element")][0].rect;
            [rect.x, rect.y, rect.width, rect.height]
        };
        assert_eq!(measured("r"), [37.0, 37.0, 40.0, 10.0]);
        // the curve reaches three quarters of the way to its control points
        assert_eq!(measured("p"), [17.0, 17.0, 40.0, 30.0]);
        assert_eq!(measured("g"), [17.0, 17.0, 60.0, 30.0]);
    }

    #[test]
    fn svg_text_draws_its_glyph_outlines_on_the_baseline() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/fonts/ceri-test.ttf"
        );
        let face = crate::font::FontFace::parse(std::fs::read(path).expect("the font should read"))
            .expect("the font should parse");
        let fonts = Rc::new(crate::font::FontSet::new(Rc::new(face), None));
        let _fonts = crate::font::use_fonts(fonts, 1.0);
        let markup = "<style>* { margin: 0; padding: 0; } svg { display: block; }</style><svg width='300' height='100' font-size='20'><text id='start' x='10' y='50'>Ab \n  cd</text><text id='end' x='200' y='50' text-anchor='end'>Ab cd</text><g text-anchor='middle'><text id='middle' x='100' y='90'>Ab cd</text></g><text id='empty' x='5' y='5'>  </text></svg>";
        let document = Document::parse_markup(markup).expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let result = layout(
            &document,
            &stylesheet,
            Size {
                width: 800.0,
                height: 300.0,
            },
        );
        let index = result.box_index();
        let measured = |id: &str| {
            index
                .get(&document.find_element_by_id(id).expect("element"))
                .map(|boxes| boxes[0].rect)
        };
        let start = measured("start").expect("the text draws");
        let end = measured("end").expect("the anchored text draws");
        let middle = measured("middle").expect("the middle text draws");
        assert!(start.width > 20.0 && start.height > 5.0);
        assert!(start.x >= 9.0 && start.x < 14.0);
        // glyphs sit on the baseline, with only descenders below it
        assert!(start.y < 50.0 && start.y + start.height <= 56.0);
        // the collapsed spaces leave both runs the same width
        assert!((end.width - start.width).abs() < 0.5);
        assert!(end.x + end.width <= 200.5 && end.x + end.width > 195.0);
        assert!((middle.x + middle.width / 2.0 - 100.0).abs() < 3.0);
        assert!(measured("empty").is_none());
    }

    #[test]
    fn a_client_rect_is_the_box_as_its_transforms_leave_it() {
        let markup = "<style>* { margin: 0; padding: 0; } #a { width: 100px; height: 40px; transform: scale(0.5); } #b { width: 20px; height: 20px; }</style><div id='a'><div id='b'></div></div>";
        let document = Document::parse_markup(markup).expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let result = layout(
            &document,
            &stylesheet,
            Size {
                width: 800.0,
                height: 300.0,
            },
        );
        let index = result.box_index();
        let boxes = |id: &str| {
            let geometry = index[&document.find_element_by_id(id).expect("element")][0];
            let sides = |rect: Rect| [rect.x, rect.y, rect.width, rect.height];
            (sides(geometry.rect), sides(geometry.client))
        };
        // the layout box keeps its size, and the client rect shrinks about the middle
        assert_eq!(
            boxes("a"),
            ([0.0, 0.0, 100.0, 40.0], [25.0, 10.0, 50.0, 20.0])
        );
        assert_eq!(
            boxes("b"),
            ([0.0, 0.0, 20.0, 20.0], [25.0, 10.0, 10.0, 10.0])
        );
    }

    #[test]
    fn collapsed_rows_ruled_on_one_side_keep_the_room_of_their_rule() {
        let pitch = |border: &str| {
            let markup = format!(
                "<style>* {{ margin: 0; padding: 0; }} table {{ border-collapse: collapse; }} td {{ height: 20px; {border} }}</style><table><tr><td>a</td></tr><tr id='second'><td>b</td></tr></table>"
            );
            let document = Document::parse_markup(&markup).expect("document should parse");
            let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
            let result = layout(
                &document,
                &stylesheet,
                Size {
                    width: 800.0,
                    height: 300.0,
                },
            );
            let second = document.find_element_by_id("second").expect("row");
            result.box_index()[&second][0].rect.y
        };
        // a rule under each row has nothing to share with the row below it
        assert_eq!(pitch("border-bottom: 2px solid;"), 22.0);
        // rules all round share the one between two rows
        assert_eq!(pitch("border: 2px solid;"), 22.0);
        // a rule over the last row alone leaves the rows above it as they were
        let markup = "<style>* { margin: 0; padding: 0; } table { border-collapse: collapse; } td { height: 20px; border-bottom: 2px solid; } #last td { border-top: 2px solid; }</style><table><tr><td>a</td></tr><tr id='second'><td>b</td></tr><tr id='last'><td>c</td></tr></table>";
        let document = Document::parse_markup(markup).expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let result = layout(
            &document,
            &stylesheet,
            Size {
                width: 800.0,
                height: 300.0,
            },
        );
        let index = result.box_index();
        let top = |id: &str| {
            index[&document.find_element_by_id(id).expect("row")][0]
                .rect
                .y
        };
        assert_eq!([top("second"), top("last")], [22.0, 42.0]);
    }

    #[test]
    fn a_td_shown_as_a_flex_box_fills_one_column_whatever_it_spans() {
        let markup = "<style>* { margin: 0; padding: 0; } table { width: 300px; table-layout: fixed; border-collapse: collapse; } #flex { display: flex; } small { font-size: smaller; } p { font-size: 12px; }</style><table><tr><td>a</td><td>b</td><td>c</td></tr><tr><td id='flex' colspan='3'>d</td></tr></table><p><small id='small'>e</small></p>";
        let document = Document::parse_markup(markup).expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let result = layout(
            &document,
            &stylesheet,
            Size {
                width: 800.0,
                height: 300.0,
            },
        );
        let index = result.box_index();
        let flex = index[&document.find_element_by_id("flex").expect("cell")][0].rect;
        assert_eq!(flex.width, 100.0);
        // a step down in font size is a division by 1.2
        let line = find_box(&result.root, "p").expect("paragraph");
        assert_eq!(line.text[0].font_size, 10.0);
    }

    #[test]
    fn an_item_of_a_flex_column_keeps_to_its_widest_and_narrowest() {
        let widths = |align: &str| {
            let markup = format!(
                "<style>* {{ margin: 0; padding: 0; }} div {{ display: flex; flex-direction: column; width: 400px; align-items: {align}; }} p {{ max-width: 150px; }} b {{ min-width: 90px; }}</style><div><p>one two three four five six seven eight nine ten eleven twelve</p><b>x</b></div>"
            );
            let document = Document::parse_markup(&markup).expect("document should parse");
            let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
            let result = layout(
                &document,
                &stylesheet,
                Size {
                    width: 800.0,
                    height: 300.0,
                },
            );
            ["p", "b"].map(|tag| find_box(&result.root, tag).expect("item").rect.width)
        };
        assert_eq!(widths("stretch"), [150.0, 400.0]);
        assert_eq!(widths("center"), [150.0, 90.0]);
    }

    #[test]
    fn a_stable_gutter_keeps_the_room_of_a_scrollbar_that_is_not_showing() {
        let width = |gutter: &str| {
            let markup = format!(
                "<style>* {{ margin: 0; padding: 0; }} div {{ width: 200px; height: 100px; overflow: auto; scrollbar-gutter: {gutter}; }}</style><div><p>short</p></div>"
            );
            let document = Document::parse_markup(&markup).expect("document should parse");
            let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
            let result = layout(
                &document,
                &stylesheet,
                Size {
                    width: 800.0,
                    height: 300.0,
                },
            );
            find_box(&result.root, "p").expect("content").rect.width
        };
        assert_eq!(width("auto"), 200.0);
        assert_eq!(width("stable"), 200.0 - SCROLLBAR_THICKNESS);
    }

    #[test]
    fn platform_scrollbars_are_whole_device_pixels_wide() {
        // as measured in edge: 23 device pixels at 1.5, 26 at 1.75, and 18 for a thin bar there
        let bar = |scale: f32, thin: bool| {
            let _fonts = crate::font::use_fonts(Rc::new(crate::font::FontSet::default()), scale);
            let width = if thin { "thin" } else { "auto" };
            let markup = format!(
                "<style>* {{ margin: 0; padding: 0; }} div {{ width: 300px; height: 100px; overflow: auto; scrollbar-width: {width}; }} p {{ height: 500px; }}</style><div><p></p></div>"
            );
            let document = Document::parse_markup(&markup).expect("document should parse");
            let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
            let size = Size {
                width: 800.0,
                height: 300.0,
            };
            let result = layout(&document, &stylesheet, size);
            (300.0 - find_box(&result.root, "p").expect("content").rect.width) * scale
        };
        assert_eq!(bar(1.0, false), 15.0);
        assert!((bar(1.5, false) - 23.0).abs() < 1e-3);
        assert!((bar(1.75, false) - 26.0).abs() < 1e-3);
        assert!((bar(1.75, true) - 18.0).abs() < 1e-3);
    }

    #[test]
    fn a_box_out_of_the_flow_adds_nothing_to_the_width_of_what_holds_it() {
        let markup = "<style>* { margin: 0; padding: 0; } #row { display: flex; } #pill { position: relative; display: flex; } i { position: absolute; width: 300px; height: 10px; } b { width: 40px; height: 10px; }</style><div id='row'><div id='pill'><i></i><b></b></div></div>";
        let document = Document::parse_markup(markup).expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let result = layout(
            &document,
            &stylesheet,
            Size {
                width: 800.0,
                height: 300.0,
            },
        );
        let pill = document.find_element_by_id("pill").expect("pill");
        assert_eq!(result.box_index()[&pill][0].rect.width, 40.0);
    }

    #[test]
    fn a_cell_keeps_its_column_whatever_its_own_widest_says() {
        let markup = "<style>* { margin: 0; padding: 0; } table { width: 300px; border-collapse: collapse; } #clip { max-width: 0; overflow: hidden; white-space: nowrap; } #fixed { width: 100px; }</style><table><tr><td id='clip'>a long line that the cell cuts short</td><td id='fixed'>b</td></tr></table>";
        let document = Document::parse_markup(markup).expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let result = layout(
            &document,
            &stylesheet,
            Size {
                width: 800.0,
                height: 300.0,
            },
        );
        let index = result.box_index();
        let width = |id: &str| {
            index[&document.find_element_by_id(id).expect("cell")][0]
                .rect
                .width
        };
        assert_eq!([width("clip"), width("fixed")], [200.0, 100.0]);
    }

    #[test]
    fn a_flex_row_takes_the_baseline_of_its_first_item() {
        let markup = "<style>* { margin: 0; padding: 0; } @font-face { font-family: 'Ceri Web'; src: url('ceri-web.woff2'); } body { font: 16px/20px 'Ceri Web'; } #grid { display: grid; grid-template-columns: 100px 1fr; align-items: baseline; } #row { display: inline-flex; align-items: center; } i { width: 30px; height: 34px; }</style><div id='grid'><p id='label'>label</p><div><span id='row'><i></i><b>text</b></span></div></div>";
        let document = Document::parse_markup(markup).expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let result = layout(
            &document,
            &stylesheet,
            Size {
                width: 800.0,
                height: 300.0,
            },
        );
        let index = result.box_index();
        let top = |id: &str| {
            index[&document.find_element_by_id(id).expect("box")][0]
                .rect
                .y
        };
        let label = find_box(&result.root, "p").expect("label");
        let baseline = first_baseline(label).expect("label text");
        // the label's text sits on the bottom of the empty first item, not on the text beside it
        assert_eq!(baseline.round(), (top("row") + 34.0).round());
    }

    #[test]
    fn a_scrolling_grid_item_does_not_grow_its_flexible_row() {
        let height = |overflow: &str| {
            let markup = format!(
                "<style>* {{ margin: 0; }} section {{ display: grid; height: 200px; grid-template-rows: 20px 1fr; }} nav {{ overflow: {overflow}; }} i {{ display: block; height: 500px; }}</style><section><b></b><nav><i></i></nav></section>"
            );
            let document = Document::parse_markup(&markup).expect("document should parse");
            let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
            let result = layout(
                &document,
                &stylesheet,
                Size {
                    width: 300.0,
                    height: 400.0,
                },
            );
            find_box(&result.root, "nav").expect("nav").rect.height
        };
        // the row holds the item's content, unless the item scrolls it
        assert_eq!(height("visible"), 500.0);
        assert_eq!(height("auto"), 180.0);
        assert_eq!(height("hidden"), 180.0);
    }

    #[test]
    fn a_scrolling_grid_item_does_not_widen_its_flexible_column() {
        let width = |overflow: &str| {
            let markup = format!(
                "<style>* {{ margin: 0; }} section {{ display: grid; width: 200px; grid-template-columns: 50px 1fr; }} nav {{ overflow: {overflow}; }} i {{ display: block; width: 400px; height: 10px; }}</style><section><b></b><nav><i></i></nav></section>"
            );
            let document = Document::parse_markup(&markup).expect("document should parse");
            let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
            let result = layout(
                &document,
                &stylesheet,
                Size {
                    width: 800.0,
                    height: 100.0,
                },
            );
            find_box(&result.root, "nav").expect("nav").rect.width
        };
        // the column holds the item's content, unless the item scrolls it
        assert_eq!(width("visible"), 400.0);
        assert_eq!(width("auto"), 150.0);
        assert_eq!(width("hidden"), 150.0);
    }

    #[test]
    fn width_keywords_size_a_block_by_its_widest_narrowest_or_fitted_content() {
        let markup = "<style>* { margin: 0; } section { width: 50px; } i, b, u, s { display: block; } i { width: max-content; } b { width: min-content; } u, s { width: fit-content; } nav { display: flex; }</style><section><i>aaaa bbbb cccc</i><b>aaaa bbbb cccc</b><u>aaaa bbbb cccc</u><s>aaaa</s><nav><b>aaaa bbbb cccc</b></nav></section>";
        let document = Document::parse_markup(markup).expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let result = layout(
            &document,
            &stylesheet,
            Size {
                width: 400.0,
                height: 300.0,
            },
        );
        let width = |tag: &str| find_box(&result.root, tag).expect("box").rect.width;
        // one word alone fits the section, so fitted it is as wide as the word
        let word = width("s");
        assert!(word > 0.0 && word < 50.0, "{word}");
        // one line of three words overflows the section, the narrowest is one word wide, and
        // fitted content takes the room there is
        assert!(width("i") > 100.0, "{}", width("i"));
        assert_eq!(width("b"), word);
        assert_eq!(width("u"), 50.0);
        // a flex item sized to its narrowest content stays one word wide
        let nav = find_box(&result.root, "nav").expect("nav");
        assert_eq!(find_box(nav, "b").expect("item").rect.width, word);
    }

    #[test]
    fn a_run_of_text_in_a_flex_row_has_a_gap_beside_it_in_the_intrinsic_width() {
        let width = |gap: &str, inner: &str| {
            let markup = format!(
                "<style>* {{ margin: 0; }} section {{ display: flex; }} nav {{ display: flex; gap: {gap}; }} i {{ width: 30px; }}</style><section><nav>{inner}</nav></section>"
            );
            let document = Document::parse_markup(&markup).expect("document should parse");
            let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
            let result = layout(
                &document,
                &stylesheet,
                Size {
                    width: 400.0,
                    height: 100.0,
                },
            );
            find_box(&result.root, "nav").expect("nav").rect.width
        };
        assert_eq!(width("8px", "<i></i>Save"), width("0", "<i></i>Save") + 8.0);
        assert_eq!(
            width("8px", "<i></i>Save<i></i>"),
            width("0", "<i></i>Save<i></i>") + 16.0
        );
        // spaces between items are no item
        assert_eq!(width("8px", "<i></i> <i></i>"), 68.0);
    }

    #[test]
    fn a_scroller_laid_out_again_starts_from_the_scrollbar_it_had() {
        let port = |rows: usize| {
            let markup = format!(
                "<style>* {{ margin: 0; }} #port {{ width: 50px; height: 20px; overflow: auto; }} #port > p {{ height: 10px; }}</style><div id='port'>{}</div>",
                "<p></p>".repeat(rows)
            );
            Document::parse_markup(&markup).expect("document should parse")
        };
        let shown = |document: &Document| {
            let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
            let size = Size {
                width: 200.0,
                height: 100.0,
            };
            let result = layout(document, &stylesheet, size);
            let port = &result.root.children[0];
            (
                port.children[0].rect.width,
                scrollbar_metrics(port).vertical_track.is_some(),
            )
        };
        let tall = port(8);
        let first = shown(&tall);
        assert_eq!(first, (50.0 - SCROLLBAR_THICKNESS, true));
        assert_eq!(shown(&tall), first);
        // the same nodes holding content that fits give the scrollbar up again
        let mut short = tall;
        let rows: Vec<_> = short
            .find_element_by_id("port")
            .map(|port| short.children(port).iter().skip(1).copied().collect())
            .unwrap_or_default();
        for row in rows {
            short.remove(row);
        }
        assert_eq!(shown(&short), (50.0, false));
    }

    #[test]
    fn a_vertical_scrollbar_takes_its_width_from_the_content_box() {
        let widths = |display: &str| {
            let markup = format!(
                "<style>#port {{ display: {display}; flex-direction: column; width: 50px; height: 20px; padding: 0 4px; border: 1px solid #000; overflow: auto; margin: 0; }} #port > div {{ height: 80px; flex-shrink: 0; margin: 0; }}</style><div id='port'><div></div></div>"
            );
            let document = Document::parse_markup(&markup).expect("document should parse");
            let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
            let result = layout(
                &document,
                &stylesheet,
                Size {
                    width: 200.0,
                    height: 100.0,
                },
            );
            let port = &result.root.children[0];
            let metrics = scrollbar_metrics(port);
            (
                port.rect.width,
                port.children[0].rect.width,
                metrics.vertical_track.is_some(),
                metrics.horizontal_track.is_some(),
            )
        };
        for display in ["block", "flex", "grid"] {
            assert_eq!(
                widths(display),
                (60.0, 50.0 - SCROLLBAR_THICKNESS, true, false),
                "{display}"
            );
        }
    }

    #[test]
    fn a_line_overflows_only_past_a_layout_unit_beyond_its_width() {
        let line = InlineLine {
            y: 0.0,
            used: 0.0,
            height: 0.0,
            left: 0.0,
            right: 0.0,
            band: 1.0,
            strut: LineStrut::Resolved(0.0, 0.0),
            floats: None,
            decorations: Vec::new(),
            open_inlines: Vec::new(),
            trailing_space: false,
            trailing_space_level: 0,
            rtl: false,
            bidi: None,
            ellipsis: false,
            fragments: Vec::new(),
            placed: Vec::new(),
        };
        // three pieces of a line that measured 68.49325 whole
        assert!(!line.overflows(22.831085 + 7.610362 + 38.05181, 68.49325));
        assert!(line.overflows(68.6, 68.49325));
    }

    #[test]
    fn an_out_of_flow_box_with_an_auto_width_shrinks_to_fit_its_insets() {
        let document = Document::parse_markup(
            "<style>* { margin: 0; } p { position: absolute; left: 10px; } section { position: absolute; left: 0; right: 0; } aside { position: fixed; left: 150px; }</style><p>hi</p><section>x</section><aside>a b c d e f g h i j k l m n</aside>",
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let result = layout(
            &document,
            &stylesheet,
            Size {
                width: 200.0,
                height: 100.0,
            },
        );
        let width = |tag: &str| find_box(&result.root, tag).expect(tag).rect.width;
        assert!(width("p") > 0.0 && width("p") < 40.0, "{}", width("p"));
        assert_eq!(width("section"), 200.0);
        assert!(width("aside") <= 50.0, "{}", width("aside"));
        let aside = find_box(&result.root, "aside").expect("aside");
        let runs = collect_text_runs(aside);
        assert!(
            runs.iter().any(|run| run.y > runs[0].y),
            "the fixed box wraps in the room it has"
        );
    }

    #[test]
    fn baseline_alignment_lines_up_first_baselines_in_grid_and_flex_rows() {
        for display in ["grid; grid-template-columns: auto auto", "flex"] {
            let markup = format!(
                "<style>#row {{ display: {display}; align-items: baseline; margin: 0; }} p {{ margin: 0; }} #big {{ font-size: 40px; }} #small {{ font-size: 10px; margin-top: 3px; }}</style><div id='row'><p id='big'>Big</p><p id='small'>small</p></div>"
            );
            let document = Document::parse_markup(&markup).expect("document should parse");
            let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
            let result = layout(
                &document,
                &stylesheet,
                Size {
                    width: 300.0,
                    height: 200.0,
                },
            );
            let row = &result.root.children[0];
            let baselines: Vec<f32> = row
                .children
                .iter()
                .map(|child| first_baseline(child).expect("items should hold text"))
                .collect();
            assert!(
                (baselines[0] - baselines[1]).abs() < 0.01,
                "{display}: {baselines:?}"
            );
            assert!(
                row.children[1].rect.y > row.children[0].rect.y + 3.0,
                "{display}"
            );
        }
    }

    #[test]
    fn auto_overflow_keeps_fixed_descendants_at_the_viewport() {
        let document = Document::parse_markup(
            "<style>#viewport { width: 40px; height: 20px; overflow: auto; margin: 0; } #content { width: 40px; height: 80px; margin: 0; } #fixed { position: fixed; left: 70px; top: 12px; width: 8px; height: 8px; margin: 0; }</style><div id='viewport'><div id='content'></div><div id='fixed'></div></div>",
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let mut state = StyleState::default();
        state
            .scroll_offsets
            .make_mut()
            .insert(document.node_at(&[1]), (0.0, 30.0));
        let result = layout_with_state(
            &document,
            &stylesheet,
            Size {
                width: 120.0,
                height: 100.0,
            },
            &state,
        );
        let viewport = &result.root.children[0];
        assert_eq!(viewport.children[0].rect.y, -30.0);
        assert_eq!(viewport.children[1].rect.x, 70.0);
        assert_eq!(viewport.children[1].rect.y, 12.0);
    }

    #[test]
    fn sticky_children_hold_to_the_scrollport_during_element_scroll() {
        let document = Document::parse_markup(
            "<style>#viewport { width: 80px; height: 40px; overflow: auto; margin: 0; } #sticky { position: sticky; top: 0; width: 80px; height: 10px; margin: 0; background: #00ff00; } #spacer { width: 80px; height: 80px; margin: 0; background: #ff0000; }</style><div id='viewport'><div id='sticky'></div><div id='spacer'></div></div>",
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let mut state = StyleState::default();
        state
            .scroll_offsets
            .make_mut()
            .insert(document.node_at(&[1]), (0.0, 20.0));
        let result = layout_with_state(
            &document,
            &stylesheet,
            Size {
                width: 120.0,
                height: 80.0,
            },
            &state,
        );
        let viewport = &result.root.children[0];
        let sticky = &viewport.children[0];
        assert_eq!(sticky.position, Position::Sticky);
        assert_eq!(sticky.rect.y, -20.0);
        assert_eq!(sticky.visual_offset, (0.0, 20.0));
        assert_eq!(result.hit_test(10.0, 4.0), Some(sticky.node));
        let canvas = result.paint();
        let pixel = &canvas.rgba_pixels()[(4 * canvas.width() as usize + 10) * 4..];
        assert_eq!(&pixel[..4], &[0, 255, 0, 255]);
    }

    #[test]
    fn layout_resolves_inherited_custom_properties_before_paint() {
        let document = Document::parse_markup(
            "<style>:root { --accent: #00ff00; --card-width: calc(50% - 10px); margin: 0; } #card { width: var(--card-width); height: calc(10px + 10px); margin: 0; background: var(--accent); }</style><html><div id='card'></div></html>",
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let result = layout(
            &document,
            &stylesheet,
            Size {
                width: 100.0,
                height: 60.0,
            },
        );
        let card = &result.root.children[0].children[0];
        assert_eq!(card.rect.width, 40.0);
        assert_eq!(card.rect.height, 20.0);
        let canvas = result.paint();
        let pixel = &canvas.rgba_pixels()[(4 * canvas.width() as usize + 4) * 4..];
        assert_eq!(&pixel[..4], &[0, 255, 0, 255]);
    }

    #[test]
    fn a_vertical_document_scrollbar_narrows_the_initial_containing_block() {
        let viewport = Size {
            width: 100.0,
            height: 80.0,
        };
        let widths = |markup: &str| {
            let document = Document::parse_markup(markup).expect("document should parse");
            let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
            let result = layout(&document, &stylesheet, viewport);
            let widths: Vec<f32> = result
                .root
                .children
                .iter()
                .map(|child| child.rect.width)
                .collect();
            (
                widths,
                scrollbar_metrics(&result.root).horizontal_track.is_some(),
            )
        };
        let style = "<style>div { margin: 0; } #wide { width: 100vw; height: 1px; }</style>";
        assert_eq!(
            widths(&format!(
                "{style}<div style='height: 300px'></div><div id='wide'></div>"
            )),
            (vec![100.0 - SCROLLBAR_THICKNESS, 100.0], true)
        );
        assert_eq!(
            widths(&format!(
                "{style}<div style='height: 300px'></div><div></div>"
            )),
            (vec![100.0 - SCROLLBAR_THICKNESS; 2], false)
        );
        assert_eq!(
            widths(&format!("{style}<div style='height: 10px'></div>")),
            (vec![100.0], false)
        );
    }

    #[test]
    fn rescrolling_matches_laying_out_again() {
        let markup = concat!(
            "<style>body { margin: 0 } #list { height: 40px; overflow: auto; margin: 5px }",
            "#list div { height: 17px } #bar { position: fixed; top: 3px; width: 9px; height: 9px }",
            "#held { position: relative } #tag { position: absolute; right: 2px }",
            "#tall { height: 300px }</style><div id='bar'></div><div id='list'><div>a</div>",
            "<div id='held'>b <i id='tag'>c</i></div><div>d</div><div>e</div></div>",
            "<p>words that wrap over the width</p><div id='tall'></div>",
        );
        let document = Document::parse_markup(markup).expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let list = document
            .find_element_by_id("list")
            .expect("the list exists");
        let offsets = |list_offset: f32, root: f32| {
            let mut state = StyleState::default();
            state
                .scroll_offsets
                .make_mut()
                .insert(list, (0.0, list_offset));
            state
                .scroll_offsets
                .make_mut()
                .insert(document.root(), (0.0, root));
            state
        };
        let size = Size {
            width: 120.0,
            height: 100.0,
        };
        for ((list_from, root_from), (list_to, root_to)) in [
            ((0.0, 0.0), (9.5, 0.0)),
            ((9.5, 0.0), (0.0, 40.0)),
            ((0.0, 40.0), (500.0, 500.0)),
        ] {
            let old =
                layout_with_state(&document, &stylesheet, size, &offsets(list_from, root_from));
            let state = offsets(list_to, root_to);
            let new = layout_with_state(&document, &stylesheet, size, &state);
            assert_eq!(
                rescroll(&old, &state.scroll_offsets).as_ref(),
                Some(&new),
                "{list_from},{root_from} to {list_to},{root_to}"
            );
        }
        let sticky = Document::parse_markup(
            "<style>p { position: sticky; top: 0 } div { height: 300px }</style><p>s</p><div></div>",
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(&sticky.style_text()).expect("css should parse");
        let old = layout_with_state(&sticky, &stylesheet, size, &StyleState::default());
        let moved = std::collections::BTreeMap::from([(sticky.root(), (0.0, 20.0))]);
        assert!(rescroll(&old, &moved).is_none());
    }

    #[test]
    fn sticky_children_hold_to_the_viewport_during_document_scroll() {
        let document = Document::parse_markup(
            "<style>#sticky { position: sticky; top: 0; width: 120px; height: 10px; margin: 0; background: #00ff00; } #spacer { width: 120px; height: 160px; margin: 0; background: #ff0000; }</style><div id='sticky'></div><div id='spacer'></div>",
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let mut state = StyleState::default();
        state
            .scroll_offsets
            .make_mut()
            .insert(document.root(), (0.0, 20.0));
        let result = layout_with_state(
            &document,
            &stylesheet,
            Size {
                width: 120.0,
                height: 80.0,
            },
            &state,
        );
        let sticky = &result.root.children[0];
        assert_eq!(sticky.position, Position::Sticky);
        assert_eq!(sticky.rect.y, -20.0);
        assert_eq!(sticky.visual_offset, (0.0, 20.0));
        assert_eq!(result.hit_test(10.0, 4.0), Some(sticky.node));
        let canvas = result.paint();
        let pixel = &canvas.rgba_pixels()[(4 * canvas.width() as usize + 10) * 4..];
        assert_eq!(&pixel[..4], &[0, 255, 0, 255]);
    }

    #[test]
    fn document_scroll_moves_flow_content_and_keeps_fixed_chrome_in_place() {
        let document = Document::parse_markup(
            "<style>#content { width: 60px; height: 160px; margin: 0; background: #ff0000; } #fixed { position: fixed; left: 70px; top: 12px; width: 8px; height: 8px; margin: 0; background: #0000ff; }</style><div id='content'></div><div id='fixed'></div>",
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let mut state = StyleState::default();
        state
            .scroll_offsets
            .make_mut()
            .insert(document.root(), (0.0, 30.0));
        let result = layout_with_state(
            &document,
            &stylesheet,
            Size {
                width: 120.0,
                height: 100.0,
            },
            &state,
        );
        assert_eq!(result.root.scroll_content.height, 160.0);
        assert_eq!(result.root.scroll_offset, (0.0, 30.0));
        assert_eq!(result.root.children[0].rect.y, -30.0);
        assert_eq!(result.root.children[1].rect.x, 70.0);
        assert_eq!(result.root.children[1].rect.y, 12.0);
        let metrics = scrollbar_metrics(&result.root);
        assert_eq!(metrics.scrollport.height, 100.0);
        assert!(metrics.horizontal_track.is_none());
        assert_eq!(metrics.vertical_track.unwrap().width, SCROLLBAR_THICKNESS);
        let target = result
            .scroll_target_at(10.0, 10.0)
            .expect("viewport should expose the document scroll target");
        assert_eq!(target.node, document.root());
        assert_eq!(target.max_y, 60.0);
    }

    #[test]
    fn relative_offsets_move_visual_boxes_without_changing_flow() {
        let document = Document::parse_markup(
            "<style>#first { position: relative; left: 10px; top: 5px; width: 20px; height: 20px; margin: 0; background: #ff0000; } #second { width: 20px; height: 20px; margin: 0; background: #0000ff; }</style><div id='first'></div><div id='second'></div>",
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let result = layout(
            &document,
            &stylesheet,
            Size {
                width: 120.0,
                height: 100.0,
            },
        );
        let first = &result.root.children[0];
        let second = &result.root.children[1];
        assert_eq!(first.rect.x, 0.0);
        assert_eq!(first.rect.y, 0.0);
        assert_eq!(first.visual_offset, (10.0, 5.0));
        assert_eq!(second.rect.y, 20.0);
        assert_eq!(result.hit_test(10.0, 5.0), Some(first.node));
        assert_eq!(result.hit_test(0.0, 0.0), None);
    }

    #[test]
    fn z_index_orders_overlapping_paint_and_hit_testing() {
        let document = Document::parse_markup(
            "<style>#low { position: absolute; left: 0; top: 0; width: 30px; height: 30px; margin: 0; z-index: 1; background: #ff0000; } #high { position: absolute; left: 0; top: 0; width: 30px; height: 30px; margin: 0; z-index: 2; background: #0000ff; }</style><div id='low'></div><div id='high'></div>",
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let result = layout(
            &document,
            &stylesheet,
            Size {
                width: 40.0,
                height: 40.0,
            },
        );
        let low = &result.root.children[0];
        let high = &result.root.children[1];
        assert_eq!(low.z_index, 1);
        assert_eq!(high.z_index, 2);
        assert_eq!(result.hit_test(10.0, 10.0), Some(high.node));
        let canvas = result.paint();
        let pixel = &canvas.rgba_pixels()[(10 * canvas.width() as usize + 10) * 4..];
        assert_eq!(&pixel[..4], &[0, 0, 255, 255]);
    }

    #[test]
    fn nested_stacking_contexts_paint_and_hit_test_as_atomic_layers() {
        let document = Document::parse_markup(
            "<style>#low { position: relative; z-index: 1; width: 30px; height: 30px; margin: 0; background: #ff0000; } #low-child { position: absolute; left: 0; top: 0; width: 30px; height: 30px; margin: 0; z-index: 100; background: #0000ff; } #high { position: relative; z-index: 2; top: -30px; width: 30px; height: 30px; margin: 0; background: #00ff00; }</style><div id='low'><div id='low-child'></div></div><div id='high'></div>",
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let result = layout(
            &document,
            &stylesheet,
            Size {
                width: 40.0,
                height: 40.0,
            },
        );
        let high = &result.root.children[1];
        assert_eq!(result.hit_test(10.0, 10.0), Some(high.node));
        let canvas = result.paint();
        let pixel = &canvas.rgba_pixels()[(10 * canvas.width() as usize + 10) * 4..];
        assert_eq!(&pixel[..4], &[0, 255, 0, 255]);
    }

    #[test]
    fn negative_stacking_layers_stay_behind_in_flow_content() {
        let document = Document::parse_markup(
            "<style>#negative { position: absolute; z-index: -1; left: 0; top: 0; width: 30px; height: 30px; margin: 0; background: #0000ff; } #flow { width: 30px; height: 30px; margin: 0; background: #ff0000; }</style><div id='negative'></div><div id='flow'></div>",
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let result = layout(
            &document,
            &stylesheet,
            Size {
                width: 40.0,
                height: 40.0,
            },
        );
        let flow = &result.root.children[0];
        assert_eq!(result.hit_test(10.0, 10.0), Some(flow.node));
        let canvas = result.paint();
        let pixel = &canvas.rgba_pixels()[(10 * canvas.width() as usize + 10) * 4..];
        assert_eq!(&pixel[..4], &[255, 0, 0, 255]);
    }

    #[test]
    fn modal_dialogs_center_over_a_backdrop_and_fit_their_content() {
        let document = Document::parse_markup(
            r#"<html><body><p>page</p><dialog id="box" open><div style="width: 200px; height: 50px"></div></dialog></body></html>"#,
        )
        .expect("document should parse");
        let dialog = document.find_element_by_id("box").expect("dialog");
        let stylesheet = Stylesheet::parse("").expect("stylesheet should parse");
        let state = StyleState {
            top_layer: crate::css::Shared::new(vec![dialog]),
            ..StyleState::default()
        };
        let viewport = Size {
            width: 800.0,
            height: 600.0,
        };
        let layout = layout_with_state(&document, &stylesheet, viewport, &state);
        // 200 by 50 of content, 1em of padding and a medium border on each side
        let card = find_box(&layout.root, "dialog").expect("dialog box");
        assert_eq!(
            (card.rect.x, card.rect.y, card.rect.width, card.rect.height),
            (281.0, 256.0, 238.0, 88.0)
        );
        let backdrop = find_box(&layout.root, "::backdrop").expect("backdrop box");
        assert_eq!(
            (
                backdrop.rect.x,
                backdrop.rect.y,
                backdrop.rect.width,
                backdrop.rect.height
            ),
            (0.0, 0.0, 800.0, 600.0)
        );
    }

    #[test]
    fn centered_ellipsis_overflow_aligns_to_start() {
        let document = Document::parse_markup(
            r#"<style>
                .box {
                    width: 60px;
                    text-align: center;
                    white-space: nowrap;
                    overflow: hidden;
                    text-overflow: ellipsis;
                    font-size: 12px;
                }
            </style>
            <div id="long" class="box">capture_20261122_211619.png</div>
            <div id="short" class="box">hi</div>"#,
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let result = layout(
            &document,
            &stylesheet,
            Size {
                width: 200.0,
                height: 100.0,
            },
        );
        let long_id = document.find_element_by_id("long").expect("long");
        let short_id = document.find_element_by_id("short").expect("short");
        let long_box = result
            .root
            .children
            .iter()
            .find(|layout| layout.node == long_id)
            .expect("long box");
        let short_box = result
            .root
            .children
            .iter()
            .find(|layout| layout.node == short_id)
            .expect("short box");
        assert!(
            (long_box.text[0].x - long_box.rect.x).abs() < 0.01,
            "overflowing ellipsis line should start-align: text_x={} rect_x={}",
            long_box.text[0].x,
            long_box.rect.x
        );
        assert!(
            short_box.text[0].x > short_box.rect.x + 5.0,
            "non-overflowing line should remain centered: text_x={} rect_x={}",
            short_box.text[0].x,
            short_box.rect.x
        );
    }

    #[test]
    fn opacity_motion_patches_without_relayout_and_matches_fresh_layout() {
        let document = Document::parse_markup(
            r#"<style>
                @keyframes pulse {
                    0% { opacity: 1; }
                    50% { opacity: 0.4; }
                    100% { opacity: 1; }
                }
                #badge {
                    width: 40px;
                    height: 20px;
                    background: #cc4422;
                    animation: pulse 1000ms linear infinite;
                }
            </style>
            <div id="badge">off</div>
            <div id="other">steady</div>"#,
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let badge = document.find_element_by_id("badge").expect("badge");
        let viewport = Size {
            width: 200.0,
            height: 100.0,
        };
        let mut start_state = StyleState {
            clock: 0,
            ..StyleState::default()
        };
        start_state.animation_starts = crate::css::Shared::new([(badge, 0)].into_iter().collect());
        crate::css::record_motion();
        let initial = layout_with_state(&document, &stylesheet, viewport, &start_state);
        let nodes = crate::css::take_motion().expect("opacity animation should be repaint-only");
        assert!(nodes.contains(&badge));
        let mid_state = StyleState {
            clock: 500,
            ..start_state.clone()
        };
        let patched = repaint_motion(
            &document,
            &stylesheet,
            viewport,
            [&start_state, &mid_state],
            (&nodes, &initial),
        )
        .expect("opacity motion should patch without full relayout");
        let fresh = layout_afresh(&document, &stylesheet, viewport, &mid_state);
        assert_eq!(patched, fresh);
    }

    #[test]
    fn lone_stretched_auto_grid_and_atomic_column_shift_match_fresh_layout() {
        let markup = concat!(
            "<style>",
            "body { margin: 0; }",
            ".shell { display: grid; grid-template-rows: 30px auto 20px; width: 320px; height: 220px; }",
            "table { width: 100%; border-collapse: collapse; }",
            "td { padding: 4px; white-space: nowrap; }",
            ".act { display: inline-flex; position: relative; padding: 2px 6px; }",
            ".tip { position: absolute; left: 2px; top: 2px; width: 4px; height: 4px; }",
            "</style>",
            "<div class='shell'><div>hdr</div><div><table>",
            "<tr><td>row1</td><td id='rate'>204.1 KiB/s</td><td><span class='act'>go</span></td></tr>",
            "<tr><td>row2</td><td>4.2 KiB/s</td><td><span class='act'>go<i class='tip'></i></span></td></tr>",
            "</table></div><div>ftr</div></div>",
        );
        let mut document = Document::parse_markup(markup).expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let viewport = Size {
            width: 320.0,
            height: 220.0,
        };
        let state = StyleState::default();
        let first = layout_with_state(&document, &stylesheet, viewport, &state);
        let first_fresh = layout_afresh(&document, &stylesheet, viewport, &state);
        assert_eq!(first, first_fresh);

        let rate = document.find_element_by_id("rate").expect("rate cell");
        let text_node = document.children(rate)[0];
        assert!(document.replace_data(text_node, 0, "204.1 KiB/s".len(), "891 B/s"));
        let second = layout_with_state(&document, &stylesheet, viewport, &state);
        let second_fresh = layout_afresh(&document, &stylesheet, viewport, &state);
        assert_eq!(second, second_fresh);

        // non-scroll containers ignore scroll_content differences in paint_diff
        let mut tweaked = second.root.clone();
        tweaked.scroll_content.height += 12.0;
        assert_eq!(
            second.root.paint_diff(&tweaked),
            PaintDiff::ScrollContentOnly
        );
        let mut visible_a = second.root.children[0].as_ref().clone();
        let mut visible_b = visible_a.clone();
        visible_a.overflow = Overflow::Visible;
        visible_b.overflow = Overflow::Visible;
        visible_b.scroll_content.height += 12.0;
        assert_eq!(visible_a.paint_diff(&visible_b), PaintDiff::Same);
    }

    fn find_box_by_node(layout: &LayoutBox, node: NodeId) -> Option<&LayoutBox> {
        if layout.node == node {
            return Some(layout);
        }
        for child in &layout.children {
            if let Some(found) = find_box_by_node(child, node) {
                return Some(found);
            }
        }
        None
    }

    #[test]
    fn content_visibility_hidden_skips_contents_and_uses_contain_intrinsic_size() {
        let document = Document::parse_markup(
            r#"<style>
                body { margin: 0; }
                #sized {
                    content-visibility: hidden;
                    contain-intrinsic-size: 120px 80px;
                    width: fit-content;
                    padding: 4px;
                    border: 2px solid #000000;
                    background: #112233;
                }
                #empty {
                    content-visibility: hidden;
                    contain-intrinsic-size: none;
                    padding: 5px;
                    background: #445566;
                }
                .secret { width: 240px; height: 300px; background: #ff0000; }
            </style>
            <div id="sized"><div class="secret">hidden text</div></div>
            <div id="empty"><div class="secret">collapsed</div></div>"#,
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let viewport = Size {
            width: 300.0,
            height: 200.0,
        };
        let state = StyleState::default();
        let result = layout_with_state(&document, &stylesheet, viewport, &state);
        assert_eq!(
            result,
            layout_afresh(&document, &stylesheet, viewport, &state)
        );

        let sized_id = document.find_element_by_id("sized").expect("sized");
        let empty_id = document.find_element_by_id("empty").expect("empty");
        let sized = find_box_by_node(&result.root, sized_id).expect("sized box");
        assert!(sized.children.is_empty());
        assert!(sized.text.is_empty());
        assert!(sized.creates_stacking_context);
        assert_eq!(sized.overflow, Overflow::Clip);
        assert_eq!(sized.rect.width, 132.0);
        assert_eq!(sized.rect.height, 92.0);

        let empty = find_box_by_node(&result.root, empty_id).expect("empty box");
        assert!(empty.children.is_empty());
        assert_eq!(empty.rect.height, 10.0);

        // own background paints while skipped child's red background does not
        let canvas = result.paint();
        let x = 20usize;
        let y = 20usize;
        let idx = (y * canvas.width() as usize + x) * 4;
        assert_eq!(
            &canvas.rgba_pixels()[idx..idx + 4],
            &[0x11, 0x22, 0x33, 255]
        );
    }

    #[test]
    fn content_visibility_auto_skips_offscreen_preserves_scroll_height_and_remembers_size() {
        forget_kept_answers();
        let document = Document::parse_markup(
            r#"<style>
                body { margin: 0; }
                section {
                    content-visibility: auto;
                    contain-intrinsic-size: auto 100px;
                }
                .inner { height: 160px; }
            </style>
            <section id="s0"><div id="in0" class="inner">row 0</div></section>
            <section id="s1"><div id="in1" class="inner">row 1</div></section>
            <section id="s2"><div id="in2" class="inner">row 2</div></section>
            <section id="s3"><div id="in3" class="inner">row 3</div></section>
            <section id="s4"><div id="in4" class="inner">row 4</div></section>
            <section id="s5"><div id="in5" class="inner">row 5</div></section>"#,
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let viewport = Size {
            width: 300.0,
            height: 220.0,
        };
        let section_ids: Vec<NodeId> = (0..6)
            .map(|i| {
                document
                    .find_element_by_id(&format!("s{i}"))
                    .expect("section")
            })
            .collect();
        let in5 = document.find_element_by_id("in5").expect("in5");

        let at_top = layout_with_state(&document, &stylesheet, viewport, &StyleState::default());
        assert!(at_top.root.has_auto_visibility);
        let top_boxes: Vec<&LayoutBox> = section_ids
            .iter()
            .map(|&id| find_box_by_node(&at_top.root, id).expect("section box"))
            .collect();
        assert!(!top_boxes[0].children.is_empty());
        assert_eq!(top_boxes[0].rect.height, 160.0);
        assert!(!top_boxes[1].children.is_empty());
        assert_eq!(top_boxes[1].rect.height, 160.0);
        for skipped in &top_boxes[2..] {
            assert!(skipped.children.is_empty());
            assert_eq!(skipped.rect.height, 100.0);
        }
        assert_eq!(at_top.root.scroll_content.height, 720.0);

        let scrolled_map = std::collections::BTreeMap::from([(document.root(), (0.0, 500.0))]);
        assert!(rescroll(&at_top, &scrolled_map).is_none());

        let mut scrolled_state = StyleState::default();
        scrolled_state
            .scroll_offsets
            .make_mut()
            .insert(document.root(), (0.0, 500.0));
        let scrolled = layout_with_state(&document, &stylesheet, viewport, &scrolled_state);
        let s0_scrolled = find_box_by_node(&scrolled.root, section_ids[0]).expect("s0");
        assert!(s0_scrolled.children.is_empty());
        assert_eq!(s0_scrolled.rect.height, 160.0);
        // at scroll_y=500 (viewport [500, 720]), s3 and s4 materialize and push s5 to y=740
        let s3_scrolled = find_box_by_node(&scrolled.root, section_ids[3]).expect("s3");
        let s4_scrolled = find_box_by_node(&scrolled.root, section_ids[4]).expect("s4");
        assert!(!s3_scrolled.children.is_empty());
        assert_eq!(s3_scrolled.rect.height, 160.0);
        assert!(!s4_scrolled.children.is_empty());
        assert_eq!(s4_scrolled.rect.height, 160.0);

        // overscrolling past the end still materializes the bottom after scroll clamping
        let mut overscroll_state = StyleState::default();
        overscroll_state
            .scroll_offsets
            .make_mut()
            .insert(document.root(), (0.0, 9999.0));
        let overscrolled = layout_with_state(&document, &stylesheet, viewport, &overscroll_state);
        let s5_over = find_box_by_node(&overscrolled.root, section_ids[5]).expect("s5");
        assert!(!s5_over.children.is_empty());
        assert_eq!(s5_over.rect.height, 160.0);

        // focusing a descendant inside an off-screen auto subtree makes it relevant
        let focused_state = StyleState {
            focused: Some(in5),
            ..StyleState::default()
        };
        let focused = layout_with_state(&document, &stylesheet, viewport, &focused_state);
        let s5_focused = find_box_by_node(&focused.root, section_ids[5]).expect("s5");
        assert!(!s5_focused.children.is_empty());
        assert_eq!(s5_focused.rect.height, 160.0);
    }

    #[test]
    fn content_visibility_auto_respects_nested_scroll_container() {
        forget_kept_answers();
        let document = Document::parse_markup(
            r#"<style>
                body { margin: 0; }
                #scroller { height: 120px; width: 240px; overflow: auto; }
                .card {
                    content-visibility: auto;
                    contain-intrinsic-size: auto 80px;
                }
                .body { height: 100px; }
            </style>
            <div id="scroller">
                <div id="c0" class="card"><div class="body">0</div></div>
                <div id="c1" class="card"><div class="body">1</div></div>
                <div id="c2" class="card"><div class="body">2</div></div>
                <div id="c3" class="card"><div class="body">3</div></div>
                <div id="c4" class="card"><div class="body">4</div></div>
            </div>"#,
        )
        .expect("document should parse");
        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let viewport = Size {
            width: 300.0,
            height: 300.0,
        };
        let scroller_id = document.find_element_by_id("scroller").expect("scroller");
        let cards: Vec<NodeId> = (0..5)
            .map(|i| document.find_element_by_id(&format!("c{i}")).expect("card"))
            .collect();

        let top = layout_with_state(&document, &stylesheet, viewport, &StyleState::default());
        let scroller_top = find_box_by_node(&top.root, scroller_id).expect("scroller box");
        assert!(scroller_top.has_auto_visibility);
        assert_eq!(scroller_top.scroll_content.height, 440.0);
        assert!(
            !find_box_by_node(scroller_top, cards[0])
                .unwrap()
                .children
                .is_empty()
        );
        assert!(
            !find_box_by_node(scroller_top, cards[1])
                .unwrap()
                .children
                .is_empty()
        );
        assert!(
            find_box_by_node(scroller_top, cards[3])
                .unwrap()
                .children
                .is_empty()
        );
        assert!(
            find_box_by_node(scroller_top, cards[4])
                .unwrap()
                .children
                .is_empty()
        );

        let moved = std::collections::BTreeMap::from([(scroller_id, (0.0, 260.0))]);
        assert!(rescroll(&top, &moved).is_none());

        let mut scrolled_state = StyleState::default();
        scrolled_state
            .scroll_offsets
            .make_mut()
            .insert(scroller_id, (0.0, 260.0));
        let scrolled = layout_with_state(&document, &stylesheet, viewport, &scrolled_state);
        let c0 = find_box_by_node(&scrolled.root, cards[0]).expect("c0");
        assert!(c0.children.is_empty());
        assert_eq!(c0.rect.height, 100.0);
        // at scroll_y=260 (scrollport [260, 380]), c2 and c3 materialize
        let c2 = find_box_by_node(&scrolled.root, cards[2]).expect("c2");
        let c3 = find_box_by_node(&scrolled.root, cards[3]).expect("c3");
        assert!(!c2.children.is_empty());
        assert_eq!(c2.rect.height, 100.0);
        assert!(!c3.children.is_empty());
        assert_eq!(c3.rect.height, 100.0);

        // nested container overscroll clamps and still materializes the bottom card
        let mut over_state = StyleState::default();
        over_state
            .scroll_offsets
            .make_mut()
            .insert(scroller_id, (0.0, 9999.0));
        let over = layout_with_state(&document, &stylesheet, viewport, &over_state);
        let c4_over = find_box_by_node(&over.root, cards[4]).expect("c4");
        assert!(!c4_over.children.is_empty());
        assert_eq!(c4_over.rect.height, 100.0);
    }

    #[test]
    fn shadow_dom_slotted_and_part_styles_render_through_layout_and_paint() {
        let mut document = Document::parse_markup(
            r#"<style>
                body { margin: 0; }
                x-shell { display: block; }
                x-shell::part(outer-chip) { background-color: #2244cc; }
                x-shell::part(outer-chip)::before { content: "P"; }
            </style>
            <x-shell id="shell"><div id="light" style="width: 40px; height: 20px;"></div></x-shell>"#,
        )
        .expect("document should parse");
        let shell = document.find_element_by_id("shell").expect("shell");
        let light = document.find_element_by_id("light").expect("light");

        let outer_shadow = document.attach_shadow(shell, true).expect("outer shadow");
        let outer_style = document.create_element("style");
        let outer_css = document.create_text(
            r#"
            x-leaf { display: block; }
            ::slotted(div) { background-color: #00aa44; }
            ::slotted(div)::before { content: "ok"; }
            "#,
        );
        document.append_child(outer_style, outer_css).unwrap();
        document.append_child(outer_shadow, outer_style).unwrap();
        let slot = document.create_element("slot");
        document.append_child(outer_shadow, slot).unwrap();

        let leaf = document.create_element("x-leaf");
        document.set_attribute(leaf, "exportparts", "chip: outer-chip".to_string());
        document.append_child(outer_shadow, leaf).unwrap();

        let inner_shadow = document.attach_shadow(leaf, true).expect("inner shadow");
        let chip = document.create_element("div");
        document.set_attribute(chip, "part", "chip".to_string());
        document.set_attribute(
            chip,
            "style",
            "width: 40px; height: 20px; background-color: #ff0000;".to_string(),
        );
        document.append_child(inner_shadow, chip).unwrap();

        let stylesheet = Stylesheet::parse(&document.style_text()).expect("css should parse");
        let result = layout(
            &document,
            &stylesheet,
            Size {
                width: 80.0,
                height: 80.0,
            },
        );
        let light_box = find_box_by_node(&result.root, light).expect("slotted box");
        assert_eq!(light_box.background, Color::opaque(0x00, 0xaa, 0x44));
        assert!(
            light_box.text.iter().any(|run| run.text.contains("ok"))
                || light_box
                    .children
                    .iter()
                    .any(|child| child.text.iter().any(|run| run.text.contains("ok")))
        );

        let chip_box = find_box_by_node(&result.root, chip).expect("exported part box");
        assert_eq!(chip_box.background, Color::opaque(0x22, 0x44, 0xcc));
        assert!(
            chip_box.text.iter().any(|run| run.text.contains('P'))
                || chip_box
                    .children
                    .iter()
                    .any(|child| child.text.iter().any(|run| run.text.contains('P')))
        );

        let canvas = result.paint();
        let px = |x: f32, y: f32| -> [u8; 4] {
            let idx = (y as usize * canvas.width() as usize + x as usize) * 4;
            canvas.rgba_pixels()[idx..idx + 4].try_into().unwrap()
        };
        assert_eq!(
            px(light_box.rect.x + 30.0, light_box.rect.y + 10.0),
            [0x00, 0xaa, 0x44, 255]
        );
        assert_eq!(
            px(chip_box.rect.x + 30.0, chip_box.rect.y + 10.0),
            [0x22, 0x44, 0xcc, 255]
        );
    }

    #[test]
    fn subgrid_columns_rows_gaps_margins_nesting_and_clamping() {
        let viewport = Size {
            width: 400.0,
            height: 400.0,
        };
        // row subgrid aligns header/body/footer tracks across sibling cards
        let row_doc = Document::parse_markup(
            r#"<style>
                * { margin: 0; box-sizing: border-box; }
                #grid {
                    display: grid;
                    width: 220px;
                    grid-template-columns: 100px 100px;
                    column-gap: 20px;
                    row-gap: 10px;
                }
                .card {
                    display: grid;
                    grid-template-rows: subgrid;
                    grid-row: span 3;
                    padding: 5px 0;
                }
                #h1 { height: 20px; }
                #b1 { height: 60px; }
                #f1 { height: 15px; }
                #h2 { height: 40px; }
                #b2 { height: 30px; }
                #f2 { height: 25px; }
            </style>
            <div id="grid">
                <div id="c1" class="card"><div id="h1"></div><div id="b1"></div><div id="f1"></div></div>
                <div id="c2" class="card"><div id="h2"></div><div id="b2"></div><div id="f2"></div></div>
            </div>"#,
        )
        .expect("row subgrid doc");
        let row_sheet = Stylesheet::parse(&row_doc.style_text()).expect("row css");
        let row_layout = layout(&row_doc, &row_sheet, viewport);
        let box_of = |doc: &Document, res: &LayoutDocument, id: &str| {
            let node = doc.find_element_by_id(id).expect(id);
            find_box_by_node(&res.root, node).expect(id).rect
        };
        let c1 = box_of(&row_doc, &row_layout, "c1");
        let c2 = box_of(&row_doc, &row_layout, "c2");
        let h1 = box_of(&row_doc, &row_layout, "h1");
        let h2 = box_of(&row_doc, &row_layout, "h2");
        let b1 = box_of(&row_doc, &row_layout, "b1");
        let b2 = box_of(&row_doc, &row_layout, "b2");
        let f1 = box_of(&row_doc, &row_layout, "f1");
        let f2 = box_of(&row_doc, &row_layout, "f2");
        assert_eq!(c1.height, 155.0);
        assert_eq!(c2.height, 155.0);
        assert_eq!(h1.y, 5.0);
        assert_eq!(h2.y, 5.0);
        assert_eq!(b1.y, 55.0);
        assert_eq!(b2.y, 55.0);
        assert_eq!(f1.y, 125.0);
        assert_eq!(f2.y, 125.0);

        // column subgrid: auto track sizing, gap inheritance vs override, line names, nesting, clamping
        let col_doc = Document::parse_markup(
            r#"<style>
                * { margin: 0; box-sizing: border-box; }
                #outer {
                    display: grid;
                    width: 300px;
                    grid-template-columns: [edge] max-content [mid] max-content [end];
                    column-gap: 20px;
                    justify-content: start;
                }
                #s1 {
                    grid-column: 1 / 3;
                    display: grid;
                    grid-template-columns: subgrid [local-a] repeat(auto-fill, [local-b]);
                    padding: 0 10px;
                }
                #a1 { width: 50px; height: 10px; }
                #a2 { grid-column: local-b / span 1; width: 60px; height: 10px; }
                #s2 {
                    grid-column: 1 / 3;
                    display: grid;
                    grid-template-columns: subgrid;
                    column-gap: 0px;
                }
                #b1, #b2 { height: 10px; }
                #outer-sub {
                    grid-column: 1 / 3;
                    display: grid;
                    grid-template-columns: subgrid;
                    padding-left: 8px;
                }
                #inner-sub {
                    grid-column: 1 / 3;
                    display: grid;
                    grid-template-columns: subgrid;
                    padding-left: 4px;
                }
                #n1 { width: 40px; height: 10px; }
                #n2 { grid-column: 10; width: 20px; height: 10px; }
                #solo {
                    display: grid;
                    grid-template-columns: subgrid;
                    width: 100px;
                }
                #solo-item { height: 14px; }
            </style>
            <div id="outer">
                <div id="s1"><div id="a1"></div><div id="a2"></div></div>
                <div id="s2"><div id="b1"></div><div id="b2"></div></div>
                <div id="outer-sub"><div id="inner-sub"><div id="n1"></div><div id="n2"></div></div></div>
            </div>
            <div id="solo"><div id="solo-item"></div></div>"#,
        )
        .expect("col subgrid doc");
        let col_sheet = Stylesheet::parse(&col_doc.style_text()).expect("col css");
        let col_layout = layout(&col_doc, &col_sheet, viewport);
        let a1 = box_of(&col_doc, &col_layout, "a1");
        let a2 = box_of(&col_doc, &col_layout, "a2");
        let b1 = box_of(&col_doc, &col_layout, "b1");
        let b2 = box_of(&col_doc, &col_layout, "b2");
        let n1 = box_of(&col_doc, &col_layout, "n1");
        let n2 = box_of(&col_doc, &col_layout, "n2");
        let solo = box_of(&col_doc, &col_layout, "solo");
        let solo_item = box_of(&col_doc, &col_layout, "solo-item");
        // col 0 = 10 pad + 50 = 60, gap = 20, col 1 starts at 80
        assert!((a1.x - 10.0).abs() < 0.01, "a1={a1:?}");
        assert!((a2.x - 80.0).abs() < 0.01, "a2={a2:?}");
        // s2 overrides column-gap to 0px so b1 and b2 meet at 70px
        assert!((b1.x - 0.0).abs() < 0.01, "b1={b1:?}");
        assert!((b1.x + b1.width - b2.x).abs() < 0.01, "b1={b1:?} b2={b2:?}");
        assert!((b2.x - 70.0).abs() < 0.01, "b2={b2:?}");
        // nested subgrid accumulates 8 + 4 = 12px left padding and clamps grid-column: 10 to col 1
        assert!((n1.x - 12.0).abs() < 0.01, "n1={n1:?}");
        assert!((n2.x - 80.0).abs() < 0.01, "n2={n2:?}");
        // non-grid-item subgrid falls back to none
        assert_eq!(solo.width, 100.0);
        assert_eq!(solo_item.height, 14.0);
    }

    #[test]
    fn transforms_3d_preserve_3d_flip_card_depth_sorting_perspective_and_flattening() {
        let viewport = Size {
            width: 200.0,
            height: 200.0,
        };
        let pixel_at = |res: &LayoutDocument, x: usize, y: usize| -> [u8; 4] {
            let canvas = res.paint();
            let idx = (y * canvas.width() as usize + x) * 4;
            canvas.rgba_pixels()[idx..idx + 4].try_into().unwrap()
        };

        // flip card rotated 180deg hides front and shows back in paint and hit-testing
        let flip_doc = Document::parse_markup(
            r#"<style>
                body { margin: 0; }
                #scene { perspective: 600px; width: 100px; height: 100px; }
                #card {
                    position: relative;
                    width: 100px;
                    height: 100px;
                    transform-style: preserve-3d;
                    transform: rotateY(180deg);
                }
                #front, #back {
                    position: absolute;
                    inset: 0;
                    backface-visibility: hidden;
                }
                #front { background-color: #ff0000; }
                #back { background-color: #0000ff; transform: rotateY(180deg); }
            </style>
            <div id="scene"><div id="card"><div id="front"></div><div id="back"></div></div></div>"#,
        )
        .expect("flip doc");
        let flip_sheet = Stylesheet::parse(&flip_doc.style_text()).expect("flip css");
        let flip_res = layout(&flip_doc, &flip_sheet, viewport);
        let back_id = flip_doc.find_element_by_id("back").expect("back");
        assert_eq!(pixel_at(&flip_res, 50, 50), [0, 0, 255, 255]);
        assert_eq!(flip_res.hit_test(50.0, 50.0), Some(back_id));

        // 3d depth sorting: earlier DOM element at +60px paints over and hit-tests ahead of -60px
        let depth_doc = Document::parse_markup(
            r#"<style>
                body { margin: 0; }
                #stage {
                    position: relative;
                    width: 100px;
                    height: 100px;
                    perspective: 600px;
                    transform-style: preserve-3d;
                }
                #near, #far { position: absolute; inset: 0; }
                #near { background-color: #00aa44; transform: translateZ(60px); }
                #far { background-color: #cc2200; transform: translateZ(-60px); }
            </style>
            <div id="stage"><div id="near"></div><div id="far"></div></div>"#,
        )
        .expect("depth doc");
        let depth_sheet = Stylesheet::parse(&depth_doc.style_text()).expect("depth css");
        let depth_res = layout(&depth_doc, &depth_sheet, viewport);
        let near_id = depth_doc.find_element_by_id("near").expect("near");
        assert_eq!(pixel_at(&depth_res, 50, 50), [0, 0xaa, 0x44, 255]);
        assert_eq!(depth_res.hit_test(50.0, 50.0), Some(near_id));

        // grouping property (overflow: hidden) forces used transform-style back to flat
        let flat_doc = Document::parse_markup(
            r#"<style>
                body { margin: 0; }
                #stage {
                    position: relative;
                    width: 100px;
                    height: 100px;
                    overflow: hidden;
                    transform-style: preserve-3d;
                }
                #near, #far { position: absolute; inset: 0; }
                #near { background-color: #00aa44; transform: translateZ(60px); }
                #far { background-color: #cc2200; transform: translateZ(-60px); }
            </style>
            <div id="stage"><div id="near"></div><div id="far"></div></div>"#,
        )
        .expect("flat doc");
        let flat_sheet = Stylesheet::parse(&flat_doc.style_text()).expect("flat css");
        let flat_res = layout(&flat_doc, &flat_sheet, viewport);
        let stage_id = flat_doc.find_element_by_id("stage").expect("stage");
        let far_id = flat_doc.find_element_by_id("far").expect("far");
        assert!(
            !find_box_by_node(&flat_res.root, stage_id)
                .unwrap()
                .preserve_3d
        );
        assert_eq!(pixel_at(&flat_res, 50, 50), [0xcc, 0x22, 0, 255]);
        assert_eq!(flat_res.hit_test(50.0, 50.0), Some(far_id));

        // parent perspective and perspective-origin pass through an untransformed preserve-3d wrapper
        let persp_doc = Document::parse_markup(
            r#"<style>
                body { margin: 0; }
                #scene {
                    width: 200px;
                    height: 200px;
                    perspective: 200px;
                    perspective-origin: 0px 0px;
                }
                #wrap {
                    position: relative;
                    width: 200px;
                    height: 200px;
                    transform-style: preserve-3d;
                }
                #pop {
                    position: absolute;
                    left: 40px;
                    top: 40px;
                    width: 40px;
                    height: 40px;
                    background-color: #2244cc;
                    transform: translateZ(100px);
                }
            </style>
            <div id="scene"><div id="wrap"><div id="pop"></div></div></div>"#,
        )
        .expect("persp doc");
        let persp_sheet = Stylesheet::parse(&persp_doc.style_text()).expect("persp css");
        let persp_res = layout(&persp_doc, &persp_sheet, viewport);
        let pop_id = persp_doc.find_element_by_id("pop").expect("pop");
        // z=100 at perspective 200 about (0,0) scales [40..80] to [80..160]
        assert_eq!(pixel_at(&persp_res, 120, 120), [0x22, 0x44, 0xcc, 255]);
        assert_eq!(pixel_at(&persp_res, 50, 50), [255, 255, 255, 255]);
        assert_eq!(persp_res.hit_test(120.0, 120.0), Some(pop_id));
    }

    #[test]
    fn svg_gradients_clip_path_mask_filter_and_dashed_strokes_render_pixels() {
        let viewport = Size {
            width: 240.0,
            height: 200.0,
        };
        let render_px = |markup: &str| {
            let doc = Document::parse_markup(markup).expect("svg doc");
            let sheet = Stylesheet::parse(&doc.style_text()).expect("svg css");
            let res = layout(&doc, &sheet, viewport);
            res.paint()
        };
        let px = |canvas: &crate::paint::Canvas, x: usize, y: usize| -> [u8; 4] {
            let idx = (y * canvas.width() as usize + x) * 4;
            canvas.rgba_pixels()[idx..idx + 4].try_into().unwrap()
        };

        // linear gradient + href inheritance + radial gradient + missing fallback + dashed stroke
        let grad_canvas = render_px(
            r##"<style>body { margin: 0; }</style>
            <svg width="200" height="160" viewBox="0 0 200 160">
                <defs>
                    <linearGradient id="baseStops">
                        <stop offset="0%" stop-color="#ff0000"/>
                        <stop offset="100%" stop-color="#0000ff"/>
                    </linearGradient>
                    <linearGradient id="lin" href="#baseStops" x1="0%" y1="0%" x2="100%" y2="0%"/>
                    <radialGradient id="rad" cx="50%" cy="50%" r="50%">
                        <stop offset="0%" stop-color="#ffffff"/>
                        <stop offset="100%" stop-color="#0000ff"/>
                    </radialGradient>
                </defs>
                <rect x="0" y="0" width="100" height="40" fill="url(#lin)"/>
                <rect x="100" y="0" width="80" height="80" fill="url(#rad)"/>
                <rect x="0" y="50" width="40" height="30" fill="url(#missing) #00cc44"/>
                <line x1="0" y1="110" x2="100" y2="110" stroke="#ff0000" stroke-width="6" stroke-dasharray="10 10"/>
            </svg>"##,
        );
        let left = px(&grad_canvas, 2, 20);
        let mid = px(&grad_canvas, 50, 20);
        let right = px(&grad_canvas, 97, 20);
        assert!(left[0] > 230 && left[2] < 25, "left={left:?}");
        assert!(
            (mid[0] as i32 - 128).abs() < 12 && (mid[2] as i32 - 128).abs() < 12,
            "mid={mid:?}"
        );
        assert!(right[2] > 230 && right[0] < 25, "right={right:?}");
        let rad_center = px(&grad_canvas, 140, 40);
        let rad_edge = px(&grad_canvas, 178, 40);
        assert!(rad_center[0] > 230 && rad_center[1] > 230 && rad_center[2] > 230);
        assert!(
            rad_edge[2] > 220 && rad_edge[0] < 40,
            "rad_edge={rad_edge:?}"
        );
        assert_eq!(px(&grad_canvas, 20, 65), [0, 0xcc, 0x44, 255]);
        assert_eq!(px(&grad_canvas, 5, 110), [255, 0, 0, 255]);
        assert_eq!(px(&grad_canvas, 15, 110), [255, 255, 255, 255]);
        assert_eq!(px(&grad_canvas, 25, 110), [255, 0, 0, 255]);

        // clipPath (userSpaceOnUse + objectBoundingBox) and mask (luminance + alpha)
        let clip_mask_canvas = render_px(
            r##"<style>body { margin: 0; }</style>
            <svg width="200" height="160" viewBox="0 0 200 160">
                <defs>
                    <clipPath id="halfClip"><rect x="0" y="0" width="40" height="40"/></clipPath>
                    <clipPath id="bboxClip" clipPathUnits="objectBoundingBox"><rect x="0.5" y="0" width="0.5" height="1"/></clipPath>
                    <mask id="lumMask">
                        <rect x="0" y="60" width="40" height="40" fill="#ffffff"/>
                        <rect x="40" y="60" width="40" height="40" fill="#000000"/>
                    </mask>
                    <mask id="alphaMask" style="mask-type: alpha">
                        <rect x="100" y="60" width="40" height="40" fill="#000000" fill-opacity="1"/>
                    </mask>
                </defs>
                <rect x="0" y="0" width="80" height="40" fill="#ff0000" clip-path="url(#halfClip)"/>
                <rect x="100" y="0" width="80" height="40" fill="#0000ff" clip-path="url(#bboxClip)"/>
                <rect x="0" y="60" width="80" height="40" fill="#008800" mask="url(#lumMask)"/>
                <rect x="100" y="60" width="80" height="40" fill="#880088" mask="url(#alphaMask)"/>
            </svg>"##,
        );
        assert_eq!(px(&clip_mask_canvas, 20, 20), [255, 0, 0, 255]);
        assert_eq!(px(&clip_mask_canvas, 60, 20), [255, 255, 255, 255]);
        assert_eq!(px(&clip_mask_canvas, 120, 20), [255, 255, 255, 255]);
        assert_eq!(px(&clip_mask_canvas, 160, 20), [0, 0, 255, 255]);
        assert_eq!(px(&clip_mask_canvas, 20, 80), [0, 0x88, 0, 255]);
        assert_eq!(px(&clip_mask_canvas, 60, 80), [255, 255, 255, 255]);
        assert_eq!(px(&clip_mask_canvas, 120, 80), [0x88, 0, 0x88, 255]);
        assert_eq!(px(&clip_mask_canvas, 160, 80), [255, 255, 255, 255]);

        // svg <filter>: feGaussianBlur, feOffset, feColorMatrix saturate(0)
        let filter_canvas = render_px(
            r##"<style>body { margin: 0; }</style>
            <svg width="200" height="160" viewBox="0 0 200 160">
                <defs>
                    <filter id="blurF" x="-50%" y="-50%" width="200%" height="200%">
                        <feGaussianBlur stdDeviation="4"/>
                    </filter>
                    <filter id="shiftF" x="-50%" y="-50%" width="300%" height="200%">
                        <feOffset dx="30" dy="0"/>
                    </filter>
                    <filter id="grayF">
                        <feColorMatrix type="saturate" values="0"/>
                    </filter>
                </defs>
                <rect x="20" y="20" width="30" height="30" fill="#ff0000" filter="url(#blurF)"/>
                <rect x="10" y="90" width="20" height="20" fill="#0000ff" filter="url(#shiftF)"/>
                <rect x="120" y="20" width="30" height="30" fill="#ff0000" filter="url(#grayF)"/>
            </svg>"##,
        );
        // blur spreads red tint past the 20..50 rect boundary
        let halo = px(&filter_canvas, 53, 35);
        assert!(halo[0] > halo[1] + 20, "expected blur halo, got {halo:?}");
        // feOffset moves blue rect from x=10..30 to x=40..60
        assert_eq!(px(&filter_canvas, 15, 100), [255, 255, 255, 255]);
        assert_eq!(px(&filter_canvas, 50, 100), [0, 0, 255, 255]);
        // feColorMatrix saturate(0) desaturates red to neutral gray
        let gray = px(&filter_canvas, 135, 35);
        assert!(
            (gray[0] as i32 - gray[1] as i32).abs() <= 2
                && (gray[1] as i32 - gray[2] as i32).abs() <= 2
                && gray[0] > 30
                && gray[0] < 100,
            "gray={gray:?}"
        );
    }
}
