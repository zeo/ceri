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
    state: &'a StyleState,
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

    // whether these are the styles of the motion under the state, with nothing written since
    fn shows(
        &self,
        document: &Document,
        stylesheet: &Stylesheet,
        state: &StyleState,
        motion: &Motion,
    ) -> bool {
        self.since == (stylesheet.last_check(), document.change_stamp())
            && self.lineage == stylesheet.lineage()
            && self.faces == crate::font::active_fonts().web_face_changes()
            && *self.state == *state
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
    // the frame a motion starts with is often refused and the next one is not
    REFUSED.set(match patched {
        Some(_) => (0, 0),
        None if refused == this => (this, NOT_TRIED),
        None => (this, 0),
    });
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
        root_font_size: next_state.font_sizes.initial(),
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
        Some(known) if known.shows(document, stylesheet, last_state, motion) => known,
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
        let above = std::iter::once(layout.node).chain(document.ancestors(layout.node));
        let _containers = crate::css::push_container_env_from_map(above, &state.container_sizes);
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
        state,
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
            if self.motion.moves && !settle_reach(last, layout, self.state) {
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
    let insets = background_insets(layout);
    let backgrounds = styles.map(|style| backgrounds_inset(style, insets.as_ref()));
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
        // the perspective around it reaches what it holds only while it is not flattened
        && layout.preserve_3d == preserves_3d(next, next.opacity)
        && layout.tag != "table"
        && !layout.anchoring.under_cells()
        && !layout.children.iter().any(|child| child.tag == "::text")
    {
        layout.opacity = next.opacity;
        layout.creates_stacking_context = creates_stacking_context(next) || next.opacity < 1.0;
        true
    } else {
        false
    };
    // a column that shows nothing has no areas of cells to paint behind
    let shows = |style: &Style| style.background.alpha > 0 || !style.layers().is_empty();
    let areas_stand = !layout.anchoring.under_cells()
        || !layout.children.is_empty()
        || shows(last)
        || !shows(next);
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
        && areas_stand
        && swap(&mut layout.background, styles.map(|style| style.background))
        && swap(&mut layout.backgrounds, backgrounds)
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
        || layout.anchoring.under_cells()
        || layout.has_motion_path
        || layout.position == Position::Sticky
        || last.has_transform() != next.has_transform()
        || passes_containing_block(last) != passes_containing_block(next)
        || passes_fixed(last) != passes_fixed(next)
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
fn settle_reach(last: &LayoutBox, layout: &mut LayoutBox, state: &StyleState) -> bool {
    let scrolls = is_scroller(layout);
    let padding = match content_of(layout) {
        _ if layout.is_document() => ResolvedEdges::default(),
        Some((padding, _)) => padding,
        // only a scroller and lines of text have any use for it
        None if !scrolls && layout.text.is_empty() => ResolvedEdges::default(),
        None => return false,
    };
    if scrolls && !follow_snap_targets(last, layout, state) {
        return false;
    }
    // before it is scrolled, and without the height of the flow, which the box does not keep
    let reach = |layout: &LayoutBox| {
        let flow = f32::NEG_INFINITY;
        let (far, bottom) =
            raw_scroll_extent(layout, padding, Holds::of(layout), flow, layout.from_right);
        (
            far + layout.scroll_offset.0,
            bottom + layout.scroll_offset.1,
        )
    };
    let [was, now] = [reach(last), reach(layout)];
    if was == now {
        return true;
    }
    // how far a sticky box goes depends on the reach
    if scrolls && layout.children.iter().any(|child| holds_sticky(child)) {
        return false;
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
    // it may have been asked to scroll further than it could until now
    let requested = state.scroll_offsets.get(&layout.node).copied();
    let scrolled = [layout.scroll_offset, requested.unwrap_or_default()] != [(0.0, 0.0); 2];
    if scrolls && (scrolled || layout.scroll_snap.as_deref().is_some_and(snaps)) {
        return false;
    }
    layout.scroll_content = content;
    scrollbar_metrics(layout).scrollport == port
}

// moves the places a scroller snaps to along with the boxes, or says that it would scroll
fn follow_snap_targets(last: &LayoutBox, layout: &mut LayoutBox, state: &StyleState) -> bool {
    let span = scroll_span(layout);
    // as they stand before the scroll offset moves them
    let targets = |layout: &LayoutBox| {
        let ((x, y), offset) = (layout.child_shift, layout.scroll_offset);
        snap_targets(layout, (x + offset.0, y + offset.1), span)
    };
    let (Some((_, was)), Some((_, now))) = (targets(last), targets(layout)) else {
        return true;
    };
    if was == now {
        return true;
    }
    let Some(snap) = &mut layout.scroll_snap else {
        return false;
    };
    if [&was, &now]
        .iter()
        .any(|found| found.len() != snap.targets.len())
    {
        return false;
    }
    for (target, (was, now)) in snap.targets.iter_mut().zip(was.iter().zip(&now)) {
        if was != now {
            // a scroller moved by one around it keeps the areas from before
            let area = translate_rect(
                target.area,
                (now.area.x - was.area.x, now.area.y - was.area.y),
            );
            *target = SnapTargetPoint { area, ..*now };
        }
    }
    let requested = state.scroll_offsets.get(&layout.node).copied();
    let settled = settle_container_scroll_snap(layout, requested.unwrap_or_default(), span, None);
    let stays = |(x, y): (f32, f32)| {
        (x - layout.scroll_offset.0).abs() <= 0.01 && (y - layout.scroll_offset.1).abs() <= 0.01
    };
    stays(settled) && retained_snap(last, layout, state).is_none_or(|(_, offset)| stays(offset))
}

fn is_scroller(layout: &LayoutBox) -> bool {
    matches!(layout.overflow, Overflow::Auto | Overflow::Hidden) || layout.is_document()
}

// says where a patched layout differs from one worked out from nothing
#[cfg(any(test, feature = "recheck"))]
pub(crate) fn assert_patched(patched: &LayoutDocument, fresh: &LayoutDocument) {
    fn near(one: (f32, f32), other: (f32, f32)) -> bool {
        close(one.0, other.0) && close(one.1, other.1)
    }
    fn painted_alike(patched: &LayoutBox, fresh: &LayoutBox) {
        let drawn = |layout: &LayoutBox| layout.transform.as_deref().map(|matrix| matrix.0);
        let turned = match (drawn(patched), drawn(fresh)) {
            (Some(one), Some(other)) => one.iter().zip(&other).all(|(&a, &b)| close(a, b)),
            (one, other) => one == other,
        };
        let targets = |layout: &LayoutBox| {
            let snap = layout.scroll_snap.as_deref();
            snap.map_or_else(Vec::new, |snap| snap.targets.clone())
        };
        let [snaps, others] = [patched, fresh].map(targets);
        let snapped = snaps.len() == others.len()
            && snaps.iter().zip(&others).all(|(one, other)| {
                let at =
                    |target: &SnapTargetPoint| (target.x.unwrap_or(-1.0), target.y.unwrap_or(-1.0));
                one.node == other.node && near(at(one), at(other))
            });
        let differs = [
            ("background", patched.background == fresh.background),
            ("layers", patched.backgrounds == fresh.backgrounds),
            ("shadows", patched.shadows == fresh.shadows),
            ("border", patched.border == fresh.border),
            ("outline", patched.outline == fresh.outline),
            ("opacity", patched.opacity == fresh.opacity),
            ("transform", turned),
            ("offset", near(patched.visual_offset, fresh.visual_offset)),
            ("text layer", patched.text_layer == fresh.text_layer),
            ("space", patched.preserve_3d == fresh.preserve_3d),
            (
                "stacking",
                patched.creates_stacking_context == fresh.creates_stacking_context,
            ),
            (
                "stacking inside",
                patched.has_stacking_descendant == fresh.has_stacking_descendant,
            ),
            ("scroll", near(patched.scroll_offset, fresh.scroll_offset)),
            ("snap targets", snapped),
            ("drawing", patched.svg == fresh.svg),
            (
                "children",
                patched.children.len() == fresh.children.len() || blank_column(patched, fresh),
            ),
        ];
        let seen = |layout: &LayoutBox| {
            let shadows = layout.shadows.clone();
            (
                layout.opacity,
                layout.background,
                shadows,
                layout.scroll_offset,
            )
        };
        for (what, same) in differs {
            assert!(
                same,
                "the {what} of {} {:?} went stale: {:?} and not {:?}",
                fresh.tag,
                fresh.node,
                seen(patched),
                seen(fresh)
            );
        }
        for (patched, fresh) in patched.children.iter().zip(&fresh.children) {
            painted_alike(patched, fresh);
        }
    }
    painted_alike(&patched.root, &fresh.root);
    assert_placed(patched, fresh);
}

// a column that has faded out keeps the areas of its cells, which then paint nothing
#[cfg(any(test, feature = "recheck"))]
fn blank_column(patched: &LayoutBox, fresh: &LayoutBox) -> bool {
    let blank = |layout: &LayoutBox| layout.background.alpha == 0 && layout.backgrounds.is_empty();
    patched.anchoring.under_cells() && blank(patched) && blank(fresh)
}

#[cfg(any(test, feature = "recheck"))]
fn close(one: f32, other: f32) -> bool {
    (one - other).abs() <= 0.05 || one == other
}

// the same for where the boxes are alone, which is all that a script reads
#[cfg(any(test, feature = "recheck"))]
fn assert_placed(patched: &LayoutDocument, fresh: &LayoutDocument) {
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
                    && patched.contains_absolute == fresh.contains_absolute
                    && patched.contains_fixed == fresh.contains_fixed,
                "{node:?} stands elsewhere once patched: {patched:#?} and not {fresh:#?}"
            );
        }
    }
}

// the same for what a frame shows, where a script that reads sizes takes a layout as it was
// painted before
#[cfg(any(test, feature = "recheck"))]
pub(crate) fn assert_painted(patched: &LayoutBox, fresh: &LayoutBox) {
    assert!(
        patched.backgrounds == fresh.backgrounds,
        "{:?} has another background once patched: {:#?} and not {:#?}",
        fresh.node,
        patched.backgrounds,
        fresh.backgrounds
    );
    for (patched, fresh) in patched.children.iter().zip(&fresh.children) {
        assert_painted(patched, fresh);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::css::random_pages::{Dice, page};
    use crate::navigation::Browser;

    // without scrollbars: with one a page may fit and without it not, and is right either way
    const STYLE: &str = "<style>
        * { scrollbar-width: none }
        @keyframes turn { to { transform: rotate(360deg) } }
        @keyframes slide { from { transform: translate(-30px, 4px) } to { transform: translate(90px, -9px) } }
        @keyframes away { to { transform: translateX(-140%) } }
        @keyframes swell { to { transform: scale(1.7) } }
        @keyframes shift { to { translate: 40px 12px } }
        @keyframes spin { to { rotate: 1turn; scale: .4 } }
        @keyframes fade { to { opacity: .2 } }
        @keyframes both { to { transform: translate3d(0, 60px, 0); opacity: .5 } }
        @keyframes tint { to { background-color: red } }
        @keyframes shimmer { from { background-position: 100% 0 } to { background-position: -40% 7px } }
        @keyframes across { to { background-position-x: 3em } }
        @keyframes grow { from { background-size: 20% 4px } to { background-size: 90% 2em } }
        b { display: inline-block; width: 40px; height: 12px }
        .gleam::before { content: ''; position: absolute; width: 60%; height: 9px;
            animation: away 800ms linear infinite }
        .gleam::after { content: 'x'; display: block; animation: fade 700ms linear infinite }
        .heir::before { content: ''; display: block; height: 5px; background: inherit; opacity: inherit }
        .heir::after { content: ''; position: absolute; width: 9px; height: 5px; border: inherit;
            box-shadow: inherit; transform: inherit }
        svg { width: 30px; height: 30px }
        @keyframes glow { from { box-shadow: 0 0 red; border-color: red }
            to { box-shadow: 1px 2px 3px blue; border-color: blue } }
        @keyframes appear { from { opacity: 0 } to { opacity: 1 } }
        @keyframes jump { 0% { transform: translateX(10px) }
            50%, 100% { transform: translateX(70px) } }
        text { font-size: 10cqw }
        .turning { animation: turn 700ms linear infinite }
        td { padding: 3px }
    </style>
    <svg style='width: 0; height: 0'><symbol id=shared viewBox='0 0 9 9'>
        <g class=turning><rect width=5 height=4 /></g></symbol></svg>";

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
            "turn", "slide", "away", "swell", "shift", "spin", "fade", "both", "tint", "shimmer",
            "across", "grow",
        ];
        if dice.below(7) == 0 {
            let (kind, time) = (dice.pick(&kinds), 300 + dice.below(900));
            style.push_str(&format!(
                "animation: {kind} {time}ms linear infinite alternate;"
            ));
            if matches!(kind, "shimmer" | "across" | "grow") {
                style.push_str("background-image: linear-gradient(90deg, red, blue);");
                style.push_str(dice.pick(&[
                    "",
                    "background-size: 200% 100%;",
                    "background-size: cover;",
                    "background-size: contain;",
                    "background-clip: text;",
                    "background-clip: content-box;",
                    "background-origin: content-box;",
                ]));
            }
        }
        style + &more_styles(dice)
    }

    fn more_styles(dice: &mut Dice) -> String {
        let mut style = String::new();
        let mut maybe = |odds: usize, dice: &mut Dice, from: &[&str]| {
            if dice.below(odds) == 0 {
                style.push_str(dice.pick(from));
                style.push(';');
            }
        };
        maybe(
            7,
            dice,
            &[
                "background-color: inherit",
                "background: inherit; transform: inherit",
                "opacity: inherit",
                "border: inherit",
                "border: 2px solid; border-color: inherit; box-shadow: inherit",
            ],
        );
        maybe(
            9,
            dice,
            &[
                "overflow: auto; width: 80px; height: 30px; scroll-snap-type: both mandatory",
                "overflow: auto; width: 60px; height: 40px; scroll-snap-type: x proximity",
                "overflow: hidden; height: 30px; scroll-snap-type: y mandatory",
            ],
        );
        maybe(
            4,
            dice,
            &["scroll-snap-align: start", "scroll-snap-align: center end"],
        );
        maybe(
            9,
            dice,
            &[
                "container-type: inline-size; width: 90px",
                "transform-style: preserve-3d",
                "transform-style: preserve-3d; perspective: 70px",
            ],
        );
        if dice.below(9) == 0 {
            style.push_str(&animation(dice));
        }
        style
    }

    fn animation(dice: &mut Dice) -> String {
        let kinds = ["tint", "glow", "appear", "jump", "slide", "turn"];
        let (kind, time) = (dice.pick(&kinds), 300 + dice.below(900));
        let pace = match kind {
            "jump" => "steps(1)",
            _ => "linear",
        };
        let times = dice.pick(&["infinite alternate", "infinite alternate", "both"]);
        format!("animation: {kind} {time}ms {pace} {times};")
    }

    fn markup(dice: &mut Dice, depth: usize) -> String {
        let style = format!(
            "{}' class='{}",
            styles(dice),
            dice.pick(&["", "", "", "", "", "gleam", "heir"])
        );
        match dice.below(if depth == 0 { 5 } else { 12 }) {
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
            3 => format!("<svg style='{style}'><use href='#shared' /></svg>"),
            4 => {
                let turn = dice.pick(&["", "class=turning"]);
                format!(
                    "<svg style='{style}'><text y=9>hi</text><rect {turn} width=9 height=3 /></svg>"
                )
            }
            5 => {
                let columns: String = (0..2)
                    .map(|_| match dice.below(3) {
                        0 => "<col>".to_string(),
                        _ => format!("<col style='{}'>", animation(dice)),
                    })
                    .collect();
                format!(
                    "<table style='{style}'><colgroup>{columns}</colgroup><tr><td>a<td>b</table>"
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

    // turns the motion of one element around
    fn turn_around(at: usize) -> String {
        format!(
            "{{ const all = document.querySelectorAll('[style*=animation]');
            const style = all.length && all[{at} % all.length].style;
            if (style) style.animationDirection =
                style.animationDirection == 'reverse' ? 'alternate' : 'reverse' }}"
        )
    }

    // the page once its clock has run on, with nothing written meanwhile
    fn after(body: &str, steps: &[u64]) -> Browser {
        let mut browser = page(body);
        browser
            .evaluate_script("var spare = document.createElement('p')")
            .unwrap();
        browser.layout(WINDOW).unwrap();
        // the motion starts with the first of the frames
        go_on(&mut browser, 0);
        for &step in steps {
            go_on(&mut browser, step);
        }
        browser
    }

    fn patches(browser: &mut Browser, step: u64) -> bool {
        crate::profile::enable(true);
        let before = patched_in();
        go_on(browser, step);
        let patched = patched_in();
        crate::profile::enable(false);
        patched > before
    }

    fn go_on(browser: &mut Browser, step: u64) {
        browser.advance_time(step).unwrap();
        browser.sample_transitions(WINDOW).unwrap();
        browser.layout(WINDOW).unwrap();
    }

    fn assert_stands(browser: &mut Browser) {
        let frame = browser.layout(WINDOW).unwrap();
        browser.evaluate_script(AGAIN).unwrap();
        assert_patched(&frame, &browser.layout(WINDOW).unwrap());
    }

    const WINDOW: Size = Size {
        width: 800.0,
        height: 600.0,
    };

    #[test]
    fn every_drawing_of_a_shared_element_moves() {
        let drawn = "<svg width=30 height=30><use href='#sp' /></svg>";
        let page = format!(
            "<style>@keyframes s {{ to {{ transform: rotate(360deg) }} }}
            .r {{ animation: s 1s linear infinite }}</style>
            <svg width=0 height=0><symbol id=sp viewBox='0 0 9 9'>
            <g class=r><rect width=5 height=4 /></g></symbol></svg>{drawn}{drawn}"
        );
        assert_stands(&mut after(&page, &[100, 150]));
    }

    #[test]
    fn what_inherits_a_moving_value_moves_with_it() {
        let page = "<style>
            @keyframes p { from { background-color: red } to { background-color: blue } }
            #a { animation: p 2s linear infinite alternate; padding: 20px }
            #b, #c { background-color: inherit; height: 20px; width: 50px }
            #a::before { content: ''; display: block; height: 9px; background: inherit }
            </style><div id=a><div id=b><div id=c></div></div></div>";
        assert_stands(&mut after(page, &[200, 300]));
        // the second looks like the first until it moves
        let page = "<style>@keyframes p { to { background-color: red } }
            #b { animation: p 1s linear infinite alternate }
            div::before { content: ''; display: block; height: 9px; background: inherit }
            </style><div></div><div id=b></div>";
        assert_stands(&mut after(page, &[40, 90]));
        // a property that stands still leaves the motion to be patched
        let page = "<style>* { box-sizing: inherit; border-radius: inherit }
            @keyframes p { to { transform: rotate(1turn) } }
            #a { animation: p 2s linear infinite; width: 20px }</style>
            <div id=a><p>text</p></div><p>more</p><p>text</p>";
        assert!(patches(&mut after(page, &[200]), 100));
    }

    #[test]
    fn a_scroller_snaps_to_where_a_slide_has_come() {
        let page = "<style>
            @keyframes i { from { transform: translateX(60px) } to { transform: translateX(20px) } }
            #s { display: flex; overflow-x: auto; width: 200px; scroll-snap-type: x mandatory }
            #s > div { flex: 0 0 200px; height: 50px; scroll-snap-align: start }
            #m { animation: i .5s linear both }</style>
            <div id=s><div></div><div id=m></div><div></div><div></div></div>";
        let mut browser = after(page, &[200, 200, 200, 200]);
        assert_stands(&mut browser);
        let mut browser = after(page, &[200, 200, 200, 200]);
        browser.evaluate_script("s.scrollLeft = 205").unwrap();
        browser.layout(WINDOW).unwrap();
        assert_eq!(browser.evaluate_script("s.scrollLeft").unwrap(), "220");
    }

    #[test]
    fn a_scrollbar_comes_and_goes_with_what_moves() {
        let page = "<style>@keyframes s { to { transform: translateY(400px) } }
            #s { overflow: auto; width: 200px; height: 100px } #s > div { height: 50px }
            #m { animation: s 1s linear both; height: 20px }</style>
            <div id=s><div id=m></div><div></div></div>";
        let mut browser = after(page, &[40]);
        let read = "document.querySelector('#s > div').offsetWidth";
        assert_eq!(browser.evaluate_script(read).unwrap(), "200");
        go_on(&mut browser, 400);
        assert_eq!(browser.evaluate_script(read).unwrap(), "185");
        assert_stands(&mut browser);
    }

    #[test]
    fn a_drawing_keeps_the_units_of_its_container_as_it_moves() {
        let page = "<style>@keyframes s { to { transform: rotate(360deg) } }
            #c { container-type: inline-size; width: 200px } text { font-size: 10cqw }
            #r { animation: s 1s linear infinite }</style>
            <div id=c><svg width=200 height=100><text y=50>hi</text>
            <rect id=r width=9 height=9 /></svg></div>";
        assert_stands(&mut after(page, &[100, 150]));
    }

    #[test]
    fn a_box_in_space_takes_the_perspective_once_it_has_faded_in() {
        let page = "<style>@keyframes f { from { opacity: 0 } to { opacity: 1 } }
            #scene { perspective: 300px }
            #cube { transform-style: preserve-3d; width: 100px; height: 100px;
                animation: f .5s linear }
            #face { width: 100px; height: 100px; background: red; transform: rotateY(50deg) }
            </style><div id=scene><div id=cube><div id=face></div></div></div>";
        assert_stands(&mut after(page, &[200, 200, 200]));
    }

    #[test]
    fn a_write_right_after_a_patch_counts_in_the_next() {
        let page = "<style>
            @keyframes b { 0% { transform: translateX(10px) }
                50%, 100% { transform: translateX(100px) } }
            #x { width: 9px; height: 9px; animation: b 1s steps(1) infinite }</style>
            <div id=x></div>";
        let mut browser = after(page, &[100]);
        browser.advance_time(410).unwrap();
        let read = "x.getBoundingClientRect().x";
        assert_eq!(browser.evaluate_script(read).unwrap(), "100");
        browser
            .evaluate_script("x.style.animationDirection = 'reverse'")
            .unwrap();
        browser.layout(WINDOW).unwrap();
        assert_eq!(browser.evaluate_script(read).unwrap(), "10");
        go_on(&mut browser, 500);
        assert_eq!(browser.evaluate_script(read).unwrap(), "100");
    }

    #[test]
    fn a_column_that_fades_in_shows_behind_its_cells() {
        let page = "<style>
            @keyframes t { from { background-color: transparent } to { background-color: red } }
            col { animation: t 1s linear infinite alternate }</style>
            <table><colgroup><col></colgroup><tr><td>a</td></tr></table>";
        assert_stands(&mut after(page, &[200, 200]));
    }

    fn patched_in() -> u64 {
        let phases = crate::profile::phases();
        let patched = phases
            .iter()
            .find(|phase| phase.0 == "motion: patched into the last layout");
        patched.map_or(0, |phase| phase.3)
    }

    #[test]
    fn a_background_that_slides_or_grows_takes_no_layout() {
        let viewport = Size {
            width: 320.0,
            height: 240.0,
        };
        for kind in ["shimmer", "across", "grow"] {
            for sized in ["200% 100%", "cover", "contain", "50% 50% content-box"] {
                let mut browser = page(&format!(
                    "{STYLE}<div style='padding: 9px; height: 20px; animation: {kind} 900ms linear infinite;
                     background: linear-gradient(red, blue) 0 0 / {sized}'>text</div>"
                ));
                browser.set_viewport(viewport, 1.0);
                browser
                    .evaluate_script("var spare = document.createElement('p')")
                    .unwrap();
                // the first frame notes when the animation began
                let mut frame = |time| {
                    browser.advance_time(time).unwrap();
                    browser.sample_transitions(viewport).unwrap();
                    browser.layout(viewport).unwrap()
                };
                frame(0);
                frame(16);
                crate::profile::enable(true);
                let before = patched_in();
                let frame = frame(200);
                let patched = patched_in() - before;
                crate::profile::enable(false);
                assert_eq!(patched, 1, "{kind} over {sized}");
                browser.evaluate_script(AGAIN).unwrap();
                let fresh = browser.measured_layout().unwrap();
                assert_patched(&frame, &fresh);
                assert_painted(&frame.root, &fresh.root);
            }
        }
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
                .evaluate_script(
                    "var spare = document.createElement('p');
                    for (const node of document.querySelectorAll('div')) node.scrollTo(25, 15)",
                )
                .unwrap();
            let layout = |browser: &Browser| browser.measured_layout().unwrap();
            browser.layout(viewport).unwrap();
            for _ in 0..12 {
                browser.advance_time(9 + dice.below(60) as u64).unwrap();
                browser.sample_transitions(viewport).unwrap();
                let before = patched_in();
                let (read, frame) = (layout(&browser), browser.layout(viewport).unwrap());
                frames += 2;
                match dice.below(6) {
                    0 | 1 => continue,
                    2 => {
                        browser
                            .evaluate_script(&turn_around(dice.below(64)))
                            .unwrap();
                        browser.layout(viewport).unwrap();
                        continue;
                    }
                    // two layouts can differ in where they were scrolled before
                    _ if patched_in() == before => continue,
                    _ => {}
                }
                browser.evaluate_script(AGAIN).unwrap();
                let fresh = layout(&browser);
                let checked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    assert_patched(&frame, &fresh);
                    assert_placed(&read, &fresh);
                    assert_painted(&frame.root, &fresh.root);
                }));
                assert!(checked.is_ok(), "seed {seed}: {body}");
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
