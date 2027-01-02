use super::{
    Browser, Page, SheetLoader, StyleState, animation_layers, collect_image_sources, page_sheet,
    refresh_stylesheet, size_markers,
};
use crate::css::Stylesheet;
use crate::dom::{Document, NodeId};
use crate::font::FontSet;
use crate::layout::{
    Around, ImageLayer, LayoutBox, LayoutDocument, Rect, Size, layout_with_state,
    visual_offset_for, visual_rect_for,
};
use crate::paint::FramedPicture;
use crate::script::{FramePaint, LayoutInputs};
use crate::transform::Matrix;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::sync::Arc;

// the picture an iframe last showed, and all it was painted from
pub(super) struct FramePicture {
    document: Rc<RefCell<Document>>,
    stand: (NodeId, u64),
    change_stamp: u64,
    rules_version: u64,
    inputs: Rc<RefCell<LayoutInputs>>,
    // the markup of a document only the painter knows
    srcdoc: Option<String>,
    sheet: Rc<Stylesheet>,
    user_css: Option<String>,
    // the sheet with the user's rules after its own
    styled: Rc<Stylesheet>,
    viewport: Size,
    scale: f32,
    state: StyleState,
    layout: Rc<LayoutDocument>,
    layers: Vec<ImageLayer>,
    children: BTreeMap<NodeId, FramePicture>,
    wake: Option<u64>,
    // how many of the pictures layout sent for had come
    drawn_pictures: u64,
    fonts: Rc<FontSet>,
    font_changes: u64,
    shown: FramedPicture,
    // whether any of the iframe was in view
    seen: bool,
}

// the boxes of the iframes, and whether any of each is in view
fn collect_frames<'a>(
    layout: &'a LayoutBox,
    (around, drawn): (Around, Matrix),
    view: Size,
    frames: &mut Vec<(&'a LayoutBox, bool)>,
) {
    let rect = visual_rect_for(layout, around);
    let drawn = match layout.transform.as_deref() {
        Some(own) => drawn.multiply(&own.about(rect.x, rect.y)),
        None => drawn,
    };
    if layout.is_frame()
        && layout.visible
        && !layout.backgrounds.first().is_some_and(|it| it.replaces)
    {
        frames.push((layout, is_in_view(rect, &drawn, view)));
    }
    let inside = layout.inside(visual_offset_for(layout, around));
    for child in &layout.children {
        collect_frames(child, (inside, drawn), view, frames);
    }
}

fn is_in_view(rect: Rect, drawn: &Matrix, view: Size) -> bool {
    let (right, bottom) = (rect.x + rect.width, rect.y + rect.height);
    let corners = [
        (rect.x, rect.y),
        (right, rect.y),
        (rect.x, bottom),
        (right, bottom),
    ]
    .map(|(x, y)| drawn.map_point(x, y));
    // a corner behind the viewer says nothing of where the rest is
    let [Some(a), Some(b), Some(c), Some(d)] = corners else {
        return true;
    };
    let reaches = |a: f32, b: f32, c: f32, d: f32, length: f32| {
        a.min(b).min(c).min(d) < length && a.max(b).max(c).max(d) > 0.0
    };
    reaches(a.0, b.0, c.0, d.0, view.width) && reaches(a.1, b.1, c.1, d.1, view.height)
}

// when one of these next has something else to show
fn next_wake(pictures: &BTreeMap<NodeId, FramePicture>) -> Option<u64> {
    let seen = pictures.values().filter(|picture| picture.seen);
    seen.filter_map(|picture| picture.wake).min()
}

fn same_pictures(old: &[ImageLayer], new: &[ImageLayer]) -> bool {
    old.len() == new.len()
        && old.iter().zip(new).all(|(old, new)| {
            old.node == new.node
                && old.background == new.background
                && old.captions == new.captions
                && Arc::ptr_eq(&old.image, &new.image)
        })
}

// the size a frame's document is laid out in, the scale it is painted at, unless
// it has none or the frames before it left too few
fn frame_size(
    element: &LayoutBox,
    device_scale: f32,
    remaining: &mut usize,
) -> Option<(Size, f32)> {
    let content = element.replaced_content(element.rect);
    let viewport = Size {
        width: content.width / element.zoom,
        height: content.height / element.zoom,
    };
    if viewport.width <= 0.0 || viewport.height <= 0.0 {
        return None;
    }
    let scale = device_scale * element.zoom;
    let width = (viewport.width.max(1.0) * scale).ceil() as u32;
    let height = (viewport.height.max(1.0) * scale).ceil() as u32;
    crate::image::check_dimensions(width, height).ok()?;
    *remaining = remaining.checked_sub(width as usize * height as usize)?;
    Some((viewport, scale))
}

// a document read as the one in a frame for as long as this is held
struct Standing {
    document: Rc<RefCell<Document>>,
    before: (NodeId, u64),
}

impl Standing {
    fn at(document: &Rc<RefCell<Document>>, stand: (NodeId, u64)) -> Self {
        Self {
            document: document.clone(),
            before: document.borrow().stand_at(stand),
        }
    }
}

impl Drop for Standing {
    fn drop(&mut self) {
        self.document.borrow().stand_at(self.before);
    }
}

impl Browser {
    // what the iframes on the page show, each painted anew only when something in it changed
    pub(super) fn frame_layers(
        &self,
        page: &Page,
        layout: &LayoutDocument,
        device_scale: f32,
    ) -> Vec<ImageLayer> {
        let mut pictures = page.frame_pictures.borrow_mut();
        let mut remaining = crate::image::MAX_RASTER_PIXELS;
        let layers =
            self.child_frame_layers(page, layout, device_scale, &mut pictures, &mut remaining);
        page.frame_wake.set(next_wake(&pictures));
        page.runtime.note_shown_frames(&layers);
        layers
    }

    fn child_frame_layers(
        &self,
        page: &Page,
        layout: &LayoutDocument,
        device_scale: f32,
        pictures: &mut BTreeMap<NodeId, FramePicture>,
        remaining: &mut usize,
    ) -> Vec<ImageLayer> {
        let mut boxes = Vec::new();
        if page.document.borrow().has_iframes {
            let place = (Around::NOTHING, Matrix::IDENTITY);
            collect_frames(&layout.root, place, layout.viewport, &mut boxes);
        }
        let shown: BTreeSet<_> = boxes.iter().map(|(element, _)| element.node).collect();
        pictures.retain(|node, _| shown.contains(node));
        let mut layers = Vec::new();
        for (element, seen) in boxes {
            let node = element.node;
            // one out of view keeps the picture it had, and leaves the others its pixels
            let mut unused = *remaining;
            let remaining = if seen { &mut *remaining } else { &mut unused };
            if let Some(embedded) = page.embedded.borrow_mut().get_mut(&node) {
                let image = frame_size(element, device_scale, remaining)
                    .and_then(|(viewport, scale)| embedded.picture(viewport, scale, seen));
                layers.extend(image.map(|image| ImageLayer {
                    node,
                    image,
                    background: None,
                    captions: None,
                }));
                continue;
            }
            let held = pictures.remove(&node);
            let picture = match seen {
                true => self.frame_picture(page, element, device_scale, held, remaining),
                false => held.map(|held| FramePicture { seen, ..held }),
            };
            if let Some(picture) = picture {
                layers.push(ImageLayer {
                    node,
                    image: picture.shown.image.clone(),
                    background: None,
                    captions: None,
                });
                pictures.insert(node, picture);
            }
        }
        layers
    }

    fn frame_picture(
        &self,
        page: &Page,
        element: &LayoutBox,
        device_scale: f32,
        held: Option<FramePicture>,
        remaining: &mut usize,
    ) -> Option<FramePicture> {
        let (viewport, scale) = frame_size(element, device_scale, remaining)?;

        let page_url = self.current_url.as_ref()?;
        let (paint, srcdoc) = match page.runtime.frame_paint(element.node) {
            Some(paint) => (paint, None),
            None => {
                let (paint, markup) = self.sealed_frame(page, element.node, held.as_ref())?;
                (paint, Some(markup))
            }
        };
        let sealed = srcdoc.is_some();
        let provider = page.runtime.resource_provider();
        let load = if sealed {
            SheetLoader::Sealed
        } else {
            self.sheet_loader(provider.as_deref(), page_url)
        };
        let standing = Standing::at(&paint.document, paint.stand);
        refresh_stylesheet(&paint.document.borrow(), &paint.inputs, &paint.base, &load);
        let notes = std::mem::take(&mut paint.inputs.borrow_mut().notes);
        page.layout_inputs.borrow_mut().notes.extend(notes);

        let (sheet, fonts, mut state) = {
            let inputs = paint.inputs.borrow();
            (
                inputs.stylesheet.clone(),
                inputs.fonts.clone(),
                inputs.extras.clone(),
            )
        };
        let mut held = held.filter(|held| Rc::ptr_eq(&held.inputs, &paint.inputs));
        let styled = match (&held, &self.user_stylesheet) {
            (Some(held), user) if Rc::ptr_eq(&held.sheet, &sheet) && held.user_css == *user => {
                held.styled.clone()
            }
            (_, Some(user)) => {
                let inputs = paint.inputs.borrow();
                let quirks = paint.document.borrow().quirks();
                Rc::new(page_sheet(&inputs.sheets, &[], Some(user), quirks).0)
            }
            (_, None) => sheet.clone(),
        };
        state.viewport_width = viewport.width;
        state.viewport_height = viewport.height;
        state.screen = page.runtime.screen_size();
        state.resolution = self.effective_dpr(self.viewport.device_pixel_ratio);
        self.preferences.hold_in(&mut state);
        state.overlay_scrollbars = self.overlay_scrollbars.is_some();
        // the runtime settles the frames whose documents it knows
        if sealed {
            state.clock = page.runtime.now();
            let motion = &mut paint.inputs.borrow_mut().motion;
            motion.settle(&paint.document.borrow(), &sheet, state.clone());
            motion.take_events();
            state.transitions = motion.transitions().clone();
            state.animation_clocks = motion.clocks().clone();
        }
        if let Some(held) = &held {
            state.container_sizes = held.state.container_sizes.clone();
        }

        let document = paint.document.borrow();
        let policies = document.content_security_policy().clone();
        let picture = |reference: &str| {
            if sealed && !reference.trim_start().starts_with("data:") {
                return Some(None);
            }
            self.image_under(page, &paint.base, &policies, reference, "")
        };
        let _fonts = crate::font::use_fonts(fonts.clone(), scale);
        let now = page.runtime.now();
        let drawn_pictures = page.runtime.drawn_pictures();
        let kept = held.as_ref().filter(|held| {
            Rc::ptr_eq(&held.document, &paint.document)
                && held.stand == paint.stand
                && held.rules_version == document.rules_version()
                && document.unwritten_since(paint.stand.0, held.change_stamp)
                && Rc::ptr_eq(&held.styled, &styled)
                && held.viewport == viewport
                && held.scale == scale
                && held.drawn_pictures == drawn_pictures
                && held.state.eq_ignoring_clock(&state)
                && (held.state.clock == state.clock || held.wake.is_none_or(|wake| now < wake))
        });
        let (mut layout, wake) = match kept {
            Some(held) => (held.layout.clone(), held.wake),
            None => {
                crate::css::take_animation_wake();
                let mut layout = layout_with_state(&document, &styled, viewport, &state);
                crate::layout::settle_containers(&styled, &mut state, &mut layout, |state| {
                    layout_with_state(&document, &styled, viewport, state)
                });
                let load = |url: &str| Some(picture(url)?.map(|image| image.natural(1.0)));
                if size_markers(&layout, &mut state, load) {
                    layout = layout_with_state(&document, &styled, viewport, &state);
                    paint.inputs.borrow_mut().extras.marker_images = state.marker_images.clone();
                }
                let delay = crate::css::take_animation_wake();
                let wake = if state.transitions.is_empty() {
                    delay.map(|delay| now.saturating_add(delay))
                } else {
                    Some(now)
                };
                let mut sources = Vec::new();
                collect_image_sources(&layout.root, &mut sources);
                let images = sources
                    .into_iter()
                    .filter_map(|(element, background)| {
                        let image = match background {
                            Some(source) => picture(&crate::image::image_source_url(source)?),
                            None => picture(paint.pictures.get(&element.node)?.as_deref()?),
                        };
                        Some(ImageLayer {
                            node: element.node,
                            image: image??,
                            background,
                            captions: None,
                        })
                    })
                    .collect();
                layout.images = images;
                (Rc::new(layout), wake)
            }
        };
        let selections =
            crate::layout::styled_selections(&paint.selections, &document, &styled, &state);
        if layout.prose_selections != selections {
            Rc::make_mut(&mut layout).prose_selections = selections;
        }
        let mut layers = paint.layers;
        layers.extend(animation_layers(page, &layout));
        let (change_stamp, rules_version) = (document.change_stamp(), document.rules_version());
        drop(document);
        drop(standing);
        let mut children = BTreeMap::new();
        let mut wake = wake;
        if !sealed && page.runtime.has_child_frames(element.node) {
            if let Some(held) = &mut held {
                children = std::mem::take(&mut held.children);
            }
            layers.extend(self.child_frame_layers(page, &layout, scale, &mut children, remaining));
            wake = wake.into_iter().chain(next_wake(&children)).min();
        }
        if self.overlay_scrollbars.is_some() {
            layout = layout.with_overlay_bars(self.overlay_bars());
        }
        let font_changes = fonts.web_face_changes();
        let shown = match held {
            Some(held)
                if Rc::ptr_eq(&held.layout, &layout) && same_pictures(&held.layers, &layers) =>
            {
                held.shown
            }
            Some(held)
                if held.viewport == viewport
                    && held.scale == scale
                    && Rc::ptr_eq(&held.fonts, &fonts)
                    && held.font_changes == font_changes =>
            {
                held.shown
                    .repaint((&held.layout, &held.layers), (&layout, &layers))
            }
            _ => FramedPicture::paint(&layout, &layers, scale),
        };
        Some(FramePicture {
            document: paint.document,
            stand: paint.stand,
            change_stamp,
            rules_version,
            inputs: paint.inputs,
            srcdoc,
            sheet,
            user_css: self.user_stylesheet.clone(),
            styled,
            viewport,
            scale,
            state,
            layout,
            layers,
            children,
            wake,
            drawn_pictures,
            fonts,
            font_changes,
            shown,
            seen: true,
        })
    }

    // a sandboxed srcdoc has no document the page can reach, so its markup is read here, and
    // it shows what its own text holds and fetches nothing
    fn sealed_frame(
        &self,
        page: &Page,
        node: NodeId,
        held: Option<&FramePicture>,
    ) -> Option<(FramePaint, String)> {
        let parent = page.document.borrow();
        let markup = page.runtime.sealed_srcdoc(node)?;
        let held = held.filter(|held| held.srcdoc.as_deref() == Some(markup));
        let (document, inputs) = match held {
            Some(held) => (held.document.clone(), held.inputs.clone()),
            None => {
                let mut document = Document::parse(markup).ok()?;
                let mut policies = parent.content_security_policy().clone();
                let served = page.runtime.frame_policy(node).map(String::from);
                Rc::make_mut(&mut policies).add(served.as_deref().unwrap_or_default());
                for policy in document.meta_policies() {
                    Rc::make_mut(&mut policies).add_written(&policy);
                }
                document.set_content_security_policy(policies);
                let inputs = LayoutInputs::for_frame(&page.layout_inputs.borrow());
                (
                    Rc::new(RefCell::new(document)),
                    Rc::new(RefCell::new(inputs)),
                )
            }
        };
        let pictures: BTreeMap<_, _> = {
            let document = document.borrow();
            (document.connected_elements())
                .filter(|(_, element)| element.name == "img")
                .map(|(node, _)| (node, document.attribute(node, "src").map(str::to_string)))
                .collect()
        };
        let stand = document.borrow().standing_at();
        let paint = FramePaint {
            document,
            stand,
            inputs,
            base: self.current_url.clone()?,
            pictures,
            layers: Vec::new(),
            selections: Vec::new(),
        };
        Some((paint, markup.to_string()))
    }
}
