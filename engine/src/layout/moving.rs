// the next frame of motion that changes the size of nothing, patched into the boxes of the last:
// how a box is painted, where its transform draws it, and the drawings an svg element holds

use super::*;
use crate::css::Motion;
use std::collections::BTreeSet;

type Styles = (Style, Style, f32);

const GENERATED: [PseudoElement; 2] = [PseudoElement::Before, PseudoElement::After];

struct Patch<'a> {
    document: &'a Document,
    // the last and the next style of each element in motion, and its font size, and those of
    // the boxes generated before and after some
    moved: HashMap<NodeId, Box<Styles>>,
    generated: [HashMap<NodeId, Box<Styles>>; 2],
    motion: &'a Motion,
    // what holds one of them
    around: crate::hashing::HashSet<NodeId>,
    draw: &'a dyn Fn(&LayoutBox) -> Option<Rc<crate::svg::Scene>>,
    patched: crate::hashing::HashSet<NodeId>,
    // how many of the generated ones were
    made: usize,
}

// the styles that the last frame of a document was patched with, which the next one starts from
struct Drawn {
    document: u64,
    lineage: u64,
    faces: u64,
    // the last check of the cascades, and the stamp of the writes so far
    since: (u64, u64),
    state: Box<StyleState>,
    kept: crate::css::KeptStyles,
    moved: HashMap<NodeId, (Style, f32)>,
    generated: [HashMap<NodeId, (Style, f32)>; 2],
}

thread_local! {
    // the motion that last could not be patched, and how many more times it is not tried again
    static REFUSED: Cell<(u64, u32)> = const { Cell::new((0, 0)) };
    // those of a page and of the frames in it, the latest last
    static DRAWN: std::cell::RefCell<Vec<Drawn>> = const { std::cell::RefCell::new(Vec::new()) };
}

// what is kept to make the next frame cheaper goes when a page rests
pub(crate) fn forget_drawn() {
    DRAWN.with_borrow_mut(Vec::clear);
}

impl Drawn {
    const MOST: usize = 4;

    // the styles of the motion at the state's clock, with what the last frame left to go by
    fn bring(
        last: Option<Self>,
        document: &Document,
        stylesheet: &Stylesheet,
        state: &StyleState,
        motion: &Motion,
    ) -> Option<Self> {
        let faces = crate::font::active_fonts().web_face_changes();
        let since = {
            let _styles = crate::css::memoize_styles();
            let check = stylesheet.check_styles(document, state);
            (check, document.change_stamp())
        };
        let followed = last.and_then(|mut last| {
            let follows = last.lineage == stylesheet.lineage()
                && last.faces == faces
                && (last.kept).follow(stylesheet, document, [&last.state, state], last.since);
            *last.state = state.clone();
            follows.then_some((last.state, last.kept))
        });
        let (state, mut kept) = followed
            .unwrap_or_else(|| (Box::new(state.clone()), crate::css::KeptStyles::default()));
        let (moved, generated) = crate::css::with_kept_styles(&mut kept, || {
            let mut moved = HashMap::default();
            for &node in &motion.nodes {
                moved.insert(node, stylesheet.computed_style(document, node, &state)?);
            }
            let mut generated: [HashMap<NodeId, (Style, f32)>; 2] = Default::default();
            for (at, pseudo) in GENERATED.into_iter().enumerate() {
                for &node in &motion.generated[at] {
                    let style = stylesheet.computed_pseudo_style(document, node, pseudo, &state)?;
                    generated[at].insert(node, style);
                }
            }
            Some((moved, generated))
        })?;
        Some(Self {
            document: document.identity(),
            lineage: stylesheet.lineage(),
            faces,
            since,
            state,
            kept,
            moved,
            generated,
        })
    }

    // whether these are the styles of the motion under the state
    fn shows(&self, state: &StyleState, motion: &Motion) -> bool {
        *self.state == *state
            && self.moved.len() == motion.nodes.len()
            && motion
                .nodes
                .iter()
                .all(|node| self.moved.contains_key(node))
            && (self.generated.iter().zip(&motion.generated)).all(|(known, asked)| {
                known.len() == asked.len() && asked.iter().all(|node| known.contains_key(node))
            })
    }
}

// none where the motion turns out to need a layout
pub(crate) fn repaint_motion(
    document: &Document,
    stylesheet: &Stylesheet,
    viewport: Size,
    states: [&StyleState; 2],
    (motion, last): (&Motion, &LayoutDocument),
) -> Option<LayoutDocument> {
    use std::hash::{Hash, Hasher};
    const NOT_TRIED: u32 = 60;
    let mut hasher = crate::hashing::Fast::default();
    (document.identity(), &motion.nodes, &motion.scenes).hash(&mut hasher);
    motion.generated.hash(&mut hasher);
    let this = hasher.finish();
    let (refused, left) = REFUSED.get();
    if refused == this && left > 0 {
        REFUSED.set((refused, left - 1));
        return None;
    }
    let patched = patch_layout(document, stylesheet, viewport, states, (motion, last));
    if patched.is_none() {
        REFUSED.set((this, NOT_TRIED));
    }
    crate::profile::count(match patched {
        Some(_) => "motion: patched into the last layout",
        None => "motion: not patched in",
    });
    patched
}

fn patch_layout(
    document: &Document,
    stylesheet: &Stylesheet,
    viewport: Size,
    [last_state, next_state]: [&StyleState; 2],
    (motion, last): (&Motion, &LayoutDocument),
) -> Option<LayoutDocument> {
    if (stylesheet.has_style_container_queries()
        && last_state.custom_properties != next_state.custom_properties)
        || !crate::css::Stylesheet::active_overlay_transitions(last_state).is_empty()
        || !crate::css::Stylesheet::active_overlay_transitions(next_state).is_empty()
        || motion.moves && (last.root.has_anchor_data || !last.followed_scrollers.is_empty())
    {
        return None;
    }
    let _viewport_environment = crate::css::use_layout_environment(crate::css::LayoutEnvironment {
        viewport,
        root_font_size: 16.0,
        root_line_height: crate::css::INITIAL_LINE_HEIGHT,
        zoom: None,
    });
    let (root_font, root_line_height) = {
        let _styles = crate::css::memoize_styles();
        root_metrics(document, stylesheet, viewport, next_state)
    };
    let _root_environment = crate::css::use_layout_environment(crate::css::LayoutEnvironment {
        viewport,
        root_font_size: root_font,
        root_line_height,
        zoom: None,
    });
    // their backgrounds reach the canvas, which a box patch does not
    if motion.nodes.iter().any(|&node| {
        let element = document.element(node);
        element.is_none_or(|element| matches!(element.name.as_str(), "html" | "body"))
    }) {
        return None;
    }
    let known = DRAWN.with_borrow_mut(|drawn| {
        let at = drawn
            .iter()
            .position(|one| one.document == document.identity());
        at.map(|at| drawn.remove(at))
    });
    let mut drawn = match known {
        Some(known) if known.shows(last_state, motion) => known,
        known => Drawn::bring(known, document, stylesheet, last_state, motion)?,
    };
    let moved = std::mem::take(&mut drawn.moved);
    let generated = std::mem::take(&mut drawn.generated);
    // the wake belongs to the frame drawn now, not the last one
    crate::css::take_animation_wake();
    let mut drawn = Drawn::bring(Some(drawn), document, stylesheet, next_state, motion)?;
    let paired = |last: HashMap<NodeId, (Style, f32)>, next: &HashMap<NodeId, (Style, f32)>| {
        let pair = |(node, (last, _))| {
            let (next, font_size) = next[&node];
            (node, Box::new((last, next, font_size)))
        };
        last.into_iter()
            .map(pair)
            .collect::<HashMap<NodeId, Box<Styles>>>()
    };
    let moved = paired(moved, &drawn.moved);
    let [before, after] = generated;
    let made = [
        paired(before, &drawn.generated[0]),
        paired(after, &drawn.generated[1]),
    ];
    let mut around = crate::hashing::HashSet::default();
    for &node in motion.generated.iter().flatten() {
        around.insert(node);
        around.extend(document.composed_ancestors(node));
    }
    for &node in motion.nodes.iter().chain(&motion.scenes) {
        around.extend(document.composed_ancestors(node));
    }
    let Drawn { state, kept, .. } = &mut drawn;
    let state: &StyleState = state;
    let draw = |layout: &LayoutBox| {
        let (padding, _) = content_of(layout)?;
        let (style, font_size, text) =
            stylesheet.computed_with_text(document, layout.node, state)?;
        let border = layout.border.widths;
        let within = |size: f32, edges: [f32; 4]| (size - edges.iter().sum::<f32>()).max(0.0);
        let sides = [border.left, border.right, padding.left, padding.right];
        let ends = [border.top, border.bottom, padding.top, padding.bottom];
        let port = (
            border.left + padding.left,
            border.top + padding.top,
            within(layout.rect.width, sides),
            within(layout.rect.height, ends),
        );
        let root = (&*style, &text, font_size);
        Some(build_svg_scene_cached(
            document,
            layout.node,
            root,
            port,
            stylesheet,
            state,
        ))
    };
    let mut patch = Patch {
        document,
        moved,
        generated: made,
        motion,
        around,
        draw: &draw,
        patched: crate::hashing::HashSet::default(),
        made: 0,
    };
    let mut next = last.clone();
    // the elements in a drawing are styled along with it, from what the last frame left
    let done = crate::css::with_kept_styles(kept, || patch.apply(&last.root, &mut next.root))
        && patch.made == motion.generated.iter().map(BTreeSet::len).sum::<usize>()
        && (motion.nodes.iter().chain(&motion.scenes)).all(|node| patch.patched.contains(node));
    DRAWN.with_borrow_mut(|kept| {
        if kept.len() == Drawn::MOST {
            kept.remove(0);
        }
        kept.push(drawn);
    });
    done.then_some(next)
}

impl Patch<'_> {
    fn apply(&mut self, last: &LayoutBox, layout: &mut LayoutBox) -> bool {
        layout.cached_extent.clear();
        let node = layout.node;
        let drawn_by = |element: &Element| element.name == layout.tag;
        if self.document.element(node).is_some_and(drawn_by) {
            if let Some(styles) = self.moved.get(&node) {
                if !patch_box(layout, styles) {
                    return false;
                }
                self.patched.insert(node);
            }
            if layout.svg.is_some() && self.motion.scenes.contains(&node) {
                let Some(scene) = (self.draw)(layout) else {
                    return false;
                };
                layout.svg = Some(scene);
                self.patched.insert(node);
            }
        }
        let made = |pseudo: &PseudoElement| pseudo.tag() == layout.tag;
        if layout.tag.starts_with("::")
            && let Some(at) = GENERATED.iter().position(made)
            && let Some(styles) = self.generated[at].get(&node)
        {
            if !patch_box(layout, styles) {
                return false;
            }
            self.made += 1;
        }
        // leave subtrees with no moving node shared so damage skips them by pointer identity
        let mut held = false;
        for (last, child) in last.children.iter().zip(&mut layout.children) {
            let moves = self.motion.nodes.contains(&child.node)
                || self.motion.scenes.contains(&child.node)
                || self.around.contains(&child.node);
            let still = child.tag.starts_with("::")
                && child.children.is_empty()
                && !(self.generated.iter()).any(|made| made.contains_key(&child.node));
            if !moves || still {
                continue;
            }
            held = true;
            if !self.apply(last, Rc::make_mut(child)) {
                return false;
            }
        }
        if held {
            let flags = child_flags(&layout.children);
            layout.has_stacking_descendant = flags.has_stacking_descendant;
            layout.has_blend_descendant = flags.has_blend_descendant;
            layout.has_blend_subtree =
                layout.mix_blend_mode != crate::css::BlendMode::Normal || flags.has_blend_subtree;
            if self.motion.moves && !settle_reach(last, layout) {
                return false;
            }
        }
        true
    }
}

fn patch_box(layout: &mut LayoutBox, (last, next, font_size): &Styles) -> bool {
    // a field moves only when it holds what the last style gives it
    fn swap<T: PartialEq>(field: &mut T, [last, next]: [T; 2]) -> bool {
        if *field == last {
            *field = next;
            true
        } else {
            last == next
        }
    }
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
    let stands = last.transform == next.transform
        && last.translate == next.translate
        && last.translate_property == next.translate_property
        && last.rotate_property == next.rotate_property
        && last.scale_property == next.scale_property;
    layout.control.is_none()
        && last.mix_blend_mode == next.mix_blend_mode
        && last.isolate == next.isolate
        && last.contain == next.contain
        && last.will_change == next.will_change
        && last.anchor == next.anchor
        && last.motion_path == next.motion_path
        && (stands || patch_transform(layout, styles, *font_size))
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
        && swap(&mut layout.outline, styles.map(box_outline))
}

fn patch_transform(layout: &mut LayoutBox, styles: [&Style; 2], font_size: f32) -> bool {
    let [last, next] = styles;
    if layout.inline
        || layout.has_motion_path
        || layout.position == Position::Sticky
        || last.has_transform() != next.has_transform()
        || passes_containing_block(last) != passes_containing_block(next)
    {
        return false;
    }
    let Rect { width, height, .. } = layout.rect;
    let [was, now] = styles.map(|style| {
        if style.has_transform() {
            return (0.0, 0.0);
        }
        let (x, y) = style.translate;
        let moved = |by: Length, size| by.resolve(size, font_size).unwrap_or(0.0);
        (moved(x, width), moved(y, height))
    });
    let drawn = |layout: &LayoutBox, style: &Style| {
        let at = Rect {
            x: layout.rect.x + layout.visual_offset.0,
            y: layout.rect.y + layout.visual_offset.1,
            width,
            height,
        };
        let around = crate::transform::MotionContainerBox::from_rect(at);
        crate::transform::compose_element_transform(style, at, around, font_size)
    };
    // the perspective of the box around it, or anything else that is more than its own, is told
    // by a transform that its style alone does not give
    if layout.translated() != was
        || layout.transform.as_deref() != drawn(layout, last).as_ref()
        || was != now && holds_floating_fixed(layout)
    {
        return false;
    }
    layout.visual_offset = match layout.visual_offset == was {
        true => now,
        false => (
            layout.visual_offset.0 - was.0 + now.0,
            layout.visual_offset.1 - was.1 + now.1,
        ),
    };
    layout.set_translated(now);
    layout.transform = drawn(layout, next).map(Box::new);
    layout.text_layer = next.text_layer();
    layout.creates_stacking_context = creates_stacking_context(next) || layout.opacity < 1.0;
    true
}

// whether a fixed box in it stands where the flow left it, which counts in what moves it
fn holds_floating_fixed(layout: &LayoutBox) -> bool {
    layout.has_stacking_descendant
        && layout.children.iter().any(|child| match child.position {
            Position::Fixed => child.anchoring.pinned_axes() != [true; 2],
            _ => holds_floating_fixed(child),
        })
}

// works out how far the content of a box reaches after one inside it moved, or says that it
// cannot be told from the boxes
fn settle_reach(last: &LayoutBox, layout: &mut LayoutBox) -> bool {
    let scrolls = is_scroller(layout);
    let padding = match content_of(layout) {
        _ if layout.is_document() => ResolvedEdges::default(),
        Some((padding, _)) => padding,
        // only a scroller and lines of text have any use for it
        None if !scrolls && layout.text.is_empty() => ResolvedEdges::default(),
        None => return false,
    };
    let contains_absolute = layout.position != Position::Static
        || layout.anchoring.contains_absolute()
        || layout.is_document();
    // without the height of the flow, which the box does not keep
    let reach = |layout: &LayoutBox| {
        let flow = f32::NEG_INFINITY;
        raw_scroll_extent(layout, padding, contains_absolute, flow, layout.from_right)
    };
    let [was, now] = [reach(last), reach(layout)];
    if was == now {
        return true;
    }
    let port = scrollbar_metrics(last).scrollport;
    let floor = match scrolls {
        true => port,
        false => last.rect,
    };
    let floor = Size {
        width: floor.width,
        height: floor.height,
    };
    let [was, now] = [(last, was), (&*layout, now)]
        .map(|(layout, reach)| scroll_content_from_raw(layout, reach, floor));
    let known = last.scroll_content;
    let same = |one: f32, other: f32| (one - other).abs() <= 0.01;
    let flows = !layout.text.is_empty()
        || scrolls && (layout.children.iter()).any(|child| child.is_self_collapsing());
    let height = if !flows && !same(was.height, known.height) || !same(was.width, known.width) {
        return false;
    } else if !flows || now.height >= known.height {
        now.height
    } else if was.height < known.height - 0.01 {
        known.height
    } else {
        return false;
    };
    let content = Size {
        width: now.width,
        height,
    };
    if content == known {
        return true;
    }
    let snaps = |snap: &ScrollSnapBox| snap.snap_type.axis != crate::css::ScrollSnapAxis::None;
    if scrolls
        && (layout.scroll_offset != (0.0, 0.0) || layout.scroll_snap.as_deref().is_some_and(snaps))
    {
        return false;
    }
    layout.scroll_content = content;
    scrollbar_metrics(layout).scrollport == port
}

fn is_scroller(layout: &LayoutBox) -> bool {
    matches!(layout.overflow, Overflow::Auto | Overflow::Hidden) || layout.is_document()
}

// says where a patched layout differs from one worked out from nothing
#[cfg(any(test, feature = "recheck"))]
pub(crate) fn assert_patched(patched: &LayoutDocument, fresh: &LayoutDocument) {
    fn close(one: f32, other: f32) -> bool {
        (one - other).abs() <= 0.05 || one == other
    }
    fn alike(one: Rect, other: Rect) -> bool {
        close(one.x, other.x)
            && close(one.y, other.y)
            && close(one.width, other.width)
            && close(one.height, other.height)
    }
    let (patched, fresh) = (patched.box_index(), fresh.box_index());
    assert_eq!(
        patched.len(),
        fresh.len(),
        "a patched layout has other boxes"
    );
    for (node, fresh) in &fresh {
        let patched = &patched[node];
        assert_eq!(patched.len(), fresh.len(), "{node:?} has other boxes");
        for (patched, fresh) in patched.iter().zip(fresh) {
            assert!(
                alike(patched.rect, fresh.rect)
                    && alike(patched.client, fresh.client)
                    && alike(patched.scrollport, fresh.scrollport)
                    && close(patched.scroll_size.width, fresh.scroll_size.width)
                    && close(patched.scroll_size.height, fresh.scroll_size.height)
                    && patched.moved == fresh.moved
                    && patched.contains_absolute == fresh.contains_absolute,
                "{node:?} stands elsewhere once patched: {patched:#?} and not {fresh:#?}"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::css::random_pages::{Dice, page};
    use crate::navigation::Browser;

    const STYLE: &str = "<style>
        @keyframes turn { to { transform: rotate(360deg) } }
        @keyframes slide { from { transform: translate(-30px, 4px) } to { transform: translate(90px, -9px) } }
        @keyframes away { to { transform: translateX(-140%) } }
        @keyframes swell { to { transform: scale(1.7) } }
        @keyframes shift { to { translate: 40px 12px } }
        @keyframes spin { to { rotate: 1turn; scale: .4 } }
        @keyframes fade { to { opacity: .2 } }
        @keyframes both { to { transform: translate3d(0, 60px, 0); opacity: .5 } }
        @keyframes tint { to { background-color: red } }
        b { display: inline-block; width: 40px; height: 12px }
        .gleam::before { content: ''; position: absolute; width: 60%; height: 9px;
            animation: away 800ms linear infinite }
        .gleam::after { content: 'x'; display: block; animation: fade 700ms linear infinite }
        svg { width: 30px; height: 30px }
    </style>";

    fn styles(dice: &mut Dice) -> String {
        let mut style = String::new();
        let mut maybe = |odds: usize, dice: &mut Dice, from: &[&str]| {
            if dice.below(odds) == 0 {
                style.push_str(dice.pick(from));
                style.push(';');
            }
        };
        maybe(
            3,
            dice,
            &[
                "position: relative",
                "position: relative; left: 7px; top: 3px",
                "position: absolute; left: 20px",
                "position: absolute; right: 5px; bottom: 9px",
                "position: fixed; top: 3px; left: 4px",
                "position: fixed",
                "position: sticky; top: 0",
            ],
        );
        maybe(
            3,
            dice,
            &[
                "overflow: hidden",
                "overflow: auto",
                "overflow: hidden; height: 25px",
                "overflow: auto; height: 30px; width: 80px",
                "overflow: clip",
            ],
        );
        maybe(
            3,
            dice,
            &["padding: 5px", "padding: 2px 9px", "border: 3px solid"],
        );
        maybe(5, dice, &["width: 70px", "width: 40%", "height: 20px"]);
        maybe(
            9,
            dice,
            &["direction: rtl", "display: flex", "perspective: 90px"],
        );
        maybe(
            9,
            dice,
            &["transform: rotate(9deg)", "margin: 6px 0", "float: left"],
        );
        let kinds = [
            "turn", "slide", "away", "swell", "shift", "spin", "fade", "both", "tint",
        ];
        if dice.below(7) == 0 {
            let (kind, time) = (dice.pick(&kinds), 300 + dice.below(900));
            style.push_str(&format!(
                "animation: {kind} {time}ms linear infinite alternate;"
            ));
        }
        style
    }

    fn markup(dice: &mut Dice, depth: usize) -> String {
        let style = format!(
            "{}' class='{}",
            styles(dice),
            dice.pick(&["", "", "", "", "", "gleam"])
        );
        match dice.below(if depth == 0 { 3 } else { 9 }) {
            0 => "some text ".to_string(),
            1 => format!("<b style='{style}'></b>"),
            2 => {
                let turn = match dice.below(4) {
                    0 => "style='animation: turn 700ms linear infinite'",
                    _ => "",
                };
                format!(
                    "<svg style='{style}' viewBox='0 0 9 9'><g {turn}><rect width=5 height=4 /></g></svg>"
                )
            }
            _ => {
                let inner: String = (0..1 + dice.below(3))
                    .map(|_| markup(dice, depth - 1))
                    .collect();
                format!("<div style='{style}'>{inner}</div>")
            }
        }
    }

    // a write that moves nothing and has the next layout made from the document again
    const AGAIN: &str = "document.body.append(spare); spare.remove()";

    fn patched_in() -> u64 {
        let phases = crate::profile::phases();
        let patched = phases
            .iter()
            .find(|phase| phase.0 == "motion: patched into the last layout");
        patched.map_or(0, |phase| phase.3)
    }

    #[test]
    fn motion_patched_into_a_layout_draws_what_a_new_one_would() {
        let viewport = Size {
            width: 320.0,
            height: 240.0,
        };
        let seeds = std::env::var("CERI_SEEDS").map_or(40, |n| n.parse().unwrap());
        let first = std::env::var("CERI_SEED").map_or(1, |n| n.parse().unwrap());
        crate::profile::enable(true);
        let mut frames = 0;
        for seed in first..first + seeds {
            let mut dice = Dice(0x9e37_79b9_7f4a_7c15_u64.wrapping_mul(seed));
            let body: String = (0..3).map(|_| markup(&mut dice, 2)).collect();
            let mut browser = page(&format!("{STYLE}{body}"));
            browser.set_viewport(viewport, 1.0);
            browser
                .evaluate_script("var spare = document.createElement('p')")
                .unwrap();
            let layout = |browser: &Browser| browser.measured_layout().unwrap();
            browser.layout(viewport).unwrap();
            for _ in 0..12 {
                browser.advance_time(9 + dice.below(60) as u64).unwrap();
                browser.sample_transitions(viewport).unwrap();
                let (read, frame) = (layout(&browser), browser.layout(viewport).unwrap());
                browser.evaluate_script(AGAIN).unwrap();
                let fresh = layout(&browser);
                let checked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    assert_patched(&read, &fresh);
                    assert_patched(&frame, &fresh);
                }));
                assert!(checked.is_ok(), "seed {seed}: {body}");
                frames += 2;
            }
        }
        let patched = patched_in();
        crate::profile::enable(false);
        // some pages hold still, and some of the motion takes a layout
        assert!(
            patched * 12 > frames,
            "only {patched} of {frames} were patched"
        );
    }
}
