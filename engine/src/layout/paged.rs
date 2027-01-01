// a document cut into the pages it prints on: it is laid out once at the width of a page, and
// each page shows the stretch of it between two breaks

use super::*;
use crate::css::{PageBox, PageDefaults};

// lengths that differ by less are the same place
const NEAR: f32 = 0.05;

#[derive(Clone, Copy, Default)]
struct Span {
    top: f32,
    bottom: f32,
}

impl Span {
    fn height(self) -> f32 {
        self.bottom - self.top
    }

    fn crosses(self, y: f32) -> bool {
        self.top < y - NEAR && self.bottom > y + NEAR
    }

    fn within(self, clip: Self) -> Option<Self> {
        let shown = Self {
            top: self.top.max(clip.top),
            bottom: self.bottom.min(clip.bottom),
        };
        (shown.bottom >= shown.top).then_some(shown)
    }

    fn around(self, other: Self) -> Self {
        Self {
            top: self.top.min(other.top),
            bottom: self.bottom.max(other.bottom),
        }
    }
}

const EVERYWHERE: Span = Span {
    top: f32::NEG_INFINITY,
    bottom: f32::INFINITY,
};

// a break the styles ask for, with where the page before it ends and the next one starts
#[derive(Clone, Copy)]
struct Forced {
    end: f32,
    start: f32,
    side: BreakEdge,
}

struct TableHead {
    rows: Rc<LayoutBox>,
    span: Span,
    table_bottom: f32,
}

// what of a box its parent needs for the breaks next to it
#[derive(Default)]
struct Ends {
    first: Option<Span>,
    last: Option<Span>,
}

struct Flow<'a> {
    meta: &'a HashMap<NodeId, NodeBreakMeta>,
    width: f32,
    // what no break goes through: lines, and the boxes that are whole
    whole: Vec<Span>,
    whole_boxes: crate::hashing::HashSet<*const LayoutBox>,
    // what a break goes through only where a page has no other place for it
    kept: Vec<Span>,
    forced: Vec<Forced>,
    // where a named page is asked for, the innermost last
    names: Vec<(Span, String)>,
    // the outer and the inner edge of the margins above boxes
    margins: Vec<(f32, f32)>,
    heads: Vec<TableHead>,
    in_table: bool,
    bottom: f32,
    right: f32,
    reach: HashMap<*const LayoutBox, Span>,
    lines: HashMap<*const LayoutBox, Vec<Span>>,
}

// what is one thing on paper: a picture, a control, or an empty box that takes its own room
fn is_whole(layout: &LayoutBox, stretched: bool) -> bool {
    layout.svg.is_some()
        || layout.control.is_some()
        || layout.transform.is_some()
        || matches!(
            layout.tag.as_str(),
            "img" | "video" | "canvas" | "iframe" | "object" | "embed"
        )
        || (layout.children.is_empty()
            && layout.text.is_empty()
            && !stretched
            && in_flow(layout)
            && !layout.tag.starts_with("::")
            && !matches!(layout.tag.as_str(), "col" | "colgroup"))
}

fn is_wrapper(layout: &LayoutBox) -> bool {
    matches!(layout.tag.as_str(), "#document" | "html" | "body")
}

fn in_flow(layout: &LayoutBox) -> bool {
    !layout.inline && !layout.position.is_out_of_flow()
}

// the lines of a box from the top down, each with the room it has between its neighbours
fn lines_of(layout: &LayoutBox) -> Vec<Span> {
    let words = layout.text.iter().map(|run| Span {
        top: run.line_y(),
        bottom: run.line_y() + run.font_size,
    });
    let boxes = (layout.children.iter()).filter(|child| child.inline);
    let boxes = boxes.map(|child| Span {
        top: child.rect.y,
        bottom: child.rect.bottom(),
    });
    let mut words = Vec::from_iter(words.chain(boxes));
    words.sort_by(|a, b| a.top.total_cmp(&b.top));
    let mut letters: Vec<Span> = Vec::new();
    for word in words {
        match letters.last_mut() {
            // smaller, raised and lowered words are beside those they are on a line with
            Some(line)
                if line.bottom.min(word.bottom) - word.top
                    > line.height().min(word.height()) / 2.0 =>
            {
                *line = line.around(word);
            }
            _ => letters.push(word),
        }
    }
    let edges = Span {
        top: layout.rect.y + layout.border.widths.top,
        bottom: layout.rect.bottom() - layout.border.widths.bottom,
    };
    let blocks = Vec::from_iter((layout.children.iter()).filter(|child| in_flow(child)));
    let mut lines = Vec::with_capacity(letters.len());
    for (index, line) in letters.iter().enumerate() {
        // up to an edge a line has the room above and below its letters, unless that is more
        // than a line leaves
        let room = |gap: f32| {
            if gap <= line.height() {
                gap.max(0.0)
            } else {
                0.0
            }
        };
        let mut above = edges.top;
        let mut below = edges.bottom;
        for block in &blocks {
            if block.rect.bottom() <= line.top + NEAR {
                above = above.max(block.rect.bottom());
            } else if block.rect.y >= line.bottom - NEAR {
                below = below.min(block.rect.y);
            }
        }
        // what is between two lines is half of the one and half of the other
        let before = index.checked_sub(1).map(|before| letters[before].bottom);
        let up = match before.filter(|before| *before >= above) {
            Some(before) => (line.top - before).max(0.0) / 2.0,
            None => room(line.top - above),
        };
        let after = letters.get(index + 1).map(|after| after.top);
        let down = match after.filter(|after| *after <= below) {
            Some(after) => (after - line.bottom).max(0.0) / 2.0,
            None => room(below - line.bottom),
        };
        lines.push(Span {
            top: line.top - up,
            bottom: line.bottom + down,
        });
    }
    lines
}

impl Flow<'_> {
    // a generated box reports its owner's node, and has no breaks of its own
    fn meta_of(&self, layout: &LayoutBox) -> Option<&NodeBreakMeta> {
        self.meta
            .get(&layout.node)
            .filter(|_| !layout.inline && !layout.tag.starts_with("::"))
    }

    // the break asked for before a box, which one before its first child is too
    fn break_before(&self, layout: &LayoutBox) -> BreakEdge {
        let own = self
            .meta_of(layout)
            .map_or(BreakEdge::Auto, |meta| meta.break_before);
        let first = (layout.children.iter()).find(|child| in_flow(child));
        match first.filter(|_| layout.text.is_empty()) {
            Some(first) => BreakEdge::combine(own, self.break_before(first), true),
            None => own,
        }
    }

    fn break_after(&self, layout: &LayoutBox) -> BreakEdge {
        let own = self
            .meta_of(layout)
            .map_or(BreakEdge::Auto, |meta| meta.break_after);
        let last = (layout.children.iter()).rfind(|child| in_flow(child));
        match last.filter(|_| layout.text.is_empty()) {
            Some(last) => BreakEdge::combine(own, self.break_after(last), true),
            None => own,
        }
    }

    fn walk(
        &mut self,
        layout: &Rc<LayoutBox>,
        above: f32,
        clip: Span,
        // an item of a flex or grid container, which may only be as tall as the others
        stretched: bool,
    ) -> Ends {
        if layout.position == Position::Fixed {
            self.reach.insert(Rc::as_ptr(layout), EVERYWHERE);
            return Ends::default();
        }
        let shift = above + layout.visual_offset.1;
        let span = Span {
            top: layout.rect.y + shift,
            bottom: layout.rect.bottom() + shift,
        };
        let wrapper = is_wrapper(layout);
        if !wrapper && let Some(shown) = span.within(clip) {
            self.bottom = self.bottom.max(shown.bottom);
            let left = layout.rect.x + layout.visual_offset.0;
            if layout.visible && left < self.width && layout.rect.height > 0.0 {
                self.right = self.right.max(left + layout.rect.width);
            }
        }
        if in_flow(layout) && layout.margin.top > 0.0 {
            self.margins.push((span.top - layout.margin.top, span.top));
        }
        if let Some(meta) = self.meta_of(layout) {
            let avoids = meta.break_inside.avoids_page_break();
            let name = meta.page_name.clone();
            if avoids {
                self.kept.push(span);
            }
            if let Some(name) = name {
                let top = span.top - layout.margin.top.max(0.0);
                self.names.push((Span { top, ..span }, name));
            }
        }
        if layout.tag == "tr" {
            self.kept.push(span);
        }
        if is_whole(layout, stretched) {
            self.whole_boxes.insert(Rc::as_ptr(layout));
            self.reach.insert(Rc::as_ptr(layout), span);
            let shown = span.within(clip).filter(|shown| shown.height() > 0.0);
            self.whole.extend(shown);
            return Ends {
                first: shown,
                last: shown,
            };
        }
        let clip = if layout.overflow.clips() && !wrapper {
            span.within(clip).unwrap_or_default()
        } else {
            clip
        };
        let mut reach = span;
        let mut ends = Ends::default();
        if !layout.text.is_empty() {
            self.walk_lines(layout, shift, clip, &mut ends);
            for line in &self.lines[&Rc::as_ptr(layout)] {
                reach = reach.around(*line);
            }
        }
        let outer_table = layout.tag == "table" && !self.in_table;
        self.in_table |= outer_table;
        let head = (layout.children.iter()).find(|child| outer_table && child.tag == "thead");
        if let Some(rows) = head {
            self.heads.push(TableHead {
                rows: rows.clone(),
                span: Span {
                    top: rows.rect.y + shift,
                    bottom: rows.rect.bottom() + shift,
                },
                table_bottom: span.bottom,
            });
        }
        self.walk_children(layout, shift, clip, &mut reach, &mut ends);
        self.in_table &= !outer_table;
        // no break comes between the edge of a box and what is first or last in it
        if !wrapper {
            if let Some(first) = ends.first.filter(|first| first.top > span.top + NEAR) {
                self.kept.push(Span {
                    top: span.top,
                    bottom: first.bottom,
                });
            }
            if let Some(last) = ends.last.filter(|last| last.bottom < span.bottom - NEAR) {
                self.kept.push(Span {
                    top: last.top,
                    bottom: span.bottom,
                });
            }
        }
        if !clip_is_open(clip) {
            reach = reach.within(clip).unwrap_or(span).around(span);
        }
        self.reach.insert(Rc::as_ptr(layout), reach);
        ends
    }

    fn walk_lines(&mut self, layout: &Rc<LayoutBox>, shift: f32, clip: Span, ends: &mut Ends) {
        let lines = Vec::from_iter(lines_of(layout).into_iter().map(|line| Span {
            top: line.top + shift,
            bottom: line.bottom + shift,
        }));
        let shown = Vec::from_iter(lines.iter().filter_map(|line| line.within(clip)));
        self.bottom = shown
            .iter()
            .fold(self.bottom, |bottom, line| bottom.max(line.bottom));
        for run in &layout.text {
            if layout.visible && run.x < self.width {
                self.right = self.right.max(run.x + run.width);
            }
        }
        let (orphans, widows) = self
            .meta_of(layout)
            .map_or((2, 2), |meta| (meta.orphans.max(1), meta.widows.max(1)));
        let (orphans, widows) = (usize::from(orphans), usize::from(widows));
        let mut keep = |lines: &[Span]| {
            if let [first, .., last] = lines {
                self.kept.push(first.around(*last));
            }
        };
        if orphans + widows > shown.len() {
            keep(&shown);
        } else {
            keep(&shown[..orphans]);
            keep(&shown[shown.len() - widows..]);
        }
        ends.first = shown.first().copied();
        ends.last = shown.last().copied();
        self.whole.extend(shown);
        self.lines.insert(Rc::as_ptr(layout), lines);
    }

    fn walk_children(
        &mut self,
        layout: &Rc<LayoutBox>,
        shift: f32,
        clip: Span,
        reach: &mut Span,
        ends: &mut Ends,
    ) {
        let items = self
            .meta_of(layout)
            .is_some_and(|meta| meta.is_flex_or_grid);
        let mut last: Option<(Rc<LayoutBox>, Ends)> = None;
        for child in &layout.children {
            if child.inline && !layout.text.is_empty() {
                continue;
            }
            let inner = self.walk(child, shift, clip, items);
            *reach = reach.around(self.reach[&Rc::as_ptr(child)]);
            if !in_flow(child) {
                continue;
            }
            for span in inner.first.into_iter().chain(inner.last) {
                ends.first = Some(match ends.first {
                    Some(first) if first.top <= span.top => first,
                    _ => span,
                });
                ends.last = Some(match ends.last {
                    Some(last) if last.bottom >= span.bottom => last,
                    _ => span,
                });
            }
            if let Some((before, before_ends)) = &last
                && child.rect.y >= before.rect.bottom() - 0.5
            {
                self.join(before, before_ends, child, &inner, shift);
            }
            last = Some((child.clone(), inner));
        }
        if items {
            let bands = partition_container_bands(&layout.children);
            if bands.len() > 1 {
                self.kept.extend(bands.iter().map(|(top, bottom, _)| Span {
                    top: top + shift,
                    bottom: bottom + shift,
                }));
            }
        }
    }

    // the break between two boxes that follow each other
    fn join(
        &mut self,
        before: &LayoutBox,
        before_ends: &Ends,
        after: &LayoutBox,
        after_ends: &Ends,
        shift: f32,
    ) {
        let (leaves, enters) = (self.break_after(before), self.break_before(after));
        let between = BreakEdge::combine(leaves, enters, true);
        if between.forces_page_break() {
            let top = after.rect.y + after.visual_offset.1 + shift;
            let start = if enters.forces_page_break() {
                top - after.margin.top.max(0.0)
            } else {
                top
            };
            self.forced.push(Forced {
                end: start.min(before.rect.bottom() + before.visual_offset.1 + shift),
                start,
                side: between,
            });
        } else if between.avoids_page_break()
            && let (Some(last), Some(first)) = (before_ends.last, after_ends.first)
        {
            self.kept.push(last.around(first));
        }
    }

    fn name_at(&self, y: f32) -> Option<&str> {
        self.names
            .iter()
            .rfind(|(span, _)| span.top <= y + 0.25 && y + 0.25 < span.bottom)
            .map(|(_, name)| name.as_str())
    }

    // a page holds one kind of named page only
    fn break_at_names(&mut self) {
        let edges = (self.names.iter()).flat_map(|(span, _)| [span.top, span.bottom]);
        let changes = edges
            .filter(|&y| self.name_at(y - 0.5) != self.name_at(y))
            .map(|y| Forced {
                end: y,
                start: y,
                side: BreakEdge::Page,
            });
        let changes = Vec::from_iter(changes);
        for change in changes {
            if !(self.forced.iter()).any(|forced| (forced.start - change.start).abs() < 0.5) {
                self.forced.push(change);
            }
        }
        self.forced.sort_by(|a, b| a.end.total_cmp(&b.end));
    }
}

fn clip_is_open(clip: Span) -> bool {
    clip.top == f32::NEG_INFINITY
}

struct Leaf {
    sheet: PageBox,
    start: f32,
    end: f32,
    // what ends above this was on the page before
    shown: f32,
    // the room for what the page holds, without the table head it repeats
    room: f32,
    // a line across the end goes to the next page whole
    carries: bool,
    head: Option<usize>,
}

impl Leaf {
    fn holds(&self, item: Span) -> bool {
        if item.bottom <= self.shown + NEAR || item.top >= self.end - NEAR {
            return false;
        }
        !(self.carries
            && item.bottom > self.end + NEAR
            && item.height() <= self.room + NEAR
            && item.top > self.start - NEAR)
    }
}

pub(crate) struct Paged {
    full: LayoutDocument,
    whole_boxes: crate::hashing::HashSet<*const LayoutBox>,
    reach: HashMap<*const LayoutBox, Span>,
    lines: HashMap<*const LayoutBox, Vec<Span>>,
    heads: Vec<TableHead>,
    leaves: Vec<Leaf>,
    // how many times wider than its pages the content is, one where it fits
    pub(crate) excess: f32,
}

#[cold]
#[inline(never)]
pub(crate) fn paged(
    document: &Document,
    stylesheet: &Stylesheet,
    defaults: &PageDefaults,
    state: &StyleState,
    most: usize,
) -> Paged {
    let _print = crate::css::use_print_media(true);
    let asked = StyleState {
        viewport_width: defaults.size.width / defaults.scale,
        viewport_height: defaults.size.height / defaults.scale,
        // paper has no bars to scroll with
        overlay_scrollbars: true,
        ..state.clone()
    };
    let area = |sheet: &PageBox| Size {
        width: (sheet.size.width - sheet.margin[1] - sheet.margin[3]).max(1.0),
        height: (sheet.size.height - sheet.margin[0] - sheet.margin[2]).max(1.0),
    };
    let viewport = area(&stylesheet.resolve_page_box(0, None, false, defaults, &asked));
    let mut state = StyleState {
        viewport_width: viewport.width,
        viewport_height: viewport.height,
        ..asked
    };
    stylesheet.populate_custom_properties(document, &mut state);
    let mut full = layout_with_state(document, stylesheet, viewport, &state);
    settle_containers(stylesheet, &mut state, &mut full, |state| {
        layout_with_state(document, stylesheet, viewport, state)
    });
    flush_child_shifts(&mut full.root, (0.0, 0.0));
    let meta = {
        let _styles = crate::css::memoize_styles();
        let (root_font, _) = root_metrics(document, stylesheet, viewport, &state);
        let parent = ParentStyle {
            font_size: root_font,
            color: Color::BLACK,
            weight: FontWeight::NORMAL,
            text: SharedText::default(),
            opacity: 1.0,
        };
        let mut meta = HashMap::default();
        for child in document.element_children(document.root()) {
            collect_break_meta(document, stylesheet, &state, child, &parent, &mut meta);
        }
        meta
    };
    let mut flow = Flow {
        meta: &meta,
        width: viewport.width,
        whole: Vec::new(),
        whole_boxes: crate::hashing::HashSet::default(),
        kept: Vec::new(),
        forced: Vec::new(),
        names: Vec::new(),
        margins: Vec::new(),
        heads: Vec::new(),
        in_table: false,
        bottom: 0.0,
        right: 0.0,
        reach: HashMap::default(),
        lines: HashMap::default(),
    };
    for child in &full.root.children {
        flow.walk(child, 0.0, EVERYWHERE, false);
    }
    flow.break_at_names();
    let mut leaves: Vec<Leaf> = Vec::new();
    let (mut start, mut shown) = (0.0, f32::NEG_INFINITY);
    while leaves.len() < most {
        let sheet =
            stylesheet.resolve_page_box(leaves.len(), flow.name_at(start), false, defaults, &state);
        let height = area(&sheet).height;
        let head = flow.heads.iter().position(|head| {
            start > head.span.bottom - NEAR
                && start < head.table_bottom - 0.5
                && head.span.height() <= height / 4.0
        });
        let room = height - head.map_or(0.0, |head| flow.heads[head].span.height());
        let limit = start + room;
        let mut leaf = Leaf {
            sheet,
            start,
            end: limit,
            shown,
            room,
            carries: false,
            head,
        };
        let forced = (flow.forced.iter()).find(|forced| forced.start > start + 0.5);
        if let Some(&forced) = forced.filter(|forced| forced.end <= limit + NEAR) {
            leaf.end = forced.end.max(start);
            leaves.push(leaf);
            if forced.start >= flow.bottom - NEAR {
                break;
            }
            let odd = !leaves.len().is_multiple_of(2);
            let blank = match forced.side {
                BreakEdge::Left | BreakEdge::Verso => !odd,
                BreakEdge::Right | BreakEdge::Recto => odd,
                _ => false,
            };
            if blank {
                let sheet = stylesheet.resolve_page_box(leaves.len(), None, true, defaults, &state);
                leaves.push(Leaf {
                    sheet,
                    start: forced.end,
                    end: forced.end,
                    shown: forced.end,
                    room,
                    carries: false,
                    head: None,
                });
            }
            (start, shown) = (forced.start, forced.end);
            continue;
        }
        if flow.bottom <= limit + 0.5 {
            leaves.push(leaf);
            break;
        }
        let mut cut = limit;
        while let Some(top) = (flow.kept.iter())
            .filter(|kept| kept.crosses(cut) && kept.height() <= room + NEAR)
            .map(|kept| kept.top)
            .min_by(f32::total_cmp)
        {
            cut = top;
        }
        if cut <= start + 0.5 {
            cut = limit;
        }
        let carried = (flow.whole.iter())
            .filter(|item| item.crosses(cut) && item.height() <= room + NEAR && item.top > start)
            .map(|item| item.top)
            .min_by(f32::total_cmp);
        leaf.end = cut;
        leaf.carries = true;
        leaves.push(leaf);
        start = carried.unwrap_or_else(|| {
            // a margin at a break is dropped
            let below = (flow.margins.iter())
                .filter(|(outer, inner)| *outer <= cut + 0.5 && *inner >= cut)
                .map(|(_, inner)| *inner)
                .min_by(f32::total_cmp);
            let next = (flow.whole.iter())
                .map(|item| item.top)
                .filter(|top| *top >= cut - NEAR)
                .min_by(f32::total_cmp);
            below.map_or(cut, |below| next.map_or(below, |next| below.min(next)))
        });
        shown = cut;
    }
    let Flow {
        whole_boxes,
        reach,
        lines,
        heads,
        right,
        ..
    } = flow;
    Paged {
        excess: (right / viewport.width).max(1.0),
        full,
        whole_boxes,
        reach,
        lines,
        heads,
        leaves,
    }
}

impl Paged {
    pub(crate) fn len(&self) -> usize {
        self.leaves.len()
    }

    pub(crate) fn sheet(&self, index: usize) -> &PageBox {
        &self.leaves[index].sheet
    }

    pub(crate) fn page(&self, index: usize) -> LayoutDocument {
        let leaf = &self.leaves[index];
        let Size { width, height } = leaf.sheet.size;
        let [top, right, bottom, left] = leaf.sheet.margin;
        let node = self.full.root.node;
        let window = |tag: &str, rect: Rect, children: Vec<Rc<LayoutBox>>| {
            let mut window = anonymous_box(node, rect, Vec::new(), (16.0, Cursor::Auto), 1.0);
            window.tag = tag.to_string();
            window.overflow = Overflow::Hidden;
            window.overflow_axes = [Overflow::Hidden; 2];
            window.children = children;
            flush_child_shifts(&mut window, (0.0, 0.0));
            apply_fragment_child_flags(&mut window);
            window
        };
        let area = Rect {
            x: left,
            y: top,
            width: (width - left - right).max(0.0),
            height: (height - top - bottom).max(0.0),
        };
        let mut parts = Vec::new();
        let mut from = top;
        if let Some(head) = leaf.head.map(|head| &self.heads[head]) {
            let mut rows = (*head.rows).clone();
            translate_layout_box(&mut rows, left, top - head.span.top);
            from += head.span.height();
            parts.push(Rc::new(rows));
        }
        let mut shown = Vec::new();
        if leaf.end > leaf.start {
            for child in &self.full.root.children {
                if let Some(part) = self.slice(child, 0.0, leaf, from - top) {
                    let mut part = Rc::unwrap_or_clone(part);
                    translate_layout_box(&mut part, left, from - leaf.start);
                    shown.push(Rc::new(part));
                }
            }
        }
        let stretch = Rect {
            y: from,
            height: (leaf.end - leaf.start).min(area.height),
            ..area
        };
        parts.push(Rc::new(window("::page-content", stretch, shown)));
        let mut area = window("::page-area", area, parts);
        // the color of the canvas fills the page down to its end
        if let Some(canvas) = crate::paint::canvas_background(&self.full.root) {
            area.background = canvas.background;
        }
        let mut root = self.full.root.clone();
        root.rect = Rect {
            x: 0.0,
            y: 0.0,
            width,
            height,
        };
        root.background = leaf.sheet.background;
        root.scroll_content = leaf.sheet.size;
        root.scroll_offset = (0.0, 0.0);
        root.cached_extent.clear();
        root.children = vec![Rc::new(area)];
        apply_fragment_child_flags(&mut root);
        LayoutDocument {
            viewport: leaf.sheet.size,
            root,
            canvas_base: Color::WHITE,
            images: self.full.images.clone(),
            prose_selections: Vec::new(),
            fonts: self.full.fonts.clone(),
            followed_scrollers: Vec::new(),
            scroll_paths: BTreeMap::new(),
            unscrollable: Default::default(),
            marker_sources: Vec::new(),
            topmost_modal: None,
            environment: self.full.environment,
        }
    }

    // what a page shows of a box, none where it shows nothing
    fn slice(
        &self,
        layout: &Rc<LayoutBox>,
        above: f32,
        leaf: &Leaf,
        head: f32,
    ) -> Option<Rc<LayoutBox>> {
        // a fixed box is at the same place on every page
        if layout.position == Position::Fixed {
            let mut fixed = (**layout).clone();
            translate_layout_box(&mut fixed, 0.0, leaf.start - head);
            return Some(Rc::new(fixed));
        }
        let reach = self.reach[&Rc::as_ptr(layout)];
        let at_start = reach.height() <= NEAR && reach.top >= leaf.start - NEAR;
        if reach.top >= leaf.end - 0.01 || (reach.bottom <= leaf.start + 0.01 && !at_start) {
            return None;
        }
        if reach.top >= leaf.start.max(leaf.shown) - 0.01 && reach.bottom <= leaf.end + 0.01 {
            return Some(layout.clone());
        }
        if self.whole_boxes.contains(&Rc::as_ptr(layout)) {
            return leaf.holds(reach).then(|| layout.clone());
        }
        let shift = above + layout.visual_offset.1;
        let mut part = (**layout).clone();
        part.cached_extent.clear();
        let lines = self.lines.get(&Rc::as_ptr(layout));
        let on_page = |y: f32| {
            let line = lines.and_then(|lines| {
                (lines.iter())
                    .rfind(|line| line.top <= y + shift + NEAR)
                    .or(lines.first())
            });
            line.is_none_or(|line| leaf.holds(*line))
        };
        if lines.is_some() {
            part.text.retain(|run| on_page(run.line_y()));
        }
        // where each child of the box went, as some say which of them they paint before
        let mut places = Vec::with_capacity(layout.children.len() + 1);
        part.children = Vec::new();
        for child in &layout.children {
            places.push(part.children.len());
            if child.inline && lines.is_some() {
                if on_page(child.rect.y) {
                    part.children.push(child.clone());
                }
            } else if let Some(child) = self.slice(child, shift, leaf, head) {
                part.children.push(child);
            }
        }
        places.push(part.children.len());
        for child in &mut part.children {
            let before = (child.placement.as_ref()).and_then(|placement| placement.paints_before);
            if let Some(&place) = before.and_then(|before| places.get(before))
                && before != Some(place)
                && let Some(placement) = &mut Rc::make_mut(child).placement
            {
                placement.paints_before = Some(place);
            }
        }
        apply_fragment_child_flags(&mut part);
        Some(Rc::new(part))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: Size = Size {
        width: 220.0,
        height: 140.0,
    };

    // pages of 200 by 120 inside margins of 10
    fn pages(css: &str, html: &str) -> Vec<LayoutDocument> {
        let document = Document::parse(html).expect("document");
        let css = format!(
            "* {{ margin: 0; padding: 0; box-sizing: border-box; font: 16px/20px sans-serif }}
             @page {{ margin: 10px }} {css}"
        );
        let sheet = Stylesheet::parse(&css).expect("stylesheet");
        LayoutDocument::paginate(&document, &sheet, PAGE)
    }

    fn visit(layout: &LayoutBox, see: &mut impl FnMut(&LayoutBox)) {
        see(layout);
        for child in &layout.children {
            visit(child, see);
        }
    }

    // the words of a page from the top down, with where they stand
    fn words(page: &LayoutDocument) -> Vec<(String, f32, f32)> {
        let mut words = Vec::new();
        visit(&page.root, &mut |layout| {
            let runs = layout.text.iter();
            words.extend(runs.map(|run| (run.text.trim().to_string(), run.x, run.y)));
        });
        words.sort_by(|a, b| a.2.total_cmp(&b.2).then(a.1.total_cmp(&b.1)));
        words
    }

    fn pixel(page: &LayoutDocument, x: usize, y: usize) -> [u8; 3] {
        let canvas = page.paint();
        let at = (y * canvas.width() as usize + x) * 4;
        let dot = &canvas.rgba_pixels()[at..at + 3];
        [dot[0], dot[1], dot[2]]
    }

    #[test]
    fn columns_side_by_side_lose_no_line_at_a_break() {
        let lines = |name: &str, count: usize| {
            let lines = (0..count).map(|line| format!("{name}{line}<br>"));
            lines.collect::<String>()
        };
        let html = format!(
            "<div id=row><div class=low>{}</div><div>{}</div></div>",
            lines("a", 9),
            lines("b", 15)
        );
        let pages = pages(
            "#row { display: flex } #row div { width: 100px; orphans: 1; widows: 1 } .low { padding-top: 7px }",
            &html,
        );
        assert_eq!(pages.len(), 3);
        let mut seen = Vec::new();
        for page in &pages {
            for (word, _, y) in words(page) {
                assert!((9.0..=116.0).contains(&y), "{word} at {y}");
                seen.push(word);
            }
        }
        seen.sort();
        let mut all = Vec::from_iter((0..9).map(|line| format!("a{line}")));
        all.extend((0..15).map(|line| format!("b{line}")));
        all.sort();
        assert_eq!(seen, all);
    }

    #[test]
    fn a_page_keeps_the_place_and_the_backgrounds_of_what_is_around_its_content() {
        let pages = pages(
            "body { background: #0000ff }
             #wrap { width: 120px; margin: 0 auto; padding: 0 15px; background: #00ff00 }
             p { height: 90px }",
            "<div id=wrap><p>one<p>two<p>three</div>",
        );
        assert_eq!(pages.len(), 3);
        for page in &pages {
            let [(_, x, _)] = &words(page)[..] else {
                panic!("one word a page");
            };
            assert!((x - 65.0).abs() < 1.0, "{x}");
            // the margin of the page, the canvas and the wrapper
            assert_eq!(pixel(page, 5, 50), [255, 255, 255]);
            assert_eq!(pixel(page, 20, 50), [0, 0, 255]);
            assert_eq!(pixel(page, 60, 90), [0, 255, 0]);
        }
    }

    #[test]
    fn the_head_of_a_table_and_a_fixed_box_are_on_every_page() {
        let rows = (0..12)
            .map(|row| format!("<tr><td>r{row}"))
            .collect::<String>();
        let pages = pages(
            "table { border-spacing: 0 } #fixed { position: fixed; right: 0; top: 0 }",
            &format!(
                "<div id=fixed>mark</div><table><thead><tr><th>head<tbody>{rows}</table><p>end"
            ),
        );
        assert_eq!(
            pages.len(),
            3,
            "{:?}",
            pages.iter().map(words).collect::<Vec<_>>()
        );
        for (index, page) in pages.iter().enumerate() {
            let words = words(page);
            let at = |name: &str| words.iter().find(|word| word.0 == name).map(|word| word.2);
            assert!(
                at("mark").is_some_and(|y| y < 20.0),
                "page {index}: {words:?}"
            );
            assert!(
                at("head").is_some_and(|y| y < 20.0),
                "page {index}: {words:?}"
            );
            let row = words
                .iter()
                .find(|word| word.0.starts_with('r'))
                .expect("a row");
            assert!(row.2 > at("head").unwrap() + 15.0);
        }
        assert_eq!(words(&pages[2]).last().unwrap().0, "end");
    }

    #[test]
    fn borders_and_columns_beside_the_text_hold_no_page_back() {
        let rows = (0..9)
            .map(|row| format!("<tr><td>r{row}"))
            .collect::<String>();
        let pages = pages(
            "table { border-collapse: collapse } td { border: 1px solid #000 }
             #row { display: flex } #bar { width: 4px; background: #ff0000 }",
            &format!(
                "<!doctype html><p>one<p>two<table>{rows}</table><div id=row><div id=bar></div><div>a<br>b<br>c</div></div>"
            ),
        );
        assert_eq!(
            pages.len(),
            3,
            "{:?}",
            pages.iter().map(words).collect::<Vec<_>>()
        );
        for page in &pages[1..] {
            let first = &words(page)[0];
            assert!(first.2 < 18.0, "{first:?}");
        }
        // the bar beside the last lines
        assert_eq!(pixel(&pages[2], 12, 50), [255, 0, 0]);
    }

    #[test]
    fn a_line_is_as_tall_as_the_room_it_has_among_blocks_and_other_lines() {
        let document = Document::parse(
            "<!doctype html><div id=a>one<table><tr><td>two</table>three<br><big>four</big> five</div>",
        );
        let css = "* { margin: 0; padding: 0; font: 16px/20px sans-serif } big { font-size: 24px }
                   #a { padding: 40px 0 6px } table { border-spacing: 0; height: 50px }";
        let sheet = Stylesheet::parse(css).expect("stylesheet");
        let layout = layout(&document.expect("document"), &sheet, PAGE);
        let mut lines = Vec::new();
        visit(&layout.root, &mut |layout| {
            if layout.text.len() > 1 {
                lines = lines_of(layout);
            }
        });
        let around = |line: Span| (line.top.round(), line.bottom.round());
        let lines = Vec::from_iter(lines.into_iter().map(around));
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert_eq!((lines[0].1, lines[1].0), (60.0, 110.0), "{lines:?}");
        assert!((39.0..=42.0).contains(&lines[0].0), "{lines:?}");
        assert_eq!(lines[1].1, lines[2].0, "{lines:?}");
    }

    #[test]
    fn a_picture_that_does_not_fit_moves_on_and_one_too_tall_is_cut() {
        let pages = pages(
            "p { height: 60px } i { display: block; width: 50px; background: #ff0000 }",
            "<p>top</p><i style='height:80px'></i><i style='height:200px'></i>",
        );
        // 60 of text, then 80 that would end at 140, then 200 in what is left and two more
        assert_eq!(pages.len(), 4);
        assert_eq!(pixel(&pages[0], 20, 100), [255, 255, 255]);
        assert_eq!(pixel(&pages[1], 20, 20), [255, 0, 0]);
        assert_eq!(pixel(&pages[3], 20, 20), [255, 0, 0]);
    }
}
