// what boxes in motion look like, kept from one frame to the next, as for most of them only the
// place changes. each has a layer with the part of it that shows, in whole tiles counted from its
// corner, which slides along when other tiles come into view

use std::cell::RefCell;
use std::rc::Rc;

use super::*;
use crate::css::LayoutEnvironment;
use crate::dom::NodeId;
use crate::font::FontSet;
use crate::hashing::HashMap;
use crate::transform::Matrix;

const TILE: i64 = 128;
const MOST_BOXES: usize = 512;
const MOST_BYTES: usize = 96 * 1024 * 1024;

// a box that is drawn by a transform, and what it is drawn with
#[derive(Clone, Copy)]
pub(super) struct Moving<'a> {
    pub(super) layout_box: &'a LayoutBox,
    pub(super) images: &'a [ImageLayer],
    pub(super) around: Around,
    pub(super) transform: &'a Matrix,
}

// all that what is drawn of a box comes from
struct Look {
    layout: LayoutBox,
    around: Around,
    // the elements in it, and the pictures they have
    nodes: Vec<NodeId>,
    images: Vec<ImageLayer>,
    environment: LayoutEnvironment,
    fonts: (Rc<FontSet>, u64),
}

// left, top, right and bottom in the pixels of a layer, at the edges of tiles
type Edges = [i64; 4];

struct Kept {
    look: Look,
    layer: TransformedLayer,
    held: Edges,
    used: u64,
}

#[derive(Default)]
struct Shelf {
    boxes: HashMap<NodeId, Vec<Kept>>,
    count: usize,
    bytes: usize,
    clock: u64,
}

thread_local! {
    static SHELF: RefCell<Shelf> = RefCell::default();
}

pub(super) fn forget() {
    SHELF.take();
}

fn fonts_now() -> (Rc<FontSet>, u64) {
    let fonts = crate::font::active_fonts();
    let changes = fonts.web_face_changes();
    (fonts, changes)
}

impl Look {
    fn of(moving: Moving<'_>) -> Self {
        fn gather(layout_box: &LayoutBox, nodes: &mut Vec<NodeId>) {
            nodes.push(layout_box.node);
            layout_box
                .children
                .iter()
                .for_each(|child| gather(child, nodes));
        }
        let mut nodes = Vec::new();
        gather(moving.layout_box, &mut nodes);
        nodes.sort_unstable();
        nodes.dedup();
        let images = pictures(moving.images, &nodes).cloned().collect();
        Self {
            layout: moving.layout_box.clone(),
            around: moving.around,
            nodes,
            images,
            environment: crate::css::layout_environment(),
            fonts: fonts_now(),
        }
    }

    fn is_that_of(&self, moving: Moving<'_>) -> bool {
        let (was, now) = (&self.layout, moving.layout_box);
        let fonts = fonts_now();
        was.looks_like(now)
            && was.scroll_offset == now.scroll_offset
            && was.scroll_content == now.scroll_content
            && (was.rect.width, was.rect.height) == (now.rect.width, now.rect.height)
            && self.environment == crate::css::layout_environment()
            && Rc::ptr_eq(&self.fonts.0, &fonts.0)
            && self.fonts.1 == fonts.1
            && self.has_pictures_of(moving.images)
            && self.holds_what(now, moving.around)
    }

    fn has_pictures_of(&self, images: &[ImageLayer]) -> bool {
        let mut others = pictures(images, &self.nodes);
        self.images.iter().all(|one| {
            others.next().is_some_and(|other| {
                one.node == other.node
                    && one.background == other.background
                    && one.captions == other.captions
                    && Arc::ptr_eq(&one.image, &other.image)
            })
        }) && others.next().is_none()
    }

    // whether the text and the boxes in it are in the same places from its corner on
    fn holds_what(&self, now: &LayoutBox, around: Around) -> bool {
        const EVERYWHERE: Rect = Rect {
            x: -1.0e9,
            y: -1.0e9,
            width: 2.0e9,
            height: 2.0e9,
        };
        let was = &self.layout;
        let own = (
            visual_offset_for(was, self.around),
            visual_offset_for(now, around),
        );
        let inside = was.inside(own.0);
        let others = match was.rect == now.rect {
            true => inside,
            // layout placed it elsewhere, and all that is in it along with it
            false => {
                let by = (
                    now.rect.x + own.1.0 - was.rect.x - own.0.0,
                    now.rect.y + own.1.1 - was.rect.y - own.0.1,
                );
                let Around(x, y) = now.inside(own.1);
                Around(x - by.0, y - by.1)
            }
        };
        let mut changed = Region::default();
        was.text.len() == now.text.len()
            && (was.text.iter().zip(&now.text))
                .all(|(one, other)| run_in_place((one, inside), (other, others)))
            && was.children.len() == now.children.len()
            && was.children.iter().zip(&now.children).all(|(one, other)| {
                changed_area(
                    one,
                    other,
                    (inside, others),
                    3,
                    EVERYWHERE,
                    false,
                    &mut changed,
                ) && changed.rects.is_empty()
            })
    }
}

fn pictures<'a>(
    images: &'a [ImageLayer],
    nodes: &'a [NodeId],
) -> impl Iterator<Item = &'a ImageLayer> {
    (images.iter()).filter(|layer| nodes.binary_search(&layer.node).is_ok())
}

impl Kept {
    fn bytes(&self) -> usize {
        self.layer.canvas.pixels.len()
    }

    // whether it can be shown at this many pixels to one of layout: a little larger or smaller than
    // it was drawn makes no difference in motion
    fn serves(&self, scale: f32) -> bool {
        (0.8..=1.1).contains(&(scale / self.layer.canvas.scale))
    }
}

impl Shelf {
    fn take(&mut self, layout_box: &LayoutBox) -> Option<Kept> {
        let own = self.boxes.get_mut(&layout_box.node)?;
        let at = (own.iter()).position(|kept| kept.look.layout.tag == layout_box.tag)?;
        let kept = own.swap_remove(at);
        if own.is_empty() {
            self.boxes.remove(&layout_box.node);
        }
        self.count -= 1;
        self.bytes -= kept.bytes();
        Some(kept)
    }

    fn put(&mut self, mut kept: Kept) {
        self.clock += 1;
        kept.used = self.clock;
        self.count += 1;
        self.bytes += kept.bytes();
        let own = self.boxes.entry(kept.look.layout.node).or_default();
        own.push(kept);
        if self.count <= MOST_BOXES && self.bytes <= MOST_BYTES {
            return;
        }
        // those not drawn for the longest go, until there is a good deal of room again
        let all = self.boxes.values().flatten();
        let mut ages: Vec<(u64, usize)> = all.map(|kept| (kept.used, kept.bytes())).collect();
        ages.sort_unstable();
        let (mut count, mut bytes, mut until) = (self.count, self.bytes, 0);
        for (used, size) in ages {
            if count <= MOST_BOXES * 3 / 4 && bytes <= MOST_BYTES * 3 / 4 {
                break;
            }
            (count, bytes, until) = (count - 1, bytes - size, used);
        }
        for own in self.boxes.values_mut() {
            own.retain(|kept| kept.used > until);
        }
        self.boxes.retain(|_, own| !own.is_empty());
        (self.count, self.bytes) = (count, bytes);
    }
}

// where the tiles that are held go for these to be among them: no further than they have to, and
// more of them only when there are too few
fn slid(held: Edges, wanted: Edges) -> Edges {
    let mut slid = held;
    for (start, end) in [(0, 2), (1, 3)] {
        let length = (held[end] - held[start]).max(wanted[end] - wanted[start]);
        slid[start] = held[start].clamp(wanted[end] - length, wanted[start]);
        slid[end] = slid[start] + length;
    }
    slid
}

impl Canvas {
    // draws a box in motion from the layer that is kept of it, for which `draw` draws what it
    // lacks. it is left undrawn, which false says, where that would be too large a layer to keep
    pub(super) fn lay_kept(
        &mut self,
        moving: Moving<'_>,
        clip: Option<Rect>,
        (opacity, mode): (f32, BlendMode),
        draw: &dyn Fn(&mut Canvas),
    ) -> bool {
        let Moving {
            layout_box,
            around,
            transform,
            ..
        } = moving;
        let scale = self.layer_scale(transform);
        let kept = SHELF.with_borrow_mut(|shelf| shelf.take(layout_box));
        let kept = kept.filter(|kept| kept.serves(scale) && kept.look.is_that_of(moving));
        let scale = (kept.as_ref()).map_or(scale, |kept| kept.layer.canvas.scale);
        let bounds = subtree_bounds(layout_box, around);
        let Some(shown) = self.layer_part(bounds, transform, clip, 0.0, scale) else {
            if let Some(kept) = kept {
                SHELF.with_borrow_mut(|shelf| shelf.put(kept));
            }
            return true;
        };
        let tile = |at: f32, up: bool| {
            let tiles = at / TILE as f32;
            (if up { tiles.ceil() } else { tiles.floor() }) as i64 * TILE
        };
        let wanted = [
            tile(shown[0], false),
            tile(shown[1], false),
            tile(shown[2], true),
            tile(shown[3], true),
        ];
        let size =
            |[left, top, right, bottom]: Edges| ((right - left) * (bottom - top) * 4) as usize;
        if size(wanted) > MAX_POOLED_LAYER_BYTES {
            return false;
        }
        let corner = |[left, top, ..]: Edges| {
            (
                bounds.x + left as f32 / scale,
                bounds.y + top as f32 / scale,
            )
        };
        let drawn = |edges: Edges| {
            let [left, top, right, bottom] = edges;
            let size = ((right - left) as u32, (bottom - top) as u32);
            let mut canvas = Self::clear(size, corner(edges), scale);
            draw(&mut canvas);
            canvas
        };
        let mut kept = kept.unwrap_or_else(|| Kept {
            look: Look::of(moving),
            layer: TransformedLayer {
                canvas: drawn(wanted),
                clip: None,
                origin: (0.0, 0.0),
                cut: (0.0, 0.0),
            },
            held: wanted,
            used: 0,
        });
        let mut edges = slid(kept.held, wanted);
        if size(edges) > MAX_POOLED_LAYER_BYTES {
            edges = wanted;
        }
        if edges != kept.held {
            kept.slide(edges, &drawn);
        }
        let layer = &mut kept.layer;
        layer.origin = (bounds.x, bounds.y);
        layer.cut = (edges[0] as f32, edges[1] as f32);
        layer.canvas.shift = corner(edges);
        self.lay_transformed(layer, transform, clip, opacity, mode);
        SHELF.with_borrow_mut(|shelf| shelf.put(kept));
        true
    }
}

impl Kept {
    // has the layer hold other tiles, those that it has as they are
    fn slide(&mut self, edges: Edges, drawn: &dyn Fn(Edges) -> Canvas) {
        let held = self.held;
        let both = [
            edges[0].max(held[0]),
            edges[1].max(held[1]),
            edges[2].min(held[2]),
            edges[3].min(held[3]),
        ];
        self.held = edges;
        if both[0] >= both[2] || both[1] >= both[3] {
            let fresh = drawn(edges);
            recycle_layer(std::mem::replace(&mut self.layer.canvas, fresh).pixels);
            return;
        }
        let old = &mut self.layer.canvas;
        let same_size = held[2] - held[0] == edges[2] - edges[0]
            && held[3] - held[1] == edges[3] - edges[1]
            && held[0] == edges[0];
        if same_size {
            let moved = Moved {
                area: [0, 0, old.width, old.height],
                by: (0, (held[1] - edges[1]) as i32),
            };
            let stride = old.bytes_per_row();
            old.pixels.apply(moved, stride);
        } else {
            let size = ((edges[2] - edges[0]) as u32, (edges[3] - edges[1]) as u32);
            let mut wider = Canvas::clear(size, (0.0, 0.0), old.scale);
            let at = |edges: Edges| ((both[0] - edges[0]) as u32, (both[1] - edges[1]) as u32);
            let part = ((both[2] - both[0]) as u32, (both[3] - both[1]) as u32);
            wider.copy_part((&*old, at(held)), at(edges), part);
            recycle_layer(std::mem::replace(old, wider).pixels);
        }
        // above and below all along, and between those to the left and to the right
        let lacking = [
            [edges[0], edges[1], edges[2], both[1]],
            [edges[0], both[3], edges[2], edges[3]],
            [edges[0], both[1], both[0], both[3]],
            [both[2], both[1], edges[2], both[3]],
        ];
        for part in lacking {
            if part[0] >= part[2] || part[1] >= part[3] {
                continue;
            }
            let strip = drawn(part);
            let to = ((part[0] - edges[0]) as u32, (part[1] - edges[1]) as u32);
            let size = (strip.width, strip.height);
            self.layer.canvas.copy_part((&strip, (0, 0)), to, size);
            recycle_layer(strip.pixels);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiles_slide_no_further_than_they_have_to() {
        let held = [0, 0, 512, 256];
        assert_eq!(slid(held, [128, 0, 384, 256]), held);
        assert_eq!(slid(held, [0, 128, 512, 384]), [0, 128, 512, 384]);
        assert_eq!(slid(held, [384, 0, 640, 128]), [128, 0, 640, 256]);
        assert_eq!(
            slid([256, 256, 384, 384], [0, 0, 128, 256]),
            [0, 0, 128, 256]
        );
    }

    #[test]
    fn a_kept_layer_shows_what_a_new_one_would() {
        let lay_out = |(x, y): (f32, f32), turned: f32, size: (u32, u32), words: &str| {
            let document = crate::dom::Document::parse_markup(&format!(
                "<html><body><div id='page'><div id='card'><b>{words}</b> in a card</div>
                 <p>The words of a page go on for more than one line.</p></div></body></html>"
            ))
            .expect("the page parses");
            let (width, height) = size;
            let stylesheet = crate::css::Stylesheet::parse(&format!(
                "body {{ margin: 0; background: #cde }}
                 #page {{ will-change: transform; width: {width}px; height: {height}px;
                    padding: 20px; transform: translate({x}px, {y}px) rotate({turned}deg);
                    background: linear-gradient(20deg, #fff, #fa08) }}
                 #card {{ width: 90px; height: 70px; border-radius: 12px; background: #346;
                    color: #fff; box-shadow: 0 4px 9px #0008; margin: {width}px 0 0 30px }}"
            ))
            .expect("the style parses");
            let view = crate::layout::Size {
                width: 320.0,
                height: 240.0,
            };
            crate::layout::layout(&document, &stylesheet, view)
        };
        forget();
        let long = (200, 1500);
        let mut steps: Vec<_> = (0..40)
            .map(|step| ((3.3 * step as f32, -31.7 * step as f32), 0.0, long, "All"))
            .collect();
        steps.extend([
            ((40.0, -700.5), 12.0, long, "All"),
            ((41.0, -690.5), 12.0, long, "Other"),
            ((400.0, 0.0), 0.0, long, "Other"),
            ((20.0, 20.0), 0.0, (160, 90), "Other"),
        ]);
        for (at, turned, size, words) in steps {
            let layout = lay_out(at, turned, size, words);
            for scale in [1.0, 1.5] {
                let kept = paint_with_canvases(&layout, &[], scale, false);
                let shelf = SHELF.take();
                let new = paint_with_canvases(&layout, &[], scale, false);
                SHELF.set(shelf);
                assert!(
                    kept.rgba_pixels() == new.rgba_pixels(),
                    "{words} at {at:?}, turned by {turned}, at {scale}x"
                );
            }
        }
    }

    #[test]
    fn a_kept_layer_is_drawn_again_only_for_the_tiles_it_lacks() {
        let document = crate::dom::Document::parse_markup(
            "<html><body><div id='page'>All the words</div></body></html>",
        )
        .expect("the page parses");
        let stylesheet =
            crate::css::Stylesheet::parse("#page { height: 1500px; background: #fa0 }")
                .expect("the style parses");
        let view = crate::layout::Size {
            width: 320.0,
            height: 240.0,
        };
        let layout = crate::layout::layout(&document, &stylesheet, view);
        fn find(layout_box: &LayoutBox, node: NodeId) -> Option<&LayoutBox> {
            if layout_box.node == node {
                return Some(layout_box);
            }
            (layout_box.children.iter()).find_map(|child| find(child, node))
        }
        let page = document.find_element_by_id("page").expect("it is there");
        let page = find(&layout.root, page).expect("it has a box");
        let mut canvas = Canvas::new(320, 240, Color::WHITE);
        let drawn = std::cell::Cell::new(0);
        forget();
        for down in 0..=128 {
            let transform = Matrix::translate(0.0, -down as f32, 0.0);
            let moving = Moving {
                layout_box: page,
                images: &[],
                around: Around::NOTHING,
                transform: &transform,
            };
            let draw = |_: &mut Canvas| drawn.set(drawn.get() + 1);
            assert!(canvas.lay_kept(moving, None, (1.0, BlendMode::Normal), &draw));
        }
        assert_eq!(drawn.get(), 2, "once as it begins, and for the next tiles");
        forget();
    }
}
