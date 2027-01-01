// boxes that stay where they are while the page goes by beneath them. they are painted on a clear
// sheet of their own, which a graphics card lays over the page, so that neither has to be
// painted again for each step of the way

use super::*;
use std::sync::Arc;

// a box by its element and its tag, as a generated box goes by the element it belongs to
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Name(crate::dom::NodeId, Box<str>);

impl Name {
    pub(super) fn of(layout_box: &LayoutBox) -> Self {
        Self(layout_box.node, layout_box.tag.as_str().into())
    }

    pub(super) fn is_of(&self, layout_box: &LayoutBox) -> bool {
        self.0 == layout_box.node && *self.1 == *layout_box.tag
    }
}

// a box on the sheet, and the part of the view it can be seen in
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Raised {
    name: Name,
    within: Rect,
}

fn holds(raised: &[Raised], layout_box: &LayoutBox) -> bool {
    raised.iter().any(|raised| raised.name.is_of(layout_box))
}

pub(super) fn find<'a>(raised: &'a [Raised], name: &Name) -> Option<&'a Raised> {
    raised.iter().find(|raised| raised.name == *name)
}

// what of its document a canvas shows. the page's own scrollbars are over everything else, and
// so go with the boxes on the sheet
#[derive(Clone, Debug, Default)]
pub(super) enum Shows {
    #[default]
    All,
    Without(Arc<[Raised]>),
    Only(Arc<[Raised]>),
}

impl Canvas {
    // what has to be laid over the picture for all of the page to be seen
    pub fn sheet(&self) -> Option<&Canvas> {
        self.sheet.as_deref()
    }

    // the boxes that are on the sheet
    pub(crate) fn raised(&self) -> &[Raised] {
        match &self.shows {
            Shows::Without(raised) => raised,
            Shows::All | Shows::Only(_) => &[],
        }
    }

    pub(super) fn leaves_out(&self, layout_box: &LayoutBox) -> bool {
        holds(self.raised(), layout_box)
    }

    pub(super) fn leaves_out_bars_of(&self, layout_box: &LayoutBox) -> bool {
        matches!(self.shows, Shows::Without(_)) && layout_box.is_document()
    }

    pub(super) fn is_sheet(&self) -> bool {
        matches!(self.shows, Shows::Only(_))
    }

    // has these boxes on a sheet and no others. both canvases are painted again wherever one of
    // them comes or goes
    pub(crate) fn raise(&mut self, raised: Vec<Raised>) {
        if raised.is_empty() {
            (self.shows, self.sheet) = (Shows::All, None);
            return;
        }
        let raised: Arc<[Raised]> = raised.into();
        let clear = || Self {
            revision: Revision::default(),
            ..Self::device(self.width, self.height, self.scale, Color::transparent())
        };
        let mut sheet = self.sheet.take().unwrap_or_else(|| Box::new(clear()));
        sheet.shows = Shows::Only(raised.clone());
        (self.shows, self.sheet) = (Shows::Without(raised), Some(sheet));
    }

    // the picture with what is laid over it
    pub fn flattened(&self) -> Self {
        let mut pixels = self.pixels.clone();
        if let Some(sheet) = &self.sheet {
            let over = sheet.pixels.as_chunks::<4>().0;
            crate::blend::lay_over(pixels.as_chunks_mut::<4>().0, over, 256);
        }
        Self {
            pixels,
            masks: Vec::new(),
            revision: Revision {
                id: next_revision(),
                ..Default::default()
            },
            planes: self.planes.clone(),
            shows: Shows::All,
            sheet: None,
            ..*self
        }
    }
}

// a box that was looked for, and whether text in it is smoothed in gray whatever is under it
struct Found<'a> {
    entry: StackingContextEntry<'a>,
    gray: bool,
}

// what else of the page is painted after a box
struct Above<'a> {
    layout_box: &'a LayoutBox,
    around: Around,
    clip: Option<Rect>,
}

struct Search<'a, 'n> {
    wanted: &'n dyn Fn(&LayoutBox) -> bool,
    scale: f32,
    // whether only boxes that nothing else is over will do
    clear_only: bool,
    // the boxes that hold one of those looked for
    ways: HashSet<*const LayoutBox>,
    above: Vec<Above<'a>>,
    // from the top down
    found: Vec<Found<'a>>,
}

impl<'a> Search<'a, '_> {
    fn mark_ways(&mut self, layout_box: &'a LayoutBox) -> bool {
        let mut leads = false;
        if layout_box.has_stacking_descendant {
            for child in &layout_box.children {
                leads |= self.mark_ways(child);
            }
        }
        if leads {
            self.ways.insert(layout_box);
        }
        leads || (self.wanted)(layout_box)
    }

    fn look_in(&mut self, context: &'a LayoutBox, around: Around, clip: Rect, gray: bool) {
        if !leaves_as_they_are(context) {
            return;
        }
        let gray = gray
            || scrolls_in_own_layer(self.scale, context)
            || floats_in_own_layer(self.scale, context);
        let mut entries = stacking_context_entries(context, Some(clip), around);
        order_for_paint(context, &mut entries);
        let outside = self.above.len();
        for entry in entries.into_iter().rev() {
            // all that is under the context's own content is under the rest as well
            if entry.z_index < 0 {
                continue;
            }
            let layout_box = entry.layout;
            let gray = gray
                || entry.grayscale_text
                || (entry.clippers.iter())
                    .any(|&(clipper, _)| scrolls_in_own_layer(self.scale, clipper));
            let (around, clip) = (entry.ancestor_offset, entry.clip);
            if (self.wanted)(layout_box) {
                if !self.clear_only || self.is_clear(&entry, gray) {
                    self.found.push(Found { entry, gray });
                    continue;
                }
            } else if layout_box.creates_stacking_context
                && self.ways.contains(&std::ptr::from_ref(layout_box))
                && !(entry.clippers.iter()).any(|&(clipper, _)| cuts_corners(clipper))
            {
                self.look_in(layout_box, around, clip.unwrap_or_default(), gray);
            }
            self.above.push(Above {
                layout_box,
                around,
                clip,
            });
        }
        self.above.truncate(outside);
    }

    // whether the box can be painted by itself, with nothing of the page over it that is not
    // on the sheet too
    fn is_clear(&self, entry: &StackingContextEntry<'_>, gray: bool) -> bool {
        let layout_box = entry.layout;
        let gray = gray || floats_in_own_layer(self.scale, layout_box);
        if !layout_box.creates_stacking_context
            || (entry.clippers.iter()).any(|&(clipper, _)| cuts_corners(clipper))
            || layout_box.shows_another_moved()
            || !gray && !text_has_backing(layout_box, None, Around::NOTHING, (self.scale, true))
        {
            return false;
        }
        let mut areas = Vec::new();
        let clip = entry.clip.unwrap_or_default();
        draws_in(layout_box, entry.ancestor_offset, clip, &mut areas)
            && self.above.iter().all(|above| {
                let Some(reach) = ink(above.layout_box, above.around) else {
                    return !shows_anything(above.layout_box);
                };
                let Some(reach) = intersect_clip(above.clip, reach) else {
                    return true;
                };
                areas.iter().all(|area| {
                    let mut found = Vec::new();
                    intersect_clip(Some(reach), *area).is_none_or(|shared| {
                        draws_in(above.layout_box, above.around, shared, &mut found)
                            && found.is_empty()
                    })
                })
            })
    }
}

fn cuts_corners(layout_box: &LayoutBox) -> bool {
    layout_box.overflow_axes.iter().all(|axis| axis.clips()) && has_rounded_corners(layout_box)
}

// whether what is in a box looks the same as it would without the box
fn leaves_as_they_are(layout_box: &LayoutBox) -> bool {
    layout_box.opacity >= 1.0
        && layout_box.transform.is_none()
        && !layout_box.preserve_3d
        && layout_box.filters.own().is_empty()
        && layout_box.filters.backdrop().is_empty()
        && layout_box.mix_blend_mode == BlendMode::Normal
        && (!layout_box.has_blend_descendant || layout_box.is_document())
        && layout_box.clip_path.is_none()
        && layout_box.masks.is_empty()
        && !cuts_corners(layout_box)
}

pub(super) fn whole_view(document: &LayoutDocument) -> Rect {
    Rect {
        x: 0.0,
        y: 0.0,
        width: document.viewport.width,
        height: document.viewport.height,
    }
}

fn search<'a>(
    document: &'a LayoutDocument,
    wanted: &dyn Fn(&LayoutBox) -> bool,
    clip: Rect,
    scale: f32,
    clear_only: bool,
) -> Vec<Found<'a>> {
    let mut search = Search {
        wanted,
        scale,
        clear_only,
        ways: HashSet::default(),
        above: Vec::new(),
        found: Vec::new(),
    };
    if search.mark_ways(&document.root) {
        search.look_in(&document.root, Around::NOTHING, clip, false);
    }
    search.found.reverse();
    search.found
}

// those of the boxes that can be on a sheet over the rest of the page, from the bottom up
pub(super) fn raisable(document: &LayoutDocument, names: &[Name], scale: f32) -> Vec<Raised> {
    if names.is_empty() {
        return Vec::new();
    }
    let _extents = memoize_extents();
    let wanted = |layout_box: &LayoutBox| names.iter().any(|name| name.is_of(layout_box));
    (search(document, &wanted, whole_view(document), scale, true).iter())
        .map(|found| Raised {
            name: Name::of(found.entry.layout),
            within: found.entry.clip.unwrap_or_default(),
        })
        .collect()
}

// where boxes of these names are drawn in the view
pub(super) fn areas_of(document: &LayoutDocument, names: &[Name]) -> Vec<Rect> {
    areas_in(
        &document.root,
        Around::NOTHING,
        (names, whole_view(document)),
    )
}

// the same of those in a box
pub(super) fn areas_in(
    layout_box: &LayoutBox,
    around: Around,
    (names, view): (&[Name], Rect),
) -> Vec<Rect> {
    fn look(
        layout_box: &LayoutBox,
        around: Around,
        (names, view): (&[Name], Rect),
        found: &mut Vec<Rect>,
    ) {
        if !layout_box.has_stacking_descendant {
            return;
        }
        let inside = layout_box.inside(visual_offset_for(layout_box, around));
        for child in &layout_box.children {
            if !names.iter().any(|name| name.is_of(child)) {
                look(child, inside, (names, view), found);
            } else if !draws_in(child, inside, view, found) {
                found.push(view);
            }
        }
    }
    let mut found = Vec::new();
    if !names.is_empty() {
        look(layout_box, around, (names, view), &mut found);
    }
    found
}

// the boxes that are on the sheet once what scrolls has moved. it takes more than a small one
// to begin a sheet, as that is another picture of the whole view
pub(super) fn raised_from(canvas: &Canvas, after: &LayoutDocument, stood: &[Stood]) -> Vec<Raised> {
    const LEAST_PART: f32 = 1.0 / 64.0;
    let size = |rect: &Rect| rect.width * rect.height;
    let covered: f32 = stood.iter().flat_map(|stood| &stood.now).map(size).sum();
    if canvas.raised().is_empty() && covered < size(&whole_view(after)) * LEAST_PART {
        return Vec::new();
    }
    let before = canvas.raised().iter().map(|raised| &raised.name);
    let mut names = Vec::<Name>::new();
    for name in before.chain(stood.iter().map(|stood| &stood.name)) {
        let gone = (stood.iter())
            .any(|stood| stood.name == *name && (!stood.stays || stood.now.is_empty()));
        if !gone && !names.contains(name) {
            names.push(name.clone());
        }
    }
    raisable(after, &names, canvas.scale)
}

// the boxes on a sheet when another layout follows the one painted, and what both canvases have
// to paint again as some of them no longer can be there. none if all stay
pub(crate) fn stay_raised(
    raised: &[Raised],
    scale: f32,
    (before, after): (&LayoutDocument, &LayoutDocument),
) -> Option<(Vec<Raised>, Vec<Rect>)> {
    if raised.is_empty() || std::ptr::eq(before, after) {
        return None;
    }
    let mut names = names_of(raised);
    let stay = raisable(after, &names, scale);
    if stay == raised {
        return None;
    }
    names.retain(|name| find(&stay, name) != find(raised, name));
    let mut areas = areas_of(before, &names);
    areas.extend(areas_of(after, &names));
    if stay.is_empty() {
        areas.extend(tracks_of(&after.root, Around::NOTHING));
    }
    Some((stay, areas))
}

pub(crate) fn names_of(raised: &[Raised]) -> Vec<Name> {
    raised.iter().map(|raised| raised.name.clone()).collect()
}

// where the scrollbars of a box are
pub(super) fn tracks_of(layout_box: &LayoutBox, around: Around) -> impl Iterator<Item = Rect> {
    let offset = visual_offset_for(layout_box, around);
    let metrics = scrollbar_metrics(layout_box);
    [metrics.vertical_track, metrics.horizontal_track]
        .into_iter()
        .flatten()
        .map(move |track| translate_rect(track, offset))
}

// paints an area of a sheet, which shows the boxes that are on it and the scrollbars of the page
pub(super) fn paint_sheet(
    canvas: &mut Canvas,
    document: &LayoutDocument,
    images: &[ImageLayer],
    clip: Rect,
) {
    let Shows::Only(raised) = canvas.shows.clone() else {
        return;
    };
    clear_clip_area(canvas, clip);
    let wanted = |layout_box: &LayoutBox| holds(&raised, layout_box);
    for found in search(document, &wanted, clip, canvas.scale, false) {
        canvas.opaque = !found.gray;
        let selections = &document.prose_selections;
        paint_context_entry(canvas, &found.entry, images, selections, &mut None);
    }
    canvas.opaque = false;
    let root = &document.root;
    let place = (visual_offset_for(root, Around::NOTHING), root.opacity);
    paint_scrollbars(canvas, root, images, place, Some(clip));
}
